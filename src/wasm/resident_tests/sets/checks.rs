//! 起動の検査は、設定に現れるモジュールの設定の 1 つずつを見る（B-986）

use super::super::super::resident_set::{
    check_pool_space, parse_map_count, PoolFootprint, PoolLoad, SpaceLimits,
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
    let pool = |slots: u32| {
        let mut pooling = WasmDefaults::default().pooling;
        pooling.total_memories = slots - EXTRA as u32;
        PoolFootprint::new(&pooling, EXTRA, 0, false)
    };
    let check = |slots, load| check_pool_space(pool(slots), EXTRA, load, limits);

    // 起動: 2 つ分まで収まれば通す・1 つ分だけなら通して警告・1 つ分も収まらなければ断る
    let start = PoolLoad::Start { engines: 2 };
    assert_eq!(check(16_249, start), Ok(None));
    for slots in [16_250, 32_498] {
        let warning = check(slots, start)
            .expect("veil must start")
            .expect("a warning");
        assert!(
            warning.contains("veil will refuse such a reload")
                && warning.contains("lower total_memories"),
            "{warning}"
        );
    }
    let e = check(32_499, start).unwrap_err();
    assert!(e.starts_with("32499 WASM instances"), "{e}");
    // エンジンを引き継ぐ構成は 1 つ分
    let kept = PoolLoad::Start { engines: 1 };
    assert_eq!(check(32_498, kept), Ok(None));
    assert!(check(32_499, kept).is_err());

    // リロード: 動いているエンジンと新しいエンジンが収まらなければ、作る前に断る
    let rebuild = |running| PoolLoad::Rebuild {
        running: pool(running),
    };
    assert_eq!(check(16_249, rebuild(16_249)), Ok(None));
    let e = check(16_250, rebuild(16_249)).unwrap_err();
    assert!(
        e.starts_with("a reload holds the 16249 instances of the running WASM engine")
            && e.contains("restart veil"),
        "{e}"
    );
    let e = check(32_499, rebuild(40)).unwrap_err();
    assert!(e.starts_with("32499 WASM instances"), "{e}");
    // 新しい枠の 2 倍でなく、並ぶ 2 つを数える: 大きい構成と小さい構成は、どちらの向きにも替えられる
    assert_eq!(check(40, rebuild(20_000)), Ok(None));
    assert_eq!(check(20_000, rebuild(40)), Ok(None));
    // 使い回すインスタンスの分を足さない構成は見ない
    assert_eq!(check_pool_space(pool(40_000), 0, start, limits), Ok(None));
}

/// 写像の数は、`vm.max_map_count` を読めたときだけ見る（読めなければ番地の検査だけ。B-1107）
#[cfg(not(target_os = "openbsd"))]
#[test]
fn b1107_the_mappings_are_checked_when_the_limit_is_known() {
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert_eq!(parse_map_count(Err(denied)), None);
    assert_eq!(parse_map_count(Ok("many".to_string())), None);
    assert_eq!(parse_map_count(Ok("65530\n".to_string())), Some(65_530));

    // 枠 328（スタックは下限の 1,000 本 = 2,000）と、生きているインスタンス 100 = 200
    let pool = PoolFootprint::new(&WasmDefaults::default().pooling, 200, 100, false);
    assert_eq!((pool.slots, pool.mappings), (328, 2_200));
    let check = |map_count, load| {
        let limits = SpaceLimits {
            address: None,
            map_count,
        };
        check_pool_space(pool, 200, load, limits)
    };
    let (one, two) = (
        PoolLoad::Start { engines: 1 },
        PoolLoad::Start { engines: 2 },
    );
    assert_eq!(check(None, two), Ok(None));
    // プール以外の写像のために 128 を残す
    let e = check(Some(2_327), one).unwrap_err();
    assert!(
        e.contains("vm.max_map_count is 2327") && e.contains("raise vm.max_map_count"),
        "{e}"
    );
    assert_eq!(check(Some(2_328), one), Ok(None));
    assert!(matches!(check(Some(2_328), two), Ok(Some(_))));
    assert_eq!(check(Some(4_528), two), Ok(None));
    let rebuild = PoolLoad::Rebuild { running: pool };
    assert!(check(Some(4_527), rebuild).is_err());
    assert_eq!(check(Some(4_528), rebuild), Ok(None));
}

/// 写像の数の見積もりは、実際に作られる数より多くない（多いと、動く構成を断る）。ほかの試験の写像が混ざらないように、
/// 子プロセスで測る
#[cfg(target_os = "linux")]
#[test]
fn b1107_the_mapping_estimate_does_not_exceed_the_real_mappings() {
    const CHILD: &str = "VEIL_B1107_MAPPINGS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        measure_mappings();
        return;
    }
    let module = module_path!()
        .split_once("::")
        .expect("a module of the crate");
    let name = format!(
        "{}::b1107_the_mapping_estimate_does_not_exceed_the_real_mappings",
        module.1
    );
    let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .expect("spawn child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // 名前を間違えると 0 件のまま成功する
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{}: stdout: {stdout} stderr: {stderr}",
        out.status
    );
    print!("{stdout}");
}

/// エンジンを作る前後と、使い回すインスタンスを作る前後の `/proc/self/maps` の行数の差を、見積もりと比べる
#[cfg(target_os = "linux")]
fn measure_mappings() {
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
    // 作るインスタンスは、この実行器のスレッドに住む
    crate::runtime::block_on(async move {
        let routes: Vec<Route> = (0..RESIDENTS)
            .map(|i| ("m", Some(&*Box::leak(format!("c{i}").into_boxed_str()))))
            .collect();
        let before = mappings().expect("maps");
        let (site, resolved) = Site::start(MODULE, &[("m", true)], CLOSED, 8, 1, &routes);
        let built = mappings().expect("maps");
        for module in &resolved {
            assert_eq!(counts_on(&site.engine, module).await.created, 1);
        }
        let filled = mappings().expect("maps");
        assert_eq!(site.instances().0, RESIDENTS);
        compare_mappings(&site, RESIDENTS, [before, built, filled]);
    });
}

/// `[エンジンを作る前, 作った後, インスタンスを作った後]` の行数の差を、見積もりと比べる
#[cfg(target_os = "linux")]
fn compare_mappings(site: &Site, instances: usize, [before, built, filled]: [u64; 3]) {
    let pooling = &site.config.defaults.pooling;
    let estimate =
        |residents| PoolFootprint::new(pooling, instances * 2, residents, false).mappings;
    let (engine, all) = (estimate(0), estimate(instances));
    let real = format!(
        "engine: estimated {engine}, real {}; {instances} instances: estimated {}, real {}",
        built - before,
        all - engine,
        filled.saturating_sub(built)
    );
    println!("{real}");
    // スタックのプールの両端の区画は、隣の写像と 1 つになり得る
    assert!(engine - 2 <= built - before, "{real}");
    assert!(all - engine <= filled.saturating_sub(built), "{real}");
}

#[cfg(target_os = "linux")]
#[test]
fn b1107_probe_sdk_mappings() {
    const CHILD: &str = "VEIL_B1107_PROBE_CHILD";
    if let Some(shape) = std::env::var_os(CHILD) {
        probe(shape.to_str().unwrap());
        return;
    }
    let module = module_path!()
        .split_once("::")
        .expect("a module of the crate");
    let name = format!("{}::b1107_probe_sdk_mappings", module.1);
    let mut all = String::new();
    for shape in ["low", "sdk"] {
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(CHILD, shape)
            .output()
            .expect("spawn child");
        all.push_str(&String::from_utf8_lossy(&out.stdout));
        all.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    panic!("PROBE\n{all}");
}

#[cfg(target_os = "linux")]
fn probe(shape: &str) {
    const N: usize = 200;
    #[allow(clippy::disallowed_methods)]
    let maps = || {
        std::fs::read_to_string("/proc/self/maps")
            .map(|m| m.lines().count())
            .unwrap()
    };
    let module: String = if shape == "sdk" {
        MODULE
            .replace(
                "(memory (export \"memory\") 2)",
                "(memory (export \"memory\") 17) (table 8 funcref) (elem (i32.const 1) $busy)",
            )
            .replace("(data (i32.const 32)", "(data (i32.const 1048608)")
            .replace("(data (i32.const 64)", "(data (i32.const 1048640)")
            .replace(
                "(i32.const 64) (i32.const 8) (i32.const 128)",
                "(i32.const 1048640) (i32.const 8) (i32.const 128)",
            )
    } else {
        MODULE.to_string()
    };
    let module: &'static str = Box::leak(module.into_boxed_str());
    crate::runtime::block_on(async move {
        let routes: Vec<Route> = (0..N)
            .map(|i| ("m", Some(&*Box::leak(format!("c{i}").into_boxed_str()))))
            .collect();
        let before = maps();
        let (site, resolved) = Site::start(module, &[("m", true)], CLOSED, 8, 1, &routes);
        let built = maps();
        for m in &resolved {
            assert_eq!(counts_on(&site.engine, m).await.created, 1);
        }
        let filled = maps();
        for m in &resolved {
            counts_on(&site.engine, m).await;
        }
        println!(
            "MEASURE {shape} engine={} instances={} again={} n={}",
            built - before,
            filled - built,
            maps() as i64 - filled as i64,
            site.instances().0
        );
    });
}
