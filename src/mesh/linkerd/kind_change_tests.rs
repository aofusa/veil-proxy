//! B-1156: 続いている HTTP の接続の宛先・ポートのポリシーが、HTTP でない種類に替わった時（許可の HTTPRoute を消した等）と、
//! ポリシーの情報が無い時。前者は古いルートと認可で続けずに接続を終え、後者は最後に受け取った設定で続ける

use super::failure_tests::{
    backend, first, forward, http, no_runtime, opaque, set_policy, target, upstream,
};
use super::*;
use crate::mesh::l7::ConnCtx;
use crate::mesh::testing::{self, H2Event, RawH2};
use std::io::{Read, Write};

const REFUSED_STREAM: u32 = 0x7;

/// 今のポリシーで受けた接続の文脈
fn accepted(direction: Direction, dst: SocketAddr) -> Arc<ConnCtx> {
    let CurrentHcm::Http(hcm) = current_hcm(direction, dst) else {
        panic!("the policy does not serve HTTP");
    };
    let peer = "127.0.0.1:1".parse().unwrap();
    super::super::conn::ctx(hcm, direction, dst, peer, None)
}

/// 接続の途中の更新
type Change = Box<dyn Fn() + Send>;

/// 接続を張ったまま、要求 → `lost`（情報が無くなる）→ 要求 → `not_http` → 要求。最後の要求だけが断られる
async fn check(h2: bool, ctx: Arc<ConnCtx>, lost: Change, not_http: Change) {
    if h2 {
        testing::h2_script(ctx, move |mut c: RawH2| {
            assert_eq!(c.get(1), 200);
            lost();
            assert_eq!(c.get(3), 200, "without a policy");
            not_http();
            c.open(5, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(3, 0));
            assert_eq!(c.event(), H2Event::Reset(5, REFUSED_STREAM));
            c.finish();
        })
        .await;
        return;
    }
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        crate::mesh::http1::serve(s, Vec::new(), ctx).await
    };
    testing::socket_script(serve, move |mut c: std::net::TcpStream| {
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let get = |c: &mut std::net::TcpStream| {
            c.write_all(b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n").unwrap();
        };
        let ok = |c: &mut std::net::TcpStream| {
            let mut got = Vec::new();
            while !got.ends_with(b"\r\n\r\nok") {
                let mut b = [0u8; 4096];
                let n = c.read(&mut b).unwrap();
                assert!(n > 0, "closed: {:?}", String::from_utf8_lossy(&got));
                got.extend_from_slice(&b[..n]);
            }
            assert!(got.starts_with(b"HTTP/1.1 200 "), "{got:?}");
        };
        get(&mut c);
        ok(&mut c);
        lost();
        get(&mut c);
        ok(&mut c);
        not_http();
        get(&mut c);
        let mut rest = Vec::new();
        if let Err(e) = c.read_to_end(&mut rest) {
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
        }
        assert_eq!(rest, b"", "{:?}", String::from_utf8_lossy(&rest));
    })
    .await;
}

/// 上流（HTTP/2 の下流には HTTP/2 で繋ぐ）
fn app(h2: bool) -> SocketAddr {
    if h2 {
        testing::h2_upstream(2)
    } else {
        upstream().0
    }
}

#[test]
fn b1156_outbound_policy_that_is_no_longer_http_ends_the_connection() {
    if no_runtime() {
        return;
    }
    let refuse = |_: SocketAddr| OutCfg::Opaque(refuse_tcp());
    let to_opaque = |up: SocketAddr| {
        let cfg = Arc::new(Config::for_test("all-unauthenticated"));
        let kind = opaque(&[], first(vec![backend(forward(up), &[])]));
        let pol = super::failure_tests::policy(Some(kind));
        translate_outbound(&cfg, up, &pol).unwrap()
    };
    let no_tls_route = |_: SocketAddr| OutCfg::Tls(TlsRoutes(Vec::new()));
    let kinds: [fn(SocketAddr) -> OutCfg; 3] = [refuse, to_opaque, no_tls_route];
    crate::runtime::block_on(async move {
        for h2 in [true, false] {
            for (i, kind) in kinds.into_iter().enumerate() {
                let up = app(h2);
                let dst =
                    SocketAddr::from(([192, 0, 2, 156], 41560 + 10 * u16::from(h2) + i as u16));
                set_policy(dst, Some(http(&[], first(vec![backend(forward(up), &[])]))));
                let ctx = accepted(Direction::Outbound, dst);
                let lost = move || target(dst).cfg.store(None);
                let not_http = move || target(dst).cfg.store(Some(Arc::new(kind(up))));
                check(h2, ctx, Box::new(lost), Box::new(not_http)).await;
            }
        }
    });
}

#[test]
fn b1156_inbound_port_that_becomes_opaque_ends_the_connection() {
    if no_runtime() {
        return;
    }
    let set = |port: u16, cfg: Option<InCfg>| {
        let t = Arc::new(InPort {
            cfg: ArcSwapOption::empty(),
        });
        IN.rcu(|m| {
            let mut m = (**m).clone();
            m.entry(port).or_insert_with(|| t.clone());
            m
        });
        IN.load().get(&port).unwrap().cfg.store(cfg.map(Arc::new));
    };
    crate::runtime::block_on(async move {
        for h2 in [true, false] {
            // 中継先は元の宛先
            let up = app(h2);
            let mut cfg = Config::for_test("all-unauthenticated");
            set(up.port(), Some(default_inbound(&cfg, up.port())));
            let ctx = accepted(Direction::Inbound, up);
            cfg.opaque_ports.push(up.port());
            let lost = move || set(up.port(), None);
            let not_http = move || set(up.port(), Some(default_inbound(&cfg, up.port())));
            check(h2, ctx, Box::new(lost), Box::new(not_http)).await;
        }
    });
}

/// 読めない更新が届いたら、続いている接続も、前のルートと認可で続けずに終わる
#[test]
fn b1033_unreadable_update_ends_the_connection() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for h2 in [true, false] {
            let up = app(h2);
            let dst = SocketAddr::from(([192, 0, 2, 156], 41_620 + u16::from(h2)));
            set_policy(dst, Some(http(&[], first(vec![backend(forward(up), &[])]))));
            let ctx = accepted(Direction::Outbound, dst);
            let lost = move || target(dst).cfg.store(None);
            let unread = move || {
                let mut h = p::OutboundHttp::default();
                h.routes.push(p::OutboundHttpRoute {
                    hosts: vec![p::HostMatch::default()],
                    ..Default::default()
                });
                let kind = Some(p::outbound_protocol::Kind::Http1(h));
                let cfg = Arc::new(Config::for_test("all-unauthenticated"));
                let pol = super::failure_tests::policy(kind);
                apply_outbound(&cfg, dst, &target(dst), &pol);
            };
            check(h2, ctx, Box::new(lost), Box::new(unread)).await;

            let app = app(h2);
            let cfg = Config::for_test("all-unauthenticated");
            let port = Arc::new(InPort {
                cfg: ArcSwapOption::new(Some(Arc::new(default_inbound(&cfg, app.port())))),
            });
            IN.rcu(|m| {
                let mut m = (**m).clone();
                m.insert(app.port(), port.clone());
                m
            });
            let ctx = accepted(Direction::Inbound, app);
            let lost_port = port.clone();
            let lost = move || lost_port.cfg.store(None);
            let unread = move || {
                let mut d = p::InboundDetect::default();
                d.http_routes.push(p::InboundHttpRoute {
                    hosts: vec![p::HostMatch::default()],
                    ..Default::default()
                });
                let kind = Some(p::inbound_protocol::Kind::Detect(d));
                let srv = p::Server {
                    protocol: Some(p::InboundProtocol { kind }),
                    ..Default::default()
                };
                apply_inbound(&cfg, app.port(), &port, &srv);
            };
            check(h2, ctx, Box::new(lost), Box::new(unread)).await;
        }
    });
}

/// 種類が HTTP でなくなって断った接続は、HTTP に戻っても受けない: 新しい設定（別の `Arc<HttpCm>`）に替わった時も、最初と
/// 同じ `Arc<HttpCm>` が入れ直された時も。断った要求は上流に届かない
#[test]
fn b1251_linkerd_return_to_http_is_still_refused() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for same_hcm in [true, false] {
            let (up, seen) = testing::recording_h2_upstream(2);
            let dst = SocketAddr::from(([192, 0, 2, 156], 41600 + u16::from(same_hcm)));
            let policy = move || Some(http(&[], first(vec![backend(forward(up), &[])])));
            set_policy(dst, policy());
            let ctx = accepted(Direction::Outbound, dst);
            let first_cfg = target(dst).cfg.load_full();
            testing::h2_script(ctx, move |mut c: RawH2| {
                assert_eq!(c.get(1), 200);
                // 処理中のストリームを残して、接続がフレームを読み続けるようにする
                c.open(3, "GET", "/stream", true).flush();
                assert_eq!(c.event(), H2Event::Head(3, 200, false));
                assert_eq!(c.event(), H2Event::Data(3, b"hello".into(), false));
                target(dst)
                    .cfg
                    .store(Some(Arc::new(OutCfg::Opaque(refuse_tcp()))));
                c.open(5, "GET", "/refused", true).flush();
                assert_eq!(c.event(), H2Event::GoAway(3, 0));
                assert_eq!(c.event(), H2Event::Reset(5, REFUSED_STREAM));
                if same_hcm {
                    target(dst).cfg.store(first_cfg);
                } else {
                    set_policy(dst, policy());
                }
                c.open(7, "GET", "/refused", true).flush();
                assert_eq!(
                    c.event(),
                    H2Event::Reset(7, REFUSED_STREAM),
                    "same HttpCm: {same_hcm}"
                );
                c.cancel(3).flush();
                c.finish();
            })
            .await;
            let paths: Vec<String> = seen
                .try_iter()
                .flatten()
                .filter(|f| f.starts_with(":path: "))
                .collect();
            assert_eq!(paths, [":path: /", ":path: /stream"]);
        }
    });
}
