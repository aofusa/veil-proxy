//! B-1027: 制御プレーンの `tls_params`（TLS の版・暗号スイート・鍵交換の群）が、受け口とクラスタの rustls の構成に
//! 効くことと、守れない指定を拒否することの試験。制御プレーンのバイト列から始め、メモリの中のハンドシェイクで確かめる。

use super::proto as p;
use super::translate;
use crate::mesh::identity::test_pki::*;
use crate::mesh::identity::{set_cert_der, PROVIDER};
use crate::mesh::model::ChainAction;
use prost::Message as _;
use rustls::version::{TLS12, TLS13};
use rustls::{CipherSuite as C, NamedGroup as G, ProtocolVersion as V, SupportedProtocolVersion};
use std::sync::Arc;

const URI: &str = "spiffe://cluster.local/ns/demo/sa/srv";
/// istiod 1.31.1 がサイドカーの受け口へ出す一覧（実物の写しと同じ順）
const ISTIOD_SUITES: &[&str] = &[
    "ECDHE-ECDSA-AES256-GCM-SHA384",
    "ECDHE-RSA-AES256-GCM-SHA384",
    "ECDHE-ECDSA-AES128-GCM-SHA256",
    "ECDHE-RSA-AES128-GCM-SHA256",
    "AES256-GCM-SHA384",
    "AES128-GCM-SHA256",
];

/// 長さの付いた欄（メッセージ・文字列・バイト列）。
fn f(tag: u32, body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3 | 2), &mut out);
    prost::encoding::encode_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// 数の欄。
fn n(tag: u32, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    prost::encoding::encode_varint(u64::from(tag << 3), &mut out);
    prost::encoding::encode_varint(v, &mut out);
    out
}

/// `TlsParameters`（版は `TlsProtocol` の値。0 = 指定なし）
fn params(min: u64, max: u64, suites: &[&str], curves: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    if min != 0 {
        out.extend(n(1, min));
    }
    if max != 0 {
        out.extend(n(2, max));
    }
    out.extend(suites.iter().flat_map(|s| f(3, s)));
    out.extend(curves.iter().flat_map(|c| f(4, c)));
    out
}

/// 受け口の変換。`tls` は `tls_params`（`None` = 欄なし）。証明書は SDS の名前 `cert`
fn listener(
    tls: Option<&[u8]>,
    cert: &str,
) -> Result<Arc<crate::mesh::model::DownstreamTls>, String> {
    listener_with_context(tls, cert, &[])
}

/// [`listener`] の、`DownstreamTlsContext` の欄 `extra` を足す形
fn listener_with_context(
    tls: Option<&[u8]>,
    cert: &str,
    extra: &[u8],
) -> Result<Arc<crate::mesh::model::DownstreamTls>, String> {
    let mut common = tls.map(|t| f(1, t)).unwrap_or_default();
    common.extend(f(6, f(1, cert)));
    let context = [f(1, common), extra.to_vec()].concat();
    let socket = [
        f(1, "envoy.transport_sockets.tls"),
        f(3, [f(1, p::T_DOWNSTREAM_TLS), f(2, context)].concat()),
    ]
    .concat();
    let l = p::Listener {
        name: "virtualInbound".into(),
        address: Some(p::Address {
            address: Some(p::address::Address::SocketAddress(p::SocketAddress {
                address: "127.0.0.1".into(),
                port_value: 15006,
            })),
        }),
        filter_chains: vec![p::FilterChain {
            transport_socket: Some(p::TransportSocket::decode(&socket[..]).unwrap()),
            ..Default::default()
        }],
        ..Default::default()
    };
    // 読めない鎖は閉じて当て、理由を NACK に足す。ここでは拒否として返す
    let (l, notes) = crate::mesh::httpcore::collect_notes(|| {
        translate::listener(&l, &mut crate::mesh::state::Registry::default())
    });
    let l = l?;
    match notes.closed_summary() {
        Some(e) => {
            assert!(matches!(l.chains[0].action, ChainAction::Close));
            assert!(l.chains[0].tls.is_none());
            Err(e)
        }
        None => Ok(l.chains[0].tls.clone().expect("downstream TLS")),
    }
}

/// クラスタの変換。上流への 3 つの構成（TCP・HTTP/1.1・HTTP/2）を返す
fn cluster(tls: Option<&[u8]>, ca: &Ca) -> Result<[Arc<rustls::ClientConfig>; 3], String> {
    let mut common = tls.map(|t| f(1, t)).unwrap_or_default();
    // `validation_context`（3）の `trusted_ca`（インラインの文字列）
    common.extend(f(3, f(1, f(3, &ca.pem))));
    let socket = [
        f(1, "envoy.transport_sockets.tls"),
        f(3, [f(1, p::T_UPSTREAM_TLS), f(2, f(1, common))].concat()),
    ]
    .concat();
    let c = p::Cluster::decode(&[f(1, "b1027"), f(24, socket)].concat()[..]).unwrap();
    assert!(c.transport_socket.is_some());
    let t = translate::cluster(&c)?.tls_default.expect("upstream TLS");
    Ok([t.tcp.clone(), t.h1.clone(), t.h2.clone()])
}

/// 相手の側の絞り（空 = 絞らない）
#[derive(Clone, Copy)]
struct Peer {
    versions: &'static [&'static SupportedProtocolVersion],
    suites: &'static [C],
    groups: &'static [G],
}

const ANY: Peer = Peer {
    versions: &[&TLS13, &TLS12],
    suites: &[],
    groups: &[],
};
const ONLY12: Peer = Peer {
    versions: &[&TLS12],
    ..ANY
};
const ONLY13: Peer = Peer {
    versions: &[&TLS13],
    ..ANY
};
const CHACHA12: Peer = Peer {
    versions: &[&TLS12],
    suites: &[C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256],
    ..ANY
};
const AES128_12: Peer = Peer {
    versions: &[&TLS12],
    suites: &[C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256],
    ..ANY
};
const AES256_12: Peer = Peer {
    versions: &[&TLS12],
    suites: &[C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384],
    ..ANY
};
const CHACHA13: Peer = Peer {
    versions: &[&TLS13],
    suites: &[C::TLS13_CHACHA20_POLY1305_SHA256],
    ..ANY
};
const X25519: Peer = Peer {
    groups: &[G::X25519],
    ..ANY
};
const P384: Peer = Peer {
    groups: &[G::secp384r1],
    ..ANY
};

impl Peer {
    fn provider(self) -> Arc<rustls::crypto::CryptoProvider> {
        let mut p = (**PROVIDER).clone();
        if !self.suites.is_empty() {
            // `suites` の順を、相手の好みの順にする
            p.cipher_suites = self
                .suites
                .iter()
                .filter_map(|id| PROVIDER.cipher_suites.iter().find(|s| s.suite() == *id))
                .copied()
                .collect();
        }
        if !self.groups.is_empty() {
            p.kx_groups.retain(|g| self.groups.contains(&g.name()));
        }
        Arc::new(p)
    }

    fn client(self, ca: &Ca) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der.clone()).unwrap();
        Arc::new(
            rustls::ClientConfig::builder_with_provider(self.provider())
                .with_protocol_versions(self.versions)
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    fn server(self, leaf: &Leaf) -> Arc<rustls::ServerConfig> {
        Arc::new(
            rustls::ServerConfig::builder_with_provider(self.provider())
                .with_protocol_versions(self.versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf.der.clone()], leaf.key())
                .unwrap(),
        )
    }
}

/// 握手できれば、交渉した版とスイート
fn shake(client: Arc<rustls::ClientConfig>, server: Arc<rustls::ServerConfig>) -> Option<(V, C)> {
    let mut pair = Pair::new(client, server, "srv.test");
    pair.handshake(false).ok()?;
    Some((
        pair.s.protocol_version().unwrap(),
        pair.s.negotiated_cipher_suite().unwrap().suite(),
    ))
}

/// 受け口の試験の PKI。`name` は試験ごとに別の SDS の秘密の名前
fn inbound_pki(name: &str, serial: u64) -> Ca {
    let ca = root(name);
    let srv = leaf(&ca, serial, "srv.test", URI);
    set_cert_der(name, vec![srv.der.clone()], srv.key()).unwrap();
    ca
}

/// 上流の 3 つの構成が、相手 `peer` との握手で同じ結果になることを確かめて返す
fn out(cfgs: &[Arc<rustls::ClientConfig>; 3], peer: Peer, srv: &Leaf) -> Option<(V, C)> {
    let got: Vec<_> = cfgs
        .iter()
        .map(|c| shake(c.clone(), peer.server(srv)))
        .collect();
    assert!(got[0] == got[1] && got[1] == got[2], "{got:?}");
    got[0]
}

#[test]
fn b1027_inbound_accepts_only_the_listed_tls12_suites() {
    let ca = inbound_pki("b1027-in-suites", 0x1027_0001);
    let t = params(3, 4, ISTIOD_SUITES, &[]);
    let t = listener(Some(&t), "b1027-in-suites").unwrap();
    for cfg in [&t.server_config, &t.server_config_no_alpn] {
        assert_eq!(shake(CHACHA12.client(&ca), cfg.clone()), None);
        assert_eq!(
            shake(AES128_12.client(&ca), cfg.clone()),
            Some((V::TLSv1_2, C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256))
        );
        // この欄は TLS 1.3 のスイートに効かない
        assert_eq!(
            shake(CHACHA13.client(&ca), cfg.clone()),
            Some((V::TLSv1_3, C::TLS13_CHACHA20_POLY1305_SHA256))
        );
    }
}

#[test]
fn b1027_inbound_prefers_the_order_of_the_list() {
    let ca = inbound_pki("b1027-in-order", 0x1027_0002);
    for (first, want) in [
        (
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ),
        (
            "ECDHE-ECDSA-CHACHA20-POLY1305",
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ),
    ] {
        // 最大が TLS 1.2 の時だけ一覧の順（TLS 1.3 を許す時はクライアントの順）
        let t = params(0, 3, &[first, "ECDHE-ECDSA-AES256-GCM-SHA384"], &[]);
        let cfg = listener(Some(&t), "b1027-in-order")
            .unwrap()
            .server_config
            .clone();
        assert!(cfg.ignore_client_order, "{first}");
        assert_eq!(
            shake(ONLY12.client(&ca), cfg),
            Some((V::TLSv1_2, want)),
            "{first}"
        );
    }
}

/// `prefer_client_ciphers` が真なら、最大が TLS 1.2 の一覧でもクライアントの順（偽と指定なしは一覧の順）
#[test]
fn b1027_prefer_client_ciphers_keeps_the_client_order() {
    let ca = inbound_pki("b1027-in-prefer", 0x1027_000a);
    let t = params(
        0,
        3,
        &[
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            "ECDHE-ECDSA-CHACHA20-POLY1305",
        ],
        &[],
    );
    let prefers_chacha = Peer {
        versions: &[&TLS12],
        suites: &[
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ],
        ..ANY
    };
    for (extra, want) in [
        (n(11, 1), C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256),
        (n(11, 0), C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256),
        (Vec::new(), C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256),
    ] {
        let cfg = listener_with_context(Some(&t), "b1027-in-prefer", &extra)
            .unwrap()
            .server_config
            .clone();
        assert_eq!(
            shake(prefers_chacha.client(&ca), cfg),
            Some((V::TLSv1_2, want)),
            "{extra:?}"
        );
    }
}

/// 一覧は許す集合で、TLS 1.3 を許す構成では、選ぶ順はクライアントの順のまま（TLS 1.2 も TLS 1.3 も）
#[test]
fn b1027_inbound_keeps_the_client_order_when_tls13_is_allowed() {
    let ca = inbound_pki("b1027-in-client-order", 0x1027_0009);
    let t = params(
        0,
        0,
        &[
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            "ECDHE-ECDSA-CHACHA20-POLY1305",
        ],
        &[],
    );
    let tls = listener(Some(&t), "b1027-in-client-order").unwrap();
    // クライアントの順は、一覧の順とも提供者の順とも違う
    let prefers_chacha12 = Peer {
        versions: &[&TLS12],
        suites: &[
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ],
        ..ANY
    };
    let prefers_chacha13 = Peer {
        versions: &[&TLS13],
        suites: &[
            C::TLS13_CHACHA20_POLY1305_SHA256,
            C::TLS13_AES_128_GCM_SHA256,
            C::TLS13_AES_256_GCM_SHA384,
        ],
        ..ANY
    };
    for cfg in [&tls.server_config, &tls.server_config_no_alpn] {
        assert!(!cfg.ignore_client_order);
        assert_eq!(
            shake(prefers_chacha12.client(&ca), cfg.clone()),
            Some((V::TLSv1_2, C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256))
        );
        assert_eq!(
            shake(prefers_chacha13.client(&ca), cfg.clone()),
            Some((V::TLSv1_3, C::TLS13_CHACHA20_POLY1305_SHA256))
        );
        // 一覧に無い TLS 1.2 のスイートだけのクライアントは断られる
        assert_eq!(shake(AES256_12.client(&ca), cfg.clone()), None);
    }
}

/// 対応づけられない要素は捨てる（許す一覧なので、名指しの無いスイートは増えない）。捨てた名前は警告に出す
#[test]
fn b1027_unsupported_list_entries_never_widen_the_allowed_set() {
    let ca = inbound_pki("b1027-in-drop", 0x1027_0003);
    let t = params(
        0,
        0,
        &[
            "[ecdhe-ecdsa-aes128-gcm-sha256|ECDHE-ECDSA-CHACHA20-POLY1305]",
            "AES128-GCM-SHA256",
            "ALL",
            "ECDHE+AESGCM",
            "ECDHE-ECDSA-AES128-SHA",
        ],
        &["P-521", "X25519"],
    );
    let _ = crate::mesh::wire::take_told();
    let cfg = listener(Some(&t), "b1027-in-drop")
        .unwrap()
        .server_config
        .clone();
    let told = crate::mesh::wire::take_told();
    assert!(shake(AES128_12.client(&ca), cfg.clone()).is_some());
    assert!(shake(CHACHA12.client(&ca), cfg.clone()).is_some());
    assert_eq!(shake(AES256_12.client(&ca), cfg.clone()), None);
    assert!(shake(X25519.client(&ca), cfg.clone()).is_some());
    assert_eq!(shake(P384.client(&ca), cfg), None);
    let lines: Vec<&str> = told
        .iter()
        .map(String::as_str)
        .filter(|l| l.contains("tls_params"))
        .collect();
    assert_eq!(
        lines,
        [
            "[mesh] tls_params.cipher_suites: ignoring names veil does not support: AES128-GCM-SHA256, ALL, ECDHE+AESGCM, ECDHE-ECDSA-AES128-SHA",
            "[mesh] tls_params.ecdh_curves: ignoring names veil does not support: P-521",
        ]
    );
}

/// 一覧に使えるスイートが 1 つも無ければ、TLS 1.2 を止める。止めた事は警告に出す（空の一覧は、捨てた名前が無くても）
#[test]
fn b1027_list_without_a_usable_suite_disables_tls12() {
    let ca = inbound_pki("b1027-in-none", 0x1027_0004);
    for list in ["AES128-GCM-SHA256", "", ":, "] {
        let t = params(0, 0, &[list], &[]);
        let _ = crate::mesh::wire::take_told();
        let cfg = listener(Some(&t), "b1027-in-none")
            .unwrap()
            .server_config
            .clone();
        let told = crate::mesh::wire::take_told();
        assert!(
            told.iter().any(|l| l.contains("TLS 1.2 is turned off")),
            "{list:?}: {told:?}"
        );
        assert_eq!(shake(ONLY12.client(&ca), cfg.clone()), None);
        assert!(shake(ANY.client(&ca), cfg).is_some_and(|(v, _)| v == V::TLSv1_3));
    }
}

#[test]
fn b1027_inbound_minimum_tls13_refuses_tls12() {
    let ca = inbound_pki("b1027-in-min", 0x1027_0005);
    let t = params(4, 0, ISTIOD_SUITES, &[]);
    let cfg = listener(Some(&t), "b1027-in-min")
        .unwrap()
        .server_config
        .clone();
    assert_eq!(shake(ONLY12.client(&ca), cfg.clone()), None);
    assert!(shake(ONLY13.client(&ca), cfg).is_some());
}

#[test]
fn b1027_inbound_maximum_tls12_never_negotiates_tls13() {
    let ca = inbound_pki("b1027-in-max", 0x1027_0006);
    let t = params(0, 3, &[], &[]);
    let cfg = listener(Some(&t), "b1027-in-max")
        .unwrap()
        .server_config
        .clone();
    assert!(shake(ANY.client(&ca), cfg.clone()).is_some_and(|(v, _)| v == V::TLSv1_2));
    assert_eq!(shake(ONLY13.client(&ca), cfg), None);
}

#[test]
fn b1027_inbound_accepts_only_the_listed_curves() {
    let ca = inbound_pki("b1027-in-curves", 0x1027_0007);
    let t = params(0, 0, &[], &["P-384"]);
    let cfg = listener(Some(&t), "b1027-in-curves")
        .unwrap()
        .server_config
        .clone();
    assert_eq!(shake(X25519.client(&ca), cfg.clone()), None);
    assert!(shake(P384.client(&ca), cfg).is_some());
}

/// 絞りの要らない指定は、指定の無い受け口と同じ
#[test]
fn b1027_inbound_without_restrictions_keeps_the_defaults() {
    let ca = inbound_pki("b1027-in-default", 0x1027_0008);
    for t in [
        None,
        Some(params(0, 0, &[], &[])),
        Some(params(3, 4, &[], &[])),
        Some(params(1, 0, &[], &[])),
    ] {
        let cfg = listener(t.as_deref(), "b1027-in-default")
            .unwrap()
            .server_config
            .clone();
        assert!(!cfg.ignore_client_order, "{t:?}");
        for peer in [CHACHA12, AES256_12, CHACHA13, X25519, P384] {
            assert!(shake(peer.client(&ca), cfg.clone()).is_some(), "{t:?}");
        }
    }
}

#[test]
fn b1027_outbound_accepts_only_the_listed_tls12_suites() {
    let ca = root("b1027-out-suites");
    let srv = leaf(&ca, 0x1027_0101, "srv.test", URI);
    let t = params(3, 4, ISTIOD_SUITES, &[]);
    let cfgs = cluster(Some(&t), &ca).unwrap();
    assert_eq!(out(&cfgs, CHACHA12, &srv), None);
    assert!(out(&cfgs, AES256_12, &srv).is_some());
    assert!(out(&cfgs, CHACHA13, &srv).is_some());
}

#[test]
fn b1027_outbound_minimum_and_maximum_versions() {
    let ca = root("b1027-out-versions");
    let srv = leaf(&ca, 0x1027_0102, "srv.test", URI);
    let t = params(4, 0, &[], &[]);
    let min13 = cluster(Some(&t), &ca).unwrap();
    assert_eq!(out(&min13, ONLY12, &srv), None);
    assert!(out(&min13, ONLY13, &srv).is_some());
    let t = params(0, 3, &[], &[]);
    let max12 = cluster(Some(&t), &ca).unwrap();
    assert_eq!(out(&max12, ONLY13, &srv), None);
    assert!(out(&max12, ANY, &srv).is_some_and(|(v, _)| v == V::TLSv1_2));
}

#[test]
fn b1027_outbound_offers_only_the_listed_curves() {
    let ca = root("b1027-out-curves");
    let srv = leaf(&ca, 0x1027_0103, "srv.test", URI);
    let t = params(0, 0, &[], &["P-384"]);
    let cfgs = cluster(Some(&t), &ca).unwrap();
    assert_eq!(out(&cfgs, X25519, &srv), None);
    assert!(out(&cfgs, P384, &srv).is_some());
}

#[test]
fn b1027_outbound_without_restrictions_keeps_the_defaults() {
    let ca = root("b1027-out-default");
    let srv = leaf(&ca, 0x1027_0104, "srv.test", URI);
    for t in [None, Some(params(3, 4, &[], &[]))] {
        let cfgs = cluster(t.as_deref(), &ca).unwrap();
        for peer in [CHACHA12, AES256_12, CHACHA13, X25519, P384] {
            assert!(out(&cfgs, peer, &srv).is_some(), "{t:?}");
        }
    }
}

/// 守れない指定は、受け口の鎖もクラスタも拒否する（NACK）
#[test]
fn b1027_unenforceable_params_are_refused() {
    let ca = inbound_pki("b1027-refuse", 0x1027_0201);
    let listed = "ECDHE-ECDSA-AES128-GCM-SHA256";
    let excluded = "!ECDHE-ECDSA-AES128-GCM-SHA256";
    let compound = "ECDHE-ECDSA-AES256-GCM-SHA384:-ALL";
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("maximum 1.0", params(0, 1, &[], &[]), "maximum"),
        ("maximum 1.1", params(0, 2, &[], &[]), "maximum"),
        ("minimum above maximum", params(4, 3, &[], &[]), "above"),
        (
            "unknown minimum",
            params(7, 0, &[], &[]),
            "tls_minimum_protocol_version 7",
        ),
        (
            "unknown maximum",
            params(0, 9, &[], &[]),
            "tls_maximum_protocol_version 9",
        ),
        (
            "signature algorithms",
            f(5, "ecdsa_secp256r1_sha256"),
            "signature_algorithms",
        ),
        (
            "no supported curve",
            params(0, 0, &[], &["P-521", "prime256v1"]),
            "ecdh_curves",
        ),
        (
            "only a TLS 1.3 curve up to TLS 1.2",
            params(0, 3, &[], &["X25519MLKEM768"]),
            "ecdh_curves",
        ),
        (
            "no supported suite up to TLS 1.2",
            params(0, 3, &["AES128-GCM-SHA256"], &[]),
            "cipher_suites",
        ),
        (
            "excluded suite",
            params(0, 0, &[listed, excluded], &[]),
            "exclusion",
        ),
        (
            "exclusion inside one entry",
            params(0, 0, &[compound], &[]),
            "exclusion",
        ),
        ("compliance_policies", f(6, [0u8]), "unsupported fields"),
        ("unknown field", n(99, 1), "unsupported fields"),
    ];
    for (name, t, why) in &cases {
        let e = listener(Some(t), "b1027-refuse")
            .err()
            .unwrap_or_else(|| panic!("listener accepted: {name}"));
        assert!(e.contains(why), "{name}: {e}");
        let e = cluster(Some(t), &ca)
            .err()
            .unwrap_or_else(|| panic!("cluster accepted: {name}"));
        assert!(e.contains(why), "{name}: {e}");
    }
}
