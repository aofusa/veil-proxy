//! B-1067: インスタンスの枠が尽きた時の待ち（`super::super::super::slot_turns`）を、要求の段から見る

use super::super::super::context::{HostState, HttpContext};
use super::super::super::slot_turns::{counts as worker_counts, SlotHold};
use super::*;

/// (名前, 結果, 要求のフューチャを poll した回数)。終わった順
type Ended = Rc<RefCell<Vec<(&'static str, Result<usize, u16>, usize)>>>;

/// 使い回さないモジュール `fresh` のエンジンと、そのルートのモジュール。`resident` なら使い回す `m` もルートが使う（枠を足し、
/// 使い回さないインスタンスを数える）
fn site(module: &str, memories: u32, threads: usize, resident: bool) -> (Site, Vec<ModuleRef>) {
    let modules = [("fresh", false), ("m", true)];
    let routes = [("fresh", None), ("m", None)];
    let used = if resident { 2 } else { 1 };
    Site::start(module, &modules, CLOSED, memories, threads, &routes[..used])
}

/// 要求ヘッダの段（ヘッダ `n` 個）を、タスクで走らせる
fn serve(ended: &Ended, site: &Site, module: &ModuleRef, name: &'static str, n: usize) {
    let r = Request::on(&site.engine, module);
    let ended = Rc::clone(ended);
    crate::runtime::spawn(async move {
        let mut request = Box::pin(async move { outcome(r.request(n).await) });
        let mut polls = 0;
        let out = std::future::poll_fn(|cx| {
            polls += 1;
            request.as_mut().poll(cx)
        })
        .await;
        ended.borrow_mut().push((name, out, polls));
    });
}

/// `n` 個終わるまで待ち（止まっていれば落とす）、間に `check` を見る
async fn wait_for(ended: &Ended, n: usize, check: impl Fn()) {
    let since = std::time::Instant::now();
    while ended.borrow().len() < n {
        assert!(since.elapsed() < Duration::from_secs(30), "a request hangs");
        check();
        crate::runtime::time::sleep(Duration::from_millis(1)).await;
    }
}

/// 終わった順の名前と結果
fn results(ended: &Ended) -> Vec<(&'static str, Result<usize, u16>)> {
    ended.borrow().iter().map(|e| (e.0, e.1)).collect()
}

/// プールの残りの枠を全部取る（このワーカーのインスタンスとしては数えない = ほかのワーカーが持つのと同じ）
async fn take_the_rest(site: &Site) -> Vec<wasmtime::Store<HostState>> {
    let module = site.engine.get_module("fresh").expect("module");
    let mut held = Vec::new();
    loop {
        let context = HttpContext::new(1, ModuleCapabilities::default());
        let engine = module.instance_pre.module().engine();
        let mut store = wasmtime::Store::new(engine, HostState::new(context));
        match module.instance_pre.instantiate_async(&mut store).await {
            Ok(_) => held.push(store),
            Err(e) => {
                assert!(e.is::<wasmtime::PoolConcurrencyLimitError>(), "{e:?}");
                return held;
            }
        }
    }
}

/// 枠を持つインスタンスが、譲った後に `http_call` の応答を待ちに入ると、並んだ要求は、眠りながら決まった回数だけ試して断られる
/// （互いに起こし合って回り続けない）
#[test]
fn b1067_slots_held_by_waiting_calls_do_not_spin_the_waiters() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        for resident in [false, true] {
            let (site, m) = site(MODULE, 1, 1, resident);
            assert_eq!(site.engine.residents().quota.is_some(), resident);
            HOLD_HTTP_CALLS.with(|h| h.set(true));
            let ended = Ended::default();
            serve(&ended, &site, &m[0], "call", 6);
            turns(3).await;
            for name in ["a", "b", "c"] {
                serve(&ended, &site, &m[0], name, 1);
            }
            wait_for(&ended, 3, || ()).await;
            assert_eq!(
                results(&ended),
                [("a", Err(503)), ("b", Err(503)), ("c", Err(503))]
            );
            let polls: Vec<_> = ended.borrow().iter().map(|e| e.2).collect();
            assert!(
                polls.iter().all(|&p| p < 1000),
                "resident {resident}: {polls:?}"
            );
            assert_eq!(worker_counts(), (1, 1, 0));
            HOLD_HTTP_CALLS.with(|h| h.set(false));
            wait_for(&ended, 4, || ()).await;
            assert_eq!(results(&ended)[3], ("call", Ok(6)));
            assert_eq!(worker_counts(), (0, 0, 0));
            assert_eq!(counts_on(&site.engine, &m[0]).await.created, 1);
        }
    });
}

/// 数えの枠は、プールの枠を待つ間は返してある（持ったまま待つと、作れない人が、ほかのワーカーの作れる分まで塞ぐ）
#[test]
fn b1067_the_permit_is_not_held_while_waiting() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        let (site, m) = site(MODULE, 2, 1, true);
        let others = take_the_rest(&site).await;
        assert!(others.len() > 2);
        let quota = site.engine.residents().quota.as_ref().expect("quota");
        let ended = Ended::default();
        serve(&ended, &site, &m[0], "a", 1);
        serve(&ended, &site, &m[0], "b", 1);
        wait_for(&ended, 2, || {
            assert_eq!((quota.used(), worker_counts().0), (0, 0));
        })
        .await;
        assert_eq!(results(&ended), [("a", Err(503)), ("b", Err(503))]);
        // 待っている間に空けば進む。走れるものを 1 つ置いて、空ける前に機械が止まってもあきらめないようにする
        let _wait = ShortQueueWait::new(Duration::from_secs(300));
        let running = SlotHold::new();
        serve(&ended, &site, &m[0], "c", 2);
        turns(3).await;
        drop(others);
        wait_for(&ended, 3, || ()).await;
        assert_eq!(results(&ended)[2], ("c", Ok(2)));
        drop(running);
        assert_eq!((quota.used(), worker_counts()), (0, (0, 0, 0)));
    });
}

/// 枠が空けば、取り分だけ走らせているワーカーでも、並んだ要求は、走っているゲストの終わりを待たずに先着順で進む。その後の
/// 要求も並ばない（尽きた事を覚えない）
#[test]
fn b1067_freed_slots_are_used_without_waiting_for_a_guest() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        // 時間の上限で進んだのではない事が分かるように、延ばす
        let _wait = ShortQueueWait::new(Duration::from_secs(300));
        let (site, m) = site(MODULE, 4, 4, false);
        // 終わらないゲストが 1 つ（取り分も 1 つ）
        let guest = site.engine.residents().permit().ok();
        let mut others = take_the_rest(&site).await;
        assert_eq!(others.len(), 4);
        let ended = Ended::default();
        for name in ["a", "b", "c", "d"] {
            serve(&ended, &site, &m[0], name, 2);
        }
        turns(3).await;
        assert_eq!(worker_counts(), (1, 0, 4));
        others.truncate(1);
        wait_for(&ended, 4, || ()).await;
        assert_eq!(
            results(&ended),
            [("a", Ok(2)), ("b", Ok(2)), ("c", Ok(2)), ("d", Ok(2))]
        );
        assert_eq!(worker_counts(), (1, 0, 0));
        serve(&ended, &site, &m[0], "e", 2);
        wait_for(&ended, 5, || assert_eq!(worker_counts().2, 0, "queued")).await;
        assert_eq!(results(&ended)[4], ("e", Ok(2)));
        drop(guest);
        assert_eq!(worker_counts(), (0, 0, 0));
    });
}

/// 使い回すインスタンスのコールバックが譲っていても、使い回さないインスタンスの枠は空かない: 待つ理由に数えない
#[test]
fn b1067_yielding_residents_are_not_waited_for() {
    if !runtime_available() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    crate::runtime::block_on(async {
        // 数えていれば、この間待つ
        let _wait = ShortQueueWait::new(Duration::from_secs(300));
        let (site, m) = site(MODULE, 1, 1, true);
        counts_on(&site.engine, &m[1]).await;
        let r = Request::on(&site.engine, &m[1]);
        let mut resident = Box::pin(async move { outcome(r.request(4).await) });
        advance(&mut resident, 5).await;
        let others = take_the_rest(&site).await;
        let ended = Ended::default();
        serve(&ended, &site, &m[0], "a", 2);
        wait_for(&ended, 1, || assert_eq!(worker_counts().0, 0)).await;
        assert_eq!(results(&ended), [("a", Err(503))]);
        assert_eq!(resident.await, Ok(4));
        drop(others);
    });
}
