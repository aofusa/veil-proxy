//! B-1025: 検証の指定が在るのに veil が読めない・効かせられない TLS のコンテキストを、検証なし（どの証明書でも通る）
//! として受けず、拒否（NACK）する試験。制御プレーンのバイト列から始める（`proto` に無い欄も送れるように、手で組み立てる）。

use super::proto as p;
use super::translate;
use crate::mesh::identity::test_pki::*;
use crate::mesh::identity::{set_cert_der, set_roots_pem};
use crate::mesh::model::ChainAction;
use prost::Message as _;

const URI: &str = "spiffe://cluster.local/ns/demo/sa/srv";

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

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// `CertificateValidationContext.trusted_ca`（インラインの文字列）
fn ca(pem: &str) -> Vec<u8> {
    f(1, f(3, pem))
}

/// `match_typed_subject_alt_names` の 1 つ（`matcher` は `StringMatcher` のバイト列）
fn typed_san(kind: u64, matcher: &[u8]) -> Vec<u8> {
    f(15, cat(&[n(1, kind), f(2, matcher)]))
}

/// `validation_context`（3）
fn inline(v: Vec<u8>) -> Vec<u8> {
    f(3, v)
}

/// `combined_validation_context`（8。既定の側 + SDS の名前）
fn combined(default: Vec<u8>, sds: &str) -> Vec<u8> {
    f(8, cat(&[f(1, default), f(2, f(1, sds))]))
}

/// クラスタの変換。`common` は `CommonTlsContext`、`upstream` は `UpstreamTlsContext` のほかの欄。
fn cluster(common: &[u8], upstream: &[u8]) -> Result<crate::mesh::model::ClusterCfg, String> {
    let ctx = cat(&[f(1, common), upstream.to_vec()]);
    cluster_socket(cat(&[
        f(1, "envoy.transport_sockets.tls"),
        f(3, cat(&[f(1, p::T_UPSTREAM_TLS), f(2, ctx)])),
    ]))
}

/// `transport_socket` のバイト列からのクラスタの変換。
fn cluster_socket(socket: Vec<u8>) -> Result<crate::mesh::model::ClusterCfg, String> {
    let c = p::Cluster::decode(&cat(&[f(1, "b1025"), f(24, socket)])[..]).unwrap();
    assert!(c.transport_socket.is_some());
    translate::cluster(&c)
}

fn upstream(common: &[u8], more: &[u8]) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    cluster(common, more).map(|c| c.tls_default.expect("upstream TLS").tcp.clone())
}

/// 受け口の変換（TLS を終端するフィルタチェーン 1 つ）。
fn listener(
    common: &[u8],
    require: bool,
) -> Result<std::sync::Arc<crate::mesh::model::DownstreamTls>, String> {
    let ctx = cat(&[f(1, common), f(2, n(1, u64::from(require)))]);
    listener_socket(cat(&[
        f(1, "envoy.transport_sockets.tls"),
        f(3, cat(&[f(1, p::T_DOWNSTREAM_TLS), f(2, ctx)])),
    ]))
    .map(|t| t.expect("downstream TLS"))
}

fn listener_socket(
    socket: Vec<u8>,
) -> Result<Option<std::sync::Arc<crate::mesh::model::DownstreamTls>>, String> {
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
    // 読めない鎖は閉じて当て、理由を NACK に足す（B-1253）。ここでは拒否として返す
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
        None => Ok(l.chains[0].tls.clone()),
    }
}

/// 送り側の設定で、`srv` を出すサーバと握手する。
fn connects(cfg: std::sync::Arc<rustls::ClientConfig>, srv: &Leaf) -> bool {
    Pair::new(cfg, stock_server(srv, &[]), "srv.test")
        .handshake(false)
        .is_ok()
}

/// 検証の指定が在るのに、信頼アンカーを読めない形（`CommonTlsContext`）。`pem` は、制御プレーンが信じさせたい CA。
fn unreadable_anchors(pem: &str) -> Vec<(&'static str, Vec<u8>)> {
    let sds = |name: &str| f(2, f(1, name));
    vec![
        ("validation_context_certificate_provider", f(10, f(1, "p"))),
        (
            "validation_context_certificate_provider_instance",
            f(12, f(1, "p")),
        ),
        ("combined: inline trusted_ca only", f(8, f(1, ca(pem)))),
        ("combined: empty default only", f(8, f(1, ""))),
        ("combined: empty", f(8, "")),
        (
            "combined: certificate provider only",
            f(8, cat(&[f(1, ""), f(3, f(1, "p"))])),
        ),
        (
            "combined: certificate provider instance only",
            f(8, cat(&[f(1, ""), f(4, f(1, "p"))])),
        ),
        (
            "combined: certificate provider and SDS",
            f(8, cat(&[f(1, ""), sds("ROOTCA"), f(3, f(1, "p"))])),
        ),
        (
            "combined: certificate provider instance and SDS",
            f(8, cat(&[f(1, ""), sds("ROOTCA"), f(4, f(1, "p"))])),
        ),
    ]
}

/// 効かせられない、検証を強める指定（`CertificateValidationContext` の信頼アンカー以外の欄）。
fn unenforced_conditions() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("max_verify_depth 0", f(16, n(1, 0))),
        ("max_verify_depth 1", f(16, n(1, 1))),
        ("max_verify_depth 6", f(16, n(1, 6))),
        ("typed SAN without a matcher", f(15, n(1, 3))),
        ("typed SAN with an unknown pattern", typed_san(3, &f(8, ""))),
        ("typed SAN with an empty matcher", typed_san(3, &[])),
        ("SAN with an unknown pattern", f(9, f(8, ""))),
        ("SAN type unspecified", f(15, f(2, f(1, URI)))),
        ("SAN type EMAIL", typed_san(1, &f(1, URI))),
        ("SAN type IP_ADDRESS", typed_san(4, &f(1, URI))),
        ("SAN type OTHER_NAME", typed_san(5, &f(1, URI))),
        ("unknown SAN type", typed_san(9, &f(1, URI))),
    ]
}

/// 上流: 検証の指定が在るのに読めない形で、信頼していない CA の証明書に繋がらない（以前は、どの証明書でも通った）
#[test]
fn b1025_unreadable_trust_anchor_does_not_accept_any_certificate() {
    let good = root("b1025-anchor-ca");
    let stranger = leaf(&root("b1025-anchor-stranger"), 1, "srv.test", URI);
    let mut connected = Vec::new();
    let mut accepted = Vec::new();
    for (what, common) in unreadable_anchors(&good.pem) {
        if let Ok(cfg) = upstream(&common, &[]) {
            accepted.push(what);
            if connects(cfg, &stranger) {
                connected.push(what);
            }
        }
    }
    assert!(
        connected.is_empty() && accepted.is_empty(),
        "connected to an untrusted server: {connected:#?}\naccepted: {accepted:#?}"
    );
}

/// 上流: 効かせられない「強める」指定は、インラインでも、結合した検証の既定の側でも拒否する
#[test]
fn b1025_unenforced_conditions_are_rejected() {
    let good = root("b1025-cond-ca");
    let mut accepted = Vec::new();
    for (what, v) in unenforced_conditions() {
        if upstream(&inline(cat(&[ca(&good.pem), v.clone()])), &[]).is_ok() {
            accepted.push(format!("inline: {what}"));
        }
        if upstream(&combined(v, "ROOTCA"), &[]).is_ok() {
            accepted.push(format!("combined: {what}"));
        }
    }
    // trusted_ca の中の失効リスト（読まずに捨てると、失効した証明書が通る）
    let bundle = format!("{}{}", good.pem, crl_pem(&good, &[7], false));
    let revoked = leaf(&good, 7, "srv.test", URI);
    if let Ok(cfg) = upstream(&inline(ca(&bundle)), &[]) {
        accepted.push(format!(
            "CRL in trusted_ca (revoked certificate connects: {})",
            connects(cfg, &revoked)
        ));
    }
    // 握手の処理を差し替える拡張
    let handshaker = cat(&[inline(ca(&good.pem)), f(13, f(1, "custom"))]);
    if upstream(&handshaker, &[]).is_ok() {
        accepted.push("custom_handshaker".into());
    }
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
}

/// 上流: `auto_sni_san_validation`（SNI の名前で SAN を検査する）は、信頼アンカーと SNI が在る時だけ受け、受けた時は
/// 名前を検査する。効かせられない形は拒否する
#[test]
fn b1025_auto_sni_san_validation_is_enforced_or_rejected() {
    let good = root("b1025-autosan-ca");
    let flag = n(7, 1);
    let with_sni = |sni: &str| cat(&[f(2, sni), flag.clone()]);
    let anchor = inline(ca(&good.pem));
    let san = inline(cat(&[ca(&good.pem), f(9, f(1, URI))]));
    let mut accepted = Vec::new();
    for (what, common, up) in [
        ("no validation context", Vec::new(), with_sni("srv.test")),
        ("no trusted_ca", inline(Vec::new()), with_sni("srv.test")),
        ("no SNI", anchor.clone(), flag.clone()),
        ("explicit SANs", san, with_sni("srv.test")),
    ] {
        if upstream(&common, &up).is_ok() {
            accepted.push(what);
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
    // 受ける形: SNI の名前で検査する（IP の名前も）
    let cfg = upstream(&anchor, &with_sni("srv.test")).unwrap();
    assert!(connects(cfg.clone(), &leaf(&good, 1, "srv.test", URI)));
    assert!(!connects(cfg, &leaf(&good, 2, "other.test", URI)));
    let cfg = upstream(&anchor, &with_sni("10.0.0.1")).unwrap();
    let r = Pair::new(
        cfg,
        stock_server(&leaf(&good, 3, "srv.test", URI), &[]),
        "10.0.0.1",
    )
    .handshake(false);
    assert!(r.is_err(), "the IP name was not checked");
}

/// SAN の条件の意味: 種類の違う SAN には一致しない。新しい欄（15）が在れば古い欄（9）は見ない
#[test]
fn b1025_san_type_and_deprecated_field() {
    let good = root("b1025-san-ca");
    let srv = leaf(&good, 1, "srv.test", URI);
    let go = |v: Vec<u8>| {
        connects(
            upstream(&inline(cat(&[ca(&good.pem), v])), &[]).unwrap(),
            &srv,
        )
    };
    let suffix_uri = f(3, "/sa/srv");
    let suffix_dns = f(3, "v.test");
    let got = [
        // 種類の合う SAN
        go(typed_san(3, &f(1, URI))),
        go(typed_san(3, &f(2, "spiffe://cluster.local/"))),
        go(typed_san(2, &suffix_dns)),
        // 種類の違う SAN
        go(typed_san(2, &suffix_uri)),
        go(typed_san(3, &suffix_dns)),
        // 古い欄は種類を問わない
        go(f(9, &suffix_uri)),
        go(f(9, &suffix_dns)),
        // 両方在れば新しい欄だけ
        go(cat(&[
            f(9, f(1, URI)),
            typed_san(3, &f(1, "spiffe://cluster.local/ns/demo/sa/other")),
        ])),
    ];
    assert_eq!(got, [true, true, true, false, false, true, true, false]);
}

/// 正しい形は今までどおり: Istio の形（結合 + SDS の `ROOTCA`）・SDS だけ・インライン・指定なし。緩める指定は受けるが、
/// 緩めない
#[test]
fn b1025_supported_contexts_still_work() {
    let good = root("b1025-ok-ca");
    let srv = leaf(&good, 1, "srv.test", URI);
    let stranger = leaf(&root("b1025-ok-stranger"), 1, "srv.test", URI);
    let name = "b1025-ok-ROOTCA";
    set_roots_pem(name, good.pem.as_bytes()).unwrap();
    let san = f(9, f(1, URI));
    let with = |v: Vec<u8>| inline(cat(&[ca(&good.pem), v]));
    for (what, common) in [
        ("istio: exact SAN", combined(san, name)),
        (
            "istio: typed SAN",
            combined(typed_san(3, &f(2, "spiffe://cluster.local/")), name),
        ),
        ("istio: empty default", combined(Vec::new(), name)),
        ("SDS without a default", f(8, f(2, f(1, name)))),
        ("SDS only", f(7, f(1, name))),
        ("inline", with(Vec::new())),
        // webpki の上限（葉を除いて 7 枚）が指定より厳しい
        ("max_verify_depth 7", with(f(16, n(1, 7)))),
        ("max_verify_depth 100", with(f(16, n(1, 100)))),
        ("allow_expired_certificate", with(n(8, 1))),
        ("ACCEPT_UNTRUSTED", with(n(10, 1))),
        (
            "name, suppress_client_ca_list",
            with(cat(&[f(19, "x"), n(18, 1)])),
        ),
    ] {
        let cfg = upstream(&common, &[]).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(connects(cfg.clone(), &srv), "{what}: refused");
        assert!(!connects(cfg, &stranger), "{what}: untrusted accepted");
    }
    let expired = leaf_edit(&good, 2, "srv.test", URI, |p| {
        p.not_before = rcgen::date_time_ymd(2020, 1, 1);
        p.not_after = rcgen::date_time_ymd(2021, 1, 1);
    });
    let cfg = upstream(&with(n(8, 1)), &[]).unwrap();
    assert!(!connects(cfg, &expired), "expired certificate accepted");
    // 検証の指定が無い（`insecureSkipVerify` の形）: 検証しない
    for common in [Vec::new(), inline(Vec::new())] {
        assert!(connects(upstream(&common, &[]).unwrap(), &stranger));
    }
}

/// 下流: クライアント証明書が任意の受け口でも、読めない検証は拒否する（以前は、証明書を求めずに受けた）
#[test]
fn b1025_downstream_unreadable_validation_is_rejected() {
    let good = root("b1025-down-ca");
    let mut accepted = Vec::new();
    for (what, common) in unreadable_anchors(&good.pem) {
        for require in [false, true] {
            if listener(&common, require).is_ok() {
                accepted.push(format!("{what} (require {require})"));
            }
        }
    }
    for (what, v) in unenforced_conditions() {
        if listener(&combined(v, "ROOTCA"), false).is_ok() {
            accepted.push(what.to_string());
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
    // 指定なし・Istio の形は受ける
    assert!(!listener(&[], false).unwrap().require_client_cert);
    let t = listener(&combined(Vec::new(), "ROOTCA"), true).unwrap();
    assert!(t.require_client_cert);
    assert_eq!(t.validation_name.as_deref(), Some("ROOTCA"));
}

/// 下流: SAN の条件が在れば、`require_client_certificate` が無くてもクライアント証明書は必須（証明書を出さない相手が、
/// 条件を素通りしない）
#[test]
fn b1025_downstream_san_condition_requires_a_certificate() {
    let good = root("b1025-opt-ca");
    let srv = leaf(&good, 1, "srv.test", URI);
    set_cert_der("b1025-opt-cert", vec![srv.der.clone()], srv.key()).unwrap();
    set_roots_pem("b1025-opt-roots", good.pem.as_bytes()).unwrap();
    set_roots_pem("b1025-opt-client", good.pem.as_bytes()).unwrap();
    let go = |v: Vec<u8>| {
        let common = cat(&[f(6, f(1, "b1025-opt-cert")), combined(v, "b1025-opt-roots")]);
        let t = listener(&common, false).unwrap();
        let client = upstream(&f(7, f(1, "b1025-opt-client")), &[]).unwrap();
        Pair::new(client, t.server_config.clone(), "srv.test")
            .handshake(false)
            .is_ok()
    };
    assert!(go(Vec::new()), "the certificate is optional without SANs");
    assert!(
        !go(f(9, f(1, URI))),
        "a client without a certificate passed"
    );
}

/// SDS の検証コンテキストの秘密: 効かせられない条件を捨てて信頼アンカーだけを入れない
#[test]
fn b1025_sds_secret_with_unenforced_conditions_is_rejected() {
    let good = root("b1025-sds-ca");
    let bundle = format!("{}{}", good.pem, crl_pem(&good, &[7], false));
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("SAN", cat(&[ca(&good.pem), f(9, f(1, URI))])),
        ("typed SAN", cat(&[ca(&good.pem), typed_san(3, &f(1, URI))])),
        ("depth", cat(&[ca(&good.pem), f(16, n(1, 1))])),
        ("CRL in trusted_ca", ca(&bundle)),
        ("no trusted_ca", Vec::new()),
    ];
    let mut accepted = Vec::new();
    for (i, (what, v)) in cases.into_iter().enumerate() {
        let name = format!("b1025-sds-{i}");
        let sec = p::Secret::decode(&cat(&[f(1, &name), f(4, v)])[..]).unwrap();
        let r = crate::mesh::envoy::sds::apply(&sec);
        if r.is_ok() || crate::mesh::identity::roots(&name).is_some() {
            accepted.push(what);
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
    let sec = p::Secret::decode(&cat(&[f(1, "b1025-sds-ok"), f(4, ca(&good.pem))])[..]).unwrap();
    crate::mesh::envoy::sds::apply(&sec).unwrap();
    assert!(crate::mesh::identity::roots("b1025-sds-ok").is_some());
}

/// 中身の無い TLS の transport socket を平文として受けない（上流・下流・内部の接続の包み）。`raw_buffer` は平文
#[test]
fn b1025_tls_socket_without_a_config_is_not_plaintext() {
    let tls = f(1, "envoy.transport_sockets.tls");
    let raw = f(1, "envoy.transport_sockets.raw_buffer");
    let internal = |inner: Vec<u8>| {
        cat(&[
            f(1, "envoy.transport_sockets.internal_upstream"),
            f(3, cat(&[f(1, p::T_INTERNAL_UPSTREAM), f(2, inner)])),
        ])
    };
    let mut accepted = Vec::new();
    for (what, ok) in [
        ("upstream", cluster_socket(tls.clone()).is_ok()),
        ("internal", cluster_socket(internal(Vec::new())).is_ok()),
        ("nested", cluster_socket(internal(f(3, &tls))).is_ok()),
        ("downstream", listener_socket(tls.clone()).is_ok()),
    ] {
        if ok {
            accepted.push(what);
        }
    }
    assert!(accepted.is_empty(), "accepted as plaintext: {accepted:?}");
    assert!(cluster_socket(raw.clone()).unwrap().tls_default.is_none());
    assert!(cluster_socket(internal(f(3, &raw)))
        .unwrap()
        .tls_default
        .is_none());
    assert!(listener_socket(raw).unwrap().is_none());
}

/// 読めない `HttpProtocolOptions`（`auto_san_validation` を持ち得る）を、指定が無いとして受けない
#[test]
fn b1025_unreadable_http_protocol_options_are_rejected() {
    let key = "envoy.extensions.upstreams.http.v3.HttpProtocolOptions";
    let mut c = p::Cluster {
        name: "b1025-hpo".into(),
        ..Default::default()
    };
    let mut any = |value: Vec<u8>| {
        c.typed_extension_protocol_options.insert(
            key.into(),
            p::Any {
                type_url: p::T_HTTP_PROTOCOL_OPTIONS.into(),
                value,
            },
        );
        translate::cluster(&c).is_ok()
    };
    assert!(any(Vec::new()));
    assert!(!any(vec![0x0a, 0xff]), "accepted");
}
