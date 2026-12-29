//! istiod が生成した xDS のフィクスチャの変換（F-222）。
//!
//! `tools/k8s/mesh-fixtures.sh` が kind の Istio から保存した Delta ADS の応答（`tests/fixtures/istio/<版>/`）を
//! 受け取った順に変換し、veil が全部 ACK できること（変換の失敗 = NACK が無いこと）と、代表的な設定が
//! メッシュモデルに入っていることを確かめる。Istio の版を上げたらフィクスチャを取り直してこの試験を通す。
//!
//! `cargo test --test mesh_istio_fixtures --features mesh-istio`
#![cfg(feature = "mesh-istio")]
// 理由付き allow: テストはフィクスチャを同期 I/O で読む（データプレーンの外）。
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prost::Message;
use veil::mesh::envoy::sds;
use veil::mesh::model::*;
use veil::mesh::state::Registry;
use veil::mesh::xds::proto::{self as p, decode_any_raw as decode_any};
use veil::mesh::xds::translate;

const VERSIONS: &[&str] = &["1.31.1"];

/// 1 つのサイドカーが受け取った応答を順に変換した結果。
#[derive(Default)]
struct Applied {
    reg: Registry,
    listeners: HashMap<String, Arc<MeshListener>>,
    clusters: HashMap<String, Arc<ClusterCfg>>,
    endpoints: HashMap<String, EndpointSet>,
    errors: Vec<String>,
    responses: usize,
    /// 受け入れた受け口・クラスタが参照する SDS の秘密（名前と待つ上限。B-706）
    secret_refs: HashMap<String, Vec<sds::SecretRef>>,
}

fn dir(version: &str, app: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/istio")
        .join(version)
        .join(app)
}

fn apply(version: &str, app: &str) -> Applied {
    let d = dir(version, app);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&d)
        .unwrap_or_else(|e| panic!("{}: {}", d.display(), e))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "pb"))
        .collect();
    files.sort();
    let mut a = Applied::default();
    for f in files {
        let resp = p::DeltaDiscoveryResponse::decode(&std::fs::read(&f).unwrap()[..])
            .unwrap_or_else(|e| panic!("{}: {}", f.display(), e));
        a.responses += 1;
        for r in &resp.resources {
            let Some(any) = &r.resource else { continue };
            let name = r.name.clone();
            match resp.type_url.as_str() {
                p::TYPE_CLUSTER => match decode_any::<p::Cluster>(any, p::TYPE_CLUSTER) {
                    Some(c) => match sds::collect_refs(|| translate::cluster(&c)) {
                        (Ok(cfg), refs) => {
                            a.secret_refs.insert(format!("cluster {name}"), refs);
                            a.clusters.insert(name, Arc::new(cfg));
                        }
                        (Err(e), _) => a.errors.push(format!("cluster {}: {}", name, e)),
                    },
                    None => a.errors.push(format!("cluster {}: cannot decode", name)),
                },
                p::TYPE_LISTENER => match decode_any::<p::Listener>(any, p::TYPE_LISTENER) {
                    Some(l) => match sds::collect_refs(|| translate::listener(&l, &mut a.reg)) {
                        (Ok(ml), refs) => {
                            a.secret_refs.insert(format!("listener {name}"), refs);
                            a.listeners.insert(name, Arc::new(ml));
                        }
                        (Err(e), _) => a.errors.push(format!("listener {}: {}", name, e)),
                    },
                    None => a.errors.push(format!("listener {}: cannot decode", name)),
                },
                p::TYPE_ROUTE => match decode_any::<p::RouteConfiguration>(any, p::TYPE_ROUTE) {
                    Some(rc) => match translate::route_table(&rc, &mut a.reg) {
                        Ok(t) => {
                            let slot = a.reg.route_slot(&name);
                            slot.table.store(Arc::new(t));
                        }
                        Err(e) => a.errors.push(format!("route {}: {}", name, e)),
                    },
                    None => a.errors.push(format!("route {}: cannot decode", name)),
                },
                p::TYPE_ENDPOINT => {
                    match decode_any::<p::ClusterLoadAssignment>(any, p::TYPE_ENDPOINT) {
                        Some(la) => {
                            a.endpoints
                                .insert(name, translate::endpoint_set(&la, false));
                        }
                        None => a.errors.push(format!("endpoints {}: cannot decode", name)),
                    }
                }
                p::TYPE_ECDS => {
                    let tc = decode_any::<p::TypedExtensionConfig>(any, p::TYPE_ECDS);
                    match tc.and_then(|tc| tc.typed_config.map(|c| (tc.name, c))) {
                        Some((n, c)) => {
                            if let Err(e) = translate::ecds_filter(&n, &c) {
                                a.errors.push(format!("ecds {}: {}", name, e));
                            }
                        }
                        None => a.errors.push(format!("ecds {}: cannot decode", name)),
                    }
                }
                p::TYPE_WORKLOAD => {
                    if decode_any::<p::WdsWorkload>(any, p::TYPE_WORKLOAD).is_none() {
                        a.errors.push(format!("workload {}: cannot decode", name));
                    }
                }
                other => a.errors.push(format!(
                    "{}: a resource type nothing reads: {}",
                    name, other
                )),
            }
        }
        for name in &resp.removed_resources {
            match resp.type_url.as_str() {
                p::TYPE_CLUSTER => {
                    a.clusters.remove(name);
                    a.secret_refs.remove(&format!("cluster {name}"));
                }
                p::TYPE_LISTENER => {
                    a.listeners.remove(name);
                    a.secret_refs.remove(&format!("listener {name}"));
                }
                _ => {}
            }
        }
    }
    a
}

/// B-706: istiod は、サイドカーの受け口・クラスタの SDS の秘密（`default`・`ROOTCA`）の参照を全部
/// `initial_fetch_timeout: 0s`（上限なし）で送る。veil の準備の判定は、それらが届くまで LIVE にしない
#[test]
fn istio_sidecar_secret_references_wait_without_a_bound() {
    for v in VERSIONS {
        for app in ["client", "whoami"] {
            let a = apply(v, app);
            assert!(a.errors.is_empty(), "{v} {app}: NACK: {:#?}", a.errors);
            let mut seen: Vec<&sds::SecretRef> = a.secret_refs.values().flatten().collect();
            seen.sort();
            seen.dedup();
            let want = [("ROOTCA".to_string(), None), ("default".to_string(), None)];
            assert_eq!(
                seen,
                want.iter().collect::<Vec<_>>(),
                "{v} {app}: secret references and their wait bounds"
            );
            // 受け側（受け口）と送り側（クラスタ）の両方が参照する
            for kind in ["listener ", "cluster "] {
                assert!(
                    a.secret_refs
                        .iter()
                        .any(|(k, r)| k.starts_with(kind) && !r.is_empty()),
                    "{v} {app}: no {kind}references a secret"
                );
            }
        }
    }
}

/// B-1027: istiod がサイドカーの受け口へ出す `tls_params` の TLS 1.2 のスイートの一覧が、受け口の rustls の構成に
/// 効く。rustls に無い 2 つ（静的 RSA）は捨てる。最大が TLS 1.3 なので、選ぶ順はクライアントの順のまま
#[test]
fn istio_inbound_tls_params_limit_the_tls12_suites() {
    use rustls::CipherSuite as C;
    for v in VERSIONS {
        let a = apply(v, "sidecar-server");
        assert!(a.errors.is_empty(), "{v}: NACK: {:#?}", a.errors);
        let l = &a.listeners["virtualInbound"];
        let tls: Vec<_> = l
            .chains
            .iter()
            .chain(&l.default_chain)
            .filter_map(|c| c.tls.clone())
            .collect();
        assert!(!tls.is_empty(), "{v}: no TLS chain");
        for t in tls {
            for cfg in [&t.server_config, &t.server_config_no_alpn] {
                let tls12: Vec<C> = cfg
                    .crypto_provider()
                    .cipher_suites
                    .iter()
                    .filter(|s| s.tls13().is_none())
                    .map(|s| s.suite())
                    .collect();
                assert_eq!(
                    tls12,
                    [
                        C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                        C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
                        C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                        C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                    ],
                    "{v}"
                );
                assert!(!cfg.ignore_client_order, "{v}");
            }
        }
    }
}

fn route_tables(a: &Applied) -> Vec<Arc<RouteTable>> {
    a.reg.routes.values().map(|s| s.table.load_full()).collect()
}

fn find_vhost<'a>(tables: &'a [Arc<RouteTable>], domain: &str) -> Option<&'a VirtualHost> {
    tables
        .iter()
        .flat_map(|t| t.vhosts.iter())
        .find(|v| v.name.starts_with(domain))
}

#[test]
fn istio_outbound_config_translates_without_nack() {
    for v in VERSIONS {
        let a = apply(v, "client");
        assert!(a.responses > 0, "{v}: no responses");
        assert!(a.errors.is_empty(), "{v}: NACK: {:#?}", a.errors);
        assert!(a.listeners.contains_key("virtualOutbound"), "{v}");
        assert!(a.listeners.contains_key("virtualInbound"), "{v}");
        assert!(!a.endpoints.is_empty(), "{v}: no EDS");

        // DestinationRule: サブセットのクラスタと LEAST_REQUEST・外れ値検出・接続の上限
        let v1 = a
            .clusters
            .iter()
            .find(|(n, _)| n.starts_with("outbound|8080|v1|fortio.xds-fixtures."))
            .map(|(_, c)| c.clone())
            .unwrap_or_else(|| panic!("{v}: no v1 subset cluster"));
        assert_eq!(v1.lb, LbPolicy::LeastRequest, "{v}");
        // B-728・B-733: istiod は `max_ejection_time`・ゆらぎ・`always_eject_one_host` を送らないので、Envoy の既定を使う
        let o = v1
            .outlier
            .as_ref()
            .unwrap_or_else(|| panic!("{v}: outlierDetection"));
        assert_eq!(o.consecutive_5xx, 3, "{v}");
        assert_eq!(o.base_ejection.as_secs(), 30, "{v}");
        assert_eq!(o.interval.as_secs(), 5, "{v}");
        assert_eq!((o.max_ejection_percent, o.always_eject_one), (50, false));
        assert_eq!(
            o.readmit,
            Readmit::Envoy {
                max_ejection: std::time::Duration::from_secs(300),
                jitter: std::time::Duration::ZERO,
            },
            "{v}"
        );
        assert_eq!(v1.max_connections, 100, "{v}");
        assert_eq!(v1.max_requests_per_conn, 10, "{v}");
        assert!(
            v1.tls_default.is_some() || !v1.tls_matches.is_empty(),
            "{v}: auto mTLS"
        );
        // 上流の ID（auto mTLS の SAN の期待値 = 宛先のサービスアカウント）
        let tls = v1
            .tls_matches
            .iter()
            .find_map(|(_, t)| t.clone())
            .or(v1.tls_default.clone());
        assert_eq!(
            tls.and_then(|t| t.principal.clone()).as_deref(),
            Some("spiffe://cluster.local/ns/xds-fixtures/sa/default"),
            "{v}: upstream principal"
        );
        // whoami の一貫性ハッシュ
        let who = a
            .clusters
            .iter()
            .find(|(n, _)| n.starts_with("outbound|80||whoami.xds-fixtures."))
            .map(|(_, c)| c.clone())
            .unwrap_or_else(|| panic!("{v}: no whoami cluster"));
        assert!(
            matches!(who.lb, LbPolicy::RingHash | LbPolicy::Maglev),
            "{v}: {:?}",
            who.lb
        );

        // VirtualService: ヘッダの一致・フォルト・正規表現の書き換え・重み付き分割・リトライ・タイムアウト・ミラー・CORS
        let tables = route_tables(&a);
        let vh = find_vhost(&tables, "fortio.xds-fixtures.")
            .unwrap_or_else(|| panic!("{v}: no fortio vhost"));
        assert!(vh.routes.len() >= 4, "{v}: {} routes", vh.routes.len());
        assert!(
            vh.routes[0].headers.iter().any(|h| h.name == "x-canary"),
            "{v}: header match"
        );
        assert!(vh.routes[1].fault.is_some(), "{v}: fault");
        let f = vh.routes[1].fault.as_ref().unwrap();
        assert!(f.delay.is_some() && f.abort_http.is_some(), "{v}: {:?}", f);
        let RouteAction::Forward(fw) = &vh.routes[2].action else {
            panic!("{v}: regex route is not a forward")
        };
        // Istio は正規表現の一致の rewrite.uri を prefix_rewrite で送る（パス全体の置き換え）
        assert!(matches!(vh.routes[2].path, PathMatch::Regex(_)), "{v}");
        assert_eq!(
            fw.prefix_rewrite.as_deref(),
            Some(&b"/echo"[..]),
            "{v}: rewrite"
        );
        let RouteAction::Forward(fw) = &vh.routes[3].action else {
            panic!("{v}: default route is not a forward")
        };
        let ClusterTarget::Weighted { clusters, total } = &fw.target else {
            panic!("{v}: not weighted")
        };
        assert_eq!(*total, 100, "{v}");
        assert_eq!(
            clusters.iter().map(|c| c.weight).collect::<Vec<_>>(),
            vec![80, 20],
            "{v}"
        );
        let r = fw.retry.as_ref().expect("retry");
        assert_eq!(r.num_retries, 3, "{v}");
        assert!(
            r.on_5xx && r.on_reset && r.on_connect_failure,
            "{v}: {:?}",
            r
        );
        let timeout = fw.timeout.expect("a route timeout");
        assert_eq!(
            (timeout.response, timeout.stream),
            (Some(std::time::Duration::from_secs(3)), None),
            "{v}"
        );
        assert_eq!(fw.mirrors.len(), 1, "{v}: mirror");
        assert_eq!(fw.mirrors[0].1, 250_000, "{v}: mirror percentage");
        // B-1174: VirtualService の `corsPolicy.allowOrigins` の origin だけを許す
        let cors = vh.routes[3]
            .cors
            .as_ref()
            .or(vh.cors.as_ref())
            .unwrap_or_else(|| panic!("{v}: CORS"));
        let allowed = |origin: &[u8]| match_any(&cors.allow_origins, |m| m.matches(origin));
        assert_eq!(allowed(b"https://a.example"), Ok(true), "{v}: {cors:?}");
        assert_eq!(allowed(b"https://b.example"), Ok(false), "{v}: {cors:?}");
        assert_eq!(&cors.allow_methods[..], b"GET,POST", "{v}");
        assert_eq!(&cors.max_age[..], b"600", "{v}");
        // B-1195・B-1196: istiod の既定は、合わない preflight を上流へ渡し、どの origin も許す指定ではない
        assert!(
            cors.forward_unmatched_preflights && !cors.allow_any_origin,
            "{v}: {cors:?}"
        );
        assert!(
            !vh.routes[3].request_ops.is_empty(),
            "{v}: header set/remove"
        );

        // ServiceEntry（MESH_EXTERNAL・DNS）
        assert!(
            a.clusters
                .keys()
                .any(|n| n.starts_with("outbound|80||api.example.com")),
            "{v}: ServiceEntry cluster"
        );
    }
}

#[test]
fn istio_inbound_security_config_translates_without_nack() {
    for v in VERSIONS {
        let a = apply(v, "whoami");
        assert!(a.errors.is_empty(), "{v}: NACK: {:#?}", a.errors);
        let inbound = a
            .listeners
            .get("virtualInbound")
            .unwrap_or_else(|| panic!("{v}: no virtualInbound"));
        // STRICT: 平文のチェーンが無く、80 のチェーンはクライアント証明書を要求する
        let chains: Vec<&Arc<FilterChain>> = inbound
            .chains
            .iter()
            .filter(|c| c.m.dst_port == Some(80))
            .collect();
        assert!(!chains.is_empty(), "{v}: no chain for port 80");
        assert!(
            chains
                .iter()
                .all(|c| c.tls.as_ref().is_some_and(|t| t.require_client_cert)),
            "{v}: STRICT mTLS"
        );
        // HTTP の標準メトリクス（HCM の istio.stats）を数える
        assert!(chains.iter().all(|c| c.stats), "{v}: istio.stats");
        // AuthorizationPolicy（DENY と ALLOW）と RequestAuthentication（JWT）が HTTP のフィルタに入っている
        let ChainAction::Http(h) = &chains[0].action else {
            panic!("{v}: not HTTP")
        };
        let mut allow = 0;
        let mut deny = 0;
        let mut jwt = 0;
        for f in &h.filters {
            match f {
                HttpFilterCfg::Rbac(r) if r.action == RbacAction::Allow && !r.shadow => {
                    allow += r.policies.len()
                }
                HttpFilterCfg::Rbac(r) if r.action == RbacAction::Deny && !r.shadow => {
                    deny += r.policies.len()
                }
                HttpFilterCfg::Jwt(_) => jwt += 1,
                _ => {}
            }
        }
        assert!(
            allow >= 1 && deny >= 1 && jwt == 1,
            "{v}: allow={allow} deny={deny} jwt={jwt}"
        );
    }
}

// ---------------------------------------------------------------------------
// B-704・F-377: istio-agent の形の SDS の秘密（クラスタ無しの退行の見張り）
// ---------------------------------------------------------------------------

/// istio-agent（1.31.1）は `ROOTCA` の秘密に、CA に失効リストが無くても `crl.filename`
/// （`/var/run/secrets/istio/crl/ca-crl.pem`。ConfigMap のマウントで、たいてい空）を付ける。veil はこれを受け
/// （B-704。v0.11.0 は拒否して信頼アンカーが入らず、mTLS が全部失敗した）、中身のある失効リストは受け側・送り側の
/// 両方で検査する（F-377）。istiod のフィクスチャを変換した受け口とクラスタの設定で、実際にハンドシェイクして確かめる。
mod agent_secrets {
    use super::*;
    use rcgen::{
        date_time_ymd, BasicConstraints, CertificateParams, CertificateRevocationListParams,
        DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyIdMethod, KeyPair,
        KeyUsagePurpose, RevocationReason, RevokedCertParams, SanType, SerialNumber,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use std::io::{Read, Write};
    use veil::mesh::envoy::sds::apply_response;
    use veil::mesh::identity;
    use veil::mesh::xds::proto::data_source::Specifier as S;

    struct Leaf {
        der: CertificateDer<'static>,
        pem: String,
        key_der: Vec<u8>,
        key_pem: String,
    }

    impl Leaf {
        fn key(&self) -> PrivateKeyDer<'static> {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
        }
    }

    fn leaf(ca: &(CertificateParams, KeyPair), serial: u64, dns: &str, uri: &str) -> Leaf {
        let mut params = CertificateParams::new(vec![dns.to_string()]).unwrap();
        params.subject_alt_names.push(SanType::URI(
            rcgen::string::Ia5String::try_from(uri).unwrap(),
        ));
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, dns);
        params.distinguished_name = dn;
        params.serial_number = Some(SerialNumber::from(serial));
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = params
            .signed_by(&key, &Issuer::from_params(&ca.0, &ca.1))
            .unwrap();
        Leaf {
            der: cert.der().clone(),
            pem: cert.pem(),
            key_der: key.serialize_der(),
            key_pem: key.serialize_pem(),
        }
    }

    fn crl(ca: &(CertificateParams, KeyPair), revoked: &[u64]) -> String {
        CertificateRevocationListParams {
            this_update: date_time_ymd(2020, 1, 1),
            next_update: date_time_ymd(4000, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: revoked
                .iter()
                .map(|s| RevokedCertParams {
                    serial_number: SerialNumber::from(*s),
                    revocation_time: date_time_ymd(2020, 1, 1),
                    reason_code: Some(RevocationReason::KeyCompromise),
                    invalidity_date: None,
                })
                .collect(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&Issuer::from_params(&ca.0, &ca.1))
        .unwrap()
        .pem()
        .unwrap()
    }

    /// kubelet の ConfigMap のマウントと同じ形（`ca-crl.pem -> ..data/ca-crl.pem`、`..data` -> 時刻の付いた
    /// ディレクトリ）で中身を入れ替える。
    fn publish(dir: &Path, n: u32, body: &[u8]) {
        let ts = format!("..2026_12_20_00_00_{n:02}.000000001");
        std::fs::create_dir(dir.join(&ts)).unwrap();
        std::fs::write(dir.join(&ts).join("ca-crl.pem"), body).unwrap();
        let tmp = dir.join("..data_tmp");
        std::os::unix::fs::symlink(&ts, &tmp).unwrap();
        std::fs::rename(&tmp, dir.join("..data")).unwrap();
        if std::fs::symlink_metadata(dir.join("ca-crl.pem")).is_err() {
            std::os::unix::fs::symlink("..data/ca-crl.pem", dir.join("ca-crl.pem")).unwrap();
        }
    }

    fn response(sec: p::Secret) -> p::DiscoveryResponse {
        p::DiscoveryResponse {
            version_info: "1".into(),
            resources: vec![p::Any {
                type_url: p::TYPE_SECRET.into(),
                value: sec.encode_to_vec(),
            }],
            type_url: p::TYPE_SECRET.into(),
            nonce: "1".into(),
        }
    }

    fn inline(b: &[u8]) -> Option<p::DataSource> {
        Some(p::DataSource {
            specifier: Some(S::InlineBytes(b.to_vec())),
        })
    }

    fn rootca(ca_pem: &str, crl: S) -> p::DiscoveryResponse {
        response(p::Secret {
            name: "ROOTCA".into(),
            tls_certificate: None,
            validation_context: Some(p::CertificateValidationContext {
                trusted_ca: inline(ca_pem.as_bytes()),
                crl: Some(p::DataSource {
                    specifier: Some(crl),
                }),
                ..Default::default()
            }),
        })
    }

    /// メモリの中でハンドシェイクする（誤りはどちらの側でも返す）。
    fn handshake(
        c: &mut rustls::ClientConnection,
        s: &mut rustls::ServerConnection,
    ) -> Result<(), rustls::Error> {
        loop {
            let mut moved = false;
            let mut buf = Vec::new();
            while c.wants_write() {
                c.write_tls(&mut buf).unwrap();
            }
            let mut rd = &buf[..];
            while !rd.is_empty() {
                moved = true;
                s.read_tls(&mut rd).unwrap();
                s.process_new_packets()?;
            }
            let mut buf = Vec::new();
            while s.wants_write() {
                s.write_tls(&mut buf).unwrap();
            }
            let mut rd = &buf[..];
            while !rd.is_empty() {
                moved = true;
                c.read_tls(&mut rd).unwrap();
                c.process_new_packets()?;
            }
            if !moved {
                assert!(!c.is_handshaking() && !s.is_handshaking(), "stalled");
                return Ok(());
            }
        }
    }

    fn exchange(c: &mut rustls::ClientConnection, s: &mut rustls::ServerConnection) {
        c.writer().write_all(b"ping").unwrap();
        handshake(c, s).unwrap();
        let mut got = [0u8; 4];
        s.reader().read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    fn revoked(r: Result<(), rustls::Error>) -> bool {
        matches!(
            r,
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Revoked
            ))
        )
    }

    #[test]
    fn istio_agent_rootca_with_crl_file_drives_mtls() {
        let v = VERSIONS[VERSIONS.len() - 1];
        // CA（CRL の署名もする）・自分（サイドカー）・相手のクライアント・上流のサーバ
        let mut cap = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "fixture-istio-ca");
        cap.distinguished_name = dn;
        cap.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        cap.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let cak = KeyPair::generate().unwrap();
        let ca_cert = cap.self_signed(&cak).unwrap();
        let (ca_pem, ca_der) = (ca_cert.pem(), ca_cert.der().clone());
        let ca = (cap, cak);
        let me = leaf(
            &ca,
            0x50,
            "whoami.demo.svc",
            "spiffe://cluster.local/ns/demo/sa/whoami",
        );

        // 受け口（whoami の virtualInbound の 80）と上流（client の whoami.demo のクラスタ）
        let inbound = apply(v, "whoami");
        assert!(
            inbound.errors.is_empty(),
            "{v}: NACK: {:#?}",
            inbound.errors
        );
        let dtls = inbound.listeners["virtualInbound"]
            .chains
            .iter()
            .filter(|c| c.m.dst_port == Some(80))
            .find_map(|c| c.tls.clone())
            .unwrap_or_else(|| panic!("{v}: no TLS chain for port 80"));
        assert_eq!(dtls.validation_name.as_deref(), Some("ROOTCA"), "{v}");
        assert_eq!(dtls.cert_name, "default", "{v}");
        let outbound = apply(v, "client");
        assert!(
            outbound.errors.is_empty(),
            "{v}: NACK: {:#?}",
            outbound.errors
        );
        let utls = outbound
            .clusters
            .iter()
            .find(|(n, _)| n.starts_with("outbound|80||whoami.demo."))
            .and_then(|(_, c)| {
                c.tls_matches
                    .iter()
                    .find_map(|(_, t)| t.clone())
                    .or(c.tls_default.clone())
            })
            .unwrap_or_else(|| panic!("{v}: no mTLS for whoami.demo"));
        let upstream_uri = utls
            .san_matchers
            .iter()
            .find_map(|m| match &m.matcher.pattern {
                StrMatch::Exact(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{v}: no exact SAN for whoami.demo"));
        let peer = leaf(
            &ca,
            0x51,
            "client.test",
            "spiffe://cluster.local/ns/xds-fixtures/sa/client",
        );
        let server = leaf(&ca, 0x52, "whoami.test", &upstream_uri);

        let provider = identity::PROVIDER.clone();
        let mut trust = rustls::RootCertStore::empty();
        trust.add(ca_der).unwrap();
        let trust = Arc::new(trust);
        let peer_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(trust.clone())
                .with_client_auth_cert(vec![peer.der.clone()], peer.key())
                .unwrap(),
        );
        let upstream_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![server.der.clone()], server.key())
                .unwrap(),
        );
        let connect_in = || {
            let mut c = rustls::ClientConnection::new(
                peer_cfg.clone(),
                ServerName::try_from("whoami.demo.svc").unwrap(),
            )
            .unwrap();
            let mut s = rustls::ServerConnection::new(dtls.config_for(&[])).unwrap();
            let r = handshake(&mut c, &mut s);
            (c, s, r)
        };
        let connect_out = || {
            let mut c = rustls::ClientConnection::new(
                utls.config(UpTlsUse::H1),
                ServerName::try_from(utls.sni.clone()).unwrap(),
            )
            .unwrap();
            let mut s = rustls::ServerConnection::new(upstream_cfg.clone()).unwrap();
            let r = handshake(&mut c, &mut s);
            (c, s, r)
        };

        // istio-agent の既定: 空の ca-crl.pem（ACK・信頼アンカーが入り、mTLS が両方向に通る）
        let dir = tempfile::tempdir().unwrap();
        publish(dir.path(), 1, b"");
        let crl_path = dir.path().join("ca-crl.pem").to_str().unwrap().to_string();
        let default = response(p::Secret {
            name: "default".into(),
            tls_certificate: Some(p::TlsCertificate {
                certificate_chain: inline(me.pem.as_bytes()),
                private_key: inline(me.key_pem.as_bytes()),
            }),
            validation_context: None,
        });
        assert_eq!(apply_response(&default), None);
        assert_eq!(
            apply_response(&rootca(&ca_pem, S::Filename(crl_path.clone()))),
            None
        );
        let r = identity::roots("ROOTCA").expect("trust anchors after the ROOTCA secret");
        assert_eq!((r.store.len(), r.crl_count), (1, 0));
        let (mut ic, mut is, res) = connect_in();
        res.unwrap();
        exchange(&mut ic, &mut is);
        let (mut oc, mut os, res) = connect_out();
        res.unwrap();
        exchange(&mut oc, &mut os);

        // CA が失効リストを出す（ConfigMap が変わる。istio-agent は ROOTCA を送り直さないので、veil の SDS の
        // スレッドの見張りが拾う）
        publish(dir.path(), 2, crl(&ca, &[0x51, 0x52]).as_bytes());
        veil::mesh::envoy::sds::poll_crl_files();
        assert!(identity::summary()
            .iter()
            .any(|(n, t, _)| n == "ROOTCA" && t.contains("revocation lists: 1")));
        // 張ってある接続は続き、新しいハンドシェイクは両方向とも失効で断る
        exchange(&mut ic, &mut is);
        exchange(&mut oc, &mut os);
        assert!(revoked(connect_in().2), "{v}: inbound revoked peer");
        assert!(revoked(connect_out().2), "{v}: outbound revoked upstream");

        // 読めないファイルは NACK（パスを名指し）、前の信頼アンカーと失効リストが残る
        let missing = dir.path().join("missing.pem").to_str().unwrap().to_string();
        let e = apply_response(&rootca(&ca_pem, S::Filename(missing.clone()))).expect("NACK");
        assert!(e.contains(&missing), "{e}");
        assert!(revoked(connect_in().2));

        // 拒否した秘密（無いファイルを指す）が後に届いても、受け入れた秘密のファイルの見張りは続く: そのファイルが
        // 変われば（空の失効リスト）受け入れた秘密を適用し直し、また通る
        publish(dir.path(), 3, b"\n");
        veil::mesh::envoy::sds::poll_crl_files();
        connect_in().2.unwrap();
        connect_out().2.unwrap();
        // 拒否した秘密のファイルができれば（失効させる失効リスト）、見張りがその秘密を入れ、以後はそのファイルを見る
        std::fs::write(&missing, crl(&ca, &[0x51, 0x52])).unwrap();
        veil::mesh::envoy::sds::poll_crl_files();
        assert!(
            revoked(connect_in().2),
            "{v}: inbound after the rejected secret's file appeared"
        );
        assert!(
            revoked(connect_out().2),
            "{v}: outbound after the rejected secret's file appeared"
        );
        publish(dir.path(), 4, b"");
        veil::mesh::envoy::sds::poll_crl_files();
        assert!(
            revoked(connect_in().2),
            "{v}: the replaced secret's file is still watched"
        );
        // 元のファイル（空）を指す送り直しも受ける
        assert_eq!(
            apply_response(&rootca(&ca_pem, S::Filename(crl_path))),
            None
        );
        connect_in().2.unwrap();
        connect_out().2.unwrap();
    }
}

// ---------------------------------------------------------------------------
// 場面ごとの控え（Gateway・waypoint・WasmPlugin など）と、Linkerd の控え
// ---------------------------------------------------------------------------

/// 場面と応答の数。控えが在る事はここで固定する（`src/mesh/` の単体の試験は、無ければ飛ばす）
const SCENES: [(&str, usize); 6] = [
    ("sidecar-client", 9),
    ("sidecar-server", 9),
    ("wasm-server", 10),
    ("gapi-gateway", 16),
    ("ingress-gateway", 13),
    ("waypoint", 10),
];

#[test]
fn istio_scene_fixtures_translate() {
    for v in VERSIONS {
        for (scene, responses) in SCENES {
            let a = apply(v, scene);
            assert_eq!(a.responses, responses, "{v} {scene}");
            // Wasm のモジュールは istio-agent が Pod の中に置くファイルで、ここには無い（下の試験が差し替えて読む）
            if scene == "wasm-server" {
                let head = "ecds extensions.istio.io/trafficextension/\
                            xds-policy.basic-auth~istio-translated-wasmplugin: ";
                assert!(
                    a.errors.len() == 1 && a.errors[0].starts_with(head),
                    "{v} {scene}: {:#?}",
                    a.errors
                );
            } else {
                assert!(a.errors.is_empty(), "{v} {scene}: NACK: {:#?}", a.errors);
            }
        }
    }
}

/// 控えの 8 場面のルートは、1 本も閉じない（読めないルートは、変換の失敗でなく 500 の直接の応答になる）
#[test]
fn istio_fixtures_close_no_route() {
    let scenes = SCENES.iter().map(|(s, _)| *s).chain(["client", "whoami"]);
    let mut routes = 0;
    for (v, scene) in VERSIONS
        .iter()
        .flat_map(|v| scenes.clone().map(move |s| (v, s)))
    {
        let a = apply(v, scene);
        let mut tables = route_tables(&a);
        for l in a.listeners.values() {
            for c in l.chains.iter().chain(&l.default_chain) {
                if let ChainAction::Http(h) = &c.action {
                    if let RouteRef::Inline(t) = &h.routes {
                        tables.push(t.clone());
                    }
                }
            }
        }
        for vh in tables.iter().flat_map(|t| &t.vhosts) {
            for r in &vh.routes {
                routes += 1;
                assert!(
                    !matches!(
                        &r.action,
                        RouteAction::Direct { status: 500, body }
                            if &body[..] == b"invalid route configuration"
                    ),
                    "{v} {scene}: vhost {} route {}: closed",
                    vh.name,
                    r.name
                );
            }
        }
    }
    assert!(routes > 0);
}

/// WasmPlugin の ECDS の設定は、モジュールのファイルを在る物に差し替えれば、そのまま読み込める
#[cfg(feature = "wasm")]
#[test]
fn istio_wasm_plugin_ecds_loads_with_a_module() {
    use veil::mesh::xds::proto::data_source::Specifier;
    let module =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wasm/header_filter.wasm");
    for v in VERSIONS {
        let mut seen = 0;
        for f in std::fs::read_dir(dir(v, "wasm-server")).unwrap() {
            let raw = std::fs::read(f.unwrap().path()).unwrap();
            let resp = p::DeltaDiscoveryResponse::decode(&raw[..]).unwrap();
            if resp.type_url != p::TYPE_ECDS {
                continue;
            }
            for r in &resp.resources {
                let any = r.resource.as_ref().unwrap();
                let tc = decode_any::<p::TypedExtensionConfig>(any, p::TYPE_ECDS).unwrap();
                let inner = tc.typed_config.unwrap();
                let mut w = decode_any::<p::WasmFilter>(&inner, p::T_WASM).unwrap();
                let local = w
                    .config
                    .as_mut()
                    .and_then(|c| c.vm_config.as_mut())
                    .and_then(|vm| vm.code.as_mut())
                    .and_then(|c| c.local.as_mut())
                    .expect("a local module file");
                local.specifier = Some(Specifier::Filename(module.to_str().unwrap().to_string()));
                let changed = p::Any {
                    type_url: p::T_WASM.into(),
                    value: w.encode_to_vec(),
                };
                let filter = translate::ecds_filter(&tc.name, &changed)
                    .unwrap_or_else(|e| panic!("{v}: {e}"));
                assert!(matches!(filter, HttpFilterCfg::Wasm(_)), "{v}: {filter:?}");
                seen += 1;
            }
        }
        assert_eq!(seen, 1, "{v}: ECDS resources");
    }
}

#[test]
fn linkerd_fixtures_are_present() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/linkerd/edge-26.10.1");
    for (app, responses) in [("client", 14), ("client2", 4), ("whoami", 2), ("fortio", 4)] {
        let n = std::fs::read_dir(root.join(app))
            .unwrap_or_else(|e| panic!("{app}: {e}"))
            .filter(|f| {
                let p = f.as_ref().unwrap().path();
                p.extension().is_some_and(|x| x == "pb")
            })
            .count();
        assert_eq!(n, responses, "{app}");
    }
}

// ---- 場面ごとの中身（今の変換の事実。直した時はここを合わせる） ----

/// 経路表のうち、名前が `prefix` で始まる仮想ホストのルート
fn routes_of<'a>(tables: &'a [Arc<RouteTable>], prefix: &str) -> Vec<&'a MeshRoute> {
    tables
        .iter()
        .flat_map(|t| t.vhosts.iter())
        .filter(|v| v.name.starts_with(prefix))
        .flat_map(|v| v.routes.iter())
        .collect()
}

#[test]
fn istio_sidecar_client_routes() {
    for v in VERSIONS {
        let tables = route_tables(&apply(v, "sidecar-client"));
        let routes = routes_of(&tables, "fortio.xds-policy.");
        assert!(
            routes.iter().any(|r| matches!(&r.action,
                RouteAction::Redirect(x) if x.status == 301 && x.path.as_deref() == Some("/new"))),
            "{v}: redirect"
        );
        assert!(
            routes.iter().any(|r| matches!(&r.action,
                RouteAction::Direct { status: 200, body } if &body[..] == b"veil-t9-direct")),
            "{v}: direct response"
        );
        // B-1187: 重み付きの宛先ごとの authority の書き換え
        assert!(
            routes.iter().any(|r| {
                let RouteAction::Forward(f) = &r.action else {
                    return false;
                };
                let ClusterTarget::Weighted { clusters, .. } = &f.target else {
                    return false;
                };
                let got: Vec<(u32, Option<&[u8]>)> = clusters
                    .iter()
                    .map(|c| (c.weight, c.host_rewrite.as_deref()))
                    .collect();
                got == [
                    (50, Some(&b"v1.example"[..])),
                    (50, Some(&b"v2.example"[..])),
                ]
            }),
            "{v}: authority per weighted destination"
        );
    }
}

/// PeerAuthentication の 3 つのモード（ポートごと）と、AuthorizationPolicy・RequestAuthentication
#[test]
fn istio_sidecar_server_inbound() {
    for v in VERSIONS {
        let a = apply(v, "sidecar-server");
        let inbound = &a.listeners["virtualInbound"];
        let tls_of = |port: u16| -> Vec<Option<bool>> {
            inbound
                .chains
                .iter()
                .filter(|c| c.m.dst_port == Some(port))
                .map(|c| c.tls.as_ref().map(|t| t.require_client_cert))
                .collect()
        };
        let disable = tls_of(8078);
        assert!(
            !disable.is_empty() && disable.iter().all(Option::is_none),
            "{v}: DISABLE: {disable:?}"
        );
        let permissive = tls_of(8079);
        assert!(
            permissive.contains(&None) && permissive.contains(&Some(true)),
            "{v}: PERMISSIVE: {permissive:?}"
        );
        let strict = tls_of(8080);
        assert!(
            !strict.is_empty() && strict.iter().all(|t| *t == Some(true)),
            "{v}: STRICT: {strict:?}"
        );
        // dry-run の DENY は実効の DENY と同じフィルタで届き（`rules` と `shadow_rules`）、実効の分だけを持つ
        let chain = inbound
            .chains
            .iter()
            .find(|c| c.m.dst_port == Some(8080))
            .unwrap();
        let ChainAction::Http(h) = &chain.action else {
            panic!("{v}: not HTTP")
        };
        let rbac: Vec<(bool, bool, usize)> = h
            .filters
            .iter()
            .filter_map(|f| match f {
                HttpFilterCfg::Rbac(r) => {
                    Some((r.action == RbacAction::Deny, r.shadow, r.policies.len()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(rbac, [(true, false, 1), (false, false, 3)], "{v}: RBAC");
        assert!(
            h.filters.iter().any(|f| matches!(f, HttpFilterCfg::Jwt(_))),
            "{v}: JWT"
        );
    }
}

#[test]
fn istio_gateway_api_listeners_and_routes() {
    for v in VERSIONS {
        let a = apply(v, "gapi-gateway");
        let tls = a.listeners["0.0.0.0_443"]
            .chains
            .iter()
            .find_map(|c| c.tls.clone())
            .unwrap_or_else(|| panic!("{v}: no TLS on 443"));
        assert!(!tls.require_client_cert, "{v}");
        assert_eq!(
            tls.cert_name, "kubernetes-gateway://xds-gapi/gw-cert",
            "{v}"
        );
        let tables = route_tables(&a);
        let routes = routes_of(&tables, "gw.example.com:");
        assert!(
            routes.iter().any(|r| matches!(&r.action,
                RouteAction::Redirect(x) if x.status == 301 && x.scheme.as_deref() == Some("https"))),
            "{v}: HTTP to HTTPS redirect"
        );
        assert!(
            routes.iter().any(|r| matches!(&r.action,
                RouteAction::Forward(f) if f.host_rewrite.as_deref() == Some(&b"rewritten.example"[..]))),
            "{v}: URLRewrite hostname"
        );
        assert!(
            routes.iter().any(|r| matches!(&r.action,
                RouteAction::Forward(f) if f.mirrors.len() == 1)),
            "{v}: request mirror"
        );
    }
}

#[test]
fn istio_ingress_gateway_tls_modes_and_cors() {
    for v in VERSIONS {
        let a = apply(v, "ingress-gateway");
        let tls = |name: &str| a.listeners[name].chains[0].tls.clone();
        let simple = tls("0.0.0.0_8443").unwrap_or_else(|| panic!("{v}: SIMPLE"));
        assert_eq!(
            (simple.require_client_cert, simple.cert_name.as_str()),
            (false, "kubernetes://gw-cert"),
            "{v}"
        );
        let mutual = tls("0.0.0.0_8444").unwrap_or_else(|| panic!("{v}: MUTUAL"));
        assert_eq!(
            (
                mutual.require_client_cert,
                mutual.validation_name.as_deref()
            ),
            (true, Some("kubernetes://gw-mtls-cacert")),
            "{v}"
        );
        assert!(tls("0.0.0.0_8445").is_none(), "{v}: PASSTHROUGH");
        assert!(
            matches!(
                a.listeners["0.0.0.0_8445"].chains[0].action,
                ChainAction::Tcp(_)
            ),
            "{v}: PASSTHROUGH"
        );
        let tables = route_tables(&a);
        let routes = routes_of(&tables, "gw.example.com:");
        assert!(
            routes.iter().any(|r| r.cors.as_ref().is_some_and(|c| {
                c.allow_credentials && &c.max_age[..] == b"600" && c.allow_origins.len() == 3
            })),
            "{v}: corsPolicy"
        );
    }
}

/// waypoint: HBONE の CONNECT を受け口 15008 で終端し、内部の受け口で経路を引く
#[test]
fn istio_waypoint_terminates_connect() {
    for v in VERSIONS {
        let a = apply(v, "waypoint");
        let outer = &a.listeners["connect_terminate"];
        assert_eq!(outer.addr.port(), 15008, "{v}");
        assert!(
            outer
                .chains
                .iter()
                .chain(outer.default_chain.iter())
                .any(|c| c.tls.as_ref().is_some_and(|t| t.require_client_cert)),
            "{v}: mTLS on HBONE"
        );
        let inner = &a.listeners["main_internal"];
        assert!(!inner.bind_to_port, "{v}: internal listener");
        let tables: Vec<Arc<RouteTable>> = inner
            .chains
            .iter()
            .filter(|c| c.name.starts_with("inbound-vip|80|http|whoami."))
            .filter_map(|c| match &c.action {
                ChainAction::Http(h) => Some(h.routes.load()),
                _ => None,
            })
            .collect();
        let routes = routes_of(&tables, "");
        assert!(
            routes
                .iter()
                .any(|r| r.headers.iter().any(|h| h.name == "x-canary")),
            "{v}: HTTPRoute header match"
        );
        assert!(
            routes.iter().any(|r| {
                let RouteAction::Forward(f) = &r.action else {
                    return false;
                };
                let ClusterTarget::Weighted { clusters, .. } = &f.target else {
                    return false;
                };
                clusters.iter().map(|c| c.weight).collect::<Vec<_>>() == [90, 10]
            }),
            "{v}: HTTPRoute weights"
        );
    }
}

/// B-1306: 名前に `_` を含むヘッダを断る設定（`headers_with_underscores_action`）は、控えの中では Gateway API の Gateway の
/// 全部の受け口に在り、ほかの場面には無い
#[test]
fn istio_gateway_rejects_header_names_with_underscores() {
    let scenes = SCENES.iter().map(|(s, _)| *s).chain(["client", "whoami"]);
    for (v, scene) in VERSIONS
        .iter()
        .flat_map(|v| scenes.clone().map(move |s| (v, s)))
    {
        let want = match scene {
            "gapi-gateway" => UnderscoreNames::Reject,
            _ => UnderscoreNames::Allow,
        };
        let a = apply(v, scene);
        let mut seen = 0;
        for l in a.listeners.values() {
            for c in l.chains.iter().chain(&l.default_chain) {
                if let ChainAction::Http(h) = &c.action {
                    assert_eq!(h.underscore_names, want, "{v} {scene} {}", l.name);
                    seen += 1;
                }
            }
        }
        assert!(seen > 0, "{v} {scene}: no HTTP chain");
    }
}
