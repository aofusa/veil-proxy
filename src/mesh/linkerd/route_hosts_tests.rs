//! B-1145: Linkerd の HTTPRoute・GRPCRoute のホスト名の条件（`hosts`）。制御プレーンが送る形のポリシーを変換に通し、要求の名前ごとに、
//! 使うルートと、上流に届いた数を見る。

use super::failure_tests::{
    backend, call_as, ctx, exchange, first, forward, grpc_failure, injector, no_runtime, policy,
    sni_match, upstream,
};
use super::*;
use crate::mesh::l7::{self, ConnCtx, Decision, ReqView};
use crate::mesh::testing;
use prost::Message;

fn hosts(names: &[&str]) -> Vec<p::HostMatch> {
    let read = |n: &&str| p::HostMatch::decode(&sni_match(n)[..]).unwrap();
    names.iter().map(read).collect()
}

fn named(name: &str) -> Option<p::Metadata> {
    Some(p::Metadata {
        kind: Some(p::metadata::Kind::Default(name.into())),
    })
}

/// パスの一致（`=` で始まれば完全一致、ほかは接頭辞）
fn path_match(path: &str) -> p::HttpRouteMatch {
    let kind = match path.strip_prefix('=') {
        Some(p) => p::path_match::Kind::Exact(p.into()),
        None => p::path_match::Kind::Prefix(path.into()),
    };
    p::HttpRouteMatch {
        path: Some(p::PathMatch { kind: Some(kind) }),
        ..Default::default()
    }
}

/// 行き先が `to` の HTTPRoute（`deny` なら `EgressNetwork` の `Deny` の 403）
fn http_route(
    name: &str,
    on: &[&str],
    paths: &[&str],
    to: SocketAddr,
    deny: bool,
) -> p::OutboundHttpRoute {
    let filters = if deny {
        vec![p::HttpFilter::decode(&injector(403, None)[..]).unwrap()]
    } else {
        vec![]
    };
    p::OutboundHttpRoute {
        metadata: named(name),
        hosts: hosts(on),
        rules: vec![p::OutboundHttpRule {
            matches: paths.iter().map(|p| path_match(p)).collect(),
            filters,
            backends: first(vec![backend(forward(to), &[])]),
            ..Default::default()
        }],
    }
}

fn http(routes: Vec<p::OutboundHttpRoute>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes,
        failure_accrual: None,
    })
}

fn grpc_route(name: &str, on: &[&str], to: SocketAddr, deny: bool) -> p::OutboundGrpcRoute {
    let filters = if deny {
        vec![p::GrpcFilter::decode(&injector(7, None)[..]).unwrap()]
    } else {
        vec![]
    };
    p::OutboundGrpcRoute {
        metadata: named(name),
        hosts: hosts(on),
        rules: vec![p::OutboundGrpcRule {
            filters,
            backends: first(vec![backend(forward(to), &[])]),
            ..Default::default()
        }],
    }
}

fn grpc(routes: Vec<p::OutboundGrpcRoute>) -> p::outbound_protocol::Kind {
    p::outbound_protocol::Kind::Grpc(p::OutboundGrpc {
        routes,
        failure_accrual: None,
    })
}

/// どこにも届かない行き先（ルートの選択だけを見る試験）
fn nowhere() -> SocketAddr {
    "192.0.2.9:80".parse().unwrap()
}

/// 要求に使うルートの名前（無ければ 404 = `None`）
fn chosen_with(
    c: &ConnCtx,
    authority: &str,
    path: &str,
    headers: &[(Bytes, Bytes)],
) -> Option<String> {
    let req = ReqView {
        method: b"GET",
        path: path.as_bytes(),
        authority: authority.as_bytes(),
        headers,
        scheme: b"http",
    };
    match l7::decide(c, &req, Default::default(), &mut l7::WasmRan::default()) {
        Decision::Forward(f) => Some(f.route().name.clone()),
        Decision::Local(lr) => {
            assert_eq!(lr.status, 404, "{authority:?}");
            None
        }
    }
}

fn chosen(c: &ConnCtx, authority: &str, path: &str) -> Option<String> {
    chosen_with(c, authority, path, &[])
}

fn table(c: &ConnCtx) -> &RouteTable {
    let RouteRef::Inline(t) = &c.hcm.routes else {
        panic!("not an inline route table")
    };
    t
}

/// 要求のバイト列を別の接続で送ったステータス
async fn status(c: &Arc<ConnCtx>, req: &str) -> u16 {
    let req: &'static [u8] = Box::leak(req.as_bytes().to_vec().into_boxed_slice());
    testing::h1_exchange(c, &[req]).await[0].status
}

/// 許可した名前だけが届く。末尾の `.`・大文字・port は同じ名前（linkerd2-proxy と同じ）。絶対形式は要求先の名前で見る
#[test]
fn b1145_denied_egress_allows_only_the_named_http_hosts() {
    if no_runtime() {
        return;
    }
    let (up, hits) = upstream();
    let c = ctx(http(vec![
        http_route("allow", &["api.example.com"], &["/"], up, false),
        http_route("default", &[], &["/"], up, true),
    ]));
    let origin = |host: &str| format!("GET / HTTP/1.1\r\nhost: {host}\r\n\r\n");
    crate::runtime::block_on(async move {
        for (req, want) in [
            (origin("api.example.com"), 200),
            (origin("API.EXAMPLE.COM"), 200),
            (origin("api.example.com."), 200),
            (origin("api.example.com:8443"), 200),
            (origin("api.example.com.:8443"), 200),
            (origin("other.example.com"), 403),
            (origin("example.com"), 403),
            (origin("x.api.example.com"), 403),
            (origin("api.example.com.evil.test"), 403),
            (origin("192.0.2.1:80"), 403),
            (origin("[2001:db8::1]:80"), 403),
            (origin(""), 403),
            ("GET / HTTP/1.0\r\n\r\n".into(), 403),
            (
                "GET http://api.example.com/ HTTP/1.1\r\nhost: other.example.com\r\n\r\n".into(),
                200,
            ),
            (
                "GET http://other.example.com/ HTTP/1.1\r\nhost: api.example.com\r\n\r\n".into(),
                403,
            ),
            // 読み方の分かれる名前は、どのルートにも当てない
            (origin("other.example.com@api.example.com"), 404),
            (origin("api.example.com:80@other.example.com"), 404),
            (origin("api.example.com:x"), 404),
            (origin("api.example.com.."), 404),
        ] {
            let before = hits.load(Ordering::SeqCst);
            assert_eq!(status(&c, &req).await, want, "{req:?}");
            let reached = hits.load(Ordering::SeqCst) - before;
            assert_eq!(reached, usize::from(want == 200), "{req:?}");
        }
    });
}

#[test]
fn b1145_denied_egress_allows_only_the_named_grpc_hosts() {
    if no_runtime() {
        return;
    }
    let (up, seen) = testing::recording_h2_upstream(1);
    let c = ctx(grpc(vec![
        grpc_route("allow", &["api.example.com"], up, false),
        grpc_route("default", &[], up, true),
    ]));
    crate::runtime::block_on(async move {
        for host in [
            "other.example.com",
            "x.api.example.com",
            "example.com:443",
            "192.0.2.1",
        ] {
            let got = call_as(&c, host.as_bytes()).await;
            assert_eq!(got, grpc_failure(7), "{host}");
        }
        assert!(seen.try_recv().is_err(), "reached the upstream");
        for host in [
            "api.example.com",
            "API.example.COM",
            "api.example.com.",
            "api.example.com:8443",
        ] {
            assert_eq!(call_as(&c, host.as_bytes()).await, (200, None, 1), "{host}");
            assert!(seen
                .recv()
                .unwrap()
                .contains(&format!(":authority: {host}")));
        }
    });
}

/// 完全一致 → 長い接尾辞 → 短い接尾辞 → 条件なし。ルートの並びにも、パスの強さにも依らない
#[test]
fn b1145_the_most_specific_host_wins() {
    let mut routes = vec![
        http_route("any", &[], &["=/x"], nowhere(), false),
        http_route(
            "short",
            &["other.test", "*.example.com"],
            &["=/x"],
            nowhere(),
            false,
        ),
        http_route("long", &["*.eu.example.com"], &["/"], nowhere(), false),
        http_route("exact", &["API.eu.example.com"], &["/"], nowhere(), false),
    ];
    for _ in 0..2 {
        let c = ctx(http(routes.clone()));
        for (host, want) in [
            ("api.eu.example.com", "exact"),
            ("api.eu.example.com.:80", "exact"),
            ("www.eu.example.com", "long"),
            ("a.b.eu.example.com", "long"),
            ("eu.example.com", "short"),
            ("a.b.example.com", "short"),
            ("other.test", "short"),
            // 接尾辞は、ラベルの境で 1 つ以上のラベルが要る
            ("example.com", "any"),
            ("badexample.com", "any"),
            ("api.eu.example.com.evil.test", "any"),
            ("", "any"),
        ] {
            assert_eq!(chosen(&c, host, "/x").as_deref(), Some(want), "{host}");
        }
        // 256 バイトを超える名前も大文字と小文字を区別しない
        let long = format!("{}.EU.example.com", "a".repeat(300));
        assert_eq!(chosen(&c, &long, "/x").as_deref(), Some("long"));
        routes.reverse();
    }
}

/// ホストに当たるルートの規則が 1 つも当たらなければ、弱い条件のルートへ進む。どれも当たらなければ 404
#[test]
fn b1145_an_unmatched_rule_falls_back_to_weaker_hosts() {
    let c = ctx(http(vec![
        http_route("any", &[], &["/any", "/all"], nowhere(), false),
        http_route("short", &["*.com"], &["/short", "/all"], nowhere(), false),
        http_route(
            "long",
            &["*.example.com", "*.com"],
            &["/long", "/all"],
            nowhere(),
            false,
        ),
        http_route(
            "exact",
            &["a.example.com"],
            &["/exact", "/all"],
            nowhere(),
            false,
        ),
    ]));
    for (host, path, want) in [
        ("a.example.com", "/all", Some("exact")),
        ("a.example.com", "/long", Some("long")),
        ("a.example.com", "/short", Some("short")),
        ("a.example.com", "/any", Some("any")),
        ("a.example.com", "/none", None),
        ("b.example.com", "/exact", None),
        ("b.example.com", "/all", Some("long")),
        // 1 つのルートの 2 つ目の条件
        ("b.test.com", "/long", Some("long")),
        ("b.test.com", "/all", Some("short")),
        ("b.test", "/all", Some("any")),
        ("b.test", "/short", None),
    ] {
        assert_eq!(chosen(&c, host, path).as_deref(), want, "{host} {path}");
    }
}

/// 同じ強さのホストの中は、規則の強さ（完全一致のパス → 長い接頭辞）、同じなら先のルート
#[test]
fn b1145_equal_hosts_use_the_route_precedence() {
    let c = ctx(http(vec![
        http_route("first", &["a.test"], &["/", "/a/b"], nowhere(), false),
        http_route("second", &["a.test"], &["/a", "/a/b"], nowhere(), false),
        http_route(
            "third",
            &["a.test", "*.test"],
            &["=/a/b/c", "/"],
            nowhere(),
            false,
        ),
    ]));
    for (path, want) in [
        ("/", "first"),
        ("/a", "second"),
        ("/a/b", "first"),
        ("/a/b/c", "third"),
        ("/a/b/c/d", "first"),
    ] {
        assert_eq!(chosen(&c, "a.test", path).as_deref(), Some(want), "{path}");
    }
}

/// 表の結果が、linkerd2-proxy の選び方（当たるルートのうち、ホストの一致 → 規則の一致が最も強い物。同じなら先の物）を素直に書いた物と、
/// いつも同じ
#[test]
fn b1145_the_table_agrees_with_an_exhaustive_search() {
    const HOSTS: &[&str] = &["a.b.c", "b.c", "x.c", "*.b.c", "*.c", "*.a.b.c"];
    const PATHS: &[&str] = &["/", "/p", "/p/q", "=/p", "=/p/q", "/r"];
    let mut seed = 0x9e37_79b9_u32;
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as usize % n
    };
    for _ in 0..300 {
        let mut routes = Vec::new();
        for i in 0..1 + pick(6) {
            let on: Vec<&str> = (0..pick(4)).map(|_| HOSTS[pick(HOSTS.len())]).collect();
            let paths: Vec<&str> = (0..pick(4)).map(|_| PATHS[pick(PATHS.len())]).collect();
            routes.push((format!("r{i}"), on, paths));
        }
        let c = ctx(http(
            routes
                .iter()
                .map(|(n, on, paths)| http_route(n, on, paths, nowhere(), false))
                .collect(),
        ));
        for host in ["a.b.c", "b.c", "c", "x.c", "z.a.b.c", "y.b.c", "other", ""] {
            for path in ["/", "/p", "/p/q", "/r/s"] {
                let host_strength = |h: &&str| match h.strip_prefix('*') {
                    Some(s) => (host.len() > s.len() && host.ends_with(s)).then_some((1, s.len())),
                    None => (host == *h).then_some((2, h.len())),
                };
                let path_strength = |p: &&str| match p.strip_prefix('=') {
                    Some(p) => (path == p).then_some((3, p.len())),
                    None if *p == "/" => Some((0, 0)),
                    None => {
                        (path == *p || path.starts_with(&format!("{p}/"))).then_some((2, p.len()))
                    }
                };
                let mut best: Option<((_, _), &str)> = None;
                for (name, on, paths) in &routes {
                    let h = if on.is_empty() {
                        Some((0, 0))
                    } else {
                        on.iter().filter_map(host_strength).max()
                    };
                    let r = if paths.is_empty() {
                        Some((0, 0))
                    } else {
                        paths.iter().filter_map(path_strength).max()
                    };
                    let (Some(h), Some(r)) = (h, r) else { continue };
                    if best.is_none_or(|(b, _)| b < (h, r)) {
                        best = Some(((h, r), name));
                    }
                }
                assert_eq!(
                    chosen(&c, host, path).as_deref(),
                    best.map(|(_, n)| n),
                    "{host} {path}: {routes:?}"
                );
            }
        }
    }
}

/// 上流が `:authority` でなく `Host` に従うと、許可した名前で別の名前へ届く。名前の違う 2 つを持つ要求は、どのルートにも当てない
#[test]
fn b1145_a_host_header_that_names_another_host_matches_no_route() {
    let c = ctx(http(vec![
        http_route("allow", &["api.example.com"], &["/"], nowhere(), false),
        http_route("any", &[], &["/"], nowhere(), false),
    ]));
    for (authority, host, want) in [
        ("api.example.com", "API.example.com.:80", Some("allow")),
        ("api.example.com", "other.example.com", None),
        ("other.example.com", "api.example.com", None),
        ("api.example.com", "", None),
        ("", "api.example.com", None),
        ("api.example.com", "api.example.com@other.example.com", None),
        ("other.example.com", "other.example.com", Some("any")),
    ] {
        let h = [(
            Bytes::from_static(b"host"),
            Bytes::copy_from_slice(host.as_bytes()),
        )];
        let got = chosen_with(&c, authority, "/", &h);
        assert_eq!(got.as_deref(), want, "{authority:?} {host:?}");
    }
}

/// ホストの条件の無い設定の表は、直す前と同じ形（`*` の仮想ホスト 1 つに、全部のルートを強い順に）
#[test]
fn b1145_routes_without_hosts_keep_one_table() {
    let c = ctx(http(vec![
        http_route("a", &[], &["/", "/a"], nowhere(), false),
        http_route("b", &[], &["=/a", "/a"], nowhere(), false),
    ]));
    let t = table(&c);
    assert!(t.by_host.is_none() && t.exact.is_empty() && t.suffix.is_empty());
    assert_eq!((t.catch_all, t.vhosts.len()), (Some(0), 1));
    assert_eq!(t.vhosts[0].name, "*");
    let order: Vec<String> = t.vhosts[0]
        .routes
        .iter()
        .map(|r| format!("{} {:?}", r.name, r.path))
        .collect();
    assert_eq!(
        order,
        [
            "b Exact(\"/a\")",
            "a Separated(\"/a\")",
            "b Separated(\"/a\")",
            "a Any"
        ]
    );
    // 読めない形の名前も、今までどおり
    assert_eq!(chosen(&c, "x@y:z", "/a").as_deref(), Some("b"));
}

/// ルートの本体は条件の数だけ写されず、表の項目は、制御プレーンが送った条件の数まで
#[test]
fn b1145_the_table_does_not_copy_routes_per_host() {
    let names: Vec<String> = (0..200).map(|i| format!("h{i}.test")).collect();
    let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    let paths: Vec<String> = (0..200).map(|i| format!("/p{i}")).collect();
    let paths: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
    // 200 の条件と 200 の規則を持つルート 1 つ
    let c = ctx(http(vec![http_route(
        "one",
        &names,
        &paths,
        nowhere(),
        false,
    )]));
    let t = table(&c);
    assert_eq!((t.vhosts.len(), t.vhosts[0].routes.len()), (1, 200));
    assert_eq!(t.by_host.as_ref().unwrap().entries(), 200);
    assert_eq!(chosen(&c, "h7.test", "/p199").as_deref(), Some("one"));
    assert_eq!(chosen(&c, "h200.test", "/p199"), None);
    // 条件を 1 つずつ持つルート 200 と、条件の無いルート 200
    let mut routes = Vec::new();
    for (n, path) in names.iter().zip(&paths) {
        routes.push(http_route(n, &[*n, *n], &["/"], nowhere(), false));
        routes.push(http_route(path, &[], &[*path], nowhere(), false));
    }
    let c = ctx(http(routes));
    let t = table(&c);
    assert_eq!((t.vhosts.len(), t.vhosts[0].routes.len()), (1, 400));
    assert_eq!(t.by_host.as_ref().unwrap().entries(), 400);
    assert_eq!(chosen(&c, "H9.test:80", "/p3").as_deref(), Some("h9.test"));
    assert_eq!(chosen(&c, "other", "/p3").as_deref(), Some("/p3"));
}

/// 評価できない強いルートは、弱いルート・弱い条件のルートへ進ませない。もっと強いルートに当たれば、それを使う
#[test]
fn b1145_an_unevaluable_route_does_not_fall_through() {
    let route = |name: &str, path: &str| {
        let mut r = base_route(name, RouteAction::NonForwarding);
        r.path = PathMatch::Separated(path.into());
        r
    };
    let group = |h: HostPattern, r: MeshRoute| HostGroup {
        hosts: vec![h],
        routes: vec![r],
    };
    let exact = || HostPattern::Exact("a.test".into());
    let (t, routes) = HostRoutes::new(
        vec![
            group(exact(), route("weak", "/a")),
            group(exact(), route("strong", "/a/b")),
            group(HostPattern::Suffix(".test".into()), route("suffix", "/a")),
            group(HostPattern::Any, route("any", "/a")),
        ],
        precedence,
    );
    let find = |unevaluable: &str, no: &str| {
        t.find(&routes, b"a.test", |r| {
            if r.name == unevaluable {
                return Err(Unevaluable);
            }
            Ok(r.name != no)
        })
        .map(|i| i.map(|i| routes[i].name.as_str()))
    };
    assert_eq!(find("", ""), Ok(Some("strong")));
    assert_eq!(find("weak", ""), Ok(Some("strong")));
    assert_eq!(find("suffix", ""), Ok(Some("strong")));
    assert_eq!(find("strong", ""), Err(Unevaluable));
    assert_eq!(find("strong", "weak"), Err(Unevaluable));
    assert_eq!(find("weak", "strong"), Err(Unevaluable));
}

/// 種類の無い条件・空の名前
fn unreadable() -> Vec<p::HostMatch> {
    let suffix = |labels: &[&str]| p::HostMatch {
        r#match: Some(p::host_match::Match::Suffix(p::Suffix {
            reverse_labels: labels.iter().map(|l| l.to_string()).collect(),
        })),
    };
    let mut v = hosts(&["", "."]);
    v.extend([p::HostMatch::default(), suffix(&[]), suffix(&[""])]);
    v
}

/// 読めない条件を飛ばさない・条件を消さない。ポリシー全体が読めない物になる
#[test]
fn b1145_an_unreadable_host_match_fails_the_policy() {
    let cfg = Arc::new(Config::for_test("all-unauthenticated"));
    let dst = nowhere();
    for m in unreadable() {
        let mut deny = http_route("deny", &["ok.test"], &["/"], dst, true);
        deny.hosts.push(m.clone());
        let allow = http_route("allow", &[], &["/"], dst, false);
        let pol = policy(Some(http(vec![deny, allow])));
        assert!(translate_outbound(&cfg, dst, &pol).is_err(), "{m:?}");

        let mut deny = grpc_route("deny", &["ok.test"], dst, true);
        deny.hosts.push(m.clone());
        let allow = grpc_route("allow", &[], dst, false);
        let pol = policy(Some(grpc(vec![deny, allow])));
        assert!(translate_outbound(&cfg, dst, &pol).is_err(), "{m:?}");

        for grpc in [false, true] {
            let mut on = hosts(&["ok.test"]);
            on.push(m.clone());
            let srv = server(grpc, vec![("a", on, Vec::new())], Vec::new());
            assert!(translate_inbound(&cfg, 80, &srv).is_err(), "{m:?}");
        }
    }
}

/// 相手の ID が `id` なら許す（`None` は誰でも）
pub(super) fn authz(id: Option<&str>) -> p::Authz {
    let permit = match id {
        None => p::authn::Permit::Unauthenticated(p::Empty {}),
        Some(id) => p::authn::Permit::MeshTls(p::PermitMeshTls {
            clients: Some(p::permit_mesh_tls::Clients::Identities(
                p::PermitClientIdentities {
                    identities: vec![p::Identity { name: id.into() }],
                    suffixes: Vec::new(),
                },
            )),
        }),
    };
    let any = |ip: &str| p::Network {
        net: Some(p::IpNetwork {
            ip: Some(p::IpAddress::from_ip(ip.parse().unwrap())),
            prefix_len: 0,
        }),
        except: Vec::new(),
    };
    p::Authz {
        networks: vec![any("0.0.0.0"), any("::")],
        authentication: Some(p::Authn {
            permit: Some(permit),
        }),
        labels: HashMap::new(),
        metadata: None,
    }
}

pub(super) type InboundRoute<'a> = (&'a str, Vec<p::HostMatch>, Vec<p::Authz>);

pub(super) fn server(
    grpc: bool,
    routes: Vec<InboundRoute<'_>>,
    authorizations: Vec<p::Authz>,
) -> p::Server {
    let kind = if grpc {
        let route = |(name, hosts, authorizations): InboundRoute<'_>| p::InboundGrpcRoute {
            metadata: named(name),
            hosts,
            authorizations,
            rules: vec![Default::default()],
        };
        p::inbound_protocol::Kind::Grpc(p::InboundGrpc {
            routes: routes.into_iter().map(route).collect(),
        })
    } else {
        let route = |(name, hosts, authorizations): InboundRoute<'_>| p::InboundHttpRoute {
            metadata: named(name),
            hosts,
            authorizations,
            rules: vec![Default::default()],
        };
        p::inbound_protocol::Kind::Http1(p::InboundHttp {
            routes: routes.into_iter().map(route).collect(),
        })
    };
    p::Server {
        protocol: Some(p::InboundProtocol { kind: Some(kind) }),
        server_ips: Vec::new(),
        authorizations,
        labels: HashMap::new(),
    }
}

/// あるホストのルートの認可は、ほかのホストの要求に効かない（HTTP・gRPC）
#[test]
fn b1145_inbound_route_authorization_applies_to_its_hosts_only() {
    let cfg = Config::for_test("all-unauthenticated");
    let dst: SocketAddr = "10.0.0.5:80".parse().unwrap();
    for grpc in [false, true] {
        let allowed = |srv: &p::Server, host: &str, id: Option<&str>| {
            let ic = translate_inbound(&cfg, 80, srv).unwrap();
            let c = super::super::conn::ctx(
                ic.hcm,
                Direction::Inbound,
                dst,
                "10.1.2.3:4000".parse().unwrap(),
                id.map(str::to_string),
            );
            let req = ReqView {
                method: b"POST",
                path: b"/s/M",
                authority: host.as_bytes(),
                headers: &[],
                scheme: b"http",
            };
            l7::route_authorized(&c, &req)
        };
        let open = || ("open", hosts(&["open.test"]), vec![authz(None)]);
        let strict = || ("strict", hosts(&["admin.test"]), vec![authz(Some("admin"))]);
        let any = || ("any", Vec::new(), vec![authz(Some("web"))]);
        for routes in [vec![open(), strict(), any()], vec![any(), strict(), open()]] {
            let srv = server(grpc, routes, Vec::new());
            for (host, id, want) in [
                ("open.test", None, true),
                ("OPEN.test.:80", None, true),
                ("admin.test", None, false),
                ("admin.test", Some("web"), false),
                ("admin.test", Some("admin"), true),
                ("other.test", None, false),
                ("other.test", Some("web"), true),
                ("other.test", Some("admin"), false),
                // `admin.test` と読む受け手の在る名前で、ほかのルートに当てない
                ("x@admin.test", Some("web"), false),
                ("admin.test:x", Some("web"), false),
                ("admin.test..", Some("web"), false),
            ] {
                assert_eq!(allowed(&srv, host, id), want, "{grpc} {host} {id:?}");
            }
        }
        // 当たるルートが無ければ、Server の認可が在っても断る（404）
        let srv = server(grpc, vec![open()], vec![authz(None)]);
        assert!(allowed(&srv, "open.test", None));
        assert!(!allowed(&srv, "other.test", None));
    }
}

/// 最初に届いた inbound のポリシーが読めなければ断る（既定のポリシーで許さない）。読めるポリシーの後の更新でも同じ（B-1033）
#[test]
fn b1145_unreadable_inbound_policy_does_not_use_the_default() {
    let cfg = Config::for_test("all-unauthenticated");
    let t = InPort {
        cfg: ArcSwapOption::empty(),
    };
    let allowed = || {
        super::super::conn::tcp_authorized(
            &t.cfg.load_full().unwrap(),
            "10.0.0.5:80".parse().unwrap(),
            "10.1.2.3:4000".parse().unwrap(),
            None,
        )
    };
    let good = server(
        false,
        vec![("a", hosts(&["a.test"]), Vec::new())],
        vec![authz(None)],
    );
    let bad = server(
        false,
        vec![("a", vec![p::HostMatch::default()], Vec::new())],
        vec![authz(None)],
    );
    for before in [None, Some(Arc::new(default_inbound(&cfg, 80)))] {
        t.cfg.store(before);
        apply_inbound(&cfg, 80, &t, &bad);
        assert!(!allowed());
    }
    apply_inbound(&cfg, 80, &t, &good);
    assert!(allowed());
    apply_inbound(&cfg, 80, &t, &bad);
    assert!(!allowed());
    apply_inbound(&cfg, 80, &t, &good);
    assert!(allowed());
}

/// `:authority` と違う `Host` の要求は、HTTP/2 の接続を通しても上流へ届かない
#[test]
fn b1145_h2_request_with_another_host_does_not_reach_the_upstream() {
    if no_runtime() {
        return;
    }
    let (up, seen) = testing::recording_h2_upstream(1);
    let c = ctx(http(vec![
        http_route("allow", &["api.example.com"], &["/"], up, false),
        http_route("any", &[], &["/"], up, false),
    ]));
    crate::runtime::block_on(async move {
        let status = async |host: &[u8]| {
            let h: &[(&[u8], &[u8])] = &[(b"host", host)];
            testing::h2_request_as(&c, b"GET", b"/", b"api.example.com", h)
                .await
                .status
        };
        assert_eq!(status(b"other.example.com").await, 404);
        assert!(seen.try_recv().is_err(), "reached the upstream");
        assert_eq!(status(b"API.example.com:80").await, 200);
        let fields = seen.recv().unwrap();
        assert!(fields.contains(&":authority: api.example.com".to_string()));
    });
}

/// 検出の在る inbound のポートで、一覧に無いメソッドの要求も HTTPRoute で判定する（Server の認可だけで中継しない）
#[test]
fn b1157_inbound_routes_apply_to_every_method() {
    if no_runtime() {
        return;
    }
    let (app, hits) = upstream();
    let srv = p::Server {
        protocol: Some(p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Detect(p::InboundDetect {
                timeout: None,
                http_routes: vec![p::InboundHttpRoute {
                    metadata: named("open"),
                    hosts: hosts(&["open.test"]),
                    authorizations: vec![authz(None)],
                    rules: vec![Default::default()],
                }],
            })),
        }),
        server_ips: Vec::new(),
        authorizations: vec![authz(None)],
        labels: HashMap::new(),
    };
    let ic = Arc::new(
        translate_inbound(&Config::for_test("all-unauthenticated"), app.port(), &srv).unwrap(),
    );
    IN.rcu(|m| {
        let mut m = (**m).clone();
        let cfg = ArcSwapOption::new(Some(ic.clone()));
        m.insert(app.port(), Arc::new(InPort { cfg }));
        m
    });
    crate::runtime::block_on(async move {
        for method in ["GET", "PROPFIND", "BREW"] {
            for (host, want) in [("open.test", "200"), ("other.test", "404")] {
                let req =
                    format!("{method} / HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
                let before = hits.load(Ordering::SeqCst);
                let cfg = Config::for_test("all-unauthenticated");
                let serve =
                    |s, peer| async move { super::super::conn::inbound(&cfg, s, peer, app).await };
                let got = exchange(&[req.as_bytes()], false, serve).await;
                let want_line = format!("HTTP/1.1 {want} ");
                assert!(
                    got.starts_with(want_line.as_bytes()),
                    "{method} {host}: {:?}",
                    String::from_utf8_lossy(&got)
                );
                let reached = hits.load(Ordering::SeqCst) - before;
                assert_eq!(reached, usize::from(want == "200"), "{method} {host}");
            }
        }
    });
}
