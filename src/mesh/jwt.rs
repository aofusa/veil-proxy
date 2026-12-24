//! JWT の検証（F-220。Envoy の `jwt_authn` フィルタ＝Istio の RequestAuthentication）。
//!
//! istiod は JWKS を取得してインラインで渡す（`local_jwks.inline_string`）ので、ここでは取りに行かない。
//! 検証できたトークンの payload は RBAC のメタデータ（`envoy.filters.http.jwt_authn` の `payload`）になる。
//! 署名の検証は aws-lc（RS256/384/512・PS256/384/512・ES256/384）。

use super::xds::proto::{self as p};
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// proto（envoy.extensions.filters.http.jwt_authn.v3）
// ---------------------------------------------------------------------------

pub const T_JWT: &str =
    "type.googleapis.com/envoy.extensions.filters.http.jwt_authn.v3.JwtAuthentication";

#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtAuthentication {
    #[prost(map = "string, message", tag = "1")]
    pub providers: HashMap<String, JwtProviderProto>,
    #[prost(message, repeated, tag = "2")]
    pub rules: Vec<RequirementRule>,
    #[prost(bool, tag = "4")]
    pub bypass_cors_preflight: bool,
    #[prost(map = "string, message", tag = "5")]
    pub requirement_map: HashMap<String, JwtRequirement>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtProviderProto {
    #[prost(string, tag = "1")]
    pub issuer: String,
    #[prost(string, repeated, tag = "2")]
    pub audiences: Vec<String>,
    #[prost(bool, tag = "20")]
    pub require_expiration: bool,
    #[prost(bool, tag = "5")]
    pub forward: bool,
    #[prost(message, repeated, tag = "6")]
    pub from_headers: Vec<JwtHeader>,
    #[prost(string, repeated, tag = "7")]
    pub from_params: Vec<String>,
    #[prost(string, repeated, tag = "13")]
    pub from_cookies: Vec<String>,
    #[prost(string, tag = "8")]
    pub forward_payload_header: String,
    #[prost(bool, tag = "11")]
    pub pad_forward_payload_header: bool,
    #[prost(string, tag = "9")]
    pub payload_in_metadata: String,
    #[prost(message, optional, tag = "18")]
    pub normalize_payload_in_metadata: Option<NormalizePayload>,
    #[prost(uint32, tag = "10")]
    pub clock_skew_seconds: u32,
    #[prost(message, repeated, tag = "15")]
    pub claim_to_headers: Vec<JwtClaimToHeader>,
    #[prost(message, optional, tag = "4")]
    pub local_jwks: Option<p::DataSource>,
    #[prost(message, optional, tag = "3")]
    pub remote_jwks: Option<p::Empty>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct NormalizePayload {
    #[prost(string, repeated, tag = "1")]
    pub space_delimited_claims: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtHeader {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub value_prefix: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtClaimToHeader {
    #[prost(string, tag = "1")]
    pub header_name: String,
    #[prost(string, tag = "2")]
    pub claim_name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RequirementRule {
    #[prost(message, optional, tag = "1")]
    pub r#match: Option<p::RouteMatch>,
    #[prost(message, optional, tag = "2")]
    pub requires: Option<JwtRequirement>,
    #[prost(string, tag = "3")]
    pub requirement_name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtRequirement {
    #[prost(oneof = "jwt_requirement::Type", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub r#type: Option<jwt_requirement::Type>,
}

pub mod jwt_requirement {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProviderWithAudiences {
        #[prost(string, tag = "1")]
        pub provider_name: String,
        #[prost(string, repeated, tag = "2")]
        pub audiences: Vec<String>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct List {
        #[prost(message, repeated, tag = "1")]
        pub requirements: Vec<super::JwtRequirement>,
    }
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Type {
        #[prost(string, tag = "1")]
        ProviderName(String),
        #[prost(message, tag = "2")]
        ProviderAndAudiences(ProviderWithAudiences),
        #[prost(message, tag = "3")]
        RequiresAny(List),
        #[prost(message, tag = "4")]
        RequiresAll(List),
        #[prost(message, tag = "5")]
        AllowMissingOrFailed(super::p::Empty),
        #[prost(message, tag = "6")]
        AllowMissing(super::p::Empty),
        /// 署名を確かめずに claim をヘッダへ出す要件。受けない（[`super::translate`]）
        #[prost(message, tag = "7")]
        ExtractOnlyWithoutValidation(super::p::Empty),
    }
}

// ---------------------------------------------------------------------------
// モデル
// ---------------------------------------------------------------------------

pub use crate::jwt_verify::{Jwk, Key};

#[derive(Debug)]
pub struct Provider {
    pub name: String,
    pub issuer: String,
    pub audiences: Vec<String>,
    pub require_expiration: bool,
    pub forward: bool,
    /// (小文字のヘッダ名, 接頭辞)
    pub from_headers: Vec<(String, String)>,
    pub from_params: Vec<String>,
    /// B-314: Cookie から取る名前（Envoy の `from_cookies`）
    pub from_cookies: Vec<String>,
    pub payload_in_metadata: String,
    pub space_delimited: Vec<String>,
    pub clock_skew: u64,
    /// 検証した payload（トークンの base64url のまま）を付けるヘッダ（小文字）と、`=` で詰めるか
    pub payload_header: Option<(Bytes, bool)>,
    /// (小文字のヘッダ名, claim の名前。入れ子は `.` で区切る)
    pub claim_to_headers: Vec<(Bytes, String)>,
    pub keys: Vec<Jwk>,
}

#[derive(Debug, Clone)]
pub enum Requirement {
    Provider(String, Vec<String>),
    Any(Vec<Requirement>),
    All(Vec<Requirement>),
    AllowMissing,
    AllowMissingOrFailed,
}

#[derive(Debug)]
pub struct JwtCfg {
    pub providers: HashMap<String, Arc<Provider>>,
    /// (パスの接頭辞, 要件)。先に一致したものを使う
    pub rules: Vec<(super::model::PathMatch, Requirement)>,
    pub bypass_cors_preflight: bool,
    /// B-1020: 全プロバイダの出力ヘッダの名前（payload と claim。小文字・重複なし）。検証した値だけを載せる名前なので、
    /// このフィルタを通る要求からは、規則・トークンの有無・検証の成否によらずクライアントの値を消す（[`JwtCfg::apply_headers`]）
    pub output_headers: Vec<Bytes>,
}

impl JwtCfg {
    /// 出力ヘッダの名前のクライアントの値を消し、検証した値を付ける（B-1020）。
    ///
    /// フィルタの段で要求のヘッダそのものを直す。後ろの RBAC・Wasm のフィルタ・ルートの照合・ミラーも、クライアントの
    /// 偽の値を見ない（以前は上流へ送る直前に、claim が在った名前だけを消していた）。
    pub fn apply_headers(&self, headers: &mut Vec<(Bytes, Bytes)>, add: Vec<(Bytes, Bytes)>) {
        if self.output_headers.is_empty() {
            return;
        }
        headers.retain(|(k, _)| {
            !self
                .output_headers
                .iter()
                .any(|o| k.eq_ignore_ascii_case(o))
        });
        headers.extend(add);
    }
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    super::httpcore::base64_decode(s.as_bytes())
}

fn parse_jwks(text: &str) -> Vec<Jwk> {
    crate::jwt_verify::parse_jwks(text)
}

fn requirement(r: &JwtRequirement) -> Result<Requirement, String> {
    use jwt_requirement::Type as T;
    Ok(match &r.r#type {
        Some(T::ProviderName(n)) => Requirement::Provider(n.clone(), Vec::new()),
        Some(T::ProviderAndAudiences(pa)) => {
            Requirement::Provider(pa.provider_name.clone(), pa.audiences.clone())
        }
        Some(T::RequiresAny(l)) => Requirement::Any(
            l.requirements
                .iter()
                .map(requirement)
                .collect::<Result<_, _>>()?,
        ),
        Some(T::RequiresAll(l)) => Requirement::All(
            l.requirements
                .iter()
                .map(requirement)
                .collect::<Result<_, _>>()?,
        ),
        Some(T::AllowMissingOrFailed(_)) => Requirement::AllowMissingOrFailed,
        Some(T::AllowMissing(_)) => Requirement::AllowMissing,
        // 署名を確かめない claim を、検証した値と同じ名前のヘッダへ出す要件は受けない（NACK）
        Some(T::ExtractOnlyWithoutValidation(_)) => {
            return Err("jwt requirement extract_only_without_validation is not supported".into())
        }
        None => Requirement::AllowMissingOrFailed,
    })
}

/// 出力ヘッダの名前を確かめて小文字にし、`all` に（重複なしで）足す。ヘッダの名前でない物・要求の区切りや接続に関わる名前は
/// 断る（NACK。クライアントの値を消す対象なので、`host`・`content-length` 等を許すと要求が壊れる）
fn output_header(provider: &str, name: &str, all: &mut Vec<Bytes>) -> Result<Bytes, String> {
    let n = name.to_ascii_lowercase();
    if !crate::http_utils::is_valid_header_name(n.as_bytes())
        || n == "host"
        || n == "content-length"
        || super::httpcore::is_hop_by_hop(n.as_bytes())
    {
        return Err(format!(
            "jwt provider {provider}: {name:?} cannot be used as an output header"
        ));
    }
    let n = Bytes::from(n);
    if !all.contains(&n) {
        all.push(n.clone());
    }
    Ok(n)
}

/// xDS の `JwtAuthentication` を変換する。
pub fn translate(any: &p::Any) -> Result<JwtCfg, String> {
    let ja: JwtAuthentication = p::decode_any(any, T_JWT).ok_or("invalid JwtAuthentication")?;
    let mut providers = HashMap::new();
    let mut output_headers = Vec::new();
    for (name, pp) in &ja.providers {
        if pp.remote_jwks.is_some() {
            return Err(format!(
                "jwt provider {}: remote_jwks is not supported (istiod inlines JWKS)",
                name
            ));
        }
        let jwks = pp
            .local_jwks
            .as_ref()
            .and_then(|d| d.inline())
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let mut from_headers: Vec<(String, String)> = pp
            .from_headers
            .iter()
            .map(|h| (h.name.to_ascii_lowercase(), h.value_prefix.clone()))
            .collect();
        let mut from_params = pp.from_params.clone();
        if from_headers.is_empty() && from_params.is_empty() && pp.from_cookies.is_empty() {
            from_headers.push(("authorization".into(), "Bearer ".into()));
            from_params.push("access_token".into());
        }
        let payload_header = if pp.forward_payload_header.is_empty() {
            None
        } else {
            let h = output_header(name, &pp.forward_payload_header, &mut output_headers)?;
            Some((h, pp.pad_forward_payload_header))
        };
        let mut claim_to_headers = Vec::with_capacity(pp.claim_to_headers.len());
        for c in &pp.claim_to_headers {
            if c.claim_name.is_empty() {
                return Err(format!(
                    "jwt provider {}: claim_to_headers without a claim name",
                    name
                ));
            }
            claim_to_headers.push((
                output_header(name, &c.header_name, &mut output_headers)?,
                c.claim_name.clone(),
            ));
        }
        providers.insert(
            name.clone(),
            Arc::new(Provider {
                name: name.clone(),
                issuer: pp.issuer.clone(),
                audiences: pp.audiences.clone(),
                require_expiration: pp.require_expiration,
                forward: pp.forward,
                from_headers,
                from_params,
                from_cookies: pp.from_cookies.clone(),
                payload_in_metadata: pp.payload_in_metadata.clone(),
                space_delimited: pp
                    .normalize_payload_in_metadata
                    .as_ref()
                    .map(|n| n.space_delimited_claims.clone())
                    .unwrap_or_default(),
                clock_skew: if pp.clock_skew_seconds == 0 {
                    60
                } else {
                    pp.clock_skew_seconds as u64
                },
                payload_header,
                claim_to_headers,
                keys: parse_jwks(&jwks),
            }),
        );
    }
    let mut rules = Vec::new();
    for r in &ja.rules {
        let path = match r.r#match.as_ref().and_then(|m| m.path_specifier.as_ref()) {
            Some(p::route_match::PathSpecifier::Prefix(s)) if s.is_empty() || s == "/" => {
                super::model::PathMatch::Any
            }
            Some(p::route_match::PathSpecifier::Prefix(s)) => {
                super::model::PathMatch::Prefix(s.clone())
            }
            Some(p::route_match::PathSpecifier::Path(s)) => {
                super::model::PathMatch::Exact(s.clone())
            }
            Some(p::route_match::PathSpecifier::SafeRegex(re)) => super::model::PathMatch::Regex(
                regex::Regex::new(&re.regex).map_err(|e| format!("jwt rule regex: {e}"))?,
            ),
            _ => super::model::PathMatch::Any,
        };
        let req = match (&r.requires, r.requirement_name.as_str()) {
            (Some(rq), _) => requirement(rq)?,
            (None, "") => Requirement::AllowMissingOrFailed,
            (None, name) => requirement(
                ja.requirement_map
                    .get(name)
                    .ok_or_else(|| format!("unknown requirement {}", name))?,
            )?,
        };
        rules.push((path, req));
    }
    Ok(JwtCfg {
        providers,
        rules,
        bypass_cors_preflight: ja.bypass_cors_preflight,
        output_headers,
    })
}

// ---------------------------------------------------------------------------
// 検証
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    Missing,
    Invalid,
}

/// 検証の結果（RBAC のメタデータと、要求ヘッダの変更）。
#[derive(Default)]
pub struct JwtOutcome {
    /// (メタデータのキー, payload)
    pub payloads: Vec<(String, serde_json::Value)>,
    /// 上流へ渡さないトークンのヘッダ
    pub remove_headers: Vec<Bytes>,
    /// 検証した値のヘッダ（名前は [`JwtCfg::output_headers`] のどれか。1 つの名前に 1 つ）。[`JwtCfg::apply_headers`] が付ける
    pub add_headers: Vec<(Bytes, Bytes)>,
}

impl JwtOutcome {
    /// 同じ名前は後の値で置き換える（アプリへ届く値を 1 つにする）
    fn add_header(&mut self, name: &Bytes, value: Bytes) {
        match self.add_headers.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => *v = value,
            None => self.add_headers.push((name.clone(), value)),
        }
    }
}

/// 検証したトークンの payload の部分を、base64url のままヘッダの値にする（`pad` なら 4 の倍数まで `=` を足す）。詰めないときは
/// トークンの切り出しで、写さない。base64url の文字でない物を含むトークンは付けない（[`b64url`] は空白・`=` 等も読む）
fn payload_value(token: String, pad: bool) -> Option<Bytes> {
    let start = memchr::memchr(b'.', token.as_bytes())? + 1;
    let end = start + memchr::memchr(b'.', &token.as_bytes()[start..])?;
    let seg = &token.as_bytes()[start..end];
    if !seg
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let fill = seg.len().wrapping_neg() % 4;
    if !pad || fill == 0 {
        return Some(Bytes::from(token).slice(start..end));
    }
    let mut v = Vec::with_capacity(seg.len() + fill);
    v.extend_from_slice(seg);
    v.resize(seg.len() + fill, b'=');
    Some(Bytes::from(v))
}

/// claim の値をヘッダの値にする。文字列・数・真偽値だけ（配列・オブジェクト・null は付けない）。`name` は、まず最上位の
/// 名前そのもの（URL の形の claim は `.` を含む）、無ければ `.` 区切りの入れ子として引く
fn claim_value(payload: &serde_json::Value, name: &str) -> Option<Bytes> {
    use serde_json::Value as V;
    let v = payload
        .get(name)
        .or_else(|| name.split('.').try_fold(payload, |v, k| v.get(k)))?;
    match v {
        // B-314: クレームの文字列は JSON のエスケープで CR・LF・NUL を含み得る。そのまま上流の HTTP/1.1 のヘッダに書くと
        // ヘッダ・要求の注入になるので、フィールド値として正しくない値は付けない
        V::String(s) => crate::http_utils::is_valid_h2_field_value(s.as_bytes())
            .then(|| Bytes::copy_from_slice(s.as_bytes())),
        V::Number(n) => Some(Bytes::from(n.to_string())),
        V::Bool(true) => Some(Bytes::from_static(b"true")),
        V::Bool(false) => Some(Bytes::from_static(b"false")),
        V::Null | V::Array(_) | V::Object(_) => None,
    }
}

/// 空白区切りの文字列の claim（`scope` など）を配列にする（RBAC のメタデータだけ。ヘッダへ出す値は元のまま）
fn split_space_delimited(prov: &Provider, payload: &mut serde_json::Value) {
    for c in &prov.space_delimited {
        if let Some(serde_json::Value::String(s)) = payload.get(c).cloned() {
            payload[c] = serde_json::Value::Array(
                s.split(' ')
                    .filter(|x| !x.is_empty())
                    .map(|x| serde_json::Value::String(x.into()))
                    .collect(),
            );
        }
    }
}

fn token_from(
    prov: &Provider,
    header: &dyn Fn(&str) -> Option<Bytes>,
    query: &[u8],
) -> Option<(String, Option<Bytes>)> {
    for (name, prefix) in &prov.from_headers {
        if let Some(v) = header(name) {
            // B-314: 接頭辞はバイト列で比べる。文字列にしてから `s[..prefix.len()]` で切ると、その位置に
            // 多バイト文字がまたがる値（`Bearer` の途中に UTF-8 を置いた Authorization）で panic し、
            // ワーカーごと落ちていた
            let p = prefix.as_bytes();
            let rest = if p.is_empty() {
                Some(&v[..])
            } else if v.len() >= p.len() && v[..p.len()].eq_ignore_ascii_case(p) {
                Some(&v[p.len()..])
            } else {
                None
            };
            if let Some(rest) = rest {
                let t = String::from_utf8_lossy(rest).trim().to_string();
                if !t.is_empty() {
                    return Some((t, Some(Bytes::from(name.clone()))));
                }
            }
        }
    }
    for param in &prov.from_params {
        if let Some(v) = super::model::query_value(query, param.as_bytes()) {
            if !v.is_empty() {
                return Some((String::from_utf8_lossy(v).into_owned(), None));
            }
        }
    }
    // B-314: `from_cookies` を読んでいなかった（Cookie だけのプロバイダではトークンが「無い」扱いになり、
    // `allow_missing` と組むと偽造・期限切れのトークンでも検証されずに通っていた）
    if !prov.from_cookies.is_empty() {
        if let Some(c) = header("cookie") {
            for name in &prov.from_cookies {
                if let Some(v) = cookie_value(&c, name.as_bytes()) {
                    if !v.is_empty() {
                        return Some((String::from_utf8_lossy(v).into_owned(), None));
                    }
                }
            }
        }
    }
    None
}

/// `Cookie: a=b; c=d` から名前の一致する最初の値を取る（名前は大文字小文字を区別する。RFC 6265）
fn cookie_value<'a>(header: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    header.split(|&b| b == b';').find_map(|pair| {
        let pair = pair.trim_ascii();
        let eq = pair.iter().position(|&b| b == b'=')?;
        if pair[..eq].trim_ascii() == name {
            let v = pair[eq + 1..].trim_ascii();
            // 引用符で囲んだ値（RFC 6265 の cookie-value）は外す
            Some(
                v.strip_prefix(b"\"")
                    .and_then(|x| x.strip_suffix(b"\""))
                    .unwrap_or(v),
            )
        } else {
            None
        }
    })
}

fn verify_sig(alg: &str, key: &Key, msg: &[u8], sig: &[u8]) -> bool {
    crate::jwt_verify::verify_sig(alg, key, msg, sig)
}

/// トークンを検証して payload を返す。
pub fn verify_token(
    prov: &Provider,
    token: &str,
    audiences: &[String],
    now: u64,
) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let (h, pl, sg) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header: serde_json::Value = serde_json::from_slice(&b64url(h)?).ok()?;
    let payload: serde_json::Value = serde_json::from_slice(&b64url(pl)?).ok()?;
    let sig = b64url(sg)?;
    let alg = header.get("alg")?.as_str()?;
    let kid = header.get("kid").and_then(|k| k.as_str());
    let msg = &token.as_bytes()[..h.len() + 1 + pl.len()];
    let ok = prov.keys.iter().any(|k| {
        let kid_ok = match (kid, &k.kid) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let alg_ok = k.alg.as_deref().is_none_or(|a| a == alg);
        kid_ok && alg_ok && verify_sig(alg, &k.key, msg, &sig)
    });
    if !ok {
        return None;
    }
    if !prov.issuer.is_empty()
        && payload.get("iss").and_then(|i| i.as_str()) != Some(prov.issuer.as_str())
    {
        return None;
    }
    // B-374: TOML の `[route.jwt]` と同じ規則（小数の NumericDate は読み、数でない・負の `exp`・`nbf` は拒否する。
    // 以前は `as_u64` が None を返すと `exp` が無いのと同じに扱い、期限の無いトークンとして通していた）
    if !crate::jwt_verify::times_ok(&payload, now, prov.clock_skew, prov.require_expiration) {
        return None;
    }
    let want: &[String] = if audiences.is_empty() {
        &prov.audiences
    } else {
        audiences
    };
    if !want.is_empty() {
        let aud_ok = match payload.get("aud") {
            Some(serde_json::Value::String(a)) => want.iter().any(|w| w == a),
            Some(serde_json::Value::Array(a)) => a
                .iter()
                .any(|x| x.as_str().is_some_and(|s| want.iter().any(|w| w == s))),
            _ => false,
        };
        if !aud_ok {
            return None;
        }
    }
    Some(payload)
}

fn eval(
    cfg: &JwtCfg,
    r: &Requirement,
    header: &dyn Fn(&str) -> Option<Bytes>,
    query: &[u8],
    now: u64,
    out: &mut JwtOutcome,
) -> Result<(), Fail> {
    match r {
        Requirement::AllowMissingOrFailed => {
            // 検証できるものは検証してメタデータにする（失敗は無視）
            for prov in cfg.providers.values() {
                let _ = eval(
                    cfg,
                    &Requirement::Provider(prov.name.clone(), Vec::new()),
                    header,
                    query,
                    now,
                    out,
                );
            }
            Ok(())
        }
        Requirement::AllowMissing => {
            let any_token = cfg
                .providers
                .values()
                .any(|p| token_from(p, header, query).is_some());
            if any_token {
                Err(Fail::Invalid)
            } else {
                Ok(())
            }
        }
        Requirement::Provider(name, auds) => {
            let prov = cfg.providers.get(name).ok_or(Fail::Invalid)?;
            let (tok, hdr) = token_from(prov, header, query).ok_or(Fail::Missing)?;
            let mut payload = verify_token(prov, &tok, auds, now).ok_or(Fail::Invalid)?;
            if !prov.forward {
                if let Some(h) = hdr {
                    // 出力ヘッダと同じ名前なら、トークンは `apply_headers` が消す（上流へ送る段で消すと、付けた値まで消える）
                    if !cfg.output_headers.contains(&h) {
                        out.remove_headers.push(h);
                    }
                }
            }
            if let Some((h, pad)) = &prov.payload_header {
                if let Some(v) = payload_value(tok, *pad) {
                    out.add_header(h, v);
                }
            }
            for (h, claim) in &prov.claim_to_headers {
                if let Some(v) = claim_value(&payload, claim) {
                    out.add_header(h, v);
                }
            }
            split_space_delimited(prov, &mut payload);
            let key = if prov.payload_in_metadata.is_empty() {
                prov.issuer.clone()
            } else {
                prov.payload_in_metadata.clone()
            };
            out.payloads.push((key, payload));
            Ok(())
        }
        Requirement::Any(list) => {
            let mut last = Fail::Missing;
            for x in list {
                match eval(cfg, x, header, query, now, out) {
                    Ok(()) => return Ok(()),
                    Err(Fail::Invalid) => last = Fail::Invalid,
                    Err(Fail::Missing) => {}
                }
            }
            Err(last)
        }
        Requirement::All(list) => {
            for x in list {
                eval(cfg, x, header, query, now, out)?;
            }
            Ok(())
        }
    }
}

/// 要求を検証する。失敗は (ステータス, 本文)。
pub fn authenticate(
    cfg: &JwtCfg,
    method: &[u8],
    path: &[u8],
    header: &dyn Fn(&str) -> Option<Bytes>,
) -> Result<JwtOutcome, (u16, &'static str)> {
    let mut out = JwtOutcome::default();
    if cfg.bypass_cors_preflight && method == b"OPTIONS" && header("origin").is_some() {
        return Ok(out);
    }
    let (p, q) = match memchr::memchr(b'?', path) {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (path, &b""[..]),
    };
    let rule = cfg.rules.iter().find(|(m, _)| match m {
        super::model::PathMatch::Any => true,
        super::model::PathMatch::Prefix(x) => p.starts_with(x.as_bytes()),
        super::model::PathMatch::Exact(x) => p == x.as_bytes(),
        super::model::PathMatch::Separated(x) => p.starts_with(x.as_bytes()),
        super::model::PathMatch::Regex(re) => std::str::from_utf8(p).is_ok_and(|s| re.is_match(s)),
        super::model::PathMatch::Connect => method == b"CONNECT",
    });
    let Some((_, req)) = rule else { return Ok(out) };
    let now = super::httpcore::unix_secs();
    match eval(cfg, req, header, q, now, &mut out) {
        Ok(()) => Ok(out),
        Err(Fail::Missing) => Err((401, "Jwt is missing")),
        Err(Fail::Invalid) => Err((401, "Jwt verification fails")),
    }
}

/// payload から RBAC のメタデータの値を取り出す（`path` は ["payload", "iss"] のような列）。
pub fn lookup<'a>(
    payloads: &'a [(String, serde_json::Value)],
    path: &[String],
) -> Option<&'a serde_json::Value> {
    let (first, rest) = path.split_first()?;
    let mut v = &payloads.iter().find(|(k, _)| k == first)?.1;
    for k in rest {
        v = v.get(k)?;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Istio の security/tools/jwt/samples の鍵（jwks.json）と groups-scope.jwt（groups: [group1, group2]）
    const JWKS: &str = r#"{ "keys":[ {"e":"AQAB","kid":"DHFbpoIUqrY8t2zpA2qXfCmr5VO5ZEr4RzHU_-envvQ","kty":"RSA","n":"xAE7eB6qugXyCAG3yhh7pkDkT65pHymX-P7KfIupjf59vsdo91bSP9C8H07pSAGQO1MV_xFj9VswgsCg4R6otmg5PV2He95lZdHtOcU5DXIg_pbhLdKXbi66GlVeK6ABZOUW3WYtnNHD-91gVuoeJT_DwtGGcp4ignkgXfkiEm4sw-4sfb4qdt5oLbyVpmW6x9cfa7vs2WTfURiCrBoUqgBo_-4WTiULmmHSGZHOjzwa8WtrtOQGsAFjIbno85jp6MnGGGZPYZbDAa_b3y5u-YpW7ypZrvD8BgtKVjgtQgZhLAGezMt0ua3DRrWnKqTZ0BJ_EyxOGuHJrLsn00fnMQ"}]}"#;
    const TOKEN_GROUP: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6IkRIRmJwb0lVcXJZOHQyenBBMnFYZkNtcjVWTzVaRXI0UnpIVV8tZW52dlEiLCJ0eXAiOiJKV1QifQ.eyJleHAiOjM1MzczOTExMDQsImdyb3VwcyI6WyJncm91cDEiLCJncm91cDIiXSwiaWF0IjoxNTM3MzkxMTA0LCJpc3MiOiJ0ZXN0aW5nQHNlY3VyZS5pc3Rpby5pbyIsInNjb3BlIjpbInNjb3BlMSIsInNjb3BlMiJdLCJzdWIiOiJ0ZXN0aW5nQHNlY3VyZS5pc3Rpby5pbyJ9.EdJnEZSH6X8hcyEii7c8H5lnhgjB5dwo07M5oheC8Xz8mOllyg--AHCFWHybM48reunF--oGaG6IXVngCEpVF0_P5DwsUoBgpPmK1JOaKN6_pe9sh0ZwTtdgK_RP01PuI7kUdbOTlkuUi2AO-qUyOm7Art2POzo36DLQlUXv8Ad7NBOqfQaKjE9ndaPWT7aexUsBHxmgiGbz1SyLH879f7uHYPbPKlpHU6P9S-DaKnGLaEchnoKnov7ajhrEhGXAQRukhDPKUHO9L30oPIr5IJllEQfHYtt6IZvlNUGeLUcif3wpry1R5tBXRicx2sXMQ7LyuDremDbcNy_iE76Upg";

    fn cfg() -> JwtCfg {
        cfg_with(|_| {})
    }

    fn cfg_with(edit: impl FnOnce(&mut Provider)) -> JwtCfg {
        let mut prov = Provider {
            name: "origins-0".into(),
            issuer: "testing@secure.istio.io".into(),
            audiences: vec![],
            require_expiration: false,
            forward: true,
            from_headers: vec![("authorization".into(), "Bearer ".into())],
            from_params: vec!["access_token".into()],
            from_cookies: vec![],
            payload_in_metadata: "payload".into(),
            space_delimited: vec!["scope".into()],
            clock_skew: 60,
            payload_header: None,
            claim_to_headers: vec![],
            keys: parse_jwks(JWKS),
        };
        edit(&mut prov);
        let output_headers = prov
            .claim_to_headers
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        let mut providers = HashMap::new();
        providers.insert("origins-0".into(), Arc::new(prov));
        JwtCfg {
            providers,
            rules: vec![(
                super::super::model::PathMatch::Any,
                Requirement::Any(vec![
                    Requirement::Provider("origins-0".into(), vec![]),
                    Requirement::AllowMissing,
                ]),
            )],
            bypass_cors_preflight: true,
            output_headers,
        }
    }

    #[test]
    fn verifies_istio_sample_token() {
        let c = cfg();
        assert_eq!(c.providers["origins-0"].keys.len(), 1);
        let auth = format!("Bearer {}", TOKEN_GROUP);
        let h = |n: &str| (n == "authorization").then(|| Bytes::from(auth.clone()));
        let out = authenticate(&c, b"GET", b"/", &h).unwrap();
        let groups = lookup(&out.payloads, &["payload".into(), "groups".into()]).unwrap();
        assert_eq!(groups, &serde_json::json!(["group1", "group2"]));
        // 無し: allow_missing で通る
        let none = |_: &str| None;
        assert!(authenticate(&c, b"GET", b"/", &none).is_ok());
        // 改ざん: 401
        let bad = format!("Bearer {}x", TOKEN_GROUP);
        let hb = |n: &str| (n == "authorization").then(|| Bytes::from(bad.clone()));
        assert_eq!(
            authenticate(&c, b"GET", b"/", &hb).err(),
            Some((401, "Jwt verification fails"))
        );
    }

    /// B-314: 接頭辞の長さの位置に多バイト文字がまたがる Authorization で panic しない
    #[test]
    fn multibyte_at_prefix_boundary_does_not_panic() {
        let c = cfg();
        for v in [
            "Bearer\u{00e9}x",
            "Beare\u{3042}token",
            "\u{1f600}\u{1f600}",
        ] {
            let h = |n: &str| (n == "authorization").then(|| Bytes::from(v.to_string()));
            // 接頭辞に合わないので「無し」（allow_missing で通る）。panic しないことが本題
            assert!(authenticate(&c, b"GET", b"/", &h).is_ok());
        }
    }

    /// B-314: from_cookies のトークンも検証する（読まずに「無し」として通していた）
    #[test]
    fn from_cookies_token_is_verified() {
        let c = cfg_with(|p| {
            p.from_headers.clear();
            p.from_params.clear();
            p.from_cookies = vec!["session".into()];
        });
        let good = format!("a=1; session={}; b=2", TOKEN_GROUP);
        let hg = |n: &str| (n == "cookie").then(|| Bytes::from(good.clone()));
        let out = authenticate(&c, b"GET", b"/", &hg).unwrap();
        assert!(lookup(&out.payloads, &["payload".into(), "groups".into()]).is_some());
        let bad = format!("session={}x", TOKEN_GROUP);
        let hb = |n: &str| (n == "cookie").then(|| Bytes::from(bad.clone()));
        assert_eq!(
            authenticate(&c, b"GET", b"/", &hb).err(),
            Some((401, "Jwt verification fails"))
        );
        // 別の名前の Cookie は「無し」
        let other = format!("sess={}", TOKEN_GROUP);
        let ho = |n: &str| (n == "cookie").then(|| Bytes::from(other.clone()));
        assert!(authenticate(&c, b"GET", b"/", &ho).is_ok());
    }

    /// B-374: 小数の NumericDate は読み、数でない・負の `exp`・`nbf` は拒否する（期限の無いトークンとして通さない）
    #[test]
    fn numeric_dates_fractional_and_invalid() {
        let check = |payload: &str, now: u64| {
            let (tok, jwks) = crate::jwt_verify::tests::es256_token(payload);
            let prov = Provider {
                name: "p".into(),
                issuer: "".into(),
                audiences: vec![],
                require_expiration: false,
                forward: true,
                from_headers: vec![],
                from_params: vec![],
                from_cookies: vec![],
                payload_in_metadata: "".into(),
                space_delimited: vec![],
                clock_skew: 0,
                payload_header: None,
                claim_to_headers: vec![],
                keys: parse_jwks(&jwks),
            };
            verify_token(&prov, &tok, &[], now).is_some()
        };
        assert!(check(r#"{"exp":1700000000.5}"#, 1_600_000_000));
        assert!(!check(r#"{"exp":1700000000.5}"#, 1_800_000_000));
        assert!(!check(r#"{"exp":"2000000000"}"#, 1_600_000_000));
        assert!(!check(r#"{"exp":-1}"#, 1_600_000_000));
        assert!(!check(r#"{"nbf":1700000000.5}"#, 1_600_000_000));
        assert!(!check(r#"{"nbf":"x"}"#, 1_600_000_000));
        assert!(check(r#"{"nbf":1500000000}"#, 1_600_000_000));
        assert!(check(r#"{}"#, 1_600_000_000));
    }

    #[test]
    fn cookie_value_parsing() {
        assert_eq!(cookie_value(b"a=1; b=2", b"b"), Some(&b"2"[..]));
        assert_eq!(cookie_value(b"a=1;b=\"q\"", b"b"), Some(&b"q"[..]));
        assert_eq!(cookie_value(b"ab=1", b"a"), None);
        assert_eq!(cookie_value(b"", b"a"), None);
    }

    /// B-314: CR・LF を含むクレームはヘッダにしない（上流の HTTP/1.1 への注入）
    #[test]
    fn claim_with_crlf_is_not_copied_to_headers() {
        let c = cfg_with(|p| {
            p.claim_to_headers = vec![
                (Bytes::from_static(b"x-sub"), "sub".into()),
                (Bytes::from_static(b"x-iss"), "iss".into()),
            ];
        });
        let auth = format!("Bearer {}", TOKEN_GROUP);
        let h = |n: &str| (n == "authorization").then(|| Bytes::from(auth.clone()));
        let out = authenticate(&c, b"GET", b"/", &h).unwrap();
        assert!(out.add_headers.iter().any(|(n, _)| &n[..] == b"x-sub"));
        // 直接: CR・LF を含む値は付けない
        assert!(!crate::http_utils::is_valid_h2_field_value(
            b"a\r\nx-evil: 1"
        ));
    }

    // ----- B-1020: 出力ヘッダの名前のクライアントの値は、アプリにも後ろのフィルタにも届かない -----

    use crate::jwt_verify::tests::{b64url_encode, es256_token};
    use crate::mesh::testing::{self, Opts};

    /// 検証できる側のトークンの payload（文字列・数・真偽値・入れ子・配列・null・改行を含む文字列・空白区切り）
    const CLAIMS: &str = r#"{"iss":"a","sub":"alice","n":7,"ok":true,"nested":{"group":"ops"},"https://example.com/role":"admin","roles":["r1"],"null":null,"bad":"x\r\ny: 1","scope":"read write"}"#;

    /// 試験のプロバイダの出力ヘッダ（全部。クライアントが偽の値を書く）
    const RESERVED: &[&str] = &[
        "x-jwt-payload",
        "x-sub",
        "x-n",
        "x-ok",
        "x-group",
        "x-role",
        "x-roles",
        "x-null",
        "x-bad",
        "x-scope",
        "x-missing",
        "x-b-payload",
        "x-b-sub",
    ];

    fn any(ja: &JwtAuthentication) -> p::Any {
        p::Any {
            type_url: T_JWT.into(),
            value: prost::Message::encode_to_vec(ja),
        }
    }

    fn provider(iss: &str, jwks: &str, payload: &str, claims: &[(&str, &str)]) -> JwtProviderProto {
        JwtProviderProto {
            issuer: iss.into(),
            forward_payload_header: payload.into(),
            payload_in_metadata: "payload".into(),
            normalize_payload_in_metadata: Some(NormalizePayload {
                space_delimited_claims: vec!["scope".into()],
            }),
            claim_to_headers: claims
                .iter()
                .map(|(h, c)| JwtClaimToHeader {
                    header_name: h.to_string(),
                    claim_name: c.to_string(),
                })
                .collect(),
            local_jwks: Some(p::DataSource {
                specifier: Some(p::data_source::Specifier::InlineString(jwks.into())),
            }),
            ..Default::default()
        }
    }

    fn need(t: jwt_requirement::Type) -> JwtRequirement {
        JwtRequirement { r#type: Some(t) }
    }

    fn rule(prefix: &str, requires: JwtRequirement) -> RequirementRule {
        RequirementRule {
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::Prefix(prefix.into())),
                ..Default::default()
            }),
            requires: Some(requires),
            requirement_name: String::new(),
        }
    }

    /// `/api` は A（無くてもよい）、`/lenient` は誤りも許す、`/b` は B（無くてもよい）、ほかのパスは規則が無い
    fn output_filter(jwks: &str) -> JwtCfg {
        use jwt_requirement::{List, Type as T};
        let optional = |name: &str| {
            need(T::RequiresAny(List {
                requirements: vec![
                    need(T::ProviderName(name.into())),
                    need(T::AllowMissing(p::Empty {})),
                ],
            }))
        };
        let (_, other_jwks) = es256_token("{}");
        let a = provider(
            "a",
            jwks,
            "X-Jwt-Payload",
            &[
                ("X-Sub", "sub"),
                ("x-n", "n"),
                ("x-ok", "ok"),
                ("x-group", "nested.group"),
                ("x-role", "https://example.com/role"),
                ("x-roles", "roles"),
                ("x-null", "null"),
                ("x-bad", "bad"),
                ("x-scope", "scope"),
                ("x-missing", "nested.missing"),
            ],
        );
        let b = provider("b", &other_jwks, "x-b-payload", &[("x-b-sub", "sub")]);
        translate(&any(&JwtAuthentication {
            providers: [("a".to_string(), a), ("b".to_string(), b)].into(),
            rules: vec![
                rule("/api", optional("a")),
                rule("/lenient", need(T::AllowMissingOrFailed(p::Empty {}))),
                rule("/b", optional("b")),
            ],
            bypass_cors_preflight: true,
            ..Default::default()
        }))
        .unwrap()
    }

    /// 要求のヘッダ（`名前: 値`）を記録して 200 を返す HTTP/1.1 の上流（1 本）
    fn h1_recorder() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<Vec<String>>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let (mut buf, mut b) = (Vec::new(), [0u8; 4096]);
            while memchr::memmem::find(&buf, b"\r\n\r\n").is_none() {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            let _ = tx.send(head.lines().skip(1).map(str::to_string).collect());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        });
        (addr, rx)
    }

    /// 上流が受けたヘッダのうち `names` の物（名前は小文字。並べ替える）
    fn picked(seen: &[String], names: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = seen
            .iter()
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .filter(|(k, _)| names.contains(&k.as_str()))
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        v.sort();
        v
    }

    /// B-1020: 出力ヘッダの名前にクライアントが書いた値は、トークンの有無・検証の成否・claim の有無・規則に当たるかに
    /// よらず上流へ届かず、検証した値だけが届く（HTTP/1.1・HTTP/2 の下流と上流）
    #[test]
    fn b1020_forged_output_headers_never_reach_the_upstream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let (good, jwks) = es256_token(CLAIMS);
        let (unknown_key, _) = es256_token(CLAIMS);
        let mut verified = vec![
            format!("x-jwt-payload: {}", b64url_encode(CLAIMS.as_bytes())),
            "x-sub: alice".to_string(),
            "x-n: 7".into(),
            "x-ok: true".into(),
            "x-group: ops".into(),
            "x-role: admin".into(),
            "x-scope: read write".into(),
        ];
        verified.sort();
        let nothing = Vec::new();
        let cases: &[(&'static str, &'static str, Option<&str>, &Vec<String>)] = &[
            ("GET", "/api", None, &nothing),
            ("GET", "/api", Some(&good), &verified),
            ("GET", "/lenient", None, &nothing),
            ("GET", "/lenient", Some(&unknown_key), &nothing),
            ("GET", "/lenient", Some(&good), &verified),
            // B の規則: トークンが無い（A の出力ヘッダも検証した値だけの名前）
            ("GET", "/b", None, &nothing),
            // 規則に当たらないパス
            ("GET", "/other", None, &nothing),
            ("GET", "/other", Some(&good), &nothing),
            // 検証を飛ばす CORS のプリフライト（`origin` の在る OPTIONS）
            ("OPTIONS", "/api", None, &nothing),
        ];
        let mut wrong = Vec::new();
        for h2 in [false, true] {
            for &(method, path, token, want) in cases {
                let name = format!("h2={h2} {method} {path} token={}", token.is_some());
                let (addr, rx) = if h2 {
                    testing::recording_h2_upstream(1)
                } else {
                    h1_recorder()
                };
                let m = testing::mesh(Opts {
                    filters: vec![crate::mesh::model::HttpFilterCfg::Jwt(Arc::new(
                        output_filter(&jwks),
                    ))],
                    upstream: Some(addr),
                    proto: if h2 {
                        crate::mesh::model::UpstreamProto::Http2
                    } else {
                        crate::mesh::model::UpstreamProto::Http1
                    },
                    ..Opts::default()
                });
                let mut headers: Vec<(&str, String)> = vec![("x-keep", "1".into())];
                headers.extend(RESERVED.iter().map(|n| (*n, "forged".to_string())));
                // 同じ名前の 2 つ目も残らない
                headers.push(("x-sub", "forged2".into()));
                if method == "OPTIONS" {
                    headers.push(("origin", "https://example.com".into()));
                }
                if let Some(t) = token {
                    headers.push(("authorization", format!("Bearer {t}")));
                }
                let status = if h2 {
                    crate::runtime::block_on(async move {
                        let fields: Vec<(&[u8], &[u8])> = headers
                            .iter()
                            .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
                            .collect();
                        let (method, path) = (method.as_bytes(), path.as_bytes());
                        testing::h2_request_to(&m.ctx, method, path, &fields)
                            .await
                            .status
                    })
                } else {
                    let mut req = format!("{method} {path} HTTP/1.1\r\nhost: svc\r\n");
                    for (k, v) in &headers {
                        // HTTP/1.1 の名前は大文字でも同じ名前
                        req.push_str(&format!("{}: {v}\r\n", k.to_ascii_uppercase()));
                    }
                    req.push_str("\r\n");
                    let req: &'static str = req.leak();
                    crate::runtime::block_on(async move {
                        testing::h1_exchange(&m.ctx, &[req.as_bytes()]).await[0].status
                    })
                };
                assert_eq!(status, 200, "{name}");
                let seen = rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("an upstream request");
                assert_eq!(picked(&seen, &["x-keep"]), ["x-keep: 1"], "{name}");
                let got = picked(&seen, RESERVED);
                if got != *want {
                    wrong.push(format!("{name}: {got:?}"));
                }
            }
        }
        // 全部の組を見てから落とす（どの道で届いたかを 1 回で読む）
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// B-1020: JWT のフィルタの後ろの認可（ヘッダの条件）も、クライアントの偽の値でなく検証した値を見る
    #[test]
    fn b1020_authorization_sees_only_verified_output_headers() {
        use crate::mesh::model::*;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let (good, jwks) = es256_token(CLAIMS);
        let send = |extra: &str| {
            let allow = RbacCfg {
                action: RbacAction::Allow,
                policies: vec![(
                    "ops".into(),
                    RbacPolicy {
                        permissions: vec![RbacPermission::Header(HeaderMatch {
                            name: "x-group".into(),
                            kind: HeaderMatchKind::Str(StringMatcher::exact("ops")),
                            invert: false,
                            treat_missing_as_empty: false,
                        })],
                        principals: vec![RbacPrincipal::Any],
                    },
                )],
                shadow: false,
            };
            let m = testing::mesh(Opts {
                filters: vec![
                    HttpFilterCfg::Jwt(Arc::new(output_filter(&jwks))),
                    HttpFilterCfg::Rbac(Arc::new(allow)),
                ],
                direct: Some((200, b"")),
                ..Opts::default()
            });
            let req: &'static str = format!("GET /api HTTP/1.1\r\nhost: svc\r\n{extra}\r\n").leak();
            crate::runtime::block_on(async move {
                testing::h1_exchange(&m.ctx, &[req.as_bytes()]).await[0].status
            })
        };
        assert_eq!(send("x-group: ops\r\n"), 403, "forged");
        assert_eq!(
            send(&format!("authorization: Bearer {good}\r\n")),
            200,
            "verified"
        );
    }

    /// B-1020: ヘッダの名前にできない出力ヘッダ・要求の区切りや接続に関わる名前・claim の名前が無い物・署名を確かめずに
    /// claim を出す要件は、設定ごと断る（NACK）
    #[test]
    fn b1020_unusable_output_settings_are_rejected() {
        let with = |payload: &str, claims: &[(&str, &str)], req: jwt_requirement::Type| {
            translate(&any(&JwtAuthentication {
                providers: [("a".to_string(), provider("a", "", payload, claims))].into(),
                rules: vec![rule("/", need(req))],
                ..Default::default()
            }))
        };
        let a = || jwt_requirement::Type::ProviderName("a".into());
        let ok = with("X-Payload", &[("X-Sub", "sub"), ("x-payload", "iss")], a()).unwrap();
        let mut names = ok.output_headers.clone();
        names.sort();
        assert_eq!(names, ["x-payload", "x-sub"]);
        assert!(with("", &[], a()).unwrap().output_headers.is_empty());
        for bad in [
            "x y",
            ":path",
            "x\r\ny",
            "Host",
            "Content-Length",
            "transfer-encoding",
            "connection",
        ] {
            assert!(with(bad, &[], a()).is_err(), "payload {bad:?}");
            assert!(with("", &[(bad, "sub")], a()).is_err(), "claim {bad:?}");
        }
        assert!(with("", &[("", "sub")], a()).is_err());
        assert!(with("", &[("x-sub", "")], a()).is_err());
        assert!(with(
            "",
            &[],
            jwt_requirement::Type::ExtractOnlyWithoutValidation(p::Empty {})
        )
        .is_err());
    }

    /// B-1020: payload のヘッダはトークンの payload の部分そのもの。詰める設定なら 4 の倍数まで `=` を足す
    #[test]
    fn b1020_payload_header_padding() {
        use base64::Engine;
        for payload in [r#"{"a":1}"#, r#"{"a":12}"#, r#"{"a":123}"#] {
            let (tok, _) = es256_token(payload);
            let plain = payload_value(tok.clone(), false).unwrap();
            assert_eq!(plain, b64url_encode(payload.as_bytes()));
            let padded = payload_value(tok, true).unwrap();
            assert_eq!(
                base64::engine::general_purpose::URL_SAFE
                    .decode(&padded)
                    .unwrap(),
                payload.as_bytes(),
                "{padded:?}"
            );
        }
        // 緩い復号が読み飛ばす文字を含む payload は付けない
        for tok in ["h.ab cd.s", "h.ab==.s", "h.a+b/.s", "h"] {
            assert_eq!(payload_value(tok.into(), false), None, "{tok}");
        }
    }

    /// B-1020: 2 つのプロバイダが同じヘッダへ出しても値は 1 つ。出力ヘッダと同じ名前から読んだトークンを消す設定でも、付けた
    /// 値は残る。空白区切りの claim は、ヘッダには元の文字列・RBAC のメタデータには配列
    #[test]
    fn b1020_one_verified_value_per_output_header() {
        let (tok, jwks) = es256_token(CLAIMS);
        let from = |mut pp: JwtProviderProto| {
            pp.from_headers = vec![JwtHeader {
                name: "X-Out".into(),
                value_prefix: String::new(),
            }];
            pp
        };
        let c = translate(&any(&JwtAuthentication {
            providers: [
                (
                    "p1".to_string(),
                    from(provider("a", &jwks, "", &[("x-out", "scope")])),
                ),
                (
                    "p2".to_string(),
                    from(provider("a", &jwks, "", &[("x-out", "scope")])),
                ),
            ]
            .into(),
            rules: vec![rule(
                "/",
                need(jwt_requirement::Type::AllowMissingOrFailed(p::Empty {})),
            )],
            ..Default::default()
        }))
        .unwrap();
        let mut headers = vec![(Bytes::from_static(b"X-Out"), Bytes::from(tok.clone()))];
        let h = |n: &str| (n == "x-out").then(|| Bytes::from(tok.clone()));
        let out = authenticate(&c, b"GET", b"/", &h).unwrap();
        assert_eq!(out.payloads.len(), 2, "both providers verify the token");
        assert_eq!(
            lookup(&out.payloads, &["payload".into(), "scope".into()]),
            Some(&serde_json::json!(["read", "write"]))
        );
        assert!(out.remove_headers.is_empty());
        c.apply_headers(&mut headers, out.add_headers);
        assert_eq!(
            headers,
            [(
                Bytes::from_static(b"x-out"),
                Bytes::from_static(b"read write")
            )]
        );
    }
}
