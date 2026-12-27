//! 起動の検査は、設定に現れるモジュールの設定の 1 つずつを見る（B-986）

#[cfg(target_os = "linux")]
use super::super::super::context::{HostState, HttpContext};
use super::super::super::registry::ModuleRegistry;
use super::super::super::resident_set::{
    check_pool_space, other_mappings_max, parse_map_count, LivePools, PoolFootprint, PoolLoad,
    SpaceLimits,
};
use super::*;

/// `x` で始まる設定を断る
const REFUSES_X: &str = r#"(module
  (import "env" "proxy_get_buffer_bytes"
    (func $buffer (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32) (param $size i32) (result i32)
    (if (call $buffer (i32.const 7) (i32.const 0) (local.get $size) (i32.const 128) (i32.const 132))
      (then unreachable))
    (i32.ne (i32.load8_u (i32.load (i32.const 128))) (i32.const 120))))"#;

fn site(reuse: bool, policy: FailurePolicy, routes: &[Route]) -> Site {
    Site::start(REFUSES_X, &[("m", reuse)], policy, 2, 1, routes).0
}

/// ルートの設定の上書きを断れば、`fail_closed`・`fail_reload` は拒否し、`fail_open` は使う（使い回さないモジュールも）。文は
/// ルートを示し、設定の中身を出さない
#[test]
fn b986_the_startup_check_covers_route_configurations() {
    let bad = [
        ("m", None),
        ("m", Some("x-secret")),
        ("m", Some("x-secret")),
    ];
    for reuse in [true, false] {
        for policy in [CLOSED, RELOAD] {
            let good = [("m", None), ("m", Some("b"))];
            let skipped = site(reuse, policy, &good)
                .engine
                .validate_by_failure_policy();
            assert!(skipped.unwrap().is_empty());
            let e = site(reuse, policy, &bad)
                .engine
                .validate_by_failure_policy()
                .unwrap_err();
            let e = format!("{e:#}");
            assert!(
                e.contains(
                    "wasm module 'm' failed to start with the module_configuration of route[1]:"
                ) && e.contains("proxy_on_configure returned false"),
                "{e}"
            );
            assert!(!e.contains("secret"), "{e}");
        }
        let open = site(reuse, FailurePolicy::FailOpen, &bad);
        let skipped = open.engine.validate_by_failure_policy().unwrap();
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(
            skipped[0].contains("check failed with the module_configuration of route[1] ("),
            "{skipped:?}"
        );
    }
}

/// エンジンを引き継ぐリロードは、今の設定に無かった設定だけを検査する
#[test]
fn b986_a_reload_that_keeps_the_engine_checks_new_configurations() {
    for (policy, refused) in [(CLOSED, true), (FailurePolicy::FailOpen, false)] {
        let site = site(false, policy, &[("m", None)]);
        let check = |routes: &[Route]| {
            let (_, next) = resolve(&site.config, Some(&site.engine), routes);
            let r = site.engine.validate_new_configurations(&next);
            r.map_err(|e| format!("{e:#}"))
        };
        assert_eq!(check(&[("m", None), ("m", Some("b"))]), Ok(()));
        let r = check(&[("m", None), ("m", Some("x"))]);
        assert_eq!(r.is_err(), refused, "{r:?}");
        if let Err(e) = r {
            assert!(e.contains("the module_configuration of route[1]"), "{e}");
        }
    }
}

/// エンジンを引き継ぐリロードの検査は、使い回さないインスタンスの枠を使う。それが埋まっていれば、使い回すインスタンスのために
/// 足した枠を使わずに断り、使い回すインスタンスは作り直せる。検査が終われば枠は返る
#[test]
// OpenBSD はプールを使わず、枠も数えも無い
#[cfg(not(target_os = "openbsd"))]
fn f425_a_reload_check_does_not_take_the_slots_of_a_resident() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let modules = [("m", true), ("fresh", false)];
        let routes = [("m", None), ("fresh", None)];
        let (site, resolved) = Site::start(MODULE, &modules, CLOSED, 2, 1, &routes);
        assert_eq!(counts_on(&site.engine, &resolved[0]).await.created, 1);
        let quota = site.engine.residents().quota.as_ref().expect("quota");
        let check = || {
            let routes = [("m", Some("b")), ("fresh", None)];
            let (_, next) = resolve(&site.config, Some(&site.engine), &routes);
            let r = site.engine.validate_new_configurations(&next);
            r.map_err(|e| format!("{e:#}"))
        };
        assert_eq!(check(), Ok(()));
        assert_eq!(quota.used(), 0);

        let held = hold(&site.engine, &resolved[1], 2, 0).await;
        while quota.used() < 2 {
            yield_now().await;
        }
        let e = check().expect_err("a slot of the reused instances was taken");
        assert!(e.contains("route[0]: all 2 instances are in use"), "{e}");
        let trap = Request::on(&site.engine, &resolved[0]).request(3).await;
        assert_eq!(outcome(trap), Err(503));
        let c = counts_on(&site.engine, &resolved[0]).await;
        assert_eq!((c.created, c.configured), (1, 1), "recreated");
        assert_eq!(release(held, 2).await, [Ok(5); 2]);
        turns(3).await;
        assert_eq!(check(), Ok(()));
        assert_eq!(quota.used(), 0);
    });
}

/// `total_memories = 0`（使い回すモジュールだけの構成）でも、起動の検査はできる
#[test]
fn f425_the_startup_check_works_without_configured_slots() {
    let (site, _) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &[("m", None)]);
    let skipped = site.engine.validate_by_failure_policy().unwrap();
    assert!(skipped.is_empty(), "{skipped:?}");
}

/// 組の失敗の文は、設定を上書きしているルートを示す（基本の設定なら何も足さない。設定の中身は出さない）
#[test]
fn f425_a_failed_configuration_names_its_route() {
    let routes = [("m", None), ("m", Some("secret")), ("m", Some("secret"))];
    let (site, _) = Site::start(MODULE, &[("m", true)], CLOSED, 0, 1, &routes);
    let set = site.engine.residents().set().unwrap();
    let place = set.override_place("m", b"secret");
    assert_eq!(place, " with the module_configuration of route[1]");
    assert_eq!(set.override_place("m", b"base"), "");
    assert_eq!(set.override_place("n", b"secret"), "");
}

/// 枠が `slots` で、そのうち `reserved` が使い回すインスタンスの分のプール（生きているインスタンスは `residents`）
#[cfg(not(target_os = "openbsd"))]
fn footprint(slots: u32, reserved: usize, residents: usize) -> PoolFootprint {
    let mut pooling = WasmDefaults::default().pooling;
    pooling.total_memories = slots - reserved as u32;
    PoolFootprint::new(&pooling, reserved, residents, false)
}

/// 起動とリロードの、収まり方ごとの扱いとその境目（B-1107）。番地の上限は 2^47 で数える
// OpenBSD はプールを使わない
#[cfg(not(target_os = "openbsd"))]
#[test]
fn b1107_the_pool_is_checked_before_the_engine_is_built() {
    const EXTRA: usize = 32;
    let limits = SpaceLimits {
        address: Some(1 << 47),
        map_count: None,
    };
    let pool = |slots| footprint(slots, EXTRA, 0);
    let check = |slots, load| check_pool_space(pool(slots), load, limits, 1);

    // 起動: 2 つ分まで収まれば通す・1 つ分だけなら通して警告・1 つ分も収まらなければ断る
    let start = PoolLoad::Start { engines: 2 };
    assert_eq!(check(16_249, start), Ok(Vec::new()));
    for slots in [16_250, 32_498] {
        let warnings = check(slots, start).expect("veil must start");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("a reload that rebuilds the WASM engine holds")
                && warnings[0].contains("veil will refuse such a reload")
                && warnings[0].contains("lower total_memories"),
            "{warnings:?}"
        );
    }
    let e = check(32_499, start).unwrap_err();
    assert!(e.starts_with("32499 WASM instances"), "{e}");
    // エンジンを引き継ぐ構成は 1 つ分
    let kept = PoolLoad::Start { engines: 1 };
    assert_eq!(check(32_498, kept), Ok(Vec::new()));
    assert!(check(32_499, kept).is_err());

    // リロード: 生きているエンジンと新しいエンジンが収まらなければ、作る前に断る
    let rebuild = |live| PoolLoad::Rebuild { live: pool(live) };
    assert_eq!(check(16_249, rebuild(16_249)), Ok(Vec::new()));
    let e = check(16_250, rebuild(16_249)).unwrap_err();
    assert!(
        e.starts_with("a reload holds the 16249 instances of the WASM engines still loaded")
            && e.contains("restart veil"),
        "{e}"
    );
    let e = check(32_499, rebuild(40)).unwrap_err();
    assert!(e.starts_with("32499 WASM instances"), "{e}");
    // 新しい枠の 2 倍でなく、並ぶ分を数える: 大きい構成と小さい構成は、どちらの向きにも替えられる
    assert_eq!(check(40, rebuild(20_000)), Ok(Vec::new()));
    assert_eq!(check(20_000, rebuild(40)), Ok(Vec::new()));
}

/// 生きているエンジンの全部を数える（長い接続が持つ前のエンジンが残っている分。B-1107）
#[cfg(not(target_os = "openbsd"))]
#[test]
fn b1107_every_loaded_engine_counts_in_the_check() {
    let limits = SpaceLimits {
        address: Some(1 << 47),
        map_count: None,
    };
    let rebuild =
        |new, live: PoolFootprint| check_pool_space(new, PoolLoad::Rebuild { live }, limits, 1);
    // 3 つ分が収まらなければ、前の 2 つ（動いているものと、まだ落ちていないもの）が残る間は断る
    let one = footprint(11_000, 4, 4);
    assert_eq!(rebuild(one, one), Ok(Vec::new()));
    let e = rebuild(one, one.plus(one)).unwrap_err();
    assert!(
        e.starts_with("a reload holds the 22000 instances of the WASM engines still loaded"),
        "{e}"
    );
    // 使い回しを全部やめるリロードも、生きているエンジンが枠を足していれば見る
    let plain = footprint(16_000, 0, 0);
    let e = rebuild(plain, footprint(20_000, 4, 4)).unwrap_err();
    assert!(
        e.starts_with("a reload holds the 20000 instances")
            && e.contains("and 16000 WASM instances ([wasm.defaults.pooling] total_memories)"),
        "{e}"
    );
    // 枠を足した事の無いプロセスは見ない（起動も、どれだけ大きくても）
    assert_eq!(rebuild(plain, plain.plus(plain)), Ok(Vec::new()));
    let huge = footprint(40_000, 0, 0);
    let start = PoolLoad::Start { engines: 2 };
    assert_eq!(check_pool_space(huge, start, limits, 1), Ok(Vec::new()));
}

/// 生きているエンジンの数えは、エンジンが落ちる（インスタンスの持つ写しも含む）と外れる
#[cfg(not(target_os = "openbsd"))]
#[test]
fn b1107_an_engine_is_counted_until_its_last_owner_drops() {
    let live = LivePools::default();
    let config = WasmConfig::default();
    let first = ModuleRegistry::test_engine(&config);
    let second = ModuleRegistry::test_engine(&config);
    let pool = footprint(200, 4, 4);
    live.add(&first, pool);
    live.add(&second, pool);
    assert_eq!(live.total(), pool.plus(pool));
    // エンジンの写し（インスタンスのストアが持つ）が残る間は、数に残る
    let owner = wasmtime::Store::new(&first, ());
    drop(first);
    assert_eq!(live.total(), pool.plus(pool));
    drop(owner);
    assert_eq!(live.total(), pool);
    drop(second);
    assert_eq!(live.total(), PoolFootprint::default());
}

/// 写像の数は、`vm.max_map_count` を読めたときだけ見る（読めなければ番地の検査だけ）。起動を断るのは少なめの見積もり、警告と
/// リロードの拒否は多め（B-1107）
#[cfg(not(target_os = "openbsd"))]
#[test]
fn b1107_the_mappings_are_checked_when_the_limit_is_known() {
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert_eq!(parse_map_count(Err(denied)), None);
    assert_eq!(parse_map_count(Ok("many".to_string())), None);
    assert_eq!(parse_map_count(Ok("65530\n".to_string())), Some(65_530));

    // 枠 328（スタックは下限の 1,000 本 = 2,000）。少なめは生きているインスタンス 100 の 2 つずつ、多めは、インスタンスが今
    // 居ない枠も含む 328 の 4 つずつ
    let pool = PoolFootprint::new(&WasmDefaults::default().pooling, 200, 100, false);
    assert_eq!(
        (pool.slots, pool.reserved, pool.mappings, pool.mappings_max),
        (328, 200, 2_200, 3_312)
    );
    let other = other_mappings_max(4);
    let check = |map_count, load| {
        let limits = SpaceLimits {
            address: None,
            map_count,
        };
        check_pool_space(pool, load, limits, 4)
    };
    let (one, two) = (
        PoolLoad::Start { engines: 1 },
        PoolLoad::Start { engines: 2 },
    );
    assert_eq!(check(None, two), Ok(Vec::new()));
    // 起動を断るのは少なめの見積もり（プール以外の写像のために 128 を残す）
    let e = check(Some(2_327), one).unwrap_err();
    assert!(
        e.contains("at least 2200 memory mappings")
            && e.contains("vm.max_map_count is 2327")
            && e.contains("raise vm.max_map_count and restart veil"),
        "{e}"
    );
    // 少なめは収まり、多めが収まらない起動は、通して「作れないことがある」
    for limit in [2_328, 3_312 + other - 1] {
        let w = check(Some(limit), one).unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("may need up to 3312 memory mappings")
                && w[0].contains("some instances may fail to be created")
                && w[0].contains("raise vm.max_map_count and restart veil"),
            "{w:?}"
        );
    }
    assert_eq!(check(Some(3_312 + other), one), Ok(Vec::new()));
    // 2 つ分
    let w = check(Some(3_312 + other), two).unwrap();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("veil will refuse such a reload"), "{w:?}");
    assert_eq!(check(Some(6_624 + other), two), Ok(Vec::new()));
    let both = check(Some(2_328), two).unwrap();
    assert_eq!(both.len(), 2, "{both:?}");
    // リロード: 多めの見積もりで断る
    let rebuild = PoolLoad::Rebuild { live: pool };
    let e = check(Some(6_624 + other - 1), rebuild).unwrap_err();
    assert!(
        e.contains("up to 6624 memory mappings")
            && e.contains("raise vm.max_map_count and restart veil"),
        "{e}"
    );
    assert_eq!(check(Some(6_624 + other), rebuild), Ok(Vec::new()));
}

/// [`MODULE`] を、Rust の SDK のフィルタの形にする: データの区画が 1 MiB から始まり、表を持つ
#[cfg(target_os = "linux")]
fn sdk_shaped() -> &'static str {
    let mut module = MODULE.to_string();
    for (from, to) in [
        (
            "(memory (export \"memory\") 2)",
            "(memory (export \"memory\") 17) (table 8 funcref) (elem (i32.const 1) $busy)",
        ),
        ("(data (i32.const 32)", "(data (i32.const 1048608)"),
        ("(data (i32.const 64)", "(data (i32.const 1048640)"),
        (
            "(i32.const 64) (i32.const 8) (i32.const 128)",
            "(i32.const 1048640) (i32.const 8) (i32.const 128)",
        ),
    ] {
        assert_eq!(module.matches(from).count(), 1, "{from}");
        module = module.replace(from, to);
    }
    Box::leak(module.into_boxed_str())
}

/// 写像の数の少なめの見積もりは実際に作られる数より多くなく（多いと、動く構成を起動で断る）、多めの見積もりは少なくない
/// （少ないと、通したリロードがインスタンスを作れなくなる）。多めは、常駐のほかにプールの全部の枠を同時に使った時と、その分を
/// 返した後（割れた形が残り得る）にも超えない。データが先頭のページにあるモジュールと、Rust の SDK の形の両方。ほかの試験の
/// 写像が混ざらないように、子プロセスで測る
#[cfg(target_os = "linux")]
#[test]
fn b1107_the_mapping_estimates_bracket_the_real_mappings() {
    const CHILD: &str = "VEIL_B1107_MAPPINGS_CHILD";
    if let Some(shape) = std::env::var_os(CHILD) {
        let shape = shape.to_str().expect("utf-8");
        let module = if shape == "sdk" { sdk_shaped() } else { MODULE };
        measure_mappings(shape, module);
        return;
    }
    let module = module_path!()
        .split_once("::")
        .expect("a module of the crate");
    let name = format!(
        "{}::b1107_the_mapping_estimates_bracket_the_real_mappings",
        module.1
    );
    for shape in ["low", "sdk"] {
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(CHILD, shape)
            .output()
            .expect("spawn child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // 名前を間違えると 0 件のまま成功する
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{shape}: {}: stdout: {stdout} stderr: {stderr}",
            out.status
        );
        print!("{stdout}");
    }
}

/// エンジンを作る前・作った後・使い回すインスタンスを作った後・プールの全部の枠を使った後・常駐のほかの分を返した後の
/// `/proc/self/maps` の行数の差を、見積もりと比べる
#[cfg(target_os = "linux")]
fn measure_mappings(shape: &str, module: &'static str) {
    const RESIDENTS: usize = 200;
    // 理由付き allow: 試験の子プロセスの中で、自分の写像を数える（データプレーン外）
    #[allow(clippy::disallowed_methods)]
    let mappings = || std::fs::read_to_string("/proc/self/maps").map(|m| m.lines().count() as u64);
    if mappings().is_err() {
        println!("/proc/self/maps is unreadable; skipping");
        return;
    }
    if !runtime_available() {
        println!("io_uring unavailable; skipping");
        return;
    }
    let shape = shape.to_string();
    // 作るインスタンスは、この実行器のスレッドに住む
    crate::runtime::block_on(async move {
        let routes: Vec<Route> = (0..RESIDENTS)
            .map(|i| ("m", Some(&*Box::leak(format!("c{i}").into_boxed_str()))))
            .collect();
        let before = mappings().expect("maps");
        let (site, resolved) = Site::start(module, &[("m", true)], CLOSED, 8, 1, &routes);
        let built = mappings().expect("maps");
        for module in &resolved {
            assert_eq!(counts_on(&site.engine, module).await.created, 1);
        }
        let filled = mappings().expect("maps");
        assert_eq!(site.instances().0, RESIDENTS);
        let held = fill_pool(&site).await;
        let full = mappings().expect("maps");
        // 残りの枠を全部使えた（常駐と合わせて、枠の数）
        let slots = site.config.defaults.pooling.total_memories as usize + RESIDENTS * 2;
        assert_eq!(held.len(), slots - RESIDENTS);
        drop(held);
        let released = mappings().expect("maps");
        let samples = [before, built, filled, full, released];
        compare_mappings(&shape, &site, RESIDENTS, samples);
    });
}

/// 同じモジュールのインスタンスを、プールの枠が尽きるまで作って持つ（コールバックは走らせない）
#[cfg(target_os = "linux")]
async fn fill_pool(site: &Site) -> Vec<wasmtime::Store<HostState>> {
    let module = site.engine.get_module("m").expect("module");
    let engine = site.engine.registry_engine();
    let mut held = Vec::new();
    loop {
        let context = HttpContext::new(1, ModuleCapabilities::default());
        let mut store = wasmtime::Store::new(engine, HostState::new(context));
        match module.instance_pre.instantiate_async(&mut store).await {
            Ok(_) => held.push(store),
            Err(e) => {
                assert!(
                    e.downcast_ref::<wasmtime::PoolConcurrencyLimitError>()
                        .is_some(),
                    "{e:?}"
                );
                return held;
            }
        }
    }
}

/// `[エンジンを作る前, 作った後, 常駐を作った後, 全部の枠を使った後, 常駐のほかを返した後]` の行数の差を、見積もりと比べる
#[cfg(target_os = "linux")]
fn compare_mappings(shape: &str, site: &Site, instances: usize, samples: [u64; 5]) {
    // インスタンスの写像のほかに、アロケータの区画などが少し増え得る
    const NOISE: u64 = 16;
    let [before, built, filled, full, released] = samples;
    let pooling = &site.config.defaults.pooling;
    let estimate = |residents| PoolFootprint::new(pooling, instances * 2, residents, false);
    let (engine, all) = (estimate(0), estimate(instances));
    // 枠の無いプール（スタックの分だけ）。多めの見積もりとの差が、枠の分
    let mut none = WasmDefaults::default().pooling;
    none.total_memories = 0;
    let stacks = PoolFootprint::new(&none, 0, 0, false);
    let (real_engine, real) = (built - before, filled.saturating_sub(built));
    let least = all.mappings - engine.mappings;
    let slot_most = all.mappings_max - stacks.mappings_max;
    let since = |now: u64| now.saturating_sub(before);
    let text = format!(
        "{shape}: engine: at least {}, at most {}, real {real_engine}; {instances} instances: at \
         least {least}, real {real}; all {} slots: at most {slot_most} for the slots, real {} (in \
         total {}); after releasing the {} others: in total {}",
        engine.mappings,
        all.mappings_max,
        all.slots,
        full.saturating_sub(built),
        since(full),
        all.slots as usize - instances,
        since(released),
    );
    println!("{text}");
    // スタックのプールの両端の区画は、隣の写像と 1 つになり得る
    assert!(engine.mappings - 2 <= real_engine, "{text}");
    assert!(least <= real, "{text}");
    // どの段も、多めの見積もりと、プール以外の写像の上限の内
    let bound = all.mappings_max + other_mappings_max(1) + NOISE;
    for now in [built, filled, full, released] {
        assert!(since(now) <= bound, "{text}");
    }
    // 枠の分は、枠 1 つにつきの上限の内。インスタンスを持つストアの確保で増える区画の分を見込んでも、枠 1 つにつき 1 つ
    // 増えれば超える
    const FILL_NOISE: u64 = 64;
    assert!(
        full.saturating_sub(built) <= slot_most + FILL_NOISE,
        "{text}"
    );
}
