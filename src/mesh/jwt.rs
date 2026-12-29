//! JWT の検証（F-220。Envoy の `jwt_authn` フィルタ＝Istio の RequestAuthentication）。
//!
//! istiod は JWKS を取得してインラインで渡す（`local_jwks.inline_string`）ので、ここでは取りに行かない。
//! 検証できたトークンの payload は RBAC のメタデータ（`envoy.filters.http.jwt_authn` の `payload`）になる。
//! 署名の検証は aws-lc（RS256/384/512・PS256/384/512・ES256/384）。

use super::wire::decode_any;
use super::xds::proto::{self as p};
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// proto（envoy.extensions.filters.http.jwt_authn.v3）
// ---------------------------------------------------------------------------

pub const T_JWT: &str =
    "type.googleapis.com/envoy.extensions.filters.http.jwt_authn.v3.JwtAuthentication";

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "filter_state_rules"))]
#[wire(warn(6, "strip_failure_response"))]
#[wire(ignore(7, "stat_prefix", "a name for statistics only"))]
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

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(
    17,
    "clear_route_cache",
    "veil runs the JWT filter before it selects the route"
))]
#[wire(ignore(12, "jwt_cache_config", "veil verifies every token and caches nothing"))]
#[wire(warn(14, "header_in_metadata"))]
#[wire(warn(16, "failed_status_in_metadata"))]
#[wire(deny(19, "subjects"))]
#[wire(deny(21, "max_lifetime"))]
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
    pub remote_jwks: Option<p::Unparsed>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct NormalizePayload {
    #[prost(string, repeated, tag = "1")]
    pub space_delimited_claims: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct JwtHeader {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub value_prefix: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct JwtClaimToHeader {
    #[prost(string, tag = "1")]
    pub header_name: String,
    #[prost(string, tag = "2")]
    pub claim_name: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct RequirementRule {
    #[prost(message, optional, tag = "1")]
    pub r#match: Option<p::RouteMatch>,
    #[prost(message, optional, tag = "2")]
    pub requires: Option<JwtRequirement>,
    #[prost(string, tag = "3")]
    pub requirement_name: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct JwtRequirement {
    #[prost(oneof = "jwt_requirement::Type", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub r#type: Option<jwt_requirement::Type>,
}

pub mod jwt_requirement {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct ProviderWithAudiences {
        #[prost(string, tag = "1")]
        pub provider_name: String,
        #[prost(string, repeated, tag = "2")]
        pub audiences: Vec<String>,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct List {
        #[prost(message, repeated, tag = "1")]
        pub requirements: Vec<super::JwtRequirement>,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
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
        ExtractOnlyWithoutValidation(super::p::Unparsed),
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

impl Provider {
    /// `name` かその別名（[`same_variable`]）へ値を出す設定か
    fn outputs(&self, name: &[u8]) -> bool {
        self.payload_header
            .iter()
            .map(|(h, _)| h)
            .chain(self.claim_to_headers.iter().map(|(h, _)| h))
            .any(|h| same_variable(h, name))
    }
}

/// 上流のアプリが同じヘッダとして読み得る名前か: 長さが同じで、英数字は大小文字を無視して同じ、ほかの字（`-`・`_`・`.` など）
/// どうしは同じとみなす。ヘッダを変数にするアプリ（RFC 3875 §4.1.18 の `HTTP_X_USER`）には `x-user` と `x_user` の区別が
/// 無いので、`==` だけで比べると別名の偽の値が検証した値として読まれる（B-1051）。クライアントの値を信じずに消す・付け直す
/// ほかの要求ヘッダ（身元・転送のヘッダ。`super::l7`）も、この比較で消す（B-1056）
#[inline]
pub(super) fn same_variable(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.eq_ignore_ascii_case(y) || !(x.is_ascii_alphanumeric() || y.is_ascii_alphanumeric())
        })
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
    /// 名前の順（[`translate`] が並べる）。複数のプロバイダを回す要件は、起動をまたいで同じこの順で見る（B-1052）
    pub providers: Vec<Arc<Provider>>,
    /// (パスの接頭辞, 要件)。先に一致したものを使う
    pub rules: Vec<(super::model::PathMatch, Requirement)>,
    pub bypass_cors_preflight: bool,
    /// B-1020: 全プロバイダの出力ヘッダの名前（payload と claim。小文字・重複なし）。検証した値だけを載せる名前なので、
    /// このフィルタを通る要求からは、規則・トークンの有無・検証の成否によらずクライアントの値を消す（[`JwtCfg::apply_headers`]）
    pub output_headers: Vec<Bytes>,
}

impl JwtCfg {
    /// 名前のプロバイダの、[`JwtCfg::providers`] の添字
    fn provider(&self, name: &str) -> Option<usize> {
        self.providers
            .binary_search_by(|p| p.name.as_str().cmp(name))
            .ok()
    }

    /// 出力ヘッダの名前（別名も。`same_variable`）のクライアントの値を消し、検証した値を付ける（B-1020・B-1051）。
    ///
    /// フィルタの段で要求のヘッダそのものを直す。後ろの RBAC・Wasm のフィルタ・ルートの照合・ミラーも、クライアントの
    /// 偽の値を見ない（以前は上流へ送る直前に、claim が在った名前だけを消していた）。
    pub fn apply_headers(&self, headers: &mut Vec<(Bytes, Bytes)>, add: Vec<(Bytes, Bytes)>) {
        if self.output_headers.is_empty() {
            return;
        }
        headers.retain(|(k, _)| !self.output_headers.iter().any(|o| same_variable(k, o)));
        headers.extend(add);
    }
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    super::httpcore::base64_decode(s.as_bytes())
}

fn parse_jwks(text: &str) -> Vec<Jwk> {
    crate::jwt_verify::parse_jwks(text)
}

// B-1116: 中身の無い集まりは断る（定義では 2 つ以上が要る）。空の `requires_all` は、どの要求も検証せずに通す
fn requirements(l: &jwt_requirement::List, what: &str) -> Result<Vec<Requirement>, String> {
    if l.requirements.is_empty() {
        return Err(format!("jwt requirement {what} without a member"));
    }
    l.requirements.iter().map(requirement).collect()
}

fn requirement(r: &JwtRequirement) -> Result<Requirement, String> {
    use jwt_requirement::Type as T;
    Ok(match &r.r#type {
        Some(T::ProviderName(n)) => Requirement::Provider(n.clone(), Vec::new()),
        Some(T::ProviderAndAudiences(pa)) => {
            Requirement::Provider(pa.provider_name.clone(), pa.audiences.clone())
        }
        Some(T::RequiresAny(l)) => Requirement::Any(requirements(l, "requires_any")?),
        Some(T::RequiresAll(l)) => Requirement::All(requirements(l, "requires_all")?),
        Some(T::AllowMissingOrFailed(_)) => Requirement::AllowMissingOrFailed,
        Some(T::AllowMissing(_)) => Requirement::AllowMissing,
        // 署名を確かめない claim を、検証した値と同じ名前のヘッダへ出す要件は受けない（NACK）
        Some(T::ExtractOnlyWithoutValidation(_)) => {
            return Err("jwt requirement extract_only_without_validation is not supported".into())
        }
        // B-1032: 知らない種類の要件を「検証しなくてよい」と読まない
        None => return Err("jwt requirement without a supported type".into()),
    })
}

/// 出力ヘッダの名前を確かめて小文字にし、`all` に（重複なしで）足す。次の名前は断る（NACK）:
/// - ヘッダの名前でない物
/// - 要求の区切りや接続に関わる名前（クライアントの値を消す対象なので、`host`・`content-length` 等を許すと要求が壊れる）
/// - 後の段が消す・付け直す・値を足す名前（検証した値がアプリへ届かない。[`super::l7::REWRITTEN_REQUEST_HEADERS`]）
/// - 後の段が別名を消すヘッダの別名（`x_real_ip` など。[`super::l7::ALIASES_REMOVED_HEADERS`]。本物の名前は通る）
///
/// 消す側（[`JwtCfg::apply_headers`]）が別名も消すので、断る側も別名（`content_length` など）で比べる
fn output_header(provider: &str, name: &str, all: &mut Vec<Bytes>) -> Result<Bytes, String> {
    let n = name.to_ascii_lowercase();
    // [`same_variable`] と同じ比較にするために、英数字でない字を `-` に揃える（断る名前の区切りは `-` だけ）
    let dashed: Vec<u8> = n
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() { b } else { b'-' })
        .collect();
    if !crate::http_utils::is_valid_header_name(n.as_bytes())
        || dashed == b"host"
        || dashed == b"content-length"
        || super::httpcore::is_hop_by_hop(&dashed)
        || super::l7::REWRITTEN_REQUEST_HEADERS.contains(&&dashed[..])
        // B-1056: 本物の名前は通るが、別名は上流へ送る直前に消えるヘッダ
        || super::l7::ALIASES_REMOVED_HEADERS
            .iter()
            .any(|h| super::l7::is_alias_of(n.as_bytes(), h))
    {
        return Err(format!(
            "jwt provider {}: \"{}\" cannot be used as an output header",
            crate::config::shown(provider),
            crate::config::shown(name)
        ));
    }
    let n = Bytes::from(n);
    if !all.contains(&n) {
        all.push(n.clone());
    }
    Ok(n)
}

/// 規則の条件。読むのは大文字小文字を区別するパスだけで、ほかの条件の在る規則は断る（NACK）: 先に一致した規則だけを使うので、
/// 条件を落とすと、絞ったはずの緩い規則が全部の要求に当たり、後の厳しい規則が使われない（B-1023）
fn rule_path(m: Option<&p::RouteMatch>) -> Result<super::model::PathMatch, String> {
    let m = m.ok_or("no match condition")?;
    if !m.headers.is_empty()
        || !m.query_parameters.is_empty()
        || !m.dynamic_metadata.is_empty()
        || m.grpc.is_some()
        || m.runtime_fraction.is_some()
        || m.case_sensitive.as_ref().is_some_and(|b| !b.value)
    {
        return Err("only a case-sensitive path condition is supported".into());
    }
    super::xds::translate::path_match(m)
}

/// xDS の `JwtAuthentication` を変換する。
pub fn translate(any: &p::Any) -> Result<JwtCfg, String> {
    let ja: JwtAuthentication =
        decode_any(any, T_JWT).map_err(|e| format!("invalid JwtAuthentication: {e}"))?;
    // B-1052: `HashMap` の順は起動ごとに変わる。ここで名前の順に並べ、要求の経路では並べ替えない
    let mut by_name: Vec<_> = ja.providers.iter().collect();
    by_name.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut providers = Vec::with_capacity(by_name.len());
    let mut output_headers = Vec::new();
    for (name, pp) in by_name {
        if pp.remote_jwks.is_some() {
            return Err(format!(
                "jwt provider {}: remote_jwks is not supported (istiod inlines JWKS)",
                name
            ));
        }
        let jwks = match pp.local_jwks.as_ref().and_then(|d| d.inline()) {
            Some(b) => String::from_utf8_lossy(b).into_owned(),
            None => {
                // 鍵が無いので、このプロバイダのトークンは全部検証に失敗する（安全な側）。黙っていると理由が見えない
                super::httpcore::note_closed(format!(
                    "jwt provider \"{}\": local_jwks is not inline; every token of this provider is \
                     rejected",
                    crate::config::shown(name)
                ));
                String::new()
            }
        };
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
        providers.push(Arc::new(Provider {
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
        }));
    }
    let mut rules = Vec::new();
    for (i, r) in ja.rules.iter().enumerate() {
        let path = rule_path(r.r#match.as_ref()).map_err(|e| format!("jwt rule {i}: {e}"))?;
        let req = match (&r.requires, r.requirement_name.as_str()) {
            (Some(rq), _) => requirement(rq),
            (None, "") => Ok(Requirement::AllowMissingOrFailed),
            (None, name) => ja
                .requirement_map
                .get(name)
                .ok_or_else(|| format!("unknown requirement {}", name))
                .and_then(requirement),
        }
        .map_err(|e| format!("jwt rule {i}: {e}"))?;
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

/// 検証できたトークンの payload（RBAC のメタデータ）
pub struct Verified {
    /// メタデータのキー（`payload_in_metadata`。空の設定なら発行者）
    pub key: String,
    pub payload: serde_json::Value,
    /// 検証したプロバイダ（そのフィルタの [`JwtCfg::providers`] の添字）
    provider: usize,
}

/// 検証の結果（RBAC のメタデータと、要求ヘッダの変更）。
///
/// B-1052: 1 つの出力ヘッダの値と、認可が見る payload（[`lookup`]）は、どちらも**最初に成功したプロバイダ**の同じトークンから
/// 来る。後のプロバイダは、先に成功したプロバイダが出すヘッダへ値を足さない（先のトークンに claim が無くても。[`lookup`] も
/// 後の payload へ落ちない）。失敗した枝の結果は残さない（`rollback`）
#[derive(Default)]
pub struct JwtOutcome {
    pub payloads: Vec<Verified>,
    /// 上流へ渡さないトークンのヘッダ
    pub remove_headers: Vec<Bytes>,
    /// 検証した値のヘッダ（名前は [`JwtCfg::output_headers`] のどれか。1 つの名前に 1 つ）。[`JwtCfg::apply_headers`] が付ける
    pub add_headers: Vec<(Bytes, Bytes)>,
}

impl JwtOutcome {
    /// `name` の値を決めるのが、先に成功したプロバイダか（別名も同じヘッダとみなす）
    fn owned(&self, cfg: &JwtCfg, name: &[u8]) -> bool {
        self.payloads
            .iter()
            .any(|v| cfg.providers[v.provider].outputs(name))
    }

    /// 1 つのプロバイダの中で同じ名前が重なれば、先の値を残す（アプリへ届く値を 1 つにする）
    fn add_header(&mut self, name: &Bytes, value: Bytes) {
        if !self.add_headers.iter().any(|(n, _)| n == name) {
            self.add_headers.push((name.clone(), value));
        }
    }

    fn mark(&self) -> [usize; 3] {
        [
            self.payloads.len(),
            self.remove_headers.len(),
            self.add_headers.len(),
        ]
    }

    /// 失敗した枝が足した物を捨てる（[`JwtOutcome::mark`] の時点へ戻す）
    fn rollback(&mut self, [payloads, remove, add]: [usize; 3]) {
        self.payloads.truncate(payloads);
        self.remove_headers.truncate(remove);
        self.add_headers.truncate(add);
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

/// claim の値をヘッダの値にする。文字列・数・真偽値だけ（配列・オブジェクト・null は付けない）。`name` は、まず `.` 区切りの
/// 入れ子（設定の `.` の意味）、無ければ最上位の名前そのもの（URL の形の claim は `.` を含む）として引く。逆の順だと、
/// 最上位の claim の名前を利用者が選べる発行者で、`a.b` という名前の claim が本物の入れ子を隠す
fn claim_value(payload: &serde_json::Value, name: &str) -> Option<Bytes> {
    use serde_json::Value as V;
    let v = name
        .split('.')
        .try_fold(payload, |v, k| v.get(k))
        .or_else(|| payload.get(name))?;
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

/// 1 つのプロバイダ（[`JwtCfg::providers`] の添字）のトークンを検証し、成功したら結果を `out` へ足す（失敗なら足さない）
fn verify_with(
    cfg: &JwtCfg,
    provider: usize,
    auds: &[String],
    header: &dyn Fn(&str) -> Option<Bytes>,
    query: &[u8],
    now: u64,
    out: &mut JwtOutcome,
) -> Result<(), Fail> {
    let prov = &cfg.providers[provider];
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
        if !out.owned(cfg, h) {
            if let Some(v) = payload_value(tok, *pad) {
                out.add_header(h, v);
            }
        }
    }
    for (h, claim) in &prov.claim_to_headers {
        if !out.owned(cfg, h) {
            if let Some(v) = claim_value(&payload, claim) {
                out.add_header(h, v);
            }
        }
    }
    split_space_delimited(prov, &mut payload);
    let key = if prov.payload_in_metadata.is_empty() {
        prov.issuer.clone()
    } else {
        prov.payload_in_metadata.clone()
    };
    out.payloads.push(Verified {
        key,
        payload,
        provider,
    });
    Ok(())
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
            for i in 0..cfg.providers.len() {
                let _ = verify_with(cfg, i, &[], header, query, now, out);
            }
            Ok(())
        }
        Requirement::AllowMissing => {
            let any_token = cfg
                .providers
                .iter()
                .any(|p| token_from(p, header, query).is_some());
            if any_token {
                Err(Fail::Invalid)
            } else {
                Ok(())
            }
        }
        Requirement::Provider(name, auds) => {
            let i = cfg.provider(name).ok_or(Fail::Invalid)?;
            verify_with(cfg, i, auds, header, query, now, out)
        }
        Requirement::Any(list) => {
            let mut last = Fail::Missing;
            for x in list {
                let mark = out.mark();
                let Err(e) = eval(cfg, x, header, query, now, out) else {
                    return Ok(());
                };
                out.rollback(mark);
                if e == Fail::Invalid {
                    last = e;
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
    // 飛ばすのは CORS の preflight だけ（`l7::decide` と同じ条件。`origin` だけの `OPTIONS` は普通の要求として検証する。
    // B-1222）
    if cfg.bypass_cors_preflight
        && method == b"OPTIONS"
        && header("origin").is_some()
        && header("access-control-request-method").is_some()
    {
        return Ok(out);
    }
    let (p, q) = match memchr::memchr(b'?', path) {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (path, &b""[..]),
    };
    let rule = cfg.rules.iter().find_map(|(m, req)| {
        let r = match m {
            super::model::PathMatch::Any => Ok(true),
            super::model::PathMatch::Prefix(x) => Ok(p.starts_with(x.as_bytes())),
            super::model::PathMatch::Exact(x) => Ok(p == x.as_bytes()),
            super::model::PathMatch::Separated(x) => Ok(p
                .strip_prefix(x.as_bytes())
                .is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))),
            super::model::PathMatch::Regex(re) => re.is_match(p),
            super::model::PathMatch::Connect => Ok(method == b"CONNECT"),
        };
        match r {
            Ok(false) => None,
            r => Some(r.map(|_| req)),
        }
    });
    let req = match rule {
        None => return Ok(out),
        Some(Ok(req)) => req,
        // どの規則に当たるか決められない。パスは入口で UTF-8 を確かめてあり、前の Wasm のフィルタが書いた値だけが来得る
        // （次の規則へ進むと、認証の要るパスが素通りする。B-1072）
        Some(Err(super::model::Unevaluable)) => return Err((401, "Jwt verification fails")),
    };
    let now = super::httpcore::unix_secs();
    match eval(cfg, req, header, q, now, &mut out) {
        Ok(()) => Ok(out),
        Err(Fail::Missing) => Err((401, "Jwt is missing")),
        Err(Fail::Invalid) => Err((401, "Jwt verification fails")),
    }
}

/// payload から RBAC のメタデータの値を取り出す（`path` は ["payload", "iss"] のような列）。キーが同じ物は、最初に成功した
/// プロバイダの payload だけを見る（出力ヘッダと同じ向き。[`JwtOutcome`]）。
pub fn lookup<'a>(payloads: &'a [Verified], path: &[String]) -> Option<&'a serde_json::Value> {
    let (first, rest) = path.split_first()?;
    let mut v = &payloads.iter().find(|p| p.key == *first)?.payload;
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
        JwtCfg {
            providers: vec![Arc::new(prov)],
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
        assert_eq!(c.providers[0].keys.len(), 1);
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
        "x_under",
    ];

    /// クライアントが偽の値を書く名前: [`RESERVED`] と、その区切りの字（`-`・`_`・`.`）を替えた別名（B-1051）
    fn forged_names() -> Vec<String> {
        RESERVED
            .iter()
            .flat_map(|n| ["-", "_", "."].map(|sep| n.replace(['-', '_'], sep)))
            .collect()
    }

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
                ("x_under", "sub"),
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
    fn picked(seen: &[String], names: &[impl AsRef<str>]) -> Vec<String> {
        let mut v: Vec<String> = seen
            .iter()
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .filter(|(k, _)| names.iter().map(AsRef::<str>::as_ref).any(|n| n == k))
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        v.sort();
        v
    }

    /// 要求を 1 つ通す（`down_h2`・`up_h2` = 下流・上流が HTTP/2 か）。(ステータス, 上流が受けたヘッダ, ミラーの先が受けたヘッダ)。
    /// 200 でなければ上流とミラーの先には届いていないので、待たずに空を返す
    fn exchange(
        filters: Vec<crate::mesh::model::HttpFilterCfg>,
        (down_h2, up_h2): (bool, bool),
        method: &'static str,
        path: &'static str,
        headers: Vec<(String, String)>,
    ) -> (u16, Vec<String>, Vec<String>) {
        use crate::mesh::model::UpstreamProto;
        let (upstream, seen) = if up_h2 {
            testing::recording_h2_upstream(1)
        } else {
            h1_recorder()
        };
        let (mirror, mirrored) = h1_recorder();
        let m = testing::mesh(Opts {
            filters,
            upstream: Some(upstream),
            mirror: Some(mirror),
            proto: if up_h2 {
                UpstreamProto::Http2
            } else {
                UpstreamProto::Http1
            },
            ..Opts::default()
        });
        crate::runtime::block_on(async move {
            let status = if down_h2 {
                let fields: Vec<(&[u8], &[u8])> = headers
                    .iter()
                    .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
                    .collect();
                testing::h2_request_to(&m.ctx, method.as_bytes(), path.as_bytes(), &fields)
                    .await
                    .status
            } else {
                let mut req = format!("{method} {path} HTTP/1.1\r\nhost: svc\r\n");
                for (k, v) in &headers {
                    // HTTP/1.1 の名前は大文字でも同じ名前
                    req.push_str(&format!("{}: {v}\r\n", k.to_ascii_uppercase()));
                }
                req.push_str("\r\n");
                let req: &'static str = req.leak();
                testing::h1_exchange(&m.ctx, &[req.as_bytes()]).await[0].status
            };
            if status != 200 {
                return (status, Vec::new(), Vec::new());
            }
            // ミラーは別のタスクが送るので、ランタイムを回しながら待つ
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut got = Vec::new();
            for (to, rx) in [("upstream", &seen), ("mirror", &mirrored)] {
                loop {
                    if let Ok(h) = rx.try_recv() {
                        got.push(h);
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < until,
                        "no request arrived at the {to} within 10 s"
                    );
                    crate::runtime::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
            let mirrored = got.pop().unwrap();
            (status, got.pop().unwrap(), mirrored)
        })
    }

    /// B-1020・B-1051: 出力ヘッダの名前（`_`・`.` の別名も）にクライアントが書いた値は、トークンの有無・検証の成否・claim の
    /// 有無・規則に当たるかによらず上流にもミラーの先にも届かず、検証した値だけが届く（HTTP/1.1・HTTP/2 の下流と上流の 4 組）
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
            "x_under: alice".into(),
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
            // 検証を飛ばす CORS のプリフライト（`origin` と `access-control-request-method` の在る OPTIONS）
            ("OPTIONS", "/api", None, &nothing),
        ];
        let names = forged_names();
        let mut wrong = Vec::new();
        for protocols in [(false, false), (false, true), (true, false), (true, true)] {
            for &(method, path, token, want) in cases {
                let name = format!(
                    "h2 (down, up)={protocols:?} {method} {path} token={}",
                    token.is_some()
                );
                // 往復の中で落ちたとき、どの組かを試験の出力に残す
                eprintln!("{name}");
                let mut headers = vec![("x-keep".to_string(), "1".to_string())];
                headers.extend(names.iter().map(|n| (n.clone(), "forged".to_string())));
                // 同じ名前の 2 つ目も残らない
                headers.push(("x-sub".into(), "forged2".into()));
                if method == "OPTIONS" {
                    headers.push(("origin".into(), "https://example.com".into()));
                    headers.push(("access-control-request-method".into(), "GET".into()));
                }
                if let Some(t) = token {
                    headers.push(("authorization".into(), format!("Bearer {t}")));
                }
                let filters = vec![crate::mesh::model::HttpFilterCfg::Jwt(Arc::new(
                    output_filter(&jwks),
                ))];
                let (status, seen, mirrored) = exchange(filters, protocols, method, path, headers);
                assert_eq!(status, 200, "{name}");
                for (to, seen) in [("upstream", seen), ("mirror", mirrored)] {
                    assert_eq!(picked(&seen, &["x-keep"]), ["x-keep: 1"], "{name} {to}");
                    let got = picked(&seen, &names);
                    if got != *want {
                        wrong.push(format!("{name} {to}: {got:?}"));
                    }
                }
            }
        }
        // 全部の組を見てから落とす（どの道で届いたかを 1 回で読む）
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// B-1222: JWT の検証を飛ばすのは CORS の preflight（`OPTIONS` + `origin` + `access-control-request-method`）だけ。
    /// `origin` だけの `OPTIONS` は普通の要求として検証し、`forward: false` のトークンは上流へ渡さない
    #[test]
    fn b1222_only_a_cors_preflight_skips_the_jwt_check() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let (good, jwks) = es256_token(CLAIMS);
        let (unknown_key, _) = es256_token(CLAIMS);
        let run = |protocols, preflight: bool, token: &str| {
            let mut headers = vec![("origin".to_string(), "https://example.com".to_string())];
            if preflight {
                headers.push(("access-control-request-method".into(), "GET".into()));
            }
            headers.push(("authorization".into(), format!("Bearer {token}")));
            let filters = vec![crate::mesh::model::HttpFilterCfg::Jwt(Arc::new(
                output_filter(&jwks),
            ))];
            exchange(filters, protocols, "OPTIONS", "/api", headers)
        };
        for protocols in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(run(protocols, false, &unknown_key).0, 401, "{protocols:?}");
            let (status, seen, mirrored) = run(protocols, false, &good);
            assert_eq!(status, 200, "{protocols:?}");
            for seen in [seen, mirrored] {
                assert!(picked(&seen, &["authorization"]).is_empty(), "{seen:?}");
            }
            assert_eq!(run(protocols, true, &unknown_key).0, 200, "{protocols:?}");
        }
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
            // 別名（消す側が別名も消すので、要求の区切りのヘッダまで消える）
            "content_length",
            "Transfer_Encoding",
            "keep.alive",
            // 後の段が消す・付け直す・値を足す名前
            "Expect",
            "x-forwarded-client-cert",
            "X_Forwarded_Client_Cert",
            "x-forwarded-for",
            "x-envoy-attempt-count",
            "x-envoy-peer-metadata",
            "x-envoy-peer-metadata-id",
            "b3",
            "x-b3-traceid",
            "x-b3-spanid",
            "x-b3-parentspanid",
            "x-b3-sampled",
        ] {
            assert!(with(bad, &[], a()).is_err(), "payload {bad:?}");
            assert!(with("", &[(bad, "sub")], a()).is_err(), "claim {bad:?}");
        }
        assert!(with("", &[("", "sub")], a()).is_err());
        assert!(with("", &[("x-sub", "")], a()).is_err());
        assert!(with(
            "",
            &[],
            jwt_requirement::Type::ExtractOnlyWithoutValidation(p::Unparsed {})
        )
        .is_err());
    }

    /// B-1056: 上流へ送る直前に別名を消すヘッダの別名は、出力ヘッダにできない（検証した値が黙って消える）。本物の名前は通る
    #[test]
    fn b1056_output_header_aliases_of_forwarding_headers_are_rejected() {
        let with = |payload: &str, claims: &[(&str, &str)]| {
            let req = jwt_requirement::Type::ProviderName("a".into());
            translate(&any(&JwtAuthentication {
                providers: [("a".to_string(), provider("a", "", payload, claims))].into(),
                rules: vec![rule("/", need(req))],
                ..Default::default()
            }))
        };
        for bad in [
            "X_Forwarded_Proto",
            "x.forwarded.proto",
            "x_real_ip",
            "X_Envoy_External_Address",
            "x_envoy_internal",
        ] {
            let e = with(bad, &[]).err().unwrap_or_else(|| panic!("{bad}"));
            assert!(e.contains(bad), "{e}");
            assert!(with("", &[(bad, "sub")]).is_err(), "claim {bad:?}");
        }
        for good in [
            "X-Forwarded-Proto",
            "x-real-ip",
            "x-envoy-external-address",
            "x-envoy-internal",
            "x_real_ips",
        ] {
            assert!(with(good, &[]).is_ok(), "payload {good:?}");
            assert!(with("", &[(good, "sub")]).is_ok(), "claim {good:?}");
        }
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

    /// 入れ子を先に、無ければ最上位の名前そのもの: 最上位の `nested.group` という claim は本物の入れ子を隠さず、`.` を含む
    /// 最上位の名前（URL の形）は今までどおり引ける
    #[test]
    fn b1020_nested_claim_wins_over_a_dotted_name() {
        let payload = serde_json::json!({
            "nested.group": "forged",
            "nested": {"group": "ops", "list": [1]},
            "nested.list": "forged",
            "https://example.com/role": "admin",
            "a.b": "flat",
        });
        let get = |name: &str| claim_value(&payload, name);
        assert_eq!(get("nested.group"), Some(Bytes::from_static(b"ops")));
        assert_eq!(
            get("https://example.com/role"),
            Some(Bytes::from_static(b"admin"))
        );
        assert_eq!(get("a.b"), Some(Bytes::from_static(b"flat")));
        // 入れ子が在ってヘッダにできない値なら、最上位の名前へ落ちずに付けない
        assert_eq!(get("nested.list"), None);
        assert_eq!(get("nested.missing"), None);
    }

    // ----- B-1052: 複数のプロバイダが成功しても、認可が見る値とアプリへ届く値は同じトークンから来る -----

    /// 3 つのプロバイダ（`p1`〜`p3`。トークンは `x-t1`〜`x-t3`・上流へ渡さない）。どれも `x-user`（`p2` は別名の `x_user`）へ
    /// `sub` を、自分だけのヘッダ `x-only-N` へ `iss` を出し、payload は同じキーへ置く
    struct Three {
        jwks: [String; 3],
        tokens: [String; 3],
    }

    impl Three {
        /// `subs` = 各トークンの `sub`（`None` は claim なし）
        fn new(subs: [Option<&str>; 3]) -> Self {
            let made: [(String, String); 3] = std::array::from_fn(|i| {
                let iss = format!("i{}", i + 1);
                es256_token(&match subs[i] {
                    Some(sub) => format!(r#"{{"iss":"{iss}","sub":"{sub}"}}"#),
                    None => format!(r#"{{"iss":"{iss}"}}"#),
                })
            });
            Three {
                jwks: std::array::from_fn(|i| made[i].1.clone()),
                tokens: std::array::from_fn(|i| made[i].0.clone()),
            }
        }

        fn filter(&self, requires: JwtRequirement) -> JwtCfg {
            let providers = (0..3).map(|i| {
                let n = i + 1;
                let user = if n == 2 { "x_user" } else { "x-user" };
                let only = format!("x-only-{n}");
                let mut pp = provider(
                    &format!("i{n}"),
                    &self.jwks[i],
                    "",
                    &[(user, "sub"), (only.as_str(), "iss")],
                );
                pp.from_headers = vec![JwtHeader {
                    name: format!("x-t{n}"),
                    value_prefix: String::new(),
                }];
                (format!("p{n}"), pp)
            });
            translate(&any(&JwtAuthentication {
                providers: providers.collect(),
                rules: vec![rule("/", requires)],
                ..Default::default()
            }))
            .unwrap()
        }

        /// `send` のトークンを付けて検証する。(認可が見る `sub`, 付けるヘッダ, 上流へ渡さないトークンのヘッダ)
        fn check(
            &self,
            requires: JwtRequirement,
            send: &[usize],
        ) -> (Option<String>, Vec<String>, Vec<String>) {
            let c = self.filter(requires);
            let header = |n: &str| {
                let i: usize = n.strip_prefix("x-t")?.parse().ok()?;
                send.contains(&i)
                    .then(|| Bytes::from(self.tokens[i - 1].clone()))
            };
            let out = authenticate(&c, b"GET", b"/", &header).unwrap();
            let sub = lookup(&out.payloads, &["payload".into(), "sub".into()])
                .map(|v| v.as_str().unwrap().to_string());
            let text = |b: &Bytes| String::from_utf8_lossy(b).into_owned();
            let removed = out.remove_headers.iter().map(text).collect();
            let mut headers = Vec::new();
            c.apply_headers(&mut headers, out.add_headers);
            let mut headers: Vec<String> = headers
                .iter()
                .map(|(k, v)| format!("{}: {}", text(k), text(v)))
                .collect();
            headers.sort();
            (sub, headers, removed)
        }
    }

    fn by(name: &str) -> JwtRequirement {
        need(jwt_requirement::Type::ProviderName(name.into()))
    }

    fn all_of(requirements: Vec<JwtRequirement>) -> JwtRequirement {
        need(jwt_requirement::Type::RequiresAll(jwt_requirement::List {
            requirements,
        }))
    }

    fn any_of(requirements: Vec<JwtRequirement>) -> JwtRequirement {
        need(jwt_requirement::Type::RequiresAny(jwt_requirement::List {
            requirements,
        }))
    }

    fn lenient() -> JwtRequirement {
        need(jwt_requirement::Type::AllowMissingOrFailed(p::Empty {}))
    }

    /// 違う claim のトークンが 2 つ以上成功しても、認可の見る `sub` と `x-user` は同じトークンの値（最初に成功した物）。
    /// `RequiresAll` は書いた順、全部を試す要件は名前の順で、設定を作り直しても（= 起動をまたいでも）変わらない
    #[test]
    fn b1052_authorization_and_app_see_the_same_provider() {
        let t = Three::new([Some("alice"), Some("bob"), Some("carol")]);
        // 設定ごとに `HashMap` の順が変わるので、繰り返して見る
        for _ in 0..16 {
            let (sub, headers, _) = t.check(all_of(vec![by("p3"), by("p1")]), &[1, 2, 3]);
            assert_eq!(sub.as_deref(), Some("carol"), "RequiresAll");
            assert_eq!(headers, ["x-only-1: i1", "x-only-3: i3", "x-user: carol"]);

            let (sub, headers, _) = t.check(lenient(), &[1, 2, 3]);
            assert_eq!(sub.as_deref(), Some("alice"), "AllowMissingOrFailed");
            assert_eq!(
                headers,
                [
                    "x-only-1: i1",
                    "x-only-2: i2",
                    "x-only-3: i3",
                    "x-user: alice"
                ]
            );

            // 別名の `x_user` を出す p2 が先なら、後の p3 は `x-user` を足さない
            let (sub, headers, _) = t.check(lenient(), &[2, 3]);
            assert_eq!(sub.as_deref(), Some("bob"), "alias");
            assert_eq!(headers, ["x-only-2: i2", "x-only-3: i3", "x_user: bob"]);
        }
    }

    /// 先に成功したプロバイダのトークンに claim が無ければ、後のトークンの値で埋めない（認可も後の payload を見ない）
    #[test]
    fn b1052_a_later_provider_does_not_fill_a_missing_claim() {
        let t = Three::new([None, Some("bob"), Some("carol")]);
        for requires in [lenient(), all_of(vec![by("p1"), by("p3")])] {
            let (sub, headers, _) = t.check(requires, &[1, 3]);
            assert_eq!(sub, None);
            assert_eq!(headers, ["x-only-1: i1", "x-only-3: i3"]);
        }
    }

    /// `RequiresAny` の失敗した枝で先に成功していたプロバイダの payload・ヘッダ・トークンの削除は残らない
    #[test]
    fn b1052_a_failed_branch_leaves_nothing() {
        let t = Three::new([Some("alice"), Some("bob"), Some("carol")]);
        let failing = || all_of(vec![by("p1"), by("p2")]);
        let want = (
            Some("carol".to_string()),
            vec!["x-only-3: i3".to_string(), "x-user: carol".to_string()],
            vec!["x-t3".to_string()],
        );
        // p2 のトークンが無いので 1 つ目の枝は落ち、p3 の枝が通る（枝の入れ子でも同じ）
        assert_eq!(t.check(any_of(vec![failing(), by("p3")]), &[1, 3]), want);
        assert_eq!(
            t.check(
                any_of(vec![any_of(vec![failing(), failing()]), by("p3")]),
                &[1, 3]
            ),
            want
        );
        // 枝より前に成功した物は残る
        let (sub, headers, removed) = t.check(
            all_of(vec![by("p3"), any_of(vec![failing(), by("p1")])]),
            &[1, 3],
        );
        assert_eq!(sub.as_deref(), Some("carol"));
        assert_eq!(headers, ["x-only-1: i1", "x-only-3: i3", "x-user: carol"]);
        assert_eq!(removed, ["x-t3", "x-t1"]);
    }

    /// 端から端まで: 2 つのトークンが成功する要求で、payload の `sub` で許した相手だけが通り、アプリが受ける `x-user` はその相手
    #[test]
    fn b1052_the_authorized_subject_is_the_one_the_app_receives() {
        use crate::mesh::model::*;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let t = Three::new([Some("alice"), Some("bob"), Some("carol")]);
        for h2 in [false, true] {
            for (allowed, status, user) in [
                ("alice", 200, &["x-user: alice"][..]),
                ("carol", 403, &[][..]),
            ] {
                let allow = RbacCfg {
                    action: RbacAction::Allow,
                    policies: vec![(
                        "sub".into(),
                        RbacPolicy {
                            permissions: vec![RbacPermission::Any],
                            principals: vec![RbacPrincipal::Metadata {
                                filter: "envoy.filters.http.jwt_authn".into(),
                                path: vec!["payload".into(), "sub".into()],
                                value: MetaMatch::Str(StringMatcher::exact(allowed)),
                            }],
                        },
                    )],
                    shadow: false,
                };
                let filters = vec![
                    HttpFilterCfg::Jwt(Arc::new(t.filter(all_of(vec![by("p1"), by("p3")])))),
                    HttpFilterCfg::Rbac(Arc::new(allow)),
                ];
                let headers = vec![
                    ("x-t1".to_string(), t.tokens[0].clone()),
                    ("x-t3".to_string(), t.tokens[2].clone()),
                ];
                let (got, seen, mirrored) = exchange(filters, (h2, h2), "GET", "/", headers);
                assert_eq!(got, status, "h2={h2} allowed={allowed}");
                for seen in [seen, mirrored] {
                    assert_eq!(picked(&seen, &["x-user", "x_user"]), user, "h2={h2}");
                    // 検証に使ったトークンは渡さない
                    assert!(picked(&seen, &["x-t1", "x-t3"]).is_empty(), "h2={h2}");
                }
            }
        }
    }

    /// B-1024: 規則の正規表現はパス（クエリを除く）の全体に一致する。以前は部分一致で、緩い規則（`/public`）が `/admin/public` に
    /// 当たり、後の厳しい規則が使われなかった。作れない正規表現は拒否する（NACK）
    #[test]
    fn b1024_rule_regex_is_a_full_match() {
        use jwt_requirement::Type as T;
        let by_regex = |re: &str, requires| RequirementRule {
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::SafeRegex(p::RegexMatcher {
                    regex: re.into(),
                })),
                ..Default::default()
            }),
            requires: Some(requires),
            requirement_name: String::new(),
        };
        let filter = |re: &str| {
            let (_, jwks) = es256_token("{}");
            translate(&any(&JwtAuthentication {
                providers: [("a".to_string(), provider("a", &jwks, "", &[]))].into(),
                rules: vec![
                    by_regex(re, need(T::AllowMissing(p::Empty {}))),
                    rule("/", need(T::ProviderName("a".into()))),
                ],
                ..Default::default()
            }))
        };
        let c = filter("/public|/public/x").unwrap();
        let none = |_: &str| None;
        let wrong: Vec<_> = [
            ("/public", true),
            ("/public/x", true),
            ("/public/x?a=/z", true),
            ("/admin/public", false),
            ("/public/xy", false),
            ("/admin?a=/public", false),
        ]
        .into_iter()
        .filter(|(p, ok)| authenticate(&c, b"GET", p.as_bytes(), &none).is_ok() != *ok)
        .collect();
        assert!(wrong.is_empty(), "wrong decisions: {wrong:?}");
        let accepted: Vec<&str> = ["(", "/a)|(?:/b", "(?x)/a # note"]
            .into_iter()
            .filter(|re| filter(re).is_ok())
            .collect();
        assert!(accepted.is_empty(), "accepted: {accepted:?}");
    }

    /// B-1072: 規則の正規表現を評価できないパス（前の Wasm のフィルタが書いた値だけが来得る）は、次の規則へ進まずに断る（規則が
    /// 残っていなくても素通ししない）
    #[test]
    fn b1072_unevaluable_path_does_not_skip_a_rule() {
        use super::super::model::{FullRegex, PathMatch};
        let mut c = cfg();
        c.rules = vec![(
            PathMatch::Regex(FullRegex::new("/admin.*").unwrap()),
            Requirement::Provider("origins-0".into(), vec![]),
        )];
        let none = |_: &str| None;
        for (path, want) in [
            (&b"/other"[..], None),
            (b"/admin", Some("Jwt is missing")),
            (b"/admin\xff", Some("Jwt verification fails")),
        ] {
            let r = authenticate(&c, b"GET", path, &none);
            assert_eq!(r.err(), want.map(|m| (401, m)), "{path:?}");
        }
    }
}
