//! 使い回すインスタンスの root が後で受けるコールバック（`super::super::super::root`）: 周期の `proxy_on_tick`（B-967）と、
//! 待たない `proxy_http_call` の応答（B-966）

use super::super::super::metering::Limits;
use super::super::super::persistent_context::{
    dropped_calls, global_pending_tokens, MAX_GLOBAL_PENDING_BYTES,
};
use super::super::super::root::{
    after_failed_starts, after_failures, send, HeldBody, Root, MAX_HELD_BODIES,
};
use super::super::super::types::PendingHttpCall;
use super::*;
use std::io::{Read, Write};
use std::rc::Weak;

/// root と要求の数えを持つモジュール。root のコールバックは、ID が 1 でなければトラップする。
///
/// 要求ヘッダが 1 つ: [`Seen`] を本文で返す。5 つ: `http_call` を出して止まる。ほか: `headers` を走らせて続ける。
#[derive(Default)]
struct Parts {
    configure: &'static str,
    tick: &'static str,
    response: &'static str,
    /// `$n` がヘッダの数
    headers: &'static str,
    delete: &'static str,
}

/// 1 時間の周期を置く（試験の間には来ない）
const HOUR: &str = "(call $period (i32.const 3600000))";
const EVERY_MS: &str = "(call $period (i32.const 1))";

fn module(p: Parts) -> String {
    format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_tick_period_milliseconds" (func $set_period (param i32) (result i32)))
  (import "env" "proxy_get_current_time_nanoseconds" (func $now (param i32) (result i32)))
  (import "env" "proxy_get_property" (func $get_property (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "no-such-upstream")
  (data (i32.const 64) "response\00code_details")
  (data (i32.const 96) "d1")
  ;; 呼び出しの上流の名前の長さと、本文の長さ
  (global $len (mut i32) (i32.const 16))
  (global $blen (mut i32) (i32.const 0))
  ;; `http_call` を待つ要求の context と、それを消したか
  (global $waiting (mut i32) (i32.const 0))
  (global $gone (mut i32) (i32.const 0))
  (global $conf (mut i32) (i32.const 0))
  (global $ticks (mut i32) (i32.const 0))
  (global $responses (mut i32) (i32.const 0))
  (global $requests (mut i32) (i32.const 0))
  (global $deleted (mut i32) (i32.const 0))
  (global $sent (mut i32) (i32.const 0))
  (global $status (mut i32) (i32.const 0))
  (global $seen (mut i32) (i32.const 0))
  (func $period (param i32) (if (call $set_period (local.get 0)) (then unreachable)))
  (func $spin (param $n i32)
    (loop $l
      (local.set $n (i32.sub (local.get $n) (i32.const 1)))
      (br_if $l (local.get $n))))
  ;; 実時間で `$ms` の間回る
  (func $burn (param $ms i64) (local $until i64)
    (drop (call $now (i32.const 136)))
    (local.set $until (i64.add (i64.load (i32.const 136)) (i64.mul (local.get $ms) (i64.const 1000000))))
    (loop $l
      (drop (call $now (i32.const 136)))
      (br_if $l (i64.lt_u (i64.load (i32.const 136)) (local.get $until)))))
  (func $send
    (global.set $status (call $http_call (i32.const 32) (global.get $len) (i32.const 0) (i32.const 0)
      (i32.const 0) (global.get $blen) (i32.const 0) (i32.const 0) (i32.const 60000) (i32.const 128)))
    (if (i32.eqz (global.get $status))
      (then (global.set $sent (i32.add (global.get $sent) (i32.const 1))))))
  (func $root (param i32) (if (i32.ne (local.get 0) (i32.const 1)) (then unreachable)))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (global.set $conf (i32.add (global.get $conf) (i32.const 1)))
    {configure}
    (i32.const 1))
  (func (export "proxy_on_tick") (param $c i32)
    (call $root (local.get $c))
    (global.set $ticks (i32.add (global.get $ticks) (i32.const 1)))
    (global.set $seen (global.get $requests))
    {tick})
  (func (export "proxy_on_http_call_response") (param $c i32) (param i32 i32) (param $body i32) (param i32)
    (call $root (local.get $c))
    (global.set $responses (i32.add (global.get $responses) (i32.const 1)))
    (global.set $seen (global.get $deleted))
    {response})
  (func (export "proxy_on_request_headers") (param $c i32) (param $n i32) (param i32) (result i32)
    (if (i32.eq (local.get $n) (i32.const 1))
      (then
        (i32.store (i32.const 0) (global.get $conf))
        (i32.store (i32.const 4) (global.get $ticks))
        (i32.store (i32.const 8) (global.get $responses))
        (i32.store (i32.const 12) (global.get $requests))
        (i32.store (i32.const 16) (global.get $deleted))
        (i32.store (i32.const 20) (global.get $sent))
        (i32.store (i32.const 24) (global.get $status))
        (i32.store (i32.const 28) (global.get $seen))
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 32)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 0))))
    (if (i32.eq (local.get $n) (i32.const 5))
      (then (global.set $waiting (local.get $c)) (call $send) (return (i32.const 1))))
    (global.set $requests (i32.add (global.get $requests) (i32.const 1)))
    {headers}
    (i32.const 0))
  (func (export "proxy_on_delete") (param i32)
    (global.set $deleted (i32.add (global.get $deleted) (i32.const 1)))
    (if (i32.eq (local.get 0) (global.get $waiting)) (then (global.set $gone (i32.const 1))))
    {delete})
)"#,
        configure = p.configure,
        tick = p.tick,
        response = p.response,
        headers = p.headers,
        delete = p.delete,
    )
}

/// インスタンスの数え
#[derive(Debug, Clone, Copy)]
struct Seen {
    configured: u32,
    ticks: u32,
    responses: u32,
    requests: u32,
    deleted: u32,
    /// 断られなかった `http_call`
    sent: u32,
    /// 最後の `http_call` の戻り値
    status: u32,
    /// 最後の tick が見た `requests` か、最後の応答が見た `deleted`
    seen: u32,
}

async fn look(engine: &Arc<FilterEngine>, module: &ModuleRef) -> Seen {
    match Request::on(engine, module).request(1).await {
        FilterResult::LocalResponse(r) if r.status_code == 200 => {
            let at = |i: usize| u32::from_le_bytes(r.body[i * 4..i * 4 + 4].try_into().unwrap());
            Seen {
                configured: at(0),
                ticks: at(1),
                responses: at(2),
                requests: at(3),
                deleted: at(4),
                sent: at(5),
                status: at(6),
                seen: at(7),
            }
        }
        r => panic!("expected the numbers: {:?}", outcome(r)),
    }
}

/// `done` になるまで見る（ならなければ落ちる。待つ長さで結果は変わらない）
async fn look_until(
    engine: &Arc<FilterEngine>,
    module: &ModuleRef,
    what: &str,
    done: impl Fn(&Seen) -> bool,
) -> Seen {
    let since = std::time::Instant::now();
    loop {
        let seen = look(engine, module).await;
        if done(&seen) {
            return seen;
        }
        assert!(
            since.elapsed() < Duration::from_secs(60),
            "{what}: {seen:?}"
        );
        yield_now().await;
    }
}

/// `done` になるまで待つ（ならなければ落ちる）
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let since = std::time::Instant::now();
    while !done() {
        assert!(since.elapsed() < Duration::from_secs(60), "{what}");
        yield_now().await;
    }
}

/// `parts` のモジュール 1 つ（`name`）のエンジン。`cpu_ms` は 1 回のコールバックの CPU の上限
fn start(name: &'static str, parts: Parts, cpu_ms: u64) -> (Arc<FilterEngine>, ModuleRef) {
    start_metered(name, parts, cpu_ms, Metering::Fuel)
}

fn start_metered(
    name: &'static str,
    parts: Parts,
    cpu_ms: u64,
    metering: Metering,
) -> (Arc<FilterEngine>, ModuleRef) {
    start_with(name, parts, cpu_ms, metering, |_| {})
}

fn start_with(
    name: &'static str,
    parts: Parts,
    cpu_ms: u64,
    metering: Metering,
    capabilities: impl FnOnce(&mut ModuleCapabilities),
) -> (Arc<FilterEngine>, ModuleRef) {
    let engine = with_module(&module(parts), |path| {
        let defaults = WasmDefaults {
            max_execution_time_ms: cpu_ms,
            yield_interval_us: 1,
            ..Default::default()
        };
        let mut config = wasm_config(path, &[name], true, CLOSED, defaults, metering);
        config.modules[0].capabilities.max_http_calls = usize::MAX;
        capabilities(&mut config.modules[0].capabilities);
        Arc::new(FilterEngine::new(&config).expect("engine"))
    });
    (engine, ModuleRef::from_name(name))
}

async fn send_headers(engine: &Arc<FilterEngine>, module: &ModuleRef, n: usize) {
    let r = Request::on(engine, module);
    assert_eq!(outcome(r.request(n).await), Ok(n));
    r.log().await;
}

fn root_of(engine: &FilterEngine, name: &str) -> Rc<Root> {
    engine.get_module(name).unwrap().pool.root().unwrap()
}

/// ソケットをたくさん開く試験（上流と両端で 200〜512 個）は、試験の間これを持つ。fd の soft の上限を hard まで上げ
/// （OpenBSD の既定は soft 128・hard 1024。製品も起動時に同じ関数で上げる）、そういう試験を 1 本ずつにして、山が重ならない
/// ようにする
fn many_sockets() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::system::raise_nofile_limit();
    one
}

/// 落ちるまで、このスレッドの `http_call` の宛先になる上流。接続ごとに、要求の見出しを読んでから応答を返して閉じる
struct Upstream(
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicBool>,
    /// 受けた接続の数
    Arc<std::sync::atomic::AtomicUsize>,
);

impl Upstream {
    /// `body` バイトの本文を返す
    fn start(body: usize) -> Self {
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {body}\r\n\r\n").into_bytes();
        response.resize(response.len() + body, b'x');
        Self::replying(response)
    }

    fn accepted(&self) -> usize {
        self.2.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn replying(response: Vec<u8>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        let response: Arc<[u8]> = response.into();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let (Ok(mut stream), response) = (stream, Arc::clone(&response)) else {
                    continue;
                };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::spawn(move || {
                    let (mut request, mut buf) = (Vec::new(), [0u8; 1024]);
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let _ = stream.write_all(&response);
                });
            }
        });
        UPSTREAM.with(|u| u.set(Some(addr)));
        Self(addr, done, accepted)
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        UPSTREAM.with(|u| u.set(None));
        self.1.store(true, std::sync::atomic::Ordering::Relaxed);
        // 理由付き allow: 受けるスレッドを終わらせる（試験の後片付け。データプレーンの外）
        #[allow(clippy::disallowed_methods)]
        let _ = std::net::TcpStream::connect(self.0);
    }
}

/// `name` のインスタンスを借りたままにする（空いていること）。返すまで、要求も root のコールバックも列で待つ
fn hold(engine: &FilterEngine, name: &str) -> (Rc<InstanceSlot>, PooledInstance) {
    let module = engine.get_module(name).unwrap();
    let slot = module
        .pool
        .resident(&module.configuration)
        .live_slot()
        .unwrap();
    let inst = slot.take_free().expect("a free instance");
    (slot, inst)
}

/// 周期の tick は、要求と同じインスタンスの root で、要求が書いた状態を見て走る。周期は要求の段からも替えられ、0 で止まり、
/// 眠っている途中でもすぐ替わる。同じ周期を置き直しても延びない
#[test]
fn b967_ticks_run_in_the_instance_of_the_requests() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let parts = Parts {
            configure: EVERY_MS,
            headers:
                "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $period (i32.const 0))))
              (if (i32.eq (local.get $n) (i32.const 4)) (then (call $period (i32.const 3600000))))
              (if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))
              (if (i32.eq (local.get $n) (i32.const 7)) (then (call $period (i32.const 100))))",
            ..Default::default()
        };
        let (engine, m) = start("b967-tick", parts, 100);
        send_headers(&engine, &m, 2).await;
        let s = look_until(&engine, &m, "ticks", |s| s.ticks >= 3 && s.seen == 1).await;
        assert_eq!((s.configured, s.requests), (1, 1));

        send_headers(&engine, &m, 3).await;
        let root = root_of(&engine, "b967-tick");
        until("the ticks stop", || !root.is_ticking()).await;
        let stopped = look(&engine, &m).await.ticks;
        crate::runtime::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(look(&engine, &m).await.ticks, stopped);

        send_headers(&engine, &m, 4).await;
        assert!(root.is_ticking());
        turns(5).await;
        send_headers(&engine, &m, 6).await;
        let s = look_until(&engine, &m, "a shorter period", |s| s.ticks >= stopped + 3).await;

        let mut last = s.ticks;
        let since = std::time::Instant::now();
        send_headers(&engine, &m, 7).await;
        for _ in 0..3 {
            while look(&engine, &m).await.ticks == last {
                send_headers(&engine, &m, 7).await;
                assert!(since.elapsed() < Duration::from_secs(60), "same period");
                yield_now().await;
            }
            last = look(&engine, &m).await.ticks;
        }
        assert_eq!(look(&engine, &m).await.configured, 1);
    });
}

/// どのルートも使わなくなった設定・替わったエンジンのインスタンスは、要求の来ない（アイドル点の来ない）ワーカーでも、次の
/// 周期で手放され、もう tick しない。長い周期で眠っているタスクは、手放したときに終わる
#[test]
fn b967_replaced_instances_do_not_tick() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let every_ms = module(Parts {
            configure: EVERY_MS,
            ..Default::default()
        });
        let modules = [("m", true)];
        let (site, old) = Site::start(&every_ms, &modules, CLOSED, 0, 1, &[("m", Some("a"))]);
        look_until(&site.engine, &old[0], "ticks", |s| s.ticks > 0).await;
        let root = Rc::downgrade(&root_of(&site.engine, "m"));
        // このワーカーのルートの表は、まだ替わっていない
        let new = site.adopt(&[("m", Some("b"))]);
        until("the unused instance leaves", || site.instances() == (0, 0)).await;
        until("its ticks end", || root.strong_count() == 0).await;
        let s = look_until(&site.engine, &new[0], "new ticks", |s| s.ticks > 0).await;
        assert_eq!(s.configured, 1);

        // エンジンごと替わる
        let root = Rc::downgrade(&root_of(&site.engine, "m"));
        drop(site);
        until("the old engine leaves", || root.strong_count() == 0).await;

        let hourly = module(Parts {
            configure: HOUR,
            ..Default::default()
        });
        let (site, old) = Site::start(&hourly, &modules, CLOSED, 0, 1, &[("m", Some("a"))]);
        assert_eq!(look(&site.engine, &old[0]).await.ticks, 0);
        let root: Weak<_> = Rc::downgrade(&root_of(&site.engine, "m"));
        turns(5).await;
        assert!(root.upgrade().unwrap().is_ticking());
        site.reload(&[("m", Some("b"))]);
        until("a sleeping timer ends", || root.strong_count() == 0).await;
    });
}

/// 起動・tick・待たない要求の段が出した `http_call` の応答は、同じインスタンスの root に届く
#[test]
fn b966_responses_reach_the_root_of_the_same_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let parts = Parts {
            configure: "(call $send) (call $period (i32.const 1))",
            tick: "(if (i32.eq (global.get $ticks) (i32.const 1)) (then (call $send)))",
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))",
            ..Default::default()
        };
        let (engine, m) = start("b966-root", parts, 100);
        let s = look_until(&engine, &m, "two responses", |s| s.responses >= 2).await;
        assert_eq!((s.configured, s.sent, s.responses), (1, 2, 2));
        send_headers(&engine, &m, 3).await;
        let s = look_until(&engine, &m, "the third response", |s| s.responses >= 3).await;
        assert_eq!((s.configured, s.sent, s.responses), (1, 3, 3));
    });
}

/// root の呼び出しの応答を待つ間、同じインスタンスの要求は進む
#[test]
fn b966_requests_run_while_a_root_call_waits() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let parts = Parts {
            configure: EVERY_MS,
            tick: "(if (i32.eq (global.get $ticks) (i32.const 1)) (then (call $send)))",
            ..Default::default()
        };
        let (engine, m) = start("b966-wait", parts, 100);
        look_until(&engine, &m, "the call", |s| s.sent == 1).await;
        for i in 1..=5 {
            send_headers(&engine, &m, 2).await;
            let s = look(&engine, &m).await;
            assert_eq!((s.requests, s.responses, s.configured), (i, 0, 1));
        }
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        let s = look_until(&engine, &m, "the response", |s| s.responses > 0).await;
        assert_eq!((s.requests, s.responses, s.configured), (5, 1, 1));
    });
}

/// すぐに失敗する呼び出しを応答のコールバックで出し直しても、間が空く（ワーカーを使い切らない）
#[test]
fn b966_a_call_repeated_after_a_failure_waits() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let parts = Parts {
            configure: "(call $send)",
            response: "(call $send)",
            ..Default::default()
        };
        let (engine, m) = start("b966-repeat", parts, 100);
        let since = std::time::Instant::now();
        let s = look_until(&engine, &m, "four responses", |s| s.responses >= 4).await;
        assert!(since.elapsed() >= Duration::from_millis(400), "{s:?}");
    });
}

/// 待つ呼び出しは 4,096 件まで（同時に送っている 256 件のほかに。root のコールバックが出したものは、要求が残したもので一杯でも
/// 64 件まで）: root のコールバックでは断り（INTERNAL_FAILURE）、要求の段が残したものは捨てる
#[test]
fn b966_root_calls_are_bounded() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        // 1 回の tick は 512 件まで。全部（約 4,300 件）を 1 回で出すと、インタープリタの遅い回では 1 回のコールバックの
        // 実時間の上限（約 1 秒。試験の設定では変えられない）で切られ、tick がインスタンスごと失われる。断られた（か
        // 10,000 件出した）ら周期を止める
        let parts = Parts {
            tick: "(loop $next (call $send) (br_if $next (i32.and (i32.eqz (global.get $status))
                (i32.and (i32.lt_u (global.get $sent) (i32.const 10000))
                  (i32.ne (i32.rem_u (global.get $sent) (i32.const 512)) (i32.const 0))))))
              (if (i32.or (i32.ne (global.get $status) (i32.const 0))
                    (i32.ge_u (global.get $sent) (i32.const 10000)))
                (then (call $period (i32.const 0))))",
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))
              (if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))",
            ..Default::default()
        };
        let (engine, m) = start("b966-bound", parts, 100);
        assert_eq!(outcome(Request::on(&engine, &m).request(6).await), Ok(6));
        let root = root_of(&engine, "b966-bound");
        // 遅い機械では、tick の終わりを待つ要求が列の待ちの上限（約 1 秒）に当たる。要求を出さずに待つ
        until("the ticks stop", || !root.is_ticking()).await;
        let s = look(&engine, &m).await;
        let used: Vec<Duration> = root.ticks().iter().map(|t| t.1).collect();
        // 終わらなかった tick は作り直され、新しいインスタンスの数えは 0。上限の数の退行とは分けて落とす
        assert!(
            s.ticks > 0,
            "a tick did not finish and the instance was replaced (the wall time limit of one callback, \
             not the cap on waiting calls): {s:?}, time per tick: {used:?}"
        );
        // 512 件ずつなので、4096..=4352 件を受けて断るのは 9 回目
        assert_eq!(
            (s.status, s.ticks, s.configured),
            (10, 9, 1),
            "{s:?}, time per tick: {used:?}"
        );
        assert!((4096..=4096 + 256).contains(&s.sent), "{s:?}");
        until("256 calls at a time", || root.sending() == 256).await;
        // 送っている分だけ、列が空いた
        for _ in 0..300 {
            send_headers(&engine, &m, 3).await;
        }
        let after = look(&engine, &m).await;
        assert_eq!((after.status, after.sent), (0, s.sent + 300));
        assert_eq!((root.waiting(), root.sending()), (4096, 256));
        HOLD_HTTP_CALLS.with(|h| h.set(false));
    });
}

/// 要求の段が残した呼び出しが列を埋めていても、tick の呼び出しは受ける（要求で鍵やトークンの更新を止められない）。その数も
/// 決まっている
#[test]
fn f425_calls_left_by_requests_do_not_refuse_root_calls() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let parts = Parts {
            // 断られるまで出す
            tick: "(call $period (i32.const 0)) (global.set $sent (i32.const 0))
              (loop $next (call $send) (br_if $next (i32.and (i32.eqz (global.get $status))
                (i32.lt_u (global.get $sent) (i32.const 10000)))))",
            // 1 回の要求の段は 500 件（1 回のコールバックの実時間の上限に当たらない数）
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (loop $next (call $send)
                (br_if $next (i32.rem_u (global.get $sent) (i32.const 500))))))
              (if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))",
            ..Default::default()
        };
        const NAME: &str = "f425-reserved";
        let (engine, m) = start(NAME, parts, 100);
        for _ in 0..12 {
            send_headers(&engine, &m, 3).await;
        }
        let root = root_of(&engine, NAME);
        // 256 件を送り始めて空いた分も、要求が埋める
        turns(5).await;
        send_headers(&engine, &m, 3).await;
        assert_eq!((root.waiting(), root.sending()), (4096, 256));
        send_headers(&engine, &m, 6).await;
        until("the only tick", || !root.is_ticking()).await;
        let s = look(&engine, &m).await;
        assert_eq!((s.ticks, s.sent, s.status), (1, 64, 10), "{s:?}");
        assert_eq!(root.waiting(), 4096 + 64);
        // 列が一杯の時に切れた要求の失敗の応答は、捨てて数える
        let r = Request::on(&engine, &m);
        let mut waiting = Box::pin(async move { r.request(5).await });
        advance(&mut waiting, 3).await;
        let dropped = dropped_calls();
        drop(waiting);
        assert_eq!(dropped_calls(), dropped + 1);
        assert_eq!(root.waiting(), 4096 + 64);
        HOLD_HTTP_CALLS.with(|h| h.set(false));
    });
}

/// 受けている途中と、root へ届けるのを待っている応答の本文は、合わせて 64 MiB まで。溢れた呼び出しは失敗の応答になり、届け終えれば
/// 数えは 0 に戻る
#[test]
fn f425_the_bodies_that_wait_for_the_root_are_bounded() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const MIB: usize = 1024 * 1024;
    // 100 本を同時に送る
    let _sockets = many_sockets();
    crate::runtime::block_on(async {
        let _upstream = Upstream::start(MIB);
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let parts = Parts {
            // 本文が 1 MiB でない応答の数を `requests` に数える
            response: "(if (i32.ne (local.get $body) (i32.const 1048576))
              (then (global.set $requests (i32.add (global.get $requests) (i32.const 1)))))",
            headers:
                "(global.set $requests (i32.const 0))
              (loop $next (call $send) (br_if $next (i32.lt_u (global.get $sent) (i32.const 100))))",
            ..Default::default()
        };
        const NAME: &str = "f425-bodies";
        let (engine, m) = start(NAME, parts, 100);
        send_headers(&engine, &m, 2).await;
        let root = root_of(&engine, NAME);
        // 届けられない間に、全部の呼び出しを終わらせる
        let (slot, inst) = hold(&engine, NAME);
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        let queued = || slot.queue().queued + root.queued_turns();
        until("the exchanges end", || queued() == 100).await;
        let (held, most) = root.held();
        assert!(most <= MAX_HELD_BODIES, "{most}");
        // 長さの分かっている応答の確保は、ちょうどその長さ。見出しは 2 組の入れ物と、名前と値の 4 つの確保
        let head = 2 * std::mem::size_of::<(Vec<u8>, Vec<u8>)>() + 4 * 16;
        assert_eq!(held % (MIB + head), 0, "{held}");
        assert!(held >= MIB, "{held}");
        slot.release(inst);
        drop(slot);
        let s = look_until(&engine, &m, "the responses", |s| s.responses == 100).await;
        assert_eq!(s.requests as usize, 100 - held / MIB, "{s:?}");
        assert!(s.requests >= 36, "{s:?}");
        until("the calls end", || root.sending() == 0).await;
        assert_eq!(root.held().0, 0);
        assert_eq!(s.configured, 1);
    });
}

/// 合計の上限は、ほかに溜めている本文が在るときだけ当てる（1 件は 1 件の上限まで通す）。数えは、捨てれば戻る
#[test]
fn f425_one_body_passes_when_no_other_waits() {
    let limits = Limits::new(&WasmConfig::default());
    let root = Root::new(Arc::from("f425-one-body"), limits, Weak::new());
    let body = || HeldBody::new(Rc::clone(&root));
    let (large, small) = (body(), body());
    assert!(large.grow(1) && large.grow(MAX_HELD_BODIES + 1));
    assert!(!small.grow(1));
    assert_eq!(root.held().0, MAX_HELD_BODIES + 1);
    drop(large);
    assert!(small.grow(1));
    let next = body();
    assert!(!next.grow(MAX_HELD_BODIES) && next.grow(MAX_HELD_BODIES - 1));
    next.release();
    assert_eq!(root.held().0, 1);
    drop((next, small));
    assert_eq!(root.held().0, 0);
}

/// 応答が溜まった所へ来た要求が待つ root のコールバックは 1 つまで
#[test]
fn f425_a_request_waits_for_one_root_callback() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let parts = Parts {
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then
              (loop $next (call $send) (br_if $next (i32.lt_u (global.get $sent) (i32.const 256))))))",
            ..Default::default()
        };
        const NAME: &str = "f425-turns";
        let (engine, m) = start(NAME, parts, 100);
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        send_headers(&engine, &m, 3).await;
        let root = root_of(&engine, NAME);
        let (slot, inst) = hold(&engine, NAME);
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        let queued = || slot.queue().queued + root.queued_turns();
        until("256 responses", || queued() == 256).await;
        let mut request = Box::pin(look(&engine, &m));
        advance(&mut request, 1).await;
        slot.release(inst);
        drop(slot);
        let s = request.await;
        assert!(s.responses <= 1, "{s:?}");
        look_until(&engine, &m, "all the responses", |s| s.responses == 256).await;
    });
}

/// 上限の 6 割を使う tick は、要求を挟まずに続けて成功し（毎回、上限を入れ直す）、次の回までの間は、使った時間より短くならない
#[test]
fn f425_heavy_ticks_leave_as_much_time_as_they_use() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (name, metering, tick, cpu_ms) in [
            (
                "f425-heavy",
                Metering::Clock,
                "(call $burn (i64.const 60))",
                100,
            ),
            (
                "f425-fuel",
                Metering::Fuel,
                "(call $spin (i32.const 100000))",
                1,
            ),
        ] {
            let parts = Parts {
                configure: EVERY_MS,
                tick,
                ..Default::default()
            };
            let (engine, m) = start_metered(name, parts, cpu_ms, metering);
            send_headers(&engine, &m, 2).await;
            let root = root_of(&engine, name);
            until("six ticks", || root.ticks().len() >= 6).await;
            let ticks = root.ticks();
            for pair in ticks.windows(2) {
                let ((_, used, end), (next, ..)) = (pair[0], pair[1]);
                assert!(used > Duration::ZERO, "{name}");
                assert!(next.duration_since(end) >= used, "{name}: {ticks:?}");
            }
            let s = look(&engine, &m).await;
            assert_eq!(s.configured, 1, "{name}: {s:?}");
            assert!(s.ticks >= 6, "{name}: {s:?}");
        }
    });
}

/// 落ちる root のコールバックは、作り直しの間を延ばす: 応答で必ず落ちる（周期は在る）・周期を応答で置く・1 回おきに落ちる
#[cfg(feature = "metrics")]
#[test]
fn f425_failing_root_callbacks_slow_the_restarts_down() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let _upstream = Upstream::start(2);
        for (name, phase, parts) in [
            (
                "f425-response-traps",
                "http_call_response",
                Parts {
                    configure: "(call $send) (call $period (i32.const 1))",
                    response: "unreachable",
                    ..Default::default()
                },
            ),
            (
                "f425-response-period",
                "tick",
                Parts {
                    configure: "(call $send)",
                    response: EVERY_MS,
                    tick: "unreachable",
                    ..Default::default()
                },
            ),
            (
                "f425-every-other",
                "tick",
                Parts {
                    configure: EVERY_MS,
                    tick: "(if (i32.eq (global.get $ticks) (i32.const 2)) (then unreachable))",
                    ..Default::default()
                },
            ),
        ] {
            let (engine, m) = start(name, parts, 100);
            let since = std::time::Instant::now();
            send_headers(&engine, &m, 2).await;
            // 要求は初めの 1 つだけ: 7 回落ちるまでに、6 回作り直している
            until(name, || {
                failures_with(name, phase, "trap", "continued") >= 7.0
            })
            .await;
            // 10 + 20 + … + 320 ms
            let elapsed = since.elapsed();
            assert!(elapsed >= Duration::from_millis(630), "{name}: {elapsed:?}");
            assert_eq!(engine.pool_generation(name), 0);
        }
    });
}

#[test]
fn b967_failing_ticks_wait_longer_each_time() {
    let waits: Vec<_> = (0..9).map(|n| after_failures(n).as_millis()).collect();
    assert_eq!(waits, [0, 10, 20, 40, 80, 160, 320, 640, 1000]);
    assert_eq!(after_failures(u32::MAX), Duration::from_secs(1));
    // 起動の失敗が続くときの間
    let waits: Vec<_> = (0..6).map(|n| after_failed_starts(n).as_secs()).collect();
    assert_eq!(waits, [0, 1, 2, 4, 8, 10]);
}

/// 落ち続ける tick は、要求が来なくてもインスタンスを作り直して、間を延ばしながら続く。その間も要求は通る
#[cfg(feature = "metrics")]
#[test]
fn b967_a_failing_tick_replaces_the_instance_and_slows_down() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "b967-trap";
        let parts = Parts {
            configure: EVERY_MS,
            tick: "unreachable",
            ..Default::default()
        };
        let (engine, m) = start(NAME, parts, 100);
        let failed = || failures_with(NAME, "tick", "trap", "continued");
        let since = std::time::Instant::now();
        send_headers(&engine, &m, 2).await;
        until("five failures without a request", || failed() >= 5.0).await;
        // 10 + 20 + 40 + 80 ms
        assert!(since.elapsed() >= Duration::from_millis(150));
        look_until(&engine, &m, "requests go on", |s| {
            assert_eq!((s.configured, s.ticks), (1, 0));
            failed() >= 7.0
        })
        .await;
        assert_eq!(engine.pool_generation(NAME), 0);
    });
}

/// 終わらない tick は、要求のコールバックと同じに譲り、CPU の上限で切られる
#[cfg(feature = "metrics")]
#[test]
fn b967_an_endless_tick_yields_and_is_stopped() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "b967-loop";
        let parts = Parts {
            configure: EVERY_MS,
            tick: "(loop $l (br $l))",
            ..Default::default()
        };
        let (engine, m) = start(NAME, parts, 1);
        send_headers(&engine, &m, 2).await;
        let mut running = 0;
        until("the limit", || {
            running += usize::from(engine.get_module(NAME).unwrap().pool.lent());
            failures_with(NAME, "tick", "fuel", "continued") > 0.0
        })
        .await;
        assert!(running > 1, "the tick must yield: {running}");
        // 待っていた要求は、作り直したもので続ける
        look_until(&engine, &m, "requests go on", |s| s.configured == 1).await;
    });
}

/// `http_call` を待つ間に終わった要求の呼び出しには、失敗の応答が届く（SDK が、その要求の token を持ち続けない）。要求の
/// context は、その前に消えている
#[test]
fn b966_an_abandoned_call_ends_with_a_failure() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (engine, m) = start("b966-cancel", Parts::default(), 100);
        look(&engine, &m).await;
        let deleted = look(&engine, &m).await.deleted;
        // 応答は来ないまま
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let r = Request::on(&engine, &m);
        let mut waiting = Box::pin(async move { r.request(5).await });
        advance(&mut waiting, 3).await;
        drop(waiting);
        let root = root_of(&engine, "b966-cancel");
        until("the failure", || root.sending() == 0).await;
        let s = look(&engine, &m).await;
        assert_eq!((s.configured, s.sent, s.responses), (1, 1, 1));
        // 数を読んだ要求 1 つと、落ちた要求
        assert_eq!(s.seen, deleted + 2);
        HOLD_HTTP_CALLS.with(|h| h.set(false));
    });
}

/// 作り直した・退役した（新しい要求に使わない）インスタンスが出した呼び出しの応答は、新しいインスタンスへ届かない
#[test]
fn f425_a_response_does_not_reach_another_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let _upstream = Upstream::start(2);
        for (name, trap) in [("f425-stale-trap", true), ("f425-stale-retired", false)] {
            let parts = Parts {
                headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))
                  (if (i32.eq (local.get $n) (i32.const 4)) (then unreachable))",
                ..Default::default()
            };
            let (engine, m) = start(name, parts, 100);
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            // 呼び出しを出した要求を持ったままにする（前のインスタンスの枠は生きている）
            let old = Request::on(&engine, &m);
            assert_eq!(outcome(old.request(3).await), Ok(3));
            let root = root_of(&engine, name);
            if trap {
                let r = Request::on(&engine, &m);
                assert_eq!(outcome(r.request(4).await), Err(503));
            } else {
                engine.reload_instances(name);
            }
            let s = look(&engine, &m).await;
            assert_eq!((s.configured, s.sent, s.responses), (1, 0, 0), "{name}");
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            until("the delivery", || root.sending() == 0).await;
            let s = look(&engine, &m).await;
            assert_eq!(s.responses, 0, "{name}: {s:?}");
            drop(old);
        }

        // 設定のリロードで、組が替わる
        let parts = module(Parts {
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))",
            ..Default::default()
        });
        let modules = [("m", true)];
        let (site, old) = Site::start(&parts, &modules, CLOSED, 0, 1, &[("m", Some("a"))]);
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let request = Request::on(&site.engine, &old[0]);
        assert_eq!(outcome(request.request(3).await), Ok(3));
        let root = root_of(&site.engine, "m");
        let new = site.reload(&[("m", Some("b"))]);
        let s = look(&site.engine, &new[0]).await;
        assert_eq!((s.sent, s.responses), (0, 0));
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        until("the delivery", || root.sending() == 0).await;
        let s = look(&site.engine, &new[0]).await;
        assert_eq!(s.responses, 0, "{s:?}");
    });
}

/// tick と応答のコールバックが落ちると、そのインスタンスに context を持つ処理中の要求（応答を待つもの・前の段を終えたもの）は
/// `failure_policy` に従う
#[cfg(feature = "metrics")]
#[test]
fn f425_requests_in_flight_follow_the_policy_when_a_root_callback_fails() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (name, phase, trigger, parts) in [
            (
                "f425-tick-fails",
                "tick",
                2,
                Parts {
                    configure: EVERY_MS,
                    tick: "(if (i32.gt_u (global.get $requests) (i32.const 1)) (then unreachable))",
                    ..Default::default()
                },
            ),
            (
                "f425-response-fails",
                "http_call_response",
                3,
                Parts {
                    headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))",
                    response: "unreachable",
                    ..Default::default()
                },
            ),
        ] {
            let (engine, m) = start(name, parts, 100);
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            let done = Request::on(&engine, &m);
            assert_eq!(outcome(done.request(2).await), Ok(2));
            let r = Request::on(&engine, &m);
            let mut waiting = Box::pin(async move { r.request(5).await });
            advance(&mut waiting, 3).await;
            let r = Request::on(&engine, &m);
            assert_eq!(outcome(r.request(trigger).await), Ok(trigger));
            if phase == "http_call_response" {
                HOLD_HTTP_CALLS.with(|h| h.set(false));
            }
            until(name, || {
                failures_with(name, phase, "trap", "continued") >= 1.0
            })
            .await;
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            assert_eq!(outcome(waiting.await), Err(503), "{name}");
            assert_eq!(outcome(done.response().await), Err(503), "{name}");
        }
    });
}

/// root のコールバックからの呼び出しも、権限（`allow_http_calls`・`allowed_upstreams`）の外は断られる
#[test]
fn f425_root_callbacks_cannot_call_what_is_not_allowed() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NOT_ALLOWED: u32 = 13;
    const BAD_ARGUMENT: u32 = 2;
    crate::runtime::block_on(async {
        let parts = Parts {
            configure: EVERY_MS,
            tick: "(call $period (i32.const 0)) (call $send)",
            ..Default::default()
        };
        let (engine, m) = start_with("f425-no-calls", parts, 100, Metering::Fuel, |c| {
            c.allow_http_calls = false;
        });
        let s = look_until(&engine, &m, "the tick", |s| s.ticks == 1).await;
        assert_eq!((s.status, s.sent), (NOT_ALLOWED, 0), "{s:?}");

        // 許可した上流へは出せ、その応答のコールバックから別の名前へは出せない
        let parts = Parts {
            configure: "(call $send)",
            response: "(global.set $len (i32.const 7)) (call $send)",
            ..Default::default()
        };
        let (engine, m) = start_with("f425-one-upstream", parts, 100, Metering::Fuel, |c| {
            c.allowed_upstreams = vec!["no-such-upstream".to_string()];
        });
        let s = look_until(&engine, &m, "the response", |s| s.responses == 1).await;
        assert_eq!((s.status, s.sent), (BAD_ARGUMENT, 1), "{s:?}");
    });
}

/// 切れた要求の失敗の応答は、その要求の context を消してから届ける（終わった context が 1 回に消す数より多く溜まっていても）
#[test]
fn f425_the_context_of_an_abandoned_call_is_deleted_first() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "f425-gone";
        let parts = Parts {
            response: "(global.set $seen (global.get $gone))",
            ..Default::default()
        };
        let (engine, m) = start(NAME, parts, 100);
        look(&engine, &m).await;
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let mut others = Vec::new();
        for _ in 0..9 {
            let r = Request::on(&engine, &m);
            assert_eq!(outcome(r.request(2).await), Ok(2));
            others.push(r);
        }
        let r = Request::on(&engine, &m);
        let mut waiting = Box::pin(async move { r.request(5).await });
        advance(&mut waiting, 3).await;
        drop(others);
        drop(waiting);
        let root = root_of(&engine, NAME);
        until("the failure", || root.sending() == 0).await;
        let s = look(&engine, &m).await;
        assert_eq!((s.configured, s.responses, s.seen), (1, 1, 1), "{s:?}");
        HOLD_HTTP_CALLS.with(|h| h.set(false));
    });
}

/// 前の要求の `response.code_details` は、root のコールバックにも後始末にも見えない
#[test]
fn f425_root_callbacks_do_not_read_the_details_of_a_request() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    const NOT_FOUND: u32 = 1;
    /// `response.code_details` を読んだ結果を `$seen` に置く
    const READ: &str = "(global.set $seen (call $get_property (i32.const 64) (i32.const 21)
        (i32.const 200) (i32.const 204)))";
    /// ヘッダが 3 つなら、details の付いたローカル応答を返す
    const DETAILS: &str = "(if (i32.eq (local.get $n) (i32.const 3)) (then
        (drop (call $slr (i32.const 200) (i32.const 96) (i32.const 2) (i32.const 0) (i32.const 0)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))";
    fn readable(c: &mut ModuleCapabilities) {
        c.allowed_properties = vec!["response.*".to_string()];
    }
    crate::runtime::block_on(async {
        let parts = Parts {
            configure: EVERY_MS,
            tick: READ,
            headers: DETAILS,
            ..Default::default()
        };
        let (engine, m) = start_with("f425-details-tick", parts, 100, Metering::Fuel, readable);
        let r = Request::on(&engine, &m);
        assert_eq!(outcome(r.request(3).await), Err(200));
        let ticks = look(&engine, &m).await.ticks;
        let s = look_until(&engine, &m, "a tick", |s| s.ticks > ticks).await;
        assert_eq!(s.seen, NOT_FOUND, "{s:?}");

        // 後始末（`proxy_on_delete`）: 周期の無いモジュール
        let parts = Parts {
            headers: DETAILS,
            delete: READ,
            ..Default::default()
        };
        let (engine, m) = start_with("f425-details-delete", parts, 100, Metering::Fuel, readable);
        let r = Request::on(&engine, &m);
        assert_eq!(outcome(r.request(3).await), Err(200));
        r.log().await;
        // ログまで行かずに終わった要求の context は、次の利用で消す
        let r = Request::on(&engine, &m);
        assert_eq!(outcome(r.request(2).await), Ok(2));
        drop(r);
        let s = look(&engine, &m).await;
        assert_eq!((s.deleted, s.seen), (2, NOT_FOUND), "{s:?}");
    });
}

/// 短い行を並べた見出しも、溜めている応答の合計に数える
#[test]
fn f425_the_headers_that_wait_for_the_root_are_bounded() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    // 100 本を同時に送る
    let _sockets = many_sockets();
    crate::runtime::block_on(async {
        let mut response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n".to_vec();
        response.extend(b"a:\r\n".repeat(15_000));
        response.extend(b"\r\n");
        let _upstream = Upstream::replying(response);
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let parts = Parts {
            // 失敗の応答（本文が在る）の数を `requests` に数える
            response: "(if (local.get $body)
              (then (global.set $requests (i32.add (global.get $requests) (i32.const 1)))))",
            headers:
                "(global.set $requests (i32.const 0))
              (loop $next (call $send) (br_if $next (i32.lt_u (global.get $sent) (i32.const 100))))",
            ..Default::default()
        };
        const NAME: &str = "f425-fields";
        let (engine, m) = start(NAME, parts, 100);
        send_headers(&engine, &m, 2).await;
        let root = root_of(&engine, NAME);
        let (slot, inst) = hold(&engine, NAME);
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        let queued = || slot.queue().queued + root.queued_turns();
        until("the exchanges end", || queued() == 100).await;
        let (held, most) = root.held();
        assert!(most <= MAX_HELD_BODIES, "{most}");
        assert!(held > MAX_HELD_BODIES / 2, "{held}");
        slot.release(inst);
        drop(slot);
        let s = look_until(&engine, &m, "the responses", |s| s.responses == 100).await;
        assert!((1..100).contains(&s.requests), "{s:?}");
        until("the calls end", || root.sending() == 0).await;
        assert_eq!(root.held().0, 0);
        assert_eq!(s.configured, 1);
    });
}

/// 列で待っている間に許可から外れた呼び出しは、送らずに失敗の応答にする
#[test]
fn f425_waiting_calls_are_checked_again_before_they_are_sent() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    // 256 本（製品の同時に送る数）を同時に送る
    let _sockets = many_sockets();
    crate::runtime::block_on(async {
        let upstream = Upstream::start(2);
        let parts = || {
            Parts {
            // 本文が 2 バイトでない（失敗の）応答の数を `requests` に数える
            response: "(if (i32.ne (local.get $body) (i32.const 2))
              (then (global.set $requests (i32.add (global.get $requests) (i32.const 1)))))",
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then
              (global.set $requests (i32.const 0))
              (loop $next (call $send) (br_if $next (i32.lt_u (global.get $sent) (i32.const 300))))))",
            ..Default::default()
        }
        };
        const NAME: &str = "f425-reloaded";
        let (engine, m) = start(NAME, parts(), 100);
        let (narrowed, _) = start_with(NAME, parts(), 100, Metering::Fuel, |c| {
            c.allowed_upstreams = vec!["another".to_string()];
        });
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        send_headers(&engine, &m, 3).await;
        turns(5).await;
        let root = root_of(&engine, NAME);
        // 256 件は検査を済ませて送っている。残りは列で待つ
        assert_eq!((root.waiting(), root.sending()), (44, 256));
        CURRENT_ENGINE.with(|e| *e.borrow_mut() = Some(narrowed));
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        let s = look_until(&engine, &m, "the responses", |s| s.responses == 300).await;
        CURRENT_ENGINE.with(|e| e.borrow_mut().take());
        assert_eq!((s.requests, upstream.accepted()), (44, 256), "{s:?}");
    });
}

/// 待っている呼び出しは、root のコールバックが出したものから先に、それぞれ届いた順に送る
#[test]
fn f425_root_calls_are_sent_first_in_order() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let limits = Limits::new(&WasmConfig::default());
        let root = Root::new(Arc::from("f425-order"), limits, Weak::new());
        for (token, by_root) in [(1, false), (2, false), (3, true), (4, false), (5, true)] {
            assert!(root.push_for_test(token, by_root));
        }
        // 送るタスクが走る前に取り出す
        assert_eq!(root.drain_for_test(), [3, 5, 1, 2, 4]);
    });
}

/// 待っている呼び出しの大きさは合わせて 64 MiB まで。送り終えれば数えは 0 に戻る
#[test]
fn f425_the_bytes_of_waiting_calls_are_bounded_and_return() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const BODY: usize = 60_000;
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        // 1 回の tick は 8 件（約 0.5 MB の写し）まで。全部（約 1,100 件）を 1 回で出すと、インタープリタと遅い確保の機械では、
        // 1 回のコールバックの実時間の上限（約 1 秒）で切られて、上限に届かない。断られた（か 3,000 件出した）ら周期を止める
        let parts = Parts {
            tick: "(global.set $blen (i32.const 60000))
              (loop $next (call $send) (br_if $next (i32.and (i32.eqz (global.get $status))
                (i32.and (i32.lt_u (global.get $sent) (i32.const 3000))
                  (i32.ne (i32.rem_u (global.get $sent) (i32.const 8)) (i32.const 0))))))
              (if (i32.or (i32.ne (global.get $status) (i32.const 0))
                    (i32.ge_u (global.get $sent) (i32.const 3000)))
                (then (call $period (i32.const 0))))",
            headers:
                "(if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))",
            ..Default::default()
        };
        const NAME: &str = "f425-bytes";
        let (engine, m) = start(NAME, parts, 100);
        send_headers(&engine, &m, 6).await;
        let root = root_of(&engine, NAME);
        until("the ticks stop", || !root.is_ticking()).await;
        let s = look(&engine, &m).await;
        let (bytes, root_bytes) = root.queued_bytes();
        assert!(
            bytes <= MAX_GLOBAL_PENDING_BYTES && bytes == root_bytes,
            "{bytes}"
        );
        assert!(bytes > MAX_GLOBAL_PENDING_BYTES - 2 * BODY, "{bytes}");
        assert_eq!(s.status, 10, "{s:?}");
        assert!(s.sent as usize <= MAX_GLOBAL_PENDING_BYTES / BODY, "{s:?}");
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        until("the calls end", || root.sending() == 0).await;
        assert_eq!(root.queued_bytes(), (0, 0));
    });
}

/// ランタイムの在るワーカーで、出したインスタンスの分からない呼び出しは、ほかの道で送らずに捨てて数える
#[test]
fn f425_a_call_without_its_instance_is_dropped() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "f425-no-slot";
        let call = PendingHttpCall {
            token: 1,
            upstream: "no-such-upstream".to_string(),
            timeout_ms: 1,
            headers: Vec::new(),
            body: Vec::new(),
            trailers: Vec::new(),
        };
        let dropped = dropped_calls();
        assert!(!send(u32::MAX, NAME, call, false));
        assert!(global_pending_tokens(NAME).is_empty());
        assert_eq!(dropped_calls(), dropped + 1);
    });
}
