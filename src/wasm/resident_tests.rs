//! 使い回すインスタンス（`super::resident`）の試験: 借り方・待ち・途中で落とす・1 つの失敗の及ぶ範囲（F-425）

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::exports::{LogView, Step};
use super::resident::{
    InstanceSlot, Lease, NoInstance, PooledInstance, QueueWait, ResidentPool, Start,
};
use super::{
    FailurePolicy, FilterEngine, FilterResult, Metering, ModuleCapabilities, ModuleConfig,
    RequestSessions, WasmConfig, WasmDefaults,
};
use crate::runtime::yield_now;
use crate::wasm_plugin_config::ModuleRef;

thread_local! {
    static INTERPRETER: Cell<bool> = const { Cell::new(false) };
    /// 立っている間、`http_call` の応答は届かない
    static HOLD_HTTP_CALLS: Cell<bool> = const { Cell::new(false) };
    /// 最後に `failure_policy` を当てた失敗の、元のトラップ
    static LAST_TRAP: Cell<Option<wasmtime::Trap>> = const { Cell::new(None) };
    /// wasmtime のプールの枠切れで `failure_policy` を当てた回数
    static POOL_EXHAUSTED: Cell<usize> = const { Cell::new(0) };
    /// インスタンスの列で待つ時間の上限（`None` は製品の値）
    static QUEUE_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// 列で待つ時間の上限を替えているか
pub(super) fn queue_wait() -> Option<Duration> {
    QUEUE_WAIT.with(Cell::get)
}

/// 落ちるまで、このスレッドの列で待つ時間の上限を替える
#[cfg(feature = "metrics")]
struct ShortQueueWait;

#[cfg(feature = "metrics")]
impl ShortQueueWait {
    fn new(limit: Duration) -> Self {
        QUEUE_WAIT.with(|w| w.set(Some(limit)));
        Self
    }
}

#[cfg(feature = "metrics")]
impl Drop for ShortQueueWait {
    fn drop(&mut self) {
        QUEUE_WAIT.with(|w| w.set(None));
    }
}

/// 失敗の元のトラップを [`LAST_TRAP`] に残し（メトリクスの理由は、燃料切れと時間切れを分けないことがある）、プールの枠切れを
/// [`POOL_EXHAUSTED`] に数える
pub(super) fn note_failure(e: Option<&anyhow::Error>) {
    LAST_TRAP.with(|t| t.set(e.and_then(|e| e.downcast_ref().copied())));
    if e.is_some_and(|e| e.is::<wasmtime::PoolConcurrencyLimitError>()) {
        POOL_EXHAUSTED.with(|n| n.set(n.get() + 1));
    }
}

/// 非同期のランタイムを起こせるか（io_uring がサンドボックスで拒まれる環境では飛ばす）
#[cfg(all(veil_rt_uring, target_os = "linux"))]
fn runtime_available() -> bool {
    crate::runtime::ring::IoUring::new(8, 0).is_ok()
}

#[cfg(not(all(veil_rt_uring, target_os = "linux")))]
fn runtime_available() -> bool {
    true
}

/// [`HOLD_HTTP_CALLS`] が下りるまで待つ（エンジンが応答を受け取る前に呼ぶ）
pub(super) async fn http_call_gate() {
    while HOLD_HTTP_CALLS.with(Cell::get) {
        yield_now().await;
    }
}

/// 要求ヘッダの数で振る舞いを変えるモジュール。context ごとに「作った」「要求の段を見た」を覚え、作っていない context の
/// 段・要求の段を見ていない context の応答の段・本文の段・2 度目の削除でトラップする。応答ヘッダが 4 つ・本文が 4 バイトなら、
/// その段で長く走る。
///
/// 1 つ: 数（context の作成・要求の段・削除・起動・ログ・メトリクスの値・要求ヘッダとログ・削除のほかで終えた段）を 7 バイトの
/// 本文で返す。2 つ: 続ける。
/// 3 つ: トラップ。4 つ: 長く走って（約 0.18M の燃料。約 180 回譲る）から続ける。5 つ: `http_call` を出して止まり、応答で
/// 再開する。6 つ: 約 0.6M の燃料（上限が 1 ms なら 6 割）を使い、`http_call` の応答でまた同じだけ使う。7 つ: 同じだけ使って続ける。
/// 8 つ: 続けるが、ログの段で長く走る。9 つ: 続けるが、削除の段でトラップする。10: 要求・ログ・削除の段で数回ずつ譲り、数を
/// 返す。11: ローカル応答（403）を決めてからトラップする。12: 続けるが、ログの段でトラップする。13: 長く走ってからトラップする。
/// 14: 5 つと同じで、応答のコールバックで長く走る。15・16: 数を返し、ログの段・削除の段でトラップする。17: 続ける（時間で
/// 走る試験が、ここへ走り方を入れる。[`with_busy`]）。18: 待てないのに `Pause` を返す（`http_call` を出さない）
///
/// 回数で走る量は、遅い機械のインタープリタ（Pulley）でも、時間の上限（約 1 秒）の内に終わる大きさにする
const MODULE: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (import "env" "proxy_define_metric" (func $define (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_increment_metric" (func $inc (param i32 i64) (result i32)))
  (import "env" "proxy_get_metric" (func $get (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 32) "no-such-upstream")
  (data (i32.const 64) "requests")
  (global $create (mut i32) (i32.const 0))
  (global $reqs (mut i32) (i32.const 0))
  (global $del (mut i32) (i32.const 0))
  (global $conf (mut i32) (i32.const 0))
  (global $log (mut i32) (i32.const 0))
  (global $metric (mut i32) (i32.const 0))
  (global $slow_log (mut i32) (i32.const 0))
  (global $trap_del (mut i32) (i32.const 0))
  (global $trap_log (mut i32) (i32.const 0))
  (global $slow_response (mut i32) (i32.const 0))
  (global $later (mut i32) (i32.const 0))
  (global $burn_response (mut i32) (i32.const 0))
  (global $small (mut i32) (i32.const 0))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  ;; context の印の番地（ID の下 12 ビット）
  (func $at (param $c i32) (result i32)
    (i32.add (i32.const 65536) (i32.and (local.get $c) (i32.const 4095))))
  (func $spin (param $n i32)
    (loop $l
      (local.set $n (i32.sub (local.get $n) (i32.const 1)))
      (br_if $l (local.get $n))))
  (func $busy)
  (func $value (result i32)
    (if (call $get (global.get $metric) (i32.const 136)) (then unreachable))
    (i32.load (i32.const 136)))
  ;; 要求ヘッダより後の段（要求の段を見た context だけ）
  (func $phase (param $c i32) (param $n i32) (result i32)
    (if (i32.ne (i32.load8_u (call $at (local.get $c))) (i32.const 2)) (then unreachable))
    (if (i32.eq (local.get $n) (i32.const 4)) (then (call $spin (i32.const 30000))))
    (global.set $later (i32.add (global.get $later) (i32.const 1)))
    (i32.const 0))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (global.set $conf (i32.add (global.get $conf) (i32.const 1)))
    (if (call $define (i32.const 0) (i32.const 64) (i32.const 8) (i32.const 128)) (then unreachable))
    (global.set $metric (i32.load (i32.const 128)))
    (i32.const 1))
  (func (export "proxy_on_context_create") (param $c i32) (param $parent i32)
    (if (local.get $parent)
      (then
        (if (i32.load8_u (call $at (local.get $c))) (then unreachable))
        (i32.store8 (call $at (local.get $c)) (i32.const 1))
        (global.set $create (i32.add (global.get $create) (i32.const 1))))))
  (func (export "proxy_on_request_headers") (param $c i32) (param $n i32) (param $eos i32) (result i32)
    (if (i32.ne (i32.load8_u (call $at (local.get $c))) (i32.const 1)) (then unreachable))
    (if (i32.eq (local.get $n) (i32.const 3)) (then unreachable))
    (if (i32.eq (local.get $n) (i32.const 4)) (then (call $spin (i32.const 30000))))
    (if (i32.eq (local.get $n) (i32.const 8)) (then (global.set $slow_log (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 10))
      (then (global.set $small (local.get $c)) (call $spin (i32.const 500))))
    (if (i32.or (i32.eq (local.get $n) (i32.const 9)) (i32.eq (local.get $n) (i32.const 16)))
      (then (global.set $trap_del (local.get $c))))
    (if (i32.or (i32.eq (local.get $n) (i32.const 12)) (i32.eq (local.get $n) (i32.const 15)))
      (then (global.set $trap_log (local.get $c))))
    (if (i32.eq (local.get $n) (i32.const 11))
      (then
        (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        unreachable))
    (if (i32.eq (local.get $n) (i32.const 13)) (then (call $spin (i32.const 30000)) unreachable))
    (if (i32.eq (local.get $n) (i32.const 17)) (then (call $busy)))
    (if (i32.or (i32.eq (local.get $n) (i32.const 6)) (i32.eq (local.get $n) (i32.const 7)))
      (then (call $spin (i32.const 100000))))
    (i32.store8 (call $at (local.get $c)) (i32.const 2))
    (global.set $reqs (i32.add (global.get $reqs) (i32.const 1)))
    (if (call $inc (global.get $metric) (i64.const 1)) (then unreachable))
    (if (i32.or
          (i32.or (i32.eq (local.get $n) (i32.const 1)) (i32.eq (local.get $n) (i32.const 10)))
          (i32.or (i32.eq (local.get $n) (i32.const 15)) (i32.eq (local.get $n) (i32.const 16))))
      (then
        (i32.store8 (i32.const 0) (global.get $create))
        (i32.store8 (i32.const 1) (global.get $reqs))
        (i32.store8 (i32.const 2) (global.get $del))
        (i32.store8 (i32.const 3) (global.get $conf))
        (i32.store8 (i32.const 4) (global.get $log))
        (i32.store8 (i32.const 5) (call $value))
        (i32.store8 (i32.const 6) (global.get $later))
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 7)
          (i32.const 0) (i32.const 0) (i32.const -1)))))
    (if (i32.or
          (i32.eq (local.get $n) (i32.const 14))
          (i32.or (i32.eq (local.get $n) (i32.const 5)) (i32.eq (local.get $n) (i32.const 6))))
      (then
        (global.set $burn_response (i32.eq (local.get $n) (i32.const 6)))
        (global.set $slow_response (i32.eq (local.get $n) (i32.const 14)))
        (if (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0) (i32.const 0)
            (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 144))
          (then unreachable))
        (return (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 18)) (then (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (if (global.get $burn_response) (then (call $spin (i32.const 100000))))
    (if (global.get $slow_response) (then (call $spin (i32.const 30000))))
    (global.set $later (i32.add (global.get $later) (i32.const 1)))
    (drop (call $continue (i32.const 0))))
  (func (export "proxy_on_response_headers") (param $c i32) (param $n i32) (param i32) (result i32)
    (call $phase (local.get $c) (local.get $n)))
  (func (export "proxy_on_request_body") (param $c i32) (param $n i32) (param i32) (result i32)
    (call $phase (local.get $c) (local.get $n)))
  (func (export "proxy_on_response_body") (param $c i32) (param $n i32) (param i32) (result i32)
    (call $phase (local.get $c) (local.get $n)))
  (func (export "proxy_on_log") (param $c i32)
    (if (i32.ne (i32.load8_u (call $at (local.get $c))) (i32.const 2)) (then unreachable))
    (if (global.get $slow_log)
      (then (global.set $slow_log (i32.const 0)) (call $spin (i32.const 30000))))
    (if (i32.eq (global.get $trap_log) (local.get $c)) (then unreachable))
    (if (i32.eq (global.get $small) (local.get $c)) (then (call $spin (i32.const 500))))
    (global.set $log (i32.add (global.get $log) (i32.const 1))))
  (func (export "proxy_on_delete") (param $c i32)
    (if (i32.eqz (i32.load8_u (call $at (local.get $c)))) (then unreachable))
    (if (i32.eq (global.get $trap_del) (local.get $c)) (then unreachable))
    (if (i32.eq (global.get $small) (local.get $c)) (then (call $spin (i32.const 500))))
    (i32.store8 (call $at (local.get $c)) (i32.const 0))
    (global.set $del (i32.add (global.get $del) (i32.const 1))))
)"#;

/// [`MODULE`] が 7 バイトの本文で返した数
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Counts {
    created: u8,
    requests: u8,
    deleted: u8,
    configured: u8,
    logged: u8,
    metric: u8,
    /// 終えた段（`http_call` の応答・応答ヘッダ・本文）
    later: u8,
}

/// 同じモジュールを `names` の数だけ持つエンジン。燃料 1,000 ごとに譲る（時計に頼らない）
fn build(names: &[&str], reuse: bool, policy: FailurePolicy) -> Arc<FilterEngine> {
    with_module(MODULE, |path| engine(path, names, reuse, policy, 1))
}

/// `module` を書いたファイルでエンジンを作る
fn with_module(module: &str, make: impl FnOnce(&str) -> Arc<FilterEngine>) -> Arc<FilterEngine> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.wat");
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    std::fs::write(&path, module).unwrap();
    make(path.to_str().unwrap())
}

/// [`MODULE`] の `on_configure` で `spin` 回まわる（作る間に譲る）
fn slow_start(spin: u32) -> String {
    let configure = "(global.set $conf (i32.add";
    assert!(MODULE.contains(configure));
    let slow = format!("(call $spin (i32.const {spin}))\n    {configure}");
    MODULE.replacen(configure, &slow, 1)
}

/// [`MODULE`] の 17 の走り方（`$busy`）を `busy` にする。`imports` は、それが使うホスト関数
fn with_busy(imports: &str, busy: &str) -> String {
    let empty = "(func $busy)";
    assert!(MODULE.contains(empty));
    let module = MODULE.replacen(empty, busy, 1);
    module.replacen("(module", &format!("(module\n  {imports}"), 1)
}

/// 17 が、`module` の印（[`mark`]）が立つまで回るモジュール: 機械の速さによらず、立てるまでは終わらず、立てればすぐに終わる。
/// 回っている間、下りた印を見たら、見たことを残す（[`is_busy`]）
fn busy_until_marked() -> String {
    with_busy(
        r#"(import "env" "proxy_get_shared_data"
    (func $shared (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_shared_data"
    (func $set_shared (param i32 i32 i32 i32 i32) (result i32)))"#,
        r#"(func $busy (local $mark i32)
    (loop $l
      (if (call $shared (i32.const 64) (i32.const 8) (i32.const 160) (i32.const 164) (i32.const 168))
        (then unreachable))
      (local.set $mark (i32.load8_u (i32.load (i32.const 160))))
      (if (i32.eqz (local.get $mark))
        (then
          (if (call $set_shared (i32.const 64) (i32.const 8) (i32.const 64) (i32.const 1) (i32.const 0))
            (then unreachable))))
      (br_if $l (i32.ne (local.get $mark) (i32.const 1)))))"#,
    )
}

/// [`busy_until_marked`] の印（shared data）
fn mark(module: &str, on: bool) {
    super::shared_data::for_module(module).set("requests", &[u8::from(on)], 0);
}

/// 印を下ろしてから、[`busy_until_marked`] が回ったか（ゲストは同じスレッドで走るので、真なら回った後に譲っている）
fn is_busy(module: &str) -> bool {
    let mark = super::shared_data::for_module(module).get("requests");
    mark.is_some_and(|(mark, _)| mark[..] == b"r"[..])
}

/// 印を下ろし、[`busy_until_marked`] が回って譲るまで `future` を進める（始まる前に譲ることもある）
async fn advance_until_busy<F: Future>(
    future: &mut std::pin::Pin<Box<F>>,
    module: &str,
    what: &str,
) {
    mark(module, false);
    while !is_busy(module) {
        advance_in(future, 1, what).await;
    }
}

fn engine(
    path: &str,
    names: &[&str],
    reuse: bool,
    policy: FailurePolicy,
    yield_interval_us: u64,
) -> Arc<FilterEngine> {
    let defaults = WasmDefaults {
        yield_interval_us,
        ..Default::default()
    };
    engine_metered(path, names, reuse, policy, defaults, Metering::Fuel)
}

fn engine_metered(
    path: &str,
    names: &[&str],
    reuse: bool,
    policy: FailurePolicy,
    defaults: WasmDefaults,
    metering: Metering,
) -> Arc<FilterEngine> {
    let config = wasm_config(path, names, reuse, policy, defaults, metering);
    Arc::new(FilterEngine::new(&config).expect("engine"))
}

fn wasm_config(
    path: &str,
    names: &[&str],
    reuse: bool,
    policy: FailurePolicy,
    defaults: WasmDefaults,
    metering: Metering,
) -> WasmConfig {
    // `failures` を見る試験が、並んで走る設定の読み込みの試験に数えを止められないようにする
    #[cfg(feature = "metrics")]
    crate::metrics::enable_metrics_on_this_thread();
    let modules = names
        .iter()
        .map(|n| ModuleConfig {
            name: n.to_string(),
            path: path.to_string(),
            capabilities: ModuleCapabilities {
                allow_send_local_response: true,
                allow_http_calls: true,
                allow_metrics: true,
                allow_shared_data: true,
                allow_request_headers_read: true,
                allow_request_body_read: true,
                allow_response_body_read: true,
                allowed_properties: vec!["request.*".to_string()],
                ..Default::default()
            },
            instance_reuse: reuse,
            failure_policy: Some(policy),
            ..Default::default()
        })
        .collect();
    WasmConfig {
        enabled: true,
        defaults,
        modules,
        interpreter: INTERPRETER.with(Cell::get),
        grpc_connect_timeout_ms: super::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
        http_call_max_timeout_ms: super::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
        http_call_max_response_bytes: super::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
        shared_data_max_keys: super::DEFAULT_SHARED_DATA_MAX_KEYS,
        metering: Some(metering),
    }
}

fn headers(n: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..n)
        .map(|i| (format!("x-{i}").into_bytes(), b"v".to_vec()))
        .collect()
}

/// 1 つの要求（要求の並びを持つ）
#[derive(Clone)]
struct Request {
    engine: Arc<FilterEngine>,
    module: ModuleRef,
    sessions: Rc<RequestSessions>,
}

impl Request {
    fn new(engine: &Arc<FilterEngine>, module: &'static str) -> Self {
        Self::on(engine, &ModuleRef::from_name(module))
    }

    /// ルートのモジュール（設定の上書きを含む）を使う要求
    fn on(engine: &Arc<FilterEngine>, module: &ModuleRef) -> Self {
        Self {
            engine: Arc::clone(engine),
            module: module.clone(),
            sessions: Rc::new(RequestSessions::default()),
        }
    }

    fn modules(&self) -> [ModuleRef; 1] {
        [self.module.clone()]
    }

    /// 要求ヘッダの段（ヘッダ `n` 個）
    async fn request(&self, n: usize) -> FilterResult {
        self.request_in(n, Some(&self.sessions)).await
    }

    /// 要求ヘッダの段。要求の並びが無ければ、context はこの段の終わりに消える
    async fn request_in(&self, n: usize, sessions: Option<&RequestSessions>) -> FilterResult {
        self.engine
            .on_request_headers_with_modules(
                &self.modules(),
                &Arc::from("/"),
                &Arc::from("GET"),
                headers(n),
                &Arc::from("127.0.0.1"),
                true,
                sessions,
            )
            .await
    }

    async fn response(&self) -> FilterResult {
        self.response_with(2).await
    }

    /// 応答ヘッダの段（ヘッダ `n` 個）
    async fn response_with(&self, n: usize) -> FilterResult {
        self.engine
            .on_response_headers_with_modules(
                &self.modules(),
                200,
                headers(n),
                true,
                Some(&self.sessions),
            )
            .await
    }

    /// 長く走る段
    async fn slow(&self, phase: Phase) {
        let body = bytes::Bytes::from_static(b"slow");
        let (modules, sessions) = (self.modules(), Some(&*self.sessions));
        match phase {
            Phase::ResponseHeaders => {
                self.response_with(4).await;
            }
            Phase::RequestBody => {
                self.engine
                    .on_request_body_with_modules(&modules, body, true, None, sessions)
                    .await;
            }
            Phase::ResponseBody => {
                self.engine
                    .on_response_body_with_modules(&modules, body, true, sessions)
                    .await;
            }
        }
    }

    async fn log(&self) {
        self.engine
            .on_log_with_modules(&self.modules(), Some(&self.sessions))
            .await;
    }
}

/// 要求ヘッダより後の段
#[derive(Clone, Copy, Debug)]
enum Phase {
    ResponseHeaders,
    RequestBody,
    ResponseBody,
}

/// 続いた要求のヘッダの数（ローカル応答なら `Err(ステータス)`）
fn outcome(r: FilterResult) -> Result<usize, u16> {
    match r {
        FilterResult::Continue { headers, .. } => Ok(headers.len()),
        FilterResult::LocalResponse(r) => Err(r.status_code),
    }
}

/// 数を返す要求を 1 つ通す（この要求の作成と要求の段を含み、ログと削除は含まない）
async fn counts(engine: &Arc<FilterEngine>, module: &'static str) -> Counts {
    counts_on(engine, &ModuleRef::from_name(module)).await
}

/// ルートのモジュールの [`counts`]
async fn counts_on(engine: &Arc<FilterEngine>, module: &ModuleRef) -> Counts {
    match Request::on(engine, module).request(1).await {
        FilterResult::LocalResponse(r) if r.status_code == 200 => Counts {
            created: r.body[0],
            requests: r.body[1],
            deleted: r.body[2],
            configured: r.body[3],
            logged: r.body[4],
            metric: r.body[5],
            later: r.body[6],
        },
        r => panic!("expected the counts: {:?}", outcome(r)),
    }
}

/// `future` をタスクで走らせ、終わったら `name` を `order` に足す
fn run(order: &Rc<RefCell<Vec<&'static str>>>, name: &'static str, future: impl Future + 'static) {
    let order = Rc::clone(order);
    crate::runtime::spawn(async move {
        future.await;
        order.borrow_mut().push(name);
    });
}

/// `n` 個終わるまで待つ
async fn done(order: &Rc<RefCell<Vec<&'static str>>>, n: usize) -> Vec<&'static str> {
    while order.borrow().len() < n {
        yield_now().await;
    }
    order.borrow().clone()
}

/// `future` を途中まで（`turns` 回）進めて落とす（`select` の負け側・期限切れ）
async fn abandon(future: impl Future, turns: usize) {
    advance(&mut Box::pin(future), turns).await;
}

/// `turns` 回だけほかのタスクへ譲る
async fn turns(turns: usize) {
    for _ in 0..turns {
        yield_now().await;
    }
}

/// `future` を途中まで（`turns` 回）進める
async fn advance<F: Future>(future: &mut std::pin::Pin<Box<F>>, turns: usize) {
    advance_in(future, turns, "").await;
}

/// 失敗の文に `what` を足す [`advance`]
async fn advance_in<F: Future>(future: &mut std::pin::Pin<Box<F>>, turns: usize, what: &str) {
    for _ in 0..turns {
        let finished =
            std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_ready()))
                .await;
        assert!(!finished, "the callback must still be running: {what}");
        yield_now().await;
    }
}

/// 隔離を選べる: 使い回すモジュールは段をまたぐ context の状態と要求をまたぐ大域の数えが残り、使い回さないモジュールは
/// コールバックごとに新しい（どちらも残らない）
#[test]
fn f425_isolation_follows_instance_reuse() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for reuse in [true, false] {
            let engine = build(&["m"], reuse, FailurePolicy::FailClosed);
            for _ in 0..3 {
                let r = Request::new(&engine, "m");
                assert_eq!(outcome(r.request(2).await), Ok(2));
                // 応答の段は、要求の段を見た context でなければトラップする（使い回さないと、いつも見ていない）
                let expected = if reuse { Ok(2) } else { Err(503) };
                assert_eq!(outcome(r.response().await), expected, "reuse: {reuse}");
                r.log().await;
            }
            let c = counts(&engine, "m").await;
            let expected = if reuse {
                (4, 4, 3, 1, 3, 4)
            } else {
                (1, 1, 0, 1, 0, 1)
            };
            assert_eq!(
                (
                    c.created,
                    c.requests,
                    c.deleted,
                    c.configured,
                    c.logged,
                    c.metric
                ),
                expected,
                "reuse: {reuse}"
            );
        }
    });
}

/// 待ち: 譲りながら長く走るコールバックの間、同じモジュールの要求は来た順に待ち、別のモジュールの要求と Wasm を使わない
/// 仕事は待たない。使い回さないモジュールの要求は並んで進む
#[test]
fn f425_only_requests_of_the_same_module_wait() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for reuse in [true, false] {
            let engine = build(&["m", "n"], reuse, FailurePolicy::FailClosed);
            // 作る時間を順番に入れない
            counts(&engine, "m").await;
            counts(&engine, "n").await;
            let order = Rc::new(RefCell::new(Vec::new()));
            let request = |module, n| {
                let r = Request::new(&engine, module);
                async move { assert!(outcome(r.request(n).await).is_ok()) }
            };
            run(&order, "slow", request("m", 4));
            run(&order, "same 1", request("m", 2));
            run(&order, "same 2", request("m", 2));
            run(&order, "other module", request("n", 2));
            run(&order, "no wasm", async {
                for _ in 0..20 {
                    yield_now().await;
                }
            });
            let order = done(&order, 5).await;
            let at = |name| order.iter().position(|&n| n == name).unwrap();
            assert!(at("other module") < at("slow"), "{order:?}");
            assert!(at("no wasm") < at("slow"), "{order:?}");
            if reuse {
                assert!(at("slow") < at("same 1"), "{order:?}");
                assert!(at("same 1") < at("same 2"), "{order:?}");
                assert_eq!(engine.pooled_instances("m"), 1);
                assert_eq!(counts(&engine, "m").await.configured, 1);
            } else {
                assert!(at("same 1") < at("slow"), "{order:?}");
                assert!(at("same 2") < at("slow"), "{order:?}");
            }
        }
    });
}

/// 途中で落とす: 譲っている途中で要求が落ちても、コールバックは終わりまで走る（root の状態が残り、作り直さない）。その間も
/// ワーカーは止まらず、作った context は全部消える
#[test]
fn f425_an_abandoned_callback_finishes_without_stalling_the_worker() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m", "n"], true, FailurePolicy::FailClosed);
        let before = counts(&engine, "m").await;
        assert_eq!((before.created, before.requests), (1, 1));
        counts(&engine, "n").await;
        for i in 0..4u8 {
            // 要求の段の途中で落とす。要求の並びも一緒に落ちる
            let r = Request::new(&engine, "m");
            if i % 2 == 0 {
                abandon(async move { r.request(4).await }, 3).await;
            } else {
                // 落ちるのは段のフューチャだけで、要求の並びは後から終わる（期限切れ）
                let r2 = r.clone();
                abandon(async move { r2.request(4).await }, 3).await;
                yield_now().await;
                drop(r);
            }
            // 落とした直後: コールバックはまだ走っている。別のモジュールと Wasm を使わない仕事は先に終わる
            let order = Rc::new(RefCell::new(Vec::new()));
            let (a, b) = (Arc::clone(&engine), Arc::clone(&engine));
            run(&order, "same", async move { counts(&a, "m").await });
            run(&order, "other module", async move { counts(&b, "n").await });
            run(&order, "no wasm", async {
                for _ in 0..20 {
                    yield_now().await;
                }
            });
            let order = done(&order, 3).await;
            assert_eq!(order[2], "same", "{order:?}");
        }
        let after = counts(&engine, "m").await;
        // 自分 + 前の 1 つ + 落とした 4 つ + その間の 4 つ。落とした要求の段も数えに残る
        assert_eq!((after.created, after.requests), (10, 10));
        assert_eq!(after.deleted, 9, "every context but this one is deleted");
        assert_eq!(after.configured, 1, "the instance is not recreated");
        assert_eq!(engine.pooled_instances("m"), 1);
    });
}

/// `future` を `turns` 回だけ進めて落とす。その前に終わったら真
async fn finished_within(future: impl Future, turns: usize) -> bool {
    let mut future = Box::pin(future);
    for _ in 0..turns {
        let finished =
            std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_ready()))
                .await;
        if finished {
            return true;
        }
        yield_now().await;
    }
    false
}

/// 途中で落とす: 続けて呼ぶ段（作成・要求・ログ・削除）のどの譲りで落としても、作った context は全部 1 回ずつ消え、
/// インスタンスは替わらない。同じインスタンスを次に使う続ける要求は、落とした要求のローカル応答・ヘッダを受け取らない
/// （B-1153: 段の結果はストアに在る）
#[test]
fn f425_a_chain_can_be_abandoned_at_every_yield() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        let mut created = counts(&engine, "m").await.created;
        let mut abandoned = 0u8;
        loop {
            let r = Request::new(&engine, "m");
            let finished =
                finished_within(async move { r.request(10).await }, abandoned as usize + 1);
            let finished = finished.await;
            // 落とした要求の次は続ける要求（数を読む要求はローカル応答を自分で置くので、残りを隠す）
            let next = Request::new(&engine, "m");
            match next.request(2).await {
                FilterResult::Continue { headers: got, .. } => {
                    assert_eq!(got, headers(2), "after {} turns", abandoned + 1);
                }
                FilterResult::LocalResponse(r) => panic!(
                    "the next request got a response ({}) after {} turns",
                    r.status_code,
                    abandoned + 1
                ),
            }
            next.log().await;
            let c = counts(&engine, "m").await;
            assert_eq!(c.configured, 1, "after {} turns", abandoned + 1);
            // 落とした 1 つと、続ける 1 つと、数を読む 1 つ（インスタンスが替わっていれば 1 から数え直す）
            created += 3;
            assert_eq!(c.created, created, "after {} turns", abandoned + 1);
            assert_eq!(c.created, c.requests, "after {} turns", abandoned + 1);
            assert_eq!(c.deleted + 1, c.created, "after {} turns", abandoned + 1);
            assert_eq!(c.logged, c.deleted, "after {} turns", abandoned + 1);
            if finished {
                break;
            }
            abandoned += 1;
            assert!(abandoned < 100, "the request must finish");
        }
        assert!(abandoned >= 6, "every phase yields: {abandoned}");
    });
}

/// 落とした要求の続きがインスタンスを返すのを列で待ち、空いたインスタンスの `chain_io` に前の段の持ち物が無いことを
/// 確かめる（次の要求が段を置き直す前に見る。B-1153）
async fn assert_nothing_left(engine: &FilterEngine) {
    let module = engine.get_module("m").unwrap();
    let resident = module.pool.resident(&module.configuration);
    let start = || -> Start { panic!("the instance must not be recreated") };
    let (slot, inst) = resident
        .checkout(&mut QueueWait::new(), start)
        .await
        .unwrap();
    let mut lease = Lease::resume_context(slot, inst, 0);
    let io = lease.chain();
    assert!(io.local.is_none(), "local response: {:?}", io.local);
    assert_eq!(io.upstream_headers, None, "upstream headers");
    assert!(
        io.log.headers.is_empty(),
        "log headers: {:?}",
        io.log.headers
    );
    assert!(!io.holds_results(), "body");
    lease.release();
}

/// 途中で落とす: ローカル応答を決めた要求の続きは、その応答をインスタンスに残さない
#[test]
fn b1153_an_abandoned_local_response_is_not_left_in_the_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        counts(&engine, "m").await;
        let r = Request::new(&engine, "m");
        abandon(async move { r.request(10).await }, 1).await;
        assert_nothing_left(&engine).await;
    });
}

/// 途中で落とす: 本文の段のエクスポートが無いモジュールの続きは、上流へ送るヘッダ（と本文）をインスタンスに残さない
#[test]
fn b1153_abandoned_upstream_headers_are_not_left_in_the_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let export = "(export \"proxy_on_request_body\")";
    assert!(MODULE.contains(export));
    let without_body = MODULE.replacen(export, "(export \"unused_on_request_body\")", 1);
    crate::runtime::block_on(async move {
        let engine = with_module(&without_body, |path| {
            engine(path, &["m"], true, FailurePolicy::FailClosed, 1)
        });
        counts(&engine, "m").await;
        let r = Request::new(&engine, "m");
        let abandoned = async move {
            r.engine
                .on_request_with_body(
                    &r.modules(),
                    &Arc::from("/"),
                    &Arc::from("POST"),
                    headers(4),
                    &Arc::from("127.0.0.1"),
                    bytes::Bytes::from_static(b"body"),
                    Some(&r.sessions),
                )
                .await
        };
        abandon(abandoned, 3).await;
        assert_nothing_left(&engine).await;
    });
}

/// 途中で落とす: ログの段に貸した応答ヘッダは、続きの後のインスタンスに残さない（段の並びと [`LogView`] は
/// `log_pooled` が置くのと同じ形）
#[test]
fn b1153_abandoned_log_headers_are_not_left_in_the_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        counts(&engine, "m").await;
        let module = engine.get_module("m").unwrap();
        let (slot, inst) = module
            .pool
            .resident(&module.configuration)
            .checkout_free()
            .unwrap();
        let lease = Lease::new_context(slot, inst, false);
        let id = lease.context_id;
        let steps = [
            Step::ContextCreate(id, 1),
            Step::RequestHeaders(id, 10, 1),
            Step::Log(id),
            Step::Delete(id),
        ];
        let log = LogView {
            status: 200,
            headers: headers(2),
        };
        let limits = super::metering::Limits::new(&WasmConfig {
            defaults: WasmDefaults {
                yield_interval_us: 1,
                ..Default::default()
            },
            metering: Some(Metering::Fuel),
            ..Default::default()
        });
        abandon(lease.call_chain(&steps, &limits, None, log), 1).await;
        assert_nothing_left(&engine).await;
    });
}

/// 手渡されたインスタンスを、待っていた要求がまだ受け取っていない間も、新しい要求は追い越さない（待たない道の
/// `checkout_free`・`take_free` は、空いているインスタンスだけを取る。B-1153）
#[test]
fn b1153_a_new_request_does_not_pass_a_handed_waiter() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let starts = Rc::new(Cell::new(0));
        let resident = pool.resident(&Arc::from(&b""[..]));
        let (slot, inst) = resident
            .checkout(&mut QueueWait::new(), || start(&starts, 0))
            .await
            .unwrap();
        let waker = Waker::noop();
        let mut waiter = Box::pin(slot.acquire());
        assert!(poll_with(&mut waiter, waker).is_pending());
        slot.release(inst);
        // 手渡した後、待っていた要求がまだ見ていない
        assert!(resident.checkout_free().is_none(), "a new context");
        assert!(slot.take_free().is_none(), "a later phase");
        let mut next = Box::pin(async {
            let mut wait = QueueWait::new();
            let r = resident.checkout(&mut wait, || start(&starts, 0)).await;
            r.map(|(_, inst)| inst)
        });
        assert!(poll_with(&mut next, waker).is_pending());
        let Poll::Ready(Some(inst)) = poll_with(&mut waiter, waker) else {
            panic!("the waiter must have the instance");
        };
        assert!(poll_with(&mut next, waker).is_pending());
        slot.release(inst);
        let Poll::Ready(Ok(inst)) = poll_with(&mut next, waker) else {
            panic!("the new request must have the instance");
        };
        slot.release(inst);
        assert_eq!(starts.get(), 1);
    });
}

/// 途中で落とす（Rust の SDK の実物）: SDK の表が作りかけのまま残らず（`RefCell` の借用・知らない context での panic が無い）、
/// 同じインスタンスで進む
#[test]
fn f425_the_rust_sdk_survives_abandoned_callbacks() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const FIXTURE: &str = "tests/fixtures/wasm/baseline_filter.wasm";
    if !std::path::Path::new(FIXTURE).exists() {
        eprintln!("wasm fixture missing; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = engine(FIXTURE, &["m"], true, FailurePolicy::FailClosed, 1);
        let get = |sessions: Rc<RequestSessions>| {
            let engine = Arc::clone(&engine);
            async move {
                engine
                    .on_request_headers_with_modules(
                        &[ModuleRef::from_name("m")],
                        &Arc::from("/baseline11?a=1"),
                        &Arc::from("GET"),
                        headers(10),
                        &Arc::from("127.0.0.1"),
                        true,
                        Some(&sessions),
                    )
                    .await
            }
        };
        // インスタンスを作る間の譲りを数えない
        get(Rc::default()).await;
        let mut turns = 1;
        let mut requests = 1;
        loop {
            let finished = finished_within(get(Rc::default()), turns).await;
            let FilterResult::LocalResponse(r) = get(Rc::default()).await else {
                panic!("expected a local response after {turns} turns");
            };
            requests += 2;
            let header = |name: &str| {
                let (_, v) = r
                    .headers
                    .iter()
                    .find(|(k, _)| k == name.as_bytes())
                    .unwrap();
                String::from_utf8_lossy(v).into_owned()
            };
            assert_eq!(r.status_code, 200, "after {turns} turns");
            assert_eq!(header("x-configure-count"), "1", "after {turns} turns");
            assert_eq!(header("x-instance-seq"), requests.to_string());
            if finished {
                break;
            }
            turns += 1;
            assert!(turns < 10_000, "the request must finish");
        }
        assert!(turns > 3, "the callbacks must yield: {turns}");
    });
}

/// 途中で落とす: ログと削除の段の途中で落ちた要求の context は、ちょうど 1 回だけ消える（2 度目の削除はモジュールが
/// トラップする）。落ちた後に要求の側がログの段をもう 1 度呼んでも、ログは 1 回
#[test]
fn f425_a_context_deleted_by_an_abandoned_callback_is_not_deleted_twice() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        for drop_first in [true, false] {
            let r = Request::new(&engine, "m");
            assert_eq!(outcome(r.request(8).await), Ok(8));
            let r2 = r.clone();
            abandon(async move { r2.log().await }, 3).await;
            if drop_first {
                // 要求の並びが先に終わる（消す予定に積まれた後で、タスクが消し終える）
                drop(r);
                counts(&engine, "m").await;
            } else {
                // タスクが先に消し終える
                counts(&engine, "m").await;
                r.log().await;
                drop(r);
            }
            assert_eq!(engine.pending_deletes("m"), 0);
            counts(&engine, "m").await;
        }
        let c = counts(&engine, "m").await;
        assert_eq!(c.configured, 1);
        assert_eq!((c.created, c.deleted, c.logged), (7, 6, 6));
    });
}

/// 途中で落とす: 並んでいる途中・`http_call` を待っている途中の要求が落ちても、インスタンスはほかの要求へ渡り続ける
#[test]
fn f425_waiting_requests_can_be_abandoned() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        counts(&engine, "m").await;
        // 並んでいる途中
        let order = Rc::new(RefCell::new(Vec::new()));
        let slow = Request::new(&engine, "m");
        run(&order, "slow", async move { slow.request(4).await });
        yield_now().await;
        let waiting = Request::new(&engine, "m");
        abandon(async move { waiting.request(2).await }, 3).await;
        let e = Arc::clone(&engine);
        run(&order, "next", async move { counts(&e, "m").await });
        assert_eq!(done(&order, 2).await, ["slow", "next"]);
        // `http_call` を待っている途中
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let parked = Request::new(&engine, "m");
        abandon(async move { parked.request(5).await }, 3).await;
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        counts(&engine, "m").await;
        let c = counts(&engine, "m").await;
        // 並んでいるうちに落ちた要求は context を作っていない
        assert_eq!((c.created, c.deleted, c.configured), (6, 5, 1));
    });
}

/// 並んでいる途中で落ちた要求は列から抜け、手渡されたインスタンスを受け取る前に落ちた要求は、次に待つ要求へ回す
#[test]
fn f425_a_handed_instance_is_passed_on_when_the_waiter_is_dropped() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let starts = Rc::new(Cell::new(0));
        let resident = pool.resident(&configuration);
        let (slot, inst) = resident
            .checkout(&mut QueueWait::new(), || start(&starts, 0))
            .await
            .unwrap();
        let mut first = Box::pin(slot.acquire());
        let mut second = Box::pin(slot.acquire());
        let mut third = Box::pin(slot.acquire());
        std::future::poll_fn(|cx| {
            for waiter in [&mut first, &mut second, &mut third] {
                assert!(waiter.as_mut().poll(cx).is_pending());
            }
            std::task::Poll::Ready(())
        })
        .await;
        drop(second);
        slot.release(inst);
        // 1 人目に手渡されている
        drop(first);
        assert!(third.await.is_some());
        assert_eq!(starts.get(), 1);
    });
}

/// `n` 人が抜ける順: 古い方から・新しい方から・ばらばら・作るフューチャを進める人（最後に見た人 → 引き継いだ先頭）が続けて抜ける
fn leaving_orders(n: usize) -> [(&'static str, Vec<usize>); 4] {
    // 7,919 は素数なので、全員に 1 回ずつ当たる
    let scattered = (0..n).map(|i| i * 7919 % n).collect();
    let drivers = std::iter::once(n - 1).chain(0..n - 1).collect();
    [
        ("oldest first", (0..n).collect()),
        ("newest first", (0..n).rev().collect()),
        ("scattered", scattered),
        ("drivers", drivers),
    ]
}

/// `future` を 1 回見る
fn poll_with<F: Future + ?Sized>(
    future: &mut std::pin::Pin<Box<F>>,
    waker: &Waker,
) -> Poll<F::Output> {
    future.as_mut().poll(&mut Context::from_waker(waker))
}

/// 過負荷のワーカーで並んだ全員が抜ける（切断）仕事は、どの順でも人数に比例し（列の長さの 2 乗にならない）、抜けた人の
/// 席は残らない
#[test]
fn f425_leaving_the_queue_does_not_depend_on_its_length() {
    const N: usize = 2_000;
    for (order, leaving) in leaving_orders(N) {
        let slot = InstanceSlot::for_test(Arc::from(&b""[..]));
        for round in 1..=3 {
            let mut waiting: Vec<_> = (0..N).map(|_| Some(Box::pin(slot.acquire()))).collect();
            for w in waiting.iter_mut().flatten() {
                assert!(poll_with(w, Waker::noop()).is_pending());
            }
            assert_eq!(slot.queue().queued, N);
            for &i in &leaving {
                waiting[i] = None;
            }
            let queue = slot.queue();
            assert_eq!((queue.queued, queue.seats), (0, N), "{order}");
            assert!(queue.visits <= 8 * N * round, "{order}: {queue:?}");
        }
    }
}

/// 並んだ全員がいっぺんに時間切れになる仕事も、人数に比例する
#[test]
fn f425_a_queue_that_times_out_at_once_is_linear() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const N: usize = 2_000;
        let slot = InstanceSlot::for_test(Arc::from(&b""[..]));
        let expired = futures::future::join_all((0..N).map(|_| async {
            let mut wait = QueueWait(Duration::from_millis(20));
            slot.lend(&mut wait).await.err()
        }))
        .await;
        assert_eq!(expired, vec![Some(NoInstance::Busy); N]);
        let queue = slot.queue();
        assert_eq!(queue.queued, 0);
        assert!(queue.seats <= N && queue.visits <= 12 * N, "{queue:?}");
    });
}

/// 先頭・途中・末尾の人が抜けても、インスタンスは残った人へ並んだ順に渡り、誰もいなくなれば空く
#[test]
fn f425_the_instance_skips_the_requests_that_left() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let starts = Rc::new(Cell::new(0));
        let resident = pool.resident(&Arc::from(&b""[..]));
        let (slot, mut inst) = resident
            .checkout(&mut QueueWait::new(), || start(&starts, 0))
            .await
            .unwrap();
        let mut waiting: Vec<_> = (0..6).map(|_| Some(Box::pin(slot.acquire()))).collect();
        let waker = Waker::noop();
        for w in waiting.iter_mut().flatten() {
            assert!(poll_with(w, waker).is_pending());
        }
        for i in [5, 0, 3] {
            waiting[i] = None;
        }
        for i in [1, 2, 4] {
            slot.release(inst);
            for (j, w) in waiting.iter_mut().enumerate().skip(i + 1) {
                if let Some(w) = w {
                    assert!(poll_with(w, waker).is_pending(), "{j} is behind {i}");
                }
            }
            let mut first = waiting[i].take().unwrap();
            inst = match poll_with(&mut first, waker) {
                Poll::Ready(Some(inst)) => inst,
                _ => panic!("{i} must have the instance"),
            };
        }
        slot.release(inst);
        assert_eq!(slot.queue().queued, 0);
        assert!(matches!(
            poll_with(&mut Box::pin(slot.acquire()), waker),
            Poll::Ready(Some(_))
        ));
        assert_eq!(starts.get(), 1);
    });
}

/// 起こされたら、自分の番号を送る
struct Woken(std::sync::mpsc::Sender<usize>, usize);

impl std::task::Wake for Woken {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(self.1);
    }
}

/// `ready` が立つまで終わらない、インスタンスを作るフューチャ（最後に進めた人だけを起こす）。終わると失敗する
#[derive(Clone, Default)]
struct SlowStart {
    ready: Rc<Cell<bool>>,
    polls: Rc<Cell<usize>>,
    waker: Rc<RefCell<Option<Waker>>>,
}

impl SlowStart {
    fn start(&self) -> Start {
        let s = self.clone();
        Box::pin(std::future::poll_fn(move |cx| {
            s.polls.set(s.polls.get() + 1);
            if s.ready.get() {
                return Poll::Ready(Err(anyhow::anyhow!("ready")));
            }
            *s.waker.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        }))
    }

    fn finish(&self) {
        self.ready.set(true);
        self.waker.borrow_mut().take().unwrap().wake();
    }
}

/// インスタンスを作っている間に待つ人が抜ける仕事も、人数に比例する: 抜ける人は、作るフューチャを進めている人のときだけ、
/// 1 人だけを起こして引き継ぐ
#[test]
fn f425_leaving_a_start_wakes_at_most_one_request() {
    const N: usize = 1_000;
    let pool = ResidentPool::for_test(false);
    for (order, leaving) in leaving_orders(N) {
        // 順ごとに別の組
        let resident = pool.resident(&Arc::from(order.as_bytes()));
        let slow = SlowStart::default();
        let (tx, woken) = std::sync::mpsc::channel();
        let wakers: Vec<Waker> = (0..N)
            .map(|i| Arc::new(Woken(tx.clone(), i)).into())
            .collect();
        let checkout = || async {
            let mut wait = QueueWait::new();
            resident.checkout(&mut wait, || slow.start()).await.is_ok()
        };
        let mut waiting: Vec<_> = (0..N).map(|_| Some(Box::pin(checkout()))).collect();
        for (w, waker) in waiting.iter_mut().flatten().zip(&wakers) {
            assert!(poll_with(w, waker).is_pending());
        }
        for &i in &leaving {
            waiting[i] = None;
            while let Ok(j) = woken.try_recv() {
                if let Some(w) = &mut waiting[j] {
                    assert!(poll_with(w, &wakers[j]).is_pending());
                }
            }
        }
        // 初めに 1 回ずつと、引き継ぎに 1 人 1 回まで
        assert!(slow.polls.get() <= 2 * N, "{order}: {}", slow.polls.get());
        let queue = resident.start_queue().expect("still starting");
        assert_eq!((queue.queued, queue.seats), (0, N), "{order}");
        assert!(queue.visits <= 12 * N, "{order}: {queue:?}");
    }
}

/// 作るフューチャを引き継いだ人が、進める前に落ちても、次の人が引き継ぐ。終わったら残りの全員が結果を受け取る
#[test]
fn f425_a_start_is_handed_over_until_it_is_finished() {
    let pool = ResidentPool::for_test(false);
    let resident = pool.resident(&Arc::from(&b""[..]));
    let slow = SlowStart::default();
    let (tx, woken) = std::sync::mpsc::channel();
    let wakers: Vec<Waker> = (0..4)
        .map(|i| Arc::new(Woken(tx.clone(), i)).into())
        .collect();
    let checkout = || async {
        let mut wait = QueueWait::new();
        let r = resident.checkout(&mut wait, || slow.start()).await;
        r.err().map(|e| e.root_cause().to_string())
    };
    let mut waiting: Vec<_> = (0..4).map(|_| Some(Box::pin(checkout()))).collect();
    for (w, waker) in waiting.iter_mut().flatten().zip(&wakers) {
        assert!(poll_with(w, waker).is_pending());
    }
    let next = || woken.try_iter().collect::<Vec<_>>();
    waiting[3] = None;
    assert_eq!(next(), [0]);
    waiting[0] = None;
    assert_eq!(next(), [1], "0 left before going on");
    let mut poll = |i: usize| poll_with(waiting[i].as_mut().unwrap(), &wakers[i]);
    assert!(poll(1).is_pending());
    slow.finish();
    assert_eq!(next(), [1]);
    let failed = || Poll::Ready(Some("ready".to_string()));
    assert_eq!(poll(1), failed());
    assert_eq!(next(), [2]);
    assert_eq!(poll(2), failed());
}

/// 1 つの空のモジュールのインスタンスを、`turns` 回譲ってから作る
fn start(starts: &Rc<Cell<u32>>, turns: usize) -> Start {
    starts.set(starts.get() + 1);
    Box::pin(async move {
        for _ in 0..turns {
            yield_now().await;
        }
        let config = WasmConfig::default();
        let engine = super::registry::ModuleRegistry::test_engine(&config);
        let module = wasmtime::Module::new(&engine, "(module)")?;
        let ctx = super::HttpContext::new(1, ModuleCapabilities::default());
        let mut store = wasmtime::Store::new(&engine, super::HostState::new(ctx));
        let instance = wasmtime::Instance::new_async(&mut store, &module, &[]).await?;
        let limits = super::metering::Limits::new(&config);
        Ok(PooledInstance::new(store, instance, &limits))
    })
}

/// 作っている途中で待つ要求が落ちても、作るのは 1 回: ほかに待つ要求が引き継ぎ、誰もいなければワーカーのタスクが終わらせる
#[test]
fn f425_an_abandoned_start_is_finished_once() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for others in [true, false] {
            let pool = ResidentPool::for_test(false);
            let configuration: Arc<[u8]> = Arc::from(&b""[..]);
            let starts = Rc::new(Cell::new(0));
            let checkout = || {
                let (resident, starts) = (pool.resident(&configuration), Rc::clone(&starts));
                async move {
                    let (slot, inst) = resident
                        .checkout(&mut QueueWait::new(), || start(&starts, 20))
                        .await
                        .unwrap();
                    slot.release(inst);
                }
            };
            let mut first = Box::pin(checkout());
            let order = Rc::new(RefCell::new(Vec::new()));
            std::future::poll_fn(|cx| {
                assert!(first.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            if others {
                run(&order, "second", checkout());
                yield_now().await;
            }
            drop(first);
            if others {
                done(&order, 1).await;
            }
            while pool.len() == 0 {
                yield_now().await;
            }
            checkout().await;
            assert_eq!(starts.get(), 1, "others: {others}");
        }
    });
}

/// 作れなかったら、待っていた要求の全員が失敗を受け取り、次の要求がまた作る
#[test]
fn f425_a_failed_start_fails_every_waiter_and_is_retried() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let failing = || -> Start {
            Box::pin(async {
                yield_now().await;
                Err(anyhow::anyhow!("no slot"))
            })
        };
        let (a, b) = (pool.resident(&configuration), pool.resident(&configuration));
        let (mut wait_a, mut wait_b) = (QueueWait::new(), QueueWait::new());
        let (a, b) = futures::join!(
            a.checkout(&mut wait_a, failing),
            b.checkout(&mut wait_b, failing)
        );
        for r in [a, b] {
            let e = r.err().expect("the start failed");
            assert!(format!("{e:#}").contains("no slot"), "{e:#}");
        }
        let starts = Rc::new(Cell::new(0));
        let r = pool.resident(&configuration);
        assert!(r
            .checkout(&mut QueueWait::new(), || start(&starts, 0))
            .await
            .is_ok());
    });
}

/// 1 つの失敗の及ぶ範囲: B のトラップで、同じインスタンスに context を持つ処理中の要求（A = `http_call` を待っている、
/// C = 段の間）は `failure_policy` に従い、モジュールは要求の段を見ていない context で呼ばれない。後から来る要求（D）と
/// 別のモジュール（E）は進む。使い回さないモジュールでは B だけが失敗する
#[test]
fn f425_a_trap_reaches_only_requests_in_that_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (reuse, policy) in [
            (true, FailurePolicy::FailClosed),
            (true, FailurePolicy::FailOpen),
            (true, FailurePolicy::FailReload),
            (false, FailurePolicy::FailClosed),
        ] {
            let what = format!("reuse: {reuse}, policy: {policy:?}");
            let open = policy == FailurePolicy::FailOpen;
            let engine = build(&["m", "n"], reuse, policy);
            counts(&engine, "n").await;
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            // A
            let a = Request::new(&engine, "m");
            let a_result = Rc::new(RefCell::new(None));
            let order = Rc::new(RefCell::new(Vec::new()));
            let (a2, a2_result) = (a.clone(), Rc::clone(&a_result));
            run(&order, "a", async move {
                *a2_result.borrow_mut() = Some(outcome(a2.request(5).await));
            });
            for _ in 0..5 {
                yield_now().await;
            }
            // C（A が待っている間に進む）
            let c = Request::new(&engine, "m");
            assert_eq!(outcome(c.request(2).await), Ok(2), "{what}");
            // B
            let b = Request::new(&engine, "m");
            let expected = if open { Ok(3) } else { Err(503) };
            assert_eq!(outcome(b.request(3).await), expected, "{what}");
            // D・E
            let d = counts(&engine, "m").await;
            assert_eq!((d.created, d.configured), (1, 1), "{what}");
            let e = Request::new(&engine, "n");
            assert_eq!(outcome(e.request(2).await), Ok(2), "{what}");
            // C の応答の段: 使い回さないモジュールは、いつも新しい context（このモジュールは 503）
            let expected = if open { Ok(2) } else { Err(503) };
            assert_eq!(outcome(c.response().await), expected, "{what}");
            // A の応答が届く
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            done(&order, 1).await;
            let expected = match (reuse, open) {
                (true, false) => Err(503),
                // ヘッダは元のまま
                _ => Ok(5),
            };
            assert_eq!(*a_result.borrow(), Some(expected), "{what}");
            a.log().await;
            c.log().await;
            // 失敗した要求のログの段・応答の段で、モジュールは呼ばれていない（呼べばトラップしてインスタンスが変わる）
            if reuse {
                let d = counts(&engine, "m").await;
                assert_eq!((d.created, d.deleted, d.logged), (2, 1, 1), "{what}");
            }
        }
    });
}

/// 失敗で捨てられたインスタンスは、要求ごとに 1 回だけ数える
#[cfg(feature = "metrics")]
#[test]
fn f425_a_lost_instance_is_counted_once_per_request() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "f425_lost_count";
        let engine = build(&[NAME], true, FailurePolicy::FailOpen);
        let c = Request::new(&engine, NAME);
        assert_eq!(outcome(c.request(2).await), Ok(2));
        let b = Request::new(&engine, NAME);
        assert_eq!(outcome(b.request(3).await), Ok(3));
        for r in [&c, &b] {
            assert_eq!(outcome(r.response().await), Ok(2));
            assert_eq!(outcome(r.response().await), Ok(2));
            r.log().await;
        }
        assert_eq!(failures(NAME, ANY, "instance_lost"), 1.0);
        assert_eq!(failures(NAME, ANY, "trap"), 1.0);
    });
}

/// どの段でも
#[cfg(feature = "metrics")]
const ANY: &str = "";

/// モジュール `filter` の、段 `phase` の理由 `reason` の失敗の数（`veil_wasm_failures_total`）
#[cfg(feature = "metrics")]
fn failures(filter: &str, phase: &str, reason: &str) -> f64 {
    failures_with(filter, phase, reason, ANY)
}

/// [`failures`] のうち、`action` のもの
#[cfg(feature = "metrics")]
fn failures_with(filter: &str, phase: &str, reason: &str, action: &str) -> f64 {
    crate::metrics::gather_metric_families()
        .into_iter()
        .filter(|(name, _)| name.ends_with("wasm_failures_total"))
        .flat_map(|(_, samples)| samples)
        .filter(|(labels, _)| {
            let has = |key: &str, value: &str| {
                value == ANY || labels.iter().any(|(k, v)| k == key && v == value)
            };
            has("filter", filter)
                && has("phase", phase)
                && has("reason", reason)
                && has("action", action)
        })
        .map(|(_, value)| value)
        .sum()
}

/// `http_call` を待つ間にインスタンスを返しても、CPU の上限は 1 つの要求の段を通して数える（待つ前と後の合計が上限を超えれば
/// 打ち切る）。待つ間にほかの要求が使った分は数えない
#[test]
fn f425_the_cpu_budget_survives_an_http_call() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for reuse in [true, false] {
            // 上限は 1 ms の燃料: インタープリタでも、実時間の上限（約 1 秒）より十分に先に当たる。6 割の間に数回譲る
            let engine = metered(MODULE, reuse, Metering::Fuel, 1, 100);
            // 6 割 + 6 割
            let a = Request::new(&engine, "m");
            assert_eq!(outcome(a.request(6).await), Err(503), "reuse: {reuse}");
            // 断ったのは CPU の上限（実時間の上限ではない）
            let trap = LAST_TRAP.with(Cell::take);
            assert_eq!(trap, Some(wasmtime::Trap::OutOfFuel), "reuse: {reuse}");
            // 待つ間に別の要求が 6 割を使う
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            let order = Rc::new(RefCell::new(Vec::new()));
            let a = Request::new(&engine, "m");
            run(&order, "a", async move {
                // 要求の中身（ヘッダの数）も context も、待つ間に進んだ要求のものと混ざらない
                assert_eq!(outcome(a.request(5).await), Ok(5));
                assert_eq!(outcome(a.response().await).is_ok(), reuse);
            });
            for _ in 0..5 {
                yield_now().await;
            }
            for _ in 0..2 {
                let b = Request::new(&engine, "m");
                assert_eq!(outcome(b.request(7).await), Ok(7), "reuse: {reuse}");
            }
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            done(&order, 1).await;
        }
    });
}

/// 終わった要求の後始末（`proxy_on_delete`）のトラップは、次に来た新しい要求の失敗にならない（作り直して進む）
#[test]
fn f425_a_failed_cleanup_does_not_fail_a_new_request() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        let r = Request::new(&engine, "m");
        assert_eq!(outcome(r.request(9).await), Ok(9));
        drop(r);
        assert_eq!(engine.pending_deletes("m"), 1);
        let c = counts(&engine, "m").await;
        assert_eq!((c.created, c.configured), (1, 1));
    });
}

/// context の ID を使い切ったインスタンスは静かに替わる: 処理中の要求は前のインスタンスで終わりまで進み、次の要求は新しい
/// インスタンスを使う。`fail_reload` の作り直しも同じ（失敗したのは別のインスタンス）
#[test]
fn f425_a_retired_instance_serves_its_requests_to_the_end() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for ids in [true, false] {
            let engine = build(&["m"], true, FailurePolicy::FailReload);
            let a = Request::new(&engine, "m");
            assert_eq!(outcome(a.request(2).await), Ok(2));
            if ids {
                engine.set_next_context_id("m", i32::MAX - 1);
            } else {
                engine.reload_instances("m");
            }
            let c = counts(&engine, "m").await;
            assert_eq!((c.created, c.configured), (1, 1), "ids: {ids}");
            assert_eq!(outcome(a.response().await), Ok(2), "ids: {ids}");
            a.log().await;
            assert_eq!(engine.pooled_instances("m"), 1, "ids: {ids}");
        }
    });
}

/// 死んだ枠は待っている人を全員起こし、以後は誰にも貸さない
#[test]
fn f425_a_discarded_slot_wakes_every_waiter() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let slot = InstanceSlot::for_test(Arc::from(&b""[..]));
        let order = Rc::new(RefCell::new(Vec::new()));
        for name in ["a", "b"] {
            let slot = Rc::clone(&slot);
            run(&order, name, async move {
                assert!(slot.acquire().await.is_none());
            });
        }
        yield_now().await;
        slot.discard();
        assert_eq!(done(&order, 2).await, ["a", "b"]);
        assert!(slot.acquire().await.is_none());
    });
}

/// 列で待つ要求 × トラップ: 走っているコールバックがトラップしたら、並んでいた新しい要求が作り直して進み、次の要求も同じ
/// インスタンスを使う（`fail_reload` でも作り直しは 1 回）
#[test]
fn f425_a_trap_recreates_the_instance_once_for_the_waiting_requests() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for policy in [FailurePolicy::FailClosed, FailurePolicy::FailReload] {
            let engine = build(&["m"], true, policy);
            counts(&engine, "m").await;
            let order = Rc::new(RefCell::new(Vec::new()));
            let b = Request::new(&engine, "m");
            run(&order, "b", async move {
                assert_eq!(outcome(b.request(13).await), Err(503));
            });
            turns(3).await;
            let d = Request::new(&engine, "m");
            run(&order, "d", async move {
                assert_eq!(outcome(d.request(2).await), Ok(2));
            });
            assert_eq!(done(&order, 2).await, ["b", "d"], "{policy:?}");
            // もう 1 度作り直していれば、1 から数え直す
            let e = counts(&engine, "m").await;
            assert_eq!((e.created, e.configured), (2, 1), "{policy:?}");
            let reloads = u64::from(policy == FailurePolicy::FailReload);
            assert_eq!(engine.pool_generation("m"), reloads, "{policy:?}");
        }
    });
}

/// 途中で落とす × トラップ: 落ちた要求のコールバックがトラップしたら、`abandoned` で 1 回数え、並んでいた要求が作り直して
/// 進む（作り直しは 1 回）。そのインスタンスに context を持つ処理中の要求は `failure_policy` に従う
#[cfg(feature = "metrics")]
#[test]
fn f425_an_abandoned_callback_can_trap() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (name, policy) in [
            ("f425_abandoned_closed", FailurePolicy::FailClosed),
            ("f425_abandoned_reload", FailurePolicy::FailReload),
        ] {
            let count = |phase, reason| failures(name, phase, reason);
            let before = (
                count("abandoned", "trap"),
                count("response_headers", "instance_lost"),
                count(ANY, ANY),
            );
            let engine = build(&[name], true, policy);
            counts(&engine, name).await;
            let c = Request::new(&engine, name);
            assert_eq!(outcome(c.request(2).await), Ok(2), "{name}");
            let b = Request::new(&engine, name);
            abandon(async move { b.request(13).await }, 3).await;
            let order = Rc::new(RefCell::new(Vec::new()));
            let d = Request::new(&engine, name);
            run(&order, "d", async move {
                assert_eq!(outcome(d.request(2).await), Ok(2));
            });
            done(&order, 1).await;
            let e = counts(&engine, name).await;
            assert_eq!((e.created, e.configured), (2, 1), "{name}");
            assert_eq!(outcome(c.response().await), Err(503), "{name}");
            let after = (
                count("abandoned", "trap"),
                count("response_headers", "instance_lost"),
                count(ANY, ANY),
            );
            let added = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
            assert_eq!(added, (1.0, 1.0, 2.0), "{name}");
            let reloads = u64::from(policy == FailurePolicy::FailReload);
            assert_eq!(engine.pool_generation(name), reloads, "{name}");
        }
    });
}

/// 途中で落とす: `http_call` の応答が来た後、インスタンスの列で待つ途中と、応答のコールバックの途中で要求が落ちても、
/// インスタンスは替わらず、context は全部消える（要求の並びの無い呼び出しも）
#[test]
fn f425_requests_can_be_abandoned_after_the_http_call_response() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for scoped in [true, false] {
            let engine = build(&["m"], true, FailurePolicy::FailClosed);
            counts(&engine, "m").await;
            let request = |n| {
                let r = Request::new(&engine, "m");
                async move { r.request_in(n, scoped.then_some(&*r.sessions)).await }
            };
            // 応答は来たが、別の要求が長く走っている
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            let mut waiting = Box::pin(request(5));
            advance(&mut waiting, 3).await;
            let order = Rc::new(RefCell::new(Vec::new()));
            let slow = Request::new(&engine, "m");
            run(&order, "slow", async move { slow.request(4).await });
            turns(3).await;
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            advance(&mut waiting, 5).await;
            drop(waiting);
            assert_eq!(done(&order, 1).await, ["slow"]);
            // 応答のコールバックが長く走っている
            abandon(request(14), 3).await;
            counts(&engine, "m").await;
            let c = counts(&engine, "m").await;
            // 受け取った応答は、コールバックを始めた 1 つだけ（終わりまで走った）
            assert_eq!(
                (c.created, c.deleted, c.configured, c.later),
                (6, 5, 1, 1),
                "scoped: {scoped}"
            );
        }
    });
}

/// 途中で落とす: 応答ヘッダ・要求と応答の本文の段の途中で落ちても、段は終わりまで走り、context は残る（ログの段は同じ
/// context で 1 回だけ呼べる。呼ばなければ、要求の並びの終わりに消える）
#[test]
fn f425_later_phases_can_be_abandoned() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        let mut before = counts(&engine, "m").await;
        for phase in [
            Phase::ResponseHeaders,
            Phase::RequestBody,
            Phase::ResponseBody,
        ] {
            for log in [true, false] {
                let what = format!("{phase:?}, log: {log}");
                let r = Request::new(&engine, "m");
                assert_eq!(outcome(r.request(2).await), Ok(2), "{what}");
                let r2 = r.clone();
                abandon(async move { r2.slow(phase).await }, 3).await;
                if log {
                    r.log().await;
                }
                drop(r);
                let c = counts(&engine, "m").await;
                assert_eq!(c.configured, 1, "{what}");
                assert_eq!(c.created, before.created + 2, "{what}");
                assert_eq!(c.deleted + 1, c.created, "{what}");
                assert_eq!(c.later, before.later + 1, "{what}");
                // 前に数を読んだ要求のログと、この要求のログ
                assert_eq!(c.logged, before.logged + 1 + u8::from(log), "{what}");
                before = c;
            }
        }
    });
}

/// 途中で落とす: 要求の並びの無い呼び出し（context は段の終わりに消える）も、どの譲りで落としても context は 1 回だけ消え、
/// インスタンスは替わらない
#[test]
fn f425_a_one_shot_context_can_be_abandoned_at_every_yield() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        let mut created = counts(&engine, "m").await.created;
        let mut turns = 1;
        loop {
            let r = Request::new(&engine, "m");
            let request = async move { r.request_in(10, None).await };
            let finished = finished_within(request, turns).await;
            let c = counts(&engine, "m").await;
            created += 2;
            assert_eq!(c.configured, 1, "after {turns} turns");
            assert_eq!(c.created, created, "after {turns} turns");
            assert_eq!(c.requests, created, "after {turns} turns");
            assert_eq!(c.deleted + 1, created, "after {turns} turns");
            if finished {
                break;
            }
            turns += 1;
            assert!(turns < 100, "the request must finish");
        }
        assert!(turns > 4, "every phase yields: {turns}");
    });
}

/// 途中で落とす: 既定の計り方（`clock`）の譲りで落ちたコールバックも、終わりまで走る
#[test]
fn f425_an_abandoned_callback_finishes_with_the_clock_metering() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "f425_clock";
    let module = busy_until_marked();
    let finish = |yes: bool| mark(NAME, yes);
    crate::runtime::block_on(async move {
        // 印が立つまでに CPU の上限に当たらない
        let defaults = WasmDefaults {
            max_execution_time_ms: 10_000,
            ..Default::default()
        };
        let engine = with_module(&module, |path| {
            let policy = FailurePolicy::FailClosed;
            engine_metered(path, &[NAME], true, policy, defaults, Metering::Clock)
        });
        counts(&engine, NAME).await;
        for i in 1..=2u8 {
            finish(false);
            let r = Request::new(&engine, NAME);
            abandon(async move { r.request(17).await }, 1).await;
            finish(true);
            let c = counts(&engine, NAME).await;
            assert_eq!((c.created, c.requests), (1 + 2 * i, 1 + 2 * i));
            assert_eq!((c.deleted, c.configured), (2 * i, 1));
        }
    });
}

/// 並んでいる間に context の ID を使い切ったら、並んでいた要求は新しいインスタンスで進み、前の要求は前のインスタンスで
/// 終わりまで進む
#[test]
fn f425_context_ids_can_run_out_while_requests_wait() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        counts(&engine, "m").await;
        engine.set_next_context_id("m", i32::MAX - 2);
        let order = Rc::new(RefCell::new(Vec::new()));
        let last = Request::new(&engine, "m");
        let last2 = last.clone();
        run(&order, "last", async move {
            assert_eq!(outcome(last2.request(4).await), Ok(4));
        });
        turns(3).await;
        let waiting = Request::new(&engine, "m");
        run(&order, "waiting", async move {
            assert_eq!(outcome(waiting.request(2).await), Ok(2));
        });
        assert_eq!(done(&order, 2).await, ["last", "waiting"]);
        let c = counts(&engine, "m").await;
        assert_eq!((c.created, c.configured), (2, 1));
        assert_eq!(outcome(last.response().await), Ok(2));
        last.log().await;
    });
}

/// ワーカーの終わり: 空いているインスタンス・並んでいる途中・`http_call` を待つ途中・落ちた後に引き継いだ途中・作っている途中の
/// どれが残っていても、スレッドローカルの破棄より前に全部手放す（`block_on` は譲りながら走るタスクが残る間は戻らないことが
/// あるので、中で落とす）
#[test]
fn f425_a_worker_can_end_with_requests_in_flight() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let engine = with_module(&slow_start(3000), |path| {
        engine(
            path,
            &["m", "n", "idle"],
            true,
            FailurePolicy::FailClosed,
            1,
        )
    });
    let shared = Arc::clone(&engine);
    std::thread::spawn(move || {
        let worker = Arc::clone(&shared);
        crate::runtime::block_on(async move {
            let request = |module, n| {
                let r = Request::new(&worker, module);
                async move { r.request(n).await }
            };
            let order = Rc::new(RefCell::new(Vec::new()));
            counts(&worker, "m").await;
            counts(&worker, "idle").await;
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            run(&order, "waits for the call", request("m", 5));
            turns(3).await;
            abandon(request("m", 4), 3).await;
            run(&order, "waits for the instance", request("m", 2));
            run(&order, "waits for the start", request("n", 2));
            turns(1).await;
            assert!(order.borrow().is_empty(), "{order:?}");
            assert_eq!(worker.pooled_instances("n"), 0);
            crate::runtime::shutdown_thread();
            assert_eq!(worker.pooled_instances("idle"), 1);
            super::resident::release_local();
        });
        // 空いていたインスタンスも残らない
        assert_eq!(shared.pooled_instances("idle"), 0);
        assert_eq!(shared.pooled_instances("m"), 0);
        // 残ったタスクは全部落ちている
        assert_eq!(Arc::strong_count(&shared), 2);
    })
    .join()
    .unwrap();
}

/// [`busy_until_marked`] のエンジン（`names` の印は下ろしてある）。印が立つまでに CPU の上限に当たらない
fn busy_engine(names: &[&str]) -> Arc<FilterEngine> {
    for name in names {
        mark(name, false);
    }
    let defaults = WasmDefaults {
        max_execution_time_ms: 10_000,
        ..Default::default()
    };
    with_module(&busy_until_marked(), |path| {
        let policy = FailurePolicy::FailClosed;
        engine_metered(path, names, true, policy, defaults, Metering::Clock)
    })
}

/// コールバックの途中の要求と、空いているインスタンスを残して主の Future が終わっても・panic しても、後片付けを呼ばない
/// スレッドは普通に終わり、何も残らない（B-1152。以前の reactor は、スレッドローカルの破棄の中で要求が落ち、`Running` の
/// Drop の `spawn` でプロセスごと abort した）
#[test]
fn b1152_a_thread_can_end_with_a_callback_in_flight() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "b1152_in_flight";
    const IDLE: &str = "b1152_idle";
    let engine = busy_engine(&[NAME, IDLE]);
    for panics in [false, true] {
        let worker = Arc::clone(&engine);
        std::thread::spawn(move || {
            let main = async move {
                counts(&worker, NAME).await;
                counts(&worker, IDLE).await;
                let r = Request::new(&worker, NAME);
                let started = Rc::new(Cell::new(false));
                let running = Rc::clone(&started);
                crate::runtime::spawn(async move {
                    let mut request = Box::pin(async move { r.request(17).await });
                    advance(&mut request, 1).await;
                    running.set(true);
                    request.await;
                });
                while !started.get() {
                    yield_now().await;
                }
                assert!(!panics, "the main future fails (expected by this test)");
            };
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::runtime::block_on(main)
            }));
            assert_eq!(ended.is_err(), panics);
        })
        .join()
        .expect("the thread ends normally");
        assert_eq!(Arc::strong_count(&engine), 1, "panics: {panics}");
    }
}

/// `make` が途中まで進めた要求を、スレッドローカルの破棄の中で落とす。実行器の状態はもう無く、ドライバはまだ在る（破棄は初めて使った順の
/// 逆: 実行器 → 保持 → ドライバ）
fn drop_after_the_executor<R, M>(name: &'static str, make: impl FnOnce() -> M + Send + 'static)
where
    R: Future + 'static,
    M: Future<Output = Option<R>> + 'static,
{
    use crate::runtime::exit_order::{leave_at_thread_exit, touch_holder, Order};
    leave_at_thread_exit(name, Order::InMake, move || {
        #[cfg(veil_rt_uring)]
        crate::runtime::executor::init_ring(8, 0).expect("io_uring");
        #[cfg(veil_rt_reactor)]
        crate::runtime::executor::init_reactor().expect("reactor");
        touch_holder();
        crate::runtime::block_on(make())
    });
}

/// 実行器の状態が先に破棄された後で要求が落ちても、コールバックの続きを渡そうとして panic しない（B-1152）
#[test]
fn b1152_a_callback_can_be_dropped_after_the_executor() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "b1152_after_the_executor";
    let engine = busy_engine(&[NAME]);
    let worker = Arc::clone(&engine);
    drop_after_the_executor(NAME, move || async move {
        counts(&worker, NAME).await;
        let r = Request::new(&worker, NAME);
        let mut request = Box::pin(async move { r.request(17).await });
        advance(&mut request, 1).await;
        Some(request)
    });
    assert_eq!(Arc::strong_count(&engine), 1);
}

/// 同じく、インスタンスを作っている途中の要求（[`super::resident`] の `WaitStart` の Drop。B-1152）
#[test]
fn b1152_a_start_can_be_dropped_after_the_executor() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let engine = with_module(&slow_start(3000), |path| {
        engine(path, &["m"], true, FailurePolicy::FailClosed, 1)
    });
    let worker = Arc::clone(&engine);
    drop_after_the_executor("b1152_start_after_the_executor", move || async move {
        let r = Request::new(&worker, "m");
        let mut request = Box::pin(async move { r.request(2).await });
        advance(&mut request, 3).await;
        assert_eq!(worker.pooled_instances("m"), 0);
        Some(request)
    });
    assert_eq!(Arc::strong_count(&engine), 1);
}

/// ほかの要求の片付けのトラップが続いて、作り直しの上限に達した要求（`fail_open`）の以後の段は、要求の段を見ていない
/// context で呼ばれない
#[cfg(feature = "metrics")]
#[test]
fn f425_a_request_out_of_cleanup_retries_is_marked_lost() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "f425_cleanup_retries";
    let count = |phase, reason| failures(NAME, phase, reason);
    let exhausted = count("request_headers", "instance_lost");
    let unseen = count("response_headers", "trap");
    for spin in [500, 700, 900, 1100, 1300, 1500, 1700, 1900, 2100, 2300] {
        crate::runtime::block_on(async move {
            let engine = with_module(&slow_start(spin), |path| {
                engine(path, &[NAME], true, FailurePolicy::FailOpen, 1)
            });
            // 削除の段でトラップする要求を続ける
            let trapping = || async {
                for _ in 0..12 {
                    let r = Request::new(&engine, NAME);
                    r.request(9).await;
                    drop(r);
                    yield_now().await;
                }
            };
            let x = Request::new(&engine, NAME);
            let (_, r) = futures::join!(trapping(), async {
                yield_now().await;
                x.request(2).await
            });
            assert_eq!(outcome(r), Ok(2));
            assert_eq!(x.sessions.len(), 1, "spin: {spin}");
            // 新しい context で呼べば、モジュールがトラップする
            assert_eq!(outcome(x.response().await), Ok(2));
        });
    }
    assert_eq!(count("response_headers", "trap"), unseen);
    assert!(
        count("request_headers", "instance_lost") > exhausted,
        "no request ran out of retries"
    );
}

/// ログ・削除の段のトラップは、その段の失敗として 1 回数える（インスタンスが捨てられ、処理中のほかの要求が
/// `instance_lost` になる原因）
#[cfg(feature = "metrics")]
#[test]
fn f425_a_trap_while_logging_or_deleting_is_counted() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "f425_log_delete";
    /// トラップを起こす呼び方
    #[derive(Clone, Copy, Debug)]
    enum Call {
        /// 続いた要求のログの段
        Log(usize),
        /// ローカル応答（ログ・削除の段を続けて呼ぶ）
        Local(usize),
        /// 要求の並びの無い呼び出し
        OneShot,
        /// ログの段まで行かずに終わった要求の、次の要求での片付け
        Cleanup,
        /// 同じで、次に使うのが処理中の要求
        CleanupInFlight,
    }
    crate::runtime::block_on(async {
        let engine = build(&[NAME], true, FailurePolicy::FailClosed);
        for (call, phase) in [
            (Call::Log(12), "log"),
            (Call::Log(9), "delete"),
            (Call::Local(15), "log"),
            (Call::Local(16), "delete"),
            (Call::OneShot, "delete"),
            (Call::Cleanup, "delete"),
            (Call::CleanupInFlight, "delete"),
        ] {
            let count = || {
                [
                    (phase, "trap"),
                    (ANY, "trap"),
                    ("response_headers", "instance_lost"),
                    (ANY, ANY),
                ]
                .map(|(phase, reason)| failures(NAME, phase, reason))
            };
            let before = count();
            let in_flight = Request::new(&engine, NAME);
            assert_eq!(outcome(in_flight.request(2).await), Ok(2), "{call:?}");
            let r = Request::new(&engine, NAME);
            match call {
                Call::Log(n) => {
                    assert_eq!(outcome(r.request(n).await), Ok(n), "{call:?}");
                    r.log().await;
                }
                Call::Local(n) => {
                    // 決めた応答は変わらない
                    assert_eq!(outcome(r.request(n).await), Err(200), "{call:?}");
                }
                Call::OneShot => {
                    assert_eq!(outcome(r.request_in(9, None).await), Ok(9), "{call:?}");
                }
                Call::Cleanup | Call::CleanupInFlight => {
                    assert_eq!(outcome(r.request(9).await), Ok(9), "{call:?}");
                    drop(r);
                }
            }
            if !matches!(call, Call::CleanupInFlight) {
                let next = Request::new(&engine, NAME);
                assert_eq!(outcome(next.request(2).await), Ok(2), "{call:?}");
            }
            assert_eq!(outcome(in_flight.response().await), Err(503), "{call:?}");
            let after = count();
            let added: Vec<f64> = after.iter().zip(before).map(|(a, b)| a - b).collect();
            assert_eq!(added, [1.0, 1.0, 1.0, 2.0], "{call:?}");
        }
    });
}

/// 使い回さないモジュールのログの段のトラップも数える（要求の段を見ていない context のログの段は、いつもトラップする）
#[cfg(feature = "metrics")]
#[test]
fn f425_a_trap_while_logging_is_counted_without_instance_reuse() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "f425_log_fresh";
        let before = failures(NAME, "log", "trap");
        let engine = build(&[NAME], false, FailurePolicy::FailClosed);
        let r = Request::new(&engine, NAME);
        assert_eq!(outcome(r.request(2).await), Ok(2));
        r.log().await;
        assert_eq!(failures(NAME, "log", "trap") - before, 1.0);
    });
}

/// ローカル応答を決めた後に自分でトラップした要求は、決めた応答を返し、自分の段の `trap` として 1 回だけ数える（ほかの要求の
/// 失敗の `instance_lost` ではない）
#[cfg(feature = "metrics")]
#[test]
fn f425_a_trap_after_a_local_response_is_counted_as_a_trap() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (name, reuse) in [("f425_local_trap", true), ("f425_local_trap_fresh", false)] {
            let count = |phase, reason| failures(name, phase, reason);
            let before = (
                count("request_headers", "trap"),
                count(ANY, "instance_lost"),
            );
            let engine = build(&[name], reuse, FailurePolicy::FailClosed);
            let r = Request::new(&engine, name);
            assert_eq!(outcome(r.request(11).await), Err(403), "{name}");
            r.log().await;
            let after = (
                count("request_headers", "trap"),
                count(ANY, "instance_lost"),
            );
            assert_eq!(
                (after.0 - before.0, after.1 - before.1),
                (1.0, 0.0),
                "{name}"
            );
        }
    });
}

/// 塞がっているインスタンスを待つ時間の上限を超えた要求は、`failure_policy` によらず断り（`fail_open` でも素通ししない）、
/// 以後の段でモジュールを呼ばず、前の段の context を消す。ログの段は、呼ばずに数える。インスタンスは替わらない
#[cfg(feature = "metrics")]
#[test]
fn b1065_a_request_that_waits_too_long_is_rejected_whatever_the_policy() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    /// 待つ段
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Wait {
        New,
        ResponseHeaders,
        RequestBody,
        ResponseBody,
        /// `http_call` の応答の後（要求の並びの在る・無い）
        Call(bool),
        Log,
    }
    let body_outcome = |r: super::BodyFilterResult| match r {
        super::BodyFilterResult::Continue { body } => Ok(body.len()),
        super::BodyFilterResult::LocalResponse(r) => Err(r.status_code),
    };
    crate::runtime::block_on(async move {
        let _limit = ShortQueueWait::new(Duration::from_millis(20));
        for (name, policy) in [
            ("b1065_closed", FailurePolicy::FailClosed),
            ("b1065_open", FailurePolicy::FailOpen),
            ("b1065_reload", FailurePolicy::FailReload),
        ] {
            let engine = build(&[name], true, policy);
            let mut before = counts(&engine, name).await;
            for (wait, phase, action) in [
                (Wait::New, "request_headers", "rejected"),
                (Wait::ResponseHeaders, "response_headers", "rejected"),
                (Wait::RequestBody, "request_body", "rejected"),
                (Wait::ResponseBody, "response_body", "rejected"),
                (Wait::Call(true), "request_headers", "rejected"),
                (Wait::Call(false), "request_headers", "rejected"),
                (Wait::Log, "log", "continued"),
            ] {
                let what = format!("{policy:?}, {wait:?}");
                let count = || {
                    (
                        failures_with(name, phase, "queue_wait", action),
                        failures(name, ANY, ANY),
                    )
                };
                let counted = count();
                let r = Request::new(&engine, name);
                let mut call = None;
                match wait {
                    Wait::New => {}
                    Wait::Call(scoped) => {
                        HOLD_HTTP_CALLS.with(|h| h.set(true));
                        let r = r.clone();
                        let mut f = Box::pin(async move {
                            r.request_in(5, scoped.then_some(&*r.sessions)).await
                        });
                        advance(&mut f, 3).await;
                        call = Some(f);
                    }
                    _ => assert_eq!(outcome(r.request(2).await), Ok(2), "{what}"),
                }
                // 途中まで走って、返さない
                let slow = Request::new(&engine, name);
                let mut slow = Box::pin(async move { slow.request(4).await });
                advance(&mut slow, 3).await;
                HOLD_HTTP_CALLS.with(|h| h.set(false));
                let started = std::time::Instant::now();
                let (modules, body) = (r.modules(), bytes::Bytes::from_static(b"body"));
                let sessions = Some(&*r.sessions);
                let result = match wait {
                    Wait::New => outcome(r.request(2).await),
                    Wait::ResponseHeaders => outcome(r.response().await),
                    Wait::RequestBody => body_outcome(
                        engine
                            .on_request_body_with_modules(&modules, body, true, None, sessions)
                            .await,
                    ),
                    Wait::ResponseBody => body_outcome(
                        engine
                            .on_response_body_with_modules(&modules, body, true, sessions)
                            .await,
                    ),
                    Wait::Call(_) => outcome(call.take().unwrap().await),
                    Wait::Log => {
                        r.log().await;
                        Err(503)
                    }
                };
                assert_eq!(result, Err(503), "{what}");
                assert!(started.elapsed() >= Duration::from_millis(19), "{what}");
                // 以後の段は、塞がっているインスタンスを待たない（呼ばない）
                if !matches!(wait, Wait::Log | Wait::Call(false)) {
                    let open = policy == FailurePolicy::FailOpen;
                    let expected = if open { Ok(2) } else { Err(503) };
                    assert_eq!(outcome(r.response().await), expected, "{what}");
                    r.log().await;
                }
                drop(r);
                assert_eq!(outcome(slow.await), Ok(4), "{what}");
                let c = counts(&engine, name).await;
                assert_eq!((c.configured, engine.pool_generation(name)), (1, 0));
                assert_eq!(c.deleted + 1, c.created, "{what}");
                // 走っていた要求と数を読む要求。待っていた要求は、待つ前の段の分だけ
                let created = 2 + u8::from(wait != Wait::New);
                assert_eq!(c.created, before.created + created, "{what}");
                assert_eq!(c.requests, c.created, "{what}");
                assert_eq!(c.later, before.later, "{what}");
                // 前に数を読んだ要求のログだけ
                assert_eq!(c.logged, before.logged + 1, "{what}");
                before = c;
                let added = count();
                let added = (added.0 - counted.0, added.1 - counted.1);
                assert_eq!(added, (1.0, 1.0), "{what}");
            }
        }
    });
}

/// 時間切れになった人は列から抜け、後ろの人が起こし忘れなく進む。時間切れと手渡しが重なったら、手渡しが勝つ
#[test]
fn b1065_a_handoff_wins_over_the_time_limit() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let starts = Rc::new(Cell::new(0));
        let resident = pool.resident(&configuration);
        let (slot, inst) = resident
            .checkout(&mut QueueWait::new(), || start(&starts, 0))
            .await
            .unwrap();
        let short = || QueueWait(Duration::from_millis(10));
        let (mut a, mut b, mut c) = (short(), short(), QueueWait(Duration::from_secs(60)));
        let mut expired = Box::pin(slot.lend(&mut a));
        let mut handed = Box::pin(slot.lend(&mut b));
        let mut last = Box::pin(slot.lend(&mut c));
        std::future::poll_fn(|cx| {
            for waiter in [&mut expired, &mut handed, &mut last] {
                assert!(waiter.as_mut().poll(cx).is_pending());
            }
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(expired.await.err(), Some(NoInstance::Busy));
        // 2 人目も時間切れになっているが、まだ見ていない
        crate::runtime::time::sleep(Duration::from_millis(20)).await;
        slot.release(inst);
        let inst = handed.await.expect("the handoff wins");
        slot.release(inst);
        assert!(last.await.is_ok());
        assert_eq!(starts.get(), 1);
    });
}

/// 並んでいる間にインスタンスが捨てられて並び直しても、待てる時間は延びない
#[test]
fn b1065_queueing_again_does_not_extend_the_limit() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let slot = InstanceSlot::for_test(Arc::from(&b""[..]));
        let limit = Duration::from_secs(60);
        let waited = Duration::from_millis(20);
        let mut wait = QueueWait(limit);
        let (r, ()) = futures::join!(slot.lend(&mut wait), async {
            crate::runtime::time::sleep(waited).await;
            slot.discard();
        });
        assert_eq!(r.err(), Some(NoInstance::Lost));
        assert!(wait.0 <= limit - waited, "{:?}", wait.0);
        assert!(wait.0 > Duration::ZERO);
    });
}

/// インスタンスを作っている間の待ちは、列で待つ時間の上限に数えない（重い `on_configure` のモジュールが、作り直しのたびに
/// 503 にならない）
#[test]
fn b1065_waiting_for_the_startup_is_not_limited() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let pool = ResidentPool::for_test(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let starts = Rc::new(Cell::new(0));
        let slow_start = || -> Start {
            let ready = start(&starts, 0);
            Box::pin(async move {
                crate::runtime::time::sleep(Duration::from_millis(100)).await;
                ready.await
            })
        };
        let checkout = || async {
            let mut wait = QueueWait(Duration::from_millis(10));
            let resident = pool.resident(&configuration);
            let (slot, inst) = resident.checkout(&mut wait, slow_start).await?;
            slot.release(inst);
            anyhow::Ok(())
        };
        let (a, b) = futures::join!(checkout(), checkout());
        assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
        assert_eq!(starts.get(), 1);
    });
}

/// 列で待つ時間は、実行器の粗い時計の古さによらない（走れるタスクの尽きないワーカーでは 1 秒ほど古いことがある。その分を
/// 引くと、待ち始めてすぐに断る）
#[test]
fn b1065_the_queue_wait_does_not_depend_on_the_coarse_clock() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        counts(&engine, "m").await;
        stall(Duration::from_millis(1100));
        let order = Rc::new(RefCell::new(Vec::new()));
        for (name, n) in [("slow", 4), ("waiting", 2)] {
            let r = Request::new(&engine, "m");
            run(&order, name, async move {
                assert_eq!(outcome(r.request(n).await), Ok(n));
            });
        }
        assert_eq!(done(&order, 2).await, ["slow", "waiting"]);
    });
}

/// ワーカーのスレッドを止める（ほかのタスクが長く走った・スレッドが CPU をもらえなかった代わり）
fn stall(time: Duration) {
    // 理由付き allow: 止まったワーカーを作る試験（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    std::thread::sleep(time);
}

/// `metering` の、CPU の上限が `cpu_ms` ミリ秒・`yield_us` マイクロ秒ごとに譲るエンジン
fn metered(
    module: &str,
    reuse: bool,
    metering: Metering,
    cpu_ms: u64,
    yield_us: u64,
) -> Arc<FilterEngine> {
    let defaults = WasmDefaults {
        max_execution_time_ms: cpu_ms,
        yield_interval_us: yield_us,
        ..Default::default()
    };
    with_module(module, |path| {
        let policy = FailurePolicy::FailClosed;
        engine_metered(path, &["m"], reuse, policy, defaults, metering)
    })
}

/// 譲っている間に実時間の上限（約 1 秒）を超えても、使い回すインスタンスのコールバックは切らない（混んだワーカーで、処理中の
/// 全部の要求を失わない。要求が落ちて、ワーカーのタスクが引き継いだものも）。使い回さないモジュールは今までどおり切る
///
/// ゲストの走る量を時間で決めない（B-1170）: 始めてからの時間で終わるゲストは、回り始める前に譲ると、止まった後に上限より長く
/// 走って正しく切られ、エポックの検査が残りの間に来なければ、切られずに終わる。ゲストが回っていることと、止まった後に検査を
/// 越えたことを確かめてから進む
#[test]
fn b1065_time_spent_yielding_does_not_end_a_resident_callback() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NAME: &str = "b1065_yielding";
    // 譲ったところでワーカーを止める時間（上限より長い）
    let pause = Duration::from_millis(1500);
    let module = busy_until_marked();
    let engine = move |reuse, metering, yield_us| {
        let defaults = WasmDefaults {
            max_execution_time_ms: 10_000,
            yield_interval_us: yield_us,
            ..Default::default()
        };
        with_module(&module, |path| {
            let policy = FailurePolicy::FailClosed;
            engine_metered(path, &[NAME], reuse, policy, defaults, metering)
        })
    };
    crate::runtime::block_on(async move {
        // `fuel` はホスト関数の中の時間を数えない: 遅い機械では、既定の間隔（1M の燃料）で 1 度も譲らないまま 1 秒を超えるので、
        // 数十回まわるごとに譲らせる
        for (metering, yield_us) in [(Metering::Clock, 1_000), (Metering::Fuel, 1)] {
            for dropped in [false, true] {
                let what = format!("{metering:?}, dropped: {dropped}");
                let engine = engine(true, metering, yield_us);
                counts(&engine, NAME).await;
                let r = Request::new(&engine, NAME);
                let mut slow = Box::pin(async move { r.request(17).await });
                advance_until_busy(&mut slow, NAME, &what).await;
                // 止まった後、もう 1 度譲る（検査が、切らずに続けると決めた）まで回してから終わらせる
                if dropped {
                    drop(slow);
                    stall(pause);
                    mark(NAME, false);
                    turns(2).await;
                    assert!(is_busy(NAME), "the callback must go on: {what}");
                    mark(NAME, true);
                } else {
                    stall(pause);
                    advance_until_busy(&mut slow, NAME, &what).await;
                    mark(NAME, true);
                    assert_eq!(outcome(slow.await), Ok(17), "{what}");
                }
                let c = counts(&engine, NAME).await;
                assert_eq!((c.created, c.requests, c.configured), (3, 3, 1), "{what}");
            }
            // 使い回さないモジュール: 印は立てないので、切られなければ終わらない。走る時間は合わせても上限に届かない（止まるたびに
            // 1 度譲るまで。`fuel` のエポックが遅れて 1 回で足りないときのために、3 回まで止める）
            let what = format!("{metering:?}, a new instance");
            let r = Request::new(&engine(false, metering, yield_us), NAME);
            let mut slow = Box::pin(async move { r.request(17).await });
            advance_until_busy(&mut slow, NAME, &what).await;
            let mut cut = None;
            for _ in 0..3 {
                stall(pause);
                let polled = std::future::poll_fn(|cx| Poll::Ready(slow.as_mut().poll(cx))).await;
                if let Poll::Ready(r) = polled {
                    cut = Some(outcome(r));
                    break;
                }
            }
            assert_eq!(cut, Some(Err(503)), "{what}");
            let trap = LAST_TRAP.with(Cell::take);
            assert_eq!(trap, Some(wasmtime::Trap::Interrupt), "{what}");
        }
    });
}

/// 走り続けるコールバックは、使い回すインスタンスでも実時間の上限（約 1 秒）で切る（譲りながらでも、1 度も譲らなくても）
#[test]
fn b1065_a_resident_callback_that_keeps_running_is_still_cut() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let module = with_busy("", "(func $busy (loop $forever (br $forever)))");
    crate::runtime::block_on(async move {
        for metering in [Metering::Clock, Metering::Fuel] {
            for yield_us in [1_000, 10_000_000] {
                let what = format!("{metering:?}, {yield_us} us");
                let engine = metered(&module, true, metering, 100_000, yield_us);
                counts(&engine, "m").await;
                let r = Request::new(&engine, "m");
                assert_eq!(outcome(r.request(17).await), Err(503), "{what}");
                let trap = LAST_TRAP.with(Cell::take);
                assert_eq!(trap, Some(wasmtime::Trap::Interrupt), "{what}");
            }
        }
    });
}

/// 1.9 秒まで走る元のゲスト。`before` は終わりの時刻を決める前に走る
fn until_module(before: &str) -> String {
    with_busy(
        r#"(import "env" "proxy_get_current_time_nanoseconds" (func $now (param i32) (result i32)))"#,
        &format!(
            r#"(func $time (result i64)
    (if (call $now (i32.const 160)) (then unreachable))
    (i64.load (i32.const 160)))
  (func $wait (param $ns i64) (local $until i64)
    (local.set $until (i64.add (call $time) (local.get $ns)))
    (loop $l (br_if $l (i64.lt_u (call $time) (local.get $until)))))
  (func $busy {before} (call $wait (i64.const 1900000000)))"#
        ),
    )
}

/// 2 つの形がどう起きるか（いつも落として、結果を出す）
#[test]
fn b1170_probe_why() {
    use std::fmt::Write;
    const NAME: &str = "b1170_why";
    let report = crate::runtime::block_on(async move {
        let mut out = String::new();
        let pause = Duration::from_millis(1500);
        for interp in [false, true] {
            INTERPRETER.with(|i| i.set(interp));
            // 1. 最初の譲りが、ゲストが回り始める前に来る割合（元の試験と同じ手順の所まで）
            let defaults = || WasmDefaults {
                max_execution_time_ms: 10_000,
                ..Default::default()
            };
            let module = busy_until_marked();
            let mut early = 0;
            let n = 400;
            for _ in 0..n {
                let engine = with_module(&module, |path| {
                    let policy = FailurePolicy::FailClosed;
                    engine_metered(path, &[NAME], true, policy, defaults(), Metering::Clock)
                });
                counts(&engine, NAME).await;
                mark(NAME, false);
                let r = Request::new(&engine, NAME);
                let mut slow = Box::pin(async move { r.request(17).await });
                advance_in(&mut slow, 1, "why").await;
                early += u32::from(!is_busy(NAME));
                mark(NAME, true);
                let _ = slow.await;
            }
            let _ = writeln!(
                out,
                "WHY interp={interp}: the first yield is before the loop {early}/{n}"
            );
            // 2. 終わりの時刻を決める前に 30 ms 走らせる（必ずその前に譲る）
            let before = "(call $wait (i64.const 30000000))";
            for dropped in [false, true] {
                let engine = metered(&until_module(before), true, Metering::Clock, 10_000, 1_000);
                counts(&engine, "m").await;
                let r = Request::new(&engine, "m");
                let mut slow = Box::pin(async move { r.request(17).await });
                advance_in(&mut slow, 1, "why").await;
                let mut result = None;
                if dropped {
                    drop(slow);
                    stall(pause);
                } else {
                    stall(pause);
                    result = Some(outcome(slow.await));
                }
                let c = Request::new(&engine, "m").request(1).await;
                let c = match c {
                    FilterResult::LocalResponse(r) => (r.status_code, r.body.to_vec()),
                    _ => (0, Vec::new()),
                };
                let _ = writeln!(
                    out,
                    "WHY interp={interp} early yield, dropped={dropped}: {result:?} then {c:?}"
                );
            }
            // 3. 使い回さないモジュール: 止まった後にエポックが進まない
            for hold in [false, true] {
                let engine = metered(&until_module(""), false, Metering::Clock, 10_000, 1_000);
                let r = Request::new(&engine, "m");
                let mut slow = Box::pin(async move { r.request(17).await });
                let mut yields = 0;
                let r = std::future::poll_fn(|cx| loop {
                    if let Poll::Ready(r) = slow.as_mut().poll(cx) {
                        return Poll::Ready(outcome(r));
                    }
                    yields += 1;
                    stall(pause);
                    if hold {
                        engine.ticker.hold();
                    }
                })
                .await;
                let _ = writeln!(out, "WHY interp={interp} a new instance, epoch held={hold}: {r:?} after {yields} yields");
            }
        }
        out
    });
    panic!("panicked at the probe report\n{report}");
}

/// CPU を取り合うスレッドがいる時に、元の試験の形が自然に落ちる回数（いつも落として、結果を出す）
#[test]
fn b1170_probe_load() {
    use std::fmt::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    const NAME: &str = "b1170_load";
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut report = String::new();
    for per_core in [0, 4, 16] {
        let stop = Arc::new(AtomicBool::new(false));
        let load: Vec<_> = (0..cores * per_core)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || while !stop.load(Ordering::Relaxed) {})
            })
            .collect();
        let out = crate::runtime::block_on(async move {
            let mut out = String::new();
            let pause = Duration::from_millis(1500);
            INTERPRETER.with(|i| i.set(true));
            let defaults = || WasmDefaults {
                max_execution_time_ms: 10_000,
                ..Default::default()
            };
            let module = busy_until_marked();
            let (mut early, n) = (0, 200);
            for _ in 0..n {
                let engine = with_module(&module, |path| {
                    let policy = FailurePolicy::FailClosed;
                    engine_metered(path, &[NAME], true, policy, defaults(), Metering::Clock)
                });
                counts(&engine, NAME).await;
                mark(NAME, false);
                let r = Request::new(&engine, NAME);
                let mut slow = Box::pin(async move { r.request(17).await });
                advance_in(&mut slow, 1, "load").await;
                early += u32::from(!is_busy(NAME));
                mark(NAME, true);
                let _ = slow.await;
            }
            let _ = writeln!(
                out,
                "LOAD {per_core}/core: the first yield is before the loop {early}/{n}"
            );
            let (mut again, mut uncut, n) = (Vec::new(), 0, 25);
            for _ in 0..n {
                let engine = metered(&until_module(""), true, Metering::Clock, 10_000, 1_000);
                counts(&engine, "m").await;
                let r = Request::new(&engine, "m");
                let mut slow = Box::pin(async move { r.request(17).await });
                advance_in(&mut slow, 1, "load").await;
                drop(slow);
                stall(pause);
                match Request::new(&engine, "m").request(1).await {
                    FilterResult::LocalResponse(r) if r.body.first() == Some(&3) => {}
                    FilterResult::LocalResponse(r) => again.push((r.status_code, r.body.to_vec())),
                    _ => again.push((0, Vec::new())),
                }
                let engine = metered(&until_module(""), false, Metering::Clock, 10_000, 1_000);
                let r = Request::new(&engine, "m");
                let mut slow = Box::pin(async move { r.request(17).await });
                let r = std::future::poll_fn(|cx| loop {
                    if let Poll::Ready(r) = slow.as_mut().poll(cx) {
                        return Poll::Ready(outcome(r));
                    }
                    stall(pause);
                })
                .await;
                uncut += u32::from(r == Ok(17));
            }
            let _ = writeln!(out, "LOAD {per_core}/core: a resident is recreated {}/{n} {again:?}, a new instance is not cut {uncut}/{n}", again.len());
            out
        });
        stop.store(true, Ordering::Relaxed);
        for t in load {
            t.join().unwrap();
        }
        report.push_str(&out);
    }
    panic!("panicked at the probe report\n{report}");
}

/// 組の一覧と枠（[`super::resident_set`]）
mod sets;
