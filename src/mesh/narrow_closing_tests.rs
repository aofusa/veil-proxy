//! 読めない安全上の設定を、当たる要求だけ閉じる事の試験（F-431 の U4-1。B-1275・B-1276・B-1028）。設定のバイト列（`proto` に
//! 無い欄も送れる）から受け口・ルート表・認可を変換し、実際の要求の応答のステータスで見る

use super::httpcore::collect_notes;
use super::l7::ConnCtx;
use super::model::*;
use super::route_condition_tests::{cat, f, n, no_runtime, prefix};
use super::state::Registry;
use super::testing::{self, Opts};
use super::wire::{self, Unreads};
use super::xds::{proto as p, rbac, translate};
use prost::Message as _;
use std::sync::Arc;

const T_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC";
const T_NET_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.network.rbac.v3.RBAC";
const T_ROUTE_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBACPerRoute";

/// 200 を直接返すルート。`m` は `RouteMatch`、`more` は `Route` の欄
fn route(name: &str, m: &[u8], more: Vec<u8>) -> Vec<u8> {
    f(3, cat(&[f(14, name), f(1, m), f(7, n(1, 200)), more]))
}

/// ドメインが名前と同じ仮想ホスト（`more` は `VirtualHost` の欄）
fn vhost(name: &str, more: &[Vec<u8>]) -> Vec<u8> {
    f(2, cat(&[f(1, name), f(2, name), more.concat()]))
}

fn any(url: &str, value: &[u8]) -> Vec<u8> {
    cat(&[f(1, url), f(2, value)])
}

/// map の項（値はメッセージ）
fn entry(key: &str, value: &[u8]) -> Vec<u8> {
    cat(&[f(1, key), f(2, value)])
}

/// 変換の結果と、閉じた理由（NACK の文）・走査の指摘
struct Built<T> {
    got: T,
    closed: Option<String>,
    found: Unreads,
}

fn build<T>(convert: impl FnOnce() -> T) -> Built<T> {
    let ((got, notes), found) = wire::collect(|| collect_notes(convert));
    Built {
        got,
        closed: notes.closed_summary(),
        found,
    }
}

/// HTTP の鎖 1 つ（HCM の欄 `hcm`）の受け口。鎖が閉じていれば `None`
fn http_chain(hcm: &[u8]) -> Built<Option<Arc<HttpCm>>> {
    let filter = cat(&[
        f(1, "envoy.filters.network.http_connection_manager"),
        f(4, any(p::T_HCM, hcm)),
    ]);
    let socket = cat(&[f(2, "0.0.0.0"), n(3, 41275)]);
    let l = cat(&[f(1, "l"), f(2, f(1, socket)), f(3, f(3, filter))]);
    let (l, mut found) = wire::decode_lossy::<p::Listener>(&l).unwrap();
    build(|| {
        let l = translate::listener_with(&l, &mut found, &mut Registry::default())
            .expect("the listener is applied");
        match &l.chains[0].action {
            ChainAction::Http(h) => Some(h.clone()),
            _ => None,
        }
    })
}

/// RDS の表と、受け口のインラインの表（同じ `RouteConfiguration` から）
fn tables(rc: &[u8]) -> [(&'static str, Built<Arc<RouteTable>>); 2] {
    let (decoded, mut found) = wire::decode_lossy::<p::RouteConfiguration>(rc).unwrap();
    let rds = build(|| {
        let t = translate::route_table_with(&decoded, &mut found, &mut Registry::default());
        Arc::new(t.expect("the table is applied"))
    });
    let h = http_chain(&f(4, rc));
    let inline = Built {
        got: match &h.got.as_ref().expect("the chain is not closed").routes {
            RouteRef::Inline(t) => t.clone(),
            RouteRef::Rds(_) => unreachable!(),
        },
        closed: h.closed,
        found: h.found,
    };
    [("RDS", rds), ("inline", inline)]
}

/// ホスト・パス・ヘッダの行（CRLF で終える）
type Req = (&'static str, &'static str, &'static str);

/// 要求を 1 つずつ別の接続で送ったときのステータス
async fn statuses(filters: Vec<HttpFilterCfg>, t: &Arc<RouteTable>, reqs: &[Req]) -> Vec<u16> {
    let mut m = testing::mesh(Opts {
        filters,
        direct: Some((200, b"")),
        ..Opts::default()
    });
    let ctx: &mut ConnCtx = Arc::get_mut(&mut m.ctx).unwrap();
    Arc::get_mut(&mut ctx.hcm).unwrap().routes = RouteRef::Inline(t.clone());
    let mut out = Vec::new();
    for (host, path, headers) in reqs {
        let r = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\n{headers}\r\n").into_bytes();
        out.push(testing::h1_exchange(&m.ctx, &[Box::leak(r.into_boxed_slice())]).await[0].status);
    }
    out
}

// ---------------------------------------------------------------------------
// ルート
// ---------------------------------------------------------------------------

const HOSTS: &[Req] = &[
    ("svc", "/one", ""),
    ("svc", "/two", ""),
    ("svc", "/three", ""),
    ("other", "/two", ""),
];

/// 一致の条件を読めないルートより前は生き、そのルートと後ろは 500、ほかの仮想ホストは通る（RDS とインラインで同じ）。後ろの
/// ルートへ落とすと、別の行き先・別の認可になる
// B-1275
#[test]
fn f431_u4_1_unreadable_condition_closes_only_what_may_match_it() {
    if no_runtime() {
        return;
    }
    let with = |c: Vec<u8>| cat(&[prefix("/two"), c]);
    let cases = [
        ("tls_context", with(f(11, ""))),
        ("cookies", with(f(17, ""))),
        ("invalid regex", f(10, f(2, "("))),
        ("runtime_fraction", with(f(9, f(2, "key")))),
        ("query parameter", with(f(7, f(1, "q")))),
        (
            "QueryParameterMatcher.9",
            with(f(7, cat(&[f(1, "q"), f(9, "")]))),
        ),
        ("query parameter", with(f(7, cat(&[f(1, "q"), n(6, 0)])))),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, m) in cases {
            let rc = cat(&[
                f(1, "rc"),
                vhost(
                    "svc",
                    &[
                        route("r1", &prefix("/one"), Vec::new()),
                        route("r2", &m, Vec::new()),
                        route("r3", &prefix("/"), Vec::new()),
                    ],
                ),
                vhost("other", &[route("r", &prefix("/"), Vec::new())]),
            ]);
            for (kind, t) in tables(&rc) {
                let why = t.closed.unwrap_or_default();
                if ![what, "vhost svc: ", "route r2[1]: "]
                    .iter()
                    .all(|s| why.contains(s))
                {
                    wrong.push(format!("{kind} {what}: unclear reason: {why}"));
                }
                let got = statuses(Vec::new(), &t.got, HOSTS).await;
                if got != [200, 500, 500, 200] {
                    wrong.push(format!("{kind} {what}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 仮想ホストの直下を読めなければ、その仮想ホストだけを全部閉じる（表は断らない）
#[test]
fn f431_u4_1_unreadable_virtual_host_closes_only_its_routes() {
    if no_runtime() {
        return;
    }
    let rbac = f(
        15,
        entry("envoy.filters.http.rbac", &any(T_ROUTE_RBAC, b"")),
    );
    let cases = [
        ("EXTERNAL_ONLY", n(4, 1)),
        ("VirtualHost.require_tls = 9", n(4, 9)),
        ("typed_per_filter_config", rbac),
        // `request_headers_to_add` の `append_action`
        ("unknown append_action 4", f(7, header_option(n(3, 4)))),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, more) in cases {
            let one = route("r1", &prefix("/one"), Vec::new());
            let rest = route("r2", &prefix("/"), Vec::new());
            let rc = cat(&[
                f(1, "rc"),
                vhost("svc", &[one, rest.clone(), more]),
                vhost("other", &[rest]),
            ]);
            for (kind, t) in tables(&rc) {
                let why = t.closed.unwrap_or_default();
                if !why.contains(what) || !why.contains("vhost svc: ") {
                    wrong.push(format!("{kind} {what}: unclear reason: {why}"));
                }
                let got = statuses(Vec::new(), &t.got, HOSTS).await;
                if got != [500, 500, 500, 200] {
                    wrong.push(format!("{kind} {what}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// `HeaderValueOption`（`x-a: v`）に欄を足した物
fn header_option(more: Vec<u8>) -> Vec<u8> {
    cat(&[f(1, cat(&[f(1, "x-a"), f(2, "v")])), more])
}

/// 動作・書き換え・フィルタの上書きを読めないルートは、そのルートだけを閉じる。ルート単位の認可（RBAC）も、知らない鍵も、
/// 黙って捨てない
// B-1028・B-1276
#[test]
fn f431_u4_1_unreadable_route_setting_closes_only_that_route() {
    if no_runtime() {
        return;
    }
    let filter = |key: &str, url: &str| f(13, entry(key, &any(url, b"")));
    let cases = [
        (
            "\"envoy.filters.http.rbac\"",
            filter("envoy.filters.http.rbac", T_ROUTE_RBAC),
        ),
        (
            "\"x.unknown\"",
            filter("x.unknown", "type.googleapis.com/x.Y"),
        ),
        ("unknown append_action 4", f(9, header_option(n(3, 4)))),
        ("unknown append_action -1", f(10, header_option(n(3, -1)))),
        ("an entry without a header", f(9, n(3, 2))),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, more) in cases {
            let rc = cat(&[
                f(1, "rc"),
                vhost(
                    "svc",
                    &[
                        route("r1", &prefix("/one"), Vec::new()),
                        route("r2", &prefix("/two"), more),
                        route("r3", &prefix("/"), Vec::new()),
                    ],
                ),
                vhost("other", &[route("r", &prefix("/"), Vec::new())]),
            ]);
            for (kind, t) in tables(&rc) {
                let why = t.closed.unwrap_or_default();
                if !why.contains(what) || !why.contains("route r2[1]: ") {
                    wrong.push(format!("{kind} {what}: unclear reason: {why}"));
                }
                let got = statuses(Vec::new(), &t.got, HOSTS).await;
                if got != [200, 500, 200, 200] {
                    wrong.push(format!("{kind} {what}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 読める `append_action`（0〜3）と、`cors`・`fault` の上書きは閉じない
#[test]
fn f431_u4_1_readable_route_settings_are_kept() {
    let cors = "type.googleapis.com/envoy.extensions.filters.http.cors.v3.CorsPolicy";
    let mut more = cat(&[
        f(13, entry("envoy.filters.http.cors", &any(cors, b""))),
        f(13, entry("envoy.filters.http.fault", &any(p::T_FAULT, b""))),
    ]);
    for action in 0..=3 {
        more.extend(f(9, header_option(n(3, action))));
    }
    let rc = vhost("svc", &[route("r", &prefix("/"), more)]);
    for (kind, t) in tables(&rc) {
        assert_eq!(t.closed, None, "{kind}");
        let ops = &t.got.vhosts[0].routes[0].request_ops;
        let actions: Vec<_> = ops.add.iter().map(|a| a.action).collect();
        assert!(
            matches!(
                actions[..],
                [
                    AppendAction::Append,
                    AppendAction::AddIfAbsent,
                    AppendAction::Overwrite,
                    AppendAction::OverwriteIfExists
                ]
            ),
            "{kind}: {actions:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 認可
// ---------------------------------------------------------------------------

const ALLOW: i64 = 0;
const DENY: i64 = 1;

/// `Permission.uri_template`（13）
fn uri_template() -> Vec<u8> {
    f(
        13,
        cat(&[f(1, "x"), f(2, any("type.googleapis.com/x.Y", b""))]),
    )
}

/// `Permission.url_path` の完全一致
fn path(v: &str) -> Vec<u8> {
    f(10, f(1, f(1, v)))
}

/// `any: true`（permission と principal）
fn anyone() -> Vec<u8> {
    n(3, 1)
}

/// `Rbac`。ポリシーは (名前, permission の並び, principal)
fn rules(action: i64, policies: &[(&str, &[Vec<u8>], Vec<u8>)]) -> Vec<u8> {
    let mut out = n(1, action);
    for (name, permissions, principal) in policies {
        let mut policy: Vec<u8> = permissions.iter().flat_map(|x| f(1, x)).collect();
        policy.extend(f(2, principal));
        out.extend(f(2, entry(name, &policy)));
    }
    out
}

/// `RBAC` フィルタ（`filter` はその欄）の在る受け口。鎖が閉じていれば、フィルタは `None`
fn authz(filter: &[u8]) -> Built<Option<Vec<HttpFilterCfg>>> {
    let rbac = cat(&[f(1, "envoy.filters.http.rbac"), f(4, any(T_RBAC, filter))]);
    let b = http_chain(&cat(&[f(3, f(2, "rds")), f(5, rbac)]));
    let filters = b.got.map(|h| {
        h.filters
            .iter()
            .map(|f| match f {
                HttpFilterCfg::Rbac(r) => HttpFilterCfg::Rbac(r.clone()),
                _ => unreachable!(),
            })
            .collect()
    });
    Built {
        got: filters,
        closed: b.closed,
        found: b.found,
    }
}

fn open_table() -> Arc<RouteTable> {
    let rc = f(2, cat(&[f(2, "*"), route("r", &prefix("/"), Vec::new())]));
    let rc = p::RouteConfiguration::decode(&rc[..]).unwrap();
    Arc::new(translate::route_table(&rc, &mut Registry::default()).unwrap())
}

/// 2 つのポリシーの片方だけを読めない時、読める方は今までどおり効き、読めない方は、その主体に当たる要求だけを断る側になる
/// （ALLOW = 通さない・DENY = 断る。`not_rule` の下でも同じ）
#[test]
fn f431_u4_1_unreadable_rule_closes_alone() {
    if no_runtime() {
        return;
    }
    // (読めない permission, 文の語, 今も NACK になる〈値を読めない〉か)
    leaves_close_alone(vec![
        ("Permission.uri_template (13)", uri_template(), false),
        ("Permission.99", f(99, "x"), false),
        ("Permission.metadata (7)", f(7, ""), false),
        ("invalid regex", f(10, f(1, f(5, f(2, "(")))), true),
        (
            "invalid CIDR prefix length 256",
            f(5, cat(&[f(1, "0.0.0.0"), f(2, n(1, 256))])),
            true,
        ),
        (
            "empty destination_port_range",
            f(11, cat(&[n(1, 80), n(2, 80)])),
            true,
        ),
        ("or_rules without a member", f(2, ""), true),
    ]);
}

/// 読む枝の葉の中の、断る欄（宣言の無い番号を含む）も、その葉だけを閉じる
#[test]
fn f431_u4_3_unreadable_field_in_a_leaf_closes_alone() {
    if no_runtime() {
        return;
    }
    let x_a = |more: Vec<u8>| f(4, cat(&[f(1, "x-a"), n(7, 1), more]));
    leaves_close_alone(vec![
        ("HeaderMatcher.99", x_a(f(99, "x")), false),
        (
            "StringMatcher.99",
            f(10, f(1, cat(&[f(1, "/never"), f(99, "x")]))),
            false,
        ),
        (
            "PathMatcher.99",
            f(10, cat(&[f(1, f(1, "/never")), f(99, "x")])),
            false,
        ),
        (
            "CidrRange.99",
            f(5, cat(&[f(1, "192.0.2.1"), f(99, "x")])),
            false,
        ),
        // 集まりの直下の欄は、その集まりを閉じる
        (
            "Set.99",
            f(2, cat(&[f(1, path("/never")), f(99, "x")])),
            false,
        ),
        // 集まりの中の葉は、その葉だけ
        (
            "HeaderMatcher.99",
            f(2, cat(&[f(1, path("/never")), f(1, x_a(f(99, "x")))])),
            false,
        ),
    ]);
}

/// 集まり（`or_rules`）の中の 1 つの葉を閉じても、隣の葉は効く。ポリシーの直下の断る欄（`cel_config`）は、そのポリシーだけ
#[test]
fn f431_u4_3_neighbours_of_a_closed_rule_are_kept() {
    if no_runtime() {
        return;
    }
    let unread = f(4, cat(&[f(1, "x-a"), n(7, 1), f(99, "x")]));
    let either = f(2, cat(&[f(1, unread), f(1, path("/one"))]));
    let policies = move |action: i64| {
        let policy = |name: &str, body: Vec<u8>| f(2, entry(name, &body));
        cat(&[
            n(1, action),
            policy("either", cat(&[f(1, &either), f(2, anyone())])),
            policy("cel", cat(&[f(1, path("/two")), f(2, anyone()), f(5, "x")])),
            policy("plain", cat(&[f(1, path("/three")), f(2, anyone())])),
        ])
    };
    let reqs: &[Req] = &[
        ("svc", "/one", ""),
        ("svc", "/two", ""),
        ("svc", "/three", ""),
    ];
    crate::runtime::block_on(async move {
        let b = authz(&f(1, policies(ALLOW)));
        let told = b.found.closed.join("; ");
        assert!(
            told.contains("policy \"either\": HeaderMatcher.99")
                && told.contains("policy \"cel\": Policy.cel_config (5)")
                && !told.contains("plain"),
            "{told}"
        );
        // どちらも宣言の無い番号で受け口を残す理由にしない: 葉の中の番号と、宣言の在る番号
        assert!(b.found.keep.is_empty(), "{:?}", b.found.keep);
        let got = statuses(b.got.expect("open"), &open_table(), reqs).await;
        assert_eq!(got, [200, 403, 200]);
        let b = authz(&f(1, policies(DENY)));
        let got = statuses(b.got.expect("open"), &open_table(), reqs).await;
        assert_eq!(got, [403, 403, 403]);
    });
}

/// [`f431_u4_1_unreadable_rule_closes_alone`] の形で、読めない permission（`(文の語, 葉, NACK になるか)`）ごとに確かめる
fn leaves_close_alone(leaves: Vec<(&'static str, Vec<u8>, bool)>) {
    // `Principal.header` の `x-a` が在る事
    let x_a = || f(6, cat(&[f(1, "x-a"), n(7, 1)]));
    let reqs: &[Req] = &[
        ("svc", "/ok", ""),
        ("svc", "/other", ""),
        ("svc", "/other", "x-a: 1\r\n"),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, leaf, nacked) in leaves {
            for (negated, leaf) in [(false, leaf.clone()), (true, f(8, leaf))] {
                for (action, want, effect) in [
                    (ALLOW, [200, 403, 403], "never matches (ALLOW)"),
                    (DENY, [403, 200, 403], "always matches (DENY)"),
                ] {
                    let r = rules(
                        action,
                        &[
                            ("readable", &[path("/ok")], anyone()),
                            ("unreadable", std::slice::from_ref(&leaf), x_a()),
                        ],
                    );
                    let case = format!("{what} negated={negated} action={action}");
                    let b = authz(&f(1, r));
                    let Some(filters) = b.got else {
                        wrong.push(format!("{case}: the chain is closed: {:?}", b.closed));
                        continue;
                    };
                    let got = statuses(filters, &open_table(), reqs).await;
                    if got != want {
                        wrong.push(format!("{case}: {got:?}"));
                    }
                    let told = if nacked {
                        b.closed.unwrap_or_default()
                    } else {
                        assert_eq!(b.closed, None, "{case}");
                        b.found.closed.join("; ")
                    };
                    if !(told.contains("policy \"unreadable\": ")
                        && told.contains(what)
                        && told.contains(effect))
                        || told.contains("\"readable\"")
                    {
                        wrong.push(format!("{case}: unclear: {told}"));
                    }
                    assert!(b.found.refused.is_empty() && b.found.to_close.is_empty());
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 1 つの規則のパスの並びの片方だけが `uri_template`（AuthorizationPolicy の `paths` に `{*}` が在る形）なら、もう片方の
/// パスは生きる。文は 1 つで、鍵の名前と向きが入る
#[test]
fn f431_u4_1_path_template_keeps_the_other_paths() {
    if no_runtime() {
        return;
    }
    let paths = f(2, cat(&[f(1, path("/echo")), f(1, uri_template())]));
    let b = authz(&f(1, rules(ALLOW, &[("ns[a]", &[paths], anyone())])));
    assert_eq!(b.closed, None);
    assert_eq!(
        b.found.closed,
        ["policy \"ns[a]\": Permission.uri_template (13): the rule never matches (ALLOW)"]
    );
    crate::runtime::block_on(async move {
        let reqs = [("svc", "/echo", ""), ("svc", "/a/x/b", "")];
        let got = statuses(b.got.expect("open"), &open_table(), &reqs).await;
        assert_eq!(got, [200, 403]);
    });
}

/// `{*}` を 65 本書いても、鎖は閉じず、65 個の葉が閉じる（断る欄の数の上限に当てない）
#[test]
fn f431_u4_1_many_path_templates_do_not_close_the_chain() {
    let templates: Vec<Vec<u8>> = (0..65).map(|_| uri_template()).collect();
    let one = authz(&f(1, rules(ALLOW, &[("p", &templates, anyone())])));
    let filters = one.got.expect("the chain is open");
    let [HttpFilterCfg::Rbac(r)] = &filters[..] else {
        panic!("not one filter")
    };
    let permissions = &r.policies[0].1.permissions;
    assert_eq!(permissions.len(), 65);
    for x in permissions {
        assert!(
            matches!(x, RbacPermission::Not(a) if matches!(**a, RbacPermission::Any)),
            "{x:?}"
        );
    }
    assert_eq!((one.found.closed.len(), one.found.more_closed), (1, 0));

    // ポリシーが 65 個でも同じ。文は 64 個まで残り、残りは数
    let names: Vec<String> = (0..65).map(|i| format!("p{i:02}")).collect();
    let leaf = [uri_template()];
    let policies: Vec<(&str, &[Vec<u8>], Vec<u8>)> = names
        .iter()
        .map(|n| (n.as_str(), &leaf[..], anyone()))
        .collect();
    let many = authz(&f(1, rules(ALLOW, &policies)));
    assert!(many.got.is_some(), "{:?}", many.closed);
    assert_eq!((many.found.closed.len(), many.found.more_closed), (64, 1));
}

/// 読める枝と読めない枝の両方を持つ葉は、読める枝だけで動かさず、鎖を閉じる。中身の無い葉（それ自体は閉じる）を並べても、
/// 数が合ってしまわない
#[test]
fn f431_u4_1_more_hits_than_closed_rules_close_the_chain() {
    let both = cat(&[uri_template(), anyone()]);
    let empty = Vec::new();
    for (what, permissions) in [
        ("both", vec![both.clone()]),
        ("both and an empty one", vec![both.clone(), empty.clone()]),
        ("both, next to a template", vec![both, uri_template()]),
    ] {
        let b = authz(&f(1, rules(ALLOW, &[("p", &permissions, anyone())])));
        assert!(b.got.is_none(), "{what}: open");
        let why = b.closed.expect("reported");
        assert!(
            why.contains("Permission.uri_template (13)"),
            "{what}: {why}"
        );
    }
    let b = authz(&f(1, rules(ALLOW, &[("p", &[empty], anyone())])));
    assert!(b.got.is_some(), "{:?}", b.closed);
    assert!(
        b.found.closed[0].contains("1 unsupported rule(s): each never matches (ALLOW)"),
        "{:?}",
        b.found.closed
    );
}

/// 判定だけの規則（dry-run）の読めない欄は警告だけで、鎖も閉じず、閉じた所の一覧にも入れない
#[test]
fn f431_u4_1_dry_run_rules_only_warn() {
    let shadow = || f(2, rules(DENY, &[("dry", &[uri_template()], anyone())]));
    let live = f(1, rules(ALLOW, &[("live", &[anyone()], anyone())]));
    for (what, filter) in [("alone", shadow()), ("with rules", cat(&[live, shadow()]))] {
        let b = authz(&filter);
        assert!(b.got.is_some(), "{what}: {:?}", b.closed);
        assert_eq!(b.closed, None, "{what}");
        assert_eq!(b.found.closed, Vec::<String>::new(), "{what}");
        let warned: Vec<String> = b.found.warned.iter().map(|u| u.kind()).collect();
        assert_eq!(warned, ["Permission.uri_template (13)"], "{what}");
    }
}

/// 知らない `action` を ALLOW と読まない
// B-1032
#[test]
fn f431_u4_1_unknown_rbac_action_closes_the_chain() {
    let b = authz(&f(1, rules(3, &[("p", &[anyone()], anyone())])));
    assert!(b.got.is_none());
    assert!(b.closed.unwrap().contains("unknown RBAC action 3"));
}

/// waypoint の相手の ID（`io.istio.peer_principal`）の、文字列でない照合を「ID が在れば誰でも」と読まない
// B-1032
#[test]
fn f431_u4_1_peer_principal_without_a_string_match_is_closed() {
    if no_runtime() {
        return;
    }
    // `address_match`（3）
    let id = f(12, cat(&[f(1, "io.istio.peer_principal"), f(3, "")]));
    let not_id = f(8, &id);
    crate::runtime::block_on(async move {
        for id in [id, not_id] {
            for (action, effect) in [(ALLOW, "never"), (DENY, "always")] {
                let b = authz(&f(1, rules(action, &[("p", &[anyone()], id.clone())])));
                assert!(
                    b.found.closed[0].contains("Principal.filter_state (12)")
                        && b.found.closed[0].contains(effect),
                    "{:?}",
                    b.found.closed
                );
                let reqs = [("svc", "/", "")];
                let got = statuses(b.got.expect("open"), &open_table(), &reqs).await;
                assert_eq!(got, [403], "action {action}");
            }
        }
    });
}

/// 復号できない設定の理由に、元の文が残る
#[test]
fn f431_u4_1_reasons_keep_the_original_text() {
    let b = authz(&[0x08]);
    assert!(b.got.is_none());
    let why = b.closed.unwrap();
    assert!(
        why.contains("invalid RBAC (http): cannot decode RbacFilterHttp: "),
        "{why}"
    );
    let b = http_chain(&[0x08]);
    let why = b.closed.unwrap();
    assert!(
        why.contains("invalid HttpConnectionManager: cannot decode HttpConnectionManager: "),
        "{why}"
    );
}

/// 知らない種類の JWT の要件を「検証しなくてよい」と読まない（鎖を閉じる）。鍵がインラインでないプロバイダは、トークンを全部
/// 断るまま当てて、理由を残す
// B-1032
#[test]
fn f431_u4_1_unreadable_jwt_requirement_closes_the_chain() {
    // (要件, `local_jwks` を付けるか)
    let build = |requirement: Vec<u8>, keys: bool| {
        let jwks = if keys {
            f(4, f(3, "{\"keys\":[]}"))
        } else {
            Vec::new()
        };
        let provider = cat(&[f(1, "issuer"), jwks]);
        let rule = cat(&[f(1, prefix("/")), f(2, requirement)]);
        let jwt = cat(&[f(1, entry("p", &provider)), f(2, rule)]);
        let filter = cat(&[
            f(1, "envoy.filters.http.jwt_authn"),
            f(4, any(super::jwt::T_JWT, &jwt)),
        ]);
        http_chain(&cat(&[f(3, f(2, "rds")), f(5, filter)]))
    };
    for (unknown, reason) in [
        (Vec::new(), "jwt requirement without a supported type"),
        (f(99, ""), "JwtRequirement.99"),
    ] {
        let b = build(unknown, true);
        assert!(b.got.is_none());
        let why = b.closed.expect("reported");
        assert!(why.contains(reason), "{why}");
    }
    let b = build(f(1, "p"), true);
    assert!(b.got.is_some() && b.closed.is_none(), "{:?}", b.closed);
    let b = build(f(1, "p"), false);
    assert!(b.got.is_some());
    assert!(b
        .closed
        .expect("reported")
        .contains("local_jwks is not inline"));
}

/// 送り方の無い一致の項（`transport_socket_matches`）を平文と読まない
// B-1032
#[test]
fn f431_u4_1_socket_match_without_a_socket_is_refused() {
    let c = cat(&[f(1, "c"), f(43, f(1, "tlsMode-istio"))]);
    let c = p::Cluster::decode(&c[..]).unwrap();
    let e = translate::cluster(&c).expect_err("refused");
    assert!(e.contains("without a transport_socket"), "{e}");
}

// ---------------------------------------------------------------------------
// principal・network RBAC・入れ子・ポートの範囲
// ---------------------------------------------------------------------------

/// 型に無い principal の枝（13・14・知らない番号）も、葉だけを安全な側へ閉じる（`not_id` の下でも同じ向き）
#[test]
fn f431_u4_1b_unknown_principal_branches_close_alone() {
    if no_runtime() {
        return;
    }
    let leaves = [
        ("Principal.sourced_metadata (13)", f(13, "")),
        ("Principal.custom (14)", f(14, "")),
        ("Principal.99", f(99, "x")),
        // 読む枝の中の断る欄
        (
            "Authenticated.99",
            f(4, cat(&[f(2, f(1, "nobody")), f(99, "x")])),
        ),
        (
            "FilterStateMatcher.address_match (3)",
            f(
                12,
                cat(&[f(1, "io.istio.peer_principal"), f(2, f(1, "x")), f(3, "")]),
            ),
        ),
        (
            "HeaderMatcher.99",
            f(6, cat(&[f(1, "x-none"), n(7, 1), f(99, "x")])),
        ),
    ];
    let reqs: &[Req] = &[("svc", "/ok", ""), ("svc", "/other", ""), ("svc", "/x", "")];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, leaf) in leaves {
            for (negated, leaf) in [(false, leaf.clone()), (true, f(8, leaf))] {
                for (action, want, effect) in [
                    (ALLOW, [200, 403, 403], "never matches (ALLOW)"),
                    (DENY, [403, 403, 200], "always matches (DENY)"),
                ] {
                    let policy = |name: &str, permission: &str, principal: &[u8]| {
                        let body = cat(&[f(1, path(permission)), f(2, principal)]);
                        f(2, entry(name, &body))
                    };
                    let r = cat(&[
                        n(1, action),
                        policy("readable", "/ok", &anyone()),
                        policy("unreadable", "/other", &leaf),
                    ]);
                    let case = format!("{what} negated={negated} action={action}");
                    let b = authz(&f(1, r));
                    let Some(filters) = b.got else {
                        wrong.push(format!("{case}: the chain is closed: {:?}", b.closed));
                        continue;
                    };
                    let got = statuses(filters, &open_table(), reqs).await;
                    if got != want {
                        wrong.push(format!("{case}: {got:?}"));
                    }
                    let told = b.found.closed.join("; ");
                    if b.closed.is_some()
                        || !(told.contains("policy \"unreadable\": ")
                            && told.contains(what)
                            && told.contains(effect))
                    {
                        wrong.push(format!("{case}: unclear: {told} {:?}", b.closed));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// network RBAC と `tcp_proxy` の鎖 1 つの受け口（`rules` は `Rbac`）。鎖が閉じていれば `None`
fn tcp_chain(rules: &[u8]) -> Built<Option<Vec<Arc<RbacCfg>>>> {
    let rbac = cat(&[
        f(1, "envoy.filters.network.rbac"),
        f(4, any(T_NET_RBAC, &f(1, rules))),
    ]);
    let tcp = cat(&[f(1, "t"), f(2, "c")]);
    let tcp = cat(&[
        f(1, "envoy.filters.network.tcp_proxy"),
        f(4, any(p::T_TCP_PROXY, &tcp)),
    ]);
    let socket = cat(&[f(2, "0.0.0.0"), n(3, 41275)]);
    let chain = cat(&[f(3, rbac), f(3, tcp)]);
    let l = cat(&[f(1, "l"), f(2, f(1, socket)), f(3, chain)]);
    let l = p::Listener::decode(&l[..]).unwrap();
    build(|| {
        let l = translate::listener(&l, &mut Registry::default()).expect("the listener is applied");
        match &l.chains[0].action {
            ChainAction::Tcp(t) => Some(t.rbac.clone()),
            _ => None,
        }
    })
}

/// TCP の接続（宛先のポート `port`）を、全部の RBAC が通すか
fn tcp_allows(cfgs: &[Arc<RbacCfg>], port: u16) -> bool {
    let header = |_: &str| None;
    let md = |_: &str, _: &[String]| None;
    let ip = std::net::IpAddr::from([10, 0, 0, 2]);
    let input = rbac::RbacInput {
        header: &header,
        path: b"",
        dst: Some(std::net::SocketAddr::from(([10, 0, 0, 1], port))),
        sni: None,
        principal: None,
        direct_remote: Some(ip),
        remote: Ok(ip),
        metadata: &md,
        http: false,
    };
    cfgs.iter().all(|c| rbac::allowed(c, &input) == Ok(true))
}

/// TCP の鎖の認可も、読めない葉だけを閉じる。当たりが閉じた葉より多ければ、鎖を閉じる
#[test]
fn f431_u4_1b_network_rbac_closes_the_leaf_or_the_chain() {
    let dst_port = |p: i64| n(6, p);
    // permission が `p` で、principal が誰でも
    let policy = |name: &str, permission: &[u8], principal: &[u8]| {
        f(2, entry(name, &cat(&[f(1, permission), f(2, principal)])))
    };
    let and = |a: Vec<u8>, b: Vec<u8>| f(1, cat(&[f(1, a), f(1, b)]));
    for (what, permission, principal) in [
        (
            "Permission.uri_template (13)",
            and(dst_port(9000), uri_template()),
            anyone(),
        ),
        ("Principal.99", dst_port(9000), f(99, "x")),
    ] {
        for (action, want) in [(ALLOW, [true, false, false]), (DENY, [false, false, true])] {
            let r = cat(&[
                n(1, action),
                policy("readable", &dst_port(8080), &anyone()),
                policy("unreadable", &permission, &principal),
            ]);
            let b = tcp_chain(&r);
            let cfgs = b.got.unwrap_or_else(|| panic!("{what}: {:?}", b.closed));
            assert_eq!(b.closed, None, "{what}");
            assert!(b.found.closed[0].contains(what), "{:?}", b.found.closed);
            let got = [8080, 9000, 7000].map(|p| tcp_allows(&cfgs, p));
            assert_eq!(got, want, "{what} action={action}");
        }
    }

    let both = cat(&[uri_template(), anyone()]);
    let b = tcp_chain(&cat(&[n(1, ALLOW), policy("p", &both, &anyone())]));
    assert!(b.got.is_none());
    let why = b.closed.expect("reported");
    assert!(why.contains("Permission.uri_template (13)"), "{why}");
}

/// `and`・`or`・否定の入れ子の中の読めない葉も、安全な側へ閉じる（permission と principal）
#[test]
fn f431_u4_1b_nested_unreadable_rules_close_the_safe_way() {
    if no_runtime() {
        return;
    }
    let reqs: &[Req] = &[("svc", "/ok", ""), ("svc", "/other", "")];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        // パスの欄の番号（`Permission.url_path`・`Principal.url_path`）。`and`・`or`・`not`・読めない葉の番号は両方同じ
        for (side, path_tag) in [("permission", 10), ("principal", 9)] {
            let p = |v: &str| f(path_tag, f(1, f(1, v)));
            let leaf = || f(13, "");
            let set = |tag: u32, items: &[Vec<u8>]| {
                f(tag, items.iter().flat_map(|x| f(1, x)).collect::<Vec<u8>>())
            };
            let and = |items: &[Vec<u8>]| set(1, items);
            let or = |items: &[Vec<u8>]| set(2, items);
            let not = |x: Vec<u8>| f(8, x);
            // (式, ALLOW の応答, DENY の応答)
            let cases = [
                (and(&[anyone(), not(leaf())]), [403, 403], [403, 403]),
                (or(&[not(leaf()), p("/ok")]), [200, 403], [403, 403]),
                (not(not(leaf())), [403, 403], [403, 403]),
                (not(and(&[anyone(), not(leaf())])), [403, 403], [403, 403]),
                (and(&[p("/ok"), not(leaf())]), [403, 403], [403, 200]),
                (not(or(&[p("/ok"), leaf()])), [403, 403], [200, 403]),
                (and(&[not(p("/x")), leaf()]), [403, 403], [403, 403]),
            ];
            for (i, (expr, allow, deny)) in cases.into_iter().enumerate() {
                for (action, want) in [(ALLOW, allow), (DENY, deny)] {
                    let (permission, principal) = match side {
                        "permission" => (expr.clone(), anyone()),
                        _ => (anyone(), expr.clone()),
                    };
                    let case = format!("{side} case {i} action={action}");
                    let r = rules(action, &[("p", &[permission], principal)]);
                    let b = authz(&f(1, r));
                    let Some(filters) = b.got else {
                        wrong.push(format!("{case}: the chain is closed: {:?}", b.closed));
                        continue;
                    };
                    let got = statuses(filters, &open_table(), reqs).await;
                    if got != want {
                        wrong.push(format!("{case}: {got:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// ポートでない値の `destination_port`・`destination_port_range` は、16 ビットに切り詰めず、葉を閉じる。端の値は読む
// B-1291
#[test]
fn f431_u4_1b_destination_port_out_of_range_closes_the_rule() {
    let readable = [n(6, 65535), f(11, cat(&[n(1, 1), n(2, 65536)]))];
    for leaf in readable {
        let b = authz(&f(1, rules(ALLOW, &[("p", &[leaf], anyone())])));
        assert!(b.got.is_some());
        assert_eq!((b.closed, b.found.closed), (None, Vec::new()));
    }
    if no_runtime() {
        return;
    }
    leaves_close_alone(vec![
        ("invalid destination_port 65616", n(6, 65616), true),
        (
            "invalid destination_port_range 80..65537",
            f(11, cat(&[n(1, 80), n(2, 65537)])),
            true,
        ),
    ]);
}

// ---------------------------------------------------------------------------
// ルートの動作・受け口の一致・フィルタの上書き
// ---------------------------------------------------------------------------

/// 重み付きの宛先の知らない `append_action` と、`pattern` の無い `regex_rewrite` は、そのルートだけを閉じる
#[test]
fn f431_u4_1b_unreadable_forward_action_closes_only_that_route() {
    if no_runtime() {
        return;
    }
    // `WeightedCluster` の宛先 1 つ（重み 100。`more` は `ClusterWeight` の欄）
    let weighted = |more: Vec<u8>| f(3, f(1, cat(&[f(1, "c"), f(2, n(1, 100)), more])));
    let cases = [
        (
            "unknown append_action 4",
            weighted(f(4, header_option(n(3, 4)))),
        ),
        (
            "unknown append_action 4",
            weighted(f(5, header_option(n(3, 4)))),
        ),
        (
            "regex_rewrite without a pattern",
            cat(&[f(1, "c"), f(32, f(2, "x"))]),
        ),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, action) in cases {
            let forward = f(3, cat(&[f(14, "r2"), f(1, prefix("/two")), f(2, action)]));
            let rc = cat(&[
                f(1, "rc"),
                vhost(
                    "svc",
                    &[
                        route("r1", &prefix("/one"), Vec::new()),
                        forward,
                        route("r3", &prefix("/"), Vec::new()),
                    ],
                ),
                vhost("other", &[route("r", &prefix("/"), Vec::new())]),
            ]);
            for (kind, t) in tables(&rc) {
                let why = t.closed.unwrap_or_default();
                if !why.contains(what) || !why.contains("route r2[1]: ") {
                    wrong.push(format!("{kind} {what}: unclear reason: {why}"));
                }
                let got = statuses(Vec::new(), &t.got, HOSTS).await;
                if got != [200, 500, 200, 200] {
                    wrong.push(format!("{kind} {what}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// 受け口の鎖の一致の CIDR の桁が範囲の外なら、切り詰めずに受け口を断る
#[test]
fn f431_u4_1b_chain_match_cidr_out_of_range_refuses_the_listener() {
    // `FilterChainMatch.prefix_ranges`（3）・`source_prefix_ranges`（6）
    for (tag, address, len) in [(3, "10.0.0.0", 33), (6, "10.0.0.0", 256), (3, "::", 129)] {
        let listener = |len: i64| {
            let cidr = cat(&[f(1, address), f(2, n(1, len))]);
            let chain = f(1, f(tag, cidr));
            let socket = cat(&[f(2, "0.0.0.0"), n(3, 41275)]);
            let l = cat(&[f(1, "l"), f(2, f(1, socket)), f(3, chain)]);
            let l = p::Listener::decode(&l[..]).unwrap();
            build(|| translate::listener(&l, &mut Registry::default()))
                .got
                .map(|_| ())
        };
        let e = listener(len).expect_err("refused");
        assert!(
            e.contains(&format!("invalid CIDR prefix length {len}")),
            "{e}"
        );
        let max = if address == "::" { 128 } else { 32 };
        assert_eq!(listener(max), Ok(()));
    }
}

/// `cors`・`fault` のほかの鍵は、値が `FilterConfig` の包みで `is_optional` の時だけ読み飛ばし、ほかは置かれた段を閉じる
#[test]
fn f431_u4_1b_optional_route_override_is_skipped() {
    if no_runtime() {
        return;
    }
    const T_WRAPPER: &str = "type.googleapis.com/envoy.config.route.v3.FilterConfig";
    let key = "envoy.filters.http.rbac";
    let inner = || f(1, any(T_ROUTE_RBAC, b""));
    let wrapper = |fields: Vec<u8>| entry(key, &any(T_WRAPPER, &fields));
    let optional = wrapper(cat(&[inner(), n(2, 1)]));
    // (鍵と値の項, `/two` の応答)
    let cases = [
        ("optional", vec![optional.clone()], 200),
        ("not optional", vec![wrapper(inner())], 500),
        ("disabled", vec![wrapper(cat(&[inner(), n(3, 1)]))], 500),
        (
            "unreadable wrapper",
            vec![entry(key, &any(T_WRAPPER, &[0x08]))],
            500,
        ),
        (
            "optional beside a required one",
            vec![
                optional,
                entry("x.required", &any("type.googleapis.com/x.Y", b"")),
            ],
            500,
        ),
    ];
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, entries, two) in cases {
            // ルートの鍵は `Route` の 13、仮想ホストの鍵は `VirtualHost` の 15
            for (level, tag) in [("route", 13), ("virtual host", 15)] {
                let more: Vec<u8> = entries.iter().flat_map(|e| f(tag, e)).collect();
                let (on_route, on_host) = match level {
                    "route" => (more, Vec::new()),
                    _ => (Vec::new(), more),
                };
                let rc = cat(&[
                    f(1, "rc"),
                    vhost("svc", &[route("r", &prefix("/"), on_route), on_host]),
                ]);
                for (kind, t) in tables(&rc) {
                    let got = statuses(Vec::new(), &t.got, &[("svc", "/two", "")]).await;
                    if got != [two] || t.closed.is_some() != (two == 500) {
                        wrong.push(format!("{kind} {what} {level}: {got:?} {:?}", t.closed));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// ルート単位の `fault` の包みの `disabled` は、仮想ホストと HCM のフォルトも効かせない
// B-1290
#[test]
fn f431_u4_1b_disabled_route_fault_wrapper_is_honored() {
    if no_runtime() {
        return;
    }
    let abort = |status: i64| {
        let abort = f(2, n(2, status));
        entry("envoy.filters.http.fault", &any(p::T_FAULT, &abort))
    };
    let disabled = entry(
        "envoy.filters.http.fault",
        &any(
            "type.googleapis.com/envoy.config.route.v3.FilterConfig",
            &n(3, 1),
        ),
    );
    let hcm_fault = || {
        HttpFilterCfg::Fault(Arc::new(FaultCfg {
            delay: None,
            abort_http: Some((418, 1_000_000)),
            abort_grpc: None,
            headers: Vec::new(),
        }))
    };
    crate::runtime::block_on(async move {
        // 仮想ホストのフォルトを、ルートで切る
        let rc = cat(&[
            f(1, "rc"),
            vhost(
                "svc",
                &[
                    route("r1", &prefix("/one"), f(13, &disabled)),
                    route("r2", &prefix("/"), Vec::new()),
                    f(15, abort(503)),
                ],
            ),
        ]);
        let reqs = [("svc", "/one", ""), ("svc", "/two", "")];
        for (kind, t) in tables(&rc) {
            assert_eq!(t.closed, None, "{kind}");
            let got = statuses(vec![hcm_fault()], &t.got, &reqs).await;
            assert_eq!(got, [200, 503], "{kind}");
        }
        // HCM のフォルトを、仮想ホストで切る
        let rc = cat(&[
            f(1, "rc"),
            vhost(
                "svc",
                &[route("r", &prefix("/"), Vec::new()), f(15, &disabled)],
            ),
        ]);
        for (kind, t) in tables(&rc) {
            let got = statuses(vec![hcm_fault()], &t.got, &reqs).await;
            assert_eq!(got, [200, 200], "{kind}");
        }
    });
}

/// `cors`・`fault` の鍵も、値（か `FilterConfig` の包みの中身）がその型でなければ知らない鍵と同じ: 置かれた段を閉じ、
/// `is_optional` の包みだけ読み飛ばす
// B-1295
#[test]
fn b1295_cors_and_fault_keys_of_another_type_close_the_level() {
    if no_runtime() {
        return;
    }
    const T_WRAPPER: &str = "type.googleapis.com/envoy.config.route.v3.FilterConfig";
    const T_CORS: &str = "type.googleapis.com/envoy.extensions.filters.http.cors.v3.CorsPolicy";
    let cors = "envoy.filters.http.cors";
    let fault = "envoy.filters.http.fault";
    let direct = |key: &str, url: &str| entry(key, &any(url, b""));
    let wrapped = |key: &str, url: &str, more: Vec<u8>| {
        entry(key, &any(T_WRAPPER, &cat(&[f(1, any(url, b"")), more])))
    };
    let typed_struct = |key: &str, url: &str| entry(key, &any(p::T_TYPED_STRUCT_UDPA, &f(1, url)));
    let mut cases = Vec::new();
    for (key, own, other) in [(cors, T_CORS, p::T_FAULT), (fault, p::T_FAULT, T_CORS)] {
        for (what, value, two) in [
            ("own type", direct(key, own), 200),
            ("own type wrapped", wrapped(key, own, Vec::new()), 200),
            ("own type in a TypedStruct", typed_struct(key, own), 200),
            ("disabled", entry(key, &any(T_WRAPPER, &n(3, 1))), 200),
            ("authorization", direct(key, T_ROUTE_RBAC), 500),
            ("the other filter's type", direct(key, other), 500),
            ("longer type", direct(key, &format!("{own}X")), 500),
            (
                "TypedStruct of another type",
                typed_struct(key, T_ROUTE_RBAC),
                500,
            ),
            (
                "wrapped authorization",
                wrapped(key, T_ROUTE_RBAC, Vec::new()),
                500,
            ),
            (
                "optional wrapped authorization",
                wrapped(key, T_ROUTE_RBAC, n(2, 1)),
                200,
            ),
            (
                "unreadable wrapper",
                entry(key, &any(T_WRAPPER, &[0x08])),
                500,
            ),
        ] {
            cases.push((format!("{key} {what}"), value, two));
        }
    }
    crate::runtime::block_on(async move {
        let mut wrong = Vec::new();
        for (what, value, two) in cases {
            // ルートの鍵は `Route` の 13、仮想ホストの鍵は `VirtualHost` の 15
            for (level, tag) in [("route", 13), ("virtual host", 15)] {
                let more = f(tag, &value);
                let (on_route, on_host) = match level {
                    "route" => (more, Vec::new()),
                    _ => (Vec::new(), more),
                };
                let rc = cat(&[
                    f(1, "rc"),
                    vhost("svc", &[route("r", &prefix("/"), on_route), on_host]),
                ]);
                for (kind, t) in tables(&rc) {
                    let got = statuses(Vec::new(), &t.got, &[("svc", "/two", "")]).await;
                    if got != [two] || t.closed.is_some() != (two == 500) {
                        wrong.push(format!("{kind} {what} {level}: {got:?} {:?}", t.closed));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}
