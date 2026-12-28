//! F-431 の U5-5b: 閉じている購読の数（`veil_linkerd_closed`）、警告の回数（B-1161・届かない時のまとめ）、プロトコルの
//! 検出の期限（B-1035）。

// 理由付き allow: 試験の相手は、別のスレッドの同期のソケット（データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::failure_tests::{
    backend, echo, field, first, forward, injector, opaque, plain_at, policy, raw, set_policy,
    target,
};
use super::route_hosts_tests::authz;
use super::rules_tests::{dst, http_in, http_out, prefix, rule};
use super::unreachable_tests::{
    bad, in_policy, in_target, out_policy, run, said_unreachable, wait_for, Act, Control,
};
use super::*;
use crate::mesh::linkerd::conn;
use crate::mesh::testing::rt;
use crate::mesh::wire::take_told;
use prost::Message;
use std::sync::atomic::AtomicUsize;

/// [inbound, outbound, destination] の閉じている数がこの値になるまで待つ
async fn closed_becomes(want: [usize; 3]) {
    wait_for("the closed gauge", || closed_counts() == want).await;
}

fn duration(seconds: i64, nanos: i32) -> p::Duration {
    p::Duration { seconds, nanos }
}

/// 検出の宛先のポリシー
fn out_detect(timeout: Option<p::Duration>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Detect(p::OutboundDetect {
        timeout,
        opaque: None,
        http1: Some(p::OutboundHttp::default()),
        http2: None,
    })
}

/// 検出のポートのポリシー（誰でも許す）
fn in_detect(timeout: Option<p::Duration>) -> p::Server {
    p::Server {
        protocol: Some(p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Detect(p::InboundDetect {
                timeout,
                http_routes: Vec::new(),
            })),
        }),
        authorizations: p::leaves(&[authz(None)]),
        ..Default::default()
    }
}

/// 系列は 3 本で、ラベルは `kind` だけ
#[test]
fn f431_u5b_the_closed_gauge_has_three_series() {
    let text = crate::mesh::linkerd::metrics::text();
    let series: Vec<_> = text
        .lines()
        .filter(|l| l.starts_with("veil_linkerd_closed{"))
        .collect();
    assert_eq!(series.len(), 3, "{series:?}");
    for kind in ["inbound", "outbound", "destination"] {
        let head = format!("veil_linkerd_closed{{kind=\"{kind}\"}} ");
        assert!(series.iter().any(|l| l.starts_with(&head)), "{series:?}");
    }
}

/// outbound: 変換が断るポリシーと、届かなくて閉じた宛先を数え、使えるポリシーで 0 に戻る
#[test]
fn f431_u5b_the_gauge_follows_an_outbound_destination() {
    run(async {
        // 種類の読めないプロトコル（全部を断る）と、答えの前の切断
        for first_answer in [Act::Message(policy(None).encode_to_vec()), Act::Reset] {
            let (dst, _) = echo(b'D');
            let ctl = Control::new(
                "all-unauthenticated",
                vec![vec![first_answer, Act::Status(14)]],
            );
            target(dst);
            crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
            closed_becomes([0, 1, 0]).await;
            let text = crate::mesh::linkerd::metrics::text();
            assert!(text.contains("veil_linkerd_closed{kind=\"outbound\"} 1\n"));
            // 同じ答えが続いても増えない
            ctl.settle(2).await;
            assert_eq!(closed_counts(), [0, 1, 0]);
            ctl.answer(vec![out_policy(dst, false)]);
            closed_becomes([0, 0, 0]).await;
        }
    });
}

/// inbound: 読めない最初の応答と、変換が断るポリシーを数え、使えるポリシーで 0 に戻る
#[test]
fn f431_u5b_the_gauge_follows_an_inbound_port() {
    run(async {
        let (app, _) = echo(b'D');
        let unreadable_kind = p::Server {
            protocol: Some(p::InboundProtocol { kind: None }),
            ..Default::default()
        };
        let ctl = Control::new("deny", vec![vec![bad()]]);
        in_target(app.port());
        crate::runtime::spawn(watch_inbound(ctl.cfg.clone(), app.port()));
        closed_becomes([1, 0, 0]).await;
        ctl.answer(vec![in_policy(true), Act::Status(14)]);
        closed_becomes([0, 0, 0]).await;
        let refused = Act::Message(unreadable_kind.encode_to_vec());
        ctl.answer(vec![refused, Act::Status(14)]);
        closed_becomes([1, 0, 0]).await;
        // 読めた版の後の読めない応答は前の版のまま = 数も前のまま
        ctl.answer(vec![bad()]);
        ctl.settle(2).await;
        assert_eq!(closed_counts(), [1, 0, 0]);
        ctl.answer(vec![in_policy(true)]);
        closed_becomes([0, 0, 0]).await;
    });
}

/// 平文のエンドポイント
fn good_endpoint(n: u8) -> Vec<u8> {
    plain_at(SocketAddr::from(([10, 0, 0, n], 80))).encode_to_vec()
}

/// 相手の ID の種類の読めないエンドポイント
fn unusable_endpoint(n: u8) -> Vec<u8> {
    let mut wa = plain_at(SocketAddr::from(([10, 0, 0, n], 80)));
    wa.tls_identity = Some(p::TlsIdentity::default());
    wa.encode_to_vec()
}

/// 相手の ID の中に、veil の知らない番号の在るエンドポイント
fn unread_endpoint(n: u8) -> Vec<u8> {
    let name = [field(1, b"web.test"), field(15, b"x")].concat();
    [good_endpoint(n), field(5, &field(1, &name))].concat()
}

fn add(addrs: &[Vec<u8>]) -> p::update::Update {
    p::update::Update::Add(p::WeightedAddrSet {
        addrs: raw(addrs),
        metric_labels: HashMap::new(),
    })
}

/// destination: 使えない端点を外している間だけ数える
#[test]
fn f431_u5b_the_gauge_follows_a_destination() {
    run(async {
        let answer = |addrs: &[Vec<u8>]| {
            let update = p::Update {
                update: Some(add(addrs)),
            };
            vec![Act::Message(update.encode_to_vec()), Act::Status(14)]
        };
        let slot = Arc::new(ClusterSlot::new("f431-u5b-dst"));
        let ctl = Control::destination(vec![answer(&[good_endpoint(1), unread_endpoint(2)])]);
        let path = "svc.ns.svc.cluster.local:80".to_string();
        crate::runtime::spawn(watch_destination(ctl.cfg.clone(), path, slot));
        closed_becomes([0, 0, 1]).await;
        ctl.answer(answer(&[good_endpoint(1), good_endpoint(2)]));
        closed_becomes([0, 0, 0]).await;
        ctl.answer(answer(&[unusable_endpoint(2)]));
        closed_becomes([0, 0, 1]).await;
        ctl.answer(answer(&[good_endpoint(2)]));
        closed_becomes([0, 0, 0]).await;
    });
}

/// 端点が外れる・消える・何も変えない更新ごとの、閉じているか
#[test]
fn f431_u5b_an_update_says_whether_endpoints_are_left_out() {
    let slot = ClusterSlot::new("f431-u5b-update");
    let mut current = Endpoints::new();
    let mut apply =
        |update| apply_update("f431-u5b-update", &slot, &mut current, p::Update { update });
    let remove = |n: u8| {
        let addr = p::TcpAddress {
            ip: Some(p::IpAddress::from_ip([10, 0, 0, n].into())),
            port: 80,
        };
        p::update::Update::Remove(p::AddrSet { addrs: vec![addr] })
    };
    assert_eq!(apply(Some(add(&[unread_endpoint(2)]))), Some(true));
    assert_eq!(apply(Some(add(&[good_endpoint(1)]))), Some(true));
    assert_eq!(apply(None), None);
    assert_eq!(apply(Some(remove(2))), Some(false));
    assert_eq!(apply(Some(add(&[unusable_endpoint(3)]))), Some(true));
    assert_eq!(apply(Some(remove(3))), Some(false));
    // アドレスの読めない端点は、`NoEndpoints` まで残る
    assert_eq!(apply(Some(add(&[vec![0x0a, 0x05]]))), Some(true));
    assert_eq!(apply(Some(add(&[good_endpoint(4)]))), Some(true));
    let gone = p::update::Update::NoEndpoints(p::NoEndpoints {});
    assert_eq!(apply(Some(gone)), Some(false));
}

/// B-1161: 変換のたびに出る警告は、同じ中身なら 1 回
#[test]
fn f431_u5b_translation_warnings_are_told_once() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let failing = vec![injector(500, None)];
    let kind = p::outbound_protocol::Kind::Detect(p::OutboundDetect {
        timeout: Some(duration(3600, 0)),
        opaque: None,
        http1: Some(p::OutboundHttp {
            routes: vec![p::OutboundHttpRoute {
                rules: vec![p::OutboundHttpRule {
                    filters: raw(&failing),
                    backends: first(vec![backend(forward(dst()), &failing)]),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            failure_accrual: None,
        }),
        http2: None,
    });
    let pol = policy(Some(kind));
    let t = OutTarget {
        cfg: ArcSwapOption::empty(),
    };
    take_told();
    for _ in 0..3 {
        apply_outbound(&cfg, dst(), &t, &pol);
    }
    let told = take_told();
    for said in [
        "every request is answered with 500",
        "a backend with weight 1",
        "detect.timeout",
    ] {
        let lines: Vec<_> = told.iter().filter(|l| l.contains(said)).collect();
        assert_eq!(lines.len(), 1, "{said}: {told:?}");
    }
}

/// 受けてすぐ閉じる相手。受けた数が、制御プレーンへの試みの数
fn hanging_up() -> (SocketAddr, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let n = attempts.clone();
    std::thread::spawn(move || {
        while let Ok((s, _)) = l.accept() {
            n.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (addr, attempts)
}

/// 届かない試みを何回重ねても、警告は種類ごとに 1 回
#[test]
fn f431_u5b_an_unreachable_controller_is_told_once_per_kind() {
    run(async {
        let (app, _) = echo(b'D');
        let ((out, out_n), (inn, inn_n), (dest, dest_n)) =
            (hanging_up(), hanging_up(), hanging_up());
        let config = |addr: SocketAddr| {
            let mut c = Config::for_test("deny");
            c.policy_addr = addr.to_string();
            c.dst_addr = addr.to_string();
            Arc::new(c)
        };
        target(app);
        in_target(app.port());
        crate::runtime::spawn(watch_outbound(config(out), app));
        crate::runtime::spawn(watch_inbound(config(inn), app.port()));
        let slot = Arc::new(ClusterSlot::new("f431-u5b-lost"));
        crate::runtime::spawn(watch_destination(config(dest), "svc:80".into(), slot));
        wait_for("five attempts of each", || {
            [&out_n, &inn_n, &dest_n]
                .iter()
                .all(|n| n.load(Ordering::SeqCst) >= 5)
        })
        .await;
        let said = said_unreachable();
        assert_eq!(said.len(), 3, "{said:?}");
        for (controller, then) in [
            (
                "policy",
                "destinations that have not been answered yet are closed",
            ),
            ("policy", "inbound ports keep their policy"),
            ("destination", "endpoints stay as they are"),
        ] {
            let head = format!("the {controller} controller cannot be reached: ");
            let hit = |l: &String| l.contains(&head) && l.contains(then);
            assert!(said.iter().any(hit), "{then}: {said:?}");
        }
    });
}

/// 答えが来た後でまた届かなくなれば、もう 1 回。ポリシーが届いた後の接続の失敗も知らせる
#[test]
fn f431_u5b_a_new_outage_is_told_again() {
    run(async {
        let (to, _) = echo(b'D');
        let answers = || vec![vec![out_policy(to, false), Act::Close]];
        let ctl = Control::new("all-unauthenticated", answers());
        target(to);
        crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), to));
        wait_for("the first outage", || said_unreachable().len() == 1).await;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        ctl.plug(&l, &policy_target(&ctl.cfg), answers());
        drop(l);
        wait_for("the second outage", || said_unreachable().len() == 2).await;
    });
}

/// 届かない宛先が何個あっても、覚える枠を使い切らず、後の別の警告が出る
#[test]
fn f431_u5b_unreachable_destinations_do_not_use_up_the_warnings() {
    UNREACHABLE.set(0);
    SAID_UNREACHABLE.with(|s| s.borrow_mut().clear());
    take_told();
    let cfg = Config::for_test("deny");
    let e = CallError::Other("connection refused".into());
    for i in 0..2000u32 {
        let to = SocketAddr::from((std::net::Ipv4Addr::from(0x0a00_0000 + i), 80));
        let t = OutTarget {
            cfg: ArcSwapOption::empty(),
        };
        let mut errors = WatchErrors::new(format!("[linkerd] outbound policy for {to}"));
        let (then, closed) = outbound_unanswered(&cfg, to, &t, &e);
        assert!(closed);
        tell_failure(Watched::Outbound, &mut errors, &e, true, then);
    }
    wire::tell_once("[linkerd] f431-u5b: another warning".into());
    let told = take_told();
    assert_eq!(told.len(), 1, "{} lines", told.len());
    assert_eq!(said_unreachable().len(), 1);
}

/// B-1035: 検出の期限は届いた値。欄なし・0・負は 10 秒、長すぎる値は 60 秒
#[test]
fn b1035_the_detect_timeout_is_the_policys() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let secs = Duration::from_secs;
    let cases = [
        (None, secs(10)),
        (Some(duration(0, 0)), secs(10)),
        (Some(duration(-1, 0)), secs(10)),
        (Some(duration(-1, 500_000_000)), secs(10)),
        (Some(duration(0, -5)), secs(10)),
        (Some(duration(3, 0)), secs(3)),
        (Some(duration(0, 500_000_000)), Duration::from_millis(500)),
        (Some(duration(60, 0)), secs(60)),
        (Some(duration(61, 0)), secs(60)),
        (Some(duration(i64::MAX, 0)), secs(60)),
    ];
    for (timeout, want) in cases {
        let pol = policy(Some(out_detect(timeout.clone())));
        let OutCfg::Http { detect_timeout, .. } = translate_outbound(&cfg, dst(), &pol).unwrap()
        else {
            panic!("not HTTP");
        };
        assert_eq!(detect_timeout, want, "outbound {timeout:?}");
        let ic = translate_inbound(&cfg, 80, &in_detect(timeout.clone())).unwrap();
        assert_eq!(ic.detect_timeout, want, "inbound {timeout:?}");
    }
    // HTTP と宣言したポートには値が届かない
    let ic = translate_inbound(&cfg, 80, &http_in(&[rule("r", prefix("/"))])).unwrap();
    assert_eq!(ic.detect_timeout, secs(10));
}

/// 期限・間隔は 1 年で切り、切ったら指摘する。1 年以下の値・欄なし・0・負は今までどおり
// F-431
#[test]
fn f431_u5c_a_duration_is_cut_at_one_year() {
    let year = 365 * 24 * 60 * 60_i64;
    let cut = Some(Duration::from_secs(year as u64));
    for (given, want, noted) in [
        (None, None, false),
        (Some(duration(0, 0)), None, false),
        (Some(duration(-1, 0)), None, false),
        (Some(duration(3, 0)), Some(Duration::from_secs(3)), false),
        (Some(duration(year, 0)), cut, false),
        (Some(duration(year, 1)), cut, true),
        (Some(duration(year + 1, 0)), cut, true),
        (Some(duration(i64::MAX, 0)), cut, true),
        (Some(duration(i64::MAX, i32::MAX)), cut, true),
    ] {
        let (got, notes) = collect_notes(|| dur(&given));
        assert_eq!(got, want, "{given:?}");
        assert_eq!(notes.ignored_summary().is_some(), noted, "{given:?}");
    }
}

/// 変換を通した先（ルートの期限・アイドル・再試行の期限・外れの罰）にも、切った値が入る
// F-431
#[test]
fn f431_u5c_the_translated_policy_holds_the_cut_durations() {
    let long = || Some(duration(i64::MAX, 0));
    let year = Duration::from_secs(365 * 24 * 60 * 60);
    let kind = p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: vec![p::OutboundHttpRoute {
            rules: vec![p::OutboundHttpRule {
                backends: first(vec![backend(forward(dst()), &[])]),
                timeouts: Some(p::Timeouts {
                    response: long(),
                    request: long(),
                    idle: long(),
                }),
                retry: Some(p::HttpRetry {
                    max_retries: 1,
                    timeout: long(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        failure_accrual: None,
    });
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let pol = policy(Some(kind));
    let (translated, notes) = collect_notes(|| translate_outbound(&cfg, dst(), &pol));
    let Ok(OutCfg::Http { hcm, .. }) = translated else {
        panic!("not HTTP");
    };
    let said = notes.ignored_summary().expect("noted");
    assert!(said.contains("is cut to that length"), "{said}");
    let RouteRef::Inline(t) = &hcm.routes else {
        panic!("an inline table");
    };
    let RouteAction::Forward(a) = &t.vhosts[0].routes[0].action else {
        panic!("not forwarded");
    };
    let timeout = a.timeout.expect("timeouts");
    assert_eq!((timeout.response, timeout.stream), (Some(year), Some(year)));
    assert_eq!(a.idle_timeout, Some(year));
    let retry = a.retry.as_ref().expect("retried");
    assert_eq!(retry.per_try_timeout, Some(year));

    let fa = p::FailureAccrual {
        kind: Some(p::failure_accrual::Kind::ConsecutiveFailures(
            p::ConsecutiveFailures {
                max_failures: 1,
                backoff: Some(p::ExponentialBackoff {
                    min_backoff: long(),
                    max_backoff: long(),
                    ..Default::default()
                }),
            },
        )),
    };
    let out = outlier(Some(&fa)).expect("accrual");
    assert_eq!(out.base_ejection, year);
    assert!(
        matches!(out.readmit, Readmit::Linkerd { max_backoff, .. } if max_backoff == year),
        "{:?}",
        out.readmit
    );
}

/// 繋いだまま何も送らないクライアント（サーバが先に話すプロトコル）を `serve` に渡し、`reached` が増えるまでの時間
async fn silent_until_relayed<F: std::future::Future<Output = ()> + 'static>(
    reached: Arc<AtomicUsize>,
    serve: impl FnOnce(crate::runtime::tcp::TcpStream, SocketAddr) -> F,
) -> Duration {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, peer) = l.accept().unwrap();
    let start = std::time::Instant::now();
    crate::runtime::spawn(serve(rt(s), peer));
    wait_for("the relay", || reached.load(Ordering::SeqCst) == 1).await;
    let took = start.elapsed();
    drop(client);
    took
}

/// B-1035: outbound の検出は、届いた期限で opaque へ倒れる
#[test]
fn b1035_a_silent_outbound_connection_is_relayed_at_the_policys_timeout() {
    run(async {
        let (to, passed) = echo(b'D');
        let to_it = first(vec![backend(forward(to), &[])]);
        let p::outbound_protocol::Kind::Opaque(through) = opaque(&[], to_it) else {
            panic!("not opaque");
        };
        let mut kind = out_detect(Some(duration(0, 100_000_000)));
        if let p::outbound_protocol::Kind::Detect(d) = &mut kind {
            d.opaque = Some(through);
        }
        set_policy(to, Some(kind));
        let cfg = Config::for_test("all-unauthenticated");
        let took = silent_until_relayed(passed, |s, peer| async move {
            conn::outbound(&cfg, s, peer, to).await
        })
        .await;
        // 読まなければ 10 秒
        assert!(took < Duration::from_secs(8), "{took:?}");
    });
}

/// B-1035: inbound の検出のポートは、届いた期限で L4 の中継へ倒れる
#[test]
fn b1035_a_silent_inbound_connection_is_relayed_at_the_policys_timeout() {
    run(async {
        let (app, passed) = echo(b'D');
        let cfg = Arc::new(Config::for_test("deny"));
        let t = in_target(app.port());
        apply_inbound(
            &cfg,
            app.port(),
            &t,
            &in_detect(Some(duration(0, 100_000_000))),
        );
        let took = silent_until_relayed(passed, |s, peer| async move {
            let ds = crate::mesh::server::plain(s, Vec::new()).await.unwrap();
            conn::serve_port(&cfg, ds, Vec::new(), peer, app, None, true).await
        })
        .await;
        assert!(took < Duration::from_secs(8), "{took:?}");
    });
}

/// 読めたポリシーの後でも、パスの条件に知らない番号の在る更新は、前のポリシーを使い続けずに閉じる
#[test]
fn f431_u5b_an_unknown_number_in_a_path_update_closes() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let good = [rule("open", prefix("/"))];
    let grown = [field(2, b"/a"), field(15, b"x")].concat();
    let matches = raw(&[field(1, &grown)]);
    let mut out = http_out(&good);
    let p::outbound_protocol::Kind::Http1(h) = &mut out else {
        panic!("not HTTP");
    };
    h.routes[0].rules[0].matches = matches.clone();
    let mut srv = http_in(&good);
    let Some(p::inbound_protocol::Kind::Http1(h)) = &mut srv.protocol.as_mut().unwrap().kind else {
        panic!("not HTTP");
    };
    h.routes[0].rules[0].matches = matches;

    let t = OutTarget {
        cfg: ArcSwapOption::empty(),
    };
    assert!(!apply_outbound(
        &cfg,
        dst(),
        &t,
        &policy(Some(http_out(&good)))
    ));
    take_told();
    assert!(apply_outbound(&cfg, dst(), &t, &policy(Some(out))));
    assert!(matches!(
        t.cfg.load().as_deref(),
        Some(OutCfg::Opaque(tp)) if tp.clusters.is_empty()
    ));
    let told = take_told();
    assert!(told.iter().any(|l| l.contains("PathMatch.15")), "{told:?}");
    assert!(!apply_outbound(
        &cfg,
        dst(),
        &t,
        &policy(Some(http_out(&good)))
    ));
    assert!(matches!(t.cfg.load().as_deref(), Some(OutCfg::Http { .. })));

    let t = InPort {
        cfg: ArcSwapOption::empty(),
    };
    let proto = || t.cfg.load_full().unwrap().proto;
    assert!(!apply_inbound(&cfg, 80, &t, &http_in(&good)));
    assert!(apply_inbound(&cfg, 80, &t, &srv));
    assert_eq!(proto(), InProto::Opaque);
    assert!(!apply_inbound(&cfg, 80, &t, &http_in(&good)));
    assert_eq!(proto(), InProto::Http1);
}
