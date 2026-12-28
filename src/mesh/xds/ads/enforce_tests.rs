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
    let rows: [Row; 15] = [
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
        // B-1306: 知らない値を「通す」に丸めない
        (
            "hcm",
            || f(35, n(5, 3)),
            "HcmHttpProtocolOptions.headers_with_underscores_action = 3",
            "closed tcp tcp",
            true,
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

/// B-1306: 名前に `_` を含むヘッダの扱い。欄が無い・ALLOW は通す、知らない値は通さずに鎖を閉じる
#[test]
#[serial_test::serial(trust_gen)]
fn b1306_underscore_action_values() {
    let name = "b1306-listener";
    let mut subs = Subs::default();
    for (options, want) in [
        (Vec::new(), Some(UnderscoreNames::Allow)),
        (f(35, b""), Some(UnderscoreNames::Allow)),
        (f(35, n(5, 0)), Some(UnderscoreNames::Allow)),
        (f(35, n(5, 1)), Some(UnderscoreNames::Reject)),
        (f(35, n(5, 2)), Some(UnderscoreNames::Drop)),
        (f(35, n(5, 3)), None),
        (f(35, n(5, -1)), None),
    ] {
        let l = listener(name, 201, &Extra("hcm", &options));
        let why = apply(resp(p::TYPE_LISTENER, &[(name, l)]), &mut subs);
        let got = match &subs.listeners[name].chains[0].action {
            ChainAction::Http(h) => Some(h.underscore_names),
            _ => None,
        };
        assert_eq!(got, want, "{options:?}: {why}");
        let field = "HcmHttpProtocolOptions.headers_with_underscores_action";
        assert_eq!(why.contains(field), want.is_none(), "{options:?}: {why}");
        let mut gone = resp(p::TYPE_LISTENER, &[]);
        gone.removed_resources = vec![name.into()];
        handle(gone, &mut subs);
    }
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

/// F-431: 平文のクラスタの断った更新は、設定の中身（宣言の在る欄・変換の失敗）なら閉じる（503）。TLS を足す更新なら、veil の
/// 知らない番号とファイルの状態に依る失敗でも閉じる（平文で中継を続けない）。まだ届いていない秘密を指すだけなら、普通に当てる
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
        (f(24, f(99, "x")), "TransportSocket.99", false, false),
        (
            tls(f(3, missing_file)),
            "cannot read the certificate revocation list",
            false,
            false,
        ),
        // 送り方（平文）を変えない更新の、知らない番号
        (
            f(24, cat(&[f(1, "raw_buffer"), f(99, "x")])),
            "TransportSocket.99",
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
        assert!(why.ends_with(KEPT), "{why}");
        assert!(Arc::ptr_eq(&before, &roots(name).unwrap()), "{field}");
    }
    // 当てた版の無い秘密には、残した事を書かない
    let new = cat(&[f(1, "u4-3-secret-new"), f(99, "x")]);
    let why = apply(resp(p::TYPE_SECRET, &[("u4-3-secret-new", new)]), &mut subs);
    assert!(why.contains("Secret.99") && !why.contains(KEPT), "{why}");
    // 証明書と検証の設定の両方を持つ秘密は、途中まで当たり得るので、残したと言わない
    let both = secret(&next, b"", &f(2, ""));
    let why = apply(resp(p::TYPE_SECRET, &[(name, both)]), &mut subs);
    assert!(
        why.contains("without inline chain") && !why.contains(KEPT),
        "{why}"
    );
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
            let why = apply(resp(p::TYPE_ECDS, &[(&name, f(1, &name))]), &mut subs);
            let kept = if update { KEPT } else { "" };
            assert_eq!(why, format!("ECDS {name} without typed_config{kept}"));
            match (before, slot.filter.load_full()) {
                (None, None) => {}
                (Some(a), Some(b)) => assert!(Arc::ptr_eq(&a, &b), "{field}"),
                (_, now) => panic!("{field}: {now:?}"),
            }
        }
    }
}

/// F-431: TLS の在る・無いクラスタの更新を断った時、前の版を残すのは、更新の求める TLS を外したままにしない時だけ。ファイルの失敗は
/// 送り方と TLS の検証に効く欄が前と同じ時だけ、知らない番号は、当てた版に平文の道が無い・更新が TLS を求めない・相手ごとの
/// 平文と TLS の分かれ方が同じ、のどれかの時だけ
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3b_cluster_updates_never_leave_the_requested_tls_off() {
    let ca = root("u4-3b-ca");
    let other = root("u4-3b-other-ca").pem;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("crl.pem");
    let file = file.to_str().unwrap();
    let missing = "/nonexistent/u4-3b-crl.pem";
    let list = crate::mesh::identity::test_pki::crl_pem(&ca, &[5], false);

    // `UpstreamTlsContext` を運ぶ `TransportSocket`。`more` は `UpstreamTlsContext` の欄
    let tls = |common: Vec<u8>, more: &[u8]| {
        let ctx = cat(&[f(1, common), more.to_vec()]);
        cat(&[
            f(1, "envoy.transport_sockets.tls"),
            f(3, any(p::T_UPSTREAM_TLS, &ctx)),
        ])
    };
    // 信頼アンカーと、失効リストのファイル（空なら無し）
    let anchors = |ca: &str, crl: &str| {
        let crl = if crl.is_empty() {
            Vec::new()
        } else {
            f(7, f(1, crl))
        };
        f(3, cat(&[f(1, f(3, ca)), crl]))
    };
    // SDS の信頼アンカーと、既定の側の失効リストのファイル
    let combined = |crl: &str| {
        let sds = cat(&[f(1, "u4-3b-not-delivered"), f(2, f(3, ""))]);
        f(8, cat(&[f(1, f(7, f(1, crl))), f(2, sds)]))
    };
    let default = |socket: &[u8]| f(24, socket);
    let matched = |socket: &[u8], more: &[u8]| f(43, cat(&[f(3, socket), more.to_vec()]));
    let inner = |socket: &[u8]| {
        let socket = any(p::T_INTERNAL_UPSTREAM, &f(3, socket));
        cat(&[
            f(1, "envoy.transport_sockets.internal_upstream"),
            f(3, socket),
        ])
    };
    let raw = f(1, "raw_buffer");
    let plain = Vec::new;
    let unknown = f(99, "x");
    let with_unknown = |socket: Vec<u8>| cat(&[socket, f(99, "x")]);
    let good = tls(anchors(&ca.pem, ""), b"");
    let listed = |path: &str| tls(anchors(&ca.pem, path), b"");
    let strange = tls(anchors(&ca.pem, ""), &unknown);
    // 条件が `tlsMode` = `value`（`Value` の欄）の `TransportSocketMatch.match`
    let tls_mode = |value: Vec<u8>| f(2, f(1, cat(&[f(1, "tlsMode"), f(2, value)])));
    let sidecar = tls_mode(f(3, "istio"));
    let anything = f(2, "");
    // Istio の自動 mTLS の形: サイドカーの在る相手は TLS、ほかは平文
    let auto = |socket: &[u8]| cat(&[matched(socket, &sidecar), matched(&raw, &anything)]);
    let original_dst = n(2, 4);
    // `HttpProtocolOptions.upstream_http_protocol_options.auto_san_validation`
    let auto_san = {
        let options = any(p::T_HTTP_PROTOCOL_OPTIONS, &f(2, n(2, 1)));
        let key = "envoy.extensions.upstreams.http.v3.HttpProtocolOptions";
        f(36, cat(&[f(1, key), f(2, options)]))
    };
    let assignment = |name: &str| f(33, f(1, name));
    // 接続先 1 つの `load_assignment`。接続先のメタデータ `envoy.transport_socket_match` の `tlsMode` = `mode`
    let endpoints = |mode: &str| {
        let address = f(1, cat(&[f(2, "10.0.0.1"), n(3, 80)]));
        let metadata = cat(&[f(1, "envoy.transport_socket_match"), tls_mode(f(3, mode))]);
        let lb = cat(&[f(1, f(1, address)), f(3, f(1, metadata))]);
        f(33, f(2, f(2, lb)))
    };

    let (crl, number) = (
        "cannot read the certificate revocation list",
        "UpstreamTlsContext.99",
    );
    // （何を, 前の版, 更新, 理由, 前の版を残すか）。`file` は、前の版を当てた後に消す
    let rows = [
        (
            "file: plaintext to TLS",
            plain(),
            default(&listed(missing)),
            crl,
            false,
        ),
        (
            "file: the same TLS",
            default(&listed(file)),
            default(&listed(file)),
            crl,
            true,
        ),
        (
            "file: another CA",
            default(&tls(anchors(&other, ""), b"")),
            default(&listed(missing)),
            crl,
            false,
        ),
        (
            "file: a list is added",
            default(&good),
            default(&listed(missing)),
            crl,
            false,
        ),
        (
            "file: the same matches",
            matched(&listed(file), b""),
            matched(&listed(file), b""),
            crl,
            true,
        ),
        (
            "file: TLS for the rest",
            matched(&listed(file), b""),
            cat(&[matched(&listed(file), b""), default(&good)]),
            crl,
            false,
        ),
        (
            "file: another match",
            cat(&[default(&good), matched(&raw, b"")]),
            cat(&[default(&good), matched(&listed(missing), b"")]),
            crl,
            false,
        ),
        // 既定の側の失効リストのファイルは、読めても断る。読めない方を緩くしない
        (
            "default list: plaintext to TLS",
            plain(),
            default(&tls(combined(missing), b"")),
            crl,
            false,
        ),
        // 空のファイルだから当たっていた。送り方が同じでも、ファイルの失敗に数えない
        (
            "default list: the same TLS",
            default(&tls(combined(file), b"")),
            default(&tls(combined(file), b"")),
            crl,
            false,
        ),
        (
            "number: plaintext to TLS",
            plain(),
            default(&strange),
            number,
            false,
        ),
        (
            "number: raw_buffer to TLS",
            default(&raw),
            default(&strange),
            number,
            false,
        ),
        (
            "number: plaintext to a match",
            plain(),
            matched(&good, &unknown),
            "TransportSocketMatch.99",
            false,
        ),
        (
            "number: plaintext to inner TLS",
            default(&inner(&raw)),
            default(&inner(&strange)),
            number,
            false,
        ),
        (
            "number: the same TLS",
            default(&good),
            default(&strange),
            number,
            true,
        ),
        (
            "number: TLS in a match",
            matched(&good, b""),
            default(&strange),
            number,
            true,
        ),
        (
            "number: inner plaintext",
            default(&inner(&raw)),
            default(&with_unknown(inner(&raw))),
            "TransportSocket.99",
            true,
        ),
        // 平文の道。前の版に在って更新に無ければ閉じる
        (
            "number: auto mTLS to TLS",
            auto(&good),
            default(&strange),
            number,
            false,
        ),
        (
            "number: auto mTLS to auto mTLS",
            auto(&good),
            auto(&strange),
            number,
            true,
        ),
        (
            "number: TLS to auto mTLS",
            default(&good),
            auto(&strange),
            number,
            true,
        ),
        (
            "number: TLS to plaintext",
            default(&good),
            default(&with_unknown(raw.clone())),
            "TransportSocket.99",
            true,
        ),
        // 何にでも一致する項の後ろ（平文のクラスタの送り方）には届かない
        (
            "number: auto mTLS to TLS for every match",
            auto(&good),
            cat(&[matched(&strange, &sidecar), matched(&good, &anything)]),
            number,
            false,
        ),
        // 文字列でない条件は変換が断るが、項の直下の知らない番号は変換の前に断る。条件の値が違うので、分かれ方は同じでない
        (
            "number: auto mTLS to TLS for a non-string match",
            auto(&good),
            cat(&[
                matched(&good, &cat(&[tls_mode(n(4, 1)), unknown.clone()])),
                matched(&raw, &anything),
            ]),
            "TransportSocketMatch.99",
            false,
        ),
        // 知らない番号が項の送り方の中なら、番号を読む前に条件の値で断る
        (
            "number inside a match with a non-string value",
            auto(&good),
            cat(&[
                matched(&strange, &tls_mode(n(4, 1))),
                matched(&raw, &anything),
            ]),
            "match value of \"tlsMode\" is not a string",
            false,
        ),
        // クラスタの種類が違えば、分かれ方は同じでない
        (
            "number: auto mTLS to original destination TLS",
            auto(&good),
            cat(&[
                original_dst.clone(),
                matched(&raw, &sidecar),
                matched(&strange, &anything),
            ]),
            number,
            false,
        ),
        // 上と逆: 条件の空の項が平文でも、届かないクラスタの送り方の TLS を「求める」に数えるので閉じる（安全な側）
        (
            "number: auto mTLS to original destination plaintext",
            auto(&good),
            cat(&[
                original_dst.clone(),
                matched(&raw, &anything),
                default(&strange),
            ]),
            number,
            false,
        ),
        // 当てた版にも更新にも平文と TLS の両方が在り、分かれ方が違う組
        (
            "number: original destination, plaintext only behind a non-string condition",
            auto(&good),
            cat(&[
                original_dst.clone(),
                matched(&raw, &cat(&[tls_mode(n(4, 1)), unknown.clone()])),
                default(&good),
            ]),
            "TransportSocketMatch.99",
            false,
        ),
        (
            "number: plaintext narrowed to one label",
            auto(&good),
            cat(&[
                matched(&raw, &tls_mode(f(3, "disabled"))),
                matched(&strange, &anything),
            ]),
            number,
            false,
        ),
        (
            "number: original destination in plaintext to auto mTLS",
            cat(&[
                original_dst.clone(),
                matched(&good, &sidecar),
                matched(&raw, &anything),
            ]),
            auto(&strange),
            number,
            false,
        ),
        (
            "number: a TLS match is added",
            auto(&good),
            cat(&[
                matched(&strange, &sidecar),
                matched(&good, &tls_mode(f(3, "mutual"))),
                matched(&raw, &anything),
            ]),
            number,
            false,
        ),
        (
            "number: TLS for the rest under the same matches",
            auto(&good),
            cat(&[auto(&strange), default(&good)]),
            number,
            false,
        ),
        (
            "number: other endpoint metadata for the matches",
            cat(&[auto(&good), endpoints("istio")]),
            cat(&[auto(&strange), endpoints("disabled")]),
            number,
            false,
        ),
        (
            "number: the same endpoints for the matches",
            cat(&[auto(&good), endpoints("istio")]),
            cat(&[auto(&strange), endpoints("istio")]),
            number,
            true,
        ),
        (
            "number: original destination to the same matches",
            cat(&[original_dst.clone(), auto(&good)]),
            cat(&[original_dst.clone(), auto(&strange)]),
            number,
            true,
        ),
        (
            "number: an empty match to no match",
            auto(&good),
            cat(&[matched(&strange, &sidecar), matched(&raw, b"")]),
            number,
            true,
        ),
        // 当てた版に平文の道が無ければ、TLS の中身が違っても残す
        (
            "number: TLS without validation to validated TLS",
            default(&tls(Vec::new(), b"")),
            default(&strange),
            number,
            true,
        ),
        (
            "original destination, a non-string condition without a number",
            auto(&good),
            cat(&[
                original_dst.clone(),
                matched(&raw, &tls_mode(n(4, 1))),
                default(&good),
            ]),
            "match value of \"tlsMode\" is not a string",
            false,
        ),
        // ファイルの失敗では、送り方の外の、検証と送り方の選び方に効く欄も比べる
        (
            "file: auto_san_validation is added",
            default(&listed(file)),
            cat(&[default(&listed(file)), auto_san.clone()]),
            crl,
            false,
        ),
        (
            "file: the same protocol options",
            cat(&[default(&listed(file)), auto_san.clone()]),
            cat(&[default(&listed(file)), auto_san.clone()]),
            crl,
            true,
        ),
        (
            "file: the type changes",
            default(&listed(file)),
            cat(&[original_dst.clone(), default(&listed(file))]),
            crl,
            false,
        ),
        (
            "file: other endpoints for the matches",
            cat(&[matched(&listed(file), b""), assignment("a")]),
            cat(&[matched(&listed(file), b""), assignment("b")]),
            crl,
            false,
        ),
        (
            "file: other endpoints without matches",
            cat(&[default(&listed(file)), assignment("a")]),
            cat(&[default(&listed(file)), assignment("b")]),
            crl,
            true,
        ),
    ];
    let mut subs = Subs::default();
    let mut wrong = Vec::new();
    for (i, (case, old, new, reason, kept)) in rows.into_iter().enumerate() {
        let name = format!("u4-3b-cluster-{i}");
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.cluster_slot(&name)
        };
        let lb = || (**slot.cfg.load()).as_ref().map(|c| c.lb);
        let cluster = |lb: i64, more: &[u8]| cat(&[f(1, &name), n(6, lb), more.to_vec()]);
        let body: &str = match case.starts_with("default list") {
            true => "",
            false => &list,
        };
        #[allow(clippy::disallowed_methods, reason = "試験の用意だけ")]
        std::fs::write(file, body).unwrap();
        let why = apply(
            resp(p::TYPE_CLUSTER, &[(&name, cluster(1, &old))]),
            &mut subs,
        );
        assert_eq!((case, why.as_str()), (case, ""));
        assert_eq!(lb(), Some(LbPolicy::LeastRequest), "{case}");
        #[allow(clippy::disallowed_methods, reason = "試験の用意だけ")]
        std::fs::remove_file(file).unwrap();
        let why = apply(
            resp(p::TYPE_CLUSTER, &[(&name, cluster(2, &new))]),
            &mut subs,
        );
        let want = kept.then_some(LbPolicy::LeastRequest);
        if lb() != want
            || !why.contains(reason)
            || why.contains(KEPT) != kept
            || why.contains("get a 503") == kept
        {
            wrong.push(format!("{case}: {:?}: {why}", lb()));
        }
        let mut gone = resp(p::TYPE_CLUSTER, &[]);
        gone.removed_resources = vec![name];
        handle(gone, &mut subs);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// F-431: 復号できない資源と、断った EDS の理由にも、前の版を残した事を書く（当てた版が無ければ書かない）
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3b_reasons_tell_when_the_previous_version_stays() {
    let name = "u4-3b-kept";
    let ca = root("u4-3b-kept-ca").pem;
    let filter = any(T_RBAC, &f(1, b""));
    let endpoints = |weight: &[u8]| {
        let locality = f(2, f(4, weight));
        cat(&[f(1, name), f(2, locality)])
    };
    let mut subs = Subs::default();
    // 資源の全部で、欄 1 が途中で切れた列は復号できない
    let broken = || vec![0x0a, 5, b'x'];
    for (ty, good) in [
        (p::TYPE_CLUSTER, f(1, name)),
        (p::TYPE_LISTENER, listener(name, 201, &Extra("", b""))),
        (p::TYPE_ROUTE, table(name, 201, &Extra("", b""))),
        (p::TYPE_ENDPOINT, endpoints(&n(1, 3))),
        (p::TYPE_SECRET, cat(&[f(1, name), f(4, f(1, f(3, &ca)))])),
        (p::TYPE_ECDS, cat(&[f(1, name), f(2, &filter)])),
    ] {
        for update in [false, true] {
            if update {
                assert_eq!(
                    apply(resp(ty, &[(name, good.clone())]), &mut subs),
                    "",
                    "{ty}"
                );
            }
            let why = apply(resp(ty, &[(name, broken())]), &mut subs);
            let want = format!(
                "cannot decode {name} ({ty}){}",
                if update { KEPT } else { "" }
            );
            assert_eq!(why, want);
        }
        if ty == p::TYPE_ENDPOINT {
            let bad = endpoints(&f(99, "x"));
            let why = apply(resp(ty, &[(name, bad.clone())]), &mut subs);
            assert!(
                why.contains("UInt32Value.99") && why.ends_with(KEPT),
                "{why}"
            );
            let why = apply(resp(ty, &[("u4-3b-new", bad)]), &mut subs);
            assert!(
                why.contains("UInt32Value.99") && !why.contains(KEPT),
                "{why}"
            );
        }
    }
    for ty in [
        p::TYPE_CLUSTER,
        p::TYPE_LISTENER,
        p::TYPE_ROUTE,
        p::TYPE_ENDPOINT,
    ] {
        let mut gone = resp(ty, &[]);
        gone.removed_resources = vec![name.into()];
        handle(gone, &mut subs);
    }
}

/// F-431: ECDS の既定の設定を読めない事は、NACK の理由に出る。受け口は当て、フィルタは届くまで空のまま（要求は 500）。届いた後の
/// 受け口の更新では、既定の設定を使わないので理由にしない
#[test]
#[serial_test::serial(trust_gen)]
fn f431_u4_3b_unreadable_ecds_default_is_reported() {
    let (name, filter) = ("u4-3b-default", "u4-3b-default-filter");
    let discovery = f(2, any("type.example/x", b""));
    let http = f(5, cat(&[f(1, filter), f(5, discovery)]));
    let mut subs = Subs::default();
    let version = |status| listener(name, status, &Extra("hcm", &http));
    let why = apply(resp(p::TYPE_LISTENER, &[(name, version(201))]), &mut subs);
    assert!(
        why.contains("ECDS default for u4-3b-default-filter: unsupported ECDS filter")
            && why.contains("type.example/x")
            && !why.contains(KEPT),
        "{why}"
    );
    assert_eq!(listener_shape(&subs, name), OLD);
    assert!(subs.gate.ready, "an applied listener must not wait");
    let slot = {
        let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.ecds_slot(filter)
    };
    assert!(slot.filter.load().is_none(), "the filter must stay closed");
    let config = cat(&[f(1, filter), f(2, any(T_RBAC, &f(1, b"")))]);
    assert_eq!(
        apply(resp(p::TYPE_ECDS, &[(filter, config)]), &mut subs),
        ""
    );
    assert!(slot.filter.load().is_some());
    assert_eq!(
        apply(resp(p::TYPE_LISTENER, &[(name, version(201))]), &mut subs),
        ""
    );
    let mut gone = resp(p::TYPE_LISTENER, &[]);
    gone.removed_resources = vec![name.into()];
    handle(gone, &mut subs);
}

/// F-431: 一致の条件に文字列でない値の在るクラスタは、初回も更新も閉じる。値を落とすと条件が減り、一致が広がる
#[test]
#[serial_test::serial(trust_gen)]
fn f431_b1314_non_string_match_values_are_refused() {
    // `tlsMode` = `value`（`Value` の欄）の項。送り方は平文
    let entry = |value: Vec<u8>| {
        let condition = f(1, cat(&[f(1, "tlsMode"), f(2, value)]));
        f(43, cat(&[f(2, condition), f(3, f(1, "raw_buffer"))]))
    };
    let number = cat(&[vec![0x11], 1f64.to_le_bytes().to_vec()]);
    let values = [
        ("null", n(1, 0)),
        ("number", number),
        ("bool", n(4, 1)),
        ("struct", f(5, "")),
        ("list", f(6, "")),
        ("unset", Vec::new()),
    ];
    let mut subs = Subs::default();
    for (i, (case, value)) in values.into_iter().enumerate() {
        let name = format!("u4-3d-value-{i}");
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.cluster_slot(&name)
        };
        let cluster = |more: &[u8]| {
            resp(
                p::TYPE_CLUSTER,
                &[(&name, cat(&[f(1, &name), more.to_vec()]))],
            )
        };
        let good = entry(f(3, "istio"));
        let bad = cat(&[good.clone(), entry(value)]);
        let refused = |why: &str| {
            why.contains("transport_socket_matches[1]: match value of \"tlsMode\" is not a string")
                && why.contains("get a 503")
                && !why.contains(KEPT)
        };

        let why = apply(cluster(&bad), &mut subs);
        assert!(refused(&why) && slot.cfg.load().is_none(), "{case}: {why}");
        assert_eq!(
            (case, apply(cluster(&good), &mut subs).as_str()),
            (case, "")
        );
        assert!(slot.cfg.load().is_some(), "{case}");
        let why = apply(cluster(&bad), &mut subs);
        assert!(refused(&why) && slot.cfg.load().is_none(), "{case}: {why}");

        let mut gone = resp(p::TYPE_CLUSTER, &[]);
        gone.removed_resources = vec![name];
        handle(gone, &mut subs);
    }
}

/// B-1315: ORIGINAL_DST の相手はメタデータを持たないので、一致の表で当たるのは条件の空の項だけ。ワーカーはこの種類の
/// クラスタでは `tls_default` だけを見るので、変換で解く
#[test]
#[serial_test::serial(trust_gen)]
fn f431_b1315_original_destination_takes_the_first_unconditional_match() {
    let ca = root("u4-3d-origdst-ca").pem;
    let context = f(1, f(3, f(1, f(3, &ca))));
    let tls = cat(&[
        f(1, "envoy.transport_sockets.tls"),
        f(3, any(p::T_UPSTREAM_TLS, &context)),
    ]);
    let raw = f(1, "raw_buffer");
    let inner = cat(&[
        f(1, "envoy.transport_sockets.internal_upstream"),
        f(3, any(p::T_INTERNAL_UPSTREAM, &f(3, &raw))),
    ]);
    let condition = |key: &str, value: &str| f(2, f(1, cat(&[f(1, key), f(2, f(3, value))])));
    let sidecar = condition("tlsMode", "istio");
    let tunnel = condition("tunnel", "http");
    let anything = f(2, "");
    let matched = |socket: &[u8], condition: &[u8]| f(43, cat(&[f(3, socket), condition.to_vec()]));
    let default = |socket: &[u8]| f(24, socket);
    let (original_dst, fixed) = (4, 0);
    // （何を, クラスタの種類, 欄, `tls_default` が TLS か）
    let rows = [
        (
            "TLS for every peer after a conditional one",
            original_dst,
            cat(&[matched(&raw, &sidecar), matched(&tls, &anything)]),
            true,
        ),
        ("no match field", original_dst, matched(&tls, &[]), true),
        (
            "only a conditional entry",
            original_dst,
            matched(&tls, &sidecar),
            false,
        ),
        (
            "only a conditional entry, TLS socket",
            original_dst,
            cat(&[matched(&raw, &sidecar), default(&tls)]),
            true,
        ),
        (
            "the table comes before the TLS socket",
            original_dst,
            cat(&[matched(&raw, &anything), default(&tls)]),
            false,
        ),
        (
            "the first unconditional entry",
            original_dst,
            cat(&[matched(&tls, &anything), matched(&raw, &anything)]),
            true,
        ),
        // istiod 1.31.1 の控えの、headless のサービスのクラスタの形
        (
            "headless service of the fixtures",
            original_dst,
            cat(&[matched(&inner, &tunnel), matched(&raw, &anything)]),
            false,
        ),
        // ほかの種類は、ワーカーが接続先ごとに表を引く
        ("static cluster", fixed, matched(&tls, &anything), false),
    ];
    let mut subs = Subs::default();
    for (i, (case, kind, more, want)) in rows.into_iter().enumerate() {
        let name = format!("u4-3d-origdst-{i}");
        let slot = {
            let mut reg = state().registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.cluster_slot(&name)
        };
        let body = cat(&[f(1, &name), n(2, kind), more]);
        let why = apply(resp(p::TYPE_CLUSTER, &[(&name, body)]), &mut subs);
        assert_eq!((case, why.as_str()), (case, ""));
        let cfg = (**slot.cfg.load()).clone().expect(case);
        assert_eq!((case, cfg.tls_default.is_some()), (case, want));

        let mut gone = resp(p::TYPE_CLUSTER, &[]);
        gone.removed_resources = vec![name];
        handle(gone, &mut subs);
    }
}
