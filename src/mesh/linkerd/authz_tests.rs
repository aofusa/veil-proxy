//! B-1026・B-1325・B-1326: 読めない認可・網・プロトコルの種類・既定のポリシーは、許可に化けずに閉じる。制御プレーンが送る形の
//! ポリシーを変換に通し、相手ごとの判定（L4 と、HTTP・gRPC のルート）を見る。

use super::failure_tests::field;
use super::route_hosts_tests::{authz, server};
use super::*;
use crate::mesh::l7::{self, ReqView};
use crate::mesh::linkerd::conn;
use prost::Message;

pub(super) const WEB: &str = "web.default.serviceaccount.identity.linkerd.cluster.local";

fn dst() -> SocketAddr {
    "10.0.0.5:80".parse().unwrap()
}

/// L4 の判定
pub(super) fn tcp(ic: &InCfg, ip: &str, id: Option<&str>) -> bool {
    conn::tcp_authorized(ic, dst(), SocketAddr::new(ip.parse().unwrap(), 4000), id)
}

/// HTTP の要求のルートの判定（`/live` は GET、ほかは gRPC のルートにも当たる POST）
pub(super) fn http(ic: &InCfg, host: &str, path: &str, ip: &str, id: Option<&str>) -> bool {
    let c = conn::ctx(
        ic.hcm.clone(),
        Direction::Inbound,
        dst(),
        SocketAddr::new(ip.parse().unwrap(), 4000),
        id.map(str::to_string),
    );
    let req = ReqView {
        method: if path == "/live" { b"GET" } else { b"POST" },
        path: path.as_bytes(),
        authority: host.as_bytes(),
        headers: &[],
        scheme: b"http",
    };
    l7::route_authorized(&c, &req)
}

/// 変換と、閉じた物の文
pub(super) fn read(srv: &p::Server) -> (InCfg, Option<String>) {
    let cfg = Config::for_test("all-unauthenticated");
    let (ic, notes) = collect_notes(|| translate_inbound(&cfg, 80, srv));
    (ic.unwrap(), notes.closed_summary())
}

fn net(ip: &str, prefix_len: u32) -> p::IpNetwork {
    p::IpNetwork {
        ip: Some(p::IpAddress::from_ip(ip.parse().unwrap())),
        prefix_len,
    }
}

/// `nets`（網と除外）の中の相手なら誰でも許す認可 `named`
fn on(nets: Vec<(Option<p::IpNetwork>, Vec<p::IpNetwork>)>) -> p::Authz {
    p::Authz {
        networks: nets
            .into_iter()
            .map(|(net, except)| p::Network { net, except })
            .collect(),
        metadata: Some(p::Metadata {
            kind: Some(p::metadata::Kind::Default("named".into())),
        }),
        ..authz(None)
    }
}

/// 誰でも許す網の、認証の条件が `body`（`Authn` のバイト列）の認可
fn with_authn(body: Option<&[u8]>) -> p::Authz {
    p::Authz {
        authentication: body.map(|b| p::Authn::decode(b).unwrap()),
        ..on(vec![
            (Some(net("0.0.0.0", 0)), vec![]),
            (Some(net("::", 0)), vec![]),
        ])
    }
}

/// どの相手にも一致しないはずの認可と、警告に出る文
fn unreadable() -> Vec<(p::Authz, &'static str)> {
    let all = || net("0.0.0.0", 0);
    // アドレスの種類が、veil の知らない番号の物
    let unknown_ip = || p::IpNetwork::decode(&field(1, &field(9, &[]))[..]).unwrap();
    let no_ip = || p::IpNetwork {
        ip: None,
        prefix_len: 0,
    };
    let one = |n: Option<p::IpNetwork>, except: Vec<p::IpNetwork>| on(vec![(n, except)]);
    vec![
        (with_authn(None), "authentication is missing"),
        (with_authn(Some(&[])), "authentication.permit cannot"),
        (
            with_authn(Some(&field(9, &[]))),
            "authentication.permit cannot",
        ),
        (
            with_authn(Some(&field(2, &[]))),
            "authentication.meshTLS.clients cannot",
        ),
        (
            with_authn(Some(&field(2, &field(9, &[])))),
            "authentication.meshTLS.clients cannot",
        ),
        (on(vec![]), "there is no usable network"),
        (one(None, vec![]), "networks[0]: net is missing"),
        (
            one(Some(no_ip()), vec![]),
            "networks[0]: the address cannot be read",
        ),
        (
            one(Some(unknown_ip()), vec![]),
            "networks[0]: the address cannot be read",
        ),
        (
            one(Some(all()), vec![unknown_ip()]),
            "networks[0]: except[0]: the address cannot be read",
        ),
        (
            one(Some(all()), vec![net("192.0.2.0", 24), no_ip()]),
            "networks[0]: except[1]: the address cannot be read",
        ),
        (
            one(Some(all()), vec![net("192.0.2.0", 33)]),
            "networks[0]: except[0]: the prefix length 33 of 192.0.2.0 is out of range",
        ),
        (
            one(Some(net("::", 0)), vec![net("fd00::", 129)]),
            "networks[0]: except[0]: the prefix length 129 of fd00:: is out of range",
        ),
        (
            one(Some(net("10.1.2.3", 33)), vec![]),
            "networks[0]: the prefix length 33 of 10.1.2.3 is out of range",
        ),
        (
            one(Some(net("192.0.2.0", 256)), vec![]),
            "networks[0]: the prefix length 256 of 192.0.2.0 is out of range",
        ),
        (
            one(Some(net("2001:db8::1", 129)), vec![]),
            "networks[0]: the prefix length 129 of 2001:db8::1 is out of range",
        ),
        (
            one(Some(net("fd00::", 256)), vec![]),
            "networks[0]: the prefix length 256 of fd00:: is out of range",
        ),
    ]
}

pub(super) const PEERS: [(&str, Option<&str>); 4] = [
    ("10.1.2.3", None),
    ("10.1.2.3", Some(WEB)),
    ("2001:db8::1", None),
    ("2001:db8::1", Some(WEB)),
];

/// 読めない認可は、どの相手にも一致しない。Server の認可でも、ルートの認可（HTTP・gRPC）でも
#[test]
fn b1026_an_unreadable_authorization_matches_no_client() {
    for (bad, said) in unreadable() {
        for (ip, id) in PEERS {
            let (ic, _) = read(&server(false, vec![], vec![bad.clone()]));
            assert!(!tcp(&ic, ip, id), "{said}: {ip} {id:?}");
            assert!(!http(&ic, "a.test", "/", ip, id), "{said}: {ip} {id:?}");
            for grpc in [false, true] {
                let route = ("r", vec![], vec![bad.clone()]);
                let (ic, _) = read(&server(grpc, vec![route], vec![]));
                assert!(!http(&ic, "a.test", "/s/M", ip, id), "{said}: {ip} {id:?}");
            }
        }
    }
    // 警告の文は、判定を全部見た後で見る（開いた時に、赤の理由が判定になる）
    for (bad, said) in unreadable() {
        let (_, closed) = read(&server(false, vec![], vec![bad]));
        let closed = closed.expect("noted");
        assert!(
            closed.contains("authorization \"named\"") && closed.contains(said),
            "{said}: {closed}"
        );
    }
}

/// 読めない認可の隣の、読める認可は今までどおり効く
#[test]
fn b1026_a_readable_authorization_still_matches_next_to_an_unreadable_one() {
    for (bad, said) in unreadable() {
        let (ic, _) = read(&server(false, vec![], vec![bad, authz(Some(WEB))]));
        for (ip, id) in PEERS {
            let want = id.is_some();
            assert_eq!(tcp(&ic, ip, id), want, "{said}: {ip} {id:?}");
            assert_eq!(http(&ic, "a.test", "/", ip, id), want, "{said}: {ip}");
        }
    }
}

/// 1 つの認可の中では、読めない網の項だけが外れる。除外の読めない項は、除外だけでなく項ごと外れる
#[test]
fn b1026_an_unreadable_network_is_dropped_as_a_whole() {
    let ten = || (Some(net("10.0.0.0", 8)), vec![net("10.255.0.0", 16)]);
    let bad = (Some(net("192.0.2.0", 24)), vec![net("192.0.2.128", 99)]);
    let (ic, closed) = read(&server(false, vec![], vec![on(vec![bad, ten()])]));
    assert!(tcp(&ic, "10.1.2.3", None));
    assert!(!tcp(&ic, "10.255.1.1", None));
    assert!(!tcp(&ic, "192.0.2.1", None) && !tcp(&ic, "192.0.2.200", None));
    let closed = closed.expect("noted");
    assert!(
        closed.contains("networks[0]: except[0]") && !closed.contains("no usable network"),
        "{closed}"
    );
}

/// 正しい省略（`prefix_len` = 0・空の IPv6）と、上限ちょうどの桁は読む。「ID は問わない」mTLS も今までどおり
#[test]
fn b1026_readable_authorizations_keep_their_meaning() {
    // `IPNetwork{ip: IPAddress{ipv6: IPv6{}}}` のバイト列（制御プレーンの `::/0`）
    let v6_any = p::IpNetwork::decode(&field(1, &field(2, &[]))[..]).unwrap();
    let both = vec![(Some(net("0.0.0.0", 0)), vec![]), (Some(v6_any), vec![])];
    let hosts = vec![
        (Some(net("10.1.2.3", 32)), vec![]),
        (Some(net("2001:db8::1", 128)), vec![]),
    ];
    // `meshTLS { unauthenticated {} }`
    let mesh = with_authn(Some(&field(2, &field(1, &[]))));
    for (a, want) in [
        (on(both), [true; 4]),
        (on(hosts), [true; 4]),
        (mesh, [false, true, false, true]),
    ] {
        let (ic, closed) = read(&server(false, vec![], vec![a.clone()]));
        assert_eq!(closed, None);
        assert_eq!(PEERS.map(|(ip, id)| tcp(&ic, ip, id)), want, "{a:?}");
    }
    // 上限ちょうどの桁は、そのアドレスだけ
    let (ic, _) = read(&server(
        false,
        vec![],
        vec![on(vec![(Some(net("10.1.2.3", 32)), vec![])])],
    ));
    assert!(tcp(&ic, "10.1.2.3", None) && !tcp(&ic, "10.1.2.4", None));
}

/// 種類の読めないプロトコルは、検出に化けずにポートを断る。後から読めるポリシーが届けば開く
#[test]
fn b1026_an_unknown_inbound_protocol_refuses_the_port() {
    let cfg = Config::for_test("all-unauthenticated");
    let open = server(false, vec![], vec![authz(None)]);
    let mut bytes = field(1, &field(9, &[]));
    bytes.extend(field(3, &authz(None).encode_to_vec()));
    let unknown = p::Server::decode(&bytes[..]).unwrap();
    let missing = p::Server {
        protocol: None,
        ..open.clone()
    };
    for srv in [unknown, missing] {
        assert_eq!(srv.authorizations.len(), 1);
        let t = InPort {
            cfg: ArcSwapOption::empty(),
        };
        let now = || t.cfg.load_full().unwrap();
        for before in [None, Some(Arc::new(default_inbound(&cfg, 80)))] {
            t.cfg.store(before);
            crate::mesh::wire::take_told();
            apply_inbound(&cfg, 80, &t, &srv);
            let told = crate::mesh::wire::take_told();
            assert!(
                told.iter()
                    .any(|l| l.contains("port 80: the protocol cannot be read")),
                "{told:?}"
            );
            assert_eq!(now().proto, InProto::Opaque);
            for (ip, id) in PEERS {
                assert!(!tcp(&now(), ip, id) && !http(&now(), "a.test", "/", ip, id));
            }
        }
        apply_inbound(&cfg, 80, &t, &open);
        assert!(tcp(&now(), "10.1.2.3", None) && http(&now(), "a.test", "/", "10.1.2.3", None));
    }
}

/// 既定のポリシーの名前と、クラスタの網の変数の組。相手は（網の中, 網の外, IPv6 の網の中）×（ID 無し, 在り）
#[test]
fn b1026_default_policy_names() {
    const NETS: &str = "10.0.0.0/8, 192.168.0.0/16,fd00::/8";
    const NONE: [bool; 6] = [false; 6];
    let cases: &[(Option<&str>, Option<&str>, [bool; 6], Option<&str>)] = &[
        (Some("deny"), Some(NETS), NONE, None),
        // `all-*` の網は IPv4 と IPv6 の全部（B-1332）
        (
            Some("all-authenticated"),
            None,
            [false, true, false, true, false, true],
            None,
        ),
        (Some("all-unauthenticated"), None, [true; 6], None),
        (
            Some("cluster-authenticated"),
            Some(NETS),
            [false, true, false, false, false, true],
            None,
        ),
        (
            Some("cluster-unauthenticated"),
            Some(NETS),
            [true, true, false, false, true, true],
            None,
        ),
        (
            Some("audit"),
            None,
            [true; 6],
            Some("audit records are not supported"),
        ),
        // 変数が無い時は all-unauthenticated
        (None, None, [true; 6], None),
        (Some(""), Some(NETS), NONE, Some("unknown value \"\"")),
        (
            Some("allow-some"),
            Some(NETS),
            NONE,
            Some("unknown value \"allow-some\""),
        ),
        (
            Some("All-Unauthenticated"),
            None,
            NONE,
            Some("unknown value"),
        ),
    ];
    let check = |name: Option<&str>, nets: Option<&str>, want: [bool; 6], said: Option<&str>| {
        let (policy, warning) = DefaultPolicy::read(|n| {
            match n {
                "LINKERD2_PROXY_INBOUND_DEFAULT_POLICY" => name,
                "LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS" => nets,
                _ => panic!("{n}"),
            }
            .map(str::to_string)
        });
        let mut cfg = Config::for_test("deny");
        cfg.default_policy = policy;
        let ic = default_inbound(&cfg, 80);
        let peers = ["10.1.2.3", "203.0.113.9", "fd00::1"]
            .iter()
            .flat_map(|ip| [(*ip, None), (*ip, Some(WEB))]);
        for ((ip, id), want) in peers.zip(want) {
            assert_eq!(tcp(&ic, ip, id), want, "{name:?} {nets:?} {ip} {id:?}");
            assert_eq!(
                http(&ic, "a.test", "/", ip, id),
                want,
                "{name:?} {nets:?} {ip} {id:?}"
            );
        }
        match said {
            None => assert_eq!(warning, None),
            Some(s) => {
                let w = warning.expect("a warning");
                assert!(w.contains(s), "{w}");
            }
        }
    };
    for (name, nets, want, said) in cases {
        check(*name, *nets, *want, *said);
    }
    // B-1332: クラスタの網の外の IPv6 の相手
    for (name, want) in [
        ("all-unauthenticated", true),
        ("audit", true),
        ("deny", false),
        ("cluster-unauthenticated", false),
    ] {
        let (policy, _) = DefaultPolicy::read(|n| {
            match n {
                "LINKERD2_PROXY_INBOUND_DEFAULT_POLICY" => Some(name),
                _ => Some(NETS),
            }
            .map(str::to_string)
        });
        let mut cfg = Config::for_test("deny");
        cfg.default_policy = policy;
        let ic = default_inbound(&cfg, 80);
        assert_eq!(tcp(&ic, "2001:db8::1", None), want, "{name}");
        assert_eq!(
            http(&ic, "a.test", "/", "2001:db8::1", None),
            want,
            "{name}"
        );
    }
    for name in ["cluster-authenticated", "cluster-unauthenticated"] {
        for (nets, said) in [
            (None, "is not set"),
            (Some(""), "is empty"),
            (Some(" , "), "is empty"),
            (Some("10.0.0.0/8,x"), "not a network (\"x\")"),
            (Some("10.0.0.0/8,10.0.0.0"), "not a network"),
            (Some("10.0.0.0/33"), "not a network"),
            (Some("10.0.0.0/256"), "not a network"),
            (Some("10.0.0.0/"), "not a network"),
            (Some("10.0.0.0/+8"), "not a network"),
            (Some("10.0.0.0/8,fd00::/129"), "not a network"),
        ] {
            check(Some(name), nets, NONE, Some(said));
        }
    }
}

/// 本物の制御プレーンの inbound の応答（認可 12 件）は、1 つも閉じず、相手ごとの判定も応答に書いてあるとおり
#[test]
fn b1026_fixture_authorizations_keep_their_verdicts() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/linkerd/edge-26.10.1");
    // `tests/` を含まない配布物（イメージのビルド）では飛ばす
    if !dir.is_dir() {
        eprintln!("skipping: {} is not there", dir.display());
        return;
    }
    let id = |sa: &str| format!("{sa}.l5d-veil.serviceaccount.identity.linkerd.cluster.local");
    let (client, other) = (id("client"), id("other"));
    // `10.0.0.0/8` の中・その除外の `10.255.0.0/16` の中・`192.0.2.0/24` の中・どれでもない所
    let peers = [
        ("10.1.2.3", None),
        ("10.255.1.1", None),
        ("192.0.2.7", None),
        ("203.0.113.9", None),
        ("2001:db8::1", None),
        ("203.0.113.9", Some(client.as_str())),
        ("2001:db8::1", Some(client.as_str())),
        ("203.0.113.9", Some(other.as_str())),
    ];
    let (all, none) = ([true; 8], [false; 8]);
    let ids = [false, false, false, false, false, true, true, false];
    let nets_or_ids = [true, false, true, false, false, true, true, false];
    let mut count = 0;
    // （応答, L4 の判定, HTTP・gRPC の `/x` の判定）
    for (file, l4, l7) in [
        ("client/0000", all, all),
        ("client2/0000", all, all),
        ("fortio/0000", all, all),
        ("fortio/0001", all, all),
        ("fortio/0002", ids, ids),
        // 認可の無い opaque の Server（表が無いので HTTP の要求も断る）
        ("fortio/0003", none, none),
        ("whoami/0000", all, all),
        ("whoami/0001", ids, nets_or_ids),
    ] {
        let path = dir.join(format!("{file}-InboundServerPolicies.WatchPort.pb"));
        // 理由付き allow: 試験は控えを同期 I/O で読む（データプレーンの外）
        #[allow(clippy::disallowed_methods)]
        let raw = std::fs::read(path).unwrap();
        let srv = p::Server::decode(&raw[..]).unwrap();
        use p::inbound_protocol::Kind as K;
        count += srv.authorizations.len();
        count += match srv.protocol.as_ref().unwrap().kind.as_ref().unwrap() {
            K::Detect(d) => d.http_routes.iter().map(|r| r.authorizations.len()).sum(),
            K::Http1(h) | K::Http2(h) => h.routes.iter().map(|r| r.authorizations.len()).sum(),
            K::Grpc(g) => g.routes.iter().map(|r| r.authorizations.len()).sum(),
            K::Opaque(_) | K::Tls(_) => 0usize,
        };
        let (ic, closed) = read(&srv);
        assert_eq!(closed, None, "{file}");
        assert_eq!(peers.map(|(ip, id)| tcp(&ic, ip, id)), l4, "{file}");
        let at = |path: &str| peers.map(|(ip, id)| http(&ic, "whoami", path, ip, id));
        assert_eq!(at("/x"), l7, "{file}");
        // probe のルートの認可（在る応答では誰でも）。gRPC のルートは GET に当たらない
        let live = if file == "fortio/0002" { none } else { l7 };
        assert_eq!(at("/live"), live, "{file}");
    }
    assert_eq!(count, 12);
}
