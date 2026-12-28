//! B-1033・B-726・B-1225・B-1326・B-1329: 読めない一致の条件・フィルタ・エンドポイントは、条件の消えた規則・平文・別のポートに
//! 化けずに閉じる。読めない更新も同じ。制御プレーンが送る形のポリシーを変換に通し、要求ごとの行き先を見る。

use super::failure_tests::{backend, ctx, field, first, forward};
use super::route_hosts_tests::{authz, server};
use super::*;
use crate::mesh::l7::{self, ConnCtx, Decision, ReqView};
use crate::mesh::linkerd::conn;
use prost::Message;

fn dst() -> SocketAddr {
    "10.0.0.5:80".parse().unwrap()
}

fn peer() -> SocketAddr {
    "10.1.2.3:4000".parse().unwrap()
}

fn named(name: &str) -> Option<p::Metadata> {
    Some(p::Metadata {
        kind: Some(p::metadata::Kind::Default(name.into())),
    })
}

/// 名前 `name` のルート 1 つの、規則 1 つ（一致 1 つ）
#[derive(Clone)]
struct Rule<M, F> {
    name: &'static str,
    m: M,
    filters: Vec<F>,
}
type Http = Rule<p::HttpRouteMatch, p::HttpFilter>;
type Grpc = Rule<p::GrpcRouteMatch, p::GrpcFilter>;

fn rule<M, F>(name: &'static str, m: M) -> Rule<M, F> {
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

fn http_out(rules: &[Http]) -> p::outbound_protocol::Kind {
    let route = |r: &Http| p::OutboundHttpRoute {
        metadata: named(r.name),
        hosts: Vec::new(),
        rules: vec![p::OutboundHttpRule {
            matches: vec![r.m.clone()],
            filters: r.filters.clone(),
            backends: somewhere(),
            ..Default::default()
        }],
    };
    p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: rules.iter().map(route).collect(),
        failure_accrual: None,
    })
}

fn grpc_out(rules: &[Grpc]) -> p::outbound_protocol::Kind {
    let route = |r: &Grpc| p::OutboundGrpcRoute {
        metadata: named(r.name),
        hosts: Vec::new(),
        rules: vec![p::OutboundGrpcRule {
            matches: vec![r.m.clone()],
            filters: r.filters.clone(),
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

fn http_in(rules: &[Http]) -> p::Server {
    let route = |r: &Http| p::InboundHttpRoute {
        metadata: named(r.name),
        rules: vec![p::InboundHttpRule {
            matches: vec![r.m.clone()],
            filters: r.filters.clone(),
        }],
        ..Default::default()
    };
    open_server(p::inbound_protocol::Kind::Http1(p::InboundHttp {
        routes: rules.iter().map(route).collect(),
    }))
}

fn grpc_in(rules: &[Grpc]) -> p::Server {
    let route = |r: &Grpc| p::InboundGrpcRoute {
        metadata: named(r.name),
        rules: vec![p::InboundGrpcRule {
            matches: vec![r.m.clone()],
            filters: r.filters.clone(),
        }],
        ..Default::default()
    };
    open_server(p::inbound_protocol::Kind::Grpc(p::InboundGrpc {
        routes: rules.iter().map(route).collect(),
    }))
}

/// ポリシーの接続の文脈と、閉じた物の文
type Read = (Arc<ConnCtx>, Option<String>);

fn read_in(srv: &p::Server) -> Read {
    let cfg = Config::for_test("deny");
    let (ic, notes) = collect_notes(|| translate_inbound(&cfg, 80, srv).unwrap());
    let c = conn::ctx(ic.hcm, Direction::Inbound, dst(), peer(), None);
    (c, notes.closed_summary())
}

fn read_out(kind: p::outbound_protocol::Kind) -> Read {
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
type Answer = Result<String, (u16, Option<u32>, Option<String>)>;

fn answer(c: &ConnCtx, method: &str, path: &str, headers: &[(&str, &str)]) -> Answer {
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

const GRPC: (&str, &str) = ("content-type", "application/grpc");

fn to(name: &str) -> Answer {
    Ok(name.into())
}

fn path(kind: p::path_match::Kind) -> p::HttpRouteMatch {
    p::HttpRouteMatch {
        path: Some(p::PathMatch { kind: Some(kind) }),
        ..Default::default()
    }
}

fn prefix(at: &str) -> p::HttpRouteMatch {
    path(p::path_match::Kind::Prefix(at.into()))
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

fn redirect(rd: p::RequestRedirect) -> Vec<Http> {
    filtered(&field(3, &rd.encode_to_vec()))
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
        (base(), 302, "http://b.test/f/x"),
        (scheme(Type::Registered(0)), 302, "http://b.test/f/x"),
        (scheme(Type::Registered(1)), 302, "https://b.test/f/x"),
        (
            scheme(Type::Unregistered("https".into())),
            302,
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
