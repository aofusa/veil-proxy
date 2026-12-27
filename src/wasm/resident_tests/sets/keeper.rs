//! 使い回すインスタンスを、要求を待たずに作る（`super::super::super::keeper`）

use super::super::super::keeper::{is_running, keep_residents};
use super::*;

/// 係が作り終えるまで待つ
async fn settled() {
    while is_running() {
        yield_now().await;
    }
}

/// モジュール `m` の、`route` の設定のインスタンスを作っている間なら、待っている人の数
fn starting(engine: &FilterEngine, route: &ModuleRef) -> Option<usize> {
    let module = engine.get_module("m").unwrap();
    let resident = module.pool.resident(route.configuration.as_ref().unwrap());
    resident.start_queue().map(|q| q.queued)
}

/// 起こされたか
#[derive(Default)]
struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// `done` になるまで待つ（ならなければ落ちる）
async fn until(what: &str, done: impl Fn() -> bool) {
    let since = std::time::Instant::now();
    while !done() {
        assert!(since.elapsed() < Duration::from_secs(60), "{what}");
        yield_now().await;
    }
}

/// `engine` を使う設定（ルートの表は読み込みごとに別のもの）
fn loaded(engine: &Arc<FilterEngine>) -> crate::config::RuntimeConfig {
    const ROUTE: &str = "conditions = { path = \"/a\" }\n\
        action = { type = \"Respond\", status = 200, body = \"ok\" }";
    let mut router = crate::routing::OptimizedRouter::with_cache_capacity(16);
    router.add_route(0, None, Some("/a"), None);
    router.finalize();
    crate::config::RuntimeConfig {
        route: Arc::new(vec![toml::from_str(ROUTE).unwrap()]),
        optimized_router: Arc::new(router),
        wasm_filter_engine: Some(Arc::clone(engine)),
        ..Default::default()
    }
}

/// `config` のルートの要求（ワーカーのルートの表が、この設定のものになる）
fn route(config: &crate::config::RuntimeConfig) {
    let ip = "127.0.0.1:1".parse().unwrap();
    let found = crate::upstream::find_backend_unified(b"h", b"/a", b"GET", &[], b"", &ip, config);
    assert!(found.is_some());
}

/// 今の設定が `config` のワーカーのアイドル点
async fn idle(config: &crate::config::RuntimeConfig) {
    crate::upstream::release_routes_not_of(config);
    keep_residents(config.wasm_filter_engine.as_ref());
    settled().await;
}

/// 使い回すモジュールの組だけを、要求を待たずに作る。要求はそのインスタンスを使い、組の一覧が同じなら係はもう動かない
#[test]
fn f425_instances_start_without_a_request() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let modules = [("m", true), ("n", false)];
        let routes = [("m", None), ("m", Some("b")), ("n", None)];
        let (site, resolved) = Site::start(MODULE, &modules, CLOSED, 2, 1, &routes);
        assert_eq!(site.instances(), (0, 0));
        keep_residents(Some(&site.engine));
        settled().await;
        assert_eq!(site.instances(), (2, 0));
        assert_eq!(site.engine.pooled_instances("n"), 0);
        keep_residents(Some(&site.engine));
        assert!(!is_running(), "the same set");
        for m in &resolved[..2] {
            let c = counts_on(&site.engine, m).await;
            assert_eq!((c.created, c.configured), (1, 1));
        }
        assert_eq!(site.instances(), (2, 0));
    });
}

/// `[wasm]` の無い設定・使い回すモジュールの無い設定では、タスクを起こさない
#[test]
fn f425_nothing_starts_without_reused_modules() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        keep_residents(None);
        assert!(!is_running());
        let routes = [("m", None), ("m", Some("b"))];
        let (site, _) = Site::start(MODULE, &[("m", false)], CLOSED, 2, 1, &routes);
        keep_residents(Some(&site.engine));
        assert!(!is_running());
        // 使い回すモジュールが在っても、どのルートも使わない
        let (unused, _) = Site::start(MODULE, &[("m", true)], CLOSED, 2, 1, &[]);
        keep_residents(Some(&unused.engine));
        assert!(!is_running());
        keep_residents(None);
        assert!(!is_running());
    });
}

/// 作っている途中に来た要求は、2 つ目を作らずに、同じ 1 回を待つ
#[test]
fn f425_a_request_joins_the_instance_being_started() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (site, resolved) = Site::start(
            &slow_start(3000),
            &[("m", true)],
            CLOSED,
            0,
            1,
            &[("m", None)],
        );
        let module = site.engine.get_module("m").unwrap();
        let configuration = resolved[0].configuration.as_ref().unwrap();
        let starting = || module.pool.resident(configuration).start_queue();
        keep_residents(Some(&site.engine));
        while starting().is_none() {
            assert!(is_running());
            yield_now().await;
        }
        let c = counts_on(&site.engine, &resolved[0]).await;
        assert_eq!((c.created, c.configured), (1, 1));
        settled().await;
        assert_eq!(site.instances(), (1, 0));
        assert_eq!(counts_on(&site.engine, &resolved[0]).await.created, 2);
    });
}

/// エンジンを引き継ぐリロード: 新しい組を要求なしに作り、使わなくなった組は、処理中の要求が終われば無くなる
#[test]
fn f425_a_reload_starts_the_new_configurations() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (site, old) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
        keep_residents(Some(&site.engine));
        settled().await;
        let a = Request::on(&site.engine, &old[0]);
        assert_eq!(outcome(a.request(2).await), Ok(2));
        let new = site.adopt(&[("m", Some("b"))]);
        keep_residents(Some(&site.engine));
        settled().await;
        assert_eq!(site.instances(), (1, 1));
        assert_eq!(outcome(a.response().await), Ok(2));
        a.log().await;
        assert_eq!(site.instances(), (1, 0));
        assert_eq!(counts_on(&site.engine, &new[0]).await.created, 1);
    });
}

/// 作っている間に使われなくなった組のインスタンスは、処理中の要求が使う、前に交代したインスタンスを追い出さない
#[test]
fn f425_an_unwanted_start_does_not_displace_a_request() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (site, old) = Site::start(
            &slow_start(3000),
            &[("m", true)],
            CLOSED,
            0,
            1,
            &[("m", None)],
        );
        let a = Request::on(&site.engine, &old[0]);
        assert_eq!(outcome(a.request(2).await), Ok(2));
        let b = site.adopt(&[("m", Some("b"))]);
        let module = site.engine.get_module("m").unwrap();
        let b = b[0].configuration.as_ref().unwrap();
        keep_residents(Some(&site.engine));
        while module.pool.resident(b).start_queue().is_none() {
            assert!(is_running());
            yield_now().await;
        }
        assert_eq!(site.instances(), (0, 1));
        site.reload(&[("m", Some("c"))]);
        keep_residents(Some(&site.engine));
        settled().await;
        assert_eq!(site.instances(), (1, 1));
        assert_eq!(outcome(a.response().await), Ok(2));
        a.log().await;
        assert_eq!(site.instances(), (1, 0));
    });
}

/// エンジンを作り直すリロード: Wasm の要求の来ないワーカーも、先に作った前のエンジンのインスタンスを手放す。処理中の要求は前の
/// ものを最後まで使い、終われば前のエンジンは残らない
#[test]
fn f425_a_replaced_engine_is_released() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for in_use in [false, true] {
            let start = || Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
            let ((old, routes), (new, _)) = (start(), start());
            keep_residents(Some(&old.engine));
            settled().await;
            assert_eq!(old.instances(), (1, 0));
            let a = Request::on(&old.engine, &routes[0]);
            if in_use {
                assert_eq!(outcome(a.request(2).await), Ok(2));
            }
            old.engine.residents().retire();
            crate::wasm::release_stale_worker_engine(Some(&new.engine));
            keep_residents(Some(&new.engine));
            settled().await;
            assert_eq!(old.engine.pooled_instances("m"), 0, "in use: {in_use}");
            assert_eq!(new.instances(), (1, 0));
            if in_use {
                assert_eq!(outcome(a.response().await), Ok(2));
                a.log().await;
            }
            let engine = Arc::downgrade(&old.engine);
            drop((a, old));
            assert!(engine.upgrade().is_none(), "in use: {in_use}");
            super::super::super::resident::release_local();
        }
    });
}

/// 作れなかった組: 係は繰り返さず、`fail_open` の要求は素通しになる
#[test]
fn f425_a_failed_start_does_not_stop_the_worker() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        const REFUSES: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 0)))"#;
        let open = FailurePolicy::FailOpen;
        let (site, routes) = Site::start(REFUSES, &[("m", true)], open, 0, 1, &[("m", None)]);
        keep_residents(Some(&site.engine));
        settled().await;
        assert_eq!(site.instances(), (0, 0));
        keep_residents(Some(&site.engine));
        assert!(!is_running());
        let r = Request::on(&site.engine, &routes[0]).request(1).await;
        assert_eq!(outcome(r), Ok(1));
    });
}

/// B-1179: 要求を処理したワーカーでも、エンジンを引き継ぐリロードの後のアイドル点は、変わらない組のインスタンスと root の状態を
/// 残す。長い要求を残したままリロードを繰り返しても、インスタンスは枠（1 つの組に 2 つ）の中に収まる
#[test]
fn b1179_an_idle_worker_keeps_unchanged_instances_over_reloads() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        POOL_EXHAUSTED.with(|n| n.set(0));
        // 枠は 2 × 2 組 × 1 スレッド = 4 つだけ
        let start = [("m", None), ("m", Some("r0"))];
        let (site, mut routes) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &start);
        let config = loaded(&site.engine);
        idle(&config).await;
        route(&config);
        let kept = routes[0].clone();
        let long = Request::on(&site.engine, &kept);
        assert_eq!(outcome(long.request(2).await), Ok(2));
        let mut leaving = Vec::new();
        for i in 0..10u8 {
            let next = if i % 2 == 0 { "r1" } else { "r0" };
            // 替わる組にも、長い要求が残る
            let r = Request::on(&site.engine, &routes[1]);
            assert_eq!(outcome(r.request(2).await), Ok(2), "reload {i}");
            leaving.push(r);
            routes = site.adopt(&[("m", None), ("m", Some(next))]);
            let config = loaded(&site.engine);
            idle(&config).await;
            assert_eq!(
                site.instances(),
                (2, usize::from(i + 1).min(2)),
                "reload {i}"
            );
            let c = counts_on(&site.engine, &kept).await;
            assert_eq!((c.created, c.configured), (i + 2, 1), "reload {i}");
            route(&config);
        }
        assert_eq!(outcome(long.response().await), Ok(2));
        assert_eq!(outcome(leaving[9].response().await), Ok(2));
        assert_eq!(outcome(leaving[0].response().await), Err(503));
        assert_eq!(POOL_EXHAUSTED.with(Cell::get), 0);
        crate::upstream::release_worker_routes();
        assert_eq!(site.instances().0, 0, "the end of the worker");
    });
}

/// 作っている途中でエンジンを作り直すリロードが来ても、前のエンジンのインスタンスは残らない（待っている要求が在れば、その要求が
/// 前のもので終わってから）。次のエンジンのものは、その後に作る
#[test]
fn f425_an_engine_can_be_replaced_while_an_instance_starts() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for waits in [false, true] {
            let start =
                |module: &str| Site::start(module, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
            let ((old, routes), (new, _)) = (start(&slow_start(30_000)), start(MODULE));
            let config = loaded(&old.engine);
            route(&config);
            crate::upstream::release_routes_not_of(&config);
            keep_residents(Some(&old.engine));
            until("the first start", || {
                starting(&old.engine, &routes[0]).is_some()
            })
            .await;
            let order = Rc::new(RefCell::new(Vec::new()));
            let a = Request::on(&old.engine, &routes[0]);
            if waits {
                let a = a.clone();
                run(&order, "a", async move {
                    assert_eq!(outcome(a.request(2).await), Ok(2));
                });
                turns(1).await;
                assert!(order.borrow().is_empty());
            }
            old.engine.residents().retire();
            assert!(starting(&old.engine, &routes[0]).is_some());
            idle(&loaded(&new.engine)).await;
            assert_eq!(new.instances(), (1, 0), "waits: {waits}");
            assert_eq!(old.instances(), (0, 0), "waits: {waits}");
            if waits {
                done(&order, 1).await;
                assert_eq!(outcome(a.response().await), Ok(2));
                a.log().await;
            }
            let engine = Arc::downgrade(&old.engine);
            drop((a, old, config));
            assert!(engine.upgrade().is_none(), "waits: {waits}");
            crate::upstream::release_worker_routes();
        }
    });
}

/// 係が作り始める前・作っている途中にワーカーが終わっても、作りかけも、係が持つエンジンも残らない（枠も返る）
#[test]
fn f425_a_worker_can_end_while_an_instance_starts() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let routes = [("m", None)];
    let slow = slow_start(30_000);
    let (site, resolved) = Site::start(&slow, &[("m", true)], CLOSED, 0, 1, &routes);
    let engine = site.engine;
    // 枠は 2 つだけ
    for started in [false, true, false, true, false, true] {
        let (shared, resolved) = (Arc::clone(&engine), resolved.clone());
        let worker = Arc::clone(&engine);
        std::thread::spawn(move || {
            crate::runtime::block_on(async move {
                keep_residents(Some(&worker));
                if started {
                    until("the start", || starting(&worker, &resolved[0]).is_some()).await;
                }
                assert!(is_running());
                crate::runtime::shutdown_thread();
                assert!(!is_running());
                crate::upstream::release_worker_routes();
            });
            // 試験とこのスレッド
            assert_eq!(Arc::strong_count(&shared), 2, "started: {started}");
        })
        .join()
        .unwrap();
    }
    crate::runtime::block_on(async move {
        assert_eq!(counts_on(&engine, &resolved[0]).await.created, 1);
        super::super::super::resident::release_local();
    });
}

/// B-1180: 接続の外のタスク（係・作っている途中で落ちた要求の続き）が、インスタンスを作る間に panic しても、ワーカーは止まらない。
/// 同じ 1 回を待つ要求は `failure_policy` どおりに終わり、係は残りの組を作り、次の要求が作り直す
#[test]
fn b1180_a_panic_in_a_start_fails_the_waiting_requests() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for (policy, expected) in [(CLOSED, Err(503)), (FailurePolicy::FailOpen, Ok(2))] {
            for keeper in [true, false] {
                let what = format!("keeper: {keeper}, {expected:?}");
                let routes = [("m", None), ("m", Some("b"))];
                let slow = slow_start(30_000);
                // 枠は 2 × 2 組 × 1 スレッド = 4 つだけ
                let (site, routes) = Site::start(&slow, &[("m", true)], policy, 0, 1, &routes);
                let request = |m| Request::on(&site.engine, m);
                METRIC_PANICS.with(|p| p.set(1));
                if keeper {
                    keep_residents(Some(&site.engine));
                } else {
                    let r = request(&routes[0]);
                    abandon(async move { r.request(2).await }, 1).await;
                }
                // タスクが作り始めて、最初の席にいる（係がどちらの組から始めるかは決まっていない）
                let building = || {
                    routes
                        .iter()
                        .position(|m| starting(&site.engine, m) == Some(1))
                };
                until(&what, || building().is_some()).await;
                let building = &routes[building().unwrap()];
                // 同じ 1 回を待つ要求。1 度だけ進めておき、起こされるまで進めない（作るのを進めるのはタスクだけになる）
                let a = request(building);
                let mut waiting = Box::pin(a.request(2));
                let woken = Arc::new(Woken::default());
                let waker = Waker::from(Arc::clone(&woken));
                let polled = waiting.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending(), "{what}");
                assert_eq!(starting(&site.engine, building), Some(2), "{what}");
                assert_eq!(METRIC_PANICS.with(Cell::get), 1, "{what}");
                woken.0.store(false, std::sync::atomic::Ordering::Relaxed);
                let woken = || woken.0.load(std::sync::atomic::Ordering::Relaxed);
                until(&format!("{what}: not woken"), woken).await;
                assert_eq!(METRIC_PANICS.with(Cell::get), 0, "{what}");
                assert_eq!(outcome(waiting.await), expected, "{what}");
                settled().await;
                assert_eq!(site.instances(), (usize::from(keeper), 0), "{what}");
                let c = counts_on(&site.engine, building).await;
                assert_eq!((c.created, c.configured), (1, 1), "{what}");
                super::super::super::resident::release_local();
            }
        }
    });
}

/// B-1180: 落ちた要求のコールバックの続きが panic しても、ワーカーは止まらない。そのインスタンスは捨てられ（トラップと同じ）、
/// 待っていた要求は新しいインスタンスで進む
#[test]
fn b1180_a_panic_in_an_abandoned_callback_discards_the_instance() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (site, m) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
        let request = || Request::on(&site.engine, &m[0]);
        let other = request();
        assert_eq!(outcome(other.request(2).await), Ok(2));
        METRIC_PANICS.with(|p| p.set(1));
        let dropped = request();
        abandon(async move { dropped.request(4).await }, 3).await;
        let results = Rc::new(RefCell::new(Vec::new()));
        let (waiting, seen) = (request(), Rc::clone(&results));
        crate::runtime::spawn(async move {
            let r = outcome(waiting.request(2).await);
            seen.borrow_mut().push(r);
        });
        turns(3).await;
        assert!(results.borrow().is_empty());
        until("the waiting request", || !results.borrow().is_empty()).await;
        assert_eq!(*results.borrow(), [Ok(2)]);
        assert_eq!(METRIC_PANICS.with(Cell::get), 0);
        assert_eq!(outcome(other.response().await), Err(503), "gone");
        let c = counts_on(&site.engine, &m[0]).await;
        assert_eq!((c.created, c.configured), (2, 1));
        assert_eq!(site.instances(), (1, 0));
    });
}
