//! 読めない欄を、置かれた所だけで断る・閉じる事の試験（F-431 の U4-3）。応答のバイト列（`proto` に無い欄も送れる）を
//! [`handle`] に通し、初回と更新のそれぞれで、当たった物と NACK の理由を見る

use super::*;
use crate::mesh::identity::roots;
use crate::mesh::identity::test_pki::root;
use crate::mesh::route_condition_tests::{cat, f, n};

const T_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC";

fn any(url: &str, value: &[u8]) -> Vec<u8> {
    cat(&[f(1, url), f(2, value)])
}

fn resp(ty: &str, resources: &[(&str, Vec<u8>)]) -> p::DeltaDiscoveryResponse {
    p::DeltaDiscoveryResponse {
        resources: resources
            .iter()
            .map(|(name, body)| p::Resource {
                name: name.to_string(),
                version: "1".into(),
                resource: Some(p::Any {
                    type_url: ty.into(),
                    value: body.clone(),
                }),
            })
            .collect(),
        type_url: ty.into(),
        ..Default::default()
    }
}

/// 応答を当てて、NACK の理由（ACK なら空）を返す
fn apply(resp: p::DeltaDiscoveryResponse, subs: &mut Subs) -> String {
    let out = handle(resp, subs);
    let nack = out[0].error_detail.as_ref();
    nack.map(|e| e.message.clone()).unwrap_or_default()
}

/// 表の 1 か所（`at`）に足す欄
struct Extra<'a>(&'a str, &'a [u8]);

impl Extra<'_> {
    fn at(&self, here: &str) -> Vec<u8> {
        if self.0 == here {
            self.1.to_vec()
        } else {
            Vec::new()
        }
    }
}

/// 仮想ホスト `a`（ルート 3 本）と `b`（1 本）の表。ルートは `status` を直接返す。足す所は `a` の 2 本目のルートの周り
fn table(name: &str, status: i64, x: &Extra<'_>) -> Vec<u8> {
    let route = |marked: bool| {
        let x = |here| if marked { x.at(here) } else { Vec::new() };
        let m = cat(&[f(1, "/"), x("match")]);
        let direct = cat(&[n(1, status), x("direct")]);
        f(3, cat(&[f(1, m), f(7, direct), x("route")]))
    };
    let a = cat(&[
        f(1, "a"),
        f(2, "a"),
        route(false),
        route(true),
        route(false),
        x.at("vhost"),
    ]);
    let b = cat(&[f(1, "b"), f(2, "b"), route(false)]);
    cat(&[f(1, name), f(2, a), f(2, b), x.at("table")])
}

/// 鎖 0 = 宛先のポート 1・HTTP・インラインの [`table`]、鎖 1 = ポート 2・TCP、既定の鎖 = TCP の、受信側の受け口
fn listener(name: &str, status: i64, x: &Extra<'_>) -> Vec<u8> {
    let port = |p: i64| {
        f(
            1,
            cat(&[
                f(8, n(1, p)),
                if p == 1 { x.at("chain_match") } else { vec![] },
            ]),
        )
    };
    let tcp = |more: Vec<u8>| {
        let config = cat(&[f(1, "t"), f(2, "u4-3-upstream"), more]);
        f(
            3,
            cat(&[
                f(1, "envoy.filters.network.tcp_proxy"),
                f(4, any(p::T_TCP_PROXY, &config)),
            ]),
        )
    };
    let hcm = cat(&[f(4, table(name, status, x)), x.at("hcm")]);
    let http = cat(&[
        f(1, "envoy.filters.network.http_connection_manager"),
        f(4, any(p::T_HCM, &hcm)),
        x.at("filter"),
    ]);
    cat(&[
        f(1, name),
        f(2, f(1, cat(&[f(2, "0.0.0.0"), n(3, 41_431)]))),
        n(16, 1),
        f(3, cat(&[port(1), f(3, http), x.at("chain")])),
        f(3, cat(&[port(2), tcp(x.at("tcp_proxy"))])),
        f(25, cat(&[tcp(Vec::new()), x.at("default_chain")])),
        f(9, cat(&[f(1, "x"), x.at("listener_filter")])),
        x.at("listener"),
    ])
}

/// 表の形: 仮想ホストごとに、ルートの応答（`1` = 前の版の 201・`2` = 新しい版の 202・`x` = 閉じた 500）
fn table_shape(t: &RouteTable) -> String {
    let one = |r: &MeshRoute| match &r.action {
        RouteAction::Direct { status: 201, .. } => '1',
        RouteAction::Direct { status: 202, .. } => '2',
        RouteAction::Direct { status: 500, .. } => 'x',
        other => panic!("{other:?}"),
    };
    let hosts = t.vhosts.iter().map(|v| {
        format!(
            "{}={}",
            v.name,
            v.routes.iter().map(one).collect::<String>()
        )
    });
    hosts.collect::<Vec<_>>().join(" ")
}

/// 当てた受け口の形。当てた版が無ければ `-`
fn listener_shape(subs: &Subs, name: &str) -> String {
    let Some(l) = subs.listeners.get(name) else {
        return "-".into();
    };
    let one = |c: &Arc<FilterChain>| match &c.action {
        ChainAction::Http(h) => match &h.routes {
            RouteRef::Inline(t) => format!("[{}]", table_shape(t)),
            RouteRef::Rds(_) => "rds".into(),
        },
        ChainAction::Tcp(_) => "tcp".into(),
        ChainAction::Close => "closed".into(),
    };
    let chains = l.chains.iter().chain(&l.default_chain).map(one);
    chains.collect::<Vec<_>>().join(" ")
}

const OLD: &str = "[a=111 b=1] tcp tcp";

/// （所, 足す欄, 理由の中の欄の名前, 初回の形, 更新で前の版を残すか）
type Row = (
    &'static str,
    fn() -> Vec<u8>,
    &'static str,
    &'static str,
    bool,
);

/// 表の中の行（RDS とインラインで同じ）。初回の形は表の分だけ
const TABLE_ROWS: [Row; 10] = [
    // 表の直下
    (
        "table",
        || f(9, "x"),
        "RouteConfiguration.vhds (9)",
        "",
        true,
    ),
    // 仮想ホストの直下: その仮想ホストの全部のルート
    (
        "vhost",
        || f(21, "x"),
        "VirtualHost.matcher (21)",
        "a=xxx b=2",
        false,
    ),
    ("vhost", || f(99, "x"), "VirtualHost.99", "a=xxx b=2", true),
    (
        "vhost",
        || n(4, 9),
        "VirtualHost.require_tls = 9",
        "a=xxx b=2",
        true,
    ),
    // 一致の条件: そのルートから後ろの全部
    ("match", || f(99, "x"), "RouteMatch.99", "a=2x b=2", true),
    // ルートのほかの所: そのルートだけ
    (
        "route",
        || f(17, "x"),
        "Route.filter_action (17)",
        "a=2x2 b=2",
        false,
    ),
    ("route", || f(99, "x"), "Route.99", "a=2x2 b=2", true),
    (
        "direct",
        || f(3, "x"),
        "DirectResponseAction.body_format (3)",
        "a=2x2 b=2",
        false,
    ),
    (
        "direct",
        || f(99, "x"),
        "DirectResponseAction.99",
        "a=2x2 b=2",
        true,
    ),
    // 数の上限を超えると、どこの物か分からないので、表ごと断る
    (
        "route",
        || f(17, "x").repeat(65),
        "Route.filter_action (17)",
        "",
        true,
    ),
];

/// 理由の後ろの文（前の版を残した時だけ付く）
fn check_reason(case: &str, why: &str, field: &str, kept: bool, wrong: &mut Vec<String>) {
    if !why.contains(field) || why.contains(KEPT) != kept {
        wrong.push(format!("{case}: reason: {why}"));
    }
}

/// F-431: 受け口の断る欄は、置かれた所だけを閉じる。veil の知らない番号・値は、当てた版が在ればそれを残す
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_listener_fields_close_where_they_are() {
    let rows: [Row; 14] = [
        // 受け口の直下・受け口のフィルタ・鎖の選び方・一致の条件: 受け口ごと
        (
            "listener",
            || f(36, "x"),
            "Listener.fcds_config (36)",
            "-",
            true,
        ),
        (
            "listener",
            || n(16, 9),
            "Listener.traffic_direction = 9",
            "-",
            true,
        ),
        ("listener", || f(32, f(99, "x")), "XdsMatcher.99", "-", true),
        (
            "listener_filter",
            || f(5, "x"),
            "ListenerFilter.config_discovery (5)",
            "-",
            true,
        ),
        (
            "chain_match",
            || f(4, "x"),
            "FilterChainMatch.address_suffix (4)",
            "-",
            true,
        ),
        // 鎖のほかの所: その鎖だけ
        (
            "chain",
            || f(4, n(1, 1)),
            "FilterChain.use_proxy_proto (4)",
            "closed tcp tcp",
            false,
        ),
        (
            "chain",
            || f(99, "x"),
            "FilterChain.99",
            "closed tcp tcp",
            true,
        ),
        (
            "filter",
            || f(5, "x"),
            "Filter.config_discovery (5)",
            "closed tcp tcp",
            false,
        ),
        ("filter", || f(99, "x"), "Filter.99", "closed tcp tcp", true),
        (
            "hcm",
            || f(43, "x"),
            "HttpConnectionManager.path_normalization_options (43)",
            "closed tcp tcp",
            false,
        ),
        // 中の `Any` の中の知らない番号も、同じに前の版を残す
        (
            "hcm",
            || f(5, f(99, "x")),
            "HttpFilter.99",
            "closed tcp tcp",
            true,
        ),
        (
            "tcp_proxy",
            || f(9, "x"),
            "TcpProxy.metadata_match (9)",
            "[a=222 b=2] closed tcp",
            false,
        ),
        (
            "default_chain",
            || f(4, n(1, 1)),
            "FilterChain.use_proxy_proto (4)",
            "[a=222 b=2] tcp closed",
            false,
        ),
        (
            "default_chain",
            || f(99, "x"),
            "FilterChain.99",
            "[a=222 b=2] tcp closed",
            true,
        ),
    ];
    let inline = TABLE_ROWS.iter().map(|(at, extra, field, shape, kept)| {
        // 数の上限を超えた時は、表の直下の欄と違い、どの表の物かも分からないので鎖ごと
        let first = match (*at, extra().len()) {
            ("route", 100..) => "closed tcp tcp".to_string(),
            _ => format!("[{shape}] tcp tcp"),
        };
        // 宣言の在る番号だけなら、鎖ごと閉じて当てる
        let kept = *kept && !(*at == "route" && extra().len() >= 100);
        (*at, extra(), *field, first, kept)
    });
    let rows = rows
        .iter()
        .map(|(at, extra, field, first, kept)| (*at, extra(), *field, first.to_string(), *kept))
        .chain(inline);
    let mut wrong = Vec::new();
    for (at, extra, field, first, kept) in rows {
        let case = format!("{at} {field}");
        let name = "u4-3-listener";
        let x = Extra(at, &extra);
        let mut subs = Subs::default();
        let why = apply(
            resp(p::TYPE_LISTENER, &[(name, listener(name, 202, &x))]),
            &mut subs,
        );
        check_reason(&format!("{case} (first)"), &why, field, false, &mut wrong);
        let got = listener_shape(&subs, name);
        if got != first {
            wrong.push(format!("{case} (first): {got}"));
        }

        let mut subs = Subs::default();
        let good = listener(name, 201, &Extra("", b""));
        let why = apply(resp(p::TYPE_LISTENER, &[(name, good)]), &mut subs);
        assert_eq!((why.as_str(), &listener_shape(&subs, name)[..]), ("", OLD));
        let why = apply(
            resp(p::TYPE_LISTENER, &[(name, listener(name, 202, &x))]),
            &mut subs,
        );
        check_reason(&format!("{case} (update)"), &why, field, kept, &mut wrong);
        let got = listener_shape(&subs, name);
        if got != if kept { OLD } else { &first[..] } {
            wrong.push(format!("{case} (update): {got}"));
        }
        let mut gone = resp(p::TYPE_LISTENER, &[]);
        gone.removed_resources = vec![name.into()];
        handle(gone, &mut subs);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// F-431: RDS の表の断る欄も、置かれた所だけを閉じる（インラインの表と同じ形）
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_route_table_fields_close_where_they_are() {
    let mut wrong = Vec::new();
    for (i, (at, extra, field, first, kept)) in TABLE_ROWS.into_iter().enumerate() {
        let case = format!("{at} {field}");
        let extra = extra();
        let x = Extra(at, &extra);
        let mut subs = Subs::default();
        for update in [false, true] {
            let name = format!("u4-3-table-{i}-{update}");
            let slot = {
                let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.route_slot(&name)
            };
            if update {
                let good = table(&name, 201, &Extra("", b""));
                let why = apply(resp(p::TYPE_ROUTE, &[(&name, good)]), &mut subs);
                assert_eq!(why, "");
            }
            let bad = table(&name, 202, &x);
            let why = apply(resp(p::TYPE_ROUTE, &[(&name, bad)]), &mut subs);
            let kept = update && kept;
            check_reason(
                &format!("{case} update={update}"),
                &why,
                field,
                kept,
                &mut wrong,
            );
            let got = table_shape(&slot.table.load());
            if got != if kept { "a=111 b=1" } else { first } {
                wrong.push(format!("{case} update={update}: {got}"));
            }
            let mut gone = resp(p::TYPE_ROUTE, &[]);
            gone.removed_resources = vec![name];
            handle(gone, &mut subs);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// F-431: 断ったクラスタの更新は、設定の中身（宣言の在る欄・変換の失敗）なら閉じ（503）、veil の知らない番号とファイルの状態に
/// 依る失敗なら前の版を残す。まだ届いていない秘密を指すだけなら、普通に当てる
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_cluster_updates_close_only_for_their_own_contents() {
    let ca = root("u4-3-cluster-ca").pem;
    let tls = |common: Vec<u8>| {
        f(
            24,
            cat(&[
                f(1, "envoy.transport_sockets.tls"),
                f(3, any(p::T_UPSTREAM_TLS, &f(1, common))),
            ]),
        )
    };
    let dfp = f(38, f(1, "envoy.clusters.dynamic_forward_proxy"));
    let missing_file = cat(&[f(1, f(3, &ca)), f(7, f(1, "/nonexistent/u4-3-crl.pem"))]);
    let waiting = cat(&[f(1, "u4-3-not-delivered"), f(2, f(3, ""))]);
    // （欄, 理由, 初回に当たるか, 更新で前の版を残すか。どちらでもなければ閉じる）
    let filter = f(
        40,
        cat(&[f(1, "u4-3-filter"), f(2, f(1, "type.example/x"))]),
    );
    let rows = [
        (
            filter,
            "unsupported upstream filter \"type.example/x\"",
            false,
            false,
        ),
        (
            f(59, "x"),
            "Cluster.transport_socket_matcher (59)",
            false,
            false,
        ),
        (dfp, "dynamic_forward_proxy", false, false),
        (f(24, f(99, "x")), "TransportSocket.99", false, true),
        (
            tls(f(3, missing_file)),
            "cannot read the certificate revocation list",
            false,
            true,
        ),
        (tls(f(7, waiting)), "", true, false),
        // クラスタの直下の知らない番号は警告だけ
        (f(99, "x"), "", true, false),
    ];
    let cluster = |name: &str, lb: i64, extra: &[u8]| cat(&[f(1, name), n(6, lb), extra.to_vec()]);
    let mut wrong = Vec::new();
    let mut subs = Subs::default();
    for (i, (extra, field, applied, kept)) in rows.into_iter().enumerate() {
        for update in [false, true] {
            let name = format!("u4-3-cluster-{i}-{update}");
            let slot = {
                let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.cluster_slot(&name)
            };
            // 当てた版（1 = LEAST_REQUEST・2 = RING_HASH）。閉じていれば `None`
            let lb = || (**slot.cfg.load()).as_ref().map(|c| c.lb);
            if update {
                let good = cluster(&name, 1, b"");
                assert_eq!(
                    apply(resp(p::TYPE_CLUSTER, &[(&name, good)]), &mut subs),
                    ""
                );
                assert_eq!(lb(), Some(LbPolicy::LeastRequest));
            }
            let bad = cluster(&name, 2, &extra);
            let why = apply(resp(p::TYPE_CLUSTER, &[(&name, bad.clone())]), &mut subs);
            let want = match (applied, update && kept) {
                (true, _) => Some(LbPolicy::RingHash),
                (_, true) => Some(LbPolicy::LeastRequest),
                _ => None,
            };
            let case = format!("{field} update={update}");
            if lb() != want {
                wrong.push(format!("{case}: {:?}", lb()));
            }
            if why.is_empty() != applied
                || !why.contains(field)
                || why.contains(KEPT) != (update && kept)
                || why.contains("get a 503") != want.is_none()
            {
                wrong.push(format!("{case}: reason: {why}"));
            }
            // 直した版で戻る
            let good = cluster(&name, 1, b"");
            assert_eq!(
                apply(resp(p::TYPE_CLUSTER, &[(&name, good)]), &mut subs),
                ""
            );
            assert_eq!(lb(), Some(LbPolicy::LeastRequest), "{case}");
            let mut gone = resp(p::TYPE_CLUSTER, &[]);
            gone.removed_resources = vec![name];
            handle(gone, &mut subs);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// F-431: 断る欄の在る秘密は、前の秘密を残す。`watched_directory` は警告だけで、証明書の入れ替えを止めない
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_secret_with_unreadable_fields_keeps_the_previous_one() {
    let name = "u4-3-secret";
    let secret = |ca: &str, source: &[u8], extra: &[u8]| {
        let ca = cat(&[f(3, ca), source.to_vec()]);
        cat(&[f(1, name), f(4, f(1, ca)), extra.to_vec()])
    };
    let mut subs = Subs::default();
    let first = secret(&root("u4-3-secret-1").pem, b"", b"");
    assert_eq!(apply(resp(p::TYPE_SECRET, &[(name, first)]), &mut subs), "");
    let before = roots(name).expect("applied");
    let next = root("u4-3-secret-2").pem;
    for (extra, field) in [
        (f(3, "x"), "Secret.session_ticket_keys (3)"),
        (f(99, "x"), "Secret.99"),
    ] {
        let bad = secret(&next, b"", &extra);
        let why = apply(resp(p::TYPE_SECRET, &[(name, bad)]), &mut subs);
        assert!(why.contains(field) && why.contains(name), "{why}");
        assert!(Arc::ptr_eq(&before, &roots(name).unwrap()), "{field}");
    }
    wire::take_told();
    let watched = secret(&next, &f(5, "x"), b"");
    assert_eq!(
        apply(resp(p::TYPE_SECRET, &[(name, watched)]), &mut subs),
        ""
    );
    assert!(!Arc::ptr_eq(&before, &roots(name).unwrap()), "not replaced");
    assert!(wire::take_told().contains("DataSource.watched_directory (5)"));
}

/// ALLOW の規則 1 つのポリシーを `count` 個持つ RBAC の HTTP フィルタ（`HttpConnectionManager.http_filters`）。`more` は
/// `Rbac` の欄
fn rbac_filter(leaf: &[u8], count: usize, more: &[u8]) -> Vec<u8> {
    let mut rules = more.to_vec();
    for i in 0..count {
        // 名前ごとに文が分かれる
        let policy = cat(&[f(1, leaf), f(2, n(3, 1))]);
        rules.extend(f(2, cat(&[f(1, format!("p{i:02}")), f(2, policy)])));
    }
    f(
        5,
        cat(&[
            f(1, "envoy.filters.http.rbac"),
            f(4, any(T_RBAC, &f(1, rules))),
        ]),
    )
}

/// F-431: 認可の葉だけを閉じた受け口は、当てて、準備の門を通し、`update_success` を進める。理由は NACK に載せるが、断った受け口と
/// 閉じた鎖の理由の後ろに置く（数と長さの上限で押し出さない）
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_closed_rules_are_reported_after_what_stops_traffic() {
    let success = || state().lds_success.load(Ordering::Relaxed);
    let name = "u4-3-order";
    let leaf = "Permission.uri_template (13): the rule never matches (ALLOW)";
    let leaves = rbac_filter(&f(13, "x"), 10, b"");
    let mut subs = Subs::default();
    let before = success();
    let one = listener(name, 201, &Extra("hcm", &leaves));
    let why = apply(resp(p::TYPE_LISTENER, &[(name, one)]), &mut subs);
    assert!(
        why.starts_with(&format!("listener {name}: policy \"p00\": {leaf}")),
        "{why}"
    );
    assert!(
        why.contains("(and 2 more)") && !why.contains("closed"),
        "{why}"
    );
    assert_eq!(listener_shape(&subs, name), OLD);
    assert!(success() > before, "update_success did not advance");
    assert!(subs.gate.ready);
    {
        let raw = RAW.lock().unwrap_or_else(|e| e.into_inner());
        assert!(raw.closed_listeners[name].contains(leaf));
        assert!(!raw.listener_errors.contains_key(name));
    }

    // 同じ受け口の閉じた鎖と、別の断った受け口（名前の順では後ろ）
    let mut both = listener(name, 201, &Extra("hcm", &leaves));
    both.extend(f(3, cat(&[f(1, f(8, n(1, 3))), f(4, n(1, 1))])));
    let refused = listener("u4-3-zz", 201, &Extra("listener", &f(36, "x")));
    let why = apply(
        resp(p::TYPE_LISTENER, &[(name, both), ("u4-3-zz", refused)]),
        &mut subs,
    );
    let at = |s: &str| why.find(s).unwrap_or_else(|| panic!("no {s}: {why}"));
    assert!(at("listener u4-3-zz: ") < at("filter chain #2"), "{why}");
    assert!(at("filter chain #2") < at("policy \"p00\""), "{why}");
    let mut gone = resp(p::TYPE_LISTENER, &[]);
    gone.removed_resources = vec![name.into(), "u4-3-zz".into()];
    handle(gone, &mut subs);
}

/// F-431: 閉じて片付けた規則が 65 個を超えても、鎖は閉じない（片付けた分を、断る欄として外側へ数えない）
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_many_closed_rules_do_not_close_the_chain() {
    let name = "u4-3-many";
    let mut subs = Subs::default();
    // 型に無い枝の葉と、読む枝の中の宣言の無い番号（`HeaderMatcher.99`）
    for (leaf, count, first) in [
        (f(13, "x"), 65, "Permission.uri_template (13)"),
        (
            f(4, cat(&[f(1, "h"), n(7, 1), f(99, "x")])),
            64,
            "HeaderMatcher.99",
        ),
    ] {
        let l = listener(name, 201, &Extra("hcm", &rbac_filter(&leaf, count, b"")));
        let why = apply(resp(p::TYPE_LISTENER, &[(name, l)]), &mut subs);
        assert!(why.contains(first) && !why.contains(KEPT), "{why}");
        assert_eq!(listener_shape(&subs, name), OLD, "{first}");
    }
    let mut gone = resp(p::TYPE_LISTENER, &[]);
    gone.removed_resources = vec![name.into()];
    handle(gone, &mut subs);
}

/// F-431: ECDS の認可の知らない番号は、葉の中なら葉だけを閉じて当て、規則の並びの外なら前のフィルタを残す（初回は当てない）
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3_ecds_keeps_the_previous_filter_for_unknown_numbers() {
    let ecds = |name: &str, rules: Vec<u8>, more: &[u8]| {
        let config = cat(&[f(1, name), f(2, any(T_RBAC, &f(1, rules))), more.to_vec()]);
        resp(p::TYPE_ECDS, &[(name, config)])
    };
    let policy = |leaf: Vec<u8>| {
        f(
            2,
            cat(&[f(1, "p"), f(2, cat(&[f(1, leaf), f(2, n(3, 1))]))]),
        )
    };
    let mut subs = Subs::default();
    for (i, (rules, more, field)) in [
        (cat(&[policy(n(3, 1)), f(99, "x")]), Vec::new(), "Rbac.99"),
        (policy(n(3, 1)), f(99, "x"), "TypedExtensionConfig.99"),
    ]
    .into_iter()
    .enumerate()
    {
        for update in [false, true] {
            let name = format!("u4-3-ecds-{i}-{update}");
            let slot = {
                let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.ecds_slot(&name)
            };
            if update {
                assert_eq!(apply(ecds(&name, policy(n(3, 1)), b""), &mut subs), "");
            }
            let before = slot.filter.load_full();
            assert_eq!(before.is_some(), update);
            let why = apply(ecds(&name, rules.clone(), &more), &mut subs);
            assert!(why.contains(field) && why.contains(KEPT) == update, "{why}");
            match (before, slot.filter.load_full()) {
                (None, None) => {}
                (Some(a), Some(b)) => assert!(Arc::ptr_eq(&a, &b), "{field}"),
                (_, now) => panic!("{field}: {now:?}"),
            }
        }
    }
}

/// 見直しの probe（直しではない）: 今の動きをそのまま書く。
/// 1. 平文のクラスタを、`caCrl`（結合した検証の既定の側の失効リストのファイル）を求める TLS に替える更新
/// 2. 初回に閉じて当てた受け口・表の次の更新（同じ知らない番号が残り、ほかの所が変わる）
#[test]
#[serial_test::serial(trust_gen)]
fn r_f431_probe_kept_versions() {
    let ca = root("r-f431-probe-ca");
    let dir = tempfile::tempdir().unwrap();
    let present = dir.path().join("crl.pem");
    #[allow(clippy::disallowed_methods, reason = "試験の用意だけ")]
    std::fs::write(
        &present,
        crate::mesh::identity::test_pki::crl_pem(&ca, &[5], false),
    )
    .unwrap();
    let combined = |path: &str| {
        let default = f(7, f(1, path));
        let sds = cat(&[f(1, "file-root:/r-f431/ca.pem"), f(2, f(3, ""))]);
        let common = f(8, cat(&[f(1, default), f(2, sds)]));
        f(
            24,
            cat(&[
                f(1, "envoy.transport_sockets.tls"),
                f(3, any(p::T_UPSTREAM_TLS, &f(1, common))),
            ]),
        )
    };
    let mut got = Vec::new();
    let mut subs = Subs::default();
    for (case, path) in [
        ("missing", "/nonexistent/r-f431.pem"),
        ("present", present.to_str().unwrap()),
    ] {
        let name = format!("r-f431-cluster-{case}");
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.cluster_slot(&name)
        };
        let plain = f(1, &name);
        assert_eq!(
            apply(resp(p::TYPE_CLUSTER, &[(&name, plain.clone())]), &mut subs),
            ""
        );
        let bad = cat(&[plain, combined(path)]);
        let why = apply(resp(p::TYPE_CLUSTER, &[(&name, bad)]), &mut subs);
        let now = match (**slot.cfg.load()).as_ref() {
            None => "503",
            Some(c) if c.tls_default.is_none() => "plaintext",
            Some(_) => "tls",
        };
        println!("cluster {case}: {now}: {why}");
        got.push(format!("{case}={now}"));
    }

    // 受け口: 鎖 0 に知らない番号。初回は鎖 0 だけ閉じる。次は鎖 1 も替えた版（同じ番号が残る）
    let name = "r-f431-listener";
    let version = |more: &'static str| {
        let x = f(99, "x");
        let l = listener(name, 201, &Extra("chain", &x));
        // 既定の鎖を外した受け口 = 「ほかの所の変更」（鎖の数で見分ける）
        if more.is_empty() {
            l
        } else {
            cat(&[l, f(3, cat(&[f(1, f(8, n(1, 3))), f(7, more)]))])
        }
    };
    let mut subs = Subs::default();
    let why = apply(resp(p::TYPE_LISTENER, &[(name, version(""))]), &mut subs);
    println!("listener first: {}: {why}", listener_shape(&subs, name));
    got.push(format!("first={}", listener_shape(&subs, name)));
    let why = apply(resp(p::TYPE_LISTENER, &[(name, version("new"))]), &mut subs);
    println!("listener next: {}: {why}", listener_shape(&subs, name));
    got.push(format!("next={}", listener_shape(&subs, name)));
    let mut fresh = Subs::default();
    let why = apply(resp(p::TYPE_LISTENER, &[(name, version("new"))]), &mut fresh);
    println!("listener fresh: {}: {why}", listener_shape(&fresh, name));
    got.push(format!("fresh={}", listener_shape(&fresh, name)));

    // 表: 仮想ホスト a の 2 本目に知らない番号。次は状態の番号を替えた版
    let slot = {
        let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.route_slot("r-f431-table")
    };
    let x = f(99, "x");
    for (case, status) in [("table-first", 201), ("table-next", 202)] {
        let t = table("r-f431-table", status, &Extra("route", &x));
        let why = apply(resp(p::TYPE_ROUTE, &[("r-f431-table", t)]), &mut subs);
        let shape = table_shape(&slot.table.load());
        println!("{case}: {shape}: {why}");
        got.push(format!("{case}={shape}"));
    }
    assert_eq!(
        got,
        [
            "missing=plaintext",
            "present=503",
            "first=closed tcp tcp",
            "next=closed tcp tcp",
            "fresh=closed tcp closed tcp",
            "table-first=a=1x1 b=1",
            "table-next=a=1x1 b=1",
        ]
    );
}
