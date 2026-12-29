//! ワークロード ID の mTLS（F-217）。
//!
//! - 証明書・鍵・信頼アンカーは名前（Istio の SDS の `default`・`ROOTCA`、ゲートウェイの `credentialName`）ごとに
//!   `ArcSwap` で持ち、制御プレーン（SDS・Linkerd の Identity）から専用スレッドで差し替える。rustls の設定は
//!   作り直さない（証明書はリゾルバ、信頼アンカーは検証器がハンドシェイクのたびに現在の値を読む）。
//!   鍵はメモリのみ（ファイルに書かない）。
//! - 相手の ID はクライアント証明書・サーバ証明書の SAN（Istio は SPIFFE の URI、Linkerd は DNS）。
//!   ホスト名（SNI）ではなく SAN の条件で検証する（Istio の `match_subject_alt_names`）。

use super::model::{SanKind, SanMatcher};
use arc_swap::ArcSwap;
use once_cell::sync::Lazy;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// rustls の暗号プロバイダ（veil の TLS と同じ。`tls_provider`）。
pub static PROVIDER: Lazy<Arc<CryptoProvider>> =
    Lazy::new(|| Arc::new(crate::tls_provider::provider::default_provider()));

/// 信頼アンカー。
///
/// 失効リスト（F-377）は信頼アンカーと 1 つの値で持ち、一緒に差し替える（片方だけが入れ替わった状態を作らない）。
pub struct Roots {
    pub store: Arc<RootCertStore>,
    /// 受け側（クライアント証明書）の検証器。失効リストがあれば、それも検査する
    pub client_verifier: Arc<dyn ClientCertVerifier>,
    /// 送り側（サーバ証明書）の失効リスト付きの検証器（受け側と同じ値。F-379）。失効リストがあるときだけ `Some`。
    /// `None` のときの検証は失効リストを扱う前と同じ（`verify_server_cert_signed_by_trust_anchor` と
    /// `verify_server_name`）
    pub crl_server_verifier: Option<Arc<super::crl::CrlVerifier>>,
    /// 失効リストの数（0 = 失効リストなし。管理 API の表示）
    pub crl_count: usize,
    /// 失効リストの中身の印（DER と葉だけかの SHA-256。失効リストなしは `None`）。中身が変わったかを見る（B-705）
    pub crl_id: Option<String>,
    /// 信頼アンカーの PEM（管理 API 用）
    pub pem: Vec<u8>,
}

impl std::fmt::Debug for Roots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Roots")
            .field("anchors", &self.store.len())
            .field("crls", &self.crl_count)
            .finish()
    }
}

/// 失効リスト（F-377。Envoy の検証コンテキストの `crl` と `only_verify_leaf_cert_crl`）。
///
/// 空の内容（長さ 0・空白だけ）は失効リストなし（`crl` が無いのと同じ）なので、この値を作らない。
#[derive(Clone, Debug)]
pub struct RevocationLists {
    /// PEM から取り出した DER（1 つ以上。ファイルの順。誤りの文の番号はこの順）
    pub crls: Vec<CertificateRevocationListDer<'static>>,
    /// 葉の証明書だけを検査する（`only_verify_leaf_cert_crl`）。偽なら連鎖の全部（信頼アンカーそのものを除く）を
    /// 検査し、発行者の失効リストが無い証明書は失敗にする（Envoy の既定。BoringSSL の `X509_V_FLAG_CRL_CHECK_ALL`）
    pub only_leaf: bool,
}

impl RevocationLists {
    /// PEM の失効リストを読む。空・空白だけなら `Ok(None)`（失効リストなし）。中身があるのに `X509 CRL` の
    /// PEM が 1 つも無い・壊れているなら誤り（誤りの文にファイルのバイトを載せない。NACK として返るため）。
    pub fn from_pem(pem: &[u8], only_leaf: bool) -> Result<Option<Self>, String> {
        use rustls::pki_types::pem::PemObject;
        if pem.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(None);
        }
        let crls: Vec<CertificateRevocationListDer<'static>> =
            CertificateRevocationListDer::pem_slice_iter(pem)
                .collect::<Result<_, _>>()
                .map_err(|e| {
                    format!(
                        "certificate revocation list: {}",
                        crate::tls_reload::pem_error_text(&e)
                    )
                })?;
        if crls.is_empty() {
            return Err(
                "certificate revocation list: no PEM \"X509 CRL\" block in a non-empty list".into(),
            );
        }
        Ok(Some(Self { crls, only_leaf }))
    }

    /// 中身の印（全部の DER と葉だけかの SHA-256 の 16 進）。thisUpdate の新しい順（安定な並べ替え）に数え、ファイルの
    /// 順だけが違う中身を同じ印にする。どれを使うかは検証器が証明書ごとに選ぶ（F-379。`super::crl`）。
    pub fn id(&self) -> String {
        let mut crls: Vec<_> = self.crls.iter().collect();
        crls.sort_by_cached_key(|c| {
            std::cmp::Reverse(crate::x509_san::parse_crl_this_update(c.as_ref()))
        });
        let mut b = Vec::new();
        for c in crls {
            b.extend_from_slice(&(c.as_ref().len() as u64).to_be_bytes());
            b.extend_from_slice(c.as_ref());
        }
        b.push(u8::from(self.only_leaf));
        cert_sha256_hex(&b)
    }
}

/// 自分の証明書（名前つき）と、その SAN。
pub struct OwnCert {
    pub key: Arc<CertifiedKey>,
    /// SAN の URI（Istio の SPIFFE ID。XFCC の `By=`）
    pub uri: String,
    /// 有効期限（UNIX 秒）
    pub not_after: i64,
    /// 証明書チェーンの PEM（管理 API の `config_dump` に出す。鍵は持たない）
    pub chain_pem: Vec<u8>,
}

#[derive(Default)]
struct Store {
    certs: HashMap<String, Arc<OwnCert>>,
    roots: HashMap<String, Arc<Roots>>,
}

static STORE: Lazy<ArcSwap<Store>> = Lazy::new(|| ArcSwap::from_pointee(Store::default()));

// ---------------------------------------------------------------------------
// 信頼の世代（B-705）
// ---------------------------------------------------------------------------

/// 信頼の世代: ある名前の信頼アンカーか失効リストの中身が変わる適用のたびに 1 つ進める（新しい名前を足すだけ・
/// 同じ中身の適用では進めない）。TLS のセッションの再開は検証を飛ばすので、前の世代で検証した相手を新しい世代の
/// 接続で再開させない（受け側は [`TrustBoundServerSessions`]、送り側は `UpstreamTls` の設定の作り直し）。
static TRUST_GEN: AtomicU64 = AtomicU64::new(0);

/// 最後に世代を進めた時刻（`TRUST_EPOCH` からのミリ秒 + 1。0 は一度も進めていない）。
static TRUST_CHANGED_MS: AtomicU64 = AtomicU64::new(0);

/// 時刻の起点。世代を進める側（制御のスレッド）が初めて進めるときに作る（`bump_trust_generation`）。受け側は
/// `TRUST_CHANGED_MS` が 0 でないとき（作った後）だけ読むので、ワーカーが初期化を待つことはない。
static TRUST_EPOCH: Lazy<Instant> = Lazy::new(Instant::now);

/// 信頼の世代を進めた後、受け側がセッションを表へ入れない時間（B-705）。
///
/// 受け側のセッションは、ハンドシェイクの終わり（相手の Finished を受けたとき）に入る。適用の前に相手の証明書を
/// 検証し、Finished を適用の後まで遅らせたハンドシェイクのセッションが新しい世代の表へ入らないよう、受け側の
/// ハンドシェイクの期限（Istio の受け口 `mesh::server::TLS_ACCEPT_TIMEOUT`・Linkerd の受け口
/// `mesh::linkerd::conn::ACCEPT_TIMEOUT`）より長くする（下の `const` の検査が保つ）。
pub const RESUMPTION_SETTLE: Duration = Duration::from_secs(20);

const _: () = assert!(
    RESUMPTION_SETTLE.as_secs() > crate::mesh::server::TLS_ACCEPT_TIMEOUT.as_secs(),
    "RESUMPTION_SETTLE must outlast the mesh TLS accept timeout"
);
#[cfg(feature = "mesh-linkerd")]
const _: () = assert!(
    RESUMPTION_SETTLE.as_secs() > crate::mesh::linkerd::conn::ACCEPT_TIMEOUT.as_secs(),
    "RESUMPTION_SETTLE must outlast the Linkerd TLS accept timeout"
);

/// 今の信頼の世代（接続のたびに 1 回読む）。
#[inline]
pub fn trust_generation() -> u64 {
    TRUST_GEN.load(Ordering::Acquire)
}

/// `TRUST_EPOCH` からのミリ秒 + 1（0 を「一度も進めていない」に使う）。
fn trust_clock_ms() -> u64 {
    TRUST_EPOCH.elapsed().as_millis() as u64 + 1
}

/// 信頼の世代を進める（制御のスレッド）。時刻を書いてから世代を進める: 新しい世代を読んだ側は新しい時刻も見る
/// （`Release` の書き込みが `AcqRel` の加算より前）。`trust_clock_ms` が `TRUST_EPOCH` をここで作る。
fn bump_trust_generation() {
    TRUST_CHANGED_MS.store(trust_clock_ms(), Ordering::Release);
    TRUST_GEN.fetch_add(1, Ordering::AcqRel);
}

/// 世代を進めてから [`RESUMPTION_SETTLE`] が経っていないか。一度も進めていなければ、アトミックの読み取りと 0 との
/// 比較だけで偽を返す（時刻を読まない・`TRUST_EPOCH` に触れない）。
#[inline]
fn trust_settling() -> bool {
    let changed = TRUST_CHANGED_MS.load(Ordering::Acquire);
    changed != 0 && settling(changed, trust_clock_ms())
}

fn settling(changed_at_ms: u64, now_ms: u64) -> bool {
    changed_at_ms != 0
        && now_ms < changed_at_ms.saturating_add(RESUMPTION_SETTLE.as_millis() as u64)
}

/// 受け側（veil がサーバ）の TLS のセッションの表（B-705）。
///
/// rustls の既定（`ServerSessionMemoryCache` の 256 件。TLS 1.3 のステートフルなチケットと TLS 1.2 のセッション ID）を
/// 包み、信頼の世代が変わったら空の表から始め直す（前の世代で検証したクライアントを再開させない。Envoy は
/// 検証コンテキストの秘密が変わると TLS のコンテキストを作り直すので、前のセッションは再開しない）。世代を
/// 進めてから [`RESUMPTION_SETTLE`] の間は表へ入れない。
///
/// 費用（表を引くたび。ハンドシェイクの中だけ）: 信頼の世代を一度も進めていなければ、世代の読み取り（アトミック）・
/// 変更の時刻の読み取り（アトミック）と 0 との比較・表の `ArcSwap` の読み取り（ロックなし）と世代の比較だけで、
/// 時刻は読まない。その後は包んだ rustls の表そのもの（以前と同じ）。
#[derive(Debug)]
pub struct TrustBoundServerSessions {
    slot: ArcSwap<ServerSessionSlot>,
}

#[derive(Debug)]
struct ServerSessionSlot {
    gen: u64,
    cache: Arc<dyn rustls::server::StoresServerSessions>,
}

impl TrustBoundServerSessions {
    /// rustls の既定と同じ大きさ（256 件）。
    const SIZE: usize = 256;

    pub fn new() -> Self {
        Self {
            slot: ArcSwap::from_pointee(ServerSessionSlot {
                gen: trust_generation(),
                cache: rustls::server::ServerSessionMemoryCache::new(Self::SIZE),
            }),
        }
    }

    /// 世代 `gen` 以上の表（今の表が `gen` より古ければ、空の `gen` の表に替えてから）。
    fn current(&self, gen: u64) -> arc_swap::Guard<Arc<ServerSessionSlot>> {
        let cur = self.slot.load();
        if cur.gen >= gen {
            return cur;
        }
        drop(cur);
        let fresh = Arc::new(ServerSessionSlot {
            gen,
            cache: rustls::server::ServerSessionMemoryCache::new(Self::SIZE),
        });
        self.slot.rcu(|c| {
            if c.gen >= gen {
                Arc::clone(c)
            } else {
                Arc::clone(&fresh)
            }
        });
        self.slot.load()
    }

    /// 表へ入れてよい世代の表（入れてはいけなければ `None`）。
    ///
    /// 世代を先に読み、それから表へ入れない時間を見る（逆の順だと、確かめた後・世代を読む前に進んだ世代の表へ、前の
    /// 世代で検証したセッションが入る）。世代を進める側は時刻を書いてから世代を進めるので、新しい世代を読んだなら
    /// 新しい時刻も見えて断る。古い世代を読んだなら、その世代の表（新しい世代を読んだ引きが捨てる表）にだけ入れ、
    /// 読んだ世代より新しい表（ほかのワーカーが替えた表）には入れない。
    fn writable(&self) -> Option<arc_swap::Guard<Arc<ServerSessionSlot>>> {
        let gen = trust_generation();
        #[cfg(test)]
        self.race_point(1);
        if trust_settling() {
            return None;
        }
        #[cfg(test)]
        self.race_point(2);
        let cur = self.current(gen);
        (cur.gen == gen).then_some(cur)
    }

    /// 試験だけ: 指定した位置で世代を進める（`swap` なら、ほかのワーカーのように表も新しい世代へ替える）。
    #[cfg(test)]
    fn race_point(&self, at: u8) {
        let (point, swap) = tests::RACE.with(|c| c.get());
        if point == at {
            tests::RACE.with(|c| c.set((0, false)));
            bump_trust_generation();
            if swap {
                let _ = self.current(trust_generation());
            }
        }
    }
}

impl Default for TrustBoundServerSessions {
    fn default() -> Self {
        Self::new()
    }
}

impl rustls::server::StoresServerSessions for TrustBoundServerSessions {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
        match self.writable() {
            Some(cur) => cur.cache.put(key, value),
            None => false,
        }
    }

    /// 引き（再開）は、読んだ世代以上の表だけを見る（新しい世代を読んだら前の世代の表は見ない。読んだ世代より
    /// 新しい表は、前の世代で検証したセッションを持たないので使ってよい）。
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.current(trust_generation()).cache.get(key)
    }

    fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.current(trust_generation()).cache.take(key)
    }

    fn can_cache(&self) -> bool {
        self.writable().is_some_and(|cur| cur.cache.can_cache())
    }
}

/// 名前つきの証明書を差し替える（PEM の証明書チェーンと秘密鍵）。
pub fn set_cert_pem(name: &str, chain_pem: &[u8], key_pem: &[u8]) -> Result<(), String> {
    use rustls::pki_types::pem::PemObject;
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain_pem)
        .collect::<Result<_, _>>()
        .map_err(|e| {
            format!(
                "certificate chain: {}",
                crate::tls_reload::pem_error_text(&e)
            )
        })?;
    if chain.is_empty() {
        return Err("empty certificate chain".into());
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| format!("private key: {}", crate::tls_reload::pem_error_text(&e)))?;
    set_cert_der(name, chain, key)
}

pub fn set_cert_der(
    name: &str,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<(), String> {
    let signing = PROVIDER
        .key_provider
        .load_private_key(key)
        .map_err(|e| format!("private key: {e}"))?;
    let leaf = chain[0].clone();
    let sans = parse_sans(&leaf);
    let uri = sans
        .iter()
        .find_map(|s| match s {
            San::Uri(u) => Some(u.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let not_after = parse_not_after(&leaf).unwrap_or(0);
    let chain_pem = chain
        .iter()
        .map(|c| der_to_pem(c))
        .collect::<String>()
        .into_bytes();
    let own = Arc::new(OwnCert {
        key: Arc::new(CertifiedKey::new(chain, signing)),
        uri,
        not_after,
        chain_pem,
    });
    STORE.rcu(|cur| {
        let mut certs = cur.certs.clone();
        certs.insert(name.to_string(), own.clone());
        Store {
            certs,
            roots: cur.roots.clone(),
        }
    });
    Ok(())
}

/// 名前つきの信頼アンカーを差し替える（PEM。失効リストなし）。
pub fn set_roots_pem(name: &str, pem: &[u8]) -> Result<(), String> {
    set_roots(name, pem, None)
}

/// 名前つきの信頼アンカーと失効リスト（F-377）を一緒に差し替える。信頼アンカー・失効リスト・両方の検証器を
/// 全部作ってから 1 回で入れ替えるので、誤りで返ったときは前の信頼アンカーと失効リストがそのまま効く。
/// `crls` が `None` なら、検証器は失効リストを扱う前と同じものを作る（同じ組み立て・同じ呼び出し）。
///
/// 同じ名前の中身（信頼アンカー・失効リスト）が変わったら信頼の世代を進め（B-705）、前の世代で検証した相手の
/// TLS のセッションを再開させない。新しい名前を足すだけ・同じ中身の適用では進めない（xDS の変換はインラインの
/// 信頼アンカーを変換のたびに入れ直す）。
pub fn set_roots(name: &str, pem: &[u8], crls: Option<&RevocationLists>) -> Result<(), String> {
    let roots = Arc::new(build_roots(pem, crls)?);
    let mut changed = false;
    let mut same = false;
    STORE.rcu(|cur| {
        let old = cur.roots.get(name);
        same = old.is_some_and(|old| old.pem == roots.pem && old.crl_id == roots.crl_id);
        changed = old.is_some() && !same;
        let mut r = cur.roots.clone();
        r.insert(name.to_string(), roots.clone());
        Store {
            certs: cur.certs.clone(),
            roots: r,
        }
    });
    if changed {
        bump_trust_generation();
    }
    // B-776: 拒否（NACK）にすると前の失効リストのままになり、新しい失効が効かない。受け取って、証明書ごとに断る
    let clash = roots
        .crl_server_verifier
        .as_ref()
        .and_then(|v| v.name_clash());
    if let (false, Some((a, b))) = (same, clash) {
        ftlog::warn!(
            "[mesh] trust anchors {}: the issuer names of CRL #{} and CRL #{} may be the same name in different encodings; \
             a certificate is rejected while the newest list that applies to it has the other encoding of its issuer's \
             name. Publish the CA's lists with the same encoding of the name as in its certificates",
            crate::config::shown(name),
            a,
            b
        );
    }
    Ok(())
}

/// 信頼アンカー（と失効リスト）の値を作る（入れ替えはしない）。
fn build_roots(pem: &[u8], crls: Option<&RevocationLists>) -> Result<Roots, String> {
    use rustls::pki_types::pem::PemObject;
    let mut store = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(pem) {
        let c = c.map_err(|e| {
            format!(
                "root certificate: {}",
                crate::tls_reload::pem_error_text(&e)
            )
        })?;
        store.add(c).map_err(|e| format!("root certificate: {e}"))?;
    }
    if store.is_empty() {
        return Err("no trust anchors".into());
    }
    let store = Arc::new(store);
    let Some(crls) = crls else {
        let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            store.clone(),
            PROVIDER.clone(),
        )
        .allow_unauthenticated()
        .build()
        .map_err(|e| format!("client verifier: {e}"))?;
        return Ok(Roots {
            store,
            client_verifier,
            crl_server_verifier: None,
            crl_count: 0,
            crl_id: None,
            pem: pem.to_vec(),
        });
    };
    // F-377: 失効リストの方針は Envoy の既定に合わせる。連鎖の全部（信頼アンカーそのものを除く）を検査し、
    // 発行者の失効リストが無い証明書は失敗、次の更新の時刻を過ぎた失効リストだけなら失敗。
    // `only_verify_leaf_cert_crl` は葉だけを検査する。どの失効リストを使うかは証明書ごとに選ぶ（F-379）
    // 失効リストの鍵は CA の証明書の subject key id で見分ける。`store` は持たないので、もう一度 PEM から読む
    let anchors = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            format!(
                "root certificate: {}",
                crate::tls_reload::pem_error_text(&e)
            )
        })?;
    let verifier = Arc::new(
        super::crl::CrlVerifier::new(store.clone(), &anchors, &crls.crls, crls.only_leaf)
            .map_err(|e| format!("certificate revocation list: {e}"))?,
    );
    Ok(Roots {
        store,
        client_verifier: verifier.clone(),
        crl_server_verifier: Some(verifier),
        crl_count: crls.crls.len(),
        crl_id: Some(crls.id()),
        pem: pem.to_vec(),
    })
}

/// DER の証明書を PEM にする。
pub fn der_to_pem(der: &[u8]) -> String {
    let b64 = super::httpcore::base64_encode(der);
    let mut s = String::with_capacity(b64.len() + 64);
    s.push_str("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        s.push('\n');
    }
    s.push_str("-----END CERTIFICATE-----\n");
    s
}

/// 証明書・信頼アンカーの PEM（管理 API の config_dump。名前 → (証明書チェーン, 信頼アンカー)）。
pub fn pems() -> Vec<(String, Option<Vec<u8>>, Option<Vec<u8>>)> {
    let s = STORE.load();
    let mut v: Vec<_> = s
        .certs
        .iter()
        .map(|(k, c)| (k.clone(), Some(c.chain_pem.clone()), None))
        .collect();
    for (k, r) in &s.roots {
        v.push((k.clone(), None, Some(r.pem.clone())));
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

pub fn cert(name: &str) -> Option<Arc<OwnCert>> {
    STORE.load().certs.get(name).cloned()
}

pub fn roots(name: &str) -> Option<Arc<Roots>> {
    STORE.load().roots.get(name).cloned()
}

/// インラインの検証コンテキスト（TLS のコンテキストの中の `trusted_ca`）の信頼アンカーの名前の接頭辞。名前は
/// 信頼アンカー（と失効リスト。F-377）の中身の印。
pub const INLINE_ROOTS_PREFIX: &str = "inline:";

/// インラインの信頼アンカーの名前の貸し出し（F-377）。
///
/// その名前を使う rustls の設定の検証器が持つ（ハンドシェイクの途中の接続は設定を通して持つ）。誰も持たなくなった
/// 名前は [`prune_inline_roots`] が消す。失効リストの中身の印を名前に入れるので、失効リストが出し直されるたびに
/// 新しい名前ができ、消さないと両方の検証器と解析した失効リスト（大きな失効リストで数十 MiB）が残り続ける。
#[derive(Debug)]
pub struct InlineRootsLease(String);

impl InlineRootsLease {
    /// 貸し出している名前。
    pub fn name(&self) -> &str {
        &self.0
    }
}

/// [`set_inline_roots`] が入れた名前と、その貸し出し（誰も持たなければ `Weak` が切れる）。後片付け
/// （[`prune_inline_roots`]）と貸し出しはこの名前だけを扱い、名前の接頭辞では決めない（SDS の秘密の名前が
/// `inline:` で始まっても消さない）。制御のスレッドだけが触る。入れる処理と消す処理をこの錠で順番にし、入れてから
/// 貸し出すまでの間に消されないようにする。
static INLINE_LEASES: Lazy<Mutex<HashMap<String, Weak<InlineRootsLease>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn lease_locked(
    leases: &mut HashMap<String, Weak<InlineRootsLease>>,
    name: &str,
) -> Arc<InlineRootsLease> {
    if let Some(l) = leases.get(name).and_then(Weak::upgrade) {
        return l;
    }
    let l = Arc::new(InlineRootsLease(name.to_string()));
    leases.insert(name.to_string(), Arc::downgrade(&l));
    l
}

/// インラインの信頼アンカーを入れ（[`set_roots`] と同じ）、名前の貸し出しを返す。呼び手は rustls の設定を作り
/// 終えるまで貸し出しを持つ。
pub fn set_inline_roots(
    name: &str,
    pem: &[u8],
    crls: Option<&RevocationLists>,
) -> Result<Arc<InlineRootsLease>, String> {
    let mut leases = INLINE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    set_roots(name, pem, crls)?;
    Ok(lease_locked(&mut leases, name))
}

/// [`set_inline_roots`] が入れた名前なら、その貸し出し（検証器が持つ）。`inline:` で始まらない名前（SDS の秘密・
/// Linkerd）は錠に触れない。`inline:` で始まっても [`set_inline_roots`] が入れていない名前は貸し出さない。
fn inline_lease(name: &str) -> Option<Arc<InlineRootsLease>> {
    if !name.starts_with(INLINE_ROOTS_PREFIX) {
        return None;
    }
    let mut leases = INLINE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    if !leases.contains_key(name) {
        return None;
    }
    Some(lease_locked(&mut leases, name))
}

/// [`set_inline_roots`] が入れ、誰も持たなくなった信頼アンカーを消し、消した数を返す（xDS の LDS・CDS の適用の
/// 後。制御のスレッド）。
///
/// 信頼の世代は進めない（ほかの名前の中身は変わらない）。今の設定・ハンドシェイクの途中の接続・プールの接続が
/// 使う名前は、検証器が貸し出しを持つので消えない。
pub fn prune_inline_roots() -> usize {
    let mut leases = INLINE_LEASES.lock().unwrap_or_else(|e| e.into_inner());
    let unused: Vec<String> = leases
        .iter()
        .filter(|(_, w)| w.strong_count() == 0)
        .map(|(k, _)| k.clone())
        .collect();
    if unused.is_empty() {
        return 0;
    }
    for k in &unused {
        leases.remove(k);
    }
    let mut removed = 0;
    STORE.rcu(|cur| {
        let mut r = cur.roots.clone();
        let before = r.len();
        for k in &unused {
            r.remove(k);
        }
        removed = before - r.len();
        Store {
            certs: cur.certs.clone(),
            roots: r,
        }
    });
    removed
}

/// 証明書・信頼アンカーの一覧（管理 API の `config_dump` 用。鍵は出さない）。
pub fn summary() -> Vec<(String, String, i64)> {
    let s = STORE.load();
    let mut v: Vec<_> = s
        .certs
        .iter()
        .map(|(k, c)| (k.clone(), c.uri.clone(), c.not_after))
        .collect();
    for (k, r) in &s.roots {
        let text = if r.crl_count == 0 {
            format!("trust anchors: {}", r.store.len())
        } else {
            format!(
                "trust anchors: {}, revocation lists: {}",
                r.store.len(),
                r.crl_count
            )
        };
        v.push((k.clone(), text, 0));
    }
    v
}

// ---------------------------------------------------------------------------
// SAN
// ---------------------------------------------------------------------------

pub use crate::x509_san::{parse_not_after, parse_sans, San};

pub(super) fn san_matches(sans: &[San], matchers: &[SanMatcher]) -> bool {
    if matchers.is_empty() {
        return true;
    }
    sans.iter().any(|s| {
        let (kind, v) = match s {
            San::Uri(u) => (SanKind::Uri, u.as_bytes()),
            San::Dns(d) => (SanKind::Dns, d.as_bytes()),
            San::Ip(_) => return false,
        };
        // SAN は文字列なので、評価できない値は無い
        matchers
            .iter()
            .any(|m| m.kind.is_none_or(|k| k == kind) && m.matcher.matches(v) == Ok(true))
    })
}

/// 受け入れた接続の相手の証明書を、身元として使う前に調べる（接続ごとに 1 回）。SAN をそのままヘッダとラベルへ書くので、
/// 使えない文字の在る証明書は、身元なしにして通さず、誤りにする（身元なしは、身元の条件の無い許可の規則に当たる）。
/// 誤りの文に相手の文字列は入れない。
// B-1244
pub(crate) fn check_peer_names(cert: Option<&[u8]>) -> std::io::Result<()> {
    match cert {
        Some(c) if !crate::x509_san::san_names_are_plain(c) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "peer certificate has a subject alternative name with a disallowed character",
        )),
        _ => Ok(()),
    }
}

/// 証明書の SHA-256（XFCC の `Hash=`）を 16 進で。
pub fn cert_sha256_hex(der: &[u8]) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, der);
    let mut s = String::with_capacity(64);
    for b in d.as_ref() {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
        s.push(char::from_digit((b & 15) as u32, 16).unwrap_or('0'));
    }
    s
}

// ---------------------------------------------------------------------------
// rustls のリゾルバ・検証器
// ---------------------------------------------------------------------------

/// サーバ証明書を名前で引く（ハンドシェイクのたびに現在の値）。
#[derive(Debug)]
pub struct NamedServerCert(pub String);

impl rustls::server::ResolvesServerCert for NamedServerCert {
    fn resolve(&self, _hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        cert(&self.0).map(|c| c.key.clone())
    }
}

/// クライアント証明書を名前で引く。
#[derive(Debug)]
pub struct NamedClientCert(pub String);

impl rustls::client::ResolvesClientCert for NamedClientCert {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        cert(&self.0).map(|c| c.key.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// クライアント証明書の検証（信頼アンカーを名前で引き、SAN の条件を見る）。
#[derive(Debug)]
pub struct MeshClientVerifier {
    pub roots_name: String,
    pub san: Vec<SanMatcher>,
    pub mandatory: bool,
    /// `inline:` の名前の貸し出し（[`prune_inline_roots`] に消させない）
    pub lease: Option<Arc<InlineRootsLease>>,
}

impl ClientCertVerifier for MeshClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let roots = roots(&self.roots_name).ok_or(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))?;
        roots
            .client_verifier
            .verify_client_cert(end_entity, intermediates, now)?;
        if !san_matches(&parse_sans(end_entity), &self.san) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName,
            ));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &PROVIDER.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &PROVIDER.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        PROVIDER
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// サーバ証明書の検証（ホスト名ではなく SAN の条件。Istio の `match_subject_alt_names`）。
#[derive(Debug)]
pub struct MeshServerVerifier {
    /// 信頼アンカーの名前。`None` は検証しない（`insecure_skip_verify`）
    pub roots_name: Option<String>,
    pub san: Vec<SanMatcher>,
    /// SAN の条件が無いとき、IP の名前でも証明書を検査する（要求の Host を名前にするクラスタの HTTP の接続。B-375）
    pub verify_ip_name: bool,
    /// `inline:` の名前の貸し出し（[`prune_inline_roots`] に消させない）
    pub lease: Option<Arc<InlineRootsLease>>,
}

impl MeshServerVerifier {
    /// 失効リストのある信頼アンカーでの検証（F-377・F-379）。連鎖と失効を先に検査し、名前は最後に見る（名前の誤りは
    /// 「連鎖と失効は通り、名前だけが合わない」のときだけ。失効した証明書を名前の誤りと取り違えない）。名前の扱いは
    /// 失効リストの無い経路と同じ（SAN の条件、無ければ SNI の名前）。
    fn verify_with_crls(
        &self,
        v: &super::crl::CrlVerifier,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        v.verify_server_chain(end_entity, intermediates, now)?;
        #[cfg(test)]
        tests::SERVER_PATH.with(|c| c.set((c.get().0, c.get().1 + 1)));
        if self.san.is_empty() {
            // 失効リストの無い経路と同じ（B-323・B-375）
            let check = match server_name {
                ServerName::DnsName(_) => true,
                ServerName::IpAddress(_) => self.verify_ip_name,
                _ => false,
            };
            if check {
                let parsed = rustls::server::ParsedCertificate::try_from(end_entity)?;
                rustls::client::verify_server_name(&parsed, server_name)?;
            }
        } else if !san_matches(&parse_sans(end_entity), &self.san) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
}

impl ServerCertVerifier for MeshServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(name) = &self.roots_name else {
            return Ok(ServerCertVerified::assertion());
        };
        let roots = roots(name).ok_or(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))?;
        // F-377: 失効リストのある信頼アンカーだけ別の経路。無ければ下は失効リストを扱う前と同じ
        if let Some(v) = &roots.crl_server_verifier {
            return self.verify_with_crls(v, end_entity, intermediates, server_name, now);
        }
        let parsed = rustls::server::ParsedCertificate::try_from(end_entity)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &parsed,
            &roots.store,
            intermediates,
            now,
            PROVIDER.signature_verification_algorithms.all,
        )?;
        #[cfg(test)]
        tests::SERVER_PATH.with(|c| c.set((c.get().0 + 1, c.get().1)));
        if self.san.is_empty() {
            // B-323: SAN の条件が無く SNI（DNS 名）があるときは、その名前で証明書を検査する（信頼アンカーに
            // つながる証明書なら宛先を問わず通していた。Envoy の auto_san_validation 相当）。SNI の無い
            // 接続（IP で呼ぶ名前）は名前を問わない。ただし要求の Host を名前にするクラスタ（auto_sni）の HTTP の
            // 接続は IP の名前でも検査する（B-375）
            let check = match server_name {
                ServerName::DnsName(_) => true,
                ServerName::IpAddress(_) => self.verify_ip_name,
                _ => false,
            };
            if check {
                rustls::client::verify_server_name(&parsed, server_name)?;
            }
        } else if !san_matches(&parse_sans(end_entity), &self.san) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &PROVIDER.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &PROVIDER.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        PROVIDER
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 制御プレーンの TLS の指定（版・暗号スイート・鍵交換の群）で絞る rustls の構成の材料（B-1027）。xDS を訳す時にだけ
/// 作る。絞りが無ければ作らず、[`PROVIDER`] と rustls の既定の版で構成を作る。
#[derive(Debug)]
pub struct TlsRestriction {
    /// [`PROVIDER`] の写しの、スイートと群を絞った物
    pub provider: Arc<CryptoProvider>,
    pub versions: &'static [&'static rustls::SupportedProtocolVersion],
    /// 受け側がスイートを一覧の順で選ぶ（`ignore_client_order`）。TLS 1.3 を許さない時だけ立てる（版ごとに分けられない）
    pub server_order: bool,
}

/// 構成を作る暗号プロバイダと版
fn provider_and_versions(
    restriction: Option<&TlsRestriction>,
) -> (
    Arc<CryptoProvider>,
    &'static [&'static rustls::SupportedProtocolVersion],
) {
    match restriction {
        Some(r) => (r.provider.clone(), r.versions),
        None => (PROVIDER.clone(), rustls::DEFAULT_VERSIONS),
    }
}

/// メッシュの受け側（mTLS のサーバ）の rustls 設定。
pub fn server_config(
    cert_name: &str,
    roots_name: Option<&str>,
    san: Vec<SanMatcher>,
    require_client_cert: bool,
    alpn: &[Vec<u8>],
) -> Result<Arc<rustls::ServerConfig>, String> {
    server_config_with(cert_name, roots_name, san, require_client_cert, alpn, None)
}

/// [`server_config`] の、版・スイート・群を絞る形（B-1027）。
pub fn server_config_with(
    cert_name: &str,
    roots_name: Option<&str>,
    san: Vec<SanMatcher>,
    require_client_cert: bool,
    alpn: &[Vec<u8>],
    restriction: Option<&TlsRestriction>,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let (provider, versions) = provider_and_versions(restriction);
    let builder = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| e.to_string())?;
    let builder = match roots_name {
        Some(r) => builder.with_client_cert_verifier(Arc::new(MeshClientVerifier {
            roots_name: r.to_string(),
            san,
            mandatory: require_client_cert,
            lease: inline_lease(r),
        })),
        // B-442: 必須のクライアント証明書を信頼アンカー無しで受けない（以前は証明書を求めずに受けていた）
        None if require_client_cert => {
            return Err("require_client_certificate needs a trusted CA".to_string())
        }
        None => builder.with_no_client_auth(),
    };
    let mut cfg = builder.with_cert_resolver(Arc::new(NamedServerCert(cert_name.to_string())));
    // B-705: 信頼の世代が変わったら前のセッションを再開させない（大きさ・方式は rustls の既定と同じ）
    cfg.session_storage = Arc::new(TrustBoundServerSessions::new());
    cfg.alpn_protocols = alpn.to_vec();
    cfg.ignore_client_order = restriction.is_some_and(|r| r.server_order);
    #[cfg(veil_ktls)]
    {
        cfg.enable_secret_extraction = true;
    }
    Ok(Arc::new(cfg))
}

/// メッシュの送り側（mTLS のクライアント）の rustls 設定。
pub fn client_config(
    cert_name: Option<&str>,
    roots_name: Option<&str>,
    san: Vec<SanMatcher>,
    alpn: &[&[u8]],
    verify_ip_name: bool,
) -> Result<Arc<rustls::ClientConfig>, String> {
    client_config_with(cert_name, roots_name, san, alpn, verify_ip_name, None)
}

/// [`client_config`] の、版・スイート・群を絞る形（B-1027）。
pub fn client_config_with(
    cert_name: Option<&str>,
    roots_name: Option<&str>,
    san: Vec<SanMatcher>,
    alpn: &[&[u8]],
    verify_ip_name: bool,
    restriction: Option<&TlsRestriction>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let (provider, versions) = provider_and_versions(restriction);
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(MeshServerVerifier {
            roots_name: roots_name.map(|s| s.to_string()),
            san,
            verify_ip_name,
            lease: roots_name.and_then(inline_lease),
        }));
    let mut cfg = match cert_name {
        Some(c) => builder.with_client_cert_resolver(Arc::new(NamedClientCert(c.to_string()))),
        None => builder.with_no_client_auth(),
    };
    cfg.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    #[cfg(veil_ktls)]
    {
        cfg.enable_secret_extraction = true;
    }
    Ok(Arc::new(cfg))
}

/// 試験の PKI（rcgen で作る。ファイルを読まない。F-377・B-705）: 信頼アンカー・中間・葉の証明書と失効リスト、
/// メモリの中の rustls のハンドシェイク。
#[cfg(test)]
pub(crate) mod test_pki {
    use super::PROVIDER;
    use rcgen::{
        date_time_ymd, BasicConstraints, CertificateParams, CertificateRevocationListParams,
        CrlDistributionPoint, CrlIssuingDistributionPoint, DistinguishedName, DnType,
        ExtendedKeyUsagePurpose, IsCa, Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose,
        RevocationReason, RevokedCertParams, SanType, SerialNumber,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;

    /// 証明書を発行できる CA（信頼アンカーか中間）。
    pub struct Ca {
        pub params: CertificateParams,
        pub key: KeyPair,
        pub der: CertificateDer<'static>,
        pub pem: String,
    }

    fn ca_params(cn: &str) -> CertificateParams {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params
    }

    /// 自己署名の信頼アンカー。
    pub fn root(cn: &str) -> Ca {
        let params = ca_params(cn);
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        Ca {
            der: cert.der().clone(),
            pem: cert.pem(),
            params,
            key,
        }
    }

    /// `issuer` が発行した中間 CA。
    pub fn intermediate(cn: &str, issuer: &Ca) -> Ca {
        let mut params = ca_params(cn);
        params.use_authority_key_identifier_extension = true;
        let key = KeyPair::generate().unwrap();
        let cert = params
            .signed_by(&key, &Issuer::from_params(&issuer.params, &issuer.key))
            .unwrap();
        Ca {
            der: cert.der().clone(),
            pem: cert.pem(),
            params,
            key,
        }
    }

    /// 鍵と設定を指定した CA（`issuer` が `None` なら自己署名。`edit` は証明書の設定を変える）。
    pub fn ca_with(
        cn: &str,
        issuer: Option<&Ca>,
        key: KeyPair,
        edit: impl FnOnce(&mut CertificateParams),
    ) -> Ca {
        let mut params = ca_params(cn);
        params.use_authority_key_identifier_extension = issuer.is_some();
        edit(&mut params);
        let cert = match issuer {
            Some(i) => params.signed_by(&key, &Issuer::from_params(&i.params, &i.key)),
            None => params.self_signed(&key),
        }
        .unwrap();
        Ca {
            der: cert.der().clone(),
            pem: cert.pem(),
            params,
            key,
        }
    }

    /// subject key id の拡張の無い信頼アンカー（rcgen は CA なら必ず書くので、basicConstraints を手で書く）。
    pub fn root_without_skid(cn: &str) -> Ca {
        ca_with(cn, None, KeyPair::generate().unwrap(), |p| {
            p.is_ca = IsCa::NoCa;
            let mut bc = rcgen::CustomExtension::from_oid_content(
                &[2, 5, 29, 19],
                vec![0x30, 3, 1, 1, 0xff],
            );
            bc.set_criticality(true);
            p.custom_extensions.push(bc);
        })
    }

    pub fn copy_key(key: &KeyPair) -> KeyPair {
        KeyPair::try_from(key.serialize_der()).unwrap()
    }

    /// `ca` の、発行と署名に使う設定だけを変えたもの（CA の証明書はそのまま）。
    pub fn signing_as(ca: &Ca, edit: impl FnOnce(&mut CertificateParams)) -> Ca {
        let mut params = ca.params.clone();
        edit(&mut params);
        Ca {
            params,
            key: copy_key(&ca.key),
            der: ca.der.clone(),
            pem: ca.pem.clone(),
        }
    }

    /// DER の 1 要素。
    pub fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let n = body.len();
        let len = match n {
            0..=0x7f => vec![n as u8],
            0x80..=0xff => vec![0x81, n as u8],
            _ => vec![0x82, (n >> 8) as u8, n as u8],
        };
        [&[tag][..], &len, body].concat()
    }

    /// GeneralName の URI。
    pub fn gn_uri(uri: &str) -> Vec<u8> {
        tlv(0x86, uri.as_bytes())
    }

    /// UTF8String・PrintableString のタグ
    pub const UTF8: u8 = 0x0c;
    pub const PRINTABLE: u8 = 0x13;

    /// 相対の識別名（CN 1 つ。値の文字列の型は `tag`）の SET の中身。
    fn rdn(tag: u8, cn: &str) -> Vec<u8> {
        let atv = [&[6, 3, 0x55, 4, 3][..], &tlv(tag, cn.as_bytes())].concat();
        tlv(0x30, &atv)
    }

    /// GeneralName の directoryName（CN 1 つ）。
    pub fn gn_dir(cn: &str) -> Vec<u8> {
        gn_dir_as(UTF8, cn)
    }

    /// 値の文字列の型を指定した [`gn_dir`]。
    pub fn gn_dir_as(tag: u8, cn: &str) -> Vec<u8> {
        tlv(0xa4, &tlv(0x30, &tlv(0x31, &rdn(tag, cn))))
    }

    /// `[0]` distributionPoint の fullName（`names` は GeneralName を並べたもの）。
    pub fn dp_full(names: &[u8]) -> Vec<u8> {
        tlv(0xa0, &tlv(0xa0, names))
    }

    /// `[0]` distributionPoint の、発行者からの相対の名前（CN 1 つ）。
    pub fn dp_relative(cn: &str) -> Vec<u8> {
        dp_relative_as(UTF8, cn)
    }

    /// 値の文字列の型を指定した [`dp_relative`]。
    pub fn dp_relative_as(tag: u8, cn: &str) -> Vec<u8> {
        tlv(0xa0, &tlv(0xa1, &rdn(tag, cn)))
    }

    /// `ca` の、発行者の名前を PrintableString の `cn` で書くもの（鍵は同じ。rcgen の既定は UTF8String）。
    pub fn printable_name(ca: &Ca, cn: &str) -> Ca {
        signing_as(ca, |p| {
            let mut dn = DistinguishedName::new();
            let cn = rcgen::string::PrintableString::try_from(cn).unwrap();
            dn.push(DnType::CommonName, rcgen::DnValue::PrintableString(cn));
            p.distinguished_name = dn;
        })
    }

    /// CRL 配布点の拡張（配布点は 1 つ。`point` は DistributionPoint の要素を並べたもの）。
    pub fn crldp_ext(point: &[u8]) -> rcgen::CustomExtension {
        rcgen::CustomExtension::from_oid_content(&[2, 5, 29, 31], tlv(0x30, &tlv(0x30, point)))
    }

    pub const EXT_IDP: u8 = 28;
    pub const EXT_AKID: u8 = 35;

    /// 失効リスト `pem` の拡張を `exts`（id-ce の下の番号と値の DER）に入れ替え、`signer` で署名し直す（rcgen は
    /// issuingDistributionPoint に URI しか書けず、authority key id を必ず書く）。
    pub fn crl_with_exts(pem: &str, signer: &Ca, exts: &[(u8, Vec<u8>)]) -> String {
        use crate::x509_san::der_next;
        use rcgen::SigningKey as _;
        use rustls::pki_types::{pem::PemObject as _, CertificateRevocationListDer};
        let der = CertificateRevocationListDer::from_pem_slice(pem.as_bytes()).unwrap();
        let (_, list, _) = der_next(der.as_ref()).unwrap();
        let (_, mut fields, after) = der_next(list).unwrap();
        let (_, _, sig) = der_next(after).unwrap();
        let alg = &after[..after.len() - sig.len()];
        let mut tbs = Vec::new();
        while !fields.is_empty() {
            let (tag, _, rest) = der_next(fields).unwrap();
            if tag != 0xa0 {
                tbs.extend_from_slice(&fields[..fields.len() - rest.len()]);
            }
            fields = rest;
        }
        let mut all = tlv(
            0x30,
            &[&[6, 3, 0x55, 0x1d, 20][..], &tlv(4, &[2, 1, 1])].concat(),
        );
        for (id, value) in exts {
            let critical: &[u8] = if *id == EXT_IDP { &[1, 1, 0xff] } else { &[] };
            let oid = [6, 3, 0x55, 0x1d, *id];
            all.extend(tlv(0x30, &[&oid[..], critical, &tlv(4, value)].concat()));
        }
        tbs.extend(tlv(0xa0, &tlv(0x30, &all)));
        let tbs = tlv(0x30, &tbs);
        let sig = signer.key.sign(&tbs).unwrap();
        let sig = tlv(3, &[&[0][..], &sig].concat());
        super::der_to_pem(&tlv(0x30, &[&tbs[..], alg, &sig].concat()))
            .replace("CERTIFICATE", "X509 CRL")
    }

    /// `old` の名前と鍵を `new` が署名した証明書（名前を保った CA の鍵の入れ替えの間の相互の証明書）。
    pub fn cross_sign(old: &Ca, new: &Ca) -> CertificateDer<'static> {
        let mut params = old.params.clone();
        params.use_authority_key_identifier_extension = true;
        params
            .signed_by(&old.key, &Issuer::from_params(&new.params, &new.key))
            .unwrap()
            .der()
            .clone()
    }

    /// 葉の証明書（サーバとクライアントの両方の用途。SAN は DNS 名と URI）。
    pub struct Leaf {
        pub der: CertificateDer<'static>,
        pub key_pkcs8: Vec<u8>,
    }

    impl Leaf {
        pub fn key(&self) -> PrivateKeyDer<'static> {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8.clone()))
        }
    }

    pub fn leaf(issuer: &Ca, serial: u64, dns: &str, uri: &str) -> Leaf {
        leaf_dp(issuer, serial, dns, uri, None)
    }

    /// CRL 配布点の拡張（URI 1 つ）を持つ葉（`dp` が `None` なら持たない。[`leaf`] と同じ）。
    pub fn leaf_dp(issuer: &Ca, serial: u64, dns: &str, uri: &str, dp: Option<&str>) -> Leaf {
        leaf_with(issuer, serial, dns, uri, dp, true)
    }

    /// `akid` が偽なら authority key id の拡張の無い葉（istiod・cert-manager の証明書は持つ。[`leaf_dp`] は持つ）。
    pub fn leaf_with(
        issuer: &Ca,
        serial: u64,
        dns: &str,
        uri: &str,
        dp: Option<&str>,
        akid: bool,
    ) -> Leaf {
        leaf_edit(issuer, serial, dns, uri, |params| {
            params.use_authority_key_identifier_extension = akid;
            if let Some(u) = dp {
                params.crl_distribution_points = vec![CrlDistributionPoint {
                    uris: vec![u.to_string()],
                }];
            }
        })
    }

    /// 葉の証明書（`edit` は証明書の設定を変える）。
    pub fn leaf_edit(
        issuer: &Ca,
        serial: u64,
        dns: &str,
        uri: &str,
        edit: impl FnOnce(&mut CertificateParams),
    ) -> Leaf {
        let mut params = CertificateParams::new(vec![dns.to_string()]).unwrap();
        params.use_authority_key_identifier_extension = true;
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
        edit(&mut params);
        let key = KeyPair::generate().unwrap();
        let cert = params
            .signed_by(&key, &Issuer::from_params(&issuer.params, &issuer.key))
            .unwrap();
        Leaf {
            der: cert.der().clone(),
            key_pkcs8: key.serialize_der(),
        }
    }

    /// `issuer` の失効リスト（PEM）。`expired` なら次の更新の時刻が過去（2021 年）。
    pub fn crl_pem(issuer: &Ca, revoked: &[u64], expired: bool) -> String {
        let next = if expired { (2021, 1, 1) } else { (4000, 1, 1) };
        crl_pem_at(issuer, revoked, (2020, 1, 1), next)
    }

    /// `issuer` の失効リスト（PEM。thisUpdate・nextUpdate を年・月・日で指定する）。
    pub fn crl_pem_at(
        issuer: &Ca,
        revoked: &[u64],
        this_update: (i32, u8, u8),
        next_update: (i32, u8, u8),
    ) -> String {
        crl_pem_idp(issuer, revoked, this_update, next_update, None)
    }

    /// 配布点（issuingDistributionPoint の distributionPoint。URI 1 つ）で分けた `issuer` の失効リスト（PEM。`idp` が
    /// `None` なら分けていない。[`crl_pem_at`] と同じ）。
    pub fn crl_pem_idp(
        issuer: &Ca,
        revoked: &[u64],
        this_update: (i32, u8, u8),
        next_update: (i32, u8, u8),
        idp: Option<&str>,
    ) -> String {
        let revoked = revoked.iter().map(|s| SerialNumber::from(*s)).collect();
        crl_pem_serials(issuer, revoked, this_update, next_update, idp)
    }

    /// [`crl_pem_idp`] と同じ（失効させる番号をバイトで指定する。中間 CA の番号は rcgen が決める）。
    pub fn crl_pem_serials(
        issuer: &Ca,
        revoked: Vec<SerialNumber>,
        this_update: (i32, u8, u8),
        next_update: (i32, u8, u8),
        idp: Option<&str>,
    ) -> String {
        let revoked_certs = revoked
            .into_iter()
            .map(|serial_number| RevokedCertParams {
                serial_number,
                revocation_time: date_time_ymd(2020, 1, 1),
                reason_code: Some(RevocationReason::KeyCompromise),
                invalidity_date: None,
            })
            .collect();
        let ymd = |(y, m, d): (i32, u8, u8)| date_time_ymd(y, m, d);
        CertificateRevocationListParams {
            this_update: ymd(this_update),
            next_update: ymd(next_update),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: idp.map(|u| CrlIssuingDistributionPoint {
                distribution_point: CrlDistributionPoint {
                    uris: vec![u.to_string()],
                },
                scope: None,
            }),
            revoked_certs,
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&Issuer::from_params(&issuer.params, &issuer.key))
        .unwrap()
        .pem()
        .unwrap()
    }

    /// 普通の rustls のクライアント（`ca` を信頼し、`client` があればクライアント証明書を出す）。
    pub fn stock_client(
        ca: &Ca,
        client: Option<&Leaf>,
        extra: &[CertificateDer<'static>],
    ) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der.clone()).unwrap();
        let b = rustls::ClientConfig::builder_with_provider(PROVIDER.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        Arc::new(match client {
            Some(leaf) => {
                let mut chain = vec![leaf.der.clone()];
                chain.extend(extra.iter().cloned());
                b.with_client_auth_cert(chain, leaf.key()).unwrap()
            }
            None => b.with_no_client_auth(),
        })
    }

    /// 普通の rustls のサーバ（クライアント証明書を求めない。セッションの表は rustls の既定）。
    pub fn stock_server(
        leaf: &Leaf,
        extra: &[CertificateDer<'static>],
    ) -> Arc<rustls::ServerConfig> {
        let mut chain = vec![leaf.der.clone()];
        chain.extend(extra.iter().cloned());
        Arc::new(
            rustls::ServerConfig::builder_with_provider(PROVIDER.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain, leaf.key())
                .unwrap(),
        )
    }

    /// メモリの中の接続（クライアントとサーバ）。
    #[derive(Debug)]
    pub struct Pair {
        pub c: rustls::ClientConnection,
        pub s: rustls::ServerConnection,
    }

    /// ハンドシェイクの誤り（どちら側が断ったか）。
    #[derive(Debug)]
    pub enum Side {
        Client(rustls::Error),
        Server(rustls::Error),
    }

    impl Side {
        pub fn error(&self) -> &rustls::Error {
            match self {
                Side::Client(e) | Side::Server(e) => e,
            }
        }
    }

    impl Pair {
        pub fn new(
            client: Arc<rustls::ClientConfig>,
            server: Arc<rustls::ServerConfig>,
            name: &str,
        ) -> Self {
            Pair {
                c: rustls::ClientConnection::new(
                    client,
                    ServerName::try_from(name.to_string()).unwrap(),
                )
                .unwrap(),
                s: rustls::ServerConnection::new(server).unwrap(),
            }
        }

        fn c2s(&mut self) -> Result<bool, Side> {
            let mut buf = Vec::new();
            while self.c.wants_write() {
                self.c.write_tls(&mut buf).unwrap();
            }
            if buf.is_empty() {
                return Ok(false);
            }
            let mut rd = &buf[..];
            while !rd.is_empty() {
                self.s.read_tls(&mut rd).unwrap();
                self.s.process_new_packets().map_err(Side::Server)?;
            }
            Ok(true)
        }

        fn s2c(&mut self) -> Result<bool, Side> {
            let mut buf = Vec::new();
            while self.s.wants_write() {
                self.s.write_tls(&mut buf).unwrap();
            }
            if buf.is_empty() {
                return Ok(false);
            }
            let mut rd = &buf[..];
            while !rd.is_empty() {
                self.c.read_tls(&mut rd).unwrap();
                self.c.process_new_packets().map_err(Side::Client)?;
            }
            Ok(true)
        }

        /// ハンドシェイクを終えるまでバイトを渡す。`hold_tail` なら、サーバがハンドシェイクの後に出すもの
        /// （TLS 1.3 の NewSessionTicket）をクライアントへまだ渡さない（[`Pair::flush`] で渡す）。
        pub fn handshake(&mut self, hold_tail: bool) -> Result<(), Side> {
            loop {
                let a = self.c2s()?;
                if hold_tail && !self.c.is_handshaking() && !self.s.is_handshaking() {
                    return Ok(());
                }
                let b = self.s2c()?;
                if !a && !b {
                    assert!(
                        !self.c.is_handshaking() && !self.s.is_handshaking(),
                        "handshake stalled"
                    );
                    return Ok(());
                }
            }
        }

        /// 残っているバイトを両方向へ渡す。
        pub fn flush(&mut self) -> Result<(), Side> {
            loop {
                let a = self.c2s()?;
                let b = self.s2c()?;
                if !a && !b {
                    return Ok(());
                }
            }
        }

        /// 確立した接続で両方向にデータを送り、届くことを確かめる。
        pub fn exchange(&mut self) {
            self.c.writer().write_all(b"ping").unwrap();
            self.flush().unwrap();
            let mut got = [0u8; 4];
            self.s.reader().read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            self.s.writer().write_all(b"pong").unwrap();
            self.flush().unwrap();
            self.c.reader().read_exact(&mut got).unwrap();
            assert_eq!(&got, b"pong");
        }

        pub fn resumed(&self) -> bool {
            self.c.handshake_kind() == Some(rustls::HandshakeKind::Resumed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-779: SDS の証明書・鍵・信頼の束の PEM の誤りの文に、入力のバイトを載せない（ログと NACK に出る）
    #[test]
    fn b779_sds_pem_errors_carry_no_input_bytes() {
        const BROKEN: &[u8] = b"-----BEGIN veil-b779-marker\n";
        const CHAIN: &[u8] = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        for r in [
            set_cert_pem("b779", BROKEN, BROKEN),
            set_cert_pem("b779", CHAIN, BROKEN),
            set_roots_pem("b779", BROKEN),
        ] {
            let e = r.unwrap_err();
            // 元の誤りの `Debug` は行のバイトを数の列で持つ（`v` = 118, `e` = 101, …）
            assert!(
                !e.contains("veil-b779") && !e.contains("118, 101, 105, 108"),
                "{e}"
            );
        }
    }

    thread_local! {
        /// サーバ証明書の検証がどちらの経路を通ったか（失効リストなし, 失効リストあり）。試験だけ
        pub(super) static SERVER_PATH: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
        /// `TrustBoundServerSessions` の競合の試験: 世代を進める位置（0 = 進めない）と、表もほかのワーカーのように
        /// 替えるか。試験だけ
        pub(super) static RACE: std::cell::Cell<(u8, bool)> = const { std::cell::Cell::new((0, false)) };
    }

    fn gen_cert(uri: &str) -> (Vec<u8>, String, String) {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.subject_alt_names.push(rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from(uri).unwrap(),
        ));
        params.subject_alt_names.push(rcgen::SanType::DnsName(
            rcgen::string::Ia5String::try_from("a.example").unwrap(),
        ));
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.der().to_vec(), cert.pem(), key.serialize_pem())
    }

    #[test]
    fn sans_and_expiry_are_parsed() {
        let (der, _, _) = gen_cert("spiffe://cluster.local/ns/demo/sa/client");
        let sans = parse_sans(&der);
        assert!(sans.contains(&San::Uri("spiffe://cluster.local/ns/demo/sa/client".into())));
        assert!(sans.contains(&San::Dns("a.example".into())));
        let na = parse_not_after(&der).unwrap();
        // rcgen の既定は 4096 年。2000 年以降であればよい
        assert!(na > 946684800, "{na}");
    }

    #[test]
    fn named_cert_and_roots_roundtrip() {
        let (_, pem, key) = gen_cert("spiffe://cluster.local/ns/demo/sa/x");
        set_cert_pem("test-default", pem.as_bytes(), key.as_bytes()).unwrap();
        set_roots_pem("test-root", pem.as_bytes()).unwrap();
        assert_eq!(
            cert("test-default").unwrap().uri,
            "spiffe://cluster.local/ns/demo/sa/x"
        );
        assert!(roots("test-root").is_some());
        assert_eq!(cert_sha256_hex(b"").len(), 64);
    }
    // B-323: SAN の条件が無ければ SNI の名前で検査する（信頼アンカーにつながれば宛先を問わず通していた）
    #[test]
    fn server_verifier_checks_name_without_san_matchers() {
        let (der, pem, _) = gen_cert("spiffe://cluster.local/ns/demo/sa/srv");
        set_roots_pem("test-root-b323", pem.as_bytes()).unwrap();
        let der = CertificateDer::from(der);
        let now = UnixTime::now();
        let v = MeshServerVerifier {
            roots_name: Some("test-root-b323".into()),
            san: Vec::new(),
            verify_ip_name: false,
            lease: None,
        };
        let ok = ServerName::try_from("a.example").unwrap();
        let bad = ServerName::try_from("b.example").unwrap();
        let ip = ServerName::IpAddress(std::net::IpAddr::from([10, 0, 0, 1]).into());
        assert!(v.verify_server_cert(&der, &[], &ok, &[], now).is_ok());
        assert!(v.verify_server_cert(&der, &[], &bad, &[], now).is_err());
        assert!(v.verify_server_cert(&der, &[], &ip, &[], now).is_ok());
        // SAN の条件があれば名前でなく条件で決める（Istio の mTLS の SNI は証明書に無い）
        let v = MeshServerVerifier {
            roots_name: Some("test-root-b323".into()),
            san: vec![SanMatcher::exact("spiffe://cluster.local/ns/demo/sa/srv")],
            verify_ip_name: false,
            lease: None,
        };
        assert!(v.verify_server_cert(&der, &[], &bad, &[], now).is_ok());
        // B-375: 要求の Host を名前にするクラスタは IP の名前も検査する（証明書に無い IP は通さない）
        let v = MeshServerVerifier {
            roots_name: Some("test-root-b323".into()),
            san: Vec::new(),
            verify_ip_name: true,
            lease: None,
        };
        assert!(v.verify_server_cert(&der, &[], &ok, &[], now).is_ok());
        assert!(v.verify_server_cert(&der, &[], &ip, &[], now).is_err());
    }

    // -----------------------------------------------------------------------
    // F-377: 失効リスト
    // -----------------------------------------------------------------------

    use super::test_pki::*;
    use rustls::CertificateError as CE;

    const URI_C: &str = "spiffe://cluster.local/ns/demo/sa/client";
    const URI_S: &str = "spiffe://cluster.local/ns/demo/sa/server";
    /// Istio の mTLS の SNI（証明書の名前には無い。SAN の条件で検証する）
    const ISTIO_SNI: &str = "outbound_.80_._.server.demo.svc.cluster.local";

    fn lists(pems: &[&str], only_leaf: bool) -> RevocationLists {
        RevocationLists::from_pem(pems.concat().as_bytes(), only_leaf)
            .unwrap()
            .unwrap()
    }

    /// veil の受け側（クライアント証明書を必須にする）。自分の証明書は `ca` の発行で、名前は `srv.test`
    fn veil_server(ca: &Ca, cert_name: &str, roots_name: &str) -> Arc<rustls::ServerConfig> {
        let srv = leaf(ca, 0x0fff_0001, "srv.test", URI_S);
        set_cert_der(cert_name, vec![srv.der.clone()], srv.key()).unwrap();
        server_config(cert_name, Some(roots_name), Vec::new(), true, &[]).unwrap()
    }

    /// veil の送り側（クライアント証明書を出さない）
    fn veil_client(roots_name: &str, san: Vec<SanMatcher>) -> Arc<rustls::ClientConfig> {
        client_config(None, Some(roots_name), san, &[], false).unwrap()
    }

    fn is_revoked(e: &Side) -> bool {
        matches!(e.error(), rustls::Error::InvalidCertificate(CE::Revoked))
    }

    fn is_unknown_status(e: &Side) -> bool {
        matches!(
            e.error(),
            rustls::Error::InvalidCertificate(CE::UnknownRevocationStatus)
        )
    }

    fn is_expired_list(e: &Side) -> bool {
        matches!(
            e.error(),
            rustls::Error::InvalidCertificate(
                CE::ExpiredRevocationList | CE::ExpiredRevocationListContext { .. }
            )
        )
    }

    fn is_crl_signature(e: &Side) -> bool {
        matches!(
            e.error(),
            rustls::Error::InvalidCertRevocationList(rustls::CertRevocationListError::BadSignature)
        )
    }

    /// 信頼アンカー `n` で、`now`（年）の時刻に `chain`（葉が先）を受け側・送り側の検証器で直に検証した結果
    fn verify_at(n: &str, chain: &[CertificateDer<'static>], year: u64) -> [Result<(), Side>; 2] {
        // 年の半ば（試験の失効リストの時刻は 1 月 1 日なので、うるう年の数え違いに依らない）
        let now = UnixTime::since_unix_epoch(Duration::from_secs(
            (year - 1970) * 31_556_952 + 180 * 86_400,
        ));
        let r = roots(n).unwrap();
        let v = MeshServerVerifier {
            roots_name: Some(n.into()),
            san: vec![SanMatcher::exact(URI_S)],
            verify_ip_name: false,
            lease: None,
        };
        let sn = ServerName::try_from(ISTIO_SNI).unwrap();
        [
            r.client_verifier
                .verify_client_cert(&chain[0], &chain[1..], now)
                .map(|_| ())
                .map_err(Side::Server),
            v.verify_server_cert(&chain[0], &chain[1..], &sn, &[], now)
                .map(|_| ())
                .map_err(Side::Client),
        ]
    }

    /// 受け側・送り側の両方の結果を見る
    #[track_caller]
    fn both(rs: [Result<(), Side>; 2], what: &str, ok: impl Fn(&Result<(), Side>) -> bool) {
        for (side, r) in ["inbound", "outbound"].iter().zip(&rs) {
            assert!(ok(r), "{what} ({side}): {r:?}");
        }
    }

    fn revoked(r: &Result<(), Side>) -> bool {
        r.as_ref().is_err_and(is_revoked)
    }

    fn unknown(r: &Result<(), Side>) -> bool {
        r.as_ref().is_err_and(is_unknown_status)
    }

    fn expired(r: &Result<(), Side>) -> bool {
        r.as_ref().is_err_and(is_expired_list)
    }

    fn passes(r: &Result<(), Side>) -> bool {
        r.is_ok()
    }

    /// 信頼アンカー `anchors`（PEM）と失効リスト `pems` を名前 `n` に入れ、`peer` を受け側（クライアント証明書）と
    /// 送り側（サーバ証明書）で検証した結果。veil の受け側の証明書と、普通のクライアントの信頼アンカーは `own`
    fn check_peer(
        own: &Ca,
        anchors: &str,
        n: &str,
        pems: &[&str],
        peer: &Leaf,
    ) -> [Result<(), Side>; 2] {
        set_roots(n, anchors.as_bytes(), Some(&lists(pems, false))).unwrap();
        let inbound = Pair::new(
            stock_client(own, Some(peer), &[]),
            veil_server(own, &format!("{n}-cert"), n),
            "srv.test",
        )
        .handshake(false);
        let outbound = Pair::new(
            veil_client(n, vec![SanMatcher::exact(URI_S)]),
            stock_server(peer, &[]),
            ISTIO_SNI,
        )
        .handshake(false);
        [inbound, outbound]
    }

    /// 配布点の URI（試験の CA の失効リストの issuingDistributionPoint と、葉の CRL 配布点）
    const DP: &str = "http://crl.test/p1";

    fn is_name(e: &Side) -> bool {
        matches!(
            e.error(),
            rustls::Error::InvalidCertificate(
                CE::NotValidForName | CE::NotValidForNameContext { .. }
            )
        )
    }

    /// 内容の読み方: 空・空白だけは失効リストなし、中身のある誤りは断る（誤りの文にバイトを載せない）
    #[test]
    fn crl_pem_empty_whitespace_and_malformed() {
        assert!(RevocationLists::from_pem(b"", false).unwrap().is_none());
        assert!(RevocationLists::from_pem(b" \n\t\r\n", true)
            .unwrap()
            .is_none());
        let e = RevocationLists::from_pem(b"not a revocation list s3cr3t", false).unwrap_err();
        assert!(e.contains("no PEM"), "{e}");
        assert!(!e.contains("s3cr3t"), "{e}");
        let e = RevocationLists::from_pem(b"-----BEGIN X509 CRL s3cr3t\n", false).unwrap_err();
        assert!(!e.contains("s3cr3t"), "{e}");
        // 証明書の PEM だけ（失効リストが無い）も断る
        let ca = root("crl-pem-ca");
        assert!(RevocationLists::from_pem(ca.pem.as_bytes(), false).is_err());
        // 2 つの失効リスト（と前後の空白・証明書）は 2 つとして読む
        let two = format!(
            "\n{}{}{}\n",
            crl_pem(&ca, &[1], false),
            ca.pem,
            crl_pem(&ca, &[2], false)
        );
        let l = RevocationLists::from_pem(two.as_bytes(), true)
            .unwrap()
            .unwrap();
        assert_eq!(l.crls.len(), 2);
        assert!(l.only_leaf);
        // 解析できない DER の失効リストは、信頼アンカーと一緒に作るところで断る
        let bad = RevocationLists {
            crls: vec![CertificateRevocationListDer::from(vec![
                0x30, 0x03, 0x02, 0x01, 0x01,
            ])],
            only_leaf: false,
        };
        let e = build_roots(ca.pem.as_bytes(), Some(&bad)).unwrap_err();
        assert!(e.starts_with("certificate revocation list"), "{e}");
    }

    /// 失効リストの無い信頼アンカーは、失効リストを扱う前と同じ検証器を作り、送り側は前と同じ関数
    /// （`verify_server_cert_signed_by_trust_anchor`）を通る（B-704 の空の失効リストもこれ）
    #[test]
    fn no_list_roots_keep_the_previous_verifiers_and_path() {
        let ca = root("crl-nolist-ca");
        set_roots("crl-nolist", ca.pem.as_bytes(), None).unwrap();
        let r = roots("crl-nolist").unwrap();
        assert!(r.crl_server_verifier.is_none());
        assert_eq!(r.crl_count, 0);
        assert!(r.crl_id.is_none());
        // 以前の set_roots_pem の組み立てと同じ検証器（Debug の全部の項目が同じ）
        let before = rustls::server::WebPkiClientVerifier::builder_with_provider(
            r.store.clone(),
            PROVIDER.clone(),
        )
        .allow_unauthenticated()
        .build()
        .unwrap();
        assert_eq!(format!("{:?}", r.client_verifier), format!("{:?}", before));
        assert!(format!("{:?}", r.client_verifier).contains("crls: []"));
        // 空の失効リストは失効リストなし
        assert!(RevocationLists::from_pem(b"\n", false).unwrap().is_none());

        let srv = leaf(&ca, 0x0100_0001, "srv.test", URI_S);
        let name = ServerName::try_from("srv.test").unwrap();
        let v = MeshServerVerifier {
            roots_name: Some("crl-nolist".into()),
            san: Vec::new(),
            verify_ip_name: false,
            lease: None,
        };
        SERVER_PATH.with(|c| c.set((0, 0)));
        v.verify_server_cert(&srv.der, &[], &name, &[], UnixTime::now())
            .unwrap();
        assert_eq!(SERVER_PATH.with(|c| c.get()), (1, 0));
        // 失効リストのある信頼アンカーは別の経路
        set_roots(
            "crl-list",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[7], false)], false)),
        )
        .unwrap();
        let v = MeshServerVerifier {
            roots_name: Some("crl-list".into()),
            san: Vec::new(),
            verify_ip_name: false,
            lease: None,
        };
        v.verify_server_cert(&srv.der, &[], &name, &[], UnixTime::now())
            .unwrap();
        assert_eq!(SERVER_PATH.with(|c| c.get()), (1, 1));
    }

    /// 送り側の失効リストの経路は連鎖と失効を先に、名前を最後に検査し、名前の不一致だけを名前の誤りで返す
    #[test]
    fn crl_server_verifier_checks_name_last() {
        let ca = root("crl-order-ca");
        let other = root("crl-order-other");
        let good = leaf(&ca, 0x0200_0001, "srv.test", URI_S);
        let bad = leaf(&ca, 0x0200_0002, "srv.test", URI_S);
        let stranger = leaf(&other, 0x0200_0003, "srv.test", URI_S);
        set_roots(
            "crl-order",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[0x0200_0002], false)], false)),
        )
        .unwrap();
        let v = MeshServerVerifier {
            roots_name: Some("crl-order".into()),
            san: Vec::new(),
            verify_ip_name: false,
            lease: None,
        };
        let right = ServerName::try_from("srv.test").unwrap();
        let wrong = ServerName::try_from("wrong.test").unwrap();
        let now = UnixTime::now();
        assert!(v
            .verify_server_cert(&good.der, &[], &right, &[], now)
            .is_ok());
        // 失効と名前の不一致が両方あれば失効（名前は最後）
        assert!(matches!(
            v.verify_server_cert(&bad.der, &[], &wrong, &[], now),
            Err(rustls::Error::InvalidCertificate(CE::Revoked))
        ));
        // 知らない発行者と名前の不一致なら発行者
        assert!(matches!(
            v.verify_server_cert(&stranger.der, &[], &wrong, &[], now),
            Err(rustls::Error::InvalidCertificate(CE::UnknownIssuer))
        ));
        // 連鎖と失効が通り名前だけが合わないときだけ名前の誤り
        assert!(matches!(
            v.verify_server_cert(&good.der, &[], &wrong, &[], now),
            Err(rustls::Error::InvalidCertificate(
                CE::NotValidForName | CE::NotValidForNameContext { .. }
            ))
        ));
    }

    /// 同じ発行者（同じ鍵）の配布点で分けていない失効リストが 2 つ（ファイルの順はどちらでも）: thisUpdate の新しい方を
    /// 使う（BoringSSL と同じ）。新しい方だけが相手を
    /// 失効させるなら受け側・送り側とも断る。古い方が期限切れで新しい方が有効なら通る。発行者の違う失効リスト（信頼アンカーと
    /// 中間）は、並びに関わらずそれぞれの発行者の証明書に効く
    #[test]
    fn crl_lists_of_one_issuer_use_the_newest() {
        let ca = root("crl-multi-ca");
        let cl = leaf(&ca, 0x3000_0001, "c.test", URI_C);
        let srv = leaf(&ca, 0x3000_0002, "srv.test", URI_S);
        let far = (4000, 1, 1);
        let older = crl_pem_at(&ca, &[], (2020, 1, 1), far);
        let newer = crl_pem_at(&ca, &[0x3000_0001, 0x3000_0002], (2021, 1, 1), far);
        let expired_older = crl_pem_at(&ca, &[], (2019, 1, 1), (2020, 1, 1));
        let fresh_newer = crl_pem_at(&ca, &[], (2021, 1, 1), far);
        // ファイルの順に関わらず同じ中身の印（並びはファイルの順のまま）
        let a = lists(&[older.as_str(), newer.as_str()], false);
        let b = lists(&[newer.as_str(), older.as_str()], false);
        assert_eq!(a.id(), b.id());
        assert_eq!(
            a.crls[1].as_ref(),
            lists(&[newer.as_str()], false).crls[0].as_ref()
        );
        let mut seq = 0;
        let mut run = |pems: [&str; 2]| {
            seq += 1;
            let n = format!("crl-multi-{seq}");
            set_roots(&n, ca.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
            let scfg = veil_server(&ca, &format!("{n}-cert"), &n);
            let inbound =
                Pair::new(stock_client(&ca, Some(&cl), &[]), scfg, "srv.test").handshake(false);
            let outbound = Pair::new(
                veil_client(&n, vec![SanMatcher::exact(URI_S)]),
                stock_server(&srv, &[]),
                ISTIO_SNI,
            )
            .handshake(false);
            (inbound, outbound)
        };
        for pems in [[&*older, &*newer], [&*newer, &*older]] {
            let (i, o) = run(pems);
            assert!(i.as_ref().is_err_and(is_revoked), "inbound: {i:?}");
            assert!(o.as_ref().is_err_and(is_revoked), "outbound: {o:?}");
        }
        for pems in [
            [&*expired_older, &*fresh_newer],
            [&*fresh_newer, &*expired_older],
        ] {
            let (i, o) = run(pems);
            assert!(i.is_ok(), "inbound: {i:?}");
            assert!(o.is_ok(), "outbound: {o:?}");
        }
        // 発行者の違う失効リスト: 信頼アンカーの新しい失効リスト（中間を失効させない）と、中間の古い失効リスト
        // （葉を失効させる）
        let int = intermediate("crl-multi-int", &ca);
        let bad = leaf(&int, 0x3100_0001, "c.test", URI_C);
        let good = leaf(&int, 0x3100_0002, "c.test", URI_C);
        let from_root = crl_pem_at(&ca, &[], (2022, 1, 1), far);
        let from_int = crl_pem_at(&int, &[0x3100_0001], (2020, 1, 1), far);
        let chain = [int.der.clone()];
        for (k, pems) in [[&*from_root, &*from_int], [&*from_int, &*from_root]]
            .into_iter()
            .enumerate()
        {
            let n = format!("crl-multi-issuers-{k}");
            set_roots(&n, ca.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
            let scfg = veil_server(&ca, &format!("{n}-cert"), &n);
            Pair::new(
                stock_client(&ca, Some(&good), &chain),
                scfg.clone(),
                "srv.test",
            )
            .handshake(false)
            .unwrap();
            let e = Pair::new(stock_client(&ca, Some(&bad), &chain), scfg, "srv.test")
                .handshake(false)
                .unwrap_err();
            assert!(is_revoked(&e), "{e:?}");
        }
    }

    /// 発行者の全部の証明書の失効リスト（分けていない。古い・相手を失効させる）と、配布点で分けた失効リスト（新しい・
    /// 相手を載せない）: CRL 配布点の無い証明書は、ファイルの順に関わらず分けていない方で検査する（受け側・送り側とも
    /// 失効で断り、失効していない証明書は通す）。分けた方は範囲の外（Envoy と同じ）
    #[test]
    fn crl_complete_list_is_used_before_a_newer_partitioned_list() {
        let ca = root("crl-scope-a");
        let s = leaf(&ca, 0x3200_0001, "srv.test", URI_S);
        let sibling = leaf(&ca, 0x3200_0002, "srv.test", URI_S);
        let far = (4000, 1, 1);
        let complete = crl_pem_idp(&ca, &[0x3200_0001], (2020, 1, 1), far, None);
        let partitioned = crl_pem_idp(&ca, &[], (2021, 1, 1), far, Some(DP));
        for (k, pems) in [[&*complete, &*partitioned], [&*partitioned, &*complete]]
            .into_iter()
            .enumerate()
        {
            let n = format!("crl-scope-a-{k}");
            for r in check_peer(&ca, &ca.pem, &n, &pems, &s) {
                assert!(r.as_ref().is_err_and(is_revoked), "order {k}: {r:?}");
            }
            for r in check_peer(&ca, &ca.pem, &n, &pems, &sibling) {
                assert!(r.is_ok(), "order {k}: {r:?}");
            }
        }
    }

    /// 配布点で分けた失効リストだけを持つ発行者（失効リストが issuingDistributionPoint を持つ CA の形）: CRL 配布点が
    /// その配布点を指す証明書は、その失効リストで検査する（失効は断り、ほかは通す）
    #[test]
    fn crl_partitioned_only_issuer_checks_certificates_of_its_distribution_point() {
        let ca = root("crl-scope-b");
        let s = leaf_dp(&ca, 0x3300_0001, "srv.test", URI_S, Some(DP));
        let sibling = leaf_dp(&ca, 0x3300_0002, "srv.test", URI_S, Some(DP));
        let partitioned = crl_pem_idp(&ca, &[0x3300_0001], (2021, 1, 1), (4000, 1, 1), Some(DP));
        for r in check_peer(&ca, &ca.pem, "crl-scope-b", &[&partitioned], &s) {
            assert!(r.as_ref().is_err_and(is_revoked), "{r:?}");
        }
        for r in check_peer(&ca, &ca.pem, "crl-scope-b", &[&partitioned], &sibling) {
            assert!(r.is_ok(), "{r:?}");
        }
    }

    /// 発行者が配布点で分けた失効リストだけを持つ: CRL 配布点の無い証明書と、別の配布点を指す証明書には範囲の外なので、
    /// 失効の状態が分からずに断る（Envoy の `X509_V_ERR_DIFFERENT_CRL_SCOPE`）。失効していない証明書でも断る
    #[test]
    fn crl_out_of_scope_lists_are_not_used() {
        let ca = root("crl-scope-c1");
        let partitioned = crl_pem_idp(&ca, &[0x3400_0001], (2021, 1, 1), (4000, 1, 1), Some(DP));
        for (serial, dp) in [
            (0x3400_0001, None),
            (0x3400_0002, None),
            (0x3400_0003, Some("http://crl.test/other")),
        ] {
            let s = leaf_dp(&ca, serial, "srv.test", URI_S, dp);
            let rs = check_peer(&ca, &ca.pem, "crl-scope-c1", &[&partitioned], &s);
            both(rs, &format!("{serial:x} {dp:?}"), unknown);
        }
    }

    /// CRL 配布点の合う証明書の発行者が、分けていない失効リストと分けた失効リストの両方を持つ: 範囲の合うもののうち
    /// 新しい方を使う（Envoy と同じ。ファイルの順に依らない）
    #[test]
    fn crl_newest_list_in_scope_is_used_for_a_matching_distribution_point() {
        let ca = root("crl-scope-c2");
        let s = leaf_dp(&ca, 0x3500_0001, "srv.test", URI_S, Some(DP));
        let far = (4000, 1, 1);
        // 新しい分けた失効リストだけが相手を失効させる・新しい分けていない失効リストだけが失効させる
        for (t, revoked_in) in [Some(DP), None].into_iter().enumerate() {
            let other = if revoked_in.is_some() { None } else { Some(DP) };
            let old = crl_pem_idp(&ca, &[], (2020, 1, 1), far, other);
            let new = crl_pem_idp(&ca, &[0x3500_0001], (2021, 1, 1), far, revoked_in);
            for (k, pems) in [[&*old, &*new], [&*new, &*old]].into_iter().enumerate() {
                let rs = check_peer(&ca, &ca.pem, &format!("crl-scope-c2-{t}-{k}"), &pems, &s);
                both(rs, &format!("newer {revoked_in:?} order {k}"), revoked);
            }
        }
    }

    /// B-711: 名前が同じで鍵の違う 2 つの CA（名前を保った鍵の入れ替え）と、それぞれの失効リスト。authority key id で
    /// 選ぶので、どちらが新しくても両方の証明書が通り、それぞれの失効リストの失効が効く。失効リストを出していない
    /// 同じ名前の 3 つ目の CA の証明書は断る（Envoy と同じ）
    #[test]
    fn crl_same_name_issuers_use_their_own_lists() {
        let (a, b, c) = (
            root("crl-same-dn"),
            root("crl-same-dn"),
            root("crl-same-dn"),
        );
        let far = (4000, 1, 1);
        let peer = |ca: &Ca, serial| leaf(ca, serial, "srv.test", URI_S);
        // 互いの番号（失効していない方）を相手の失効リストに載せる: 失効リストを取り違えると失効で断られる
        let la_old = crl_pem_at(&a, &[0x3600_0002, 0x3600_0003], (2020, 1, 1), far);
        let la_new = crl_pem_at(&a, &[0x3600_0002, 0x3600_0003], (2022, 1, 1), far);
        let lb = crl_pem_at(&b, &[0x3600_0001, 0x3600_0004], (2021, 1, 1), far);
        for (k, pems) in [[&*la_old, &*lb], [&*lb, &*la_new]].iter().enumerate() {
            for (j, anchors) in [
                format!("{}{}{}", a.pem, b.pem, c.pem),
                format!("{}{}{}", c.pem, b.pem, a.pem),
            ]
            .iter()
            .enumerate()
            {
                let n = format!("crl-same-dn-{k}-{j}");
                let go = |who: &Leaf| check_peer(&a, anchors, &n, pems, who);
                both(go(&peer(&a, 0x3600_0001)), &n, passes);
                both(go(&peer(&b, 0x3600_0002)), &n, passes);
                both(go(&peer(&a, 0x3600_0003)), &n, revoked);
                both(go(&peer(&b, 0x3600_0004)), &n, revoked);
                both(go(&peer(&c, 0x3600_0005)), &n, unknown);
            }
        }
    }

    /// authority key id の無い証明書も、発行者の証明書の subject key id で正しい失効リストを選ぶ（同じ名前の 2 つの CA の
    /// 失効リストがあっても）。発行者に subject key id が無ければ最も新しいものを選び、違う鍵のものなら失効リストの署名の
    /// 誤りで断る（通さない）
    #[test]
    fn crl_certificate_without_authority_key_id_is_checked() {
        let a = root("crl-noakid");
        let b = root("crl-noakid");
        let bare = |ca: &Ca, serial| leaf_with(ca, serial, "srv.test", URI_S, None, false);
        let la = crl_pem_at(&a, &[0x3610_0002], (2020, 1, 1), FAR);
        let lb = crl_pem_at(&b, &[0x3610_0001], (2021, 1, 1), FAR);
        let good = bare(&a, 0x3610_0001);
        let bad = bare(&a, 0x3610_0002);
        let two = format!("{}{}", b.pem, a.pem);
        for (what, anchors, pems) in [
            ("one list", &a.pem, &[&*la][..]),
            ("two lists", &a.pem, &[&*la, &*lb]),
            ("two lists, two anchors", &two, &[&*la, &*lb]),
        ] {
            let go = |who: &Leaf| check_peer(&a, anchors, "crl-noakid", pems, who);
            both(go(&good), what, passes);
            both(go(&bad), what, revoked);
        }
        let old = root_without_skid("crl-noakid");
        let lo = crl_pem_at(&old, &[0x3610_0002], (2020, 1, 1), FAR);
        for serial in [0x3610_0001, 0x3610_0002] {
            both(
                check_peer(
                    &old,
                    &old.pem,
                    "crl-noakid",
                    &[&lo, &lb],
                    &bare(&old, serial),
                ),
                "issuer without a subject key id",
                |r| r.as_ref().is_err_and(is_crl_signature),
            );
        }
    }

    /// 時刻: 今有効なもののうち最も新しいものを使う。最も新しいものが期限切れなら古い有効なもので検査し（失効も効く）、
    /// まだ始まっていない（thisUpdate が未来の）ものは使わない。有効なものが無ければ断る
    #[test]
    fn crl_selection_prefers_lists_valid_now() {
        let ca = root("crl-time");
        let good = leaf(&ca, 0x3700_0001, "srv.test", URI_S);
        let bad = leaf(&ca, 0x3700_0002, "srv.test", URI_S);
        // 古い（2020〜2040。bad を失効させる）・新しいが短い（2022〜2024。何も載せない）・さらに新しい（2030〜2032。
        // good も載せる）
        let long = crl_pem_at(&ca, &[0x3700_0002], (2020, 1, 1), (2040, 1, 1));
        let short = crl_pem_at(&ca, &[], (2022, 1, 1), (2024, 1, 1));
        let later = crl_pem_at(&ca, &[0x3700_0001, 0x3700_0002], (2030, 1, 1), (2032, 1, 1));
        let n = "crl-time";
        for (k, pems) in [[&*long, &*short, &*later], [&*later, &*short, &*long]]
            .iter()
            .enumerate()
        {
            set_roots(n, ca.pem.as_bytes(), Some(&lists(pems, false))).unwrap();
            let go = |who: &Leaf, year| verify_at(n, std::slice::from_ref(&who.der), year);
            let at = |year: u32| format!("order {k} in {year}");
            both(go(&bad, 2021), &at(2021), revoked);
            both(go(&good, 2021), &at(2021), passes);
            both(go(&bad, 2023), &at(2023), passes); // 最も新しい有効なものが載せていない
            both(go(&bad, 2026), &at(2026), revoked); // 最も新しい（始まっている）ものは期限切れ
            both(go(&good, 2026), &at(2026), passes);
            both(go(&good, 2031), &at(2031), revoked);
            both(go(&good, 2035), &at(2035), passes);
            both(go(&bad, 2035), &at(2035), revoked);
            both(go(&good, 2045), &at(2045), expired);
            both(go(&good, 2015), &at(2015), unknown); // どれも始まっていない
        }
        // 範囲の合う有効なものが無ければ、範囲の外の有効なものでは通さない
        let dp = leaf_dp(&ca, 0x3700_0003, "srv.test", URI_S, Some(DP));
        let mine = crl_pem_idp(&ca, &[], (2020, 1, 1), (2021, 1, 1), Some(DP));
        let other = crl_pem_idp(
            &ca,
            &[],
            (2022, 1, 1),
            (2040, 1, 1),
            Some("http://crl.test/other"),
        );
        set_roots(n, ca.pem.as_bytes(), Some(&lists(&[&mine, &other], false))).unwrap();
        both(
            verify_at(n, std::slice::from_ref(&dp.der), 2026),
            "out of scope",
            expired,
        );
    }

    /// 相手が連鎖に証明書を混ぜても、選ぶ失効リストは変わらない: 中間 I は信頼アンカー R の分けていない失効リストで
    /// 失効している。R の名前を発行者に書き、R の分けた失効リストの配布点を指す偽の証明書 J を I の前に置くと、並びに
    /// 分けた失効リストが先に入り、rustls-webpki は CRL 配布点の無い I にもそれを当てて通してしまう
    #[test]
    fn crl_unrelated_presented_certificates_do_not_change_the_choice() {
        let r = root("crl-junk-root");
        let fake_root = root("crl-junk-root");
        let int = intermediate("crl-junk-int", &r);
        let serial = |c: &CertificateDer<'_>| {
            let cert = webpki::EndEntityCert::try_from(c).unwrap();
            rcgen::SerialNumber::from_slice(cert.serial())
        };
        let peer = leaf(&int, 0x3800_0001, "srv.test", URI_S);
        // 偽の証明書: R の名前の別の鍵で署名（連鎖には入らない）。authority key id は無し（どの鍵の失効リストとも合う）
        let junk = leaf_with(&fake_root, 0x3800_0002, "j.test", URI_S, Some(DP), false);
        let far = (4000, 1, 1);
        let from_int = crl_pem_at(&int, &[], (2020, 1, 1), far);
        let scoped = crl_pem_idp(&r, &[], (2021, 1, 1), far, Some(DP));
        let clean = crl_pem_idp(&r, &[], (2020, 1, 1), far, None);
        let revokes_int = crl_pem_serials(&r, vec![serial(&int.der)], (2020, 1, 1), far, None);
        let n = "crl-junk";
        let chains = [
            vec![peer.der.clone(), int.der.clone()],
            vec![peer.der.clone(), junk.der.clone(), int.der.clone()],
            vec![peer.der.clone(), int.der.clone(), junk.der.clone()],
        ];
        for (k, chain) in chains.iter().enumerate() {
            let pems = [&*from_int, &*revokes_int, &*scoped];
            set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
            both(verify_at(n, chain, 2026), &format!("chain {k}"), revoked);
            // 失効していなければ、混ぜた証明書があっても通る
            let pems = [&*from_int, &*clean, &*scoped];
            set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
            both(verify_at(n, chain, 2026), &format!("chain {k}"), passes);
            // R が分けた失効リストしか持たない: 中間は範囲の外。偽の証明書がそれを持ち込んでも断る
            let pems = [&*from_int, &*scoped];
            set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
            both(verify_at(n, chain, 2026), &format!("chain {k}"), unknown);
            // 葉だけの検査では、葉の発行者の失効リストだけを見る
            set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, true))).unwrap();
            both(verify_at(n, chain, 2026), &format!("chain {k}"), passes);
        }
        // 信頼アンカーにつながらない連鎖は、失効の状態でなく発行者の誤り
        let stray = leaf(&fake_root, 0x3800_0003, "srv.test", URI_S);
        both(verify_at(n, &[stray.der], 2026), "stray", |r| {
            matches!(
                r.as_ref().map_err(Side::error),
                Err(rustls::Error::InvalidCertificate(
                    CE::BadSignature | CE::UnknownIssuer
                ))
            )
        });
        // 発行者の名前が多い連鎖（選ぶ表に入らない）でも、使う連鎖だけで選び直す
        let mut long = vec![peer.der.clone()];
        for i in 0..12u64 {
            let ca = root(&format!("crl-junk-{i}"));
            long.push(leaf(&ca, i + 1, "x.test", URI_S).der);
        }
        long.push(int.der.clone());
        let pems = [&*from_int, &*revokes_int];
        set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
        both(verify_at(n, &long, 2026), "long chain", revoked);
        let pems = [&*from_int, &*clean];
        set_roots(n, r.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
        both(verify_at(n, &long, 2026), "long chain", passes);
    }

    /// 葉の失効リストと中間の失効リストの発行者の名前が同じで鍵が違う（鍵の入れ替えの間の相互の証明書: 葉 → 古い鍵の
    /// CA〈新しい鍵で署名〉→ 新しい鍵の信頼アンカー）: rustls-webpki には発行者の名前ごとに 1 つしか渡せないので断る
    /// （閉じる側。Envoy は両方を使う）。古い鍵の CA も信頼アンカーなら、連鎖は葉だけになるので通る
    #[test]
    fn crl_same_name_issuers_within_one_chain_fail_closed() {
        let old = root("crl-cross");
        let new = root("crl-cross");
        let cross = cross_sign(&old, &new);
        let peer = leaf(&old, 0x3900_0001, "srv.test", URI_S);
        let far = (4000, 1, 1);
        let l_old = crl_pem_at(&old, &[], (2020, 1, 1), far);
        let l_new = crl_pem_at(&new, &[], (2021, 1, 1), far);
        let chain = [peer.der.clone(), cross];
        let n = "crl-cross";
        let pems = [&*l_old, &*l_new];
        set_roots(n, new.pem.as_bytes(), Some(&lists(&pems, false))).unwrap();
        both(verify_at(n, &chain, 2026), "new anchor only", unknown);
        let anchors = format!("{}{}", new.pem, old.pem);
        set_roots(n, anchors.as_bytes(), Some(&lists(&pems, false))).unwrap();
        both(verify_at(n, &chain, 2026), "both anchors", passes);
        // 葉だけの検査なら、葉の失効リストだけを見るので通る
        set_roots(n, new.pem.as_bytes(), Some(&lists(&pems, true))).unwrap();
        both(verify_at(n, &chain, 2026), "leaf only", passes);
    }

    /// 信頼アンカーと失効リストを入れ、2026 年に連鎖を検証した結果
    fn judge(
        n: &str,
        anchors: &str,
        pems: &[&str],
        chain: &[&CertificateDer<'static>],
    ) -> [Result<(), Side>; 2] {
        set_roots(n, anchors.as_bytes(), Some(&lists(pems, false))).unwrap();
        let chain: Vec<_> = chain.iter().map(|c| (*c).clone()).collect();
        verify_at(n, &chain, 2026)
    }

    const FAR: (i32, u8, u8) = (4000, 1, 1);

    /// 失効リストの配布点の名前が URI でないものだけ・発行者からの相対の名前なら、適用の時に理由と番号を添えて断る
    /// （受け取って証明書ごとに外すと、新しい失効が古い範囲の広い失効リストに隠れる）
    #[test]
    fn crl_distribution_point_without_uri_is_rejected_at_apply() {
        let ca = root("crl-nouri");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = crl_pem_at(&ca, &[0x3a00_0001], (2022, 1, 1), FAR);
        for (point, why) in [
            (dp_full(&gn_dir("p1")), "no URI name"),
            (dp_relative("p1"), "relative to the CRL issuer"),
            (Vec::new(), "no distribution point name"),
        ] {
            let bad = crl_with_exts(&part, &ca, &[(EXT_IDP, tlv(0x30, &point))]);
            let e = build_roots(ca.pem.as_bytes(), Some(&lists(&[&all, &bad], false))).unwrap_err();
            assert!(e.contains(why) && e.contains("CRL #2 cannot"), "{e}");
        }
        // rustls-webpki が断るもの（版 1 = 拡張が無い失効リストなど）にも番号が付く
        let l = lists(&[&all], false);
        let mut two = l.clone();
        two.crls.push(CertificateRevocationListDer::from(vec![
            0x30, 0x03, 0x02, 0x01, 0x01,
        ]));
        let e = build_roots(ca.pem.as_bytes(), Some(&two)).unwrap_err();
        assert!(e.contains("CRL #2 cannot be used: malformed CRL"), "{e}");
    }

    /// 証明書の配布点が新しい分割した失効リストを指すが、rustls-webpki が権限を認めない形（URI 以外の名前だけが合う・
    /// reasons・cRLIssuer・相対の名前）なら、古い全体の失効リストで通さずに断る
    #[test]
    fn crl_unverifiable_distribution_point_match_fails_closed() {
        let ca = root("crl-mixed");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = crl_pem_at(&ca, &[0x3a10_0001], (2022, 1, 1), FAR);
        let names = [gn_uri(DP), gn_dir("p1")].concat();
        let part = crl_with_exts(&part, &ca, &[(EXT_IDP, tlv(0x30, &dp_full(&names)))]);
        let who = |serial, point: &[u8]| {
            leaf_edit(&ca, serial, "srv.test", URI_S, |p| {
                p.custom_extensions.push(crldp_ext(point))
            })
        };
        let uri = dp_full(&gn_uri(DP));
        let reasons: &[u8] = &[0x81, 0x02, 0x05, 0x60];
        let crl_issuer = tlv(0xa2, &gn_dir("crl-mixed"));
        let bad = 0x3a10_0001;
        let pems = [&*all, &*part];
        let go = |what: &str, leaf: &Leaf, ok: fn(&Result<(), Side>) -> bool| {
            both(judge("crl-mixed", &ca.pem, &pems, &[&leaf.der]), what, ok);
        };
        go("uri", &who(bad, &uri), revoked);
        go("uri, good", &who(0x3a10_0002, &uri), passes);
        go(
            "other name",
            &who(0x3a10_0003, &dp_full(&gn_dir("p2"))),
            passes,
        );
        for (what, point) in [
            ("directory name", dp_full(&gn_dir("p1"))),
            ("reasons", [&uri[..], reasons].concat()),
            ("cRLIssuer", [&uri[..], &crl_issuer].concat()),
            ("cRLIssuer only", tlv(0xa2, &gn_dir("p1"))),
            ("relative name", dp_relative("p1")),
            ("no name", Vec::new()),
        ] {
            go(what, &who(bad, &point), unknown);
        }
    }

    /// 失効リストの authority key id は発行者の証明書の subject key id と比べる: 検査する証明書の authority key id が
    /// 違っていても・CA に subject key id が無くても、新しい失効リストを外して古いもので通さない
    #[test]
    fn crl_key_is_matched_against_the_issuer_certificate() {
        use rcgen::KeyIdMethod;
        let with_skid = root("crl-skid");
        let bare = root_without_skid("crl-noskid");
        let skid = |ca: &Ca| {
            crate::x509_san::parse_cert_crl_scope(&ca.der)
                .unwrap()
                .skid
                .map(<[u8]>::to_vec)
        };
        let key_id = skid(&with_skid).unwrap();
        assert_eq!(skid(&bare), None);
        for (n, ca) in [("crl-skid", &with_skid), ("crl-noskid", &bare)] {
            // 古い方は authority key id 無し（どの鍵とも合う）・何も載せない。新しい方が葉を失効させる
            let old = crl_with_exts(&crl_pem_at(ca, &[], (2020, 1, 1), FAR), ca, &[]);
            let new = crl_pem_at(ca, &[0x3a20_0001], (2022, 1, 1), FAR);
            let odd = signing_as(ca, |p| {
                p.key_identifier_method = KeyIdMethod::PreSpecified(vec![9; 20])
            });
            for (what, issuer) in [("same akid", ca), ("other akid", &odd)] {
                let bad = leaf(issuer, 0x3a20_0001, "srv.test", URI_S);
                let good = leaf(issuer, 0x3a20_0002, "srv.test", URI_S);
                let go = |l: &Leaf| judge(n, &ca.pem, &[&old, &new], &[&l.der]);
                both(go(&bad), what, revoked);
                both(go(&good), what, passes);
            }
            // authority key id の発行者の番号だけが合わない失効リストも外さない（鍵は同じ。CA の証明書の出し直し）
            let base = crl_pem_at(ca, &[0x3a20_0001], (2022, 1, 1), FAR);
            let serial = tlv(0x30, &[tlv(0x80, &key_id), tlv(0x82, &[99])].concat());
            let serial_only = tlv(0x30, &tlv(0x82, &[99]));
            let akid = if n == "crl-skid" { serial } else { serial_only };
            let renewed = crl_with_exts(&base, ca, &[(EXT_AKID, akid)]);
            let bad = leaf(ca, 0x3a20_0001, "srv.test", URI_S);
            both(
                judge(n, &ca.pem, &[&old, &renewed], &[&bad.der]),
                "other serial",
                revoked,
            );
        }
        // 相手が混ぜた、同じ名前で subject key id の違う偽の CA の証明書は選び方を変えない
        let ca = &with_skid;
        let old = crl_with_exts(&crl_pem_at(ca, &[], (2020, 1, 1), FAR), ca, &[]);
        let new = crl_pem_at(ca, &[0x3a20_0001], (2022, 1, 1), FAR);
        let fake = root("crl-skid");
        let bad = leaf(ca, 0x3a20_0001, "srv.test", URI_S);
        let good = leaf(ca, 0x3a20_0002, "srv.test", URI_S);
        for (who, ok) in [
            (&bad, revoked as fn(&Result<(), Side>) -> bool),
            (&good, passes as fn(&Result<(), Side>) -> bool),
        ] {
            let r = judge("crl-skid", &ca.pem, &[&old, &new], &[&who.der, &fake.der]);
            both(r, "unrelated certificate with the issuer name", ok);
        }
    }

    /// 同じ名前・同じ鍵の中間が 2 枚あり、別々の失効リスト（全体と分割）で失効している: 選び直した後の検証には、作った
    /// 連鎖の証明書だけを渡す（示された全部を渡すと、もう 1 枚を違う失効リストで見て通す）
    #[test]
    fn crl_same_key_intermediates_are_judged_by_their_own_lists() {
        use rcgen::{CrlDistributionPoint, KeyPair, SerialNumber};
        let ca = root("crl-twin-root");
        let key = KeyPair::generate().unwrap();
        let twin = |serial: u64, dp: bool| {
            ca_with("crl-twin-int", Some(&ca), copy_key(&key), |p| {
                p.serial_number = Some(SerialNumber::from(serial));
                if dp {
                    p.crl_distribution_points = vec![CrlDistributionPoint {
                        uris: vec![DP.to_string()],
                    }];
                }
            })
        };
        let (i1, i2) = (twin(0x3a30_0001, false), twin(0x3a30_0002, true));
        let peer = leaf(&i1, 0x3a30_0003, "srv.test", URI_S);
        let all = crl_pem_at(&ca, &[0x3a30_0001], (2020, 1, 1), FAR);
        let part = crl_pem_idp(&ca, &[0x3a30_0002], (2022, 1, 1), FAR, Some(DP));
        let of_int = crl_pem_at(&i1, &[], (2020, 1, 1), FAR);
        for (what, chain) in [
            ("complete first", [&peer.der, &i1.der, &i2.der]),
            ("partitioned first", [&peer.der, &i2.der, &i1.der]),
        ] {
            let r = judge("crl-twin", &ca.pem, &[&all, &part, &of_int], &chain);
            both(r, what, revoked);
        }
    }

    /// 署名を確かめる前に突き合わせる CRL 配布点の長さの上限: 超える証明書は連鎖を作ってから判定する（正しいものは
    /// 今までどおり判定し、署名の合わないものは突き合わせずに断る）
    #[test]
    fn crl_long_distribution_points_are_compared_after_the_signature() {
        use crate::mesh::crl::tests::COMPARED;
        let ca = root("crl-long");
        let rogue = root("crl-long");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = crl_pem_idp(&ca, &[0x3a40_0001], (2022, 1, 1), FAR, Some(DP));
        let who = |ca: &Ca, serial, pad: usize| {
            let mut names: Vec<u8> = (0..pad)
                .flat_map(|i| gn_uri(&format!("http://crl.test/pad/{i:04}")))
                .collect();
            names.extend(gn_uri(DP));
            leaf_edit(ca, serial, "srv.test", URI_S, |p| {
                p.custom_extensions.push(crldp_ext(&dp_full(&names)))
            })
        };
        let go = |l: &Leaf| {
            COMPARED.set(0);
            let r = judge("crl-long", &ca.pem, &[&all, &part], &[&l.der]);
            (r, COMPARED.get())
        };
        let bad_signature = |r: &Result<(), Side>| {
            matches!(r, Err(e) if matches!(
                e.error(),
                rustls::Error::InvalidCertificate(CE::BadSignature)
            ))
        };
        for pad in [0, 100] {
            let (r, n) = go(&who(&ca, 0x3a40_0001, pad));
            both(r, &format!("revoked, {pad} more names"), revoked);
            assert!(n > 0);
            let (r, n) = go(&who(&ca, 0x3a40_0002, pad));
            both(r, &format!("good, {pad} more names"), passes);
            assert!(n > 0);
            let (r, n) = go(&who(&rogue, 0x3a40_0002, pad));
            both(r, &format!("forged, {pad} more names"), bad_signature);
            assert_eq!(n > 0, pad == 0, "{n} comparisons with {pad} more names");
        }
    }

    /// B-776: 同じ CA の新しい失効リストが、発行者の名前を証明書と違う符号化（文字列の型・大文字と小文字・空白）で書いて
    /// いるとき、符号化の同じ古い失効リストで失効済みの証明書を通さない（Envoy は同じ名前とみなして新しい方で断る。veil は
    /// rustls-webpki に渡せないので、失効の状態が分からないとして断る）
    #[test]
    fn crl_newer_list_with_a_differently_encoded_issuer_is_not_ignored() {
        let ca = root("crl enc");
        let n = "crl-enc";
        let bad = leaf(&ca, 0x3b00_0001, "srv.test", URI_S);
        let good = leaf(&ca, 0x3b00_0002, "srv.test", URI_S);
        let old = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let go = |pems: &[&str], l: &Leaf| judge(n, &ca.pem, pems, &[&l.der]);
        // 警告に載せる組（失効リストの番号）
        let clash = || {
            let r = roots(n).unwrap();
            r.crl_server_verifier.as_ref().unwrap().name_clash()
        };
        for name in ["crl enc", "CRL Enc", " crl   enc "] {
            let new = crl_pem_at(
                &printable_name(&ca, name),
                &[0x3b00_0001],
                (2022, 1, 1),
                FAR,
            );
            for pems in [[&*old, &*new], [&*new, &*old]] {
                both(go(&pems, &bad), &format!("revoked, {name:?}"), unknown);
                // 失効していない証明書も断る（渡せない失効リストの中身は見ない）
                both(go(&pems, &good), &format!("good, {name:?}"), unknown);
                assert_eq!(clash(), Some((1, 2)), "{name:?}");
            }
        }
        let other = printable_name(&ca, "crl enc");
        // 符号化の同じ失効リストの方が新しければ、それで判定する
        let new = crl_pem_at(&other, &[], (2022, 1, 1), FAR);
        let newest = crl_pem_at(&ca, &[0x3b00_0001], (2023, 1, 1), FAR);
        both(go(&[&old, &new, &newest], &bad), "newest", revoked);
        both(go(&[&old, &new, &newest], &good), "newest", passes);
        // 発行の時刻が同じなら断る（どちらが後か言えない）
        let same = crl_pem_at(&other, &[], (2020, 1, 1), FAR);
        both(go(&[&old, &same], &good), "same time", unknown);
        // 符号化の違う方が期限切れ・範囲の外・別の鍵なら、今までどおり符号化の同じ方で判定する
        let expired = crl_pem_at(&other, &[], (2022, 1, 1), (2023, 1, 1));
        both(go(&[&old, &expired], &good), "expired", passes);
        let part = crl_pem_idp(&other, &[], (2022, 1, 1), FAR, Some(DP));
        both(go(&[&old, &part], &good), "out of scope", passes);
        let stranger = printable_name(&root("crl enc"), "crl enc");
        let theirs = crl_pem_at(&stranger, &[], (2022, 1, 1), FAR);
        both(go(&[&old, &theirs], &good), "other key", passes);
        // 名前の違う CA の失効リストは関わらない
        let apart = crl_pem_at(&root("crl enc 2"), &[], (2022, 1, 1), FAR);
        both(go(&[&old, &apart], &good), "other name", passes);
        assert_eq!(clash(), None);
    }

    /// B-776: 符号化の違う失効リストの印は、中間の証明書にも、同じ名前の 3 種類の符号化が同居するときにも効く
    #[test]
    fn crl_differently_encoded_issuer_applies_to_intermediates_and_every_encoding() {
        let ca = root("crl enc3");
        let mid = intermediate("crl-enc3-int", &ca);
        let peer = leaf(&mid, 0x3b30_0001, "srv.test", URI_S);
        let of_mid = crl_pem_at(&mid, &[], (2020, 1, 1), FAR);
        let old = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let second = printable_name(&ca, "crl enc3");
        let third = printable_name(&ca, "CRL Enc3");
        let l2 = crl_pem_at(&second, &[], (2021, 1, 1), FAR);
        let l3 = crl_pem_at(&third, &[], (2022, 1, 1), FAR);
        let newest = crl_pem_at(&ca, &[], (2023, 1, 1), FAR);
        let n = "crl-enc3";
        let chain = [&peer.der, &mid.der];
        let go = |pems: &[&str]| judge(n, &ca.pem, pems, &chain);
        both(go(&[&of_mid, &old]), "one encoding", passes);
        both(go(&[&of_mid, &old, &l2]), "two encodings", unknown);
        both(go(&[&of_mid, &old, &l2, &l3]), "three encodings", unknown);
        both(go(&[&l3, &newest, &l2, &old, &of_mid]), "newest", passes);
        // 葉だけの検査なら、中間の発行者の失効リストは見ない
        let pems = [&*of_mid, &*old, &*l2];
        set_roots(n, ca.pem.as_bytes(), Some(&lists(&pems, true))).unwrap();
        let ders = [peer.der.clone(), mid.der.clone()];
        both(verify_at(n, &ders, 2026), "leaf only", passes);
        // 3 種類のどれも、ほかの 2 つの新しい方が見える（符号化の同じものが最新でなければ断る）
        let direct = leaf(&ca, 0x3b30_0002, "srv.test", URI_S);
        let early = crl_pem_at(&third, &[], (2019, 1, 1), FAR);
        let go = |pems: &[&str]| judge(n, &ca.pem, pems, &[&direct.der]);
        both(go(&[&early, &l2, &old]), "newer second", unknown);
        both(go(&[&early, &old]), "older third", passes);
    }

    /// B-776: 証明書の配布点が cRLIssuer だけ（distributionPoint が無い）でも、新しい分割した失効リストを範囲の外とみなして
    /// 古い全体の失効リストで通さない（BoringSSL は cRLIssuer が失効リストの発行者なら範囲の内とする）
    #[test]
    fn crl_distribution_point_with_only_a_crl_issuer_is_not_out_of_scope() {
        let ca = root("crl-only-issuer");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = crl_pem_idp(&ca, &[0x3b40_0001], (2022, 1, 1), FAR, Some(DP));
        let point = tlv(0xa2, &gn_dir("crl-only-issuer"));
        let bad = leaf_edit(&ca, 0x3b40_0001, "srv.test", URI_S, |p| {
            p.custom_extensions.push(crldp_ext(&point))
        });
        for pems in [[&*all, &*part], [&*part, &*all]] {
            let r = judge("crl-only-issuer", &ca.pem, &pems, &[&bad.der]);
            both(r, "revoked", unknown);
        }
    }

    /// B-776: 失効リストと証明書の配布点の directoryName の符号化だけが違うとき、新しい分割した失効リストを範囲の外と
    /// みなして古い全体の失効リストで通さない。名前の違う分割は今までどおり選び分ける
    #[test]
    fn crl_differently_encoded_directory_name_is_not_out_of_scope() {
        let ca = root("crl-dirname");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = |revoked: &[u64], year, uri: &str, dir: &str| {
            let names = [gn_uri(uri), gn_dir(dir)].concat();
            let pem = crl_pem_at(&ca, revoked, (year, 1, 1), FAR);
            crl_with_exts(&pem, &ca, &[(EXT_IDP, tlv(0x30, &dp_full(&names)))])
        };
        let who = |serial, point: &[u8]| {
            leaf_edit(&ca, serial, "srv.test", URI_S, |p| {
                p.custom_extensions.push(crldp_ext(point))
            })
        };
        let bad = 0x3b10_0001;
        let p1 = part(&[bad], 2022, DP, "p 1");
        for (what, point) in [
            ("printable", dp_full(&gn_dir_as(PRINTABLE, "p 1"))),
            ("case", dp_full(&gn_dir("P 1"))),
            ("spaces", dp_full(&gn_dir(" p  1 "))),
            (
                "with another URI",
                dp_full(&[gn_uri("http://crl.test/other"), gn_dir_as(PRINTABLE, "p 1")].concat()),
            ),
            ("relative", dp_relative_as(PRINTABLE, "P 1")),
        ] {
            let l = who(bad, &point);
            both(
                judge("crl-dirname", &ca.pem, &[&all, &p1], &[&l.der]),
                what,
                unknown,
            );
        }
        // URI と directoryName の両方を持つ普通の分割: 名前の違う（もっと新しい）分割は選ばない
        let p2 = part(&[], 2023, "http://crl.test/p2", "p 2");
        let own = dp_full(&[gn_uri(DP), gn_dir("p 1")].concat());
        for (serial, ok) in [
            (bad, revoked as fn(&Result<(), Side>) -> bool),
            (0x3b10_0002, passes as fn(&Result<(), Side>) -> bool),
        ] {
            let l = who(serial, &own);
            let r = judge("crl-dirname", &ca.pem, &[&all, &p1, &p2], &[&l.der]);
            both(r, "two partitions", ok);
        }
    }

    /// B-776: 署名を確かめる前に突き合わせる CRL 配布点の長さの上限は、示された証明書の全部の合計で数える（1 枚ずつは上限の
    /// 内でも、枚数を増やして費用を積ませない）
    #[test]
    fn crl_distribution_point_limit_counts_all_presented_certificates() {
        use crate::mesh::crl::tests::COMPARED;
        let ca = root("crl-total");
        let rogue = root("crl-total");
        let all = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let part = crl_pem_idp(&ca, &[0x3b20_0001], (2022, 1, 1), FAR, Some(DP));
        // 配布点の拡張は 1 枚で約 600 バイト
        let who = |ca: &Ca, serial| {
            let mut names: Vec<u8> = (0..20)
                .flat_map(|i| gn_uri(&format!("http://crl.test/pad/{i:04}")))
                .collect();
            names.extend(gn_uri(DP));
            leaf_edit(ca, serial, "srv.test", URI_S, |p| {
                p.custom_extensions.push(crldp_ext(&dp_full(&names)))
            })
        };
        let go = |chain: &[&Leaf]| {
            COMPARED.set(0);
            let ders: Vec<_> = chain.iter().map(|l| &l.der).collect();
            let r = judge("crl-total", &ca.pem, &[&all, &part], &ders);
            (r, COMPARED.get())
        };
        let forged = who(&rogue, 0x3b20_0003);
        let (_, n) = go(&[&forged]);
        assert!(n > 0, "one certificate is within the limit");
        let (r, n) = go(&[&forged, &forged]);
        both(r, "forged", |r| r.is_err());
        assert_eq!(n, 0, "comparisons before any signature was checked");
        // 正しい証明書は、合計が上限を超えても今までどおり判定する
        for (serial, ok) in [
            (0x3b20_0001, revoked as fn(&Result<(), Side>) -> bool),
            (0x3b20_0002, passes as fn(&Result<(), Side>) -> bool),
        ] {
            both(go(&[&who(&ca, serial), &forged]).0, "over the limit", ok);
        }
    }

    /// onlyContainsUserCerts・onlyContainsCACerts の失効リストは、葉・中間のうち範囲に入る方だけに使う（外れた方は古い
    /// 全体の失効リストで見る）
    #[test]
    fn crl_user_only_and_ca_only_lists_apply_to_their_certificates() {
        use rcgen::{CrlDistributionPoint, KeyPair, SerialNumber};
        let ca = root("crl-role-root");
        let int = ca_with(
            "crl-role-int",
            Some(&ca),
            KeyPair::generate().unwrap(),
            |p| {
                p.serial_number = Some(SerialNumber::from(0x3a50_0001u64));
                p.crl_distribution_points = vec![CrlDistributionPoint {
                    uris: vec![DP.to_string()],
                }];
            },
        );
        let peer = leaf_dp(&int, 0x3a50_0002, "srv.test", URI_S, Some(DP));
        let (user_only, ca_only): (&[u8], &[u8]) = (&[0x81, 1, 0xff], &[0x82, 1, 0xff]);
        let part = |by: &Ca, revoked: &[u64], flag: &[u8]| {
            let idp = tlv(0x30, &[&dp_full(&gn_uri(DP))[..], flag].concat());
            let pem = crl_pem_at(by, revoked, (2022, 1, 1), FAR);
            crl_with_exts(&pem, by, &[(EXT_IDP, idp)])
        };
        let full = |by: &Ca, revoked: &[u64]| crl_pem_at(by, revoked, (2020, 1, 1), FAR);
        let go = |what: &str, pems: &[&str], ok: fn(&Result<(), Side>) -> bool| {
            let r = judge("crl-role", &ca.pem, pems, &[&peer.der, &int.der]);
            both(r, what, ok);
        };
        let (int_id, leaf_id) = (&[0x3a50_0001][..], &[0x3a50_0002][..]);
        let (root_ok, int_ok) = (full(&ca, &[]), full(&int, &[]));
        go("both good", &[&root_ok, &int_ok], passes);
        // 葉（発行者は中間）
        let l = part(&int, leaf_id, user_only);
        go("user-only list, leaf", &[&root_ok, &int_ok, &l], revoked);
        let (l, all) = (part(&int, &[], ca_only), full(&int, leaf_id));
        go("CA-only list, leaf", &[&root_ok, &all, &l], revoked);
        let l = part(&int, leaf_id, ca_only);
        go(
            "CA-only list, leaf is out of scope",
            &[&root_ok, &int_ok, &l],
            passes,
        );
        // 中間（発行者は信頼アンカー）
        let l = part(&ca, int_id, ca_only);
        go(
            "CA-only list, intermediate",
            &[&root_ok, &int_ok, &l],
            revoked,
        );
        let (l, all) = (part(&ca, &[], user_only), full(&ca, int_id));
        go(
            "user-only list, intermediate",
            &[&all, &int_ok, &l],
            revoked,
        );
        // 範囲に入る失効リストが無ければ断る
        let l = part(&ca, &[], user_only);
        go(
            "only a user-only list, intermediate",
            &[&int_ok, &l],
            unknown,
        );
    }

    /// keyUsage に cRLSign の無い中間 CA が署名した失効リストは使わない（断る）
    #[test]
    fn crl_signed_by_an_intermediate_without_crl_sign_is_refused() {
        use rcgen::{KeyPair, KeyUsagePurpose};
        let ca = root("crl-ku-root");
        let int = ca_with("crl-ku-int", Some(&ca), KeyPair::generate().unwrap(), |p| {
            p.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        });
        let signer = signing_as(&int, |p| p.key_usages = vec![KeyUsagePurpose::CrlSign]);
        let peer = leaf(&int, 0x3a60_0001, "srv.test", URI_S);
        let from_root = crl_pem_at(&ca, &[], (2020, 1, 1), FAR);
        let from_int = crl_pem_at(&signer, &[], (2020, 1, 1), FAR);
        let chain = [&peer.der, &int.der];
        both(
            judge("crl-ku", &ca.pem, &[&from_root, &from_int], &chain),
            "no cRLSign",
            |r| {
                matches!(r, Err(e) if matches!(
                    e.error(),
                    rustls::Error::InvalidCertRevocationList(
                        rustls::CertRevocationListError::IssuerInvalidForCrl
                    )
                ))
            },
        );
    }

    /// 受け側: 失効したクライアント証明書を断り、失効していないものは通す
    #[test]
    fn inbound_crl_rejects_revoked_client_cert() {
        let ca = root("crl-in1-ca");
        let good = leaf(&ca, 0x1000_0001, "c.test", URI_C);
        let bad = leaf(&ca, 0x1000_0002, "c.test", URI_C);
        set_roots(
            "crl-in1",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[0x1000_0002], false)], false)),
        )
        .unwrap();
        let scfg = veil_server(&ca, "crl-in1-cert", "crl-in1");
        let mut p = Pair::new(
            stock_client(&ca, Some(&good), &[]),
            scfg.clone(),
            "srv.test",
        );
        p.handshake(false).unwrap();
        p.exchange();
        let mut p = Pair::new(stock_client(&ca, Some(&bad), &[]), scfg, "srv.test");
        let e = p.handshake(false).unwrap_err();
        assert!(matches!(e, Side::Server(_)) && is_revoked(&e), "{e:?}");
    }

    /// 受け側: 信頼アンカー → 中間 → 葉。既定は連鎖の全部を検査し、発行者の失効リストが無い証明書（中間）が
    /// あれば断る。`only_verify_leaf_cert_crl` は葉だけを検査する（葉の発行者〈中間〉の失効リストは要る）
    #[test]
    fn inbound_crl_chain_policy() {
        let ca = root("crl-in2-ca");
        let int = intermediate("crl-in2-int", &ca);
        let good = leaf(&int, 0x1100_0001, "c.test", URI_C);
        let bad = leaf(&int, 0x1100_0002, "c.test", URI_C);
        let from_int = crl_pem(&int, &[0x1100_0002], false);
        let from_root = crl_pem(&ca, &[], false);
        let chain = [int.der.clone()];
        let run = |roots_name: &str, l: RevocationLists, who: &Leaf| {
            set_roots(roots_name, ca.pem.as_bytes(), Some(&l)).unwrap();
            let scfg = veil_server(&ca, &format!("{roots_name}-cert"), roots_name);
            let mut p = Pair::new(stock_client(&ca, Some(who), &chain), scfg, "srv.test");
            p.handshake(false)
        };
        // 中間の失効リストだけ（中間そのものの失効リストが無い）: 既定は断る
        let e = run("crl-in2-a", lists(&[&from_int], false), &good).unwrap_err();
        assert!(is_unknown_status(&e), "{e:?}");
        // 葉だけを検査する: 失効していない葉は通り、失効した葉は断る
        run("crl-in2-b", lists(&[&from_int], true), &good).unwrap();
        let e = run("crl-in2-c", lists(&[&from_int], true), &bad).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
        // 信頼アンカーの失効リストだけ（葉の発行者の失効リストが無い）: どちらの方針でも断る
        let e = run("crl-in2-d", lists(&[&from_root], false), &good).unwrap_err();
        assert!(is_unknown_status(&e), "{e:?}");
        let e = run("crl-in2-e", lists(&[&from_root], true), &good).unwrap_err();
        assert!(is_unknown_status(&e), "{e:?}");
        // 両方あれば連鎖の全部を検査して通る・失効した葉は断る
        run("crl-in2-f", lists(&[&from_root, &from_int], false), &good).unwrap();
        let e = run("crl-in2-g", lists(&[&from_root, &from_int], false), &bad).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
    }

    /// 受け側: 次の更新の時刻を過ぎた失効リストは断る（BoringSSL と同じ）
    #[test]
    fn inbound_crl_expired_list_fails() {
        let ca = root("crl-in3-ca");
        let good = leaf(&ca, 0x1200_0001, "c.test", URI_C);
        set_roots(
            "crl-in3",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[], true)], false)),
        )
        .unwrap();
        let scfg = veil_server(&ca, "crl-in3-cert", "crl-in3");
        let mut p = Pair::new(stock_client(&ca, Some(&good), &[]), scfg, "srv.test");
        let e = p.handshake(false).unwrap_err();
        assert!(is_expired_list(&e), "{e:?}");
    }

    /// 送り側: 失効したサーバ証明書を断る。SAN の条件は今までどおり効く（失効していて SAN が合うものは失効で、
    /// 失効していなくて SAN が合わないものは名前で断る）。SAN の条件が無ければ SNI の名前で検査する
    #[test]
    fn outbound_crl_rejects_revoked_server_cert_with_san_matchers() {
        let ca = root("crl-out1-ca");
        let good = leaf(&ca, 0x2000_0001, "srv.test", URI_S);
        let bad = leaf(&ca, 0x2000_0002, "srv.test", URI_S);
        set_roots(
            "crl-out1",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[0x2000_0002], false)], false)),
        )
        .unwrap();
        let san_ok = || vec![SanMatcher::exact(URI_S)];
        let san_bad = || vec![SanMatcher::exact("spiffe://cluster.local/ns/demo/sa/other")];
        let go = |san: Vec<SanMatcher>, who: &Leaf, sni: &str| {
            let mut p = Pair::new(veil_client("crl-out1", san), stock_server(who, &[]), sni);
            p.handshake(false).map(|_| p)
        };
        go(san_ok(), &good, ISTIO_SNI).unwrap().exchange();
        let e = go(san_ok(), &bad, ISTIO_SNI).unwrap_err();
        assert!(matches!(e, Side::Client(_)) && is_revoked(&e), "{e:?}");
        let e = go(san_bad(), &good, ISTIO_SNI).unwrap_err();
        assert!(is_name(&e), "{e:?}");
        let e = go(san_bad(), &bad, ISTIO_SNI).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
        // SAN の条件が無い: SNI の名前で検査する（B-323）
        go(Vec::new(), &good, "srv.test").unwrap();
        let e = go(Vec::new(), &good, "other.test").unwrap_err();
        assert!(is_name(&e), "{e:?}");
        let e = go(Vec::new(), &bad, "srv.test").unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
    }

    /// 送り側: 連鎖の方針（受け側と同じ）
    #[test]
    fn outbound_crl_chain_policy() {
        let ca = root("crl-out2-ca");
        let int = intermediate("crl-out2-int", &ca);
        let good = leaf(&int, 0x2100_0001, "srv.test", URI_S);
        let bad = leaf(&int, 0x2100_0002, "srv.test", URI_S);
        let from_int = crl_pem(&int, &[0x2100_0002], false);
        let from_root = crl_pem(&ca, &[], false);
        let chain = [int.der.clone()];
        let run = |roots_name: &str, l: RevocationLists, who: &Leaf| {
            set_roots(roots_name, ca.pem.as_bytes(), Some(&l)).unwrap();
            let mut p = Pair::new(
                veil_client(roots_name, vec![SanMatcher::exact(URI_S)]),
                stock_server(who, &chain),
                ISTIO_SNI,
            );
            p.handshake(false)
        };
        let e = run("crl-out2-a", lists(&[&from_int], false), &good).unwrap_err();
        assert!(is_unknown_status(&e), "{e:?}");
        run("crl-out2-b", lists(&[&from_int], true), &good).unwrap();
        let e = run("crl-out2-c", lists(&[&from_int], true), &bad).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
        let e = run("crl-out2-d", lists(&[&from_root], true), &good).unwrap_err();
        assert!(is_unknown_status(&e), "{e:?}");
        run("crl-out2-e", lists(&[&from_root, &from_int], false), &good).unwrap();
        let e = run("crl-out2-f", lists(&[&from_root, &from_int], false), &bad).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
    }

    /// 送り側: 期限の切れた失効リストは断る
    #[test]
    fn outbound_crl_expired_list_fails() {
        let ca = root("crl-out3-ca");
        let good = leaf(&ca, 0x2200_0001, "srv.test", URI_S);
        set_roots(
            "crl-out3",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[], true)], false)),
        )
        .unwrap();
        let mut p = Pair::new(
            veil_client("crl-out3", vec![SanMatcher::exact(URI_S)]),
            stock_server(&good, &[]),
            ISTIO_SNI,
        );
        let e = p.handshake(false).unwrap_err();
        assert!(is_expired_list(&e), "{e:?}");
    }

    /// 更新: 失効リスト A の後に、相手を失効させる失効リスト B を当てると、新しいハンドシェイクは断られ、
    /// 前に張った接続は続く（受け側と送り側）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn crl_update_applies_to_new_handshakes_only() {
        let ca = root("crl-up-ca");
        let peer_c = leaf(&ca, 0x3000_0001, "c.test", URI_C);
        let peer_s = leaf(&ca, 0x3000_0002, "srv.test", URI_S);
        let list_a = crl_pem(&ca, &[0x3000_0009], false);
        let list_b = crl_pem(&ca, &[0x3000_0001, 0x3000_0002, 0x3000_0009], false);
        set_roots("crl-up", ca.pem.as_bytes(), Some(&lists(&[&list_a], false))).unwrap();
        // 受け側
        let scfg = veil_server(&ca, "crl-up-cert", "crl-up");
        let mut inb = Pair::new(
            stock_client(&ca, Some(&peer_c), &[]),
            scfg.clone(),
            "srv.test",
        );
        inb.handshake(false).unwrap();
        // 送り側
        let mut outb = Pair::new(
            veil_client("crl-up", vec![SanMatcher::exact(URI_S)]),
            stock_server(&peer_s, &[]),
            ISTIO_SNI,
        );
        outb.handshake(false).unwrap();
        let gen = trust_generation();
        set_roots("crl-up", ca.pem.as_bytes(), Some(&lists(&[&list_b], false))).unwrap();
        assert!(trust_generation() > gen);
        assert_eq!(roots("crl-up").unwrap().crl_count, 1);
        // 前に張った接続は続く
        inb.exchange();
        outb.exchange();
        // 新しいハンドシェイクは B で断られる
        let mut p = Pair::new(stock_client(&ca, Some(&peer_c), &[]), scfg, "srv.test");
        assert!(is_revoked(&p.handshake(false).unwrap_err()));
        let mut p = Pair::new(
            veil_client("crl-up", vec![SanMatcher::exact(URI_S)]),
            stock_server(&peer_s, &[]),
            ISTIO_SNI,
        );
        assert!(is_revoked(&p.handshake(false).unwrap_err()));
    }

    /// 断った更新は、前の信頼アンカーと失効リストを両方そのまま残す（信頼アンカーだけが入れ替わらない）
    #[test]
    #[serial_test::serial(trust_gen)]
    fn crl_rejected_update_keeps_previous_anchors_and_lists() {
        let ca = root("crl-rej-ca");
        let ca2 = root("crl-rej-ca2");
        let good = leaf(&ca, 0x3100_0001, "c.test", URI_C);
        let bad = leaf(&ca, 0x3100_0002, "c.test", URI_C);
        let list_a = lists(&[&crl_pem(&ca, &[0x3100_0002], false)], false);
        set_roots("crl-rej", ca.pem.as_bytes(), Some(&list_a)).unwrap();
        let gen = trust_generation();
        // 解析できない失効リスト（新しい信頼アンカーと一緒）
        let broken = RevocationLists {
            crls: vec![CertificateRevocationListDer::from(vec![0x30, 0x00])],
            only_leaf: false,
        };
        assert!(set_roots("crl-rej", ca2.pem.as_bytes(), Some(&broken)).is_err());
        // 壊れた信頼アンカー（失効リストは空）
        assert!(set_roots("crl-rej", b"-----BEGIN CERTIFICATE-----\nAAAA\n", None).is_err());
        assert_eq!(trust_generation(), gen);
        let r = roots("crl-rej").unwrap();
        assert_eq!(r.pem, ca.pem.as_bytes());
        assert_eq!(r.crl_count, 1);
        let scfg = veil_server(&ca, "crl-rej-cert", "crl-rej");
        let mut p = Pair::new(
            stock_client(&ca, Some(&good), &[]),
            scfg.clone(),
            "srv.test",
        );
        p.handshake(false).unwrap();
        let mut p = Pair::new(stock_client(&ca, Some(&bad), &[]), scfg, "srv.test");
        assert!(is_revoked(&p.handshake(false).unwrap_err()));
    }

    // -----------------------------------------------------------------------
    // B-705: 信頼の世代とセッションの再開
    // -----------------------------------------------------------------------

    /// 世代を進めるのは、ある名前の中身が変わったときだけ
    #[test]
    #[serial_test::serial(trust_gen)]
    fn trust_generation_moves_only_on_changed_content() {
        let ca = root("b705-gen-ca");
        let ca2 = root("b705-gen-ca2");
        let pem1 = crl_pem(&ca, &[1], false);
        let l = lists(&[&pem1], false);
        let g = trust_generation();
        set_roots("b705-gen", ca.pem.as_bytes(), None).unwrap();
        set_roots("b705-gen-2", ca.pem.as_bytes(), Some(&l)).unwrap();
        set_roots("b705-gen", ca.pem.as_bytes(), None).unwrap();
        set_roots("b705-gen-2", ca.pem.as_bytes(), Some(&l)).unwrap();
        assert_eq!(trust_generation(), g, "new names and identical content");
        set_roots("b705-gen", ca2.pem.as_bytes(), None).unwrap();
        assert_eq!(trust_generation(), g + 1, "anchors changed");
        // 同じ失効リストで葉だけの指定だけを変える
        let l_leaf = lists(&[&pem1], true);
        set_roots("b705-gen-2", ca.pem.as_bytes(), Some(&l_leaf)).unwrap();
        assert_eq!(
            trust_generation(),
            g + 2,
            "only_verify_leaf_cert_crl changed"
        );
        set_roots("b705-gen-2", ca.pem.as_bytes(), None).unwrap();
        assert_eq!(trust_generation(), g + 3, "list removed");
    }

    /// 表へ入れる処理と世代を進める処理の入れ違い（B-705）。世代を読んでから表へ入れない時間を見るまでの間
    /// （位置 1）、見た後・表を選ぶ前（位置 2）に世代が進んでも、前の世代で検証したセッションは新しい世代の表に
    /// 入らない（新しい世代の引きで見つからない）。ほかのワーカーが表を先に替えた場合（`swap`）も同じ。`can_cache` も
    /// 進んだ世代を見たら偽
    #[test]
    #[serial_test::serial(trust_gen)]
    fn resumption_put_and_can_cache_race_with_a_bump() {
        use rustls::server::StoresServerSessions;
        for swap in [false, true] {
            for at in [1u8, 2] {
                TRUST_CHANGED_MS.store(0, Ordering::Release);
                let s = TrustBoundServerSessions::new();
                RACE.with(|c| c.set((at, swap)));
                let stored = s.put(b"k".to_vec(), b"v".to_vec());
                assert_eq!(
                    RACE.with(|c| c.get()),
                    (0, false),
                    "the race point was not reached"
                );
                // 新しい世代の引き（表へ入れない時間が過ぎた後）
                TRUST_CHANGED_MS.store(0, Ordering::Release);
                assert_eq!(
                    s.get(b"k"),
                    None,
                    "put: a bump at point {at} (swap {swap}) left the session in the new generation"
                );
                // 位置 1 は表へ入れない時間で断る。位置 2 で表が新しい世代に替わっていれば、その表に入れない
                if at == 1 || swap {
                    assert!(!stored, "put at point {at} (swap {swap})");
                }
                TRUST_CHANGED_MS.store(0, Ordering::Release);
                let s = TrustBoundServerSessions::new();
                RACE.with(|c| c.set((at, swap)));
                let ok = s.can_cache();
                if at == 1 || swap {
                    assert!(!ok, "can_cache at point {at} (swap {swap})");
                }
            }
        }
        TRUST_CHANGED_MS.store(0, Ordering::Release);
        RACE.with(|c| c.set((0, false)));
    }

    /// 世代を進めてから `RESUMPTION_SETTLE` の間は、受け側の表へ入れない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn resumption_settle_window_refuses_server_puts() {
        use rustls::server::StoresServerSessions;
        let w = RESUMPTION_SETTLE.as_millis() as u64;
        assert!(!settling(0, 5));
        assert!(settling(1000, 1000));
        assert!(settling(1000, 1000 + w - 1));
        assert!(!settling(1000, 1000 + w));
        TRUST_CHANGED_MS.store(0, Ordering::Release);
        let s = TrustBoundServerSessions::new();
        assert!(s.can_cache());
        assert!(s.put(b"k1".to_vec(), b"v1".to_vec()));
        assert_eq!(s.get(b"k1"), Some(b"v1".to_vec()));
        bump_trust_generation();
        // 前の世代の表は使わない・入れない
        assert_eq!(s.get(b"k1"), None);
        assert!(!s.can_cache());
        assert!(!s.put(b"k2".to_vec(), b"v2".to_vec()));
        assert_eq!(s.get(b"k2"), None);
        TRUST_CHANGED_MS.store(0, Ordering::Release);
        assert!(s.put(b"k3".to_vec(), b"v3".to_vec()));
        assert_eq!(s.take(b"k3"), Some(b"v3".to_vec()));
    }

    /// 受け側: 世代が変わらなければ再開する。信頼アンカー・失効リストが変わった後は前のセッションで再開させず、
    /// 新しい状態で全部のハンドシェイクを行う
    #[test]
    #[serial_test::serial(trust_gen)]
    fn resumption_inbound_is_invalidated_by_a_roots_change() {
        TRUST_CHANGED_MS.store(0, Ordering::Release);
        let ca = root("b705-in-ca");
        let ca2 = root("b705-in-ca2");
        let cl = leaf(&ca, 0x5000_0001, "c.test", URI_C);
        let cl2 = leaf(&ca2, 0x5000_0002, "c.test", URI_C);
        set_roots("b705-in", ca.pem.as_bytes(), None).unwrap();
        let scfg = veil_server(&ca, "b705-in-cert", "b705-in");
        let ccfg = stock_client(&ca, Some(&cl), &[]);
        let mut p = Pair::new(ccfg.clone(), scfg.clone(), "srv.test");
        p.handshake(false).unwrap();
        p.exchange();
        assert!(!p.resumed());
        // 適用が無ければ再開する（ふだんのつなぎ直しの費用は変わらない）
        let mut p = Pair::new(ccfg.clone(), scfg.clone(), "srv.test");
        p.handshake(false).unwrap();
        p.exchange();
        assert!(p.resumed());
        // 同じ信頼アンカー + クライアントを失効させる失効リスト: 再開せず、失効で断る
        set_roots(
            "b705-in",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[0x5000_0001], false)], false)),
        )
        .unwrap();
        let mut p = Pair::new(ccfg.clone(), scfg.clone(), "srv.test");
        let e = p.handshake(false).unwrap_err();
        assert!(is_revoked(&e), "{e:?}");
        // 信頼アンカーを別の CA に替える: 前の CA の証明書は再開せず断り、新しい CA の証明書は全部のハンドシェイクで通る
        set_roots("b705-in", ca2.pem.as_bytes(), None).unwrap();
        let mut p = Pair::new(ccfg, scfg.clone(), "srv.test");
        let e = p.handshake(false).unwrap_err();
        assert!(
            matches!(
                e.error(),
                rustls::Error::InvalidCertificate(CE::UnknownIssuer)
            ),
            "{e:?}"
        );
        let mut p = Pair::new(stock_client(&ca, Some(&cl2), &[]), scfg, "srv.test");
        p.handshake(false).unwrap();
        assert!(!p.resumed());
    }

    fn upstream_tls(roots_name: &str) -> crate::mesh::model::UpstreamTls {
        let gen = trust_generation();
        let c = veil_client(roots_name, vec![SanMatcher::exact(URI_S)]);
        crate::mesh::model::UpstreamTls {
            id: crate::mesh::model::TlsId::issue(),
            sni: ISTIO_SNI.into(),
            san_matchers: vec![SanMatcher::exact(URI_S)],
            tcp: c.clone(),
            h1: c.clone(),
            h2: c,
            mesh_mtls: true,
            transport: None,
            principal: None,
            trust_gen: gen,
            regen: Default::default(),
        }
    }

    /// 送り側: 世代が変わらなければ再開する。変わった後は新しい設定（空のセッションの表）で張り、前の世代の
    /// 接続が適用の後に受けたチケット（遅れて届いた NewSessionTicket）は新しい接続で使わない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn resumption_outbound_is_invalidated_by_a_roots_change_and_late_tickets() {
        use crate::mesh::model::UpTlsUse;
        let ca = root("b705-out-ca");
        let ca2 = root("b705-out-ca2");
        let srv = leaf(&ca, 0x6000_0001, "srv.test", URI_S);
        let srv2 = leaf(&ca2, 0x6000_0002, "srv.test", URI_S);
        let server = stock_server(&srv, &[]);
        set_roots("b705-out", ca.pem.as_bytes(), None).unwrap();
        // 適用が無ければ再開する
        let a = upstream_tls("b705-out");
        let mut p = Pair::new(a.config(UpTlsUse::H1), server.clone(), ISTIO_SNI);
        p.handshake(false).unwrap();
        p.exchange();
        let mut p = Pair::new(a.config(UpTlsUse::H1), server.clone(), ISTIO_SNI);
        p.handshake(false).unwrap();
        assert!(p.resumed());
        // 遅れて届くチケット: 適用の前に張った接続が、チケットを適用の後に受ける
        let b = upstream_tls("b705-out");
        let old = b.config(UpTlsUse::H1);
        let mut held = Pair::new(old.clone(), server.clone(), ISTIO_SNI);
        held.handshake(true).unwrap();
        set_roots(
            "b705-out",
            ca.pem.as_bytes(),
            Some(&lists(&[&crl_pem(&ca, &[0x6000_0001], false)], false)),
        )
        .unwrap();
        held.flush().unwrap();
        held.exchange();
        // 次の接続は新しい設定で全部のハンドシェイクを行い、新しい状態（失効）で断られる
        let new = b.config(UpTlsUse::H1);
        assert!(!Arc::ptr_eq(&new, &old));
        assert!(
            Arc::ptr_eq(&new, &b.config(UpTlsUse::H1)),
            "one rebuild per generation"
        );
        let mut p = Pair::new(new, server.clone(), ISTIO_SNI);
        let e = p.handshake(false).unwrap_err();
        assert!(matches!(e, Side::Client(_)) && is_revoked(&e), "{e:?}");
        // 対照: 遅れたチケットは前の設定の表に入っている（そこから再開すれば検証を飛ばす）
        let mut p = Pair::new(old, server.clone(), ISTIO_SNI);
        p.handshake(false).unwrap();
        assert!(p.resumed());
        // 信頼アンカーを別の CA に替える: 新しい CA のサーバへは全部のハンドシェイクで通り、前の CA のサーバは断る
        set_roots("b705-out", ca2.pem.as_bytes(), None).unwrap();
        let mut p = Pair::new(b.config(UpTlsUse::H1), stock_server(&srv2, &[]), ISTIO_SNI);
        p.handshake(false).unwrap();
        assert!(!p.resumed());
        let mut p = Pair::new(b.config(UpTlsUse::H1), server, ISTIO_SNI);
        let e = p.handshake(false).unwrap_err();
        assert!(
            matches!(
                e.error(),
                rustls::Error::InvalidCertificate(CE::UnknownIssuer)
            ),
            "{e:?}"
        );
    }

    /// 1 回のハンドシェイクの検証の費用（F-377 の表）。既定は 0・1・1,000 件で正しさだけを見る。
    /// `VEIL_MESH_CRL_COST=1` のときは 100,000 件も加え、時間・適用の時間・常駐の大きさを出す
    /// （`cargo test --release --lib ... crl_verification_cost -- --nocapture --test-threads=1`）
    #[test]
    fn crl_verification_cost() {
        let measure = std::env::var("VEIL_MESH_CRL_COST").is_ok_and(|v| v == "1");
        let sizes: &[usize] = if measure {
            &[0, 1, 1_000, 100_000]
        } else {
            &[0, 1, 1_000]
        };
        let ca = root("crl-cost-ca");
        let cl = leaf(&ca, 0x7000_0001, "c.test", URI_C);
        let srv = leaf(&ca, 0x7000_0002, "srv.test", URI_S);
        let rss_kib = || -> u64 {
            use std::io::Read as _;
            let mut s = String::new();
            if std::fs::File::open("/proc/self/status")
                .and_then(|mut f| f.read_to_string(&mut s))
                .is_err()
            {
                return 0;
            }
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
                .unwrap_or(0)
        };
        for &n in sizes {
            let name = format!("crl-cost-{n}");
            let pem = if n == 0 {
                None
            } else {
                let serials: Vec<u64> = (0..n as u64).map(|i| 0x7100_0000_0000 + i).collect();
                Some(crl_pem(&ca, &serials, false))
            };
            let rss0 = rss_kib();
            let t0 = std::time::Instant::now();
            let l = pem.as_deref().map(|p| {
                RevocationLists::from_pem(p.as_bytes(), false)
                    .unwrap()
                    .unwrap()
            });
            set_roots(&name, ca.pem.as_bytes(), l.as_ref()).unwrap();
            let apply = t0.elapsed();
            let rss1 = rss_kib();
            let r = roots(&name).unwrap();
            let iters = if !measure {
                3
            } else if n >= 100_000 {
                50
            } else {
                2_000
            };
            let now = UnixTime::now();
            let t = std::time::Instant::now();
            for _ in 0..iters {
                r.client_verifier
                    .verify_client_cert(&cl.der, &[], now)
                    .unwrap();
            }
            let inbound = t.elapsed() / iters;
            let v = MeshServerVerifier {
                roots_name: Some(name.clone()),
                san: vec![SanMatcher::exact(URI_S)],
                verify_ip_name: false,
                lease: None,
            };
            let sn = ServerName::try_from(ISTIO_SNI).unwrap();
            let t = std::time::Instant::now();
            for _ in 0..iters {
                v.verify_server_cert(&srv.der, &[], &sn, &[], now).unwrap();
            }
            let outbound = t.elapsed() / iters;
            if measure {
                println!(
                    "crl-cost serials={n} pem_bytes={} apply_ms={:.1} rss_delta_kib={} inbound_us={:.1} outbound_us={:.1}",
                    pem.as_ref().map_or(0, |p| p.len()),
                    apply.as_secs_f64() * 1e3,
                    rss1.saturating_sub(rss0),
                    inbound.as_secs_f64() * 1e6,
                    outbound.as_secs_f64() * 1e6,
                );
            }
        }
    }
}
