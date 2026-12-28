//! 続いている接続に、受け口の更新が次の要求から効く: 内部リスナー（ambient の waypoint。B-1284）・フィルタチェーンの TLS の
//! 条件（B-1286）・受け口と版を表の 1 回の読みから取る事（B-1287）

use super::closed_chain_tests::{direct, not_http, upstream};
use super::hbone::internal_listener;
use super::identity::{self, test_pki};
use super::model::*;
use super::route_condition_tests::no_runtime;
use super::server::{handle, handle_internal, route, Inherited};
use super::state::{state, ListenerTable};
use super::testing::{h2_script, mesh, socket_script, H2Event, H2Transport, Opts, RawH2};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const REFUSED_STREAM: u32 = 0x7;
const CLIENT: &str = "spiffe://cluster.local/ns/demo/sa/client";
const OTHER: &str = "spiffe://cluster.local/ns/demo/sa/other";
const INTERNAL: &str = "main_internal";

fn laddr() -> SocketAddr {
    "192.0.2.52:41284".parse().unwrap()
}

/// CONNECT の宛先（サービスの VIP）
fn vip() -> SocketAddr {
    "10.0.0.5:80".parse().unwrap()
}

fn peer() -> SocketAddr {
    "10.0.0.9:5555".parse().unwrap()
}

type Tls = Option<Arc<DownstreamTls>>;

fn listener(name: &str, internal: bool, tls: Tls, action: ChainAction) -> MeshListener {
    MeshListener {
        name: name.into(),
        addr: laddr(),
        use_original_dst: false,
        bind_to_port: !internal,
        direction: Direction::Inbound,
        chains: Vec::new(),
        default_chain: Some(Arc::new(FilterChain {
            name: "c".into(),
            m: ChainMatch::default(),
            tls,
            action,
            stats: false,
        })),
        tls_inspector: false,
        http_inspector: false,
        needs_sniff: false,
        internal,
        matcher: None,
    }
}

/// 受け口の表を新しい版に替える
fn publish(mut table: ListenerTable) {
    table.version = state().listeners.load().version + 1;
    state().listeners.store(Arc::new(table));
}

/// 内部リスナー 1 つだけの表（`None` は、消えた表）
pub(super) fn publish_internal(action: Option<ChainAction>) {
    publish(ListenerTable {
        internal: action
            .map(|a| (INTERNAL.into(), Arc::new(listener(INTERNAL, true, None, a))))
            .into_iter()
            .collect(),
        ..Default::default()
    });
}

/// ポートを開く受け口 1 つだけの表
fn publish_bound(tls: Tls, hcm: &Arc<HttpCm>) {
    let action = ChainAction::Http(hcm.clone());
    publish(ListenerTable {
        bound: vec![Arc::new(listener("b1286", false, tls, action))],
        ..Default::default()
    });
}

/// 相手の ID が `principal` の要求だけを許す認可（許せば 200、断れば 403）
fn allow_only(principal: &str) -> Arc<HttpCm> {
    let policy = RbacPolicy {
        permissions: vec![RbacPermission::Any],
        principals: vec![RbacPrincipal::Authenticated(Some(StringMatcher::exact(
            principal,
        )))],
    };
    let m = mesh(Opts {
        direct: Some((200, b"")),
        filters: vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
            action: RbacAction::Allow,
            policies: vec![("p".into(), policy)],
            shadow: false,
        }))],
        ..Opts::default()
    });
    m.ctx.hcm.clone()
}

/// 読みの期限切れ（閉じられずに止まった）を、接続の終わりと間違えない
fn ended(e: &std::io::Error) {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    assert!(
        matches!(e.kind(), BrokenPipe | ConnectionReset | UnexpectedEof),
        "{e}"
    );
}

/// 続いている HTTP/1.1 の接続で GET を 1 つ送る（応答のステータス。応答なしに閉じられたら `None`）
fn h1_get<S: H2Transport>(s: &mut S) -> Option<u16> {
    if let Err(e) = s
        .write_all(b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n")
        .and_then(|()| s.flush())
    {
        ended(&e);
        return None;
    }
    let mut got = Vec::new();
    loop {
        if let Some(status) = whole_response(&got) {
            return Some(status);
        }
        let mut b = [0u8; 1024];
        match s.read(&mut b) {
            Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
            r => {
                if let Err(e) = r {
                    ended(&e);
                }
                assert!(got.is_empty(), "{:?}", String::from_utf8_lossy(&got));
                return None;
            }
        }
    }
}

/// `got` が HTTP/1.1 の応答 1 つの全部（`content-length` の本文まで）なら、そのステータス
fn whole_response(got: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(got).to_ascii_lowercase();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let len: usize = head
        .split("\r\n")
        .find_map(|l| l.strip_prefix("content-length: "))
        .map_or(0, |v| v.parse().unwrap());
    assert!(body.len() <= len, "{text}");
    (body.len() == len).then(|| head[9..12].parse().unwrap())
}

fn timeouts(c: &TcpStream) {
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    c.set_nodelay(true).unwrap();
}

/// 内部リスナーへ渡した接続（外側の接続の相手は `CLIENT`）に、`client` の台本を走らせる
pub(super) async fn inner(client: impl FnOnce(TcpStream) + Send + 'static) {
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        let to = internal_listener(INTERNAL).expect("the internal listener");
        let inherited = Inherited {
            tls: true,
            principal: Some(Arc::from(CLIENT)),
            ..Default::default()
        };
        handle_internal(s, to, peer(), vip(), inherited).await;
    };
    socket_script(serve, move |c| {
        timeouts(&c);
        client(c);
    })
    .await;
}

/// 内部リスナーで受けた接続でも、認可の更新が次の要求から効く（引き継いだ相手の ID は変わらない）
#[test]
#[serial_test::serial(trust_gen)]
fn b1284_inner_connections_follow_the_authorization() {
    if no_runtime() {
        return;
    }
    let (mine, others) = (allow_only(CLIENT), allow_only(OTHER));
    let updates = [(mine.clone(), 200), (others, 403), (mine, 200)];
    crate::runtime::block_on(async move {
        let set = |hcm: &Arc<HttpCm>| publish_internal(Some(ChainAction::Http(hcm.clone())));
        set(&updates[0].0);
        let u = updates.clone();
        inner(move |mut c| {
            for (hcm, want) in &u {
                set(hcm);
                assert_eq!(h1_get(&mut c), Some(*want));
            }
        })
        .await;
        set(&updates[0].0);
        inner(move |c| {
            let mut c = RawH2::new(c);
            for (i, (hcm, want)) in updates.iter().enumerate() {
                set(hcm);
                assert_eq!(c.get(2 * i as u32 + 1), *want);
            }
        })
        .await;
    });
    publish_internal(None);
}

/// 内部リスナーが消えた・鎖が閉じた・HTTP でなくなった後: HTTP/1.1 は次の要求に応えずに閉じ、HTTP/2 は GOAWAY と
/// REFUSED_STREAM で断って、処理中のストリームは終わりまで届ける
#[test]
#[serial_test::serial(trust_gen)]
fn b1284_inner_connections_end_when_the_listener_no_longer_serves_http() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async move {
        for ((name, action), (_, again)) in not_http().into_iter().zip(not_http()) {
            let hcm = direct(200).ctx.hcm.clone();
            publish_internal(Some(ChainAction::Http(hcm)));
            inner(move |mut c| {
                assert_eq!(h1_get(&mut c), Some(200), "{name}");
                publish_internal(action);
                assert_eq!(h1_get(&mut c), None, "{name}");
            })
            .await;

            let (up, go) = upstream();
            let m = mesh(Opts {
                upstream: Some(up),
                ..Opts::default()
            });
            publish_internal(Some(ChainAction::Http(m.ctx.hcm.clone())));
            inner(move |c| {
                let mut c = RawH2::new(c);
                c.open(1, "GET", "/slow", true).flush();
                assert_eq!(c.event(), H2Event::Head(1, 200, false), "{name}");
                assert_eq!(
                    c.event(),
                    H2Event::Data(1, b"hello".into(), false),
                    "{name}"
                );
                publish_internal(again);
                c.open(3, "GET", "/", true).flush();
                assert_eq!(c.event(), H2Event::GoAway(1, 0), "{name}");
                assert_eq!(c.event(), H2Event::Reset(3, REFUSED_STREAM), "{name}");
                go.send(()).unwrap();
                assert_eq!(c.body(1), b"world", "{name}");
                c.finish();
            })
            .await;
        }
    });
    publish_internal(None);
}

/// waypoint の全体の道（HTTP/2 の CONNECT の終端 → 内部リスナー）: 同じトンネルの中の HTTP/1.1 の接続で、更新が次の要求から効き、
/// 受け口が消えればトンネルが終わる
#[test]
#[serial_test::serial(trust_gen)]
fn b1284_tunnelled_connection_follows_the_updates() {
    if no_runtime() {
        return;
    }
    // Envoy として動くプロセスだけが素の CONNECT を受ける
    let _allow = crate::http2::connection::AllowConnectForTest::set(true);
    // CONNECT を終端して、クラスタのエンドポイントの内部リスナーへ渡す外側の設定
    let mut m = mesh(Opts::default());
    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
    let RouteRef::Inline(table) = &mut Arc::get_mut(&mut ctx.hcm).unwrap().routes else {
        panic!("an inline route table");
    };
    let route = &mut Arc::get_mut(table).unwrap().vhosts[0].routes[0];
    let RouteAction::Forward(f) = &mut route.action else {
        panic!("a forwarding route");
    };
    let f = Arc::get_mut(f).unwrap();
    f.connect_terminate = true;
    let ClusterTarget::Single(slot) = &f.target else {
        panic!("a single cluster");
    };
    let mut ep = MeshEndpoint::new(vip());
    ep.internal = Some(Arc::from(INTERNAL));
    slot.endpoints.store(Arc::new(EndpointSet::new(vec![ep])));

    fn get(c: &mut RawH2) -> Option<u16> {
        c.data(1, b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n", false)
            .flush();
        let mut got = Vec::new();
        loop {
            if let Some(status) = whole_response(&got) {
                return Some(status);
            }
            match c.event() {
                H2Event::Data(1, d, false) => got.extend_from_slice(&d),
                H2Event::Data(1, d, true) if d.is_empty() && got.is_empty() => return None,
                other => panic!("unexpected {other:?} after {got:?}"),
            }
        }
    }
    crate::runtime::block_on(async move {
        publish_internal(Some(ChainAction::Http(direct(200).ctx.hcm.clone())));
        h2_script(m.ctx.clone(), |mut c: RawH2| {
            c.connect(1, "10.0.0.5:80").flush();
            assert_eq!(c.event(), H2Event::Head(1, 200, false));
            assert_eq!(get(&mut c), Some(200));
            publish_internal(Some(ChainAction::Http(direct(403).ctx.hcm.clone())));
            assert_eq!(get(&mut c), Some(403));
            publish_internal(None);
            assert_eq!(get(&mut c), None);
        })
        .await;
        // トンネルのタスクを終わらせてから、ランタイムを出る
        crate::runtime::time::sleep(Duration::from_millis(50)).await;
    });
}

/// 受け口を引いている間（元の宛先を調べる所）に表が替わっても、受け口と版は同じ表の物（別々だと、古い受け口に新しい版が
/// 付き、次の更新まで選び直されない）
#[test]
#[serial_test::serial(trust_gen)]
fn b1287_listener_and_version_come_from_the_same_table() {
    let hcm = direct(200).ctx.hcm.clone();
    let table = |original_dst: bool| {
        let mut bound = listener("bound", false, None, ChainAction::Http(hcm.clone()));
        bound.use_original_dst = original_dst;
        let by_dst = listener("by-dst", false, None, ChainAction::Http(hcm.clone()));
        ListenerTable {
            bound: vec![Arc::new(bound)],
            by_addr: [(vip(), Arc::new(by_dst))].into_iter().collect(),
            ..Default::default()
        }
    };
    for original_dst in [false, true] {
        publish(table(original_dst));
        let before = state().listeners.load_full();
        let (target, dst, version) = route(laddr(), |_| {
            publish(table(original_dst));
            vip()
        })
        .expect("a listener");
        assert_eq!(dst, vip());
        assert_eq!(version, Some(before.version), "{original_dst}");
        let want = if original_dst {
            &before.by_addr[&vip()]
        } else {
            &before.bound[0]
        };
        assert!(Arc::ptr_eq(&target, want), "{original_dst}");
        assert_eq!(state().listeners.load().version, before.version + 1);
    }
    assert!(route(vip(), |_| vip()).is_none(), "no listener there");
    publish_internal(None);
}

/// サーバ証明書 `cert`・信頼の根 `roots`（`None` はクライアント証明書を求めない）の TLS の終端
fn tls(cert: &str, roots: Option<&str>, required: bool, san: &[SanMatcher]) -> Tls {
    let alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let cfg = |alpn: &[Vec<u8>]| {
        identity::server_config(cert, roots, san.to_vec(), required, alpn).unwrap()
    };
    Some(Arc::new(DownstreamTls {
        require_client_cert: required,
        server_config: cfg(&alpn),
        server_config_no_alpn: cfg(&[]),
        alpn,
        san_matchers: san.to_vec(),
        cert_name: cert.into(),
        validation_name: roots.map(Into::into),
    }))
}

/// 1 つ目の要求の後に受け口を `next` へ替え、同じ接続の 2 つ目の要求が通るか（`stays`）を見る
fn second_request<S: H2Transport>(
    mut s: S,
    h2: bool,
    next: Tls,
    hcm: Arc<HttpCm>,
    stays: bool,
    name: &str,
) {
    if h2 {
        let mut c = RawH2::over(s);
        assert_eq!(c.get(1), 200, "{name}");
        publish_bound(next, &hcm);
        if stays {
            assert_eq!(c.get(3), 200, "{name}");
        } else {
            c.open(3, "GET", "/", true).flush();
            assert_eq!(c.event(), H2Event::GoAway(1, 0), "{name}");
            assert_eq!(c.event(), H2Event::Reset(3, REFUSED_STREAM), "{name}");
            c.finish();
        }
    } else {
        assert_eq!(h1_get(&mut s), Some(200), "{name}");
        publish_bound(next, &hcm);
        assert_eq!(h1_get(&mut s), stays.then_some(200), "{name}");
        s.finish_writing();
    }
}

/// 鎖が HTTP のまま TLS の条件が替わった時: 今つないでも受け入れられる接続だけが続く。サーバ証明書の差し替えと、同じ中身の
/// 届き直しでは切れない
#[test]
#[serial_test::serial(trust_gen)]
fn b1286_connections_continue_only_if_the_new_tls_conditions_accept_them() {
    if no_runtime() {
        return;
    }
    let ca = test_pki::root("b1286-ca");
    let server = test_pki::leaf(&ca, 1, "srv.test", "spiffe://cluster.local/ns/demo/sa/srv");
    let client = test_pki::leaf(&ca, 2, "client.test", CLIENT);
    for name in ["b1286-cert", "b1286-cert-new"] {
        identity::set_cert_der(name, vec![server.der.clone()], server.key()).unwrap();
    }
    for name in ["b1286-roots", "b1286-roots-new"] {
        identity::set_roots_pem(name, ca.pem.as_bytes()).unwrap();
    }
    const CERT: &str = "b1286-cert";
    let roots = Some("b1286-roots");
    let uri = |v: &str| [SanMatcher::exact(v)];
    let dns = |v: &str| {
        [SanMatcher {
            kind: Some(SanKind::Dns),
            ..SanMatcher::exact(v)
        }]
    };
    let optional = || tls(CERT, roots, false, &[]);
    // （更新, クライアント証明書を出すか, 受けた時の TLS, 替えた後の TLS, 接続が続くか）
    let cases = [
        ("same content", false, optional(), optional(), true),
        (
            "server certificate",
            false,
            optional(),
            tls("b1286-cert-new", roots, false, &[]),
            true,
        ),
        (
            "client certificate requested",
            false,
            tls(CERT, None, false, &[]),
            optional(),
            true,
        ),
        (
            "client certificate required",
            false,
            optional(),
            tls(CERT, roots, true, &[]),
            false,
        ),
        ("TLS removed", false, optional(), None, false),
        (
            "server certificate, mTLS",
            true,
            tls(CERT, roots, true, &uri(CLIENT)),
            tls("b1286-cert-new", roots, true, &uri(CLIENT)),
            true,
        ),
        (
            "required, already presented",
            true,
            optional(),
            tls(CERT, roots, true, &[]),
            true,
        ),
        (
            "another name of the same certificate",
            true,
            tls(CERT, roots, true, &uri(CLIENT)),
            tls(CERT, roots, true, &dns("client.test")),
            true,
        ),
        (
            "name of another client",
            true,
            tls(CERT, roots, true, &uri(CLIENT)),
            tls(CERT, roots, true, &uri(OTHER)),
            false,
        ),
        (
            "trust anchors",
            true,
            tls(CERT, roots, true, &[]),
            tls(CERT, Some("b1286-roots-new"), true, &[]),
            false,
        ),
        ("plaintext to TLS", false, None, optional(), false),
    ];
    let hcm = direct(200).ctx.hcm.clone();
    crate::runtime::block_on(async move {
        for (name, with_cert, first, next, stays) in cases {
            for h2 in [false, true] {
                publish_bound(first.clone(), &hcm);
                let (next, hcm) = (next.clone(), hcm.clone());
                let mut config = test_pki::stock_client(&ca, with_cert.then_some(&client), &[]);
                if h2 {
                    Arc::get_mut(&mut config).unwrap().alpn_protocols = vec![b"h2".to_vec()];
                }
                let secure = first.is_some();
                let serve = |s| handle(s, peer(), laddr());
                socket_script(serve, move |c| {
                    timeouts(&c);
                    if secure {
                        let conn =
                            rustls::ClientConnection::new(config, "srv.test".try_into().unwrap())
                                .unwrap();
                        let s = rustls::StreamOwned::new(conn, c);
                        second_request(s, h2, next, hcm, stays, name);
                    } else {
                        second_request(c, h2, next, hcm, stays, name);
                    }
                })
                .await;
            }
        }
    });
    publish_internal(None);
}
