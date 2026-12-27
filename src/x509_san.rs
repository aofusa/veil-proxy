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
pub(crate) fn der_next(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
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

/// SubjectAltName の GeneralName を、(タグ, 値の DER のバイト) の順に渡す（確保しない）。解析できなければ何も渡さない。
fn each_general_name<'a>(cert: &'a [u8], mut f: impl FnMut(u8, &'a [u8])) {
    let Some((0x30, cert_body, _)) = der_next(cert) else {
        return;
    };
    let Some((0x30, tbs, _)) = der_next(cert_body) else {
        return;
    };
    // extensions は [3] EXPLICIT。TBSCertificate の要素が 1 つでも読めなければ、名前は無いものとする
    let mut ext_wrap = None;
    let mut fields = tbs;
    while !fields.is_empty() {
        let Some((tag, body, rest)) = der_next(fields) else {
            return;
        };
        if tag == 0xa3 && ext_wrap.is_none() {
            ext_wrap = Some(body);
        }
        fields = rest;
    }
    let Some(ext_wrap) = ext_wrap else {
        return;
    };
    let Some((0x30, exts, _)) = der_next(ext_wrap) else {
        return;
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
            f(tag, v);
        }
    }
}

/// 証明書の SAN（URI・DNS・IP）を取り出す。解析できなければ空。
pub fn parse_sans(cert: &[u8]) -> Vec<San> {
    let mut out = Vec::new();
    each_general_name(cert, |tag, v| match tag {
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
    });
    out
}

/// 証明書の URI・DNS の SAN の全部が、身元として使い、ヘッダとメトリクスのラベルへそのまま書ける字面か（確保しない）。
/// 使えるのは、表示できる ASCII（空白を除く）のうち `"` `,` `;` `\` `=` でない文字。SPIFFE の ID と DNS 名（ワイルドカードを
/// 含む）はこの中に収まる。制御文字はヘッダの注入に、区切りと引用の文字は `x-forwarded-client-cert` の要素の偽造になる。
/// UTF-8 でない値は [`parse_sans`] が捨てて身元なしになるので、DER のバイトを見る。
// B-1244
#[cfg(any(feature = "mesh", test))]
pub(crate) fn san_names_are_plain(cert: &[u8]) -> bool {
    let mut plain = true;
    each_general_name(cert, |tag, v| {
        if matches!(tag, 0x82 | 0x86) {
            plain &= v
                .iter()
                .all(|&b| b.is_ascii_graphic() && !matches!(b, b'"' | b',' | b';' | b'\\' | b'='));
        }
    });
    plain
}

/// 証明書の validity（notBefore・notAfter の 2 つの時刻を持つ SEQUENCE）の中身。
fn validity(cert: &[u8]) -> Option<&[u8]> {
    let fields = tbs_fields(cert)?;
    // version [0] があればずれる。validity は SEQUENCE で 2 つの時刻を持つ最初の要素
    let start = if fields.first().map(|f| f.0) == Some(0xa0) {
        1
    } else {
        0
    };
    fields.get(start + 3).map(|f| f.1)
}

/// 証明書の notAfter（UNIX 秒）。
pub fn parse_not_after(cert: &[u8]) -> Option<i64> {
    let (_, _nb, rest) = der_next(validity(cert)?)?;
    let (tag, na, _) = der_next(rest)?;
    der_time(tag, na)
}

/// 証明書の notBefore（UNIX 秒）。
pub fn parse_not_before(cert: &[u8]) -> Option<i64> {
    let (tag, nb, _) = der_next(validity(cert)?)?;
    der_time(tag, nb)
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

const OID_IDP: [u8; 3] = [0x55, 0x1d, 0x1c];
const OID_CRLDP: [u8; 3] = [0x55, 0x1d, 0x1f];
const OID_AKID: [u8; 3] = [0x55, 0x1d, 0x23];
const OID_SKID: [u8; 3] = [0x55, 0x1d, 0x0e];

/// 証明書の、失効リストを選ぶための印（F-379）。どれも DER の中を指す（確保しない。ハンドシェイクのたびに読む）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CertCrlScope<'a> {
    /// 発行者（Name の DER の中身。失効リストの発行者と同じ形で比べる）
    pub issuer: &'a [u8],
    /// 主体（Name の DER の中身。この証明書が発行者として合うかを見る）
    pub subject: &'a [u8],
    /// subjectKeyIdentifier（この証明書の鍵の印。無ければ `None`）
    pub skid: Option<&'a [u8]>,
    /// cRLDistributionPoints（2.5.29.31）の `SEQUENCE OF DistributionPoint` の中身（拡張が無ければ `None`）
    pub crldp: Option<&'a [u8]>,
}

/// 証明書の発行者・主体・subject key id・CRL 配布点を読む（F-379）。証明書・拡張が壊れている、同じ拡張が 2 つあるなら
/// `None`（呼び手はその証明書を断る。壊れた拡張を「無い」と読むと範囲の広い失効リストを選び得る）。CRL 配布点の中は
/// 見ない（[`crldp_matches`]）。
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
    f.next()?.ok()?; // validity
    let (0x30, subject) = f.next()?.ok()? else {
        return None;
    };
    let mut out = CertCrlScope {
        issuer,
        subject,
        skid: None,
        crldp: None,
    };
    // subjectPublicKeyInfo・（issuerUniqueID・subjectUniqueID）の後の [3] が extensions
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
            let twice = if oid == OID_SKID {
                out.skid.replace(der_only(value, 0x04)?).is_some()
            } else if oid == OID_CRLDP {
                out.crldp.replace(der_only(value, 0x30)?).is_some()
            } else {
                false
            };
            if twice {
                return None;
            }
        }
    }
    Some(out)
}

/// 失効リストの issuingDistributionPoint（2.5.29.28）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrlIdp<'a> {
    /// distributionPoint の fullName（`GeneralNames` の中身。URI を 1 つ以上含む）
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

const MALFORMED: &str = "malformed CRL";

/// 失効リストの発行者・thisUpdate・nextUpdate・authority key id・issuingDistributionPoint を読む（F-379。適用の時に
/// 1 回）。読めないもの・扱わない範囲のものは理由を返す（呼び手は失効リストを断る。範囲を狭める印を読み落とすと、範囲の
/// 外の証明書を失効していないとみなし得る）。
pub fn parse_crl_scope(crl: &[u8]) -> Result<CrlScope<'_>, &'static str> {
    let mut f = DerSeq(tbs_body(crl).ok_or(MALFORMED)?);
    let mut next = || f.next().and_then(Result::ok);
    // version（INTEGER。v2 だけ）があれば飛ばす（次は signature）
    if next().ok_or(MALFORMED)?.0 == 0x02 {
        next().ok_or(MALFORMED)?;
    }
    let Some((0x30, issuer)) = next() else {
        return Err(MALFORMED);
    };
    let this_update = next()
        .and_then(|(t, b)| der_time(t, b))
        .ok_or("thisUpdate is missing or unreadable")?;
    let next_update = next()
        .and_then(|(t, b)| der_time(t, b))
        .ok_or("nextUpdate is missing or unreadable")?;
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
        let (tag, wrap) = e.map_err(|()| MALFORMED)?;
        if tag != 0xa0 {
            continue;
        }
        for e in DerSeq(der_only(wrap, 0x30).ok_or(MALFORMED)?) {
            let Ok((0x30, ext)) = e else {
                return Err("malformed CRL extension");
            };
            let (oid, value) = extension(ext).ok_or("malformed CRL extension")?;
            if oid == OID_AKID {
                if std::mem::replace(&mut seen_akid, true) {
                    return Err("more than one authority key identifier");
                }
                out.akid = key_identifier(value).ok_or("malformed authority key identifier")?;
            } else if oid == OID_IDP && out.idp.replace(parse_idp(value)?).is_some() {
                return Err("more than one issuing distribution point extension");
            }
        }
    }
    Ok(out)
}

/// issuingDistributionPoint の値を読む。rustls-webpki が証明書との対応を決められるのは fullName の URI だけなので、URI の
/// 無いもの（ほかの種類の名前だけ・発行者からの相対の名前）は適用の時に断る（F-379）。通しておいて証明書ごとに外すと、
/// 古い範囲の広い失効リストだけで判定することになる。
pub(crate) fn parse_idp(value: &[u8]) -> Result<CrlIdp<'_>, &'static str> {
    const BAD: &str = "malformed issuing distribution point";
    let mut point = None;
    let (mut only_user, mut only_ca) = (false, false);
    let flag = |b: &[u8]| match b {
        [0xff] => Ok(true),
        [0x00] => Ok(false),
        _ => Err(BAD),
    };
    for e in DerSeq(der_only(value, 0x30).ok_or(BAD)?) {
        match e.map_err(|()| BAD)? {
            // distributionPoint [0]（DistributionPointName の CHOICE を包む）
            (0xa0, b) => {
                if point.replace(b).is_some() {
                    return Err(BAD);
                }
            }
            (0x81, b) => only_user = flag(b)?,
            (0x82, b) => only_ca = flag(b)?,
            (0x83, _) => return Err("CRLs partitioned by revocation reason are not supported"),
            (0x84, b) if !flag(b)? => {}
            (0x84, _) => return Err("indirect CRLs are not supported"),
            (0x85, b) if !flag(b)? => {}
            (0x85, _) => return Err("CRLs for attribute certificates are not supported"),
            _ => return Err(BAD),
        }
    }
    let point = point.ok_or("the issuing distribution point has no distribution point name")?;
    let full_name = match der_next(point) {
        Some((0xa0, names, [])) => names,
        Some((0xa1, _, [])) => {
            return Err("the issuing distribution point name is relative to the CRL issuer, which is not supported")
        }
        _ => return Err(BAD),
    };
    let mut uri = false;
    for e in DerSeq(full_name) {
        uri |= e.map_err(|()| BAD)?.0 == 0x86;
    }
    if !uri {
        return Err("the issuing distribution point has no URI name, so the certificates it covers cannot be determined");
    }
    Ok(CrlIdp {
        full_name,
        only_user,
        only_ca,
    })
}

/// 証明書の CRL 配布点（[`CertCrlScope::crldp`]）のどれかが、失効リストの issuingDistributionPoint の fullName
/// （[`CrlIdp::full_name`]）を指し得るか（F-379）。確保しない。
///
/// directoryName は `names_may_match`、ほかの種類の名前は GeneralName の符号化（タグと中身）の一致で比べる。
/// rustls-webpki が権限を認めるのは reasons・cRLIssuer の無い配布点の URI だけだが、ここは「指していないと言い切れる」
/// ときだけ偽を返す: 偽なら呼び手はその失効リストを外し、もっと古い範囲の広いものを使い得る。真でも権限を認めるのは
/// rustls-webpki で、認めなければ失効の状態が分からないとして断られる。言い切れないのは次のもの:
/// - reasons・cRLIssuer のある配布点: distributionPoint の名前だけを見る
/// - distributionPoint が無く cRLIssuer だけの配布点: 何とでも合うとする。BoringSSL は、cRLIssuer が失効リストの発行者と
///   合えば範囲の内とする（`crldp_check_crlissuer`。`idp_check_dp` は名前が無ければ合うとする。B-776）
/// - 符号化だけが違うかもしれない directoryName（B-776）
/// - 発行者からの相対の名前: issuingDistributionPoint の directoryName の最後の RDN が同じかもしれないなら合うとする
/// - 名前の無い配布点・壊れた配布点・空の拡張: 何とでも合うとする
pub fn crldp_matches(crldp: &[u8], idp_full_name: &[u8]) -> bool {
    let any_name = |names: &[u8]| {
        names.is_empty()
            || DerSeq(names).any(|n| match n {
                Ok(n) => DerSeq(idp_full_name).flatten().any(|i| {
                    i == n || (i.0 == 0xa4 && n.0 == 0xa4 && dir_names_may_match(i.1, n.1))
                }),
                Err(()) => true,
            })
    };
    let last_rdn = |rdn: &[u8]| {
        DerSeq(idp_full_name).flatten().any(|(t, name)| {
            t == 0xa4
                && match der_only(name, 0x30).map(|rdns| DerSeq(rdns).last()) {
                    Some(Some(Ok((0x31, last)))) => rdns_may_match(last, rdn),
                    // 空の名前（相対の名前が読めれば、つないだ名前は空にならない）
                    Some(None) => Rdn::read(rdn).is_none(),
                    _ => true,
                }
        })
    };
    let point_matches = |dp: &[u8]| {
        let (mut name, mut crl_issuer) = (None, None);
        for e in DerSeq(dp) {
            let twice = match e {
                Ok((0xa0, b)) => name.replace(b).is_some(),
                Ok((0x81, _)) => false,
                Ok((0xa2, b)) => crl_issuer.replace(b).is_some(),
                _ => true,
            };
            if twice {
                return true;
            }
        }
        match name.map(der_next) {
            Some(Some((0xa0, names, []))) => any_name(names),
            Some(Some((0xa1, rdn, []))) => last_rdn(rdn),
            _ => true,
        }
    };
    crldp.is_empty()
        || DerSeq(crldp).any(|dp| match dp {
            Ok((0x30, dp)) => point_matches(dp),
            _ => true,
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

// ---------------------------------------------------------------------------
// 符号化だけが違う同じ名前（B-776）
// ---------------------------------------------------------------------------

/// 2 つの名前（Name の DER の中身 = RDN の並び）が同じかもしれないか（B-776）。偽は「違うと言い切れる」ときだけ。
///
/// Envoy（BoringSSL の `X509_NAME_cmp`。`x_name.c` の `asn1_string_canon`）は、値の文字列を UTF-8 に直し、ASCII の大文字を
/// 小文字にし、前後の空白を除き、間の空白の連なりを 1 つにしてから比べる。ここでは次のように比べる:
/// - RDN の数・属性の種類（OID）が違えば、違う
/// - 値が UTF8String・ASCII だけの PrintableString・ASCII だけの IA5String どうしなら、Envoy と同じに揃えて比べる
/// - ほかの型（BMPString・TeletexString など）・ASCII でない PrintableString と IA5String・属性を 2 つ以上持つ RDN は、
///   揃えるのに変換か並べ替えが要るので、同じかもしれないとする（名前のほかの所が違えば、違う）
/// - 読めない DER・空の RDN（BoringSSL は読み飛ばす）がどちらかにあれば、同じかもしれないとする
///
/// 確保・再帰をせず、両方の長さの和に比例した時間で終わる。
pub(crate) fn names_may_match(a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    let (mut a, mut b) = (DerSeq(a), DerSeq(b));
    let mut differ = false;
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() {
            return !differ;
        }
        // 違いが見つかっても最後まで読む（後ろに読めない所があれば、違うと言い切らない）
        let mut rdns = [None, None];
        for (slot, e) in rdns.iter_mut().zip([x, y]) {
            *slot = match e {
                None => None,
                Some(Ok((0x31, set))) => match Rdn::read(set) {
                    None => return true,
                    rdn => rdn,
                },
                Some(_) => return true,
            };
        }
        differ |= match rdns {
            [Some(x), Some(y)] => x.differs(&y),
            _ => true,
        };
    }
}

/// directoryName（GeneralName の `[4]` の中身 = Name の DER）どうしの [`names_may_match`]。
fn dir_names_may_match(a: &[u8], b: &[u8]) -> bool {
    match (der_only(a, 0x30), der_only(b, 0x30)) {
        (Some(a), Some(b)) => names_may_match(a, b),
        _ => true,
    }
}

/// RDN（SET の中身）どうしの [`names_may_match`]。
fn rdns_may_match(a: &[u8], b: &[u8]) -> bool {
    match (Rdn::read(a), Rdn::read(b)) {
        (Some(a), Some(b)) => !a.differs(&b),
        _ => true,
    }
}

/// 名前の 1 段（RDN）。
enum Rdn<'a> {
    /// 属性が 1 つ（種類の OID・値のタグと中身）
    One(&'a [u8], u8, &'a [u8]),
    /// 属性が 2 つ以上
    Many,
}

impl<'a> Rdn<'a> {
    /// SET の中身を読む。空・読めないなら `None`。
    fn read(set: &'a [u8]) -> Option<Self> {
        let mut out = None;
        for e in DerSeq(set) {
            let (0x30, attr) = e.ok()? else {
                return None;
            };
            let Some((0x06, oid, value)) = der_next(attr) else {
                return None;
            };
            let Some((tag, value, [])) = der_next(value) else {
                return None;
            };
            out = Some(match out {
                None => Rdn::One(oid, tag, value),
                Some(_) => Rdn::Many,
            });
        }
        out
    }

    /// 違うと言い切れるか。
    fn differs(&self, other: &Self) -> bool {
        let (Rdn::One(oid, tag, value), Rdn::One(oid2, tag2, value2)) = (self, other) else {
            return false;
        };
        oid != oid2
            || (is_plain_text(*tag, value)
                && is_plain_text(*tag2, value2)
                && !folded(value).eq(folded(value2)))
    }
}

/// 中身のバイトが、そのまま UTF-8 の文字列として読める型か。
fn is_plain_text(tag: u8, value: &[u8]) -> bool {
    match tag {
        // UTF8String
        0x0c => std::str::from_utf8(value).is_ok(),
        // PrintableString・IA5String（BoringSSL は ASCII でないバイトを Latin-1 として UTF-8 に直す）
        0x13 | 0x16 => value.is_ascii(),
        _ => false,
    }
}

/// 前後の空白を除き、間の空白の連なりを 1 つにし、ASCII の大文字を小文字にした値（空白は BoringSSL の
/// `OPENSSL_isspace` と同じ 6 つ。`u8::is_ascii_whitespace` は垂直タブを含まない）。
fn folded(value: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut started = false;
    let mut gap = false;
    // 空白は溜めておき、次の空白でない文字の前に 1 つだけ出す（先頭と末尾の空白は出ない）
    value
        .iter()
        .flat_map(move |&b| {
            if matches!(b, b' ' | 0x09..=0x0d) {
                gap = started;
                return [None, None];
            }
            started = true;
            [
                std::mem::take(&mut gap).then_some(b' '),
                Some(b.to_ascii_lowercase()),
            ]
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SAN の拡張だけを持つ、証明書の形の DER（署名などは無い）。`names` は (タグ, 値)
    fn cert_with_names(names: &[(u8, &[u8])]) -> Vec<u8> {
        let tlv = |tag: u8, body: &[u8]| {
            let n = body.len();
            assert!(n < 0x1_0000);
            let mut out = vec![tag];
            if n < 0x80 {
                out.push(n as u8);
            } else {
                out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
            }
            out.extend_from_slice(body);
            out
        };
        let general: Vec<u8> = names.iter().flat_map(|(t, v)| tlv(*t, v)).collect();
        let ext = tlv(
            0x30,
            &[
                tlv(0x06, &[0x55, 0x1d, 0x11]),
                tlv(0x04, &tlv(0x30, &general)),
            ]
            .concat(),
        );
        tlv(0x30, &tlv(0x30, &tlv(0xa3, &tlv(0x30, &ext))))
    }

    /// B-1244: 身元として使い、ヘッダへ書ける SAN の字面
    #[test]
    fn b1244_san_names_with_delimiters_or_non_ascii_are_refused() {
        const URI: u8 = 0x86;
        const DNS: u8 = 0x82;
        let spiffe: &[u8] = b"spiffe://cluster.local/ns/demo-1/sa/client_a.b";
        for names in [
            &[(URI, spiffe)][..],
            &[(DNS, b"a-1.example.com"), (DNS, b"*.example.com")],
            &[(DNS, b"sa.ns.serviceaccount.identity.linkerd.cluster.local")],
            &[(URI, b"urn:uuid:0d9c%3D"), (DNS, b"_x.example")],
            // IP は 16 進から作るので字面を見ない
            &[(0x87, &[10, b',', b'\r', 1])],
        ] {
            assert!(san_names_are_plain(&cert_with_names(names)), "{names:?}");
        }
        for bad in [
            b'\r', b'\n', 0, b'\t', 0x1f, 0x7f, b' ', b',', b';', b'"', b'\\', b'=', 0x80, 0xff,
        ] {
            for tag in [URI, DNS] {
                let value = [&b"spiffe://a/b"[..], &[bad], b"c"].concat();
                // 1 つ目が正しくても、後ろの 1 つで断る
                let der = cert_with_names(&[(tag, spiffe), (tag, &value)]);
                assert!(!san_names_are_plain(&der), "{tag:#x} {bad:#x}");
                let alone = cert_with_names(&[(tag, &value)]);
                assert!(!san_names_are_plain(&alone), "{tag:#x} {bad:#x}");
            }
        }
        // UTF-8 の名前も、UTF-8 でない名前（`parse_sans` は捨てる）も断る
        for value in [&"spiffe://a/é".as_bytes()[..], b"spiffe://a/\xc3"] {
            assert!(!san_names_are_plain(&cert_with_names(&[(URI, value)])));
        }
        let lossy = cert_with_names(&[(URI, b"spiffe://a/\xc3")]);
        assert_eq!(parse_sans(&lossy), Vec::new());
        // 長い形の長さの DER も同じ
        let long = vec![b'a'; 300];
        let der = cert_with_names(&[(DNS, &long)]);
        assert_eq!(parse_sans(&der).len(), 1);
        assert!(san_names_are_plain(&der));
    }

    /// B-776: 名前の緩い比べ。符号化だけの違いは同じかもしれない・違う名前は違うと言い切る・判断できないものは
    /// 同じかもしれない
    #[test]
    fn names_differing_only_in_encoding_may_match() {
        const CN: u8 = 3;
        const O: u8 = 10;
        const UTF8: u8 = 0x0c;
        const PRINTABLE: u8 = 0x13;
        const IA5: u8 = 0x16;
        const TELETEX: u8 = 0x14;
        const BMP: u8 = 0x1e;
        let tlv = |tag: u8, body: &[u8]| [&[tag, body.len() as u8][..], body].concat();
        let attr = |id: u8, tag: u8, v: &[u8]| {
            tlv(0x30, &[&[6, 3, 0x55, 4, id][..], &tlv(tag, v)].concat())
        };
        let rdn = |id: u8, tag: u8, v: &[u8]| tlv(0x31, &attr(id, tag, v));
        let cn = |tag: u8, v: &[u8]| rdn(CN, tag, v);
        let org = |v: &[u8]| rdn(O, UTF8, v);
        let two = tlv(0x31, &[attr(CN, UTF8, b"a"), attr(O, UTF8, b"b")].concat());
        let owt = tlv(0x31, &[attr(O, UTF8, b"b"), attr(CN, UTF8, b"a")].concat());
        // 長さを長い形で書いた同じ CN（BER）
        let mut long = vec![0x31, 0x81];
        long.extend_from_slice(&cn(UTF8, b"a")[1..]);
        let yes = true;
        let no = false;
        for (what, a, b, same) in [
            ("same bytes", cn(UTF8, b"a"), cn(UTF8, b"a"), yes),
            (
                "string type",
                cn(UTF8, b"Acme CA"),
                cn(PRINTABLE, b"Acme CA"),
                yes,
            ),
            ("ia5", cn(IA5, b"a"), cn(PRINTABLE, b"a"), yes),
            ("case", cn(UTF8, b"Acme CA"), cn(UTF8, b"ACME ca"), yes),
            ("outer spaces", cn(UTF8, b" a "), cn(UTF8, b"a"), yes),
            (
                "inner spaces",
                cn(UTF8, b"a b"),
                cn(UTF8, b"a \t\x0b\n b"),
                yes,
            ),
            ("only spaces", cn(UTF8, b"  "), cn(PRINTABLE, b""), yes),
            ("length form", cn(UTF8, b"a"), long, yes),
            ("inner space or none", cn(UTF8, b"a b"), cn(UTF8, b"ab"), no),
            ("other value", cn(UTF8, b"ca 1"), cn(UTF8, b"ca 2"), no),
            (
                "other value and type",
                cn(UTF8, b"ca 1"),
                cn(PRINTABLE, b"ca 2"),
                no,
            ),
            ("prefix", cn(UTF8, b"ca"), cn(UTF8, b"ca 1"), no),
            ("empty value", cn(UTF8, b""), cn(UTF8, b"a"), no),
            ("other attribute", cn(UTF8, b"a"), rdn(O, UTF8, b"a"), no),
            ("no name", Vec::new(), Vec::new(), yes),
            ("no name and one", Vec::new(), cn(UTF8, b"a"), no),
            (
                "one more level",
                cn(UTF8, b"a"),
                [cn(UTF8, b"a"), cn(UTF8, b"a")].concat(),
                no,
            ),
            (
                "second level",
                [org(b"x"), cn(UTF8, b"A")].concat(),
                [org(b"X"), cn(PRINTABLE, b"a")].concat(),
                yes,
            ),
            (
                "second level, other value",
                [org(b"x"), cn(UTF8, b"a")].concat(),
                [org(b"x"), cn(PRINTABLE, b"b")].concat(),
                no,
            ),
            (
                "order of levels",
                [org(b"x"), cn(UTF8, b"a")].concat(),
                [cn(UTF8, b"a"), org(b"x")].concat(),
                no,
            ),
            // ASCII でない UTF8String どうしはバイトで決まる（ASCII の文字だけを揃える）
            (
                "utf-8",
                cn(UTF8, "é CA".as_bytes()),
                cn(UTF8, "é  ca".as_bytes()),
                yes,
            ),
            (
                "utf-8 case",
                cn(UTF8, "é".as_bytes()),
                cn(UTF8, "É".as_bytes()),
                no,
            ),
            (
                "utf-8 and ascii",
                cn(UTF8, "é".as_bytes()),
                cn(PRINTABLE, b"e"),
                no,
            ),
            // 判断できないもの
            (
                "latin-1",
                cn(UTF8, "é".as_bytes()),
                cn(PRINTABLE, b"\xe9"),
                yes,
            ),
            ("not utf-8", cn(UTF8, b"\xe9"), cn(UTF8, b"a"), yes),
            ("teletex", cn(TELETEX, b"a"), cn(UTF8, b"b"), yes),
            ("bmp", cn(BMP, b"\0a"), cn(UTF8, b"a"), yes),
            ("two attributes", two.clone(), owt, yes),
            ("two attributes and one", two.clone(), cn(UTF8, b"a"), yes),
            (
                "two attributes, other level differs",
                [org(b"x"), two.clone()].concat(),
                [org(b"y"), two].concat(),
                no,
            ),
            (
                "unknown type, other level differs",
                [org(b"x"), cn(BMP, b"\0a")].concat(),
                [org(b"y"), cn(UTF8, b"a")].concat(),
                no,
            ),
            // 読めないもの・空の RDN は、ほかの所が違っていても言い切らない
            ("cut", cn(UTF8, b"a"), vec![0x31, 9, 0x30], yes),
            ("not a set", cn(UTF8, b"a"), tlv(0x30, b""), yes),
            (
                "empty set",
                cn(UTF8, b"a"),
                [cn(UTF8, b"a"), tlv(0x31, b"")].concat(),
                yes,
            ),
            (
                "no value",
                cn(UTF8, b"a"),
                tlv(0x31, &tlv(0x30, &[6, 1, 1])),
                yes,
            ),
            (
                "bytes after the value",
                cn(UTF8, b"a"),
                tlv(0x31, &tlv(0x30, &[6, 1, 1, 0x0c, 0, 0])),
                yes,
            ),
            (
                "cut after a difference",
                cn(UTF8, b"a"),
                [cn(UTF8, b"b"), vec![0x31]].concat(),
                yes,
            ),
        ] {
            assert_eq!(names_may_match(&a, &b), same, "{what}");
            assert_eq!(names_may_match(&b, &a), same, "{what} (swapped)");
            // 末尾のどこで切っても panic しない
            for n in 0..b.len() {
                let _ = names_may_match(&a, &b[..n]);
            }
        }
    }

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

    /// F-379: 証明書の発行者・主体・subject key id・CRL 配布点と、失効リストの発行者・時刻・authority key id・
    /// issuingDistributionPoint を読み、配布点の名前を比べる。壊れた DER・どこで切った DER でも panic しない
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
        let ca_der = ca.self_signed(&ca_key).unwrap().der().to_vec();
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

        // 証明書: 発行者（CA の主体・失効リストの発行者と同じ形）・subject key id（CA のものは失効リストの authority
        // key id と同じ）・CRL 配布点
        let plain = leaf(false, &[]);
        let with_dps = leaf(true, &[&["http://crl.test/a", "http://crl.test/b"]]);
        let p = parse_cert_crl_scope(&plain).unwrap();
        assert_eq!((p.skid, p.crldp), (None, None));
        let c = parse_cert_crl_scope(&ca_der).unwrap();
        assert_eq!((c.subject, c.skid), (p.issuer, Some(&akid[..])));
        assert_ne!(p.subject, p.issuer);
        let f = parse_cert_crl_scope(&with_dps).unwrap();
        assert_eq!(f.issuer, p.issuer);
        let dps = f.crldp.unwrap();

        // 失効リスト: 発行者・時刻・authority key id・配布点の範囲
        let complete = crl(None, (2031, 1, 1));
        assert_eq!(
            parse_crl_scope(&complete),
            Ok(CrlScope {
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
        let point = |parts: &[&[u8]]| tlv(0x30, &parts.concat());
        let full = |names: &[u8]| tlv(0xa0, &tlv(0xa0, names));
        let rdn = |cn: &[u8]| {
            let atv = tlv(0x30, &[&[6, 3, 0x55, 4, 3][..], &tlv(0x0c, cn)].concat());
            tlv(0x31, &atv)
        };
        let dir = |cns: &[&[u8]]| {
            let rdns: Vec<u8> = cns.iter().flat_map(|c| rdn(c)).collect();
            tlv(0xa4, &tlv(0x30, &rdns))
        };
        let uri = |u: &[u8]| tlv(0x86, u);
        let z_uri = uri(b"http://crl.test/z");
        let y_uri = uri(b"http://crl.test/y");
        assert_eq!(z, z_uri);
        let reasons: &[u8] = &[0x81, 0x02, 0x05, 0x60];
        // どの種類の名前も符号化の一致で比べる
        let mixed = [&z_uri[..], &dir(&[b"ca", b"p1"]), &tlv(0x82, b"crl.test")].concat();
        for (names, ok) in [
            (z_uri.clone(), true),
            (y_uri.clone(), false),
            (dir(&[b"ca", b"p1"]), true),
            (dir(&[b"CA ", b" P1"]), true),
            (dir(&[b"ca", b"p2"]), false),
            (dir(&[b"ca"]), false),
            (tlv(0xa4, &[0x30]), true),
            (tlv(0x82, b"crl.test"), true),
            (tlv(0x81, b"crl.test"), false),
            ([&y_uri[..], &dir(&[b"ca", b"p1"])].concat(), true),
        ] {
            assert_eq!(
                crldp_matches(&point(&[&full(&names)]), &mixed),
                ok,
                "{names:02x?}"
            );
        }
        // 指していないと言い切れない配布点は合うとする（rustls-webpki が権限を認めず断る）。言い切れるものは合わない
        let rel = |cn: &[u8]| {
            let set = rdn(cn);
            tlv(0xa0, &tlv(0xa1, &set[2..]))
        };
        let issuer_of = |names: &[u8]| tlv(0xa2, names);
        for (what, dp, ok) in [
            ("reasons", point(&[&full(&z_uri), reasons]), true),
            (
                "reasons, other name",
                point(&[&full(&y_uri), reasons]),
                false,
            ),
            (
                "cRLIssuer",
                point(&[&full(&z_uri), &issuer_of(&dir(&[b"x"]))]),
                true,
            ),
            (
                "cRLIssuer, other name",
                point(&[&full(&y_uri), &issuer_of(&dir(&[b"ca", b"p1"]))]),
                false,
            ),
            (
                "cRLIssuer only",
                point(&[&issuer_of(&dir(&[b"ca", b"p1"]))]),
                true,
            ),
            (
                "cRLIssuer only, other name",
                point(&[&issuer_of(&dir(&[b"ca"]))]),
                true,
            ),
            ("relative", point(&[&rel(b"p1")]), true),
            ("relative, other case", point(&[&rel(b"P1")]), true),
            ("relative, other name", point(&[&rel(b"p2")]), false),
            (
                "relative, broken",
                point(&[&tlv(0xa0, &tlv(0xa1, &[0x30]))]),
                true,
            ),
            ("no name", point(&[]), true),
            ("reasons only", point(&[reasons]), true),
            ("empty full name", point(&[&full(b"")]), true),
            ("unknown element", point(&[&full(&y_uri), &[0x84, 0]]), true),
            ("two names", point(&[&full(&z_uri), &full(&y_uri)]), true),
            ("broken name", point(&[&full(&[0x86, 9])]), true),
            ("broken point", vec![0x30, 9], true),
            ("not a sequence", vec![0x31, 0], true),
            ("empty extension", Vec::new(), true),
        ] {
            assert_eq!(crldp_matches(&dp, &mixed), ok, "{what}");
        }
        // 空の directoryName と相対の名前: 読めない・空の相対の名前なら言い切らない
        let empty_dir = [&z_uri[..], &dir(&[])].concat();
        for (dp, ok) in [(rel(b"p1"), false), (tlv(0xa0, &tlv(0xa1, b"")), true)] {
            assert_eq!(crldp_matches(&point(&[&dp]), &empty_dir), ok, "{dp:02x?}");
        }
        // issuingDistributionPoint: 配布点の名前が無い・URI が無い・発行者からの相対の名前・理由・間接・属性証明書・
        // 壊れたものは、理由を添えて断る
        let dpn = full(&z_uri);
        assert!(parse_idp(&tlv(0x30, &full(&mixed))).is_ok());
        for (bad, why) in [
            (Vec::new(), "no distribution point name"),
            (tlv(0x81, &[0xff]), "no distribution point name"),
            (full(&dir(&[b"ca", b"p1"])), "no URI name"),
            (full(b""), "no URI name"),
            (rel(b"p1"), "relative to the CRL issuer"),
            ([&dpn[..], &[0x83, 0x02, 0x05, 0x60]].concat(), "reason"),
            ([&dpn[..], &[0x84, 0x01, 0xff]].concat(), "indirect"),
            ([&dpn[..], &[0x85, 0x01, 0xff]].concat(), "attribute"),
            ([&dpn[..], &[0x81, 0x01, 0x01]].concat(), "malformed"),
            ([&dpn[..], &[0x81]].concat(), "malformed"),
            ([&dpn[..], &dpn].concat(), "malformed"),
            (full(&[&z_uri[..], &[0x86, 9]].concat()), "malformed"),
        ] {
            let e = parse_idp(&tlv(0x30, &bad)).unwrap_err();
            assert!(e.contains(why), "{bad:02x?}: {e}");
        }

        // authority key id: 鍵の印が無い（発行者とシリアルだけ）・壊れている
        assert_eq!(key_identifier(&tlv(0x30, &tlv(0x82, &[1]))), Some(None));
        assert_eq!(
            key_identifier(&tlv(0x30, &tlv(0x80, &[7, 8]))),
            Some(Some(&[7u8, 8][..]))
        );
        assert_eq!(key_identifier(&tlv(0x04, &[1])), None);
        assert_eq!(key_identifier(&[0x30, 0x02, 0x80, 0x05]), None);

        // 壊れた拡張を持つ証明書・失効リストは「拡張が無い」と読まずに断る（値の最初の要素のタグを壊す）
        let broken = |der: &[u8], oid: [u8; 3]| {
            let mut d = der.to_vec();
            // OID の 3 バイト・OCTET STRING のタグと長さの後ろ
            let i = d.windows(3).position(|w| w == oid).unwrap() + 5;
            assert!(matches!(d[i], 0x30 | 0x04));
            d[i] = 0x31;
            d
        };
        assert_eq!(parse_cert_crl_scope(&broken(&ca_der, OID_SKID)), None);
        assert_eq!(parse_cert_crl_scope(&broken(&with_dps, OID_CRLDP)), None);
        assert_eq!(
            parse_crl_scope(&broken(&complete, OID_AKID)),
            Err("malformed authority key identifier")
        );
        // nextUpdate の無い失効リスト（UTCTime のタグを壊す。2 つ目の時刻）
        let mut d = complete.clone();
        let mut times = (0..d.len() - 1).filter(|&i| d[i..i + 2] == [0x17, 0x0d]);
        let i = times.nth(1).unwrap();
        d[i] = 0x04;
        assert_eq!(
            parse_crl_scope(&d),
            Err("nextUpdate is missing or unreadable")
        );

        // 壊れた DER・どこで切っても panic せず、切った DER は読めない
        assert_eq!(parse_cert_crl_scope(b""), None);
        assert_eq!(
            parse_crl_scope(&[0x30, 0x03, 0x30, 0x01, 0x00]),
            Err(MALFORMED)
        );
        for der in [&plain, &with_dps, &two, &ca_der] {
            for n in 0..der.len() {
                assert_eq!(parse_cert_crl_scope(&der[..n]), None);
            }
        }
        for der in [&complete, &part, &other] {
            for n in 0..der.len() {
                assert!(parse_crl_scope(&der[..n]).is_err());
            }
        }
        for n in 0..dps.len() {
            let _ = crldp_matches(&dps[..n], names);
        }
    }

    /// 証明書の notBefore・notAfter（UTCTime と GeneralizedTime）と、途中で切れた DER（F-390）
    #[test]
    fn certificate_validity_is_read() {
        let mut p = rcgen::CertificateParams::new(vec!["validity.test".to_string()]).unwrap();
        p.not_before = rcgen::date_time_ymd(2030, 1, 2);
        p.not_after = rcgen::date_time_ymd(2060, 3, 4);
        let der = p
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap()
            .der()
            .to_vec();
        assert_eq!(parse_not_before(&der), Some(1_893_542_400));
        assert_eq!(parse_not_after(&der), Some(2_845_584_000));
        for n in 0..der.len() {
            assert_eq!(parse_not_before(&der[..n]), None);
            assert_eq!(parse_not_after(&der[..n]), None);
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
