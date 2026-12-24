//! 使い回すインスタンス（`super::resident`）の試験: 借り方・待ち・途中で落とす・1 つの失敗の及ぶ範囲（F-425）

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use super::resident::{InstanceSlot, PooledInstance, ResidentPool, Start};
use super::{
    FailurePolicy, FilterEngine, FilterResult, Metering, ModuleCapabilities, ModuleConfig,
    RequestSessions, WasmConfig, WasmDefaults,
};
thread_local! { static DEADLINE: Cell<Option<std::time::Instant>> = const { Cell::new(None) }; }
async fn yield_now() {
    assert!(
        DEADLINE
            .with(Cell::get)
            .is_none_or(|d| std::time::Instant::now() < d),
        "HANG"
    );
    crate::runtime::yield_now().await;
}
use crate::wasm_plugin_config::ModuleRef;

thread_local! {
    /// 立っている間、`http_call` の応答は届かない
    static HOLD_HTTP_CALLS: Cell<bool> = const { Cell::new(false) };
}

/// [`HOLD_HTTP_CALLS`] が下りるまで待つ（エンジンが応答を受け取る前に呼ぶ）
pub(super) async fn http_call_gate() {
    while HOLD_HTTP_CALLS.with(Cell::get) {
        yield_now().await;
    }
}

/// 要求ヘッダの数で振る舞いを変えるモジュール。context ごとに「作った」「要求の段を見た」を覚え、作っていない context の
/// 段・要求の段を見ていない context の応答の段・2 度目の削除でトラップする。
///
/// 1 つ: 数（context の作成・要求の段・削除・起動・ログ・メトリクスの値）を 6 バイトの本文で返す。2 つ: 続ける。
/// 3 つ: トラップ。4 つ: 長く走って（約 1.8M の燃料。約 1,800 回譲る）から続ける。5 つ: `http_call` を出して止まり、応答で
/// 再開する。6 つ: 燃料の約 6 割を使い、`http_call` の応答でまた約 6 割を使う。7 つ: 燃料の約 6 割を使って続ける。
/// 8 つ: 続けるが、ログの段で長く走る。9 つ: 続けるが、削除の段でトラップする。10: 要求・ログ・削除の段で数回ずつ譲り、数を
/// 返す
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
  (func $value (result i32)
    (if (call $get (global.get $metric) (i32.const 136)) (then unreachable))
    (i32.load (i32.const 136)))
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
    (if (i32.eq (local.get $n) (i32.const 4)) (then (call $spin (i32.const 300000))))
    (if (i32.eq (local.get $n) (i32.const 8)) (then (global.set $slow_log (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 10))
      (then (global.set $small (local.get $c)) (call $spin (i32.const 500))))
    (if (i32.eq (local.get $n) (i32.const 9)) (then (global.set $trap_del (local.get $c))))
    (if (i32.or (i32.eq (local.get $n) (i32.const 6)) (i32.eq (local.get $n) (i32.const 7)))
      (then (call $spin (i32.const 10000000))))
    (i32.store8 (call $at (local.get $c)) (i32.const 2))
    (global.set $reqs (i32.add (global.get $reqs) (i32.const 1)))
    (if (call $inc (global.get $metric) (i64.const 1)) (then unreachable))
    (if (i32.or (i32.eq (local.get $n) (i32.const 1)) (i32.eq (local.get $n) (i32.const 10)))
      (then
        (i32.store8 (i32.const 0) (global.get $create))
        (i32.store8 (i32.const 1) (global.get $reqs))
        (i32.store8 (i32.const 2) (global.get $del))
        (i32.store8 (i32.const 3) (global.get $conf))
        (i32.store8 (i32.const 4) (global.get $log))
        (i32.store8 (i32.const 5) (call $value))
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 6)
          (i32.const 0) (i32.const 0) (i32.const -1)))))
    (if (i32.or (i32.eq (local.get $n) (i32.const 5)) (i32.eq (local.get $n) (i32.const 6)))
      (then
        (global.set $burn_response (i32.eq (local.get $n) (i32.const 6)))
        (if (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0) (i32.const 0)
            (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 144))
          (then unreachable))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (if (global.get $burn_response) (then (call $spin (i32.const 10000000))))
    (drop (call $continue (i32.const 0))))
  (func (export "proxy_on_response_headers") (param $c i32) (param i32 i32) (result i32)
    (if (i32.ne (i32.load8_u (call $at (local.get $c))) (i32.const 2)) (then unreachable))
    (i32.const 0))
  (func (export "proxy_on_log") (param $c i32)
    (if (i32.ne (i32.load8_u (call $at (local.get $c))) (i32.const 2)) (then unreachable))
    (if (global.get $slow_log)
      (then (global.set $slow_log (i32.const 0)) (call $spin (i32.const 300000))))
    (if (i32.eq (global.get $small) (local.get $c)) (then (call $spin (i32.const 500))))
    (global.set $log (i32.add (global.get $log) (i32.const 1))))
  (func (export "proxy_on_delete") (param $c i32)
    (if (i32.eqz (i32.load8_u (call $at (local.get $c)))) (then unreachable))
    (if (i32.eq (global.get $trap_del) (local.get $c)) (then unreachable))
    (if (i32.eq (global.get $small) (local.get $c)) (then (call $spin (i32.const 500))))
    (i32.store8 (call $at (local.get $c)) (i32.const 0))
    (global.set $del (i32.add (global.get $del) (i32.const 1))))
)"#;

/// [`MODULE`] が 6 バイトの本文で返した数
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Counts {
    created: u8,
    requests: u8,
    deleted: u8,
    configured: u8,
    logged: u8,
    metric: u8,
}

/// 同じモジュールを `names` の数だけ持つエンジン。燃料 1,000 ごとに譲る（時計に頼らない）
fn build(names: &[&str], reuse: bool, policy: FailurePolicy) -> Arc<FilterEngine> {
    build_yielding(names, reuse, policy, 1)
}

fn build_yielding(
    names: &[&str],
    reuse: bool,
    policy: FailurePolicy,
    yield_interval_us: u64,
) -> Arc<FilterEngine> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.wat");
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    std::fs::write(&path, MODULE).unwrap();
    engine(
        path.to_str().unwrap(),
        names,
        reuse,
        policy,
        yield_interval_us,
    )
}

fn engine(
    path: &str,
    names: &[&str],
    reuse: bool,
    policy: FailurePolicy,
    yield_interval_us: u64,
) -> Arc<FilterEngine> {
    let modules = names
        .iter()
        .map(|n| ModuleConfig {
            name: n.to_string(),
            path: path.to_string(),
            capabilities: ModuleCapabilities {
                allow_send_local_response: true,
                allow_http_calls: true,
                allow_metrics: true,
                allow_request_headers_read: true,
                allowed_properties: vec!["request.*".to_string()],
                ..Default::default()
            },
            instance_reuse: reuse,
            failure_policy: Some(policy),
            ..Default::default()
        })
        .collect();
    let config = WasmConfig {
        enabled: true,
        defaults: WasmDefaults {
            yield_interval_us,
            ..Default::default()
        },
        modules,
        interpreter: false,
        grpc_connect_timeout_ms: super::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
        http_call_max_timeout_ms: super::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
        http_call_max_response_bytes: super::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
        shared_data_max_keys: super::DEFAULT_SHARED_DATA_MAX_KEYS,
        metering: Some(Metering::Fuel),
    };
    Arc::new(FilterEngine::new(&config).expect("engine"))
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
    module: &'static str,
    sessions: Rc<RequestSessions>,
}

impl Request {
    fn new(engine: &Arc<FilterEngine>, module: &'static str) -> Self {
        Self {
            engine: Arc::clone(engine),
            module,
            sessions: Rc::new(RequestSessions::default()),
        }
    }

    fn modules(&self) -> [ModuleRef; 1] {
        [ModuleRef::from_name(self.module)]
    }

    /// 要求ヘッダの段（ヘッダ `n` 個）
    async fn request(&self, n: usize) -> FilterResult {
        self.engine
            .on_request_headers_with_modules(
                &self.modules(),
                &Arc::from("/"),
                &Arc::from("GET"),
                headers(n),
                &Arc::from("127.0.0.1"),
                true,
                Some(&self.sessions),
            )
            .await
    }

    async fn response(&self) -> FilterResult {
        self.engine
            .on_response_headers_with_modules(
                &self.modules(),
                200,
                headers(2),
                true,
                Some(&self.sessions),
            )
            .await
    }

    async fn log(&self) {
        self.engine
            .on_log_with_modules(&self.modules(), Some(&self.sessions))
            .await;
    }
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
    match Request::new(engine, module).request(1).await {
        FilterResult::LocalResponse(r) if r.status_code == 200 => Counts {
            created: r.body[0],
            requests: r.body[1],
            deleted: r.body[2],
            configured: r.body[3],
            logged: r.body[4],
            metric: r.body[5],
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
    let mut future = Box::pin(future);
    for _ in 0..turns {
        let finished =
            std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_ready()))
                .await;
        assert!(!finished, "the callback must still be running");
        yield_now().await;
    }
}

/// 隔離を選べる: 使い回すモジュールは段をまたぐ context の状態と要求をまたぐ大域の数えが残り、使い回さないモジュールは
/// コールバックごとに新しい（どちらも残らない）
#[test]
fn f425_isolation_follows_instance_reuse() {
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
/// インスタンスは替わらない
#[test]
fn f425_a_chain_can_be_abandoned_at_every_yield() {
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailClosed);
        let mut created = counts(&engine, "m").await.created;
        let mut abandoned = 0u8;
        loop {
            let r = Request::new(&engine, "m");
            let finished =
                finished_within(async move { r.request(10).await }, abandoned as usize + 1);
            let finished = finished.await;
            let c = counts(&engine, "m").await;
            assert_eq!(c.configured, 1, "after {} turns", abandoned + 1);
            // 落とした 1 つと、数を読む 1 つ（インスタンスが替わっていれば 1 から数え直す）
            created += 2;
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

/// 途中で落とす（Rust の SDK の実物）: SDK の表が作りかけのまま残らず（`RefCell` の借用・知らない context での panic が無い）、
/// 同じインスタンスで進む
#[test]
fn f425_the_rust_sdk_survives_abandoned_callbacks() {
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
    crate::runtime::block_on(async {
        let pool = ResidentPool::new(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let starts = Rc::new(Cell::new(0));
        let resident = pool.resident(&configuration);
        let (slot, inst) = resident.checkout(|| start(&starts, 0)).await.unwrap();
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

/// 1 つの空のモジュールのインスタンスを、`turns` 回譲ってから作る
fn start(starts: &Rc<Cell<u32>>, turns: usize) -> Start {
    starts.set(starts.get() + 1);
    Box::pin(async move {
        for _ in 0..turns {
            yield_now().await;
        }
        let engine = super::registry::ModuleRegistry::test_engine(&WasmConfig::default());
        let module = wasmtime::Module::new(&engine, "(module)")?;
        let ctx = super::HttpContext::new(1, ModuleCapabilities::default());
        let mut store = wasmtime::Store::new(&engine, super::HostState::new(ctx));
        let instance = wasmtime::Instance::new_async(&mut store, &module, &[]).await?;
        Ok(PooledInstance::new(store, instance))
    })
}

/// 作っている途中で待つ要求が落ちても、作るのは 1 回: ほかに待つ要求が引き継ぎ、誰もいなければワーカーのタスクが終わらせる
#[test]
fn f425_an_abandoned_start_is_finished_once() {
    crate::runtime::block_on(async {
        for others in [true, false] {
            let pool = ResidentPool::new(false);
            let configuration: Arc<[u8]> = Arc::from(&b""[..]);
            let starts = Rc::new(Cell::new(0));
            let checkout = || {
                let (resident, starts) = (pool.resident(&configuration), Rc::clone(&starts));
                async move {
                    let (slot, inst) = resident.checkout(|| start(&starts, 20)).await.unwrap();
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
    crate::runtime::block_on(async {
        let pool = ResidentPool::new(false);
        let configuration: Arc<[u8]> = Arc::from(&b""[..]);
        let failing = || -> Start {
            Box::pin(async {
                yield_now().await;
                Err(anyhow::anyhow!("no slot"))
            })
        };
        let (a, b) = (pool.resident(&configuration), pool.resident(&configuration));
        let (a, b) = futures::join!(a.checkout(failing), b.checkout(failing));
        for r in [a, b] {
            let e = r.err().expect("the start failed");
            assert!(format!("{e:#}").contains("no slot"), "{e:#}");
        }
        let starts = Rc::new(Cell::new(0));
        let r = pool.resident(&configuration);
        assert!(r.checkout(|| start(&starts, 0)).await.is_ok());
    });
}

/// 1 つの失敗の及ぶ範囲: B のトラップで、同じインスタンスに context を持つ処理中の要求（A = `http_call` を待っている、
/// C = 段の間）は `failure_policy` に従い、モジュールは要求の段を見ていない context で呼ばれない。後から来る要求（D）と
/// 別のモジュール（E）は進む。使い回さないモジュールでは B だけが失敗する
#[test]
fn f425_a_trap_reaches_only_requests_in_that_instance() {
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
        let count = |reason: &str| {
            crate::metrics::gather_metric_families()
                .into_iter()
                .filter(|(name, _)| name.ends_with("wasm_failures_total"))
                .flat_map(|(_, samples)| samples)
                .filter(|(labels, _)| {
                    let has =
                        |key: &str, value: &str| labels.iter().any(|(k, v)| k == key && v == value);
                    has("filter", NAME) && has("reason", reason)
                })
                .map(|(_, value)| value)
                .sum::<f64>()
        };
        assert_eq!(count("instance_lost"), 1.0);
        assert_eq!(count("trap"), 1.0);
    });
}

/// `http_call` を待つ間にインスタンスを返しても、CPU の上限は 1 つの要求の段を通して数える（待つ前と後の合計が上限を超えれば
/// 打ち切る）。待つ間にほかの要求が使った分は数えない
#[test]
fn f425_the_cpu_budget_survives_an_http_call() {
    crate::runtime::block_on(async {
        for reuse in [true, false] {
            // 譲る間隔は既定: 何万回も譲ると、実時間の上限（約 1 秒）に先に当たる
            let engine = build_yielding(&["m"], reuse, FailurePolicy::FailClosed, 1000);
            // 6 割 + 6 割
            let a = Request::new(&engine, "m");
            assert_eq!(outcome(a.request(6).await), Err(503), "reuse: {reuse}");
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

#[test]
fn mutation_matrix() {
    let tests: &[(&str, fn())] = &[
        (
            "chain_every_yield",
            f425_a_chain_can_be_abandoned_at_every_yield,
        ),
        ("rust_sdk", f425_the_rust_sdk_survives_abandoned_callbacks),
        (
            "isolation_follows_instance_reuse",
            f425_isolation_follows_instance_reuse,
        ),
        (
            "only_requests_of_the_same_module_wait",
            f425_only_requests_of_the_same_module_wait,
        ),
        (
            "an_abandoned_callback_finishes_without_stalling_the_worker",
            f425_an_abandoned_callback_finishes_without_stalling_the_worker,
        ),
        (
            "a_context_deleted_by_an_abandoned_callback_is_not_deleted_twice",
            f425_a_context_deleted_by_an_abandoned_callback_is_not_deleted_twice,
        ),
        (
            "waiting_requests_can_be_abandoned",
            f425_waiting_requests_can_be_abandoned,
        ),
        (
            "a_handed_instance_is_passed_on_when_the_waiter_is_dropped",
            f425_a_handed_instance_is_passed_on_when_the_waiter_is_dropped,
        ),
        (
            "an_abandoned_start_is_finished_once",
            f425_an_abandoned_start_is_finished_once,
        ),
        (
            "a_failed_start_fails_every_waiter_and_is_retried",
            f425_a_failed_start_fails_every_waiter_and_is_retried,
        ),
        (
            "a_trap_reaches_only_requests_in_that_instance",
            f425_a_trap_reaches_only_requests_in_that_instance,
        ),
        (
            "the_cpu_budget_survives_an_http_call",
            f425_the_cpu_budget_survives_an_http_call,
        ),
        (
            "a_failed_cleanup_does_not_fail_a_new_request",
            f425_a_failed_cleanup_does_not_fail_a_new_request,
        ),
        (
            "a_retired_instance_serves_its_requests_to_the_end",
            f425_a_retired_instance_serves_its_requests_to_the_end,
        ),
        (
            "a_discarded_slot_wakes_every_waiter",
            f425_a_discarded_slot_wakes_every_waiter,
        ),
    ];
    let mut out = String::new();
    for m in 0..=15u32 {
        let mut red = Vec::new();
        for (name, test) in tests {
            let test = *test;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                super::resident::MUT.with(|c| c.set(m));
                DEADLINE.with(|d| {
                    d.set(Some(
                        std::time::Instant::now() + std::time::Duration::from_secs(20),
                    ))
                });
                let r = std::panic::catch_unwind(test).map_err(|e| {
                    e.downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default()
                });
                let _ = tx.send(r);
            });
            match rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => red.push(format!(
                    "{name} [{}]",
                    e.replace('\n', " ").chars().take(110).collect::<String>()
                )),
                Err(_) => red.push(format!("{name} [HANG]")),
            }
        }
        out.push_str(&format!(
            "MATRIX {m}: {} red: {}\n",
            red.len(),
            red.join(" | ")
        ));
    }
    panic!("{out}");
}
