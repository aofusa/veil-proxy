//! 使い回すインスタンスの root が後で受けるコールバック（`super::super::super::root`）: 周期の `proxy_on_tick`（B-967）と、
//! 待たない `proxy_http_call` の応答（B-966）

use super::super::super::metering::Limits;
use super::super::super::root::{after_failures, HeldBody, Root, MAX_HELD_BODIES};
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
  (memory (export "memory") 1)
  (data (i32.const 32) "no-such-upstream")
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
    (global.set $status (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 60000) (i32.const 128)))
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
  (func (export "proxy_on_request_headers") (param i32) (param $n i32) (param i32) (result i32)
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
    (if (i32.eq (local.get $n) (i32.const 5)) (then (call $send) (return (i32.const 1))))
    (global.set $requests (i32.add (global.get $requests) (i32.const 1)))
    {headers}
    (i32.const 0))
  (func (export "proxy_on_delete") (param i32)
    (global.set $deleted (i32.add (global.get $deleted) (i32.const 1))))
)"#,
        configure = p.configure,
        tick = p.tick,
        response = p.response,
        headers = p.headers,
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
    let engine = with_module(&module(parts), |path| {
        let defaults = WasmDefaults {
            max_execution_time_ms: cpu_ms,
            yield_interval_us: 1,
            ..Default::default()
        };
        let mut config = wasm_config(path, &[name], true, CLOSED, defaults, metering);
        config.modules[0].capabilities.max_http_calls = usize::MAX;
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

/// 落ちるまで、このスレッドの `http_call` の宛先になる上流。接続ごとに、要求の見出しを読んでから `body` バイトの本文を返して閉じる
struct Upstream(std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>);

impl Upstream {
    fn start(body: usize) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {body}\r\n\r\n").into_bytes();
        response.resize(response.len() + body, b'x');
        let response: Arc<[u8]> = response.into();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let (Ok(mut stream), response) = (stream, Arc::clone(&response)) else {
                    continue;
                };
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
        Self(addr, done)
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
        let parts = Parts {
            tick: "(call $period (i32.const 0))
              (loop $next (call $send) (br_if $next (i32.and (i32.eqz (global.get $status))
                (i32.lt_u (global.get $sent) (i32.const 10000)))))",
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (call $send)))
              (if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))",
            ..Default::default()
        };
        let (engine, m) = start("b966-bound", parts, 100);
        assert_eq!(outcome(Request::on(&engine, &m).request(6).await), Ok(6));
        let root = root_of(&engine, "b966-bound");
        // 遅い機械では、tick の終わりを待つ要求が列の待ちの上限（約 1 秒）に当たる。要求を出さずに待つ
        until("the only tick", || !root.is_ticking()).await;
        let s = look(&engine, &m).await;
        assert_eq!((s.status, s.ticks, s.configured), (10, 1, 1), "{s:?}");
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
            headers: "(if (i32.eq (local.get $n) (i32.const 3)) (then (loop $next (call $send)
                (br_if $next (i32.rem_u (global.get $sent) (i32.const 1000))))))
              (if (i32.eq (local.get $n) (i32.const 6)) (then (call $period (i32.const 1))))",
            ..Default::default()
        };
        const NAME: &str = "f425-reserved";
        let (engine, m) = start(NAME, parts, 100);
        for _ in 0..6 {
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
        // 長さの分かっている応答の確保は、ちょうどその長さ
        assert_eq!(held % MIB, 0, "{held}");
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
