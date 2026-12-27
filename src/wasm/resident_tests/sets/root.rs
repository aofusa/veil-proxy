//! 使い回すインスタンスの root が後で受けるコールバック（`super::super::super::root`）: 周期の `proxy_on_tick`（B-967）と、
//! 待たない `proxy_http_call` の応答（B-966）

use super::super::super::root::after_failed_ticks;
use super::*;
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
  (func $send
    (global.set $status (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 128)))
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
  (func (export "proxy_on_http_call_response") (param $c i32) (param i32 i32 i32 i32)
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
    let engine = with_module(&module(parts), |path| {
        let defaults = WasmDefaults {
            max_execution_time_ms: cpu_ms,
            yield_interval_us: 1,
            ..Default::default()
        };
        let mut config = wasm_config(path, &[name], true, CLOSED, defaults, Metering::Fuel);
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

fn root_of(engine: &FilterEngine, name: &str) -> Rc<super::super::super::root::Root> {
    engine.get_module(name).unwrap().pool.root().unwrap()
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

/// 待つ呼び出しは 4,096 件まで（同時に送っている 256 件のほかに）: root のコールバックでは断り（INTERNAL_FAILURE）、要求の段が
/// 残したものは捨てる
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

#[test]
fn b967_failing_ticks_wait_longer_each_time() {
    let waits: Vec<_> = (0..9).map(|n| after_failed_ticks(n).as_millis()).collect();
    assert_eq!(waits, [0, 10, 20, 40, 80, 160, 320, 640, 1000]);
    assert_eq!(after_failed_ticks(u32::MAX), Duration::from_secs(1));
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
