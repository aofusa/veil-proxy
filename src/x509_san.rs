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

/// 失効リストが配布点で分けた一部か（F-377）: crlExtensions（TBSCertList の最後の `[0] EXPLICIT`）に
/// issuingDistributionPoint（2.5.29.28）があり、その最初の要素が distributionPoint（`[0]`）なら真。拡張を読めない
/// （DER が壊れている）失効リストも真にする（後ろへ並べる。検証器の組み立てが拒否する）。拡張の無い失効リスト・
/// 配布点の名前の無い issuingDistributionPoint は偽（発行者の全部の証明書の失効リスト）。
pub fn parse_crl_partitioned(crl: &[u8]) -> bool {
    let Some(fields) = tbs_fields(crl) else {
        return true;
    };
    let start = usize::from(fields.first().map(|f| f.0) == Some(0x02));
    // thisUpdate の後ろ（nextUpdate・revokedCertificates・crlExtensions）の `[0]` が crlExtensions
    let Some((_, wrap)) = fields.iter().skip(start + 3).find(|(t, _)| *t == 0xa0) else {
        return false;
    };
    let Some((0x30, exts, &[])) = der_next(wrap) else {
        return true;
    };
    let mut rest = exts;
    while !rest.is_empty() {
        let Some((0x30, ext, r)) = der_next(rest) else {
            return true;
        };
        rest = r;
        let Some((0x06, oid, mut after)) = der_next(ext) else {
            return true;
        };
        // critical（BOOLEAN）を飛ばす
        if let Some((0x01, _, r2)) = der_next(after) {
            after = r2;
        }
        let Some((0x04, octets, &[])) = der_next(after) else {
            return true;
        };
        if oid != [0x55, 0x1d, 0x1c] {
            continue;
        }
        let Some((0x30, idp, &[])) = der_next(octets) else {
            return true;
        };
        if idp.is_empty() {
            return false;
        }
        return match der_next(idp) {
            Some((tag, _, _)) => tag == 0xa0,
            None => true,
        };
    }
    false
}

/// 失効リストの発行者（Name の DER の中身。比べるため）。
pub fn parse_crl_issuer(crl: &[u8]) -> Option<&[u8]> {
    let fields = tbs_fields(crl)?;
    let start = usize::from(fields.first().map(|f| f.0) == Some(0x02));
    fields.get(start + 1).map(|f| f.1)
}

/// Name（DER の中身）の最初の commonName（2.5.4.3）。ログの表示用。
pub fn name_common_name(name: &[u8]) -> Option<String> {
    let mut rest = name;
    while let Some((0x31, rdn, r)) = der_next(rest) {
        rest = r;
        let mut set = rdn;
        while let Some((0x30, atv, r2)) = der_next(set) {
            set = r2;
            let Some((0x06, oid, after)) = der_next(atv) else {
                continue;
            };
            if oid != [0x55, 0x04, 0x03] {
                continue;
            }
            if let Some((0x0c | 0x13 | 0x16, v, _)) = der_next(after) {
                return std::str::from_utf8(v).ok().map(str::to_string);
            }
        }
    }
    None
}

/// ログに出す名前: 制御の文字（`\r`・`\n`・`\t`・ESC・DEL・U+0080〜U+009F）を `?` に替え、64 文字を超えれば 64 文字で切って
/// `...` を足す。失効リストの発行者の名前は置いたファイル・xDS のインラインの中身から来るので、改行・端末の制御・長い値で
/// ログの行を壊さない・溢れさせない。
pub fn log_label(s: &str) -> String {
    const MAX: usize = 64;
    let mut out = String::with_capacity(s.len().min(MAX * 4 + 3));
    for (i, c) in s.chars().enumerate() {
        if i == MAX {
            out.push_str("...");
            break;
        }
        out.push(if c.is_control() { '?' } else { c });
    }
    out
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
        crl_der_with("crl-test-ca", this_update, None)
    }

    /// 発行者の commonName・thisUpdate・issuingDistributionPoint の配布点（URI）を指定した失効リスト（DER）。
    fn crl_der_with(cn: &str, this_update: (i32, u8, u8), idp: Option<&str>) -> Vec<u8> {
        use rcgen::{
            date_time_ymd, CertificateParams, CertificateRevocationListParams,
            CrlDistributionPoint, CrlIssuingDistributionPoint, DistinguishedName, DnType, IsCa,
            Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose, SerialNumber,
        };
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, "veil-test");
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().unwrap();
        let (y, m, d) = this_update;
        CertificateRevocationListParams {
            this_update: date_time_ymd(y, m, d),
            next_update: date_time_ymd(4000, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: idp.map(|u| CrlIssuingDistributionPoint {
                distribution_point: CrlDistributionPoint {
                    uris: vec![u.to_string()],
                },
                scope: None,
            }),
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&Issuer::from_params(&params, &key))
        .unwrap()
        .der()
        .to_vec()
    }

    /// 配布点で分けた失効リスト（issuingDistributionPoint の distributionPoint）か・発行者・commonName（F-377 の
    /// 並べ替えの鍵と警告）。壊れた DER と、正しい DER のどこで切っても panic しない（分けたものとして扱う）
    #[test]
    fn crl_partition_and_issuer_are_read() {
        let complete = crl_der_with("crl-part-ca", (2030, 1, 2), None);
        let scoped = crl_der_with("crl-part-ca", (2030, 1, 2), Some("http://crl.test/p1"));
        assert!(!parse_crl_partitioned(&complete));
        assert!(parse_crl_partitioned(&scoped));
        assert!(parse_crl_partitioned(b""));
        assert!(parse_crl_partitioned(&[0x30, 0x03, 0x30, 0x01, 0x00]));
        for der in [&complete, &scoped] {
            for n in 0..der.len() {
                let _ = parse_crl_partitioned(&der[..n]);
                let _ = parse_crl_issuer(&der[..n]).map(name_common_name);
            }
        }
        let issuer = parse_crl_issuer(&scoped).unwrap();
        assert_eq!(parse_crl_issuer(&complete), Some(issuer));
        assert_eq!(name_common_name(issuer).as_deref(), Some("crl-part-ca"));
        let other = crl_der_with("crl-part-other", (2030, 1, 2), None);
        assert_ne!(parse_crl_issuer(&other), Some(issuer));
        // ログの表示（警告の発行者の名前）: 制御の文字は `?`、64 文字を超えれば切って `...`
        let hostile = format!("evil\n\u{1b}[31m{}", "x".repeat(80));
        let der = crl_der_with(&hostile, (2030, 1, 2), None);
        let raw = name_common_name(parse_crl_issuer(&der).unwrap()).unwrap();
        assert_eq!(raw, hostile);
        assert_eq!(log_label(&raw), format!("evil??[31m{}...", "x".repeat(54)));
        assert_eq!(
            log_label("a\r\tb\u{7f}\u{80}\u{9f}c\u{a0}"),
            "a??b???c\u{a0}"
        );
        assert_eq!(log_label(&"y".repeat(64)), "y".repeat(64));
        assert_eq!(log_label(""), "");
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
