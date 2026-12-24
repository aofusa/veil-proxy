//! F-425: 使い回すインスタンスの組を中身で揃える・リロードで使わなくなった組を手放す・インスタンスの枠（`super::super::resident_set`）

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Barrier;

use super::super::resident::release_unused;
use super::super::resident_set::{EngineResidents, InstanceQuota, ResidentSet, ResidentSetBuilder};
use super::super::types::PoolingConfig;
use super::*;
use crate::wasm_plugin_config::PluginConfiguration;

/// `[wasm]` と、それを読み込んだエンジン
struct Site {
    config: WasmConfig,
    engine: Arc<FilterEngine>,
}

/// ルートのモジュールと設定の上書き
type Route = (&'static str, Option<&'static str>);

/// 設定の読み込みと同じに、ルートの設定を揃える（リロードでは `previous` のエンジンの一覧に）
fn resolve(
    config: &WasmConfig,
    previous: Option<&FilterEngine>,
    routes: &[Route],
) -> (Vec<ModuleRef>, Arc<ResidentSet>) {
    let previous = previous.and_then(|e| e.residents().set());
    let mut set = ResidentSetBuilder::new(Some(config), previous);
    let raw = |c: &str| PluginConfiguration::Raw(c.to_string());
    let modules = routes
        .iter()
        .map(|(name, over)| {
            let base = config.modules.iter().find(|m| m.name == *name);
            let over = over.map(raw);
            let c = PluginConfiguration::merge_over(base.map(|m| &m.configuration), over.as_ref())
                .unwrap();
            ModuleRef::new(name.to_string(), Some(set.share(name, c.to_bytes())))
        })
        .collect();
    (modules, set.finish())
}

impl Site {
    /// `modules`（名前と `instance_reuse`。基本の設定は `base`）で起動する。枠は、使い回さないインスタンスが `memories`、
    /// 要求の段を走らせるスレッドが `threads`
    fn start(
        module: &str,
        modules: &[(&'static str, bool)],
        policy: FailurePolicy,
        memories: u32,
        threads: usize,
        routes: &[Route],
    ) -> (Self, Vec<ModuleRef>) {
        let mut loaded = None;
        let engine = with_module(module, |path| {
            let names: Vec<_> = modules.iter().map(|(name, _)| *name).collect();
            let mut defaults = WasmDefaults {
                yield_interval_us: 1,
                ..Default::default()
            };
            defaults.pooling.total_memories = memories;
            defaults.pooling.total_tables = memories;
            let mut config = wasm_config(path, &names, true, policy, defaults, Metering::Fuel);
            for (m, (_, reuse)) in config.modules.iter_mut().zip(modules) {
                m.instance_reuse = *reuse;
                m.configuration = PluginConfiguration::Raw("base".to_string());
            }
            let (resolved, set) = resolve(&config, None, routes);
            let engine = FilterEngine::with_residents(&config, Some(set), threads);
            loaded = Some((config, resolved));
            Arc::new(engine.expect("engine"))
        });
        let (config, resolved) = loaded.unwrap();
        (Self { config, engine }, resolved)
    }

    /// エンジンを引き継ぐリロード。このワーカーのルートの表も替わる
    fn reload(&self, routes: &[Route]) -> Vec<ModuleRef> {
        let modules = self.adopt(routes);
        release_unused();
        modules
    }

    /// [`Self::reload`] で、このワーカーのルートの表がまだ替わっていない
    fn adopt(&self, routes: &[Route]) -> Vec<ModuleRef> {
        let (modules, set) = resolve(&self.config, Some(&self.engine), routes);
        self.engine.residents().fits(&set).expect("room");
        self.engine.residents().adopt(set);
        modules
    }

    /// このスレッドの (新しい要求に使う, 交代した) `m` のインスタンスの数
    fn instances(&self) -> (usize, usize) {
        (
            self.engine.pooled_instances("m"),
            self.engine.retired_instances("m"),
        )
    }
}

const CLOSED: FailurePolicy = FailurePolicy::FailClosed;

/// 全部の要求を 403 で断る
const DENY: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)))"#;

/// 同じ設定を使うルートが枠の数より多くても、断るフィルタは素通りせず、使い回さないモジュールも動く
#[test]
pub(super) fn f425_routes_sharing_a_configuration_do_not_exhaust_the_slots() {
    crate::runtime::block_on(async {
        let mut routes = vec![("deny", None); 24];
        routes.push(("other", None));
        let modules = [("deny", true), ("other", false)];
        let (site, resolved) = Site::start(DENY, &modules, FailurePolicy::FailOpen, 8, 1, &routes);
        let mut seen = Vec::new();
        for m in resolved.iter().chain(&resolved) {
            seen.push(outcome(Request::on(&site.engine, m).request(1).await));
        }
        assert_eq!(seen, [Err(403); 50], "Ok = the filter was skipped");
    });
}

/// 同じ中身の設定のルートは 1 つのインスタンスを使い（基本の設定と同じ中身の上書き・設定を持たない参照も）、違う中身は別の
/// インスタンスを使う
#[test]
pub(super) fn f425_equal_configurations_share_one_instance() {
    crate::runtime::block_on(async {
        let routes = [
            ("m", None),
            ("m", Some("base")),
            ("m", Some("b")),
            ("m", Some("b")),
            ("m", Some("b")),
            ("m", Some("c")),
        ];
        let (site, mut resolved) = Site::start(MODULE, &[("m", true)], CLOSED, 8, 1, &routes);
        resolved.push(ModuleRef::from_name("m"));
        let mut created = Vec::new();
        for m in &resolved {
            created.push(counts_on(&site.engine, m).await.created);
        }
        assert_eq!(created, [1, 2, 1, 2, 3, 1, 3]);
        assert_eq!(site.instances(), (3, 0));
        assert_eq!(site.engine.residents().set().unwrap().len(), 3);
    });
}

/// 中身の変わらない、エンジンを引き継ぐリロードでは、インスタンスも root の数えも残る（ルートの並びが変わっても）
#[test]
pub(super) fn f425_unchanged_reloads_keep_the_instance_and_its_state() {
    crate::runtime::block_on(async {
        let routes = [("m", None), ("m", Some("b"))];
        let (site, resolved) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &routes);
        for m in &resolved {
            assert_eq!(counts_on(&site.engine, m).await.created, 1);
        }
        for i in 0..10u8 {
            let resolved = site.reload(&[("m", Some("b")), ("m", Some("base")), ("m", None)]);
            let b = counts_on(&site.engine, &resolved[0]).await;
            assert_eq!((b.created, b.configured, b.metric), (i + 2, 1, i + 2));
            let base = counts_on(&site.engine, &resolved[1 + usize::from(i % 2)]).await;
            assert_eq!((base.created, base.metric), (i + 2, i + 2), "reload {i}");
            assert_eq!(site.instances(), (2, 0), "reload {i}");
        }
    });
}

/// どのルートも使わなくなった組のインスタンスは、使っている要求が終わると消える。処理中の要求（まだ段を呼んでいないものも）は
/// 最後まで古いインスタンスで進む
#[test]
pub(super) fn f425_an_unused_configuration_leaves_with_its_last_request() {
    crate::runtime::block_on(async {
        let routes = [("m", None), ("m", Some("b")), ("m", Some("idle"))];
        let (site, old) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &routes);
        for m in &old {
            counts_on(&site.engine, m).await;
        }
        let a = Request::on(&site.engine, &old[1]);
        assert_eq!(outcome(a.request(2).await), Ok(2));
        assert_eq!(site.instances(), (3, 0));
        // 前の設定のルートで始まり、まだ段を呼んでいない要求
        let late = Request::on(&site.engine, &old[1]);

        let new = site.reload(&[("m", None)]);
        // 使っている要求の無い "idle" はすぐ消える
        assert_eq!(site.instances(), (1, 1));
        assert_eq!(counts_on(&site.engine, &new[0]).await.created, 2);
        assert_eq!(outcome(a.response().await), Ok(2));
        assert_eq!(outcome(late.request(2).await), Ok(2));
        a.log().await;
        assert_eq!(site.instances(), (1, 1), "still in use");
        let c = counts_on(&site.engine, &old[1]).await;
        assert_eq!(
            (c.created, c.configured, c.later),
            (4, 1, 1),
            "the same instance"
        );
        assert_eq!(outcome(late.response().await), Ok(2));
        late.log().await;
        assert_eq!(site.instances(), (1, 0), "gone with the last request");

        // その後に残っていた前の設定の要求も動き、終われば何も残らない
        let last = Request::on(&site.engine, &old[1]);
        assert_eq!(outcome(last.request(2).await), Ok(2));
        assert_eq!(site.instances(), (1, 1));
        last.log().await;
        assert_eq!(site.instances(), (1, 0));
        assert_eq!(counts_on(&site.engine, &new[0]).await.created, 3);
    });
}

/// 作っている途中で、どのルートも使わなくなった組も、使う要求と一緒に消える
#[test]
pub(super) fn f425_a_configuration_can_leave_while_its_instance_starts() {
    crate::runtime::block_on(async {
        let (site, old) = Site::start(
            &slow_start(3000),
            &[("m", true)],
            CLOSED,
            0,
            1,
            &[("m", Some("b"))],
        );
        let order = Rc::new(RefCell::new(Vec::new()));
        let a = Request::on(&site.engine, &old[0]);
        let waiting = a.clone();
        run(&order, "a", async move {
            assert_eq!(outcome(waiting.request(2).await), Ok(2));
        });
        turns(3).await;
        assert!(order.borrow().is_empty());
        site.reload(&[("m", None)]);
        done(&order, 1).await;
        assert_eq!(site.instances(), (0, 1));
        assert_eq!(outcome(a.response().await), Ok(2));
        a.log().await;
        assert_eq!(site.instances(), (0, 0));
    });
}

/// ワーカーのルートの表が替わる前でも、新しい組のインスタンスを作る前に古い組を手放す
#[test]
pub(super) fn f425_a_new_configuration_replaces_the_unused_one() {
    crate::runtime::block_on(async {
        let (site, old) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
        counts_on(&site.engine, &old[0]).await;
        for name in ["b", "c", "d", "e"] {
            let new = site.adopt(&[("m", Some(name))]);
            assert_eq!(counts_on(&site.engine, &new[0]).await.created, 1, "{name}");
            assert_eq!(site.instances(), (1, 0), "{name}");
        }
    });
}

/// どのルートも使わなくなった組は、新しい組を作らないワーカーでも、ルートの表が替わった最初の要求か、要求の来ない
/// ワーカーのアイドル点で手放す
#[test]
pub(super) fn f425_a_worker_releases_unused_configurations() {
    crate::runtime::block_on(async {
        const ROUTE: &str = "conditions = { path = \"/a\" }\n\
            action = { type = \"Respond\", status = 200, body = \"ok\" }";
        let mut router = crate::routing::OptimizedRouter::with_cache_capacity(16);
        router.add_route(0, None, Some("/a"), None);
        router.finalize();
        let config = crate::config::RuntimeConfig {
            route: Arc::new(vec![toml::from_str(ROUTE).unwrap()]),
            optimized_router: Arc::new(router),
            ..Default::default()
        };
        let ip = "127.0.0.1:1".parse().unwrap();
        let request = || {
            let found =
                crate::upstream::find_backend_unified(b"h", b"/a", b"GET", &[], b"", &ip, &config);
            assert!(found.is_some());
        };
        for idle in [false, true] {
            let (site, old) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
            counts_on(&site.engine, &old[0]).await;
            request();
            site.adopt(&[]);
            request();
            assert_eq!(site.instances(), (1, 0), "the same route table");
            if idle {
                crate::wasm::release_stale_worker_engine(Some(&site.engine));
            } else {
                config.optimized_router.clear_cache();
                request();
            }
            assert_eq!(site.instances(), (0, 0), "idle: {idle}");
        }
        crate::upstream::release_worker_routes();
    });
}

/// 使い回さないインスタンスは設定の値まで作れ（今より早く尽きない・返せばまた作れる）、埋め尽くしても、使い回す
/// インスタンスの作り直しは成功する
#[test]
pub(super) fn f425_other_instances_cannot_take_the_slots_of_a_resident() {
    crate::runtime::block_on(async {
        let modules = [("m", true), ("fresh", false)];
        let routes = [("m", None), ("fresh", None)];
        let (site, resolved) = Site::start(MODULE, &modules, CLOSED, 2, 1, &routes);
        assert_eq!(counts_on(&site.engine, &resolved[0]).await.created, 1);
        HOLD_HTTP_CALLS.with(|h| h.set(true));
        let results = Rc::new(RefCell::new(Vec::new()));
        // `n` 個の要求が、`http_call` を待つ間インスタンスを持ったままになる（枠が無ければ 503）
        let hold = |n: usize| {
            for _ in 0..n {
                let r = Request::on(&site.engine, &resolved[1]);
                let results = Rc::clone(&results);
                crate::runtime::spawn(async move {
                    let r = outcome(r.request(5).await);
                    results.borrow_mut().push(r);
                });
            }
        };
        let quota = &site.engine.residents().quota;
        hold(6);
        while results.borrow().len() < 4 {
            crate::runtime::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*results.borrow(), [Err(503); 4]);
        assert_eq!(quota.used(), 2);
        // 常駐がトラップして空いた枠も、ほかには渡らない
        let trap = Request::on(&site.engine, &resolved[0]);
        assert_eq!(outcome(trap.request(3).await), Err(503));
        hold(3);
        while results.borrow().len() < 7 {
            crate::runtime::time::sleep(Duration::from_millis(10)).await;
        }
        let c = counts_on(&site.engine, &resolved[0]).await;
        assert_eq!((c.created, c.configured), (1, 1), "recreated");
        HOLD_HTTP_CALLS.with(|h| h.set(false));
        while results.borrow().len() < 9 {
            yield_now().await;
        }
        assert_eq!(results.borrow()[7..], [Ok(5); 2]);
        turns(3).await;
        assert_eq!(quota.used(), 0);
        for _ in 0..3 {
            assert_eq!(counts_on(&site.engine, &resolved[1]).await.created, 1);
        }
    });
}

/// 枠は、同時に取り合っても上限を超えて渡らず、空いていれば取れる
#[test]
pub(super) fn f425_the_quota_is_never_exceeded() {
    let pooling = |total_memories, total_tables| PoolingConfig {
        total_memories,
        total_tables,
        ..Default::default()
    };
    // 少ない方で止める
    for (memories, tables) in [(3, 9), (9, 3)] {
        let residents = EngineResidents::new(&pooling(memories, tables), None, 0);
        let taken: Vec<_> = std::iter::from_fn(|| residents.quota.take())
            .take(16)
            .collect();
        assert_eq!(taken.len(), 3);
    }
    let residents = EngineResidents::new(&pooling(3, 3), None, 0);
    let quota: &InstanceQuota = &residents.quota;
    let (held, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let mutant = crate::wasm::MUT.with(|c| c.get());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                crate::wasm::MUT.with(|c| c.set(mutant));
                for _ in 0..20_000 {
                    if let Some(permit) = quota.take() {
                        assert!(held.fetch_add(1, Ordering::SeqCst) < 3);
                        taken.fetch_add(1, Ordering::Relaxed);
                        held.fetch_sub(1, Ordering::SeqCst);
                        drop(permit);
                    }
                }
            });
        }
    });
    assert!(taken.into_inner() > 0);
    assert_eq!(quota.used(), 0);
    let all: Vec<_> = std::iter::from_fn(|| quota.take()).take(16).collect();
    assert_eq!(all.len(), 3);
}

/// 交代したインスタンスは組ごとに 1 つまで: 2 つ目が要るときは古い方を捨て、そこに context を持つ要求の以後の段を呼ばない。
/// 新しい方の要求は進む
#[test]
pub(super) fn f425_a_second_retired_instance_ends_the_oldest() {
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailReload);
        let a = Request::new(&engine, "m");
        assert_eq!(outcome(a.request(2).await), Ok(2));
        engine.reload_instances("m");
        let b = Request::new(&engine, "m");
        assert_eq!(outcome(b.request(2).await), Ok(2));
        assert_eq!(engine.retired_instances("m"), 1);
        engine.reload_instances("m");
        assert_eq!(counts(&engine, "m").await.created, 1);
        assert_eq!(engine.retired_instances("m"), 1, "only one of the two");
        assert_eq!(
            outcome(a.response().await),
            Err(503),
            "its instance is gone"
        );
        assert_eq!(outcome(b.response().await), Ok(2));
        a.log().await;
        b.log().await;
        assert_eq!(engine.retired_instances("m"), 0);
        assert_eq!(counts(&engine, "m").await.created, 2);
    });
}

/// 交代したインスタンスがコールバックの途中なら、次の交代は終わるまで待つ（途中のものは捨てても枠がすぐには空かない）
#[test]
pub(super) fn f425_a_running_retired_instance_delays_the_next_reload() {
    crate::runtime::block_on(async {
        let engine = build(&["m"], true, FailurePolicy::FailReload);
        let a = Request::new(&engine, "m");
        assert_eq!(outcome(a.request(2).await), Ok(2));
        engine.reload_instances("m");
        assert_eq!(counts(&engine, "m").await.created, 1);
        let order = Rc::new(RefCell::new(Vec::new()));
        let slow = a.clone();
        run(&order, "a", async move {
            assert_eq!(outcome(slow.response_with(4).await), Ok(4));
        });
        turns(3).await;
        engine.reload_instances("m");
        assert_eq!(counts(&engine, "m").await.created, 2, "not replaced yet");
        assert!(order.borrow().is_empty());
        done(&order, 1).await;
        assert_eq!(counts(&engine, "m").await.created, 1, "replaced");
    });
}

/// 組の替わる、引き継ぐリロードが続いても、交代したインスタンスは起動時の組の数まで（足した枠を超えない）。古い方の要求から
/// 終わり、新しい要求はいつも進む
#[test]
pub(super) fn f425_reloads_with_requests_in_flight_stay_within_the_slots() {
    crate::runtime::block_on(async {
        // 枠は 2 × 2 組 × 1 スレッド = 4 つだけ
        let start = [("m", None), ("m", Some("r0"))];
        let (site, mut routes) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &start);
        let mut waiting = Vec::new();
        for next in ["r1", "r2", "r3", "r4"] {
            assert!(counts_on(&site.engine, &routes[0]).await.created > 0);
            let r = Request::on(&site.engine, &routes[1]);
            assert_eq!(outcome(r.request(2).await), Ok(2), "before {next}");
            waiting.push(r);
            routes = site.reload(&[("m", None), ("m", Some(next))]);
            assert!(site.engine.retired_instances("m") <= 2, "{next}");
        }
        let c = counts_on(&site.engine, &routes[1]).await;
        assert_eq!((c.created, site.instances()), (1, (2, 2)));
        let mut seen = Vec::new();
        for r in &waiting {
            seen.push(outcome(r.response().await));
        }
        assert_eq!(seen, [Err(503), Err(503), Ok(2), Ok(2)]);
    });
}

/// 使い回すインスタンスの枠は `total_memories` のほかに在る: 4 つのワーカーが 3 つのモジュールを同時に、交代したものと
/// 合わせて 2 つずつ持てる
#[test]
pub(super) fn f425_every_worker_has_slots_for_its_residents() {
    const WORKERS: usize = 4;
    let names = ["a", "b", "c"];
    let modules = names.map(|n| (n, true));
    let routes = names.map(|n| (n, None));
    let policy = FailurePolicy::FailReload;
    let (site, resolved) = Site::start(MODULE, &modules, policy, 2, WORKERS, &routes);
    let mutant = crate::wasm::MUT.with(|c| c.get());
    let barrier = Arc::new(Barrier::new(WORKERS));
    // 途中で落ちるとほかのスレッドが待ち続けるので、結果は最後に見る
    let workers: Vec<_> = (0..WORKERS)
        .map(|i| {
            let (engine, barrier) = (Arc::clone(&site.engine), Arc::clone(&barrier));
            let resolved = resolved.clone();
            std::thread::spawn(move || {
                crate::wasm::MUT.with(|c| c.set(mutant));
                crate::runtime::block_on(async move {
                    let mut seen = Vec::new();
                    let request = |m| Request::on(&engine, m);
                    let old: Vec<_> = resolved.iter().map(request).collect();
                    for r in &old {
                        seen.push(outcome(r.request(2).await));
                    }
                    barrier.wait();
                    if i == 0 {
                        for n in names {
                            engine.reload_instances(n);
                        }
                    }
                    barrier.wait();
                    for m in &resolved {
                        seen.push(outcome(request(m).request(2).await));
                    }
                    barrier.wait();
                    for r in &old {
                        seen.push(outcome(r.response().await));
                    }
                    super::super::resident::release_local();
                    seen
                })
            })
        })
        .collect();
    let seen: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(seen, vec![vec![Ok(2); 9]; WORKERS]);
}

/// 起動時より組が増えるリロードは、引き継ぐエンジンの枠に入らない
#[test]
pub(super) fn f425_a_reload_cannot_add_configurations_to_a_running_engine() {
    let (site, _) = Site::start(MODULE, &[("m", true)], CLOSED, 2, 1, &[("m", None)]);
    let residents = site.engine.residents();
    let fits = |routes: &[Route]| {
        let (_, set) = resolve(&site.config, Some(&site.engine), routes);
        residents.fits(&set)
    };
    assert_eq!(fits(&[("m", Some("b")), ("m", Some("b"))]), Ok(()));
    assert_eq!(fits(&[]), Ok(()));
    let e = fits(&[("m", Some("b")), ("m", None)]).unwrap_err();
    assert!(e.contains("2 configurations"), "{e}");
}
