//! B-1335: 最初のポリシー・端点を待つ接続・要求の期限・見回りの間・ワーカーごとの上限。
//!
//! 時間に依る断言は片側だけにする（VM のゲストは数秒止まることがある）。「待たなかった」は、後からポリシーを届けても
//! それを使わないことで見る。

use super::failure_tests::no_runtime;
use super::unreachable_tests::in_target;
use super::*;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

/// 期限が `until` の、ポリシーの無い宛先を置く（購読は頼まない）
fn out_slot(dst: &str, until: Instant) -> (SocketAddr, Arc<OutTarget>) {
    let dst: SocketAddr = dst.parse().unwrap();
    let t = Arc::new(OutTarget {
        cfg: ArcSwapOption::empty(),
        until,
    });
    OUT.rcu(|m| {
        let mut m = (**m).clone();
        m.insert(dst, t.clone());
        m
    });
    (dst, t)
}

fn closing() -> Arc<OutCfg> {
    Arc::new(OutCfg::Opaque(refuse_tcp()))
}

/// `requested` に頼んだ端点を 1 つ持つ宛先の設定（端点は届いていない）
fn to_cluster(name: &str, requested: Instant) -> Arc<OutCfg> {
    let mut slot = ClusterSlot::new(name);
    slot.requested = requested;
    Arc::new(OutCfg::Opaque(Arc::new(tcp_cfg(vec![(Arc::new(slot), 1)]))))
}

/// `after` の後に `f` をする
fn later(after: Duration, f: impl FnOnce() + 'static) {
    crate::runtime::spawn(async move {
        crate::runtime::time::sleep(after).await;
        f();
    });
}

/// このスレッドの、1 つの種類の待ちの枠を全部使う
fn fill(kind: Waiter) -> Vec<Waiting> {
    std::iter::from_fn(|| Waiting::enter(kind)).collect()
}

/// このスレッドの待っている数（受ける側・送る側・管理ポート）
fn counts() -> [usize; 3] {
    WAITING.with(|w| [w[0].get(), w[1].get(), w[2].get()])
}

/// `n` 本を 1 回ずつ poll して、待ちに入らせる（どれも返らない）
async fn hold<F: Future>(n: usize, mut f: impl FnMut() -> F) -> Vec<Pin<Box<F>>> {
    let mut held: Vec<_> = (0..n).map(|_| Box::pin(f())).collect();
    std::future::poll_fn(|cx| {
        for f in &mut held {
            assert!(f.as_mut().poll(cx).is_pending());
        }
        Poll::Ready(())
    })
    .await;
    held
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn default_in(port: u16) -> Arc<InCfg> {
    Arc::new(default_inbound(
        &Config::for_test("all-unauthenticated"),
        port,
    ))
}

#[test]
fn b1335_a_new_slot_starts_its_deadline() {
    let before = Instant::now();
    let t = OutTarget::new();
    let after = Instant::now();
    assert!(t.until >= before + POLICY_WAIT && t.until <= after + POLICY_WAIT);
}

/// 期限を過ぎた宛先への接続は、待たない（直後に届くポリシーを使わずに返る = 閉じる）
#[test]
fn b1335_outbound_past_the_slot_deadline_does_not_wait() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, t) = out_slot("192.0.2.133:1001", Instant::now());
        later(Duration::from_millis(100), move || {
            t.cfg.store(Some(closing()))
        });
        assert!(outbound(dst).await.is_none());
        assert_eq!(counts(), [0, 0, 0]);
    });
}

#[test]
fn b1335_outbound_within_the_deadline_uses_the_policy() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, t) = out_slot("192.0.2.133:1002", far());
        later(Duration::from_millis(20), move || {
            t.cfg.store(Some(closing()))
        });
        assert!(outbound(dst).await.is_some());
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// inbound の期限は接続ごと: 後から届くポリシーを、待っている接続が使う
#[test]
fn b1335_inbound_uses_a_policy_that_arrives_while_it_waits() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let port = 11;
        let t = in_target(port);
        let ic = default_in(port);
        let arriving = ic.clone();
        later(Duration::from_millis(20), move || {
            t.cfg.store(Some(arriving))
        });
        let got = inbound(port).await.expect("under the cap");
        assert!(got.is_some_and(|got| Arc::ptr_eq(&got, &ic)));
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// 3 秒の待ちの見回りは 60 回以下（2 ms 固定なら約 1,500 回）
#[test]
fn b1335_waiting_polls_at_most_sixty_times() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let mut polls = 0;
        let got = poll_until(Instant::now() + POLICY_WAIT, || {
            polls += 1;
            None::<()>
        })
        .await;
        assert!(got.is_none());
        assert!((2..=60).contains(&polls), "{polls}");
    });
}

/// 上限を超えた接続は待たない。outbound は閉じ、inbound は既定のポリシーにせずに断る
#[test]
fn b1335_over_the_cap_is_closed_at_once() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, t) = out_slot("192.0.2.133:1003", far());
        let port = 12;
        let p = in_target(port);
        let held = (fill(Waiter::Inbound), fill(Waiter::Outbound));
        let ic = default_in(port);
        later(Duration::from_millis(100), move || {
            t.cfg.store(Some(closing()));
            p.cfg.store(Some(ic));
        });
        assert!(outbound(dst).await.is_none(), "waited over the cap");
        assert!(inbound(port).await.is_err(), "waited over the cap");
        assert_eq!(counts(), [MAX_WAITING, MAX_WAITING, 0]);
        drop(held);
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// 受ける側の接続が枠を使い切っても、送る側の新しい宛先は待てて、届いたポリシーを使う
#[test]
fn b1335_inbound_waiters_leave_room_for_outbound() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let port = 15;
        in_target(port);
        let held = hold(MAX_WAITING, || inbound(port)).await;
        assert_eq!(counts(), [MAX_WAITING, 0, 0]);
        let (dst, t) = out_slot("192.0.2.133:1009", far());
        later(Duration::from_millis(20), move || {
            t.cfg.store(Some(closing()))
        });
        assert!(outbound(dst).await.is_some(), "closed by inbound waiters");
        drop(held);
        assert_eq!(counts(), [0, 0, 0]);
    });
}

#[test]
fn b1335_outbound_waiters_leave_room_for_inbound() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, _t) = out_slot("192.0.2.133:1010", far());
        let held = hold(MAX_WAITING, || outbound(dst)).await;
        assert_eq!(counts(), [0, MAX_WAITING, 0]);
        let port = 16;
        let p = in_target(port);
        let ic = default_in(port);
        later(Duration::from_millis(20), move || p.cfg.store(Some(ic)));
        let got = inbound(port).await.expect("closed by outbound waiters");
        assert!(got.is_some());
        drop(held);
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// 管理ポートの要求は自分の枠（64）だけを使う: 65 本目は断り、接続の枠は減らない。接続の枠が埋まっていても待てる
#[test]
fn b1335_admin_requests_use_only_their_own_places() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let port = 17;
        in_target(port);
        let held = hold(MAX_WAITING_ADMIN, || inbound_for_admin(port)).await;
        assert_eq!(counts(), [0, 0, 64]);
        assert!(inbound_for_admin(port).await.is_err(), "the 65th waited");
        let connections = (fill(Waiter::Inbound), fill(Waiter::Outbound));
        assert_eq!(
            (connections.0.len(), connections.1.len()),
            (MAX_WAITING, MAX_WAITING)
        );
        drop(held);
        let one = hold(1, || inbound_for_admin(port)).await;
        assert_eq!(counts(), [MAX_WAITING, MAX_WAITING, 1]);
        drop(one);
        drop(connections);
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// 取った枠へ返る（ほかの種類の数は動かない）
#[test]
fn b1335_a_place_returns_to_its_own_kind() {
    let inbound = Waiting::enter(Waiter::Inbound);
    let outbound = Waiting::enter(Waiter::Outbound);
    let admin = Waiting::enter(Waiter::Admin);
    assert_eq!(counts(), [1, 1, 1]);
    drop(outbound);
    assert_eq!(counts(), [1, 0, 1]);
    drop(admin);
    assert_eq!(counts(), [1, 0, 0]);
    drop(inbound);
    assert_eq!(counts(), [0, 0, 0]);
}

/// 待っている接続のタスクが捨てられても、枠は戻る
#[test]
fn b1335_a_dropped_connection_returns_its_place() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, _t) = out_slot("192.0.2.133:1004", far());
        let port = 13;
        let _p = in_target(port);
        let a = hold(1, || outbound(dst)).await;
        let b = hold(1, || inbound(port)).await;
        assert_eq!(counts(), [1, 1, 0]);
        drop(a);
        drop(b);
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// ポリシーと端点が在る接続は、枠に触らない（枠が空いていなくても通る）
#[test]
fn b1335_a_present_policy_does_not_touch_the_count() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (dst, t) = out_slot("192.0.2.133:1005", far());
        t.cfg.store(Some(closing()));
        let port = 14;
        in_target(port).cfg.store(Some(default_in(port)));
        let held = (
            fill(Waiter::Inbound),
            fill(Waiter::Outbound),
            fill(Waiter::Admin),
        );
        assert!(outbound(dst).await.is_some());
        assert!(inbound(port).await.expect("no waiting").is_some());
        assert!(inbound_for_admin(port).await.expect("no waiting").is_some());
        assert_eq!(counts(), [MAX_WAITING, MAX_WAITING, MAX_WAITING_ADMIN]);
        drop(held);
    });
}

/// 端点を頼んでから 3 秒を過ぎた宛先への接続は、端点を待たない
#[test]
fn b1335_endpoints_past_their_deadline_are_not_waited_for() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "b1335-old-endpoints";
        let requested = Instant::now()
            .checked_sub(POLICY_WAIT)
            .expect("the clock is older than the wait");
        let (dst, t) = out_slot("192.0.2.133:1006", far());
        t.cfg.store(Some(to_cluster(NAME, requested)));
        later(Duration::from_millis(100), || mark_resolved(NAME));
        let held = fill(Waiter::Outbound);
        // 待たないので、枠が空いていなくても通る
        assert!(outbound(dst).await.is_some());
        assert!(!resolved(NAME), "waited for the endpoints");
        drop(held);
    });
}

#[test]
fn b1335_endpoints_within_their_deadline_are_waited_for() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "b1335-new-endpoints";
        let (dst, t) = out_slot("192.0.2.133:1007", far());
        t.cfg.store(Some(to_cluster(NAME, Instant::now())));
        later(Duration::from_millis(20), || mark_resolved(NAME));
        assert!(outbound(dst).await.is_some());
        assert!(resolved(NAME), "did not wait for the endpoints");
        assert_eq!(counts(), [0, 0, 0]);
    });
}

/// 端点を待つ接続も上限に数え、超えた接続は閉じる
#[test]
fn b1335_waiting_for_endpoints_over_the_cap_is_closed() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        const NAME: &str = "b1335-capped-endpoints";
        let (dst, t) = out_slot("192.0.2.133:1008", far());
        t.cfg.store(Some(to_cluster(NAME, Instant::now())));
        later(Duration::from_millis(100), || mark_resolved(NAME));
        let held = fill(Waiter::Outbound);
        assert!(outbound(dst).await.is_none(), "waited over the cap");
        drop(held);
    });
}
