//! 起動の検査は、設定に現れるモジュールの設定の 1 つずつを見る（B-986）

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

/// 番地の空間に収まる一番多い枠は通り、1 つ多いと断る（B-1107）
#[cfg(all(target_arch = "x86_64", not(target_os = "openbsd")))]
#[test]
fn b1107_the_reserved_slots_must_fit_the_address_space() {
    use super::super::super::resident_set::address_space_error;
    const EXTRA: usize = 32;
    let check = |slots: u32, extra: usize, pulley: bool, engines: u32| {
        let mut pooling = WasmDefaults::default().pooling;
        pooling.total_memories = slots - extra as u32;
        address_space_error(&pooling, extra, pulley, engines)
    };
    for (most, pulley, engines) in [(16_249, false, 2), (32_498, false, 1), (16_375, true, 2)] {
        assert_eq!(check(most, EXTRA, pulley, engines), None);
        let e = check(most + 1, EXTRA, pulley, engines).expect("too many");
        assert!(
            e.starts_with(&format!("{} WASM instances", most + 1)),
            "{e}"
        );
        assert_eq!(e.contains("reload"), engines == 2, "{e}");
        // 使い回すインスタンスの分を足さない構成は見ない
        assert_eq!(check(most + 1, 0, pulley, engines), None);
    }
}
