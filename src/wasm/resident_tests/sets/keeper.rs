//! 使い回すインスタンスを、要求を待たずに作る（`super::super::super::keeper`）

use super::super::super::keeper::{is_running, keep_residents};
use super::*;

/// 係が作り終えるまで待つ
async fn settled() {
    while is_running() {
        yield_now().await;
    }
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
