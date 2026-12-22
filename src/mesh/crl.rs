//! 失効リストを、検査する証明書ごとに選ぶ検証器（F-379。失効リストのある信頼アンカーだけが使う）。
//!
//! rustls の検証器（`WebPkiClientVerifier`・`WebPkiServerVerifier`）は失効リストの並びを組み立ての時に固定し、
//! rustls-webpki はその並びから、発行者の名前と範囲だけで最初の 1 つを使う（`RevocationOptions::check` の `find`）。
//! 証明書ごとに Envoy（BoringSSL の `get_crl_score`・`crl_crldp_check`・`crl_akid_check`）と同じものを選ぶため、
//! ここでは rustls-webpki を直接呼び、検証のたびに、選んだ失効リストだけを渡す。連鎖・署名・期限・失効した番号の検査は
//! 今までどおり rustls-webpki が行う（ここは「どの失効リストを見せるか」だけを決める）。
//!
//! 守ること: 渡す並びには、発行者の名前ごとに高々 1 つの失効リストしか入れない。同じ発行者の名前の証明書が違う
//! 失効リストを選んだとき（または片方だけが選べないとき）に両方を渡すと、`find` がある証明書に別の証明書の失効リスト
//! （範囲の狭いもの）を当て、失効した証明書を通し得る。示された連鎖には、相手が何でも混ぜられる（[`CrlVerifier::verify`]）。

use super::identity::PROVIDER;
use crate::x509_san::{crldp_matches, parse_cert_crl_scope, parse_crl_scope, CertCrlScope};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, TrustAnchor, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertRevocationListError, CertificateError, DigitallySignedStruct, DistinguishedName,
    OtherError, RootCertStore, SignatureScheme,
};
use std::collections::HashMap;
use std::sync::Arc;
use webpki::{
    CertRevocationList, EndEntityCert, ExpirationPolicy, KeyUsage, OwnedCertRevocationList,
    RevocationCheckDepth, RevocationOptionsBuilder, UnknownStatusPolicy,
};

/// 失効リスト 1 つ（解析は適用の時に 1 回）と、選ぶための印。
struct List {
    crl: CertRevocationList<'static>,
    this_update: i64,
    next_update: i64,
    /// authorityKeyIdentifier の keyIdentifier（失効リストに署名した鍵の印）
    akid: Option<Box<[u8]>>,
    idp: Option<Idp>,
}

/// 失効リストの範囲（issuingDistributionPoint）。
struct Idp {
    full_name: Box<[u8]>,
    only_user: bool,
    only_ca: bool,
}

impl List {
    /// 範囲（RFC 5280 6.3.3 (b)。BoringSSL の `crl_crldp_check`）: issuingDistributionPoint が無ければ発行者の全部の
    /// 証明書。あれば、証明書の CRL 配布点のどれかと名前が合うときだけ（CRL 配布点の無い証明書は範囲の外）。
    fn covers(&self, cert: &CertCrlScope<'_>, is_ca: bool) -> bool {
        let Some(idp) = &self.idp else {
            return true;
        };
        let role_ok = if is_ca { !idp.only_user } else { !idp.only_ca };
        role_ok
            && cert
                .crldp
                .is_some_and(|dps| crldp_matches(dps, &idp.full_name))
    }

    /// 失効リストに署名した鍵が証明書の発行者の鍵か（BoringSSL の `crl_akid_check`）。どちらかに authority key id が
    /// 無ければ合うとみなす（違う鍵の失効リストなら、署名の確かめで断る）。
    fn same_key(&self, cert: &CertCrlScope<'_>) -> bool {
        match (&self.akid, cert.akid) {
            (Some(a), Some(b)) => **a == *b,
            _ => true,
        }
    }
}

/// 1 回の検証で持つ発行者の名前の数の上限（超えたら先に連鎖を作ってから選ぶ。rustls-webpki の中間の数の上限は 6）。
const MAX_ISSUERS: usize = 8;

/// 証明書ごとに選んだ失効リスト。発行者の名前ごとに 1 つ（選べなければ `None`）。確保しない。
struct Selection<'a> {
    by_issuer: [(&'a [u8], Option<&'a List>); MAX_ISSUERS],
    len: usize,
}

/// 示された証明書のままでは失効リストを 1 通りに決められない。
struct Ambiguous;

impl<'a> Selection<'a> {
    fn add(&mut self, issuer: &'a [u8], list: Option<&'a List>) -> Result<(), Ambiguous> {
        for (name, have) in &self.by_issuer[..self.len] {
            if *name == issuer {
                let same = match (have, list) {
                    (Some(a), Some(b)) => std::ptr::eq(*a, b),
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    return Ok(());
                }
                continue; // MUTANT: keep both lists of one issuer name
            }
        }
        let slot = self.by_issuer.get_mut(self.len).ok_or(Ambiguous)?;
        *slot = (issuer, list);
        self.len += 1;
        Ok(())
    }

    fn lists(&self) -> impl Iterator<Item = &'a CertRevocationList<'static>> + '_ {
        self.by_issuer[..self.len]
            .iter()
            .filter_map(|(_, l)| l.map(|l| &l.crl))
    }
}

/// 失効リスト付きの検証器。受け側（クライアント証明書。`Roots::client_verifier`）と送り側（サーバ証明書。
/// `Roots::crl_server_verifier`）が同じ値を分け合う。
pub struct CrlVerifier {
    store: Arc<RootCertStore>,
    /// 発行者の名前（DER の中身）ごとの失効リスト。thisUpdate の新しい順（同じなら渡された順）
    lists: HashMap<Box<[u8]>, Vec<List>>,
    /// 葉の証明書だけを検査する（`only_verify_leaf_cert_crl`）
    only_leaf: bool,
}

impl std::fmt::Debug for CrlVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrlVerifier")
            .field("anchors", &self.store.len())
            .field("crls", &self.lists.values().map(Vec::len).sum::<usize>())
            .field("only_leaf", &self.only_leaf)
            .finish()
    }
}

impl CrlVerifier {
    /// 失効リストを解析する（制御のスレッド。適用の時に 1 回）。rustls-webpki が扱わない失効リスト（版 1・差分・間接・
    /// 理由で分けたもの）と、選ぶための印を読めないものは誤り。
    pub fn new(
        store: Arc<RootCertStore>,
        crls: &[CertificateRevocationListDer<'static>],
        only_leaf: bool,
    ) -> Result<Self, String> {
        let mut lists: HashMap<Box<[u8]>, Vec<List>> = HashMap::new();
        for der in crls {
            let crl = OwnedCertRevocationList::from_der(der.as_ref())
                .map_err(|e| format!("provided CRL could not be parsed: {e:?}"))?;
            let s = parse_crl_scope(der.as_ref())
                .ok_or("provided CRL could not be parsed: malformed or unsupported extension")?;
            lists.entry(s.issuer.into()).or_default().push(List {
                crl: crl.into(),
                this_update: s.this_update,
                next_update: s.next_update,
                akid: s.akid.map(Into::into),
                idp: s.idp.map(|i| Idp {
                    full_name: i.full_name.into(),
                    only_user: i.only_user,
                    only_ca: i.only_ca,
                }),
            });
        }
        for l in lists.values_mut() {
            l.sort_by_key(|l| std::cmp::Reverse(l.this_update));
        }
        Ok(Self {
            store,
            lists,
            only_leaf,
        })
    }

    /// 証明書 1 枚の失効リストを選ぶ（RFC 5280 6.3.3・BoringSSL の `get_crl_sk`）: 発行者の名前・範囲・鍵の合うもののうち、
    /// 今有効な（thisUpdate ≤ 今 < nextUpdate）最も新しいもの。有効なものが無ければ期限切れの最も新しいもの（rustls-webpki
    /// が期限切れとして断る）。どれも無ければ `None`（失効の状態が分からないとして断る。まだ始まっていない失効リストも
    /// 選ばない）。
    fn choose(&self, cert: &CertCrlScope<'_>, is_ca: bool, now: i64) -> Option<&List> {
        let mut usable = self
            .lists
            .get(cert.issuer)?
            .iter()
            .filter(|l| l.covers(cert, is_ca) && l.same_key(cert) && l.this_update <= now);
        let first = usable.next()?;
        if now < first.next_update {
            return Some(first);
        }
        let _ = usable.find(|l| now < l.next_update); // MUTANT: the newest started list even if expired
        Some(first)
    }

    /// 葉と中間の証明書のそれぞれについて失効リストを選ぶ。同じ発行者の名前の証明書の選んだものが違う・印を読めない
    /// 証明書があるなら [`Ambiguous`]。
    fn select<'a>(
        &'a self,
        leaf: &'a [u8],
        intermediates: &'a [CertificateDer<'_>],
        now: i64,
    ) -> Result<Selection<'a>, Ambiguous> {
        let mut out = Selection {
            by_issuer: [(&[], None); MAX_ISSUERS],
            len: 0,
        };
        let s = parse_cert_crl_scope(leaf).ok_or(Ambiguous)?;
        out.add(s.issuer, self.choose(&s, false, now))?;
        if !self.only_leaf {
            for c in intermediates {
                let s = parse_cert_crl_scope(c.as_ref()).ok_or(Ambiguous)?;
                out.add(s.issuer, self.choose(&s, true, now))?;
            }
        }
        Ok(out)
    }

    /// 選んだ失効リストだけを渡して連鎖を検証する。
    fn check(
        &self,
        cert: &EndEntityCert<'_>,
        anchors: &[TrustAnchor<'_>],
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
        usage: KeyUsage,
        selection: &Selection<'_>,
    ) -> Result<(), webpki::Error> {
        let algs = PROVIDER.signature_verification_algorithms.all;
        let mut lists = selection.lists();
        let Some(first) = lists.next() else {
            // 渡すものが無い: 連鎖の誤りがあればそれを返し、無ければ失効の状態が分からないとして断る
            cert.verify_for_usage(algs, anchors, intermediates, now, usage, None, None)?;
            return Err(webpki::Error::UnknownRevocationStatus);
        };
        let mut refs = [first; MAX_ISSUERS];
        let mut n = 1;
        for l in lists {
            refs[n] = l;
            n += 1;
        }
        let depth = if self.only_leaf {
            RevocationCheckDepth::EndEntity
        } else {
            RevocationCheckDepth::Chain
        };
        let revocation = RevocationOptionsBuilder::new(&refs[..n])
            .map_err(|_| webpki::Error::UnknownRevocationStatus)?
            .with_depth(depth)
            .with_status_policy(UnknownStatusPolicy::Deny)
            .with_expiration_policy(ExpirationPolicy::Enforce)
            .build();
        cert.verify_for_usage(
            algs,
            anchors,
            intermediates,
            now,
            usage,
            Some(revocation),
            None,
        )?;
        Ok(())
    }

    /// 連鎖と失効を検証する（名前は見ない。呼び手がこの後に見る）。
    ///
    /// 普通は、示された証明書の全部について失効リストを選び、1 回で検証する。同じ発行者の名前の証明書の選んだものが
    /// 違うときは、示されたうちの連鎖に入らない証明書（相手が混ぜた、署名の合わないものを含む）が選び方を変えないよう、
    /// 先に失効を見ずに連鎖を作り、その連鎖の証明書だけで選び直して、その連鎖だけをもう一度検証する（検証は多くて 2 回）。
    /// それでも 1 通りに決まらなければ断る。
    fn verify(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
        usage: KeyUsage,
    ) -> Result<(), webpki::Error> {
        let cert = EndEntityCert::try_from(end_entity)?;
        let secs = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        let anchors = &self.store.roots[..];
        if let Ok(s) = self.select(end_entity.as_ref(), intermediates, secs) {
            return self.check(&cert, anchors, intermediates, now, usage, &s);
        }
        let path = cert.verify_for_usage(
            PROVIDER.signature_verification_algorithms.all,
            anchors,
            intermediates,
            now,
            usage,
            None,
            None,
        )?;
        let used: Vec<CertificateDer<'_>> =
            path.intermediate_certificates().map(|c| c.der()).collect();
        let s = self
            .select(end_entity.as_ref(), &used, secs)
            .map_err(|Ambiguous| webpki::Error::UnknownRevocationStatus)?;
        self.check(
            &cert,
            std::slice::from_ref(path.anchor()),
            &used,
            now,
            usage,
            &s,
        )
    }

    /// サーバ証明書の連鎖と失効（名前・SAN は見ない）。
    pub fn verify_server_chain(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<(), rustls::Error> {
        self.verify(end_entity, intermediates, now, KeyUsage::server_auth())
            .map_err(rustls_error)
    }
}

impl ClientCertVerifier for CrlVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.verify(end_entity, intermediates, now, KeyUsage::client_auth())
            .map_err(rustls_error)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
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
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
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

/// rustls-webpki の誤りを rustls の誤りにする（rustls 0.23.46 の `webpki::pki_error` と同じ対応。TLS の alert がこれで
/// 決まる）。対応の無いものは `Other`（どれも誤りのまま。通すことはない）。
fn rustls_error(e: webpki::Error) -> rustls::Error {
    use webpki::Error as W;
    match e {
        W::BadDer | W::BadDerTime | W::TrailingData(_) => CertificateError::BadEncoding.into(),
        W::CertNotValidYet { time, not_before } => {
            CertificateError::NotValidYetContext { time, not_before }.into()
        }
        W::CertExpired { time, not_after } => {
            CertificateError::ExpiredContext { time, not_after }.into()
        }
        W::InvalidCertValidity => CertificateError::Expired.into(),
        W::UnknownIssuer => CertificateError::UnknownIssuer.into(),
        W::CertRevoked => CertificateError::Revoked.into(),
        W::UnknownRevocationStatus => CertificateError::UnknownRevocationStatus.into(),
        W::CrlExpired { time, next_update } => {
            CertificateError::ExpiredRevocationListContext { time, next_update }.into()
        }
        W::IssuerNotCrlSigner => CertRevocationListError::IssuerInvalidForCrl.into(),
        W::InvalidSignatureForPublicKey => CertificateError::BadSignature.into(),
        W::UnsupportedSignatureAlgorithmContext(cx) => {
            CertificateError::UnsupportedSignatureAlgorithmContext {
                signature_algorithm_id: cx.signature_algorithm_id,
                supported_algorithms: cx.supported_algorithms,
            }
            .into()
        }
        W::UnsupportedSignatureAlgorithmForPublicKeyContext(cx) => {
            CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext {
                signature_algorithm_id: cx.signature_algorithm_id,
                public_key_algorithm_id: cx.public_key_algorithm_id,
            }
            .into()
        }
        W::InvalidCrlSignatureForPublicKey => CertRevocationListError::BadSignature.into(),
        W::UnsupportedCrlSignatureAlgorithmContext(cx) => {
            CertRevocationListError::UnsupportedSignatureAlgorithmContext {
                signature_algorithm_id: cx.signature_algorithm_id,
                supported_algorithms: cx.supported_algorithms,
            }
            .into()
        }
        W::UnsupportedCrlSignatureAlgorithmForPublicKeyContext(cx) => {
            CertRevocationListError::UnsupportedSignatureAlgorithmForPublicKeyContext {
                signature_algorithm_id: cx.signature_algorithm_id,
                public_key_algorithm_id: cx.public_key_algorithm_id,
            }
            .into()
        }
        // rustls は求めた用途と示された用途を添える（作る関数が非公開なので、添えない方を返す。alert は同じ）
        W::RequiredEkuNotFoundContext(_) => CertificateError::InvalidPurpose.into(),
        e => CertificateError::Other(OtherError(Arc::new(e))).into(),
    }
}
