//! B-1026・B-1325・B-1326: 読めない認可・網・プロトコルの種類・既定のポリシーは、許可に化けずに閉じる。制御プレーンが送る形の
//! ポリシーを変換に通し、相手ごとの判定（L4 と、HTTP・gRPC のルート）を見る。

use super::failure_tests::field;
use super::route_hosts_tests::{authz, server};
use super::*;
use crate::mesh::l7::{self, ReqView};
use crate::mesh::linkerd::conn;
use prost::Message;

const WEB: &str = "web.default.serviceaccount.identity.linkerd.cluster.local";

fn dst() -> SocketAddr {
    "10.0.0.5:80".parse().unwrap()
}

/// L4 の判定
fn tcp(ic: &InCfg, ip: &str, id: Option<&str>) -> bool {
    conn::tcp_authorized(ic, dst(), SocketAddr::new(ip.parse().unwrap(), 4000), id)
}

/// HTTP の要求のルートの判定（`/live` は GET、ほかは gRPC のルートにも当たる POST）
fn http(ic: &InCfg, host: &str, path: &str, ip: &str, id: Option<&str>) -> bool {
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
fn read(srv: &p::Server) -> (InCfg, Option<String>) {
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

const PEERS: [(&str, Option<&str>); 4] = [
    ("10.1.2.3", None),
    ("10.1.2.3", Some(WEB)),
    ("2001:db8::1", None),
    ("2001:db8::1", Some(WEB)),
];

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
