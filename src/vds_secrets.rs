//! VDS で配る秘密（証明書の鎖・秘密鍵・CA）の置き場（F-390。SDS 相当）。
//!
//! 流れ: 制御プレーンから受けた秘密（[`VdsSecret`]）を全部組み立てて検査し、**全部通ってから** 名前ごとのスロット
//! （[`SecretSlot`]）へ入れる。1 つでも誤りなら 1 つも変えない（誤りの文は NACK として制御プレーンへ返る）。
//!
//! 秘密の扱いの約束（変えるときはここを守る）:
//!
//! - 鍵はメモリだけに置く。受けた鍵の PEM は [`WipeOnDrop`] が持ち、破棄でゼロにする。写しを増やさない（`Clone` を
//!   付けない）。
//! - `Debug` は手で書き、名前・長さ・指紋だけを出す（derive しない）。
//! - 誤りの文は「秘密の名前 + 種類」。PEM・DER のバイトも、ライブラリの誤りの文もそのまま入れない。
//!
//! スロットを読むのは TLS のハンドシェイク（後の単位のリゾルバ・検証器）だけで、要求の経路は読まない。読み取りは
//! `ArcSwapOption` の読み取り 1 回と `Arc` の複製 1 回で、錠も確保も無い。スロットの表（`Mutex`）に触るのは、設定を
//! 組み立てる側と VDS のスレッドだけ。
//!
//! 形は `mesh::identity` と同じだが、feature（`mesh` と `vds`）も名前の空間（SDS の秘密の名前）も違うので分けて持つ。

#[cfg(not(any(target_os = "openbsd", target_os = "netbsd")))]
use aws_lc_rs::digest;
#[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
use ring::digest;

use crate::tls_reload::pem_error_text;
use crate::x509_san::{parse_not_after, parse_not_before};
use arc_swap::ArcSwapOption;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::{InconsistentKeys, RootCertStore};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

/// 秘密の名前の長さの上限。
pub const MAX_NAME_LEN: usize = 128;

/// 秘密の名前に使える形か（`[A-Za-z0-9._-]` の 1〜128 文字）。名前はログ・状態・メトリクスのラベルに出る。
pub fn is_valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 破棄するときに中身をゼロにするバイト列。`Debug` は長さだけを出す。
pub struct WipeOnDrop<B: AsMut<[u8]>>(B);

impl<B: AsMut<[u8]>> Drop for WipeOnDrop<B> {
    fn drop(&mut self) {
        crate::system::secure_zero(self.0.as_mut());
    }
}

impl fmt::Debug for WipeOnDrop<Vec<u8>> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

/// 制御プレーンから受けた秘密 1 件。どの項目も PEM で、使わない項目は空。
///
/// 証明書の鎖と鍵は組で持つ（片方だけは誤り）。CA は単独でも、組と一緒でもよい。
pub struct VdsSecret {
    name: String,
    certificate_chain: Vec<u8>,
    private_key: WipeOnDrop<Vec<u8>>,
    trusted_ca: Vec<u8>,
}

impl VdsSecret {
    /// 受けたバイト列をそのまま引き取る（写さない）。検査は [`SecretStore::apply`] がする。
    pub fn new(
        name: String,
        certificate_chain: Vec<u8>,
        private_key: Vec<u8>,
        trusted_ca: Vec<u8>,
    ) -> Self {
        Self {
            name,
            certificate_chain,
            private_key: WipeOnDrop(private_key),
            trusted_ca,
        }
    }
}

impl fmt::Debug for VdsSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VdsSecret")
            .field("name", &self.name)
            .field("certificate_chain_len", &self.certificate_chain.len())
            .field("private_key_len", &self.private_key.0.len())
            .field("trusted_ca_len", &self.trusted_ca.len())
            .finish()
    }
}

/// 証明書と鍵の組（組の一致と期限を確かめた後）。
struct Identity {
    key: Arc<CertifiedKey>,
    /// 葉の証明書の SHA-256（16 進）
    sha256: String,
    /// 葉の証明書の有効期間（UNIX 秒）
    not_before: i64,
    not_after: i64,
}

/// 検査を通って使われている秘密。
pub struct ActiveSecret {
    identity: Option<Identity>,
    roots: Option<Arc<RootCertStore>>,
    updated_unix: i64,
}

impl ActiveSecret {
    /// 証明書と鍵の組（CA だけの秘密なら `None`）。
    pub fn certified_key(&self) -> Option<&Arc<CertifiedKey>> {
        self.identity.as_ref().map(|i| &i.key)
    }

    /// 信頼の根（CA の無い秘密なら `None`）。
    pub fn roots(&self) -> Option<&Arc<RootCertStore>> {
        self.roots.as_ref()
    }

    /// PEM を組み立てて検査する。誤りの文は名前を含まない（呼び出し側が足す）。
    fn build(secret: &VdsSecret, now: i64) -> Result<Self, String> {
        let has_chain = !secret.certificate_chain.is_empty();
        let has_key = !secret.private_key.0.is_empty();
        let identity = match (has_chain, has_key) {
            (true, true) => Some(Identity::build(
                &secret.certificate_chain,
                &secret.private_key.0,
                now,
            )?),
            (true, false) => return Err("a certificate chain without a private key".into()),
            (false, true) => return Err("a private key without a certificate chain".into()),
            (false, false) => None,
        };
        let roots = if secret.trusted_ca.is_empty() {
            None
        } else {
            Some(Arc::new(build_roots(&secret.trusted_ca)?))
        };
        if identity.is_none() && roots.is_none() {
            return Err("neither a certificate nor a trusted CA".into());
        }
        Ok(Self {
            identity,
            roots,
            updated_unix: now,
        })
    }
}

impl fmt::Debug for ActiveSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveSecret")
            .field("cert_sha256", &self.identity.as_ref().map(|i| &i.sha256))
            .field("not_after", &self.identity.as_ref().map(|i| i.not_after))
            .field("trusted_ca", &self.roots.as_ref().map(|r| r.len()))
            .finish()
    }
}

/// PEM の証明書を全部読む。1 つも無ければ誤り。
fn read_certs(what: &str, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{what}: {}", pem_error_text(&e)))?;
    if certs.is_empty() {
        return Err(format!("{what}: no PEM certificate"));
    }
    Ok(certs)
}

impl Identity {
    fn build(chain_pem: &[u8], key_pem: &[u8], now: i64) -> Result<Self, String> {
        let chain = read_certs("certificate chain", chain_pem)?;
        // 葉の後ろの証明書は、相手へそのまま送る。形だけを見る（期限は見ない: 期限の切れた相互署名の証明書を
        // わざと付ける運用がある）
        let mut validity = Vec::with_capacity(chain.len());
        for (i, c) in chain.iter().enumerate() {
            match (parse_not_before(c), parse_not_after(c)) {
                (Some(nb), Some(na)) => validity.push((nb, na)),
                _ => {
                    return Err(format!(
                        "certificate chain: certificate {} is malformed",
                        i + 1
                    ))
                }
            }
        }
        let (not_before, not_after) = validity[0];

        let key = PrivateKeyDer::from_pem_slice(key_pem)
            .map_err(|e| format!("private key: {}", pem_error_text(&e)))?;
        // DER は所有で渡す（rustls のプロバイダが、読んだ後にゼロにする）
        let key = crate::tls_provider::provider::default_provider()
            .key_provider
            .load_private_key(key)
            .map_err(|_| "private key: malformed or of an unsupported type".to_string())?;
        let sha256 = sha256_hex(&chain[0]);
        let key = CertifiedKey::new(chain, key);
        key.keys_match().map_err(|e| match e {
            rustls::Error::InconsistentKeys(InconsistentKeys::KeyMismatch) => {
                "the private key does not match the certificate"
            }
            // 確かめられない組も通さない（veil の使うプロバイダの鍵は、どれも公開鍵を返す）
            rustls::Error::InconsistentKeys(_) => {
                "the private key cannot be checked against the certificate"
            }
            _ => "certificate chain: the certificate is malformed or unsupported",
        })?;
        // notAfter の時刻そのものは有効（RFC 5280 の 4.1.2.5）
        if now > not_after {
            return Err("the certificate has expired".into());
        }
        Ok(Self {
            key: Arc::new(key),
            sha256,
            not_before,
            not_after,
        })
    }
}

/// CA の束を信頼の根にする。1 つでも使えなければ誤り。CA の期限は見ない（rustls の検証も信頼の根の期限を見ない。
/// 入れ替えの途中の束には、期限の切れた古い CA が残り得る）。
fn build_roots(pem: &[u8]) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for (i, c) in read_certs("trusted CA", pem)?.into_iter().enumerate() {
        roots.add(c).map_err(|_| {
            format!(
                "trusted CA: certificate {} cannot be used as a trust anchor",
                i + 1
            )
        })?;
    }
    Ok(roots)
}

fn sha256_hex(der: &[u8]) -> String {
    use fmt::Write;
    let mut s = String::with_capacity(64);
    for b in digest::digest(&digest::SHA256, der).as_ref() {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 名前 1 つの置き場。参照する側（TLS の設定）が `Arc` で持ち、ハンドシェイクのたびに今の値を読む。
///
/// 差し替えは 1 回の入れ替えで、読む側は古い値か新しい値のどちらかの全体を見る（証明書・鍵・CA が混ざらない）。
pub struct SecretSlot {
    name: String,
    current: ArcSwapOption<ActiveSecret>,
}

impl SecretSlot {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 今の秘密（まだ届いていなければ `None`）。錠も確保も無い。
    #[inline]
    pub fn load(&self) -> Option<Arc<ActiveSecret>> {
        self.current.load_full()
    }
}

impl fmt::Debug for SecretSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSlot")
            .field("name", &self.name)
            .field("current", &self.load())
            .finish()
    }
}

struct Entry {
    slot: Arc<SecretSlot>,
    /// 今の設定が参照している（制御プレーンへ頼む）名前か
    requested: bool,
}

/// [`SecretStore::apply`] の結果（名前だけ）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// 差し替えた秘密
    pub updated: Vec<String>,
    /// 差し替えたうち、証明書の `notBefore` がまだ来ていないもの
    pub not_yet_valid: Vec<String>,
    /// 頼んでいないので使わずに捨てた秘密
    pub unrequested: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretState {
    /// まだ届いていない
    Waiting,
    /// 届いたものを使っている
    Active,
}

/// 名前 1 つの状態（管理 API 用。鍵も PEM も持たない）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SecretStatus {
    pub name: String,
    pub state: SecretState,
    /// 葉の証明書の SHA-256（16 進。CA だけの秘密は `None`）
    pub cert_sha256: Option<String>,
    /// 葉の証明書の期限（UNIX 秒）
    pub not_after: Option<i64>,
    /// 最後に差し替えた時刻（UNIX 秒）
    pub updated_unix: Option<i64>,
}

/// 名前で引く秘密の置き場。
#[derive(Default)]
pub struct SecretStore {
    entries: Mutex<BTreeMap<String, Entry>>,
}

impl SecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 錠の中では表の出し入れだけをし、途中で panic しても表は壊れない（毒は無視してよい）。
    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `name` のスロット（無ければ空で作る）。設定を組み立てる側が 1 回引いて持つ（ハンドシェイクでは呼ばない）。
    ///
    /// 誰かが持っている間、同じ名前は必ず同じスロットを返す（差し替えが、持っている全員に届く）。
    pub fn slot(&self, name: &str) -> Result<Arc<SecretSlot>, String> {
        check_name(name)?;
        Ok(Arc::clone(&entry(&mut self.entries(), name).slot))
    }

    /// 今の設定が参照する名前の全部を置き換える。以後 [`SecretStore::apply`] はこの名前だけを受ける。
    ///
    /// 外れた名前のスロットは、誰も持っていなければ捨てる（鍵も解放する）。前の設定がまだ持っていれば、値を残す
    /// （前の設定で処理中の接続を失敗させない）。
    pub fn set_requested<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), String> {
        let names: HashSet<&str> = names.into_iter().collect();
        for n in &names {
            check_name(n)?;
        }
        let mut entries = self.entries();
        for n in &names {
            entry(&mut entries, n);
        }
        entries.retain(|n, e| {
            e.requested = names.contains(n.as_str());
            // 新しい持ち主はこの表からしか作れず、表の錠を握っているので、1 なら誰も持っていない
            e.requested || Arc::strong_count(&e.slot) > 1
        });
        Ok(())
    }

    /// 参照しているのに、まだ届いていない名前（空なら全部そろった。起動の待ちに使う）。
    pub fn waiting(&self) -> Vec<String> {
        self.entries()
            .values()
            .filter(|e| e.requested && e.slot.current.load().is_none())
            .map(|e| e.slot.name.clone())
            .collect()
    }

    /// 受けた秘密を全部検査し、**全部通ったら** スロットへ入れる。1 つでも誤りなら何も変えずに誤りを返す。
    ///
    /// 頼んでいない名前は、中身を見ずに捨てて警告する。応答に無い名前は、前に受け入れたものを使い続ける。
    pub fn apply(&self, secrets: Vec<VdsSecret>) -> Result<Applied, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.apply_at(secrets, now)
    }

    fn apply_at(&self, secrets: Vec<VdsSecret>, now: i64) -> Result<Applied, String> {
        let mut seen = HashSet::with_capacity(secrets.len());
        for (i, s) in secrets.iter().enumerate() {
            // 使えない名前は文に入れない（改行・長い値がログと NACK に出る）
            check_name(&s.name).map_err(|e| format!("secret {} of the response: {e}", i + 1))?;
            if !seen.insert(s.name.as_str()) {
                return Err(format!(
                    "secret \"{}\": more than one with this name",
                    s.name
                ));
            }
        }
        drop(seen);

        // 組み立て（鍵の計算を含む）は表の錠の外でする
        let requested: HashSet<String> = self
            .entries()
            .values()
            .filter(|e| e.requested)
            .map(|e| e.slot.name.clone())
            .collect();
        let mut applied = Applied::default();
        let mut built = Vec::with_capacity(secrets.len());
        for s in secrets {
            if requested.contains(&s.name) {
                let active = ActiveSecret::build(&s, now)
                    .map_err(|e| format!("secret \"{}\": {e}", s.name))?;
                let active = Arc::new(active);
                self.entries()[&s.name].slot.current.store(Some(active.clone()));
                built.push((s.name.clone(), active));
            } else {
                applied.unrequested.push(s.name.clone());
            }
            // `s` はここで破棄され、鍵の PEM がゼロになる（誤りで抜けるときは、残りの全部も）
        }

        // ここから先は失敗しない
        let entries = self.entries();
        for (name, active) in built {
            // 組み立ての間に参照が外れた名前には入れない
            let Some(e) = entries.get(&name).filter(|e| e.requested) else {
                applied.unrequested.push(name);
                continue;
            };
            if active.identity.as_ref().is_some_and(|i| i.not_before > now) {
                applied.not_yet_valid.push(name.clone());
            }
            e.slot.current.store(Some(active));
            applied.updated.push(name);
        }
        drop(entries);

        for name in &applied.not_yet_valid {
            ftlog::warn!(
                "[VDS] secret \"{}\": the certificate is not valid yet (check the clocks); using it",
                name
            );
        }
        for name in &applied.unrequested {
            ftlog::warn!("[VDS] secret \"{}\" was not requested; discarding it", name);
        }
        Ok(applied)
    }

    /// 参照している名前ごとの状態（名前の順）。
    pub fn status(&self) -> Vec<SecretStatus> {
        self.entries()
            .values()
            .filter(|e| e.requested)
            .map(|e| {
                let current = e.slot.load();
                let identity = current.as_ref().and_then(|c| c.identity.as_ref());
                SecretStatus {
                    name: e.slot.name.clone(),
                    state: if current.is_some() {
                        SecretState::Active
                    } else {
                        SecretState::Waiting
                    },
                    cert_sha256: identity.map(|i| i.sha256.clone()),
                    not_after: identity.map(|i| i.not_after),
                    updated_unix: current.as_ref().map(|c| c.updated_unix),
                }
            })
            .collect()
    }
}

fn check_name(name: &str) -> Result<(), String> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err("a secret name must be 1 to 128 characters of [A-Za-z0-9._-]".into())
    }
}

fn entry<'a>(entries: &'a mut BTreeMap<String, Entry>, name: &str) -> &'a mut Entry {
    entries.entry(name.to_string()).or_insert_with(|| Entry {
        slot: Arc::new(SecretSlot {
            name: name.to_string(),
            current: ArcSwapOption::empty(),
        }),
        requested: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOT_BEFORE: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z
    const NOT_AFTER: i64 = 1_924_992_000; // 2031-01-01T00:00:00Z
    const NOW: i64 = NOT_BEFORE + 86_400;

    struct Pair {
        cert: String,
        key: String,
        sha256: String,
    }

    fn pair() -> Pair {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec!["edge.test".to_string()]).unwrap();
        p.not_before = rcgen::date_time_ymd(2030, 1, 1);
        p.not_after = rcgen::date_time_ymd(2031, 1, 1);
        let cert = p.self_signed(&key).unwrap();
        Pair {
            cert: cert.pem(),
            key: key.serialize_pem(),
            sha256: sha256_hex(cert.der()),
        }
    }

    fn ca() -> String {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        p.self_signed(&key).unwrap().pem()
    }

    fn secret(name: &str, chain: &str, key: &str, ca: &str) -> VdsSecret {
        VdsSecret::new(name.into(), chain.into(), key.into(), ca.into())
    }

    fn store(names: &[&str]) -> SecretStore {
        let s = SecretStore::new();
        s.set_requested(names.iter().copied()).unwrap();
        s
    }

    fn sha(store: &SecretStore, name: &str) -> Option<String> {
        let active = store.slot(name).unwrap().load()?;
        active.identity.as_ref().map(|i| i.sha256.clone())
    }

    /// PEM の本文が `text` に出ていないこと（文字のままと、`Debug` のバイトの並びの両方）。
    fn assert_no_pem(text: &str, pem: &str) {
        let body: Vec<&str> = pem
            .lines()
            .filter(|l| !l.starts_with('-') && l.len() >= 12)
            .collect();
        assert!(!body.is_empty());
        for line in body {
            let part = &line[..12];
            assert!(!text.contains(part), "{part} in {text}");
            let bytes = format!("{:?}", part.as_bytes());
            assert!(!text.contains(bytes.trim_matches(['[', ']'])), "{text}");
        }
    }

    #[test]
    fn names_are_checked() {
        for ok in ["a", "edge", "Pay-client_1.v2", &"x".repeat(128)] {
            assert!(is_valid_name(ok), "{ok}");
        }
        for bad in ["", "a b", "a/b", "a\nb", "a\"b", "鍵", &"x".repeat(129)] {
            assert!(!is_valid_name(bad), "{bad}");
            assert!(SecretStore::new().slot(bad).is_err());
            assert!(SecretStore::new().set_requested([bad]).is_err());
            // 使えない名前は誤りの文に出さない
            let e = store(&["edge"])
                .apply_at(vec![secret(bad, "", "", "")], NOW)
                .unwrap_err();
            assert_eq!(
                e,
                "secret 1 of the response: a secret name must be 1 to 128 characters of [A-Za-z0-9._-]"
            );
        }
    }

    #[test]
    fn a_valid_pair_and_ca_become_active() {
        let p = pair();
        let st = store(&["edge", "ca"]);
        assert_eq!(st.waiting(), ["ca", "edge"]);
        // 鎖は葉 + 中間、CA は 2 つの束
        let chain = format!("{}{}", p.cert, ca());
        let bundle = format!("{}{}", ca(), ca());
        let a = st
            .apply_at(
                vec![
                    secret("edge", &chain, &p.key, ""),
                    secret("ca", "", "", &bundle),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(a.updated, ["edge", "ca"]);
        assert!(a.not_yet_valid.is_empty() && a.unrequested.is_empty());
        assert!(st.waiting().is_empty());

        let edge = st.slot("edge").unwrap().load().unwrap();
        assert_eq!(edge.certified_key().unwrap().cert.len(), 2);
        assert!(edge.roots().is_none());
        let ca = st.slot("ca").unwrap().load().unwrap();
        assert!(ca.certified_key().is_none());
        assert_eq!(ca.roots().unwrap().len(), 2);
    }

    #[test]
    fn a_key_of_another_certificate_is_rejected() {
        let (p, q) = (pair(), pair());
        let st = store(&["edge"]);
        let e = st
            .apply_at(vec![secret("edge", &p.cert, &q.key, "")], NOW)
            .unwrap_err();
        assert_eq!(
            e,
            "secret \"edge\": the private key does not match the certificate"
        );
        assert_eq!(st.waiting(), ["edge"]);
    }

    #[test]
    fn malformed_secrets_are_rejected_without_their_bytes() {
        let p = pair();
        let ca = ca();
        // 本文の途中に base64 でない文字を入れる
        let broken = |pem: &str| pem.replacen("\nMI", "\n!!MI", 1);
        assert_ne!(broken(&p.key), p.key);
        let no_end = |pem: &str| pem[..pem.find("-----END").unwrap()].to_string();
        let junk_cert = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let junk_key = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        let base64 = "a PEM section is not valid base64";
        let end = "a PEM section has no END line";
        let cases: Vec<(String, String, String, String)> = vec![
            (
                broken(&p.cert),
                p.key.clone(),
                String::new(),
                format!("certificate chain: {base64}"),
            ),
            (
                no_end(&p.cert),
                p.key.clone(),
                String::new(),
                format!("certificate chain: {end}"),
            ),
            (
                "text".into(),
                p.key.clone(),
                String::new(),
                "certificate chain: no PEM certificate".into(),
            ),
            (
                junk_cert.into(),
                p.key.clone(),
                String::new(),
                "certificate chain: certificate 1 is malformed".into(),
            ),
            (
                format!("{}{junk_cert}", p.cert),
                p.key.clone(),
                String::new(),
                "certificate chain: certificate 2 is malformed".into(),
            ),
            (
                p.cert.clone(),
                broken(&p.key),
                String::new(),
                format!("private key: {base64}"),
            ),
            (
                p.cert.clone(),
                no_end(&p.key),
                String::new(),
                format!("private key: {end}"),
            ),
            (
                p.cert.clone(),
                p.cert.clone(),
                String::new(),
                "private key: no PEM items of the expected kind".into(),
            ),
            (
                p.cert.clone(),
                junk_key.into(),
                String::new(),
                "private key: malformed or of an unsupported type".into(),
            ),
            (
                String::new(),
                String::new(),
                broken(&ca),
                format!("trusted CA: {base64}"),
            ),
            (
                String::new(),
                String::new(),
                "text".into(),
                "trusted CA: no PEM certificate".into(),
            ),
            (
                String::new(),
                String::new(),
                format!("{ca}{junk_cert}"),
                "trusted CA: certificate 2 cannot be used as a trust anchor".into(),
            ),
            // 組と一緒の CA の誤りも、組ごと拒否する
            (
                p.cert.clone(),
                p.key.clone(),
                "text".into(),
                "trusted CA: no PEM certificate".into(),
            ),
            (
                p.cert.clone(),
                String::new(),
                String::new(),
                "a certificate chain without a private key".into(),
            ),
            (
                String::new(),
                p.key.clone(),
                String::new(),
                "a private key without a certificate chain".into(),
            ),
            (
                String::new(),
                String::new(),
                String::new(),
                "neither a certificate nor a trusted CA".into(),
            ),
        ];
        for (chain, key, ca_pem, want) in cases {
            let st = store(&["edge"]);
            let e = st
                .apply_at(vec![secret("edge", &chain, &key, &ca_pem)], NOW)
                .unwrap_err();
            assert_eq!(e, format!("secret \"edge\": {want}"));
            for pem in [&p.cert, &p.key, &ca] {
                assert_no_pem(&e, pem);
            }
            assert_eq!(st.waiting(), ["edge"]);
        }
    }

    #[test]
    fn expiry_is_checked_and_a_future_certificate_is_accepted() {
        let p = pair();
        let st = store(&["edge"]);
        let apply = |now| st.apply_at(vec![secret("edge", &p.cert, &p.key, "")], now);
        assert_eq!(
            apply(NOT_AFTER + 1).unwrap_err(),
            "secret \"edge\": the certificate has expired"
        );
        assert_eq!(st.waiting(), ["edge"]);
        // 境界の時刻そのものは有効期間の中
        for now in [NOT_BEFORE, NOT_AFTER] {
            assert!(apply(now).unwrap().not_yet_valid.is_empty());
        }
        let a = apply(NOT_BEFORE - 1).unwrap();
        assert_eq!(a.updated, ["edge"]);
        assert_eq!(a.not_yet_valid, ["edge"]);
    }

    #[test]
    fn one_bad_secret_leaves_every_slot_unchanged() {
        let (old, new) = ([pair(), pair(), pair()], [pair(), pair(), pair()]);
        let names = ["a", "b", "c"];
        let st = store(&names);
        let all = |ps: &[Pair; 3], bad: Option<usize>| -> Vec<VdsSecret> {
            (0..3)
                .map(|i| {
                    // 誤りの 1 件は、隣の鍵（組が合わない）
                    let k = if bad == Some(i) { (i + 1) % 3 } else { i };
                    secret(names[i], &ps[i].cert, &ps[k].key, "")
                })
                .collect()
        };
        st.apply_at(all(&old, None), NOW).unwrap();
        let shas = || names.map(|n| sha(&st, n).unwrap());
        let want = |ps: &[Pair; 3]| [0, 1, 2].map(|i| ps[i].sha256.clone());
        for (bad, name) in names.iter().enumerate() {
            let e = st.apply_at(all(&new, Some(bad)), NOW).unwrap_err();
            assert!(e.starts_with(&format!("secret \"{name}\":")), "{e}");
            assert_eq!(shas(), want(&old));
        }
        st.apply_at(all(&new, None), NOW).unwrap();
        assert_eq!(shas(), want(&new));
        // 同じ名前が 2 つある応答も、何も変えない
        let twice = vec![
            secret("a", &old[0].cert, &old[0].key, ""),
            secret("a", &old[1].cert, &old[1].key, ""),
        ];
        assert_eq!(
            st.apply_at(twice, NOW).unwrap_err(),
            "secret \"a\": more than one with this name"
        );
        assert_eq!(shas(), want(&new));
    }

    #[test]
    fn a_reader_sees_the_whole_old_or_the_whole_new_secret() {
        let ps = [(pair(), ca()), (pair(), format!("{}{}", ca(), ca()))];
        let st = store(&["edge"]);
        let put = |i: usize| {
            let (p, ca) = &ps[i % 2];
            st.apply_at(vec![secret("edge", &p.cert, &p.key, ca)], NOW)
                .unwrap();
        };
        put(0);
        let slot = st.slot("edge").unwrap();
        // 差し替えの前に読んだ値は、差し替えの後も変わらない
        let before = slot.load().unwrap();
        put(1);
        assert_eq!(before.identity.as_ref().unwrap().sha256, ps[0].0.sha256);
        let after = slot.load().unwrap();
        assert_eq!(after.identity.as_ref().unwrap().sha256, ps[1].0.sha256);

        std::thread::scope(|s| {
            let writer = s.spawn(|| (0..100).for_each(put));
            while !writer.is_finished() {
                let v = slot.load().expect("a slot never goes back to empty");
                let i = v.identity.as_ref().unwrap();
                assert_eq!(sha256_hex(&i.key.cert[0]), i.sha256);
                let n = usize::from(i.sha256 == ps[1].0.sha256);
                assert_eq!(i.sha256, ps[n].0.sha256);
                assert_eq!(v.roots().unwrap().len(), n + 1);
            }
        });
    }

    #[test]
    fn unrequested_secrets_are_discarded() {
        let (p, q) = (pair(), pair());
        let st = store(&["edge"]);
        // 頼んでいない名前の中身は見ない（壊れていても、ほかの秘密を止めない）
        let a = st
            .apply_at(
                vec![
                    secret("other", "x", "y", ""),
                    secret("edge", &p.cert, &p.key, ""),
                ],
                NOW,
            )
            .unwrap();
        assert_eq!(a.updated, ["edge"]);
        assert_eq!(a.unrequested, ["other"]);
        // 引いただけで頼んでいない名前にも入れない
        let other = st.slot("other").unwrap();
        st.apply_at(vec![secret("other", &q.cert, &q.key, "")], NOW)
            .unwrap();
        assert!(other.load().is_none());
        // 応答に無い名前は、前のものを使い続ける
        st.apply_at(Vec::new(), NOW).unwrap();
        assert_eq!(sha(&st, "edge"), Some(p.sha256));
    }

    #[test]
    fn a_slot_lives_while_someone_holds_it() {
        let (p, q) = (pair(), pair());
        let st = store(&["edge"]);
        st.apply_at(vec![secret("edge", &p.cert, &p.key, "")], NOW)
            .unwrap();
        let held = st.slot("edge").unwrap();
        // 参照が外れても、持っている側（前の設定）は値を使い続ける。状態・待ちには出ない
        st.set_requested(["pay"]).unwrap();
        assert!(held.load().is_some());
        assert_eq!(st.waiting(), ["pay"]);
        assert_eq!(st.status().len(), 1);
        // もう一度参照しても同じスロットで、差し替えが届く
        st.set_requested(["edge"]).unwrap();
        assert!(Arc::ptr_eq(&held, &st.slot("edge").unwrap()));
        st.apply_at(vec![secret("edge", &q.cert, &q.key, "")], NOW)
            .unwrap();
        assert_eq!(
            held.load().unwrap().identity.as_ref().unwrap().sha256,
            q.sha256
        );
        // 誰も持たず、参照もされなくなったら捨てる（鍵を残さない）
        let weak = Arc::downgrade(&held);
        drop(held);
        assert!(weak.upgrade().is_some());
        st.set_requested([]).unwrap();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn debug_and_status_show_no_secret_bytes() {
        let p = pair();
        let ca = ca();
        let st = store(&["edge", "later"]);
        let s = secret("edge", &p.cert, &p.key, &ca);
        let shown = format!("{s:?} {s:#?} {:?}", s.private_key);
        assert!(shown.contains("edge"), "{shown}");
        assert!(shown.contains(&format!("private_key_len: {}", p.key.len())));
        let applied = st.apply_at(vec![s], NOW).unwrap();
        let slot = st.slot("edge").unwrap();
        let status = st.status();
        let json = serde_json::to_string(&status).unwrap();
        let shown = format!("{shown} {applied:?} {slot:?} {slot:#?} {status:?} {json}");
        for pem in [&p.cert, &p.key, &ca] {
            assert_no_pem(&shown, pem);
        }
        assert_eq!(
            json,
            format!(
                "[{{\"name\":\"edge\",\"state\":\"active\",\"cert_sha256\":\"{}\",\"not_after\":{NOT_AFTER},\"updated_unix\":{NOW}}},\
                 {{\"name\":\"later\",\"state\":\"waiting\",\"cert_sha256\":null,\"not_after\":null,\"updated_unix\":null}}]",
                p.sha256
            )
        );
    }

    /// 解放した後のメモリは読めないので、借りたバッファを包んで破棄し、持ち主の側から見る。
    #[test]
    fn dropping_wipes_the_buffer() {
        let mut buf = *b"-----BEGIN PRIVATE KEY-----";
        drop(WipeOnDrop(&mut buf[..]));
        assert_eq!(buf, [0u8; 27]);
        // 秘密の鍵は、この型で持つ
        let s = secret("edge", "", "key", "");
        let _: &WipeOnDrop<Vec<u8>> = &s.private_key;
    }
}
