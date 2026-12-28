//! B-1272・B-1327: HTTPRoute・GRPCRoute の規則の段と backendRef の段のヘッダの操作。制御プレーンが送る形のポリシーを変換に
//! 通し、上流へ送る要求のヘッダと、下流へ返す応答のヘッダを見る。適用の順は proto の add → set → remove。

use super::failure_tests::{backend, ctx, forward, random};
use super::route_hosts_tests::{authz, server};
use super::rules_tests::prefix;
use super::*;
use crate::mesh::l7::{self, ConnCtx, Decision, ReqView};
use crate::mesh::linkerd::conn;
use prost::Message;
use std::collections::BTreeSet;

type Pairs<'a> = &'a [(&'a str, &'a str)];

fn headers_of(pairs: Pairs) -> Option<p::Headers> {
    Some(p::Headers {
        headers: pairs
            .iter()
            .map(|(n, v)| p::Header {
                name: n.to_string(),
                value: v.as_bytes().to_vec(),
            })
            .collect(),
    })
}

fn ops(add: Pairs, set: Pairs, remove: &[&str]) -> p::HeaderModifier {
    p::HeaderModifier {
        add: headers_of(add),
        set: headers_of(set),
        remove: remove.iter().map(|n| n.to_string()).collect(),
    }
}

/// add・set・remove を 1 つずつ。[`sent`] に当てると [`changed`] になる
fn each_once() -> p::HeaderModifier {
    ops(&[("x-t-a", "added")], &[("x-t-s", "set")], &["x-t-r"])
}

/// 操作の前のヘッダ（要求・応答で同じ）
const SENT: Pairs = &[
    ("x-t-a", "old"),
    ("x-t-s", "old"),
    ("x-t-r", "old"),
    ("x-t-keep", "old"),
];

fn changed() -> Vec<String> {
    list(&["x-t-a=added", "x-t-a=old", "x-t-keep=old", "x-t-s=set"])
}

fn untouched() -> Vec<String> {
    list(&["x-t-a=old", "x-t-keep=old", "x-t-r=old", "x-t-s=old"])
}

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn sent() -> Vec<(Bytes, Bytes)> {
    SENT.iter()
        .map(|(n, v)| (Bytes::from_static(n.as_bytes()), Bytes::from(v.to_string())))
        .collect()
}

/// 試験のヘッダ（`x-t-`）を `名前=値` の並べ替えた形で
fn mine(headers: &[(Bytes, Bytes)]) -> Vec<String> {
    let mut v: Vec<String> = headers
        .iter()
        .filter(|(n, _)| n.starts_with(b"x-t-"))
        .map(|(n, v)| {
            format!(
                "{}={}",
                String::from_utf8_lossy(n),
                String::from_utf8_lossy(v)
            )
        })
        .collect();
    v.sort();
    v
}

struct Got {
    /// 選んだクラスタ
    cluster: String,
    /// 1 本の形のままか
    single: bool,
    request: Vec<String>,
    response: Vec<String>,
}

/// 要求 1 つ。上流へ送らずに返す時は（ステータス, `grpc-status`）
fn exchange(c: &ConnCtx, path: &str, grpc: bool) -> Result<Got, (u16, Option<u32>)> {
    let mut headers = sent();
    if grpc {
        headers.push((
            Bytes::from_static(b"content-type"),
            Bytes::from_static(b"application/grpc"),
        ));
    }
    let req = ReqView {
        method: if grpc { b"POST" } else { b"GET" },
        path: path.as_bytes(),
        authority: b"a.test",
        headers: &headers,
        scheme: b"http",
    };
    match l7::decide(c, &req, Default::default(), &mut l7::WasmRan::default()) {
        Decision::Forward(f) => {
            let (up, _) = l7::upstream_request_headers(c, &f, &headers, 1, false, false);
            let mut resp = sent();
            l7::downstream_response_headers(c, Some(&f), &mut resp, None, None);
            Ok(Got {
                cluster: f.cluster.name.clone(),
                single: matches!(f.action.target, ClusterTarget::Single(_)),
                request: mine(&up),
                response: mine(&resp),
            })
        }
        Decision::Local(lr) => Err((lr.status, lr.grpc_status)),
    }
}

fn got(c: &ConnCtx, path: &str, grpc: bool) -> Got {
    match exchange(c, path, grpc) {
        Ok(g) => g,
        Err(e) => panic!("{path}: answered {e:?}"),
    }
}

fn request_modifier(m: p::HeaderModifier) -> p::HttpFilter {
    p::HttpFilter {
        kind: Some(p::http_filter::Kind::RequestHeaderModifier(m)),
    }
}

fn response_modifier(m: p::HeaderModifier) -> p::HttpFilter {
    p::HttpFilter {
        kind: Some(p::http_filter::Kind::ResponseHeaderModifier(m)),
    }
}

fn grpc_modifier(m: p::HeaderModifier) -> p::GrpcFilter {
    p::GrpcFilter {
        kind: Some(p::grpc_filter::Kind::RequestHeaderModifier(m)),
    }
}

/// 宛先 `n`（192.0.2.`n`:80）の backendRef
fn to(n: u8, filters: &[Vec<u8>]) -> p::RouteBackend {
    backend(forward(SocketAddr::from(([192, 0, 2, n], 80))), filters)
}

fn cluster_of(n: u8) -> String {
    format!("forward:192.0.2.{n}:80")
}

/// 要求と応答の両方を [`each_once`] で書き換える backendRef のフィルタ
fn both_sides() -> Vec<Vec<u8>> {
    vec![
        request_modifier(each_once()).encode_to_vec(),
        response_modifier(each_once()).encode_to_vec(),
    ]
}

fn http_out(filters: Vec<p::HttpFilter>, backends: Vec<(p::RouteBackend, u32)>) -> Arc<ConnCtx> {
    ctx(p::outbound_protocol::Kind::Http1(p::OutboundHttp {
        routes: vec![p::OutboundHttpRoute {
            rules: vec![p::OutboundHttpRule {
                filters: p::leaves(&filters),
                backends: random(backends),
                ..Default::default()
            }],
            ..Default::default()
        }],
        failure_accrual: None,
    }))
}

/// 一致（`/s/M`）の規則と、ほかの全部の規則
fn grpc_matches() -> [p::GrpcRouteMatch; 2] {
    let rpc = |method: &str| p::GrpcRouteMatch {
        rpc: Some(p::GrpcRpcMatch {
            service: "s".into(),
            method: method.into(),
        }),
        headers: Vec::new(),
    };
    [rpc("M"), rpc("N")]
}

/// 規則 2 つ（`/s/M` に `first`、`/s/N` は素のまま）
fn grpc_out(first: Vec<p::GrpcFilter>, backends: Vec<(p::RouteBackend, u32)>) -> Arc<ConnCtx> {
    let [m, n] = grpc_matches();
    let rule = |m, filters: Vec<p::GrpcFilter>| p::OutboundGrpcRule {
        matches: p::leaves::<p::GrpcRouteMatch>(&[m]),
        filters: p::leaves(&filters),
        backends: random(backends.clone()),
        ..Default::default()
    };
    ctx(p::outbound_protocol::Kind::Grpc(p::OutboundGrpc {
        routes: vec![p::OutboundGrpcRoute {
            rules: vec![rule(m, first), rule(n, Vec::new())],
            ..Default::default()
        }],
        failure_accrual: None,
    }))
}

fn inbound(kind: p::inbound_protocol::Kind) -> Arc<ConnCtx> {
    let srv = p::Server {
        protocol: Some(p::InboundProtocol { kind: Some(kind) }),
        ..server(false, vec![], vec![authz(None)])
    };
    let ic = translate_inbound(&Config::for_test("deny"), 80, &srv).unwrap();
    conn::ctx(
        ic.hcm,
        Direction::Inbound,
        "10.0.0.5:80".parse().unwrap(),
        "10.1.2.3:4000".parse().unwrap(),
        None,
    )
}

fn http_in(filters: Vec<p::HttpFilter>) -> Arc<ConnCtx> {
    inbound(p::inbound_protocol::Kind::Http1(p::InboundHttp {
        routes: vec![p::InboundHttpRoute {
            rules: vec![p::InboundHttpRule {
                matches: Vec::new(),
                filters: p::leaves(&filters),
            }],
            ..Default::default()
        }],
    }))
}

fn grpc_in(first: Vec<p::GrpcFilter>) -> Arc<ConnCtx> {
    let [m, n] = grpc_matches();
    let rule = |m, filters: Vec<p::GrpcFilter>| p::InboundGrpcRule {
        matches: p::leaves::<p::GrpcRouteMatch>(&[m]),
        filters: p::leaves(&filters),
    };
    inbound(p::inbound_protocol::Kind::Grpc(p::InboundGrpc {
        routes: vec![p::InboundGrpcRoute {
            rules: vec![rule(m, first), rule(n, Vec::new())],
            ..Default::default()
        }],
    }))
}

#[test]
fn b1272_http_rule_headers_apply_to_requests_and_responses() {
    let filters = vec![
        request_modifier(each_once()),
        response_modifier(each_once()),
    ];
    let c = http_out(filters, vec![(to(1, &[]), 1)]);
    let g = got(&c, "/", false);
    assert_eq!(g.request, changed());
    assert_eq!(g.response, changed());
    // inbound の proto のフィルタに、応答の操作は無い
    let g = got(&http_in(vec![request_modifier(each_once())]), "/", false);
    assert_eq!(g.request, changed());
    assert_eq!(g.response, untouched());
}

/// 規則 `/a`（フィルタは `filter` のバイト列）と、フィルタの無い規則 `/n` を持つ inbound のルート 1 本
fn inbound_two_rules(filter: Vec<u8>) -> p::Server {
    let rule = |path: &str, filters: Vec<Bytes>| p::InboundHttpRule {
        matches: p::leaves(&[prefix(path)]),
        filters,
    };
    let route = p::InboundHttpRoute {
        metadata: Some(p::Metadata {
            kind: Some(p::metadata::Kind::Default("u5c".into())),
        }),
        rules: vec![rule("/a", vec![filter.into()]), rule("/n", Vec::new())],
        ..Default::default()
    };
    p::Server {
        protocol: Some(p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Http1(p::InboundHttp {
                routes: vec![route],
            })),
        }),
        ..server(false, vec![], vec![authz(None)])
    }
}

/// 番号 4（outbound の `response_header_modifier`）は inbound の proto に無い。中身が空でも、ヘッダの操作として読めても、
/// その規則だけを 500 にする
// F-431
#[test]
fn f431_u5c_an_inbound_filter_number_4_closes_its_rule_only() {
    let empty = vec![0x22, 0x00];
    let readable = response_modifier(each_once()).encode_to_vec();
    for filter in [empty, readable] {
        let srv = inbound_two_rules(filter);
        let cfg = Config::for_test("deny");
        let t = InPort {
            cfg: ArcSwapOption::empty(),
        };
        assert!(apply_inbound(&cfg, 80, &t, &srv), "not counted as closed");
        let (_, notes) = collect_notes(|| translate_inbound(&cfg, 80, &srv));
        assert_eq!(
            notes.closed_summary().as_deref(),
            Some("route \"u5c\": the kind of filters[0] cannot be read; this rule answers 500")
        );
        let hcm = t.cfg.load_full().expect("stored").hcm.clone();
        let RouteRef::Inline(table) = &hcm.routes else {
            panic!("an inline table");
        };
        assert!(table
            .vhosts
            .iter()
            .flat_map(|v| v.routes.iter())
            .all(|r| r.response_ops.is_empty()));
        let c = conn::ctx(
            hcm.clone(),
            Direction::Inbound,
            "10.0.0.5:80".parse().unwrap(),
            "10.1.2.3:4000".parse().unwrap(),
            None,
        );
        assert_eq!(exchange(&c, "/a", false).err(), Some((500, None)));
        assert_eq!(got(&c, "/n", false).request, untouched());
    }
}

#[test]
fn b1272_grpc_rule_headers_apply_to_requests() {
    let filters = || vec![grpc_modifier(each_once())];
    for c in [
        grpc_out(filters(), vec![(to(1, &[]), 1)]),
        grpc_in(filters()),
    ] {
        let g = got(&c, "/s/M", true);
        assert_eq!(g.request, changed());
        assert_eq!(g.response, untouched());
        // 隣の規則には当たらない
        assert_eq!(got(&c, "/s/N", true).request, untouched());
    }
}

#[test]
fn b1272_backend_headers_apply_with_one_backend() {
    let c = http_out(Vec::new(), vec![(to(1, &both_sides()), 1)]);
    let g = got(&c, "/", false);
    assert_eq!(g.request, changed());
    assert_eq!(g.response, changed());
    assert!(!g.single);

    let filters = [grpc_modifier(each_once()).encode_to_vec()];
    let c = grpc_out(Vec::new(), vec![(to(1, &filters), 1)]);
    assert_eq!(got(&c, "/s/M", true).request, changed());

    // 操作の無いルートは 1 本の形のまま
    let c = http_out(Vec::new(), vec![(to(1, &[]), 1)]);
    let g = got(&c, "/", false);
    assert!(g.single);
    assert_eq!(g.request, untouched());
    assert_eq!(g.response, untouched());
}

/// backendRef ごとに違う値を足すフィルタ
fn marked(value: &str) -> Vec<Vec<u8>> {
    let m = ops(&[], &[("x-t-from", value)], &[]);
    vec![
        request_modifier(m.clone()).encode_to_vec(),
        response_modifier(m).encode_to_vec(),
    ]
}

/// 選んだ宛先の操作だけが、要求と応答に当たっている
fn assert_own(g: &Got) -> String {
    let value = match &g.cluster {
        c if *c == cluster_of(1) => "one",
        c if *c == cluster_of(2) => "two",
        c => panic!("unexpected cluster {c}"),
    };
    let mut want = untouched();
    want.push(format!("x-t-from={value}"));
    want.sort();
    assert_eq!(g.request, want);
    assert_eq!(g.response, want);
    g.cluster.clone()
}

#[test]
fn b1272_only_the_chosen_backend_headers_apply() {
    let c = http_out(
        Vec::new(),
        vec![(to(1, &marked("one")), 1), (to(2, &marked("two")), 1)],
    );
    let seen: BTreeSet<String> = (0..200).map(|_| assert_own(&got(&c, "/", false))).collect();
    assert_eq!(seen.len(), 2);
}

#[test]
fn b1272_backend_headers_apply_among_failing_backends() {
    let invalid = backend(None, &[]);
    let c = http_out(
        Vec::new(),
        vec![
            (to(1, &marked("one")), 1),
            (invalid, 1),
            (to(2, &marked("two")), 1),
        ],
    );
    let mut seen = BTreeSet::new();
    for _ in 0..300 {
        match exchange(&c, "/", false) {
            Ok(g) => seen.insert(assert_own(&g)),
            Err(e) => {
                assert_eq!(e, (500, None));
                seen.insert("failed".to_string())
            }
        };
    }
    assert_eq!(seen.len(), 3, "{seen:?}");
}

/// 同じ名前が add・set・remove の 2 つ以上に在る組（大文字小文字の違う書き方も）
fn overlapping() -> p::HeaderModifier {
    ops(
        &[
            ("X-T-AR", "added"),
            ("x-t-sr", "added"),
            ("X-T-As", "added"),
        ],
        &[("x-t-SR", "set"), ("x-t-as", "set")],
        &["x-t-ar", "X-T-SR"],
    )
}

#[test]
fn b1272_operations_apply_in_the_proto_order() {
    let before: Vec<(Bytes, Bytes)> = ["x-t-ar", "x-t-sr", "x-t-as"]
        .iter()
        .map(|n| (Bytes::from_static(n.as_bytes()), Bytes::from_static(b"old")))
        .collect();
    let applied = |o: &HeaderOps| {
        let mut h = before.clone();
        o.apply(&mut h);
        mine(&h)
    };
    // add → set → remove: remove に在る名前は残らず、set は add した値も置き換える
    let o = header_ops("request_header_modifier", &overlapping()).unwrap();
    assert_eq!(applied(&o), list(&["x-t-as=set"]));

    // 後のフィルタの削除は、先のフィルタの足し込みにも効く
    let c = http_out(
        vec![
            request_modifier(ops(&[("x-t-a", "added")], &[("x-t-n", "set")], &[])),
            request_modifier(ops(&[], &[], &["X-T-A", "x-t-n"])),
        ],
        vec![(to(1, &[]), 1)],
    );
    assert_eq!(
        got(&c, "/", false).request,
        list(&["x-t-keep=old", "x-t-r=old", "x-t-s=old"])
    );

    // backendRef の段の要求と応答も同じ順
    let m = ops(
        &[("x-t-a", "added"), ("x-t-s", "added")],
        &[("X-T-S", "set"), ("x-t-r", "set")],
        &["X-t-A", "x-t-r"],
    );
    let filters = [
        request_modifier(m.clone()).encode_to_vec(),
        response_modifier(m).encode_to_vec(),
    ];
    let c = http_out(Vec::new(), vec![(to(1, &filters), 1)]);
    let g = got(&c, "/", false);
    let want = list(&["x-t-keep=old", "x-t-s=set"]);
    assert_eq!(g.request, want);
    assert_eq!(g.response, want);
}

#[test]
fn b1272_an_unusable_grpc_filter_closes_only_its_rule() {
    let bad = || vec![grpc_modifier(ops(&[], &[("Host", "b.test")], &[]))];
    for c in [grpc_out(bad(), vec![(to(1, &[]), 1)]), grpc_in(bad())] {
        assert_eq!(exchange(&c, "/s/M", true).err(), Some((500, Some(2))));
        assert_eq!(got(&c, "/s/N", true).request, untouched());
    }
}

#[test]
fn b1272_a_backend_filter_that_cannot_be_applied_fails_its_share() {
    let redirect = p::HttpFilter {
        kind: Some(p::http_filter::Kind::Redirect(p::RequestRedirect {
            host: "b.test".into(),
            ..Default::default()
        })),
    };
    let unusable = request_modifier(ops(&[("Host", "b.test")], &[], &[]));
    for filter in [redirect, unusable] {
        let c = http_out(Vec::new(), vec![(to(1, &[filter.encode_to_vec()]), 1)]);
        assert_eq!(
            exchange(&c, "/", false).err(),
            Some((500, None)),
            "{filter:?}"
        );
    }
    let unusable = grpc_modifier(ops(&[], &[("Host", "b.test")], &[])).encode_to_vec();
    let c = grpc_out(Vec::new(), vec![(to(1, &[unusable]), 1)]);
    assert_eq!(exchange(&c, "/s/M", true).err(), Some((500, Some(2))));
}
