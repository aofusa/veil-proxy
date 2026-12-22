//! X.509 の SAN（URI・DNS・IP）と有効期限の取り出し（DER を直接読む。x509 のクレートに依存しない）。
//!
//! メッシュの mTLS（F-217。SPIFFE の URI SAN・Linkerd の DNS SAN）と、上流の mTLS の `expected_san`（TOML の一般機能）で使う。

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum San {
    Uri(String),
    Dns(String),
    Ip(std::net::IpAddr),
}

/// DER の 1 要素を読む（タグ・中身・残り）。長さは 4 バイトまで。
fn der_next(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&l0, mut rest) = rest.split_first()?;
    let len = if l0 & 0x80 == 0 {
        l0 as usize
    } else {
        let n = (l0 & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let mut len = 0usize;
        for &b in &rest[..n] {
            len = (len << 8) | b as usize;
        }
        rest = &rest[n..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// 証明書の TBSCertificate の要素を順に返す。
fn tbs_fields(cert: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let (tag, cert_body, _) = der_next(cert)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, tbs, _) = der_next(cert_body)?;
    if tag != 0x30 {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = tbs;
    while !rest.is_empty() {
        let (t, body, r) = der_next(rest)?;
        out.push((t, body));
        rest = r;
    }
    Some(out)
}

/// 証明書の SAN（URI・DNS・IP）を取り出す。解析できなければ空。
pub fn parse_sans(cert: &[u8]) -> Vec<San> {
    let mut out = Vec::new();
    let Some(fields) = tbs_fields(cert) else {
        return out;
    };
    // extensions は [3] EXPLICIT
    let Some((_, ext_wrap)) = fields.iter().find(|(t, _)| *t == 0xa3) else {
        return out;
    };
    let Some((0x30, exts, _)) = der_next(ext_wrap) else {
        return out;
    };
    let mut rest = exts;
    while let Some((0x30, ext, r)) = der_next(rest) {
        rest = r;
        let Some((0x06, oid, after_oid)) = der_next(ext) else {
            continue;
        };
        if oid != [0x55, 0x1d, 0x11] {
            continue;
        }
        // critical（BOOLEAN）を飛ばす
        let mut after = after_oid;
        if let Some((0x01, _, r2)) = der_next(after) {
            after = r2;
        }
        let Some((0x04, octets, _)) = der_next(after) else {
            continue;
        };
        let Some((0x30, names, _)) = der_next(octets) else {
            continue;
        };
        let mut nrest = names;
        while let Some((tag, v, r3)) = der_next(nrest) {
            nrest = r3;
            match tag {
                0x86 => {
                    if let Ok(s) = std::str::from_utf8(v) {
                        out.push(San::Uri(s.to_string()));
                    }
                }
                0x82 => {
                    if let Ok(s) = std::str::from_utf8(v) {
                        out.push(San::Dns(s.to_string()));
                    }
                }
                0x87 => match v.len() {
                    4 => out.push(San::Ip(std::net::IpAddr::from([v[0], v[1], v[2], v[3]]))),
                    16 => {
                        let mut a = [0u8; 16];
                        a.copy_from_slice(v);
                        out.push(San::Ip(std::net::IpAddr::from(a)));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    out
}

/// 証明書の notAfter（UNIX 秒）。
pub fn parse_not_after(cert: &[u8]) -> Option<i64> {
    let fields = tbs_fields(cert)?;
    // version [0] があればずれる。validity は SEQUENCE で 2 つの時刻を持つ最初の要素
    let start = if fields.first().map(|f| f.0) == Some(0xa0) {
        1
    } else {
        0
    };
    let (_, validity) = fields.get(start + 3)?;
    let (_, _nb, rest) = der_next(validity)?;
    let (tag, na, _) = der_next(rest)?;
    der_time(tag, na)
}

/// 失効リスト（CertificateList）の thisUpdate（UNIX 秒）。同じ発行者の失効リストを新しい順に並べるのに使う（F-377）。
/// TBSCertList は version（INTEGER。v2 だけにある）・signature・issuer・thisUpdate の順。
pub fn parse_crl_this_update(crl: &[u8]) -> Option<i64> {
    let fields = tbs_fields(crl)?;
    let start = usize::from(fields.first().map(|f| f.0) == Some(0x02));
    let (tag, t) = fields.get(start + 2)?;
    der_time(*tag, t)
}

// ---------------------------------------------------------------------------
// 失効リストを証明書ごとに選ぶための印（F-379。選ぶのは `mesh::crl`）
// ---------------------------------------------------------------------------

/// DER の要素を順に返す（確保しない）。壊れた要素は `Err` を 1 度返して終わる。
struct DerSeq<'a>(&'a [u8]);

impl<'a> Iterator for DerSeq<'a> {
    type Item = Result<(u8, &'a [u8]), ()>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        match der_next(self.0) {
            Some((tag, body, rest)) => {
                self.0 = rest;
                Some(Ok((tag, body)))
            }
            None => {
                self.0 = &[];
                Some(Err(()))
            }
        }
    }
}

/// 指定したタグの 1 要素だけの DER の中身（後ろに余りがあれば `None`）。
fn der_only(input: &[u8], want: u8) -> Option<&[u8]> {
    match der_next(input) {
        Some((tag, body, [])) if tag == want => Some(body),
        _ => None,
    }
}

/// 署名した部分（TBSCertificate・TBSCertList）の中身。
fn tbs_body(der: &[u8]) -> Option<&[u8]> {
    let (tag, tbs, _) = der_next(der_only(der, 0x30)?)?;
    (tag == 0x30).then_some(tbs)
}

/// 拡張（`Extension` の中身）の OID と extnValue（OCTET STRING の中身）。
fn extension(ext: &[u8]) -> Option<(&[u8], &[u8])> {
    let Some((0x06, oid, mut after)) = der_next(ext) else {
        return None;
    };
    // critical（BOOLEAN）を飛ばす
    if let Some((0x01, _, r)) = der_next(after) {
        after = r;
    }
    Some((oid, der_only(after, 0x04)?))
}

/// authorityKeyIdentifier（2.5.29.35）の値の keyIdentifier（`[0]`）。無ければ `Some(None)`、壊れていれば `None`。
fn key_identifier(value: &[u8]) -> Option<Option<&[u8]>> {
    let mut id = None;
    for e in DerSeq(der_only(value, 0x30)?) {
        let (tag, body) = e.ok()?;
        if tag == 0x80 {
            id = Some(body);
        }
    }
    Some(id)
}

/// DistributionPointName（`[0]` distributionPoint の中身）の fullName（`[0]`。`GeneralNames` の中身）。
fn full_name(dpn: &[u8]) -> Option<&[u8]> {
    der_only(dpn, 0xa0)
}

const OID_IDP: [u8; 3] = [0x55, 0x1d, 0x1c];
const OID_CRLDP: [u8; 3] = [0x55, 0x1d, 0x1f];
const OID_AKID: [u8; 3] = [0x55, 0x1d, 0x23];

/// 証明書の、失効リストを選ぶための印（F-379）。どれも DER の中を指す（確保しない。ハンドシェイクのたびに読む）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CertCrlScope<'a> {
    /// 発行者（Name の DER の中身。失効リストの発行者と同じ形で比べる）
    pub issuer: &'a [u8],
    /// authorityKeyIdentifier の keyIdentifier（発行者の鍵の印。無ければ `None`）
    pub akid: Option<&'a [u8]>,
    /// cRLDistributionPoints（2.5.29.31）の `SEQUENCE OF DistributionPoint` の中身（拡張が無ければ `None`）
    pub crldp: Option<&'a [u8]>,
}

/// 証明書の発行者・authority key id・CRL 配布点を読む（F-379）。証明書・拡張が壊れている、同じ拡張が 2 つあるなら
/// `None`（呼び手はその証明書を断る。壊れた拡張を「無い」と読むと範囲の広い失効リストを選び得る）。
pub fn parse_cert_crl_scope(cert: &[u8]) -> Option<CertCrlScope<'_>> {
    let mut f = DerSeq(tbs_body(cert)?);
    // version [0] があれば飛ばす（次は serialNumber）
    if f.next()?.ok()?.0 == 0xa0 {
        f.next()?.ok()?;
    }
    f.next()?.ok()?; // signature
    let (0x30, issuer) = f.next()?.ok()? else {
        return None;
    };
    let mut out = CertCrlScope {
        issuer,
        akid: None,
        crldp: None,
    };
    let mut seen_akid = false;
    // validity・subject・subjectPublicKeyInfo・（issuerUniqueID・subjectUniqueID）の後の [3] が extensions
    for e in f {
        let (tag, wrap) = e.ok()?;
        if tag != 0xa3 {
            continue;
        }
        for e in DerSeq(der_only(wrap, 0x30)?) {
            let (0x30, ext) = e.ok()? else {
                return None;
            };
            let (oid, value) = extension(ext)?;
            if oid == OID_AKID {
                if std::mem::replace(&mut seen_akid, true) {
                    return None;
                }
                out.akid = key_identifier(value)?;
            } else if oid == OID_CRLDP && out.crldp.replace(der_only(value, 0x30)?).is_some() {
                return None;
            }
        }
    }
    Some(out)
}

/// 失効リストの issuingDistributionPoint（2.5.29.28）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrlIdp<'a> {
    /// distributionPoint の fullName（`GeneralNames` の中身）
    pub full_name: &'a [u8],
    /// onlyContainsUserCerts
    pub only_user: bool,
    /// onlyContainsCACerts
    pub only_ca: bool,
}

/// 失効リストの、証明書ごとに選ぶための印（F-379）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrlScope<'a> {
    /// 発行者（Name の DER の中身）
    pub issuer: &'a [u8],
    /// thisUpdate（UNIX 秒）
    pub this_update: i64,
    /// nextUpdate（UNIX 秒）
    pub next_update: i64,
    /// authorityKeyIdentifier の keyIdentifier（無ければ `None`）
    pub akid: Option<&'a [u8]>,
    /// issuingDistributionPoint（無ければ `None` = 発行者の全部の証明書の失効リスト）
    pub idp: Option<CrlIdp<'a>>,
}

/// 失効リストの発行者・thisUpdate・nextUpdate・authority key id・issuingDistributionPoint を読む（F-379。適用の時に
/// 1 回）。nextUpdate が無い・拡張が壊れている・同じ拡張が 2 つある・issuingDistributionPoint に fullName の配布点が無い・
/// 扱わない範囲（理由・間接・属性証明書）なら `None`（呼び手は失効リストを断る。範囲を狭める印を読み落とすと、範囲の
/// 外の証明書を失効していないとみなし得る）。
pub fn parse_crl_scope(crl: &[u8]) -> Option<CrlScope<'_>> {
    let mut f = DerSeq(tbs_body(crl)?);
    // version（INTEGER。v2 だけ）があれば飛ばす（次は signature）
    if f.next()?.ok()?.0 == 0x02 {
        f.next()?.ok()?;
    }
    let (0x30, issuer) = f.next()?.ok()? else {
        return None;
    };
    let (t, b) = f.next()?.ok()?;
    let this_update = der_time(t, b)?;
    let (t, b) = f.next()?.ok()?;
    let next_update = der_time(t, b)?;
    let mut out = CrlScope {
        issuer,
        this_update,
        next_update,
        akid: None,
        idp: None,
    };
    let mut seen_akid = false;
    // revokedCertificates（SEQUENCE）の後の [0] が crlExtensions
    for e in f {
        let (tag, wrap) = e.ok()?;
        if tag != 0xa0 {
            continue;
        }
        for e in DerSeq(der_only(wrap, 0x30)?) {
            let (0x30, ext) = e.ok()? else {
                return None;
            };
            let (oid, value) = extension(ext)?;
            if oid == OID_AKID {
                if std::mem::replace(&mut seen_akid, true) {
                    return None;
                }
                out.akid = key_identifier(value)?;
            } else if oid == OID_IDP && out.idp.replace(parse_idp(value)?).is_some() {
                return None;
            }
        }
    }
    Some(out)
}

fn parse_idp(value: &[u8]) -> Option<CrlIdp<'_>> {
    let mut name = None;
    let (mut only_user, mut only_ca) = (false, false);
    let flag = |b: &[u8]| match b {
        [0xff] => Some(true),
        [0x00] => Some(false),
        _ => None,
    };
    for e in DerSeq(der_only(value, 0x30)?) {
        match e.ok()? {
            // distributionPoint [0]（DistributionPointName の CHOICE を包む）
            (0xa0, b) => name = Some(full_name(b)?),
            (0x81, b) => only_user = flag(b)?,
            (0x82, b) => only_ca = flag(b)?,
            // indirectCRL [4]・onlyContainsAttributeCerts [5] は明示の偽だけ
            (0x84 | 0x85, [0x00]) => {}
            // onlySomeReasons [3]・ほか
            _ => return None,
        }
    }
    Some(CrlIdp {
        full_name: name?,
        only_user,
        only_ca,
    })
}

/// 証明書の CRL 配布点（[`CertCrlScope::crldp`]）のどれか（reasons・cRLIssuer の無いもの）の fullName の URI が、失効
/// リストの issuingDistributionPoint の fullName（[`CrlIdp::full_name`]）の URI のどれかとバイトで同じか（F-379）。
/// rustls-webpki の `IssuingDistributionPoint::authoritative_for` と同じく URI の名前だけを比べる。壊れた配布点は合わない
/// とみなす（狭い側）。確保しない。
pub fn crldp_matches(crldp: &[u8], idp_full_name: &[u8]) -> bool {
    let has_uri = |uri: &[u8]| {
        DerSeq(idp_full_name)
            .flatten()
            .any(|(t, u)| t == 0x86 && u == uri)
    };
    DerSeq(crldp).flatten().any(|(t, dp)| {
        let mut names = None;
        for e in DerSeq(dp) {
            match e {
                Ok((0xa0, b)) => names = full_name(b),
                // reasons [1]・cRLIssuer [2]（理由で分けた・間接の失効リストの配布点）・壊れた配布点
                _ => return false,
            }
        }
        t == 0x30
            && names.is_some_and(|n| DerSeq(n).flatten().any(|(t, u)| t == 0x86 && has_uri(u)))
    })
}

/// DER の時刻（UTCTime `YYMMDDHHMMSSZ`・GeneralizedTime `YYYYMMDDHHMMSSZ`）を UNIX 秒にする。
fn der_time(tag: u8, body: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(body).ok()?;
    // UTCTime YYMMDDHHMMSSZ / GeneralizedTime YYYYMMDDHHMMSSZ
    let (year, rest) = match tag {
        0x17 => {
            let y: i64 = s.get(0..2)?.parse().ok()?;
            (if y < 50 { 2000 + y } else { 1900 + y }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let p = |a: usize| -> Option<i64> { rest.get(a..a + 2)?.parse().ok() };
    let (mo, d, h, mi, se) = (p(0)?, p(2)?, p(4)?, p(6)?, p(8)?);
    // 日付 → UNIX 日数（civil_from_days の逆）
    let y = if mo <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + se)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crl_der(this_update: (i32, u8, u8)) -> Vec<u8> {
        use rcgen::{
            date_time_ymd, CertificateParams, CertificateRevocationListParams, IsCa, Issuer,
            KeyIdMethod, KeyPair, KeyUsagePurpose, SerialNumber,
        };
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().unwrap();
        let (y, m, d) = this_update;
        CertificateRevocationListParams {
            this_update: date_time_ymd(y, m, d),
            next_update: date_time_ymd(4000, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&Issuer::from_params(&params, &key))
        .unwrap()
        .der()
        .to_vec()
    }

    /// F-379: 証明書の発行者・authority key id・CRL 配布点と、失効リストの発行者・時刻・authority key id・
    /// issuingDistributionPoint を読み、配布点の URI を比べる。壊れた DER・どこで切った DER でも panic しない
    #[test]
    fn crl_selection_scopes_are_read() {
        use rcgen::{
            date_time_ymd, BasicConstraints, CertificateParams, CertificateRevocationListParams,
            CrlDistributionPoint, CrlIssuingDistributionPoint, CrlScope as RcScope,
            DistinguishedName, DnType, IsCa, Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose,
            SerialNumber,
        };
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "crl-sel-ca");
        ca.distinguished_name = dn;
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_key = KeyPair::generate().unwrap();
        let akid = ca.key_identifier(&ca_key);
        let issuer = Issuer::from_params(&ca, &ca_key);
        let points = |uris: &[&str]| CrlDistributionPoint {
            uris: uris.iter().map(|s| s.to_string()).collect(),
        };
        let leaf = |akid: bool, dps: &[&[&str]]| -> Vec<u8> {
            let mut p = CertificateParams::new(vec!["leaf.test".to_string()]).unwrap();
            p.use_authority_key_identifier_extension = akid;
            p.crl_distribution_points = dps.iter().map(|u| points(u)).collect();
            p.signed_by(&KeyPair::generate().unwrap(), &issuer)
                .unwrap()
                .der()
                .to_vec()
        };
        let crl = |idp: Option<(&[&str], Option<RcScope>)>, next: (i32, u8, u8)| -> Vec<u8> {
            CertificateRevocationListParams {
                this_update: date_time_ymd(2030, 1, 2),
                next_update: date_time_ymd(next.0, next.1, next.2),
                crl_number: SerialNumber::from(1u64),
                issuing_distribution_point: idp.map(|(u, scope)| CrlIssuingDistributionPoint {
                    distribution_point: points(u),
                    scope,
                }),
                revoked_certs: Vec::new(),
                key_identifier_method: KeyIdMethod::Sha256,
            }
            .signed_by(&issuer)
            .unwrap()
            .der()
            .to_vec()
        };

        // 証明書: 発行者（失効リストと同じ形）・authority key id（あれば発行者の鍵の印）・CRL 配布点
        let plain = leaf(false, &[]);
        let full = leaf(true, &[&["http://crl.test/a", "http://crl.test/b"]]);
        let p = parse_cert_crl_scope(&plain).unwrap();
        assert_eq!((p.akid, p.crldp), (None, None));
        let f = parse_cert_crl_scope(&full).unwrap();
        assert_eq!((f.issuer, f.akid), (p.issuer, Some(&akid[..])));
        let dps = f.crldp.unwrap();

        // 失効リスト: 発行者・時刻・authority key id・配布点の範囲
        let complete = crl(None, (2031, 1, 1));
        assert_eq!(
            parse_crl_scope(&complete),
            Some(CrlScope {
                issuer: p.issuer,
                this_update: 1_893_542_400,
                next_update: 1_924_992_000,
                akid: Some(&akid[..]),
                idp: None,
            })
        );
        let part = crl(Some((&["http://crl.test/b"], None)), (2060, 3, 4));
        let s = parse_crl_scope(&part).unwrap();
        assert_eq!(s.next_update, 2_845_584_000);
        let idp = s.idp.unwrap();
        assert!(!idp.only_user && !idp.only_ca);
        let names = idp.full_name;
        for (scope, user, ca_only) in [
            (RcScope::UserCertsOnly, true, false),
            (RcScope::CaCertsOnly, false, true),
        ] {
            let d = crl(Some((&["http://crl.test/b"], Some(scope))), (2031, 1, 1));
            assert_eq!(
                parse_crl_scope(&d).unwrap().idp,
                Some(CrlIdp {
                    full_name: names,
                    only_user: user,
                    only_ca: ca_only
                })
            );
        }

        // 配布点の URI: どれか 1 つが同じなら合う（証明書の 2 つ目・失効リストの 2 つ目・2 つ目の配布点でも）
        assert!(crldp_matches(dps, names));
        let other = crl(
            Some((&["http://crl.test/x", "http://crl.test/a"], None)),
            (2031, 1, 1),
        );
        assert!(crldp_matches(
            dps,
            parse_crl_scope(&other).unwrap().idp.unwrap().full_name
        ));
        let none = crl(Some((&["http://crl.test/z"], None)), (2031, 1, 1));
        let z = parse_crl_scope(&none).unwrap().idp.unwrap().full_name;
        assert!(!crldp_matches(dps, z));
        let two = leaf(false, &[&["http://crl.test/q"], &["http://crl.test/z"]]);
        assert!(crldp_matches(
            parse_cert_crl_scope(&two).unwrap().crldp.unwrap(),
            z
        ));

        // 手で組んだ DER（長さは 127 まで）
        let tlv = |tag: u8, body: &[u8]| [&[tag, body.len() as u8][..], body].concat();
        // reasons・cRLIssuer のある配布点は合わない（URI は同じ）
        let dpn = tlv(0xa0, &tlv(0xa0, &tlv(0x86, b"http://crl.test/z")));
        for extra in [&[0x81, 0x02, 0x05, 0x60][..], &[0xa2, 0x00], &[]] {
            let dp = tlv(0x30, &[&dpn[..], extra].concat());
            assert_eq!(crldp_matches(&dp, z), extra.is_empty());
        }
        // URI でない名前は比べない
        assert!(!crldp_matches(dps, &tlv(0x82, b"a")));
        // issuingDistributionPoint: 配布点の名前が無い・発行者からの相対の名前・理由・間接・属性証明書は断る
        assert!(parse_idp(&tlv(0x30, &dpn)).is_some());
        for bad in [
            Vec::new(),
            tlv(0x81, &[0xff]),
            tlv(0xa0, &tlv(0xa1, b"")),
            [&dpn[..], &[0x83, 0x02, 0x05, 0x60]].concat(),
            [&dpn[..], &[0x84, 0x01, 0xff]].concat(),
            [&dpn[..], &[0x85, 0x01, 0xff]].concat(),
            [&dpn[..], &[0x81, 0x01, 0x01]].concat(),
            [&dpn[..], &[0x81]].concat(),
        ] {
            assert_eq!(parse_idp(&tlv(0x30, &bad)), None, "{bad:02x?}");
        }

        // authority key id: 鍵の印が無い（発行者とシリアルだけ）・壊れている
        assert_eq!(key_identifier(&tlv(0x30, &tlv(0x82, &[1]))), Some(None));
        assert_eq!(
            key_identifier(&tlv(0x30, &tlv(0x80, &[7, 8]))),
            Some(Some(&[7u8, 8][..]))
        );
        assert_eq!(key_identifier(&tlv(0x04, &[1])), None);
        assert_eq!(key_identifier(&[0x30, 0x02, 0x80, 0x05]), None);

        // 壊れた拡張を持つ証明書・失効リストは「拡張が無い」と読まずに断る（authority key id の値の SEQUENCE を壊す）
        let at = |d: &[u8]| d.windows(3).position(|w| w == OID_AKID).unwrap();
        for (der, is_crl) in [(&full, false), (&complete, true)] {
            let mut d = der.clone();
            let i = at(&d) + 5; // OID の 3 バイト・OCTET STRING のタグと長さの後ろ
            assert_eq!(d[i], 0x30);
            d[i] = 0x31;
            if is_crl {
                assert_eq!(parse_crl_scope(&d), None);
            } else {
                assert_eq!(parse_cert_crl_scope(&d), None);
            }
        }

        // 壊れた DER・どこで切っても panic せず、切った DER は読めない
        assert_eq!(parse_cert_crl_scope(b""), None);
        assert_eq!(parse_crl_scope(&[0x30, 0x03, 0x30, 0x01, 0x00]), None);
        for der in [&plain, &full, &two] {
            for n in 0..der.len() {
                assert_eq!(parse_cert_crl_scope(&der[..n]), None);
            }
        }
        for der in [&complete, &part, &other] {
            for n in 0..der.len() {
                assert_eq!(parse_crl_scope(&der[..n]), None);
            }
        }
        for n in 0..dps.len() {
            let _ = crldp_matches(&dps[..n], names);
        }
    }

    /// 失効リストの thisUpdate（v2 の version の後ろ。2050 年より前は UTCTime、以降は GeneralizedTime）と、
    /// 読めない DER（F-377 の並べ替えの鍵）
    #[test]
    fn crl_this_update_is_read() {
        // 2030-01-02T00:00:00Z・2060-03-04T00:00:00Z
        assert_eq!(
            parse_crl_this_update(&crl_der((2030, 1, 2))),
            Some(1_893_542_400)
        );
        assert_eq!(
            parse_crl_this_update(&crl_der((2060, 3, 4))),
            Some(2_845_584_000)
        );
        assert_eq!(parse_crl_this_update(b""), None);
        assert_eq!(parse_crl_this_update(&[0x30, 0x03, 0x30, 0x01, 0x00]), None);
    }
}
