//! F-431: 制御プレーンの応答の、veil の型に無い番号。絞る型（認可・一致の条件・フィルタ・端点の相手）では、その葉だけを
//! 閉じる。入れ物の型では、警告だけで動きは変わらない。B-1164・B-1331: ポートの種類・宛先のアドレスと合わない接続。

// 理由付き allow: 試験は控えを同期 I/O で読み、試験の上流は別のスレッドの同期のソケット（データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::authz_tests::{http, read, tcp, PEERS, WEB};
use super::failure_tests::{
    backend, exchange, field, first, forward, injector, no_runtime, policy, raw, sni_match,
    upstream,
};
use super::route_hosts_tests::{authz, server};
use super::rules_tests::{
    answer, dst, endpoints, grpc_in, grpc_out, header, http_in, http_out, meshed, peer_at, prefix,
    query, read_in, read_out, rule, to, Grpc, Http, Read, CLOSED, GRPC, GRPC_CLOSED,
};
use super::*;
use crate::mesh::detect::tests::client_hello;
use crate::mesh::linkerd::conn;
use crate::mesh::wire::{assert_matches_prost, take_told, Kind, Level, Spec};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// 番号の一覧
// ---------------------------------------------------------------------------

struct Api {
    spec: &'static Spec,
    tags: &'static [u32],
    /// 表が prost と同じか（合わなければ panic）
    check: fn(),
}

macro_rules! api {
    ($($t:ident: $($n:literal)*;)*) => {
        vec![$(Api {
            spec: p::$t::spec(),
            tags: &[$($n),*],
            check: || assert_matches_prost::<p::$t>(40),
        }),*]
    };
}

/// linkerd2-proxy-api 0.20.0 の proto の、受けるメッセージの番号の全部（`reserved` を除く。1 つの型で受ける 2 つ以上の
/// メッセージは、合わせた物）。上流の版を上げる時は、新しい proto からここを書き直す
fn api() -> Vec<Api> {
    api! {
        // identity
        CertifyResponse: 1 2 3;
        Timestamp: 1 2;
        // net・meta
        IpAddress: 1 2;
        IPv6: 1 2;
        IpNetwork: 1 2;
        TcpAddress: 1 2;
        Metadata: 1 2;
        Resource: 1 2 3 4 5 6;
        // destination
        Update: 1 2 3;
        AddrSet: 1;
        WeightedAddrSet: 1 2;
        WeightedAddr: 1 3 4 5 6 7 8 9;
        TlsIdentity: 1 3 4;
        DnsLikeIdentity: 1;
        UriLikeIdentity: 1;
        NoEndpoints: 1;
        ProtocolHint: 1 2 3;
        OpaqueTransport: 1;
        // http_types・http_route・grpc_route（`tls_route.SniMatch` は `HostMatch` と同じ形）
        HttpMethod: 1 2;
        Scheme: 1 2;
        Headers: 1;
        Header: 1 2;
        HostMatch: 1 2;
        Suffix: 1;
        HttpRouteMatch: 1 2 3 4;
        PathMatch: 1 2 3;
        HeaderMatch: 1 2 3;
        QueryParamMatch: 1 2 3;
        HeaderModifier: 1 2 3;
        RequestRedirect: 1 2 3 4 5;
        PathModifier: 1 2;
        HttpFailureInjector: 1 2 3;
        Ratio: 1 2;
        Timeouts: 1 2 3;
        GrpcRouteMatch: 1 2;
        GrpcRpcMatch: 1 2;
        GrpcFailureInjector: 1 2 3;
        // inbound
        Server: 1 2 3 4;
        InboundProtocol: 1 2 3 4 5 6;
        InboundDetect: 1 3 4;
        InboundHttp: 2 3;
        InboundGrpc: 2;
        Authz: 1 2 3 4;
        Network: 1 2;
        Authn: 1 2;
        PermitUnauthenticated:;
        PermitMeshTls: 1 2;
        PermitClientIdentities: 1 2;
        Identity: 1;
        IdentitySuffix: 1;
        InboundHttpRoute: 1 2 3 4;
        InboundHttpRule: 1 2;
        InboundGrpcRoute: 1 2 3 4;
        InboundGrpcRule: 1 2;
        InboundHttpFilter: 1 2 3;
        // outbound の HTTPRoute のフィルタ（4 = `response_header_modifier`）。gRPC は inbound と outbound が同じ番号
        HttpFilter: 1 2 3 4;
        GrpcFilter: 1 2;
        // outbound
        OutboundPolicy: 1 2;
        OutboundProtocol: 1 2 3 4 5 6;
        OutboundDetect: 1 2 3 4;
        OutboundOpaque: 1;
        OutboundTls: 1;
        OutboundHttp: 1 2;
        OutboundGrpc: 1 2;
        OutboundHttpRoute: 1 2 3;
        OutboundHttpRule: 1 2 3 4 5 6 7;
        OutboundGrpcRoute: 1 2 3;
        OutboundGrpcRule: 1 2 3 4 5 6 7;
        OpaqueRoute: 1 3;
        OpaqueRule: 1 2;
        OpaqueFilter: 1 2;
        Invalid: 1;
        TlsRoute: 1 2 3;
        Distribution: 1 2 3;
        FirstAvailable: 1;
        RandomAvailable: 1;
        RouteBackend: 1 3 4;
        WeightedRouteBackend: 1 2;
        Backend: 1 2 3 4;
        BalanceP2c: 1 2 3;
        EndpointDiscovery: 1;
        DestinationGet: 1;
        HttpRetry: 1 2 3 4 5;
        HttpRetryConditions: 1;
        StatusRange: 1 2;
        GrpcRetry: 1 2 3 4 5;
        GrpcRetryConditions: 1 4 8 13 14;
        FailureAccrual: 1 2 3;
        ConsecutiveFailures: 1 2;
        UnifiedAccrual: 1 2 3 4 5;
        ExponentialBackoff: 1 2 3 4;
        // google.protobuf
        Empty:;
        Duration: 1 2;
    }
}

fn fields_of(s: &'static Spec) -> impl Iterator<Item = &'static crate::mesh::wire::Field> {
    s.fields.iter().chain(s.oneofs.iter().copied().flatten())
}

/// proto に在る番号は、型の欄か宣言のどちらかに在る。proto に無い番号の欄・宣言は無い
#[test]
fn f431_u5_every_api_number_is_read_or_declared() {
    let mut wrong = Vec::new();
    for a in api() {
        (a.check)();
        let known: BTreeSet<u32> = fields_of(a.spec)
            .map(|f| f.tag)
            .chain(a.spec.rules.iter().map(|r| r.tag))
            .collect();
        let api: BTreeSet<u32> = a.tags.iter().copied().collect();
        for tag in known.symmetric_difference(&api) {
            wrong.push(format!("{}.{tag}", a.spec.name));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// 応答の型（と、変換が読む葉の型）から辿れる型は、全部が一覧に在る。絞る型の一覧も固定する
#[test]
fn f431_u5_every_received_type_is_listed() {
    let listed: BTreeMap<&str, &Spec> = api().iter().map(|a| (a.spec.name, a.spec)).collect();
    // 葉はバイト列なので、根として並べる
    let mut todo = vec![
        p::Server::spec(),
        p::OutboundPolicy::spec(),
        p::Update::spec(),
        p::CertifyResponse::spec(),
        p::IpAddress::spec(),
        p::Authz::spec(),
        p::HostMatch::spec(),
        p::HttpRouteMatch::spec(),
        p::GrpcRouteMatch::spec(),
        p::InboundHttpFilter::spec(),
        p::HttpFilter::spec(),
        p::GrpcFilter::spec(),
        p::OpaqueFilter::spec(),
        p::WeightedAddr::spec(),
    ];
    let mut seen = BTreeSet::new();
    while let Some(s) = todo.pop() {
        if !seen.insert(s.name) {
            continue;
        }
        for f in fields_of(s) {
            if let Kind::Message(next) | Kind::Map(Some(next)) = &f.kind {
                todo.push(next());
            }
        }
    }
    assert_eq!(seen, listed.keys().copied().collect());

    let refused: Vec<&str> = listed
        .values()
        .filter(|s| s.level == Level::Refuse)
        .map(|s| s.name)
        .collect();
    assert_eq!(
        refused,
        [
            "Authn",
            "Authz",
            "DnsLikeIdentity",
            "Duration",
            "GrpcFailureInjector",
            "GrpcFilter",
            "GrpcRouteMatch",
            "GrpcRpcMatch",
            "Header",
            "HeaderMatch",
            "HeaderModifier",
            "Headers",
            "HostMatch",
            "HttpFailureInjector",
            "HttpFilter",
            "HttpMethod",
            "HttpRouteMatch",
            "IPv6",
            "Identity",
            "IdentitySuffix",
            "InboundHttpFilter",
            "Invalid",
            "IpAddress",
            "IpNetwork",
            "Network",
            "OpaqueFilter",
            "PathMatch",
            "PathModifier",
            "PermitClientIdentities",
            "PermitMeshTls",
            "PermitUnauthenticated",
            "QueryParamMatch",
            "Ratio",
            "RequestRedirect",
            "Scheme",
            "Suffix",
            "UriLikeIdentity",
        ]
    );
}

// ---------------------------------------------------------------------------
// 絞る型
// ---------------------------------------------------------------------------

/// どの型の proto にも無い番号 15 の欄を足したメッセージ
fn grown(mut leaf: Vec<u8>) -> Vec<u8> {
    leaf.extend(field(15, b"x"));
    leaf
}

/// [`grown`] の代わりに渡す、何もしない物
fn same(leaf: Vec<u8>) -> Vec<u8> {
    leaf
}

/// `0.0.0.0/0` の `IPNetwork`
fn any_net() -> Vec<u8> {
    field(1, &any_ip())
}

fn any_ip() -> Vec<u8> {
    p::IpAddress::from_ip([0, 0, 0, 0].into()).encode_to_vec()
}

/// 認可 `named`（網 1 つ・認証の条件）のバイト列
fn authorization(network: &[u8], authn: &[u8]) -> Vec<u8> {
    let metadata = field(1, b"named");
    [field(1, network), field(2, authn), field(4, &metadata)].concat()
}

/// 認可 `authzs` の在る Server（`route` が在れば、gRPC か HTTP のルートの認可にする）
fn guarded(route: Option<bool>, authzs: &[Vec<u8>]) -> p::Server {
    use p::inbound_protocol::Kind as K;
    let routes = route.iter().map(|_| ("r", vec![], vec![])).collect();
    let mut srv = server(route == Some(true), routes, vec![]);
    let at = match srv.protocol.as_mut().unwrap().kind.as_mut().unwrap() {
        _ if route.is_none() => &mut srv.authorizations,
        K::Http1(h) => &mut h.routes[0].authorizations,
        K::Grpc(g) => &mut g.routes[0].authorizations,
        k => panic!("{k:?}"),
    };
    *at = raw(authzs);
    srv
}

/// IPv4 の相手（ID の無い・在る）が、L4 と HTTP で許されるか。どちらも同じはず
fn allowed(route: Option<bool>, authzs: &[Vec<u8>]) -> [bool; 2] {
    let (ic, _) = read(&guarded(route, authzs));
    [None, Some(WEB)].map(|id| {
        let l7 = http(&ic, "a.test", "/s/M", "10.1.2.3", id);
        if route.is_none() {
            assert_eq!(tcp(&ic, "10.1.2.3", id), l7);
        }
        l7
    })
}

/// 知らない番号の在る認可（どの段でも）は、どの相手にも一致しない。隣の認可は動く
#[test]
fn f431_u5_an_unknown_number_closes_its_authorization_only() {
    let net = field(1, &any_net());
    let anyone = field(1, b"");
    let web = field(1, WEB.as_bytes());
    let ids = |list: &[u8]| field(2, &field(2, list));
    let excluded = p::IpNetwork {
        ip: Some(p::IpAddress::from_ip([192, 0, 2, 0].into())),
        prefix_len: 24,
    };
    let except = |e: &[u8]| [field(1, &any_net()), field(2, e)].concat();
    // 接尾辞の無い `suffixes` は、ID の在る相手の全部
    let suffix = Vec::new();
    // 知らない番号の無い物は、許す（上の作り方が正しい事を見る）
    for (a, want) in [
        (authorization(&net, &anyone), [true, true]),
        (
            authorization(&except(&excluded.encode_to_vec()), &anyone),
            [true, true],
        ),
        (
            authorization(&net, &field(2, &field(1, b""))),
            [false, true],
        ),
        (authorization(&net, &ids(&field(1, &web))), [false, true]),
        (authorization(&net, &ids(&field(2, &suffix))), [false, true]),
    ] {
        for route in [None, Some(false), Some(true)] {
            assert_eq!(allowed(route, std::slice::from_ref(&a)), want, "{route:?}");
        }
    }
    let cases = [
        (grown(authorization(&net, &anyone)), "Authz.15"),
        (authorization(&grown(net.clone()), &anyone), "Network.15"),
        (
            authorization(&field(1, &grown(any_net())), &anyone),
            "IpNetwork.15",
        ),
        (
            authorization(&field(1, &field(1, &grown(any_ip()))), &anyone),
            "IpAddress.15",
        ),
        (
            authorization(&except(&grown(excluded.encode_to_vec())), &anyone),
            "IpNetwork.15",
        ),
        (authorization(&net, &grown(anyone.clone())), "Authn.15"),
        (
            authorization(&net, &field(1, &grown(vec![]))),
            "PermitUnauthenticated.15",
        ),
        (
            authorization(&net, &field(2, &grown(field(1, b"")))),
            "PermitMeshTls.15",
        ),
        (
            authorization(&net, &field(2, &field(1, &grown(vec![])))),
            "PermitUnauthenticated.15",
        ),
        (
            authorization(&net, &ids(&grown(field(1, &web)))),
            "PermitClientIdentities.15",
        ),
        (
            authorization(&net, &ids(&field(1, &grown(web.clone())))),
            "Identity.15",
        ),
        (
            authorization(&net, &ids(&field(2, &grown(suffix)))),
            "IdentitySuffix.15",
        ),
        // 解けないバイト列
        (vec![0x0a, 0x05], "cannot decode Authz"),
    ];
    for (bad, said) in &cases {
        for route in [None, Some(false), Some(true)] {
            assert_eq!(
                allowed(route, std::slice::from_ref(bad)),
                [false; 2],
                "{said}"
            );
            let next = authz(Some(WEB)).encode_to_vec();
            let both = [bad.clone(), next];
            assert_eq!(allowed(route, &both), [false, true], "{said}");
        }
    }
    for (bad, said) in cases {
        let (_, closed) = read(&guarded(None, &[bad]));
        let closed = closed.expect("noted");
        let who = if said.starts_with("cannot") {
            "authorization \"authz-0\""
        } else {
            "authorization \"named\""
        };
        assert!(closed.contains(who) && closed.contains(said), "{closed}");
    }
}

/// 1 つの認可の中では、知らない番号の在る網・ID だけが外れる
#[test]
fn f431_u5_an_unknown_number_drops_one_network_or_identity() {
    let ids = |list: Vec<u8>| field(2, &field(2, &list));
    let anyone = field(1, b"");
    let ten = p::Network {
        net: Some(p::IpNetwork {
            ip: Some(p::IpAddress::from_ip([10, 0, 0, 0].into())),
            prefix_len: 8,
        }),
        except: Vec::new(),
    };
    let nets = [
        field(1, &grown(field(1, &any_net()))),
        field(1, &ten.encode_to_vec()),
        field(2, &anyone),
    ]
    .concat();
    let (ic, _) = read(&guarded(None, &[nets]));
    assert!(tcp(&ic, "10.1.2.3", None) && !tcp(&ic, "192.0.2.1", None));

    let (web, other) = (field(1, WEB.as_bytes()), field(1, b"other"));
    let list = [field(1, &grown(web)), field(1, &other)].concat();
    let one = authorization(&field(1, &any_net()), &ids(list));
    let (ic, closed) = read(&guarded(None, &[one]));
    let by = |id| tcp(&ic, "10.1.2.3", id);
    assert_eq!(
        [by(None), by(Some(WEB)), by(Some("other"))],
        [false, false, true]
    );
    let closed = closed.expect("noted");
    assert!(
        closed.contains("identities[0]: unsupported fields: Identity.15"),
        "{closed}"
    );
}

/// 断る欄が多すぎて、どこの物か全部は分からない認可は、全体を閉じる
#[test]
fn f431_u5_too_many_unknown_numbers_close_the_whole_authorization() {
    let net = field(1, &any_net());
    let mut a = field(1, &grown(net.clone())).repeat(crate::mesh::wire::MAX_FOUND + 1);
    a.extend(authorization(&net, &field(1, b"")));
    assert_eq!(allowed(None, &[a]), [false; 2]);
}

/// 規則 3 つ（`weak` と `bad` は `/a`、`next` は `/n`）のうち、`bad` の一致の条件とフィルタを入れ替えた、両方の向き
fn http_both(condition: &[u8], filters: &[Vec<u8>]) -> [Read; 2] {
    let matches = &[condition.to_vec()];
    let rules: [Http; 3] = [
        rule("weak", prefix("/a")),
        rule("bad", prefix("/a")),
        rule("next", prefix("/n")),
    ];
    let p::outbound_protocol::Kind::Http1(mut out) = http_out(&rules) else {
        unreachable!()
    };
    out.routes[1].rules[0].matches = raw(matches);
    out.routes[1].rules[0].filters = raw(filters);
    let mut srv = http_in(&rules);
    let Some(p::inbound_protocol::Kind::Http1(h)) = &mut srv.protocol.as_mut().unwrap().kind else {
        unreachable!()
    };
    h.routes[1].rules[0].matches = raw(matches);
    h.routes[1].rules[0].filters = raw(filters);
    [
        read_out(p::outbound_protocol::Kind::Http1(out)),
        read_in(&srv),
    ]
}

fn grpc_both(condition: &[u8], filters: &[Vec<u8>]) -> [Read; 2] {
    let matches = &[condition.to_vec()];
    let rules: [Grpc; 2] = [
        rule("weak", Default::default()),
        rule("bad", Default::default()),
    ];
    let p::outbound_protocol::Kind::Grpc(mut out) = grpc_out(&rules) else {
        unreachable!()
    };
    out.routes[1].rules[0].matches = raw(matches);
    out.routes[1].rules[0].filters = raw(filters);
    let mut srv = grpc_in(&rules);
    let Some(p::inbound_protocol::Kind::Grpc(g)) = &mut srv.protocol.as_mut().unwrap().kind else {
        unreachable!()
    };
    g.routes[1].rules[0].matches = raw(matches);
    g.routes[1].rules[0].filters = raw(filters);
    [
        read_out(p::outbound_protocol::Kind::Grpc(out)),
        read_in(&srv),
    ]
}

fn noted(closed: Option<String>, said: &str) {
    let closed = closed.expect("noted");
    assert!(
        closed.contains("route \"bad\": ") && closed.contains(said),
        "{said}: {closed}"
    );
}

/// サービス `f` の `GrpcRpcMatch`
fn service_f() -> Vec<u8> {
    field(1, b"f")
}

/// 知らない番号の在る条件は、消えずに、その規則を 500 にする（弱い兄弟へ落ちない）。隣の規則は動く
#[test]
fn f431_u5_an_unknown_number_in_a_condition_closes_its_rule_only() {
    let with = |rest: Vec<u8>| [prefix("/a").encode_to_vec(), rest].concat();
    let get = p::HttpMethod {
        r#type: Some(p::http_method::Type::Registered(0)),
    };
    let (h, q) = (header("x").encode_to_vec(), query("q").encode_to_vec());
    for (m, said) in [
        (with(field(2, &grown(h.clone()))), "HeaderMatch.15"),
        (with(field(3, &grown(q))), "QueryParamMatch.15"),
        (with(field(4, &grown(get.encode_to_vec()))), "HttpMethod.15"),
        (grown(prefix("/a").encode_to_vec()), "HttpRouteMatch.15"),
    ] {
        for (c, closed) in http_both(&m, &[]) {
            for headers in [&[][..], &[("x", "1")]] {
                assert_eq!(answer(&c, "GET", "/a?q=1", headers), CLOSED, "{said}");
            }
            assert_eq!(answer(&c, "GET", "/n", &[]), to("next"), "{said}");
            noted(closed, said);
        }
    }
    let rpc = field(1, &service_f());
    for (m, said) in [
        (
            [rpc.clone(), field(2, &grown(h))].concat(),
            "HeaderMatch.15",
        ),
        (grown(rpc), "GrpcRouteMatch.15"),
    ] {
        for (c, closed) in grpc_both(&m, &[]) {
            assert_eq!(answer(&c, "POST", "/f/M", &[GRPC]), GRPC_CLOSED, "{said}");
            assert_eq!(answer(&c, "POST", "/n/M", &[GRPC]), to("weak"), "{said}");
            noted(closed, said);
        }
    }
}

/// パス・ホスト名の条件の中の知らない番号と、解けない条件は、強さが決まらないので、ポリシー全体が読めない物になる
#[test]
fn f431_u5_an_unknown_number_in_a_path_or_host_fails_the_policy() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let path = |p: Vec<u8>| Some(field(1, &p));
    let suffix = field(2, &grown(field(1, b"test")));
    // （一致の条件, ホスト名の条件, 文, gRPC）
    let cases = [
        (path(grown(field(2, b"/a"))), None, "PathMatch.15", false),
        (path(grown(service_f())), None, "GrpcRpcMatch.15", true),
        (Some(vec![0x0a, 0x05]), None, "cannot decode", false),
        (Some(vec![0x0a, 0x05]), None, "cannot decode", true),
        (
            None,
            Some(grown(sni_match("a.test"))),
            "HostMatch.15",
            false,
        ),
        (None, Some(grown(sni_match("a.test"))), "HostMatch.15", true),
        (None, Some(suffix), "Suffix.15", false),
        (None, Some(vec![0x0a, 0x05]), "cannot decode", false),
    ];
    for (m, host, said, grpc) in cases {
        use p::inbound_protocol::Kind as In;
        use p::outbound_protocol::Kind as Out;
        let (matches, hosts) = (
            raw(&m.into_iter().collect::<Vec<_>>()),
            raw(&host.into_iter().collect::<Vec<_>>()),
        );
        let (mut out, mut srv) = if grpc {
            let r: [Grpc; 1] = [rule("bad", Default::default())];
            (grpc_out(&r), grpc_in(&r))
        } else {
            let r: [Http; 1] = [rule("bad", prefix("/"))];
            (http_out(&r), http_in(&r))
        };
        match &mut out {
            Out::Http1(h) => {
                h.routes[0].hosts = hosts.clone();
                h.routes[0].rules[0].matches = matches.clone();
            }
            Out::Grpc(g) => {
                g.routes[0].hosts = hosts.clone();
                g.routes[0].rules[0].matches = matches.clone();
            }
            k => panic!("{k:?}"),
        }
        match srv.protocol.as_mut().unwrap().kind.as_mut().unwrap() {
            In::Http1(h) => {
                h.routes[0].hosts = hosts;
                h.routes[0].rules[0].matches = matches;
            }
            In::Grpc(g) => {
                g.routes[0].hosts = hosts;
                g.routes[0].rules[0].matches = matches;
            }
            k => panic!("{k:?}"),
        }
        let out = translate_outbound(&cfg, dst(), &policy(Some(out))).err();
        let inbound = translate_inbound(&cfg, 80, &srv).err();
        for e in [out, inbound] {
            let e = e.expect("refused");
            assert!(e.contains("route \"bad\"") && e.contains(said), "{e}");
        }
    }
}

/// SNI の条件の中の知らない番号は、その宛先の TLS の接続を全部断る（ほかのルートへ行かせない）
#[test]
fn f431_u5_an_unknown_number_in_an_sni_match_refuses_the_connections() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let to_dst = || p::OpaqueRule {
        backends: first(vec![backend(forward(dst()), &[])]),
        filters: Vec::new(),
    };
    let routes = |sni: Vec<u8>| {
        let route = |snis: &[Vec<u8>]| p::TlsRoute {
            metadata: None,
            snis: raw(snis),
            rules: vec![to_dst()],
        };
        let routes = vec![route(&[sni]), route(&[])];
        let pol = policy(Some(p::outbound_protocol::Kind::Tls(p::OutboundTls {
            routes,
        })));
        let (oc, notes) = collect_notes(|| translate_outbound(&cfg, dst(), &pol).unwrap());
        let OutCfg::Tls(t) = oc else {
            panic!("not TLS");
        };
        (t, notes.closed_summary())
    };
    let (t, closed) = routes(sni_match("a.test"));
    assert!(t.find("a.test").is_some() && t.find("b.test").is_some());
    assert_eq!(closed, None);
    let (t, closed) = routes(grown(sni_match("a.test")));
    assert!(t.find("a.test").is_none() && t.find("b.test").is_none());
    let closed = closed.expect("noted");
    assert!(closed.contains("HostMatch.15"), "{closed}");
}

/// 種類は読めるが、中に知らない番号の在るフィルタ（HTTP）と、警告の文
fn http_filters() -> Vec<(Vec<u8>, &'static str)> {
    // いつも通す（割合が 0/1 の）失敗の注入
    let never = p::Ratio {
        numerator: 0,
        denominator: 1,
    };
    let failure = |ratio: &[u8]| {
        let status = p::HttpFailureInjector {
            status: 403,
            ratio: None,
        };
        [status.encode_to_vec(), field(3, ratio)].concat()
    };
    let head = [field(1, b"x-a"), field(2, b"1")].concat();
    vec![
        (grown(injector(403, Some((0, 1)))), "HttpFilter.15"),
        (
            field(1, &grown(failure(&never.encode_to_vec()))),
            "HttpFailureInjector.15",
        ),
        (
            field(1, &failure(&grown(never.encode_to_vec()))),
            "Ratio.15",
        ),
        (field(2, &grown(vec![])), "HeaderModifier.15"),
        (field(2, &field(1, &grown(vec![]))), "Headers.15"),
        (field(2, &field(2, &field(1, &grown(head)))), "Header.15"),
        (field(3, &grown(vec![])), "RequestRedirect.15"),
        (field(3, &field(1, &grown(field(2, b"https")))), "Scheme.15"),
        (
            field(3, &field(3, &grown(field(1, b"/x")))),
            "PathModifier.15",
        ),
        // 型の名前は向きで違う（inbound は `InboundHttpFilter`）
        (
            vec![0x0a, 0x05],
            "HttpFilter: failed to decode Protobuf message",
        ),
    ]
}

/// 知らない番号の在るフィルタは、その規則を 500 にする。backendRef の段なら、その宛先の分だけを失敗にする
#[test]
fn f431_u5_an_unknown_number_in_a_filter_closes_its_rule_only() {
    let m = prefix("/a").encode_to_vec();
    let q = [m.clone(), field(4, &field(2, b"GET"))].concat();
    // 知らない番号の無い物は、そのまま通す
    for (c, closed) in http_both(&q, &[injector(403, Some((0, 1)))]) {
        assert_eq!(answer(&c, "GET", "/a", &[]), to("bad"));
        assert_eq!(closed, None);
    }
    for (f, said) in http_filters() {
        for (c, closed) in http_both(&q, std::slice::from_ref(&f)) {
            assert_eq!(answer(&c, "GET", "/a", &[]), CLOSED, "{said}");
            assert_eq!(answer(&c, "GET", "/n", &[]), to("next"), "{said}");
            noted(closed, said);
        }
        let to = first(vec![backend(forward(dst()), &[f])]);
        let (c, closed) = read_out(super::failure_tests::http(&[], to));
        assert_eq!(answer(&c, "GET", "/a", &[]), CLOSED, "{said}");
        let closed = closed.expect("noted");
        assert!(
            closed.contains("the share of this backend fails") && closed.contains(said),
            "{closed}"
        );
    }
    // 番号 4（`response_header_modifier`）は outbound にだけ在る。inbound では、中身に依らず種類が読めない
    // F-431
    let f = field(4, &grown(vec![]));
    let [out, inb] = http_both(&q, std::slice::from_ref(&f));
    for ((c, closed), said) in [
        (out, "HeaderModifier.15"),
        (inb, "the kind of filters[0] cannot be read"),
    ] {
        assert_eq!(answer(&c, "GET", "/a", &[]), CLOSED, "{said}");
        assert_eq!(answer(&c, "GET", "/n", &[]), to("next"), "{said}");
        noted(closed, said);
    }
    let to_backend = first(vec![backend(forward(dst()), &[f])]);
    let (c, closed) = read_out(super::failure_tests::http(&[], to_backend));
    assert_eq!(answer(&c, "GET", "/a", &[]), CLOSED);
    let closed = closed.expect("noted");
    assert!(
        closed.contains("the share of this backend fails") && closed.contains("HeaderModifier.15"),
        "{closed}"
    );
    let m = field(1, &service_f());
    let never = injector(7, Some((0, 1)));
    for (f, said) in [
        (grown(never), "GrpcFilter.15"),
        (field(1, &grown(vec![])), "GrpcFailureInjector.15"),
        (field(2, &grown(vec![])), "HeaderModifier.15"),
        (vec![0x0a, 0x05], "cannot decode GrpcFilter"),
    ] {
        for (c, closed) in grpc_both(&m, std::slice::from_ref(&f)) {
            assert_eq!(answer(&c, "POST", "/f/M", &[GRPC]), GRPC_CLOSED, "{said}");
            assert_eq!(answer(&c, "POST", "/n/M", &[GRPC]), to("weak"), "{said}");
            noted(closed, said);
        }
    }
}

/// 端点 10.0.0.`n`:80 のバイト列。`ip` と相手の ID の `strategy` を、それぞれ書き換える
fn endpoint_bytes(n: u8, ip: fn(Vec<u8>) -> Vec<u8>, id: Vec<u8>) -> Vec<u8> {
    let port = p::TcpAddress { ip: None, port: 80 };
    let addr = p::IpAddress::from_ip([10, 0, 0, n].into()).encode_to_vec();
    let addr = [field(1, &ip(addr)), port.encode_to_vec()].concat();
    [field(1, &addr), field(5, &id)].concat()
}

/// 相手の ID・アドレスの中に知らない番号の在る端点は使わない（使えていた端点でも）。入れ物の側の番号は警告だけ
#[test]
fn f431_u5_an_unknown_number_in_a_peer_removes_its_endpoint_only() {
    let name = field(1, WEB.as_bytes());
    let id = field(1, &name);
    let at = |n: u8| (format!("10.0.0.{n}:80"), true);
    let slot = ClusterSlot::new("f431-u5");
    let mut current = Endpoints::new();
    let mut add = |addrs: &[Vec<u8>]| {
        let set = p::WeightedAddrSet {
            addrs: raw(addrs),
            metric_labels: HashMap::new(),
        };
        let update = Some(p::update::Update::Add(set));
        take_told();
        apply_update("f431-u5", &slot, &mut current, p::Update { update });
        (endpoints(&slot), take_told())
    };
    let bad = [
        (
            endpoint_bytes(2, same, field(1, &grown(name.clone()))),
            "DnsLikeIdentity.15",
        ),
        (
            endpoint_bytes(2, same, field(3, &grown(name.clone()))),
            "UriLikeIdentity.15",
        ),
        (
            endpoint_bytes(2, same, [id.clone(), field(4, &grown(name))].concat()),
            "DnsLikeIdentity.15",
        ),
        (endpoint_bytes(2, grown, id.clone()), "IpAddress.15"),
    ];
    for (bad, said) in bad {
        let good = |n| endpoint_bytes(n, same, id.clone());
        assert_eq!(add(&[good(1), good(2)]).0, [at(1), at(2)]);
        let (now, told) = add(&[bad]);
        assert_eq!(now, [at(1)], "{said}");
        assert!(
            told.iter()
                .any(|l| l.contains("an endpoint is not used: ") && l.contains(said)),
            "{told:?}"
        );
    }
    // 解けない項目は、隣の端点を止めない
    let good = endpoint_bytes(3, same, id.clone());
    let (now, told) = add(&[vec![0x0a, 0x05], good]);
    assert_eq!(now, [at(1), at(3)]);
    let broken = |l: &String| l.contains("cannot decode WeightedAddr");
    assert!(told.iter().any(broken), "{told:?}");

    // `http2`・`resource_ref` は黙って読み飛ばし、`authority_override` と知らない番号は警告して、端点は使う
    let plain = [
        endpoint_bytes(2, same, id.clone()),
        field(8, b"\x08\x01"),
        field(9, b""),
    ]
    .concat();
    let (now, told) = add(&[plain]);
    assert_eq!(now, [at(1), at(2), at(3)]);
    assert_eq!(told, BTreeSet::new());
    let warned = [
        endpoint_bytes(2, same, grown(id)),
        field(7, &field(1, b"b")),
    ]
    .concat();
    let (now, told) = add(&[grown(warned)]);
    assert_eq!(now, [at(1), at(2), at(3)]);
    let want = [
        "TlsIdentity.15",
        "WeightedAddr.15",
        "WeightedAddr.authority_override (7)",
    ];
    assert_eq!(told, want.map(String::from).into());
}

/// ポリシーが直に書く宛先（`forward`）も同じ。平文で送らず、隣の同じアドレスの宛先は動く
#[test]
fn f431_u5_an_unknown_number_in_a_forward_backend_fails_its_share() {
    let bad = [
        peer_at(1, None).encode_to_vec(),
        field(5, &field(1, &grown(field(1, WEB.as_bytes())))),
    ]
    .concat();
    let kind = |wa: Vec<u8>| Some(p::backend::Kind::Forward(wa.into()));
    let read = |wa| {
        let to = first(vec![backend(kind(wa), &[])]);
        read_out(super::failure_tests::http(&[], to))
    };
    let (c, closed) = read(bad);
    assert_eq!(answer(&c, "GET", "/", &[]), CLOSED);
    let closed = closed.expect("noted");
    assert!(
        closed.contains("a backend is not used: ") && closed.contains("DnsLikeIdentity.15"),
        "{closed}"
    );
    for id in [None, meshed()] {
        let (c, closed) = read(peer_at(1, id).encode_to_vec());
        assert!(answer(&c, "GET", "/", &[]).is_ok());
        assert_eq!(closed, None);
    }
}

// ---------------------------------------------------------------------------
// 入れ物の型
// ---------------------------------------------------------------------------

fn told(kinds: &[&str]) -> BTreeSet<String> {
    kinds.iter().map(|k| k.to_string()).collect()
}

/// inbound の入れ物の型の知らない番号と、扱わない上限は、警告だけ。認可とルートは動く
#[test]
fn f431_u5_unknown_numbers_around_an_inbound_policy_are_only_told() {
    let cfg = Config::for_test("deny");
    let rule = grown(field(1, &prefix("/a").encode_to_vec()));
    let route = grown([field(1, &field(1, b"r")), field(4, &rule)].concat());
    let http = grown([field(2, &route), field(3, b"\x08\x01")].concat());
    let detect = grown([field(3, &route), field(4, b"\x08\x01")].concat());
    let open = field(3, &authz(None).encode_to_vec());
    for (tag, body, name, limit) in [
        (4, http, "InboundHttp", "local_rate_limit (3)"),
        (1, detect, "InboundDetect", "http_local_rate_limit (4)"),
    ] {
        let srv = [field(1, &grown(field(tag, &body))), open.clone()].concat();
        take_told();
        let srv: p::Server = control::decode(&grown(srv)).unwrap();
        assert_eq!(
            take_told(),
            told(&[
                "InboundHttpRoute.15",
                "InboundHttpRule.15",
                "InboundProtocol.15",
                "Server.15",
                &format!("{name}.15"),
                &format!("{name}.{limit}"),
            ])
        );
        let (c, closed) = read_in(&srv);
        assert_eq!(closed, None);
        assert_eq!(answer(&c, "GET", "/a", &[]), to("r"));
        assert_eq!(answer(&c, "GET", "/b", &[]), Err((404, None, None)));
        assert!(translate_inbound(&cfg, 80, &srv).is_ok());
    }
}

/// outbound も同じ。無害と宣言した番号と、既定値のままの番号は、警告にも出ない
#[test]
fn f431_u5_unknown_numbers_around_an_outbound_policy_are_only_told() {
    let to_dst = backend(forward(dst()), &[]).encode_to_vec();
    let wrap = |spoil: fn(Vec<u8>) -> Vec<u8>, rest: &[u8]| {
        let split = spoil(field(2, &spoil(field(1, &spoil(to_dst.clone())))));
        let rule = [
            field(1, &prefix("/a").encode_to_vec()),
            field(3, &split),
            rest.to_vec(),
        ]
        .concat();
        let route = [field(1, &field(1, b"r")), field(3, &spoil(rule))].concat();
        let http = spoil(field(1, &spoil(route)));
        spoil(field(1, &spoil(field(3, &http))))
    };
    let check = |bytes: Vec<u8>, want: &[&str]| {
        take_told();
        let pol: p::OutboundPolicy = control::decode(&bytes).unwrap();
        assert_eq!(take_told(), told(want));
        let (c, closed) = read_out(pol.protocol.unwrap().kind.unwrap());
        assert_eq!(closed, None);
        assert_eq!(answer(&c, "GET", "/a", &[]), to("r"));
    };
    // 規則の `allow_l5d_request_headers` = false と、再試行の `max_request_bytes`
    let quiet = [vec![7 << 3, 0], field(6, &[1 << 3, 1, 2 << 3, 9])].concat();
    check(wrap(same, &quiet), &[]);
    let loud = [
        vec![7 << 3, 1],
        field(6, &[&[1 << 3, 1][..], &field(5, b"x")].concat()),
    ]
    .concat();
    check(
        wrap(grown, &loud),
        &[
            "Distribution.15",
            "FirstAvailable.15",
            "HttpRetry.backoff (5)",
            "OutboundHttp.15",
            "OutboundHttpRoute.15",
            "OutboundHttpRule.15",
            "OutboundHttpRule.allow_l5d_request_headers (7)",
            "OutboundPolicy.15",
            "OutboundProtocol.15",
            "RouteBackend.15",
        ],
    );
}

/// 上限が効かない事を、警告の行に書く
#[test]
fn f431_u5_the_warning_says_that_a_rate_limit_is_not_enforced() {
    let raw = field(1, &field(4, &field(3, b"\x08\x01")));
    let (_, found) = wire::decode_lossy::<p::Server>(&raw).unwrap();
    let mut report = wire::Report::default();
    report.add("", found);
    let lines = wire::Told::default().lines("[linkerd]", report);
    assert_eq!(
        lines,
        ["[linkerd] ignoring unsupported field InboundHttp.local_rate_limit (3): this rate limit is not enforced"]
    );
}

/// 本物の制御プレーンの応答（24 件）は、1 つも閉じず、警告は扱わない欄の 3 種類だけ
#[test]
fn f431_u5_fixtures_close_nothing_and_warn_about_known_gaps() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/linkerd/edge-26.10.1");
    // `tests/` を含まない配布物（イメージのビルド）では飛ばす
    if !dir.is_dir() {
        eprintln!("skipping: {} is not there", dir.display());
        return;
    }
    // 宛先の変換は購読のタスクを起こすので、ランタイムが要る
    if no_runtime() {
        return;
    }
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let mut count = 0;
    take_told();
    for app in ["client", "client2", "whoami", "fortio"] {
        for e in std::fs::read_dir(dir.join(app)).unwrap() {
            let path = e.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let raw = std::fs::read(&path).unwrap();
            let ((), notes) = collect_notes(|| {
                warn_unread(&name, || {
                    if name.contains("OutboundPolicies") {
                        let pol = control::decode(&raw).unwrap();
                        assert!(translate_outbound(&cfg, dst(), &pol).is_ok(), "{name}");
                    } else if name.contains("InboundServerPolicies") {
                        let srv: p::Server = control::decode(&raw).unwrap();
                        let ic = translate_inbound(&cfg, 80, &srv).unwrap();
                        assert!(ic.accepts(dst().ip()), "{name}");
                    } else {
                        let u: p::Update = control::decode(&raw).unwrap();
                        let slot = ClusterSlot::new("f431-u5-fixture");
                        let adds = match &u.update {
                            Some(p::update::Update::Add(set)) => set.addrs.len(),
                            _ => 0,
                        };
                        apply_update("f431-u5-fixture", &slot, &mut Endpoints::new(), u);
                        assert_eq!(endpoints(&slot).len(), adds, "{name}");
                    }
                })
            });
            assert_eq!(notes.closed_summary(), None, "{name}");
            count += 1;
        }
    }
    assert_eq!(count, 24);
    assert_eq!(
        take_told(),
        told(&[
            "GrpcRetry.backoff (5)",
            "HttpRetry.backoff (5)",
            "InboundHttp.local_rate_limit (3)",
        ])
    );
}

// ---------------------------------------------------------------------------
// ポートの種類・宛先のアドレスと合わない接続
// ---------------------------------------------------------------------------

/// ポート `app` の設定を `srv` にする
fn serve_as(app: SocketAddr, srv: &p::Server) {
    let cfg = Config::for_test("deny");
    let ic = Arc::new(translate_inbound(&cfg, app.port(), srv).unwrap());
    IN.rcu(|m| {
        let mut m = (**m).clone();
        let cfg = ArcSwapOption::new(Some(ic.clone()));
        m.insert(app.port(), Arc::new(InPort { cfg }));
        m
    });
}

/// `open.test` だけを誰にでも開くルートと、誰でも許す Server の認可（L4 で中継すれば、どの接続もアプリへ届く）
fn by_host(kind: &str) -> p::Server {
    use p::inbound_protocol::Kind as K;
    let route = |grpc| {
        let hosts = raw(&[sni_match("open.test")]);
        server(grpc, vec![("open", hosts, vec![])], vec![authz(None)])
    };
    let mut srv = route(kind == "gRPC");
    let k = &mut srv.protocol.as_mut().unwrap().kind;
    *k = match (kind, k.take()) {
        ("HTTP/2", Some(K::Http1(h))) => Some(K::Http2(h)),
        ("detect", Some(K::Http1(h))) => Some(K::Detect(p::InboundDetect {
            timeout: None,
            http_routes: h.routes,
        })),
        ("opaque", _) => Some(K::Opaque(p::Empty {})),
        (_, k) => k,
    };
    srv
}

fn get(host: &str) -> Vec<u8> {
    format!("GET / HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n").into_bytes()
}

const NOT_HTTP: &[u8] = b"\x00\x01ping\r\n\r\n";

/// 平文の接続（`mesh` が無い時）か、`session_protocol` の無い transport ヘッダで来たメッシュの接続（ヘッダと一緒に届いた
/// 先頭が `mesh`）で `sent` を送った応答と、アプリに届いた数
async fn arrive(
    app: SocketAddr,
    hits: &std::sync::atomic::AtomicUsize,
    mesh: Option<&[u8]>,
    sent: &[u8],
) -> (Vec<u8>, usize) {
    let before = hits.load(Ordering::SeqCst);
    let cfg = Config::for_test("deny");
    let serve = |s, peer| async move {
        let Some(rest) = mesh else {
            return conn::inbound(&cfg, s, peer, app).await;
        };
        let Ok(ds) = crate::mesh::server::plain(s, Vec::new()).await else {
            panic!("not accepted");
        };
        let id = Some(WEB.to_string());
        conn::serve_port(&cfg, ds, rest.to_vec(), peer, app, id, false).await
    };
    let got = exchange(&[sent], false, serve).await;
    (got, hits.load(Ordering::SeqCst) - before)
}

/// HTTP と見分けられない接続は、HTTP と宣言したポートのアプリへ届かない。検出と opaque のポートは、今までどおり中継する
#[test]
fn b1164_other_protocols_do_not_reach_an_http_port() {
    if no_runtime() {
        return;
    }
    let (app, hits) = upstream();
    let hello = client_hello(Some("www.example.com"), &["h2"]);
    crate::runtime::block_on(async move {
        for kind in ["HTTP/1", "HTTP/2", "gRPC"] {
            serve_as(app, &by_host(kind));
            let (got, n) = arrive(app, &hits, None, NOT_HTTP).await;
            assert_eq!(n, 0, "{kind}: reached the application");
            assert!(got.starts_with(b"HTTP/1.1 400 "), "{kind}: {got:?}");
            // アプリ自身の TLS
            let (got, n) = arrive(app, &hits, None, &hello).await;
            assert_eq!((&got[..], n), (&b""[..], 0), "{kind}");
            for (host, want) in [("open.test", 1), ("other.test", 0)] {
                assert_eq!(arrive(app, &hits, None, &get(host)).await.1, want, "{kind}");
            }
        }
        for kind in ["detect", "opaque"] {
            serve_as(app, &by_host(kind));
            for sent in [NOT_HTTP, &hello[..]] {
                assert_eq!(arrive(app, &hits, None, sent).await.1, 1, "{kind}");
            }
        }
    });
}

/// `session_protocol` を名乗らないメッシュの接続も、HTTP と宣言したポートでは、ルートの判定を通る
#[test]
fn b1164_a_mesh_connection_without_a_session_protocol_is_routed() {
    if no_runtime() {
        return;
    }
    let (app, hits) = upstream();
    crate::runtime::block_on(async move {
        for kind in ["HTTP/1", "HTTP/2", "gRPC"] {
            serve_as(app, &by_host(kind));
            for (host, status, reached) in [("open.test", "200", 1), ("other.test", "404", 0)] {
                let req = get(host);
                // 要求の頭が、transport ヘッダと一緒に届いた時も
                for at in [0, 9] {
                    let (first, rest) = req.split_at(at);
                    let (got, n) = arrive(app, &hits, Some(first), rest).await;
                    assert_eq!(n, reached, "{kind} {host} {at}");
                    let want = format!("HTTP/1.1 {status} ");
                    assert!(got.starts_with(want.as_bytes()), "{kind} {host}: {got:?}");
                }
            }
            let (got, n) = arrive(app, &hits, Some(b""), NOT_HTTP).await;
            assert_eq!(n, 0, "{kind}: reached the application");
            assert!(got.starts_with(b"HTTP/1.1 400 "), "{kind}: {got:?}");
        }
        // 検出と opaque のポートは、Server の認可だけの中継のまま
        for kind in ["detect", "opaque"] {
            serve_as(app, &by_host(kind));
            let (_, n) = arrive(app, &hits, Some(b""), &get("other.test")).await;
            assert_eq!(n, 1, "{kind}");
        }
    });
}

/// `server_ips` の在るポートは、そのアドレス宛ての接続だけを受ける。読めないアドレスは一覧に入らない（開かない）
#[test]
fn b1331_only_the_server_addresses_are_served() {
    if no_runtime() {
        return;
    }
    let (app, hits) = upstream();
    crate::runtime::block_on(async move {
        let ip = |ip: &str| p::IpAddress::from_ip(ip.parse().unwrap()).encode_to_vec();
        let here = || ip("127.0.0.1");
        for (ips, want, noted) in [
            (vec![], 1, false),
            (vec![here()], 1, false),
            (vec![ip("::ffff:127.0.0.1")], 1, false),
            (vec![ip("10.0.0.9"), here()], 1, false),
            (vec![ip("10.0.0.9"), ip("fd00::1")], 0, false),
            (vec![vec![]], 0, true),
            (vec![grown(here())], 0, true),
            (vec![vec![0x0a, 0x05], here()], 1, true),
        ] {
            for kind in ["HTTP/1", "detect", "opaque"] {
                let mut srv = by_host(kind);
                srv.server_ips = raw(&ips);
                serve_as(app, &srv);
                let (got, n) = arrive(app, &hits, None, &get("open.test")).await;
                assert_eq!(n, want, "{kind} {ips:?}");
                assert_eq!(got.is_empty(), want == 0, "{kind} {ips:?}");
                let (_, closed) = read(&srv);
                let said = closed.is_some_and(|c| c.contains("server_ips[0]: "));
                assert_eq!(said, noted, "{kind} {ips:?}");
            }
        }
    });
    // 欄の無いポートは、どの宛先でも受ける
    let (ic, _) = read(&by_host("HTTP/1"));
    assert!(PEERS.iter().all(|(ip, _)| ic.accepts(ip.parse().unwrap())));
}
