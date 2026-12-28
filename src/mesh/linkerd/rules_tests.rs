//! B-1033・B-726・B-1225・B-1326・B-1329: 読めない一致の条件・フィルタ・エンドポイントは、条件の消えた規則・平文・別のポートに
//! 化けずに閉じる。読めない更新も同じ。制御プレーンが送る形のポリシーを変換に通し、要求ごとの行き先を見る。

use super::failure_tests::{
    backend, ctx, field, first, forward, forward_to, injector, no_runtime, opaque, plain_at,
    policy, upstream,
};
use super::route_hosts_tests::{authz, server};
use super::*;
use crate::mesh::l7::{self, ConnCtx, Decision, ReqView};
use crate::mesh::linkerd::conn;
use crate::mesh::testing;
use crate::mesh::wire::take_told;
use prost::Message;

pub(super) fn dst() -> SocketAddr {
    "10.0.0.5:80".parse().unwrap()
}

pub(super) fn peer() -> SocketAddr {
    "10.1.2.3:4000".parse().unwrap()
}

fn named(name: &str) -> Option<p::Metadata> {
    Some(p::Metadata {
        kind: Some(p::metadata::Kind::Default(name.into())),
    })
}

/// veil の知らない番号の枝を持つ oneof
pub(super) fn unknown() -> Vec<u8> {
    field(9, b"")
}

/// 名前 `name` のルート 1 つの、規則 1 つ（一致 1 つ）
#[derive(Clone)]
pub(super) struct Rule<M, F> {
    pub(super) name: &'static str,
    pub(super) m: M,
    pub(super) filters: Vec<F>,
}
pub(super) type Http = Rule<p::HttpRouteMatch, p::HttpFilter>;
pub(super) type Grpc = Rule<p::GrpcRouteMatch, p::GrpcFilter>;

pub(super) fn rule<M, F>(name: &'static str, m: M) -> Rule<M, F> {
    Rule {
        name,
        m,
        filters: Vec::new(),
    }
}

/// どこにも届かない行き先（ルートの選択だけを見る）
fn somewhere() -> Option<p::Distribution> {
    first(vec![backend(forward("192.0.2.9:80".parse().unwrap()), &[])])
}

pub(super) fn http_out(rules: &[Http]) -> p::outbound_protocol::Kind {
    let route = |r: &Http| p::OutboundHttpRoute {
        metadata: named(r.name),
        hosts: Vec::new(),
        rules: vec![p::OutboundHttpRule {
            matches: p::leaves(std::slice::from_ref(&r.m)),
            filters: p::leaves(&r.filters),
            backends: somewhere(),
            ..Default::default()
        }],
    };
    p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: rules.iter().map(route).collect(),
        failure_accrual: None,
    })
}

pub(super) fn grpc_out(rules: &[Grpc]) -> p::outbound_protocol::Kind {
    let route = |r: &Grpc| p::OutboundGrpcRoute {
        metadata: named(r.name),
        hosts: Vec::new(),
        rules: vec![p::OutboundGrpcRule {
            matches: p::leaves(std::slice::from_ref(&r.m)),
            filters: p::leaves(&r.filters),
            backends: somewhere(),
            ..Default::default()
        }],
    };
    p::outbound_protocol::Kind::Grpc(p::OutboundGrpc {
        routes: rules.iter().map(route).collect(),
        failure_accrual: None,
    })
}

/// 誰でも許す Server
fn open_server(kind: p::inbound_protocol::Kind) -> p::Server {
    p::Server {
        protocol: Some(p::InboundProtocol { kind: Some(kind) }),
        ..server(false, vec![], vec![authz(None)])
    }
}

pub(super) fn http_in(rules: &[Http]) -> p::Server {
    let route = |r: &Http| p::InboundHttpRoute {
        metadata: named(r.name),
        rules: vec![p::InboundHttpRule {
            matches: p::leaves(std::slice::from_ref(&r.m)),
            filters: p::leaves(&r.filters),
        }],
        ..Default::default()
    };
    open_server(p::inbound_protocol::Kind::Http1(p::InboundHttp {
        routes: rules.iter().map(route).collect(),
    }))
}

pub(super) fn grpc_in(rules: &[Grpc]) -> p::Server {
    let route = |r: &Grpc| p::InboundGrpcRoute {
        metadata: named(r.name),
        rules: vec![p::InboundGrpcRule {
            matches: p::leaves(std::slice::from_ref(&r.m)),
            filters: p::leaves(&r.filters),
        }],
        ..Default::default()
    };
    open_server(p::inbound_protocol::Kind::Grpc(p::InboundGrpc {
        routes: rules.iter().map(route).collect(),
    }))
}

/// ポリシーの接続の文脈と、閉じた物の文
pub(super) type Read = (Arc<ConnCtx>, Option<String>);

pub(super) fn read_in(srv: &p::Server) -> Read {
    let cfg = Config::for_test("deny");
    let (ic, notes) = collect_notes(|| translate_inbound(&cfg, 80, srv).unwrap());
    let c = conn::ctx(ic.hcm, Direction::Inbound, dst(), peer(), None);
    (c, notes.closed_summary())
}

pub(super) fn read_out(kind: p::outbound_protocol::Kind) -> Read {
    let (c, notes) = collect_notes(|| ctx(kind));
    (c, notes.closed_summary())
}

/// 両方の向き
fn http_both(rules: &[Http]) -> [Read; 2] {
    [read_out(http_out(rules)), read_in(&http_in(rules))]
}

fn grpc_both(rules: &[Grpc]) -> [Read; 2] {
    [read_out(grpc_out(rules)), read_in(&grpc_in(rules))]
}

/// 使ったルートの名前か、上流へ送らずに返す応答（ステータス, `grpc-status`, `location`）
pub(super) type Answer = Result<String, (u16, Option<u32>, Option<String>)>;

pub(super) fn answer(c: &ConnCtx, method: &str, path: &str, headers: &[(&str, &str)]) -> Answer {
    let headers: Vec<(Bytes, Bytes)> = headers
        .iter()
        .map(|(n, v)| {
            (
                Bytes::copy_from_slice(n.as_bytes()),
                Bytes::copy_from_slice(v.as_bytes()),
            )
        })
        .collect();
    let req = ReqView {
        method: method.as_bytes(),
        path: path.as_bytes(),
        authority: b"a.test",
        headers: &headers,
        scheme: b"http",
    };
    let got = l7::decide(c, &req, Default::default(), &mut l7::WasmRan::default());
    // 管理ポートの認可は、行き先でなく答えで断るルートを通さない
    if c.hcm.direction == Direction::Inbound {
        let passes = matches!(&got, Decision::Forward(_))
            || matches!(&got, Decision::Local(lr) if (300..400).contains(&lr.status));
        assert_eq!(l7::route_authorized(c, &req), passes, "{method} {path}");
    }
    match got {
        Decision::Forward(f) => Ok(f.route().name.clone()),
        Decision::Local(lr) => {
            let location = lr.headers.iter().find(|(n, _)| n == "location");
            let location = location.map(|(_, v)| String::from_utf8_lossy(v).into_owned());
            Err((lr.status, lr.grpc_status, location))
        }
    }
}

pub(super) const GRPC: (&str, &str) = ("content-type", "application/grpc");
pub(super) const CLOSED: Answer = Err((500, None, None));
pub(super) const GRPC_CLOSED: Answer = Err((500, Some(2), None));

pub(super) fn to(name: &str) -> Answer {
    Ok(name.into())
}

pub(super) fn path(kind: p::path_match::Kind) -> p::HttpRouteMatch {
    p::HttpRouteMatch {
        path: Some(p::PathMatch { kind: Some(kind) }),
        ..Default::default()
    }
}

pub(super) fn prefix(at: &str) -> p::HttpRouteMatch {
    path(p::path_match::Kind::Prefix(at.into()))
}

pub(super) fn header(name: &str) -> p::HeaderMatch {
    p::HeaderMatch {
        name: name.into(),
        value: Some(p::header_match::Value::Exact(b"1".to_vec())),
    }
}

pub(super) fn query(name: &str) -> p::QueryParamMatch {
    p::QueryParamMatch {
        name: name.into(),
        value: Some(p::query_param_match::Value::Exact("1".into())),
    }
}

/// 読めないヘッダの条件と、警告に出る文
fn unread_headers() -> Vec<(p::HeaderMatch, &'static str)> {
    let value = |v| p::HeaderMatch {
        name: "x-env".into(),
        value: Some(v),
    };
    let mut unknown_kind = field(1, b"x-env");
    unknown_kind.extend(unknown());
    vec![
        (
            p::HeaderMatch::decode(&unknown_kind[..]).unwrap(),
            "header match \"x-env\": its kind cannot be read",
        ),
        (
            value(p::header_match::Value::Regex("(".into())),
            "header match \"x-env\": ",
        ),
        (
            value(p::header_match::Value::Exact(vec![0xff])),
            "header match \"x-env\": its value is not UTF-8",
        ),
    ]
}

/// 読めないクエリの条件
fn unread_queries() -> Vec<(p::QueryParamMatch, &'static str)> {
    let mut unknown_kind = field(1, b"q");
    unknown_kind.extend(unknown());
    let regex = p::QueryParamMatch {
        name: "q".into(),
        value: Some(p::query_param_match::Value::Regex("(".into())),
    };
    vec![
        (
            p::QueryParamMatch::decode(&unknown_kind[..]).unwrap(),
            "query match \"q\": its kind cannot be read",
        ),
        (regex, "query match \"q\": "),
    ]
}

/// 読めないメソッドの条件
fn unread_methods() -> Vec<p::HttpMethod> {
    let registered = |n| p::HttpMethod {
        r#type: Some(p::http_method::Type::Registered(n)),
    };
    vec![
        p::HttpMethod::decode(&unknown()[..]).unwrap(),
        registered(9),
        registered(-1),
    ]
}

/// 読めない条件の規則に当たる要求は 500 で、弱い兄弟へ落ちない。強い兄弟と、同じ強さで先に在る兄弟へ行く要求は、今までどおり
#[test]
fn b1033_an_unreadable_condition_closes_its_rule_at_the_same_strength() {
    // 条件の数が 1 つの、読めない規則の相手（同じ強さ `eq`、強い `more`）を、条件の種類ごとに選ぶ
    let mut cases = Vec::new();
    for (h, said) in unread_headers() {
        cases.push((
            p::HttpRouteMatch {
                headers: vec![h],
                ..prefix("/a")
            },
            false,
            said,
        ));
    }
    for m in unread_methods() {
        cases.push((
            p::HttpRouteMatch {
                method: Some(m),
                ..prefix("/a")
            },
            false,
            "the method match cannot be read",
        ));
    }
    for (q, said) in unread_queries() {
        cases.push((
            p::HttpRouteMatch {
                query_params: vec![q],
                ..prefix("/a")
            },
            true,
            said,
        ));
    }
    for (bad, by_query, said) in cases {
        let (eq, more) = if by_query {
            // クエリ 1 つより、ヘッダ 1 つの方が強い
            (
                p::HttpRouteMatch {
                    query_params: vec![query("e")],
                    ..prefix("/a")
                },
                p::HttpRouteMatch {
                    headers: vec![header("x-more")],
                    ..prefix("/a")
                },
            )
        } else {
            (
                p::HttpRouteMatch {
                    headers: vec![header("x-eq")],
                    ..prefix("/a")
                },
                p::HttpRouteMatch {
                    headers: vec![header("x-more"), header("x-eq")],
                    ..prefix("/a")
                },
            )
        };
        let mut rules = vec![
            rule("weak", prefix("/a")),
            rule("eq", eq),
            rule("bad", bad),
            rule("more", more),
            rule("deep", prefix("/a/b")),
            rule("other", prefix("/z")),
        ];
        for eq_first in [true, false] {
            for (c, closed) in http_both(&rules) {
                let get = |path: &str, h: &[(&str, &str)]| answer(&c, "GET", path, h);
                assert_eq!(get("/a/x", &[]), CLOSED, "{said}");
                assert_eq!(get("/a/x", &[("x-env", "prod")]), CLOSED, "{said}");
                assert_eq!(get("/a/x?q=1", &[]), CLOSED, "{said}");
                let same = get("/a/x?e=1", &[("x-eq", "1")]);
                let want = if eq_first { to("eq") } else { CLOSED };
                assert_eq!(same, want, "{said}");
                let both = [("x-more", "1"), ("x-eq", "1")];
                assert_eq!(get("/a/x", &both), to("more"), "{said}");
                assert_eq!(get("/a/b/c", &[]), to("deep"), "{said}");
                assert_eq!(get("/z", &[]), to("other"), "{said}");
                // HTTP のルートへ来た gRPC の要求
                assert_eq!(answer(&c, "POST", "/a/x", &[GRPC]), GRPC_CLOSED, "{said}");
                let closed = closed.expect("noted");
                assert!(
                    closed.contains("route \"bad\": ") && closed.contains(said),
                    "{said}: {closed}"
                );
            }
            rules.swap(1, 2);
        }
    }
}

/// GRPCRoute のヘッダの条件も同じ
#[test]
fn b1033_an_unreadable_grpc_condition_closes_its_rule_at_the_same_strength() {
    let rpc = |service: &str, method: &str, headers: Vec<p::HeaderMatch>| p::GrpcRouteMatch {
        rpc: Some(p::GrpcRpcMatch {
            service: service.into(),
            method: method.into(),
        }),
        headers,
    };
    for (bad, said) in unread_headers() {
        let mut rules = vec![
            rule("weak", rpc("s", "", vec![])),
            rule("eq", rpc("s", "", vec![header("x-eq")])),
            rule("bad", rpc("s", "", vec![bad])),
            rule("more", rpc("s", "", vec![header("x-more"), header("x-eq")])),
            rule("exact", rpc("s", "Exact", vec![])),
            rule("other", rpc("z", "", vec![])),
        ];
        for eq_first in [true, false] {
            for (c, closed) in grpc_both(&rules) {
                let call = |path: &str, h: &[(&str, &str)]| {
                    answer(&c, "POST", path, &[&[GRPC], h].concat())
                };
                assert_eq!(call("/s/M", &[]), GRPC_CLOSED, "{said}");
                assert_eq!(call("/s/M", &[("x-env", "prod")]), GRPC_CLOSED, "{said}");
                let want = if eq_first { to("eq") } else { GRPC_CLOSED };
                assert_eq!(call("/s/M", &[("x-eq", "1")]), want, "{said}");
                let both = [("x-more", "1"), ("x-eq", "1")];
                assert_eq!(call("/s/M", &both), to("more"), "{said}");
                assert_eq!(call("/s/Exact", &[]), to("exact"), "{said}");
                assert_eq!(call("/z/M", &[]), to("other"), "{said}");
                let closed = closed.expect("noted");
                assert!(
                    closed.contains("route \"bad\": ") && closed.contains(said),
                    "{said}: {closed}"
                );
            }
            rules.swap(1, 2);
        }
    }
}

/// パスの種類の読めない規則が在れば、強さが決まらないので、ポリシー全体が読めない物になる
#[test]
fn b1033_an_unreadable_path_match_fails_the_policy() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let mut unread = prefix("/");
    unread.path = Some(p::PathMatch::decode(&unknown()[..]).unwrap());
    let regex = path(p::path_match::Kind::Regex("(".into()));
    for (bad, said) in [(unread, "path match cannot be read"), (regex, "")] {
        let rules = [rule("open", prefix("/")), rule("bad", bad)];
        let out = translate_outbound(&cfg, dst(), &policy(Some(http_out(&rules))));
        let inbound = translate_inbound(&cfg, 80, &http_in(&rules));
        for e in [out.err(), inbound.err()] {
            let e = e.expect("refused");
            assert!(e.contains("route \"bad\"") && e.contains(said), "{e}");
        }
    }
}

/// `path` の欄の無い一致・空の一致・空の `GrpcRpcMatch` は、正しい「条件なし」
#[test]
fn b1033_absent_conditions_still_match_everything() {
    let get = p::HttpMethod {
        r#type: Some(p::http_method::Type::Registered(0)),
    };
    for m in [
        p::HttpRouteMatch::default(),
        prefix("/"),
        p::HttpRouteMatch {
            method: Some(get),
            ..Default::default()
        },
    ] {
        for (c, closed) in http_both(&[rule("any", m)]) {
            assert_eq!(answer(&c, "GET", "/x?y", &[]), to("any"));
            assert_eq!(closed, None);
        }
    }
    for rpc in [None, Some(p::GrpcRpcMatch::default())] {
        let m = p::GrpcRouteMatch {
            rpc,
            headers: Vec::new(),
        };
        for (c, closed) in grpc_both(&[rule("any", m)]) {
            assert_eq!(answer(&c, "POST", "/s/M", &[GRPC]), to("any"));
            assert_eq!(closed, None);
        }
    }
}

/// 規則 `/f` だけにフィルタが在り、隣の `/n` には無い
fn filtered(filter: &[u8]) -> Vec<Http> {
    let mut f = rule("filtered", prefix("/f"));
    f.filters = vec![p::HttpFilter::decode(filter).unwrap()];
    vec![f, rule("next", prefix("/n"))]
}

/// 知らない種類のフィルタの在る規則は 500（inbound も）。隣の規則は動く
#[test]
fn b1033_an_unknown_filter_closes_its_rule_only() {
    for (c, closed) in http_both(&filtered(&unknown())) {
        assert_eq!(answer(&c, "GET", "/f", &[]), CLOSED);
        assert_eq!(answer(&c, "GET", "/n", &[]), to("next"));
        let closed = closed.expect("noted");
        assert!(closed.contains("route \"filtered\""), "{closed}");
    }
    let mut f = rule("filtered", p::GrpcRouteMatch::default());
    f.m.rpc = Some(p::GrpcRpcMatch {
        service: "f".into(),
        method: String::new(),
    });
    f.filters = vec![p::GrpcFilter::decode(&unknown()[..]).unwrap()];
    for (c, closed) in grpc_both(&[f, rule("next", Default::default())]) {
        assert_eq!(answer(&c, "POST", "/f/M", &[GRPC]), GRPC_CLOSED);
        assert_eq!(answer(&c, "POST", "/n/M", &[GRPC]), to("next"));
        assert!(closed.expect("noted").contains("route \"filtered\""));
    }
}

/// 失敗の注入は inbound でも効く（読めた設定なので、閉じた物には数えない）
#[test]
fn b1033_failure_injectors_apply_to_inbound_routes() {
    for (ratio, want) in [
        (None, Err((403, None, None))),
        (Some((1, 1)), Err((403, None, None))),
        (Some((0, 1)), to("filtered")),
    ] {
        let (c, closed) = read_in(&http_in(&filtered(&injector(403, ratio))));
        assert_eq!(answer(&c, "GET", "/f", &[]), want, "{ratio:?}");
        assert_eq!(answer(&c, "GET", "/n", &[]), to("next"));
        assert_eq!(closed, None);
    }
    let mut f = rule("filtered", p::GrpcRouteMatch::default());
    f.filters = vec![p::GrpcFilter::decode(&injector(7, None)[..]).unwrap()];
    let (c, closed) = read_in(&grpc_in(&[f]));
    let want = Err((403, Some(7), None));
    assert_eq!(answer(&c, "POST", "/s/M", &[GRPC]), want);
    assert_eq!(closed, None);
}

fn redirect(rd: p::RequestRedirect) -> Vec<Http> {
    filtered(&field(3, &rd.encode_to_vec()))
}

/// 読めない・範囲の外のリダイレクトの在る規則は 500。隣の規則は動く
#[test]
fn b1033_an_unreadable_redirect_closes_its_rule_only() {
    let base = || p::RequestRedirect {
        host: "b.test".into(),
        ..Default::default()
    };
    let scheme = |t| p::RequestRedirect {
        scheme: Some(p::Scheme { r#type: t }),
        ..base()
    };
    let port = |port| p::RequestRedirect { port, ..base() };
    let status = |status| p::RequestRedirect { status, ..base() };
    let registered = |n| Some(p::scheme::Type::Registered(n));
    let mut cases = vec![
        (scheme(None), "redirect.scheme"),
        (scheme(registered(2)), "redirect.scheme"),
        (scheme(registered(-1)), "redirect.scheme"),
        (
            scheme(Some(p::scheme::Type::Unregistered(String::new()))),
            "redirect.scheme",
        ),
        (
            p::RequestRedirect {
                path: Some(p::PathModifier::decode(&unknown()[..]).unwrap()),
                ..base()
            },
            "redirect.path",
        ),
    ];
    // 65,616 = 65,536 + 80、65,837 = 65,536 + 301
    cases.extend([65_536, 65_616, u32::MAX].map(|n| (port(n), "redirect.port")));
    cases.extend([1, 200, 299, 400, 503, 65_837].map(|n| (status(n), "redirect.status")));
    for (rd, said) in cases {
        for (c, closed) in http_both(&redirect(rd.clone())) {
            assert_eq!(answer(&c, "GET", "/f", &[]), CLOSED, "{rd:?}");
            assert_eq!(answer(&c, "GET", "/n", &[]), to("next"), "{rd:?}");
            let closed = closed.expect("noted");
            assert!(
                closed.contains("route \"filtered\"") && closed.contains(said),
                "{said}: {closed}"
            );
        }
    }
}

/// 欄の省略と、範囲の端の値は、今までどおり
#[test]
fn b1033_readable_redirects_keep_their_meaning() {
    use p::scheme::Type;
    let base = || p::RequestRedirect {
        host: "b.test".into(),
        ..Default::default()
    };
    let scheme = |t| p::RequestRedirect {
        scheme: Some(p::Scheme { r#type: Some(t) }),
        ..base()
    };
    for (rd, status, location) in [
        (base(), 301, "http://b.test/f/x"),
        (scheme(Type::Registered(0)), 301, "http://b.test/f/x"),
        (scheme(Type::Registered(1)), 301, "https://b.test/f/x"),
        (
            scheme(Type::Unregistered("https".into())),
            301,
            "https://b.test/f/x",
        ),
        (
            p::RequestRedirect {
                port: 65_535,
                status: 300,
                ..base()
            },
            300,
            "http://b.test:65535/f/x",
        ),
        (
            p::RequestRedirect {
                status: 399,
                path: Some(p::PathModifier {
                    replace: Some(p::path_modifier::Replace::Full("/new".into())),
                }),
                ..base()
            },
            399,
            "http://b.test/new",
        ),
    ] {
        for (c, closed) in http_both(&redirect(rd.clone())) {
            let want = Err((status, None, Some(location.to_string())));
            assert_eq!(answer(&c, "GET", "/f/x", &[]), want, "{rd:?}");
            assert_eq!(closed, None);
        }
    }
}

pub(super) const ID: &str = "web.default.serviceaccount.identity.linkerd.cluster.local";

/// 10.0.0.`n`:80 の端点
pub(super) fn peer_at(n: u8, tls_identity: Option<p::TlsIdentity>) -> p::WeightedAddr {
    p::WeightedAddr {
        addr: Some(p::TcpAddress {
            ip: Some(p::IpAddress::from_ip([10, 0, 0, n].into())),
            port: 80,
        }),
        weight: 1,
        tls_identity,
        protocol_hint: Some(p::ProtocolHint {
            protocol: None,
            opaque_transport: Some(p::OpaqueTransport { inbound_port: 4143 }),
        }),
        ..Default::default()
    }
}

pub(super) fn meshed() -> Option<p::TlsIdentity> {
    let id = p::DnsLikeIdentity { name: ID.into() };
    Some(p::TlsIdentity {
        strategy: Some(p::tls_identity::Strategy::DnsLikeIdentity(id)),
        server_name: None,
    })
}

/// クラスタの端点: アドレスと、mTLS か
pub(super) fn endpoints(slot: &ClusterSlot) -> Vec<(String, bool)> {
    let set = slot.endpoints.load();
    let mut v: Vec<_> = set
        .endpoints
        .iter()
        .map(|e| (e.addr.to_string(), e.tls.is_some()))
        .collect();
    v.sort();
    v
}

/// 読めない端点は使わない（平文・別のポートにならない）。残りへ寄り、全部なら端点なし。ID の無い端点は平文のまま
#[test]
fn b1033_an_unreadable_endpoint_is_not_used() {
    let at = |n: u8, tls| (format!("10.0.0.{n}:80"), tls);
    let mut unknown_id = peer_at(2, Some(p::TlsIdentity::decode(&unknown()[..]).unwrap()));
    let mut bad_port = peer_at(2, meshed());
    bad_port.addr.as_mut().unwrap().port = 65_536 + 80;
    let mut bad_transport = peer_at(2, meshed());
    let hint = bad_transport.protocol_hint.as_mut().unwrap();
    hint.opaque_transport = Some(p::OpaqueTransport {
        inbound_port: 65_536 + 4143,
    });
    let mut no_addr = peer_at(2, meshed());
    no_addr.addr = None;
    // 平文に化けると h2 で送る形
    unknown_id.protocol_hint.as_mut().unwrap().protocol =
        Some(p::protocol_hint::Protocol::H2(p::Empty {}));
    for (bad, said) in [
        (unknown_id, "the kind of the TLS identity cannot be read"),
        (bad_port, "the address or the port cannot be read"),
        (no_addr, "the address or the port cannot be read"),
        (bad_transport, "the port of the opaque transport"),
    ] {
        let slot = ClusterSlot::new("b1033");
        let mut current = Endpoints::new();
        let mut add = |addrs: Vec<p::WeightedAddr>| {
            let set = p::WeightedAddrSet {
                addrs: p::leaves(&addrs),
                metric_labels: HashMap::new(),
            };
            let update = Some(p::update::Update::Add(set));
            apply_update("b1033", &slot, &mut current, p::Update { update });
        };
        take_told();
        add(vec![bad.clone()]);
        assert!(endpoints(&slot).is_empty(), "{said}");
        assert!(resolved("b1033"), "requests do not wait");
        let told = take_told();
        assert!(told.iter().any(|l| l.contains(said)), "{told:?}");
        add(vec![peer_at(1, meshed()), bad.clone(), peer_at(3, None)]);
        assert_eq!(endpoints(&slot), [at(1, true), at(3, false)], "{said}");
        // 使えていた端点が読めなくなれば外れ、読めれば戻る
        add(vec![peer_at(2, meshed())]);
        let all = [at(1, true), at(2, true), at(3, false)];
        assert_eq!(endpoints(&slot), all, "{said}");
        if bad.addr == peer_at(2, None).addr {
            add(vec![bad]);
            assert_eq!(endpoints(&slot), [at(1, true), at(3, false)], "{said}");
        }
    }
    let port = |e: &p::WeightedAddr| endpoint(e, &HashMap::new()).unwrap().tagged_port;
    assert_eq!(port(&peer_at(1, meshed())), Some(4143));
    assert_eq!(port(&peer_at(1, None)), None);
}

/// TLS の設定を作れない相手は、平文にせず使わない
#[test]
fn b1033_an_identity_without_tls_settings_is_an_error() {
    let id = meshed().unwrap();
    let got = peer_tls(&id, |name, sni| {
        assert_eq!((name, sni), (ID, ID));
        None
    });
    assert_eq!(got.err(), Some("the TLS settings cannot be built"));
    assert!(peer_tls(&id, tls_for).is_ok());
}

/// 種類の読めない更新は、端点を変えずに警告する
#[test]
fn b1033_an_unknown_destination_update_is_told() {
    let slot = ClusterSlot::new("b1033-update");
    let mut current = Endpoints::new();
    let set = p::WeightedAddrSet {
        addrs: p::leaves(&[peer_at(1, None)]),
        metric_labels: HashMap::new(),
    };
    let add = p::Update {
        update: Some(p::update::Update::Add(set)),
    };
    apply_update("b1033-update", &slot, &mut current, add);
    take_told();
    let unread = p::Update::decode(&unknown()[..]).unwrap();
    apply_update("b1033-update", &slot, &mut current, unread);
    assert_eq!(endpoints(&slot), [("10.0.0.1:80".to_string(), false)]);
    let told = take_told();
    assert!(
        told.iter()
            .any(|l| l.contains("destination b1033-update: an update of an unknown kind")),
        "{told:?}"
    );
}

/// ポリシーが直に書く宛先（`forward`）の ID が読めなければ 503。平文では届かない。読める更新が届けば届く
#[test]
fn b1033_a_forward_backend_with_an_unreadable_identity_is_a_503() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let ctx_with = move |id: Option<p::TlsIdentity>| {
        let mut wa = plain_at(up);
        wa.tls_identity = id;
        let to = first(vec![backend(forward_to(&wa), &[])]);
        read_out(super::failure_tests::http(&[], to))
    };
    crate::runtime::block_on(async move {
        let get = async |c: &Arc<ConnCtx>| {
            let req: &'static [u8] = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
            testing::h1_exchange(c, &[req]).await[0].status
        };
        assert_eq!(get(&ctx_with(None).0).await, 200);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let (c, closed) = ctx_with(Some(p::TlsIdentity::default()));
        assert_eq!(get(&c).await, 503);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "sent in the clear");
        assert!(closed.expect("noted").contains("TLS identity"));
        assert_eq!(get(&ctx_with(None).0).await, 200);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    });
}

/// 読めるポリシーの後でも、読めない更新で閉じる。次の読める更新で開く
#[test]
fn b1033_an_unreadable_update_closes_until_a_readable_one() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let mut unread_path = prefix("/");
    unread_path.path = Some(p::PathMatch::decode(&unknown()[..]).unwrap());
    let regex = path(p::path_match::Kind::Regex("(".into()));
    let good = [rule("open", prefix("/"))];
    let mut outs = vec![policy(None)];
    let mut ins = vec![p::Server {
        protocol: None,
        ..http_in(&good)
    }];
    for m in [unread_path, regex] {
        let bad = [rule("open", prefix("/")), rule("bad", m)];
        outs.push(policy(Some(http_out(&bad))));
        ins.push(http_in(&bad));
    }
    // 種類の無い `HostMatch`
    let unread_host = Bytes::new();
    let mut out = p::OutboundHttp::default();
    out.routes.push(p::OutboundHttpRoute {
        hosts: vec![unread_host.clone()],
        ..Default::default()
    });
    outs.push(policy(Some(p::outbound_protocol::Kind::Http1(out))));
    let hosted = ("bad", vec![unread_host], vec![]);
    ins.push(server(true, vec![hosted], vec![authz(None)]));

    let t = OutTarget {
        cfg: ArcSwapOption::empty(),
    };
    for (i, bad) in outs.iter().enumerate() {
        apply_outbound(&cfg, dst(), &t, &policy(Some(http_out(&good))));
        let oc = t.cfg.load_full().unwrap();
        assert!(matches!(&*oc, OutCfg::Http { .. }), "{i}");
        take_told();
        apply_outbound(&cfg, dst(), &t, bad);
        let oc = t.cfg.load_full().unwrap();
        assert!(
            matches!(&*oc, OutCfg::Opaque(tp) if tp.clusters.is_empty()),
            "{i}"
        );
        // 種類の読めないプロトコルの警告は、前からの形のまま
        if i > 0 {
            let told = take_told();
            let line = "outbound policy for 10.0.0.5:80: ";
            let hit = |l: &String| l.contains(line) && l.contains("connections are refused until");
            assert!(told.iter().any(hit), "{i}: {told:?}");
        }
    }
    // L4 の接続だけの宛先も同じ
    let l4 = policy(Some(opaque(&[], somewhere())));
    apply_outbound(&cfg, dst(), &t, &l4);
    let clusters = || match &*t.cfg.load_full().unwrap() {
        OutCfg::Opaque(tp) => tp.clusters.len(),
        _ => panic!("not opaque"),
    };
    assert_eq!(clusters(), 1);
    apply_outbound(&cfg, dst(), &t, &outs[1]);
    assert_eq!(clusters(), 0);

    let t = InPort {
        cfg: ArcSwapOption::empty(),
    };
    let allowed = || conn::tcp_authorized(&t.cfg.load_full().unwrap(), dst(), peer(), None);
    for (i, bad) in ins.iter().enumerate() {
        apply_inbound(&cfg, 80, &t, &http_in(&good));
        assert!(allowed(), "{i}");
        assert_eq!(t.cfg.load_full().unwrap().proto, InProto::Http1);
        take_told();
        apply_inbound(&cfg, 80, &t, bad);
        assert!(!allowed(), "{i}");
        assert_eq!(t.cfg.load_full().unwrap().proto, InProto::Opaque);
        let told = take_told();
        let hit = |l: &String| l.contains("inbound policy for port 80: ");
        assert!(told.iter().any(hit), "{i}: {told:?}");
    }
    apply_inbound(&cfg, 80, &t, &http_in(&good));
    assert!(allowed());
}

/// 規則の無いルートだけのポートは、HTTPRoute でも GRPCRoute でも、どの要求にも当たらない（Server の認可だけで全部のパスを中継
/// しない）。ルートの無いポートは、Server の認可の既定のルート
#[test]
fn b1033_a_port_with_only_ruleless_routes_serves_nothing() {
    for grpc in [false, true] {
        let mut srv = server(grpc, vec![("r", vec![], vec![])], vec![authz(None)]);
        match srv.protocol.as_mut().unwrap().kind.as_mut().unwrap() {
            p::inbound_protocol::Kind::Http1(h) => h.routes[0].rules.clear(),
            p::inbound_protocol::Kind::Grpc(g) => g.routes[0].rules.clear(),
            k => panic!("{k:?}"),
        }
        let (c, _) = read_in(&srv);
        let got = answer(&c, "POST", "/s/M", &[]);
        assert_eq!(got, Err((404, None, None)), "grpc: {grpc}");
        let (c, _) = read_in(&server(grpc, vec![], vec![authz(None)]));
        assert_eq!(answer(&c, "POST", "/s/M", &[]), to("default"), "{grpc}");
    }
}

/// 書けない値のフィルタ（`Host` の書き換え）の在る規則は、その規則だけが 500。隣の規則と、Server の認可だけの接続は
/// 今のまま。更新で届いても同じ
#[test]
fn b1218_an_unwritable_filter_closes_only_its_rule() {
    let mut f = rule("hostset", prefix("/f"));
    f.filters = vec![p::HttpFilter {
        kind: Some(p::http_filter::Kind::RequestHeaderModifier(
            p::HeaderModifier {
                set: Some(p::Headers {
                    headers: vec![p::Header {
                        name: "Host".into(),
                        value: b"b.test".to_vec(),
                    }],
                }),
                ..Default::default()
            },
        )),
    }];
    let bad = [f, rule("next", prefix("/n"))];
    let check = |c: &ConnCtx| {
        assert_eq!(answer(c, "GET", "/f", &[]), CLOSED);
        assert_eq!(answer(c, "GET", "/n", &[]), to("next"));
    };
    for (c, closed) in http_both(&bad) {
        check(&c);
        let closed = closed.expect("noted");
        assert!(
            closed.contains("route \"hostset\": request_header_modifier.set")
                && closed.contains("this rule answers 500"),
            "{closed}"
        );
    }

    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let good = [rule("next", prefix("/n"))];
    let t = InPort {
        cfg: ArcSwapOption::empty(),
    };
    apply_inbound(&cfg, 80, &t, &http_in(&good));
    apply_inbound(&cfg, 80, &t, &http_in(&bad));
    let ic = t.cfg.load_full().unwrap();
    assert_eq!(ic.proto, InProto::Http1);
    assert!(conn::tcp_authorized(&ic, dst(), peer(), None));
    check(&conn::ctx(
        ic.hcm.clone(),
        Direction::Inbound,
        dst(),
        peer(),
        None,
    ));
    let t = OutTarget {
        cfg: ArcSwapOption::empty(),
    };
    apply_outbound(&cfg, dst(), &t, &policy(Some(http_out(&good))));
    apply_outbound(&cfg, dst(), &t, &policy(Some(http_out(&bad))));
    let oc = t.cfg.load_full().unwrap();
    let OutCfg::Http { hcm, .. } = &*oc else {
        panic!("the outbound policy is refused");
    };
    check(&conn::ctx(
        hcm.clone(),
        Direction::Outbound,
        dst(),
        peer(),
        None,
    ));
}

/// 名前が空のメソッド・ヘッダ・クエリの条件は読めない条件。その規則が 500 で答え、弱い兄弟へ落ちない
#[test]
fn b1033_an_empty_name_in_a_match_closes_its_rule() {
    let method = p::HttpRouteMatch {
        method: Some(p::HttpMethod {
            r#type: Some(p::http_method::Type::Unregistered(String::new())),
        }),
        ..prefix("/a")
    };
    let head = p::HttpRouteMatch {
        headers: vec![header("")],
        ..prefix("/a")
    };
    let q = p::HttpRouteMatch {
        query_params: vec![query("")],
        ..prefix("/a")
    };
    for (what, m) in [("method", method), ("header", head), ("query", q)] {
        for (c, closed) in http_both(&[rule("weak", prefix("/a")), rule("bad", m)]) {
            assert_eq!(answer(&c, "GET", "/a", &[]), CLOSED, "{what}");
            let closed = closed.expect("noted");
            assert!(closed.contains("this rule answers 500"), "{what}: {closed}");
        }
    }
    let head = p::GrpcRouteMatch {
        headers: vec![header("")],
        ..Default::default()
    };
    let weak = rule("weak", p::GrpcRouteMatch::default());
    for (c, closed) in grpc_both(&[weak, rule("bad", head)]) {
        assert_eq!(answer(&c, "POST", "/s/M", &[GRPC]), GRPC_CLOSED);
        assert!(closed.expect("noted").contains("its name is empty"));
    }
}

/// 変換が `Err` で返る時も、それまでに集めた閉じた物の文を出す
#[test]
fn b1033_closed_notes_are_told_when_the_policy_is_refused() {
    let closed_method = p::HttpRouteMatch {
        method: Some(p::HttpMethod { r#type: None }),
        ..prefix("/a")
    };
    let unread_path = p::HttpRouteMatch {
        path: Some(p::PathMatch { kind: None }),
        ..Default::default()
    };
    let rules = [rule("closed", closed_method), rule("refused", unread_path)];
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let both = |told: std::collections::BTreeSet<String>| {
        let noted = |l: &String| l.contains("route \"closed\": the method match cannot be read");
        let refused = |l: &String| l.contains("connections are refused until");
        assert!(
            told.iter().any(noted) && told.iter().any(refused),
            "{told:?}"
        );
    };
    let t = OutTarget {
        cfg: ArcSwapOption::empty(),
    };
    take_told();
    apply_outbound(&cfg, dst(), &t, &policy(Some(http_out(&rules))));
    both(take_told());
    let t = InPort {
        cfg: ArcSwapOption::empty(),
    };
    apply_inbound(&cfg, 80, &t, &http_in(&rules));
    both(take_told());
}

/// ルートが選んだクラスタの端点
fn picked(c: &ConnCtx, path: &str) -> Vec<(String, bool)> {
    let req = ReqView {
        method: b"GET",
        path: path.as_bytes(),
        authority: b"a.test",
        headers: &[],
        scheme: b"http",
    };
    match l7::decide(c, &req, Default::default(), &mut l7::WasmRan::default()) {
        Decision::Forward(f) => endpoints(&f.cluster),
        _ => panic!("not forwarded: {path}"),
    }
}

/// 同じアドレスの `forward` が 2 つ在っても、相手の ID ごとの端点を使う。順に依らず、ID の読めない方は 503、ID の在る方は
/// mTLS のままで、どちらも平文で届かない
#[test]
fn b1033_forward_backends_at_one_address_keep_their_own_identity() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let route = |at: &str, id: Option<p::TlsIdentity>| {
        let mut wa = plain_at(up);
        wa.tls_identity = id;
        let to = first(vec![backend(forward_to(&wa), &[])]);
        p::OutboundHttpRoute {
            metadata: named(at),
            hosts: Vec::new(),
            rules: vec![p::OutboundHttpRule {
                matches: p::leaves(&[prefix(at)]),
                backends: to,
                ..Default::default()
            }],
        }
    };
    // `/f` の相手の ID と、その端点（`None` = 使わない）
    let cases = [
        (Some(p::TlsIdentity::default()), None),
        (meshed(), Some(true)),
    ];
    for (id, mtls) in cases {
        for id_first in [true, false] {
            let mut routes = vec![route("/f", id.clone()), route("/n", None)];
            if !id_first {
                routes.reverse();
            }
            let (c, closed) = read_out(p::outbound_protocol::Kind::Http1(p::OutboundHttp {
                routes,
                failure_accrual: None,
            }));
            // 警告に出る名前は、相手の区別を含まない
            if mtls.is_none() {
                let said = format!("backend \"forward:{up}\" is not used");
                assert!(closed.expect("noted").contains(&said), "{said}");
            }
            let want: Vec<_> = mtls.map(|tls| (up.to_string(), tls)).into_iter().collect();
            assert_eq!(picked(&c, "/f"), want, "{mtls:?} {id_first}");
            assert_eq!(
                picked(&c, "/n"),
                [(up.to_string(), false)],
                "{mtls:?} {id_first}"
            );
            let hits = hits.clone();
            crate::runtime::block_on(async move {
                let get =
                    async |req: &'static [u8]| testing::h1_exchange(&c, &[req]).await[0].status;
                let before = hits.load(Ordering::SeqCst);
                let status = get(b"GET /f HTTP/1.1\r\nhost: svc\r\n\r\n").await;
                if mtls.is_none() {
                    assert_eq!(status, 503, "{id_first}");
                    assert_eq!(hits.load(Ordering::SeqCst), before, "sent in the clear");
                } else {
                    // 上流は平文だけなので、mTLS の接続は成り立たない
                    assert_ne!(status, 200, "sent in the clear: {id_first}");
                }
                assert_eq!(get(b"GET /n HTTP/1.1\r\nhost: svc\r\n\r\n").await, 200);
            });
        }
    }
}
