//! VDS で配る秘密（証明書の鎖・秘密鍵・CA）の置き場（F-390。SDS 相当）。
//!
//! 流れ: 制御プレーンから受けた秘密（[`VdsSecret`]）を全部組み立てて検査し、**全部通ってから** 名前ごとのスロット
//! （[`SecretSlot`]）へ入れる。1 つでも誤りなら 1 つも変えない（誤りの文は NACK として制御プレーンへ返る）。
//!
//! 秘密の扱いの約束（変えるときはここを守る）:
//!
//! - 鍵はメモリだけに置く。受けた PEM は 3 つの欄とも [`WipeOnDrop`] が持ち、破棄でゼロにする（証明書の欄に鍵が
//!   混ざって届いても残さない）。写しを増やさない（`Clone` を付けない）。
//! - 参照が外れ、最後の持ち主が離れた秘密は、その時点で捨てる（表は `Weak` で持つ）。
//! - `Debug` は手で書き、名前・長さ・指紋だけを出す（derive しない）。
//! - 誤りの文は「秘密の名前 + 種類」。PEM・DER のバイトも、ライブラリの誤りの文もそのまま入れない。
//!
//! スロットを読むのは TLS のハンドシェイク（後の単位のリゾルバ・検証器）だけで、要求の経路は読まない。読み取り
//! （[`SecretSlot::certified_key`]・[`SecretSlot::current`]）は錠も確保も無く、[`ActiveSecret`] の参照数にも書かない。
//! スロットの表（`Mutex`）に触るのは、設定を組み立てる側と VDS のスレッドだけ。
//!
//! 形は `mesh::identity` と同じだが、feature（`mesh` と `vds`）も名前の空間（SDS の秘密の名前）も違うので分けて持つ。

#[cfg(not(any(target_os = "openbsd", target_os = "netbsd")))]
use aws_lc_rs::digest;
#[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
use ring::digest;

use crate::tls_reload::pem_error_text;
use crate::x509_san::{parse_not_after, parse_not_before};
use arc_swap::{ArcSwapOption, Guard};
use rustls::pki_types::pem::{PemObject, SectionKind};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::{InconsistentKeys, RootCertStore};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// 秘密の名前の長さの上限（バイト）。
pub const MAX_NAME_LEN: usize = 128;

/// ログ・誤りの文に出す名前の長さの上限（バイト。超えた分は `...`）。
const MAX_SHOWN_BYTES: usize = 64;

/// 頼んでいない秘密の警告に並べる名前の数の上限。
const MAX_SHOWN_NAMES: usize = 3;

/// 秘密の名前に使える形か（`[A-Za-z0-9._-]` の 1〜128 バイトで、先頭が `.` でない）。
///
/// 名前はログ・状態・メトリクスのラベルに出て、参照の制御プレーンではファイル名にもなる（`.`・`..` を通さない）。
pub fn is_valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 制御プレーンが送った文字列を、1 行・64 バイトまでにして出す。
fn shown(s: &str) -> String {
    let mut out = String::with_capacity(MAX_SHOWN_BYTES + 3);
    for c in s.chars() {
        let escaped = c.escape_debug();
        if out.len() + escaped.clone().map(char::len_utf8).sum::<usize>() > MAX_SHOWN_BYTES {
            out.push_str("...");
            break;
        }
        out.extend(escaped);
    }
    out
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
    certificate_chain: WipeOnDrop<Vec<u8>>,
    private_key: WipeOnDrop<Vec<u8>>,
    trusted_ca: WipeOnDrop<Vec<u8>>,
}

impl VdsSecret {
    /// 受けたバイト列をそのまま引き取る（写さない）。検査は [`SecretStore::apply`] がする。
    ///
    /// ゼロにするのは `Vec` の長さの中だけ（余りの容量は触らない）。大きさの上限は転送の側が見る。
    pub fn new(
        name: String,
        certificate_chain: Vec<u8>,
        private_key: Vec<u8>,
        trusted_ca: Vec<u8>,
    ) -> Self {
        Self {
            name,
            certificate_chain: WipeOnDrop(certificate_chain),
            private_key: WipeOnDrop(private_key),
            trusted_ca: WipeOnDrop(trusted_ca),
        }
    }
}

impl fmt::Debug for VdsSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VdsSecret")
            .field("name", &format_args!("\"{}\"", shown(&self.name)))
            .field("certificate_chain_len", &self.certificate_chain.0.len())
            .field("private_key_len", &self.private_key.0.len())
            .field("trusted_ca_len", &self.trusted_ca.0.len())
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
    /// 証明書の鎖と CA の束の印（[`content_hash`]。鍵は含まない）
    content: [u8; 32],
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

    /// PEM を組み立てて検査する。`current`（今の値）と中身が同じなら `None`。誤りの文は名前を含まない（呼び出し側が
    /// 足す）。
    ///
    /// 同じ中身は期限を見ない: 制御プレーンは毎回全部の秘密を送るので、期限の切れた 1 件の再送で、ほかの秘密の更新まで
    /// 断らない。鍵と証明書の組の照合は、同じ中身でも毎回する。
    fn build(
        secret: &VdsSecret,
        current: Option<&ActiveSecret>,
        now: i64,
    ) -> Result<Option<Self>, String> {
        let chain_pem = &secret.certificate_chain.0;
        let key_pem = &secret.private_key.0;
        let identity = match (chain_pem.is_empty(), key_pem.is_empty()) {
            (false, false) => Some(Identity::build(chain_pem, key_pem)?),
            (false, true) => return Err("a certificate chain without a private key".into()),
            (true, false) => return Err("a private key without a certificate chain".into()),
            (true, true) => None,
        };
        let ca = if secret.trusted_ca.0.is_empty() {
            Vec::new()
        } else {
            read_certs("trusted CA", &secret.trusted_ca.0)?
        };
        if identity.is_none() && ca.is_empty() {
            return Err("neither a certificate nor a trusted CA".into());
        }
        let chain = identity.as_ref().map_or(&[][..], |i| i.key.cert.as_slice());
        let content = content_hash(chain, &ca);
        if current.is_some_and(|c| c.content == content) {
            return Ok(None);
        }
        // notAfter の時刻そのものは有効（RFC 5280 の 4.1.2.5）
        if identity.as_ref().is_some_and(|i| now > i.not_after) {
            return Err("the certificate has expired".into());
        }
        let roots = if ca.is_empty() {
            None
        } else {
            Some(Arc::new(build_roots(ca)?))
        };
        Ok(Some(Self {
            identity,
            roots,
            content,
            updated_unix: now,
        }))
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

/// PEM の証明書を全部読む。1 つも無ければ誤り。証明書でない節（鍵など）が混ざっていれば、復号したものを消して断る。
///
/// 解析器の知らない節（`TRUSTED CERTIFICATE`・`ENCRYPTED PRIVATE KEY` など）は、解析器が黙って飛ばすので見えない。
fn read_certs(what: &str, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut certs = Vec::new();
    for section in <(SectionKind, Vec<u8>)>::pem_slice_iter(pem) {
        let (kind, mut der) = section.map_err(|e| format!("{what}: {}", pem_error_text(&e)))?;
        if kind != SectionKind::Certificate {
            return Err(format!("{what}: {}", refuse_section(kind, &mut der)));
        }
        certs.push(CertificateDer::from(der));
    }
    if certs.is_empty() {
        return Err(format!("{what}: no PEM certificate"));
    }
    Ok(certs)
}

/// 証明書の欄に混ざった節の中身をゼロにし、断る理由を返す。
fn refuse_section(kind: SectionKind, der: &mut [u8]) -> &'static str {
    crate::system::secure_zero(der);
    match kind {
        SectionKind::PrivateKey | SectionKind::RsaPrivateKey | SectionKind::EcPrivateKey => {
            "contains a private key"
        }
        _ => "contains a PEM section that is not a certificate",
    }
}

/// 証明書の鎖と CA の束の SHA-256（個数と長さを挟むので、区切りの違う並びは別の値になる）。
fn content_hash(chain: &[CertificateDer<'_>], ca: &[CertificateDer<'_>]) -> [u8; 32] {
    let mut ctx = digest::Context::new(&digest::SHA256);
    for certs in [chain, ca] {
        ctx.update(&(certs.len() as u64).to_be_bytes());
        for c in certs {
            ctx.update(&(c.len() as u64).to_be_bytes());
            ctx.update(c);
        }
    }
    let mut out = [0; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

impl Identity {
    /// 組の一致まで確かめる（期限は呼び手が見る）。
    fn build(chain_pem: &[u8], key_pem: &[u8]) -> Result<Self, String> {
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
fn build_roots(ca: Vec<CertificateDer<'static>>) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for (i, c) in ca.into_iter().enumerate() {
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

    /// 今の秘密（まだ届いていなければ `None`）。ハンドシェイクの経路の読み口: [`ActiveSecret`] の参照数に書かない
    /// （全ワーカーが共有する行への書き込みを、接続ごとに足さない）。CA の検証は、この中の [`ActiveSecret::roots`] を
    /// 借りて使う。`.await` をまたいで持たない。
    #[inline]
    pub fn current(&self) -> Guard<Option<Arc<ActiveSecret>>> {
        self.current.load()
    }

    /// 今の証明書と鍵の組。複製するのは、rustls のリゾルバが返す内側の `Arc` だけ。
    #[inline]
    pub fn certified_key(&self) -> Option<Arc<CertifiedKey>> {
        let current = self.current();
        (*current).as_ref()?.certified_key().cloned()
    }

    /// 今の秘密を持ち出す（管理 API・試験用）。参照数に 2 回書くので、ハンドシェイクの経路では使わない。
    pub fn load_full(&self) -> Option<Arc<ActiveSecret>> {
        self.current.load_full()
    }
}

impl fmt::Debug for SecretSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSlot")
            .field("name", &self.name)
            .field("current", &self.load_full())
            .finish()
    }
}

/// 表の 1 件。値の持ち主は、参照する設定（`slot`）と、頼んでいる間の表（`requested`）。どちらも離れた時点で、スロットごと
/// 捨てる（次の [`SecretStore::set_requested`] を待たない）。
struct Entry {
    slot: Weak<SecretSlot>,
    /// 今の設定が参照している（制御プレーンへ頼む）名前なら `Some`
    requested: Option<Arc<SecretSlot>>,
}

/// [`SecretStore::apply`] の結果（名前だけ）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// 差し替えた秘密
    pub updated: Vec<String>,
    /// 今の値と中身が同じなので、差し替えなかった秘密
    pub unchanged: Vec<String>,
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
        Ok(slot_in(&mut self.entries(), name))
    }

    /// 今の設定が参照する名前の全部を置き換える。以後 [`SecretStore::apply`] はこの名前だけを受ける。設定の入れ替えが
    /// 成功した後に呼ぶ。
    ///
    /// 外れた名前の値は、前の設定がまだ持っていれば残り（前の設定で処理中の接続を失敗させない）、最後の持ち主が離れた
    /// 時点で鍵ごと捨てる。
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
            let slot = slot_in(&mut entries, n);
            if let Some(e) = entries.get_mut(*n) {
                e.requested = Some(slot);
            }
        }
        entries.retain(|n, e| {
            if !names.contains(n.as_str()) {
                e.requested = None;
            }
            e.slot.strong_count() > 0
        });
        Ok(())
    }

    /// 参照しているのに、まだ届いていない名前（空なら全部そろった。起動の待ちに使う）。
    pub fn waiting(&self) -> Vec<String> {
        self.entries()
            .values()
            .filter_map(|e| e.requested.as_ref())
            .filter(|slot| slot.current().is_none())
            .map(|slot| slot.name.clone())
            .collect()
    }

    /// 受けた秘密を全部検査し、**全部通ったら** スロットへ入れる。1 つでも誤りなら何も変えずに誤りを返す。
    ///
    /// 頼んでいない名前は、中身を見ずに捨てて警告する。今の値と中身が同じ秘密は、期限を見ず、差し替えもしない（更新の
    /// 時刻も進めない）。応答に無い名前は、前に受け入れたものを使い続ける。
    ///
    /// 1 本のスレッドから呼ぶ（並べると、遅れて終わった古い応答が新しい値を上書きする）。
    pub fn apply(&self, secrets: Vec<VdsSecret>) -> Result<Applied, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.apply_at(secrets, now)
    }

    fn apply_at(&self, secrets: Vec<VdsSecret>, now: i64) -> Result<Applied, String> {
        let mut seen = HashSet::with_capacity(secrets.len());
        for (i, s) in secrets.iter().enumerate() {
            // 使えない名前は文に入れない（どんなバイトの並びか分からない）
            check_name(&s.name).map_err(|e| format!("secret {} of the response: {e}", i + 1))?;
            if !seen.insert(s.name.as_str()) {
                return Err(format!(
                    "secret \"{}\": more than one with this name",
                    shown(&s.name)
                ));
            }
        }
        drop(seen);

        // 組み立て（鍵の計算を含む）は表の錠の外でする。スロットを持っておくので、その間に参照が外れても入れ物は変わらない
        let requested: BTreeMap<String, Arc<SecretSlot>> = self
            .entries()
            .iter()
            .filter_map(|(n, e)| Some((n.clone(), Arc::clone(e.requested.as_ref()?))))
            .collect();
        let mut applied = Applied::default();
        let mut built = Vec::with_capacity(secrets.len());
        for s in secrets {
            if let Some(slot) = requested.get(&s.name) {
                let active = ActiveSecret::build(&s, (*slot.current()).as_deref(), now)
                    .map_err(|e| format!("secret \"{}\": {e}", shown(&s.name)))?;
                match active {
                    Some(active) => built.push((Arc::clone(slot), Arc::new(active))),
                    None => applied.unchanged.push(s.name.clone()),
                }
            } else {
                applied.unrequested.push(s.name.clone());
            }
            // `s` はここで破棄され、受けた PEM がゼロになる（誤りで抜けるときは、残りの全部も）
        }

        // ここから先は失敗しない
        let entries = self.entries();
        for (slot, active) in built {
            let name = slot.name.clone();
            // 組み立ての間に参照が外れた名前には入れない
            if entries.get(&name).is_none_or(|e| e.requested.is_none()) {
                applied.unrequested.push(name);
                continue;
            }
            if active.identity.as_ref().is_some_and(|i| i.not_before > now) {
                applied.not_yet_valid.push(name.clone());
            }
            slot.current.store(Some(active));
            applied.updated.push(name);
        }
        drop(entries);

        for name in &applied.not_yet_valid {
            ftlog::warn!(
                "[VDS] secret \"{}\": the certificate is not valid yet (check the clocks); using it",
                shown(name)
            );
        }
        if let Some(text) = unrequested_text(&applied.unrequested) {
            ftlog::warn!("[VDS] {}", text);
        }
        Ok(applied)
    }

    /// 参照している名前ごとの状態（名前の順）。
    pub fn status(&self) -> Vec<SecretStatus> {
        self.entries()
            .values()
            .filter_map(|e| e.requested.as_ref())
            .map(|slot| {
                let current = slot.current();
                let current = (*current).as_deref();
                let identity = current.and_then(|c| c.identity.as_ref());
                SecretStatus {
                    name: slot.name.clone(),
                    state: if current.is_some() {
                        SecretState::Active
                    } else {
                        SecretState::Waiting
                    },
                    cert_sha256: identity.map(|i| i.sha256.clone()),
                    not_after: identity.map(|i| i.not_after),
                    updated_unix: current.map(|c| c.updated_unix),
                }
            })
            .collect()
    }
}

fn check_name(name: &str) -> Result<(), String> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err("a secret name must be 1 to 128 characters of [A-Za-z0-9._-] and must not start with a dot".into())
    }
}

/// 生きているスロットを返す。無ければ空で作り、持ち主のいなくなった名前を表から除く。
fn slot_in(entries: &mut BTreeMap<String, Entry>, name: &str) -> Arc<SecretSlot> {
    if let Some(slot) = entries.get(name).and_then(|e| e.slot.upgrade()) {
        return slot;
    }
    entries.retain(|_, e| e.slot.strong_count() > 0);
    let slot = Arc::new(SecretSlot {
        name: name.to_string(),
        current: ArcSwapOption::empty(),
    });
    entries.insert(
        name.to_string(),
        Entry {
            slot: Arc::downgrade(&slot),
            requested: None,
        },
    );
    slot
}

/// 頼んでいない秘密の警告（1 応答につき 1 行。件数と、先頭のいくつかの名前）。
fn unrequested_text(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut list: Vec<String> = names
        .iter()
        .take(MAX_SHOWN_NAMES)
        .map(|n| format!("\"{}\"", shown(n)))
        .collect();
    if names.len() > MAX_SHOWN_NAMES {
        list.push("...".into());
    }
    Some(format!(
        "discarded {} secret(s) that were not requested: {}",
        names.len(),
        list.join(", ")
    ))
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
        pair_until(2031)
    }

    /// 2030-01-01 から `year`-01-01 まで有効な自己署名の証明書と鍵。
    fn pair_until(year: i32) -> Pair {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec!["edge.test".to_string()]).unwrap();
        p.not_before = rcgen::date_time_ymd(2030, 1, 1);
        p.not_after = rcgen::date_time_ymd(year, 1, 1);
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
        let active = store.slot(name).unwrap().load_full()?;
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
        for ok in ["a", "edge", "Pay-client_1.v2", "-", &"x".repeat(128)] {
            assert!(is_valid_name(ok), "{ok}");
        }
        let long = "x".repeat(129);
        for bad in [
            "", ".", "..", ".a", "a b", "a/b", "a\nb", "a\"b", "鍵", &long,
        ] {
            assert!(!is_valid_name(bad), "{bad}");
            assert!(SecretStore::new().slot(bad).is_err());
            assert!(SecretStore::new().set_requested([bad]).is_err());
            // 使えない名前は誤りの文に出さない
            let e = store(&["edge"])
                .apply_at(vec![secret(bad, "", "", "")], NOW)
                .unwrap_err();
            assert_eq!(
                e,
                "secret 1 of the response: a secret name must be 1 to 128 characters of [A-Za-z0-9._-] and must not start with a dot"
            );
        }
    }

    /// 名前をログ・誤りの文に出すときは 64 バイトまで・1 行。頼んでいない秘密の警告は 1 応答に 1 行。
    #[test]
    fn names_are_shortened_in_messages() {
        assert_eq!(shown(&"x".repeat(64)), "x".repeat(64));
        assert_eq!(shown(&"x".repeat(65)), format!("{}...", "x".repeat(64)));
        assert_eq!(shown("a\r\nb\u{1b}\"\u{2028}"), r#"a\r\nb\u{1b}\"\u{2028}"#);
        assert_eq!(shown(&"鍵".repeat(30)), format!("{}...", "鍵".repeat(21)));

        let long = "x".repeat(128);
        let e = store(&[&long])
            .apply_at(vec![secret(&long, "", "", "")], NOW)
            .unwrap_err();
        assert!(
            e.starts_with(&format!("secret \"{}...\": ", "x".repeat(64))),
            "{e}"
        );
        assert!(format!("{:?}", secret(&long, "", "", "")).len() < 200);

        let names = |n: usize| -> Vec<String> { (0..n).map(|i| format!("n{i}")).collect() };
        assert_eq!(unrequested_text(&[]), None);
        assert_eq!(
            unrequested_text(&names(3)).unwrap(),
            r#"discarded 3 secret(s) that were not requested: "n0", "n1", "n2""#
        );
        assert_eq!(
            unrequested_text(&names(500)).unwrap(),
            r#"discarded 500 secret(s) that were not requested: "n0", "n1", "n2", ..."#
        );
        let many: Vec<String> = std::iter::repeat_n(long, 9).collect();
        let t = unrequested_text(&many).unwrap();
        assert!(t.len() < 300, "{t}");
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

        let edge = st.slot("edge").unwrap().load_full().unwrap();
        assert_eq!(edge.certified_key().unwrap().cert.len(), 2);
        assert!(edge.roots().is_none());
        let ca = st.slot("ca").unwrap().load_full().unwrap();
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
        // 値は同じ（`\x4b` は `K`）。ソースの字面を秘密鍵の形にしない（秘密の検査が試験の作り物を拾うため）
        let junk_key = "-----BEGIN PRIVATE \x4bEY-----\nAAAA\n-----END PRIVATE \x4bEY-----\n";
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
        let apply = |now| {
            let st = store(&["edge"]);
            let r = st.apply_at(vec![secret("edge", &p.cert, &p.key, "")], now);
            assert_eq!(st.waiting().is_empty(), r.is_ok());
            r
        };
        assert_eq!(
            apply(NOT_AFTER + 1).unwrap_err(),
            "secret \"edge\": the certificate has expired"
        );
        // 境界の時刻そのものは有効期間の中
        for now in [NOT_BEFORE, NOT_AFTER] {
            assert!(apply(now).unwrap().not_yet_valid.is_empty());
        }
        let a = apply(NOT_BEFORE - 1).unwrap();
        assert_eq!(a.updated, ["edge"]);
        assert_eq!(a.not_yet_valid, ["edge"]);
    }

    /// 制御プレーンは毎回全部の秘密を送る。配布済みの 1 件の期限が切れても、ほかの秘密の更新を止めない。
    #[test]
    fn resending_the_same_content_changes_nothing_even_after_expiry() {
        let (edge, pay, ca) = (pair(), pair(), ca());
        let st = store(&["edge", "pay"]);
        st.apply_at(
            vec![
                secret("edge", &edge.cert, &edge.key, ""),
                secret("pay", &pay.cert, &pay.key, &ca),
            ],
            NOW,
        )
        .unwrap();
        let slot = st.slot("pay").unwrap();
        let before = slot.load_full().unwrap();

        let later = NOT_AFTER + 1;
        let new = pair_until(2032);
        let a = st
            .apply_at(
                vec![
                    secret("pay", &pay.cert, &pay.key, &ca),
                    secret("edge", &new.cert, &new.key, ""),
                ],
                later,
            )
            .unwrap();
        assert_eq!(a.updated, ["edge"]);
        assert_eq!(a.unchanged, ["pay"]);
        assert_eq!(sha(&st, "edge"), Some(new.sha256));
        assert!(Arc::ptr_eq(&before, &slot.load_full().unwrap()));
        let updated: Vec<_> = st.status().iter().map(|s| s.updated_unix).collect();
        assert_eq!(updated, [Some(later), Some(NOW)]);

        // 同じ鎖でも、組の合わない鍵は断る。どれか 1 つでも違えば新しい中身なので、期限を見る
        let expired = "the certificate has expired";
        let other = pair();
        let bundle = format!("{ca}{ca}");
        let longer = format!("{}{ca}", pay.cert);
        for (chain, key, ca, want) in [
            (
                &pay.cert,
                &other.key,
                &ca,
                "the private key does not match the certificate",
            ),
            (&other.cert, &other.key, &ca, expired),
            (&pay.cert, &pay.key, &bundle, expired),
            (&pay.cert, &pay.key, &String::new(), expired),
            (&longer, &pay.key, &ca, expired),
        ] {
            let e = st
                .apply_at(vec![secret("pay", chain, key, ca)], later)
                .unwrap_err();
            assert_eq!(e, format!("secret \"pay\": {want}"));
            assert!(Arc::ptr_eq(&before, &slot.load_full().unwrap()));
        }
        // 期限の中なら、CA だけの違いも差し替える
        let a = st
            .apply_at(vec![secret("pay", &pay.cert, &pay.key, &bundle)], NOW)
            .unwrap();
        assert_eq!(a.updated, ["pay"]);
        assert_eq!(slot.load_full().unwrap().roots().unwrap().len(), 2);
    }

    /// 証明書の欄・CA の欄に鍵が混ざっていたら断る（組そのものは正しくても）。
    #[test]
    fn a_private_key_in_a_certificate_field_is_refused() {
        let (p, ca) = (pair(), ca());
        let (with_key, ca_with_key) = (format!("{}{}", p.cert, p.key), format!("{}{ca}", p.key));
        for (chain, ca, want) in [
            (&with_key, "", "certificate chain: contains a private key"),
            (
                &p.cert,
                ca_with_key.as_str(),
                "trusted CA: contains a private key",
            ),
        ] {
            let e = store(&["edge"])
                .apply_at(vec![secret("edge", chain, &p.key, ca)], NOW)
                .unwrap_err();
            assert_eq!(e, format!("secret \"edge\": {want}"));
            assert_no_pem(&e, &p.key);
        }
        let csr = "-----BEGIN CERTIFICATE REQUEST-----\nAAAA\n-----END CERTIFICATE REQUEST-----\n";
        let e = store(&["edge"])
            .apply_at(vec![secret("edge", "", "", csr)], NOW)
            .unwrap_err();
        assert_eq!(
            e,
            "secret \"edge\": trusted CA: contains a PEM section that is not a certificate"
        );
    }

    /// 混ざっていた鍵の、復号した DER は消してから断る。
    #[test]
    fn a_refused_section_is_wiped() {
        let mut der = *b"key bytes";
        refuse_section(SectionKind::PrivateKey, &mut der);
        assert_eq!(der, [0u8; 9]);
    }

    /// ハンドシェイクの読み口は、`ActiveSecret` の参照数（全ワーカーが共有する行）に書かない。
    #[test]
    fn reading_for_a_handshake_does_not_count_a_reference() {
        let p = pair();
        let st = store(&["edge", "later"]);
        st.apply_at(vec![secret("edge", &p.cert, &p.key, "")], NOW)
            .unwrap();
        let slot = st.slot("edge").unwrap();
        let active = slot.load_full().unwrap();
        let count = Arc::strong_count(&active);
        let guard = slot.current();
        assert_eq!(Arc::strong_count(&active), count);
        drop(guard);
        let key = slot.certified_key().unwrap();
        assert!(Arc::ptr_eq(&key, active.certified_key().unwrap()));
        assert!(st.slot("later").unwrap().certified_key().is_none());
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
        let before = slot.load_full().unwrap();
        put(1);
        assert_eq!(before.identity.as_ref().unwrap().sha256, ps[0].0.sha256);
        let after = slot.load_full().unwrap();
        assert_eq!(after.identity.as_ref().unwrap().sha256, ps[1].0.sha256);

        std::thread::scope(|s| {
            let writer = s.spawn(|| (0..100).for_each(put));
            // 書く側が先に終わっても、最低 1 回は確かめる
            loop {
                let last = writer.is_finished();
                let v = slot.current();
                let v = (*v).as_ref().expect("a slot never goes back to empty");
                let i = v.identity.as_ref().unwrap();
                assert_eq!(sha256_hex(&i.key.cert[0]), i.sha256);
                let n = usize::from(i.sha256 == ps[1].0.sha256);
                assert_eq!(i.sha256, ps[n].0.sha256);
                assert_eq!(v.roots().unwrap().len(), n + 1);
                if last {
                    break;
                }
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
        assert!(other.load_full().is_none());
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
        assert!(held.certified_key().is_some());
        assert_eq!(st.waiting(), ["pay"]);
        assert_eq!(st.status().len(), 1);
        // もう一度参照しても同じスロットで、差し替えが届く
        st.set_requested(["edge"]).unwrap();
        assert!(Arc::ptr_eq(&held, &st.slot("edge").unwrap()));
        st.apply_at(vec![secret("edge", &q.cert, &q.key, "")], NOW)
            .unwrap();
        assert_eq!(sha(&st, "edge"), Some(q.sha256));

        // 頼んでいる間は、設定が持っていなくても残る
        let slot = Arc::downgrade(&held);
        let key = Arc::downgrade(&held.certified_key().unwrap().key);
        drop(held);
        assert!(slot.upgrade().is_some());
        // 参照が外れ、最後の持ち主が離れたら、次の `set_requested` を待たずに鍵ごと捨てる
        let held = st.slot("edge").unwrap();
        st.set_requested([]).unwrap();
        assert!(key.upgrade().is_some());
        drop(held);
        assert!(slot.upgrade().is_none());
        assert!(key.upgrade().is_none());
        // 同じ名前をまた頼むと、空から始まる
        st.set_requested(["edge"]).unwrap();
        assert_eq!(st.waiting(), ["edge"]);
        // 持ち主のいなくなった名前は、表にも残らない
        for i in 0..10 {
            st.slot(&format!("gone{i}")).unwrap();
        }
        assert!(st.entries().len() <= 2);
    }

    #[test]
    fn debug_and_status_show_no_secret_bytes() {
        let p = pair();
        let ca = ca();
        let st = store(&["edge", "later"]);
        let s = secret("edge", &p.cert, &p.key, &ca);
        let shown = format!("{s:?} {s:#?} {:?}", s.private_key);
        for pem in [&p.cert, &p.key, &ca] {
            assert_no_pem(&shown, pem);
        }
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
        // 値は同じ（`\x4b` は `K`）。ソースの字面を秘密鍵の形にしない（秘密の検査が試験の作り物を拾うため）
        let mut buf = *b"-----BEGIN PRIVATE \x4bEY-----";
        drop(WipeOnDrop(&mut buf[..]));
        assert_eq!(buf, [0u8; 27]);
        // 受けた 3 つの欄は、どれもこの型で持つ
        let s = secret("edge", "", "", "");
        let _: [&WipeOnDrop<Vec<u8>>; 3] = [&s.certificate_chain, &s.private_key, &s.trusted_ca];
    }
}
