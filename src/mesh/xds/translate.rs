//! Envoy の xDS v3 のリソース → メッシュモデル（F-222）。
//!
//! istiod が生成する設定を基準に、扱う型を列挙して変換する。知らない `typed_config` は、任意
//! （`is_optional`）なら無視して記録し、そうでなければそのリソースを拒否する（NACK。`error_detail` に型名）。
//! 認可のフィルタ（RBAC 等）は黙って落とさない（ポリシーの抜けがセキュリティ事故になる。F-220）。

use super::proto as p;
use crate::mesh::httpcore::{
    config_added_header, config_host, config_path, config_value, is_framing_header,
    is_proxy_set_header, note_closed, note_closed_leaf, note_ignored, notes_mark, prefix_notes,
    CLOSED_ROUTE_BODY, CLOSED_ROUTE_STATUS,
};
use crate::mesh::model::*;
use crate::mesh::state::Registry;
use crate::mesh::wire::{self, decode_any, Seg, Unreads};
use bytes::Bytes;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub type R<T> = Result<T, String>;

// ---------------------------------------------------------------------------
// 共通
// ---------------------------------------------------------------------------

fn dur(d: &Option<p::Duration>) -> Option<Duration> {
    d.as_ref().map(|d| d.to_std())
}

/// 0 は無制限（None）。
fn dur_nonzero(d: &Option<p::Duration>) -> Option<Duration> {
    dur(d).filter(|d| !d.is_zero())
}

pub fn string_matcher(m: &p::StringMatcher) -> R<StringMatcher> {
    let pattern = match &m.pattern {
        Some(p::string_matcher::Pattern::Exact(s)) => StrMatch::Exact(s.clone()),
        Some(p::string_matcher::Pattern::Prefix(s)) => StrMatch::Prefix(s.clone()),
        Some(p::string_matcher::Pattern::Suffix(s)) => StrMatch::Suffix(s.clone()),
        Some(p::string_matcher::Pattern::Contains(s)) => StrMatch::Contains(s.clone()),
        Some(p::string_matcher::Pattern::SafeRegex(r)) => {
            StrMatch::Regex(FullRegex::new(&r.regex)?)
        }
        // B-1023: 読めない照合を「何にでも一致」にしない（以前は `Prefix("")`）
        Some(p::string_matcher::Pattern::Custom(_)) => {
            return Err("unsupported string matcher: custom".into())
        }
        None => return Err("string matcher without a supported pattern".into()),
    };
    Ok(StringMatcher {
        pattern,
        ignore_case: m.ignore_case,
    })
}

/// `RegexMatchAndSubstitute`。正規表現は全体一致にしない（一致した所を全部置き換える）。置き換えの文字列の参照は `\N`（1 桁。
/// `\0` は一致の全体）と `\\` で、regex クレートの書き方（`${N}`・`$$`）に直しておく。読めない参照は拒否する。
// B-1024: 以前は要求ごとに `\` を `$` に替えただけで、`\1two` が `1two` という名前の参照になって消えた
fn regex_rewrite(rr: &p::RegexMatchAndSubstitute) -> R<(regex::Regex, String)> {
    let pat = rr
        .pattern
        .as_ref()
        .ok_or("regex_rewrite without a pattern")?;
    // B-1218: 結果は要求の行に入る。取り出す部分は解析を通った要求のパスから来る（空白・制御文字が無い）ので、置き換えの
    // 文字列を調べれば、当てた結果も調べた事になる
    config_path("regex_rewrite.substitution", &rr.substitution)?;
    let re = regex::Regex::new(&pat.regex)
        .map_err(|e| format!("invalid regex '{}': {}", pat.regex, e))?;
    let mut out = String::with_capacity(rr.substitution.len() + 8);
    let mut it = rr.substitution.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('\\') => out.push('\\'),
                Some(d)
                    if d.to_digit(10)
                        .is_some_and(|n| (n as usize) < re.captures_len()) =>
                {
                    out.extend(['$', '{', d, '}'])
                }
                _ => {
                    return Err(format!(
                        "invalid regex substitution '{}' for '{}'",
                        rr.substitution, pat.regex
                    ))
                }
            },
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    Ok((re, out))
}

pub fn header_match(h: &p::HeaderMatcher) -> R<HeaderMatch> {
    use p::header_matcher::Specifier as S;
    let kind = match &h.specifier {
        Some(S::ExactMatch(s)) => HeaderMatchKind::Str(StringMatcher::exact(s)),
        Some(S::PrefixMatch(s)) => HeaderMatchKind::Str(StringMatcher {
            pattern: StrMatch::Prefix(s.clone()),
            ignore_case: false,
        }),
        Some(S::SuffixMatch(s)) => HeaderMatchKind::Str(StringMatcher {
            pattern: StrMatch::Suffix(s.clone()),
            ignore_case: false,
        }),
        Some(S::ContainsMatch(s)) => HeaderMatchKind::Str(StringMatcher {
            pattern: StrMatch::Contains(s.clone()),
            ignore_case: false,
        }),
        Some(S::SafeRegexMatch(r)) => HeaderMatchKind::Str(StringMatcher {
            pattern: StrMatch::Regex(FullRegex::new(&r.regex)?),
            ignore_case: false,
        }),
        Some(S::RangeMatch(r)) => HeaderMatchKind::Range(r.start..r.end),
        Some(S::PresentMatch(b)) => HeaderMatchKind::Present(*b),
        Some(S::StringMatch(m)) => HeaderMatchKind::Str(string_matcher(m)?),
        None => HeaderMatchKind::Present(true),
    };
    Ok(HeaderMatch {
        name: h.name.to_ascii_lowercase(),
        kind,
        invert: h.invert_match,
        treat_missing_as_empty: h.treat_missing_header_as_empty,
    })
}

/// ヘッダの足し込みと削除。足し込めない名前・値（[`config_added_header`]）と、読めない操作は失敗にする。プロキシが自分で決めるヘッダへの
/// 足し込みと、本文の切れ目を決めるヘッダの削除は、その操作だけを落として指摘する。`field` は足し込みの欄の名前
fn header_ops(field: &str, add: &[p::HeaderValueOption], remove: &[String]) -> R<HeaderOps> {
    let mut ops = HeaderOps::default();
    for r in remove {
        if is_framing_header(r) {
            note_ignored(format!(
                "{}: removal of \"{r}\" is ignored; the proxy frames the message",
                field.replace("to_add", "to_remove")
            ));
            continue;
        }
        ops.remove.push(Bytes::from(r.to_ascii_lowercase()));
    }
    for o in add {
        let h = o
            .header
            .as_ref()
            .ok_or_else(|| format!("{field}: an entry without a header"))?;
        // B-1276: 知らない値を「足す」と読むと、上書きするはずのヘッダに、外から来た値が残る
        let action = match o.append_action {
            0 => AppendAction::Append,
            1 => AppendAction::AddIfAbsent,
            2 => AppendAction::Overwrite,
            3 => AppendAction::OverwriteIfExists,
            a => {
                return Err(format!(
                    "{field}: unknown append_action {a} for header \"{}\"",
                    crate::config::shown(&h.key)
                ))
            }
        };
        if is_proxy_set_header(&h.key) {
            note_ignored(format!(
                "{field}: header \"{}\" is set by the proxy; this operation is ignored",
                h.key
            ));
            continue;
        }
        let value = if !h.raw_value.is_empty() {
            Bytes::from(h.raw_value.clone())
        } else {
            Bytes::from(h.value.clone())
        };
        let action = match &o.append {
            Some(b) if b.value => AppendAction::Append,
            Some(_) => AppendAction::Overwrite,
            None => action,
        };
        config_added_header(field, &h.key, &value)?;
        ops.add.push(HeaderAdd {
            name: Bytes::from(h.key.to_ascii_lowercase()),
            value,
            action,
        });
    }
    Ok(ops)
}

pub(super) fn cidr(c: &p::CidrRange) -> R<Cidr> {
    let addr = c
        .address_prefix
        .parse()
        .map_err(|_| format!("invalid CIDR prefix '{}'", c.address_prefix))?;
    let max: u8 = match addr {
        std::net::IpAddr::V4(_) => 32,
        std::net::IpAddr::V6(_) => 128,
    };
    let len = match &c.prefix_len {
        None => max,
        // B-1032: 切り詰めると、256 が 0（全部のアドレス）になる
        Some(l) => u8::try_from(l.value)
            .ok()
            .filter(|l| *l <= max)
            .ok_or_else(|| {
                format!(
                    "invalid CIDR prefix length {} for '{}'",
                    l.value, c.address_prefix
                )
            })?,
    };
    Ok(Cidr { addr, len })
}

/// `Struct` の文字列フィールドを (k, v) の組にする。
fn struct_strings(s: &p::Struct) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = s
        .fields
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    v.sort();
    v
}

/// `Struct` の文字列でない値を持つ鍵（複数なら順で最初の物）
fn non_string_key(s: &p::Struct) -> Option<&str> {
    let odd = s.fields.iter().filter(|(_, v)| v.as_str().is_none());
    odd.map(|(k, _)| k.as_str()).min()
}

/// ECDS で届いた HTTP フィルタ（`TypedExtensionConfig.typed_config`）を変換する。
/// Istio の WasmPlugin は Wasm、pilot-agent が取得に失敗して差し替えたものは RBAC（拒否）か何もしないフィルタ。
pub fn ecds_filter(name: &str, any: &p::Any) -> R<HttpFilterCfg> {
    let ty = inner_type(any);
    if ty == p::T_WASM {
        let (w, found) = wire::decode_any_lossy::<p::WasmFilter>(any, p::T_WASM)
            .map_err(|e| format!("invalid Wasm filter: {e}"))?;
        let pc = w.config.unwrap_or_default();
        let fail_open = envoy_fail_open(&pc);
        // 読めない欄の在る設定も、モジュールを読み込めない時と同じに、書き手の選んだ失敗の扱い（`failure_policy`）に従う
        let plugin = wire::settle_found::<p::WasmFilter>(found)
            .map_err(|e| format!("invalid Wasm filter: {e}"))
            .and_then(|()| wasm_plugin(name, &pc));
        return match plugin {
            Ok(f) => Ok(f),
            Err(e) if fail_open => {
                ftlog::warn!("[mesh] wasm plugin {} disabled (fail open): {}", name, e);
                Ok(HttpFilterCfg::Noop)
            }
            Err(e) => Err(e),
        };
    }
    if ty == T_HTTP_RBAC {
        // 読めない規則は、受け口の認可と同じに葉だけを閉じて当てる（前の版を残すと、足した規則が効かない）
        return super::rbac::http_rbac(any).map(|c| HttpFilterCfg::Rbac(Arc::new(c)));
    }
    if ty == T_STATS || ty == T_GRPC_STATS || PEER_EXCHANGE_TYPES.contains(&ty.as_str()) {
        return Ok(HttpFilterCfg::Noop);
    }
    Err(format!("unsupported ECDS filter {} ({})", name, ty))
}

/// Envoy の `failure_policy`（UNSPECIFIED=0・FAIL_RELOAD=1・FAIL_CLOSED=2・FAIL_OPEN=3）で fail open か。
/// UNSPECIFIED は非推奨の `fail_open` に従う（B-298。以前は FAIL_RELOAD を fail open と読んでいた）。知らない値は閉じる
fn envoy_fail_open(pc: &p::WasmPluginConfig) -> bool {
    match pc.failure_policy {
        0 => pc.fail_open,
        v => v == 3,
    }
}

#[cfg(feature = "wasm")]
fn wasm_plugin(name: &str, pc: &p::WasmPluginConfig) -> R<HttpFilterCfg> {
    let vm = pc
        .vm_config
        .as_ref()
        .ok_or("Wasm plugin without vm_config")?;
    let path = match vm
        .code
        .as_ref()
        .and_then(|c| c.local.as_ref())
        .and_then(|d| d.specifier.as_ref())
    {
        Some(p::data_source::Specifier::Filename(f)) => f.clone(),
        _ => return Err("Wasm plugin without a local module file".into()),
    };
    let configuration = pc
        .configuration
        .as_ref()
        .map(any_bytes)
        .transpose()?
        .unwrap_or_default();
    let policy = crate::wasm::FailurePolicy::from_envoy(pc.fail_open, pc.failure_policy);
    let w = crate::mesh::wasm::load(name, &path, &pc.root_id, configuration, policy)?;
    Ok(HttpFilterCfg::Wasm(Arc::new(w)))
}

#[cfg(not(feature = "wasm"))]
fn wasm_plugin(_name: &str, _pc: &p::WasmPluginConfig) -> R<HttpFilterCfg> {
    Err("this veil is built without Proxy-Wasm (the `wasm` feature)".into())
}

/// Wasm の `configuration`（`StringValue`・`BytesValue`・`Struct`）をプラグインに渡すバイト列にする。読めなければ失敗に
/// する（空の設定で動かすと、設定した検査をしないフィルタになる）。
#[cfg(feature = "wasm")]
fn any_bytes(a: &p::Any) -> R<Vec<u8>> {
    let url = a.type_url.as_str();
    let read = if url == T_STRING_VALUE {
        decode_any::<p::StringValue>(a, url).map(|v| v.value.into_bytes())
    } else if url == T_BYTES_VALUE {
        decode_any::<p::BytesValue>(a, url).map(|v| v.value)
    } else if url == T_STRUCT {
        decode_any::<p::Struct>(a, url).map(|s| super::struct_to_json(&s).to_string().into_bytes())
    } else {
        Ok(a.value.clone())
    };
    read.map_err(|e| format!("invalid Wasm plugin configuration: {e}"))
}

fn is_typed_struct(any: &p::Any) -> bool {
    any.type_url == p::T_TYPED_STRUCT_UDPA || any.type_url == p::T_TYPED_STRUCT_XDS
}

/// TypedStruct の中身（JSON の文字列）。
fn typed_struct_json(any: &p::Any) -> String {
    decode_any::<p::TypedStruct>(any, &any.type_url)
        .ok()
        .and_then(|ts| ts.value)
        .map(|v| super::struct_to_json(&v).to_string())
        .unwrap_or_default()
}

/// Istio の拡張フィルタ（TypedStruct で包まれる）の実際の型 URL。
fn inner_type(any: &p::Any) -> String {
    if any.type_url == p::T_TYPED_STRUCT_UDPA || any.type_url == p::T_TYPED_STRUCT_XDS {
        if let Ok(ts) = decode_any::<p::TypedStruct>(any, &any.type_url) {
            return ts.type_url;
        }
    }
    any.type_url.clone()
}

// ---------------------------------------------------------------------------
// フィルタ・拡張の型
// ---------------------------------------------------------------------------

// B-1294: 型は URL の全体で比べる（部分一致は、語を足した別の型を同じ物に読み、読み飛ばす）。出どころは istio 1.31.1 の
// `pilot/pkg/xds/filters/filters.go`・`pilot/pkg/networking/core/listener_waypoint.go`・`pilot/pkg/model/telemetry.go`・
// `pkg/wasm/convert.go` と `tests/fixtures/istio/` の控え。istiod の出す型をここから落とすと、正しい設定の鎖が閉じる
const T_STATS: &str = "type.googleapis.com/stats.PluginConfig";
const T_ALPN: &str =
    "type.googleapis.com/istio.envoy.config.filter.http.alpn.v2alpha1.FilterConfig";
const T_GRPC_STATS: &str =
    "type.googleapis.com/envoy.extensions.filters.http.grpc_stats.v3.FilterConfig";
/// 相手の観測の情報の交換（HTTP フィルタの `istio.metadata_exchange`）の型
const PEER_EXCHANGE_TYPES: [&str; 2] = [
    "type.googleapis.com/io.istio.http.peer_metadata.Config",
    p::T_METADATA_EXCHANGE,
];
const T_HTTP_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC";
const T_NET_RBAC: &str = "type.googleapis.com/envoy.extensions.filters.network.rbac.v3.RBAC";
const T_HTTP_SET_FILTER_STATE: &str =
    "type.googleapis.com/envoy.extensions.filters.http.set_filter_state.v3.Config";
const T_NET_SET_FILTER_STATE: &str =
    "type.googleapis.com/envoy.extensions.filters.network.set_filter_state.v3.Config";
/// istiod は出さない（EnvoyFilter で足す）
const T_CONNECTION_LIMIT: &str =
    "type.googleapis.com/envoy.extensions.filters.network.connection_limit.v3.ConnectionLimit";
const T_TLS_INSPECTOR: &str =
    "type.googleapis.com/envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector";
const T_HTTP_INSPECTOR: &str =
    "type.googleapis.com/envoy.extensions.filters.listener.http_inspector.v3.HttpInspector";
const T_ORIGINAL_DST: &str =
    "type.googleapis.com/envoy.extensions.filters.listener.original_dst.v3.OriginalDst";
const T_RAW_BUFFER: &str =
    "type.googleapis.com/envoy.extensions.transport_sockets.raw_buffer.v3.RawBuffer";
const T_STRING_VALUE: &str = "type.googleapis.com/google.protobuf.StringValue";
#[cfg(feature = "wasm")]
const T_BYTES_VALUE: &str = "type.googleapis.com/google.protobuf.BytesValue";
#[cfg(feature = "wasm")]
const T_STRUCT: &str = "type.googleapis.com/google.protobuf.Struct";
/// `filter_chain_matcher` の入力の型の前半（後ろは入力の名前）
const T_MATCH_INPUTS: &str =
    "type.googleapis.com/envoy.extensions.matching.common_inputs.network.v3.";

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

/// SAN の条件（`match_typed_subject_alt_names`。無ければ廃止された `match_subject_alt_names`。両方在れば後者は
/// 見ない〈欄の意味。足し合わせると、指定より広く通す〉）。照合できない条件は拒否する（捨てると、条件の無い検証か、
/// 何にでも一致する条件になる。B-1025）。
fn san_matchers(v: Option<&p::CertificateValidationContext>) -> R<Vec<SanMatcher>> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    reject_unsupported_validation(v)?;
    let one = |kind: Option<SanKind>, m: Option<&p::StringMatcher>| -> R<SanMatcher> {
        let m = m
            .filter(|m| m.pattern.is_some())
            .ok_or("unsupported subject alt name matcher (no known pattern)")?;
        let matcher = string_matcher(m)?;
        Ok(SanMatcher { kind, matcher })
    };
    if v.match_typed_subject_alt_names.is_empty() {
        let old = v.match_subject_alt_names.iter();
        return old.map(|m| one(None, Some(m))).collect();
    }
    let typed = v.match_typed_subject_alt_names.iter();
    typed
        .map(|m| {
            let kind = match m.san_type {
                2 => SanKind::Dns,
                3 => SanKind::Uri,
                t => {
                    return Err(format!(
                        "unsupported subject alt name type {t} (only DNS and URI are supported)"
                    ))
                }
            };
            one(Some(kind), m.matcher.as_ref())
        })
        .collect()
}

/// webpki が受ける連鎖の長さ（葉を除き、信頼アンカーを含む。中間は 6 枚まで）。`max_verify_depth` がこれ以上なら、
/// webpki の上限の方が厳しい。rustls-webpki を上げたら `MAX_SUB_CA_COUNT` と比べる（B-1025）。
const WEBPKI_MAX_DEPTH: u32 = 7;

/// 検査を実装していない検証の設定を拒否する（黙って捨てると、設定した検証が外れたまま接続を通す）。
/// 証明書のハッシュ・SPKI のピン留め・SCT の要求・インラインでない信頼アンカー（ファイル・環境変数・
/// ディレクトリの監視・証明書の提供者・システムのルート）・独自の検証器（B-442）・webpki の上限より短い連鎖の
/// 上限・`trusted_ca` の中の失効リスト（B-1025）。失効リスト（`crl`）は
/// 拒否しない（F-377。読むのは [`revocation_lists`]。B-323 から B-704 までは、空のものも含めて拒否していた）。
pub(crate) fn reject_unsupported_validation(v: &p::CertificateValidationContext) -> R<()> {
    if !v.verify_certificate_hash.is_empty() || !v.verify_certificate_spki.is_empty() {
        return Err("certificate pinning (verify_certificate_hash/spki) is not supported".into());
    }
    if v.require_signed_certificate_timestamp
        .as_ref()
        .is_some_and(|b| b.value)
    {
        return Err("require_signed_certificate_timestamp is not supported".into());
    }
    if v.trusted_ca.as_ref().is_some_and(|d| d.inline().is_none()) {
        return Err(
            "trusted_ca must be inline (file and environment variable sources are not supported)"
                .into(),
        );
    }
    if let Some(d) = &v.max_verify_depth {
        if d.value < WEBPKI_MAX_DEPTH {
            return Err(format!(
                "max_verify_depth {} is not supported (veil accepts chains up to depth {WEBPKI_MAX_DEPTH})",
                d.value
            ));
        }
    }
    // `trusted_ca` は失効リストも持てる（`common.proto`）。読むのは証明書だけなので、黙って捨てない
    if let Some(pem) = v.trusted_ca.as_ref().and_then(|d| d.inline()) {
        use rustls::pki_types::{pem::PemObject as _, CertificateRevocationListDer as Crl};
        if matches!(Crl::pem_slice_iter(pem).next(), Some(Ok(_))) {
            return Err(
                "certificate revocation lists inside trusted_ca are not supported; put them in crl"
                    .into(),
            );
        }
    }
    if v.watched_directory.is_some()
        || v.ca_certificate_provider_instance.is_some()
        || v.system_root_certs.is_some()
        || v.custom_validator_config.is_some()
    {
        return Err(
            "only an inline trusted_ca or an SDS validation context is supported as a trust anchor"
                .into(),
        );
    }
    Ok(())
}

/// 失効リストのファイルの大きさの上限（10 万件の失効リストで約 4 MB。F-377）。
const CRL_FILE_MAX: u64 = 32 * 1024 * 1024;

/// 検証コンテキストの失効リスト（`crl` と `only_verify_leaf_cert_crl`。F-377）。
///
/// 制御のスレッド（SDS の秘密・xDS の TLS コンテキストの適用）で呼ぶ。ファイルはここで読み、ハンドシェイクでは
/// 読まない。`crl` が無い・中身の指定が無い・空・空白だけは `None`（失効リストなし。Envoy と同じく、istio-agent が
/// 既定で送る空の `ca-crl.pem` はこれ。B-704）。読めないファイル・環境変数・壊れた PEM は誤り（NACK）。
pub fn revocation_lists(
    v: &p::CertificateValidationContext,
) -> R<Option<crate::mesh::identity::RevocationLists>> {
    revocation_lists_and_file(v).map(|(l, _)| l)
}

/// [`revocation_lists`] と、失効リストをファイルで指していれば、読んだファイルの印（読んだ記述子の `fstat`）。
/// SDS の秘密の失効リストのファイルを見張るのに使う（F-377。中身が空でも印を返す。空から中身のある失効リストへの
/// 差し替えも見る）。
pub fn revocation_lists_and_file(
    v: &p::CertificateValidationContext,
) -> R<(
    Option<crate::mesh::identity::RevocationLists>,
    Option<CrlFileId>,
)> {
    use p::data_source::Specifier as S;
    let Some(src) = &v.crl else {
        return Ok((None, None));
    };
    let only_leaf = v.only_verify_leaf_cert_crl;
    match &src.specifier {
        None => Ok((None, None)),
        Some(S::InlineBytes(b)) => {
            crate::mesh::identity::RevocationLists::from_pem(b, only_leaf).map(|l| (l, None))
        }
        Some(S::InlineString(t)) => {
            crate::mesh::identity::RevocationLists::from_pem(t.as_bytes(), only_leaf)
                .map(|l| (l, None))
        }
        Some(S::Filename(path)) => {
            let read = read_crl_file(path).and_then(|(pem, id)| {
                crate::mesh::identity::RevocationLists::from_pem(&pem, only_leaf)
                    .map(|l| (l, Some(id)))
                    .map_err(|e| format!("{path}: {e}"))
            });
            if read.is_err() {
                // 設定は正しくてもファイルの状態で失敗する。当て済みのクラスタを、これで閉じない
                wire::note_environment();
            }
            read
        }
        Some(S::EnvironmentVariable(_)) => Err(
            "certificate revocation lists (crl) from an environment variable are not supported"
                .into(),
        ),
    }
}

/// 失効リストのファイルの印（開いた記述子の `fstat` の装置・inode・大きさ・更新時刻・状態の変更時刻）。ConfigMap の
/// `..data` の付け替え（別の inode）も、その場の書き換え（大きさ・時刻）も変わる（F-377）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrlFileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl CrlFileId {
    fn of(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        CrlFileId {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

/// 失効リストのファイルを開き、読まずに印だけを返す（見張りの確かめ。開けない・普通のファイルでなければ `None`）。
pub fn crl_file_id(path: &str) -> Option<CrlFileId> {
    let f = open_crl_file(path).ok()?;
    let m = f.metadata().ok()?;
    m.is_file().then(|| CrlFileId::of(&m))
}

// 理由付き allow: 失効リストを開くのは設定の組み立てと SDS のスレッドだけ（データプレーン外）
#[allow(clippy::disallowed_methods)]
fn open_crl_file(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// 失効リストのファイルを読む（制御のスレッドだけ。F-377）。普通のファイルだけを上限まで読む（FIFO・装置で
/// SDS・xDS のスレッドを止めない。`O_NONBLOCK` で開くので FIFO の open も待たない）。誤りの文はパスを名指し、
/// 中身は載せない（NACK として制御プレーンへ返るため）。
fn read_crl_file(path: &str) -> R<(Vec<u8>, CrlFileId)> {
    use std::io::Read as _;
    let err =
        |e: std::io::Error| format!("cannot read the certificate revocation list {path}: {e}");
    let f = open_crl_file(path).map_err(err)?;
    let meta = f.metadata().map_err(err)?;
    if !meta.is_file() {
        return Err(format!(
            "the certificate revocation list {path} is not a regular file"
        ));
    }
    let too_large =
        || format!("the certificate revocation list {path} is larger than {CRL_FILE_MAX} bytes");
    if meta.len() > CRL_FILE_MAX {
        return Err(too_large());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(CRL_FILE_MAX + 1)
        .read_to_end(&mut buf)
        .map_err(err)?;
    if buf.len() as u64 > CRL_FILE_MAX {
        return Err(too_large());
    }
    Ok((buf, CrlFileId::of(&meta)))
}

/// 共通の TLS 設定の値（自分の証明書の名前・信頼アンカーの名前・SAN の条件・インラインの信頼アンカーの名前の
/// 貸し出し）。貸し出しは rustls の設定を作り終えるまで持つ（その間に `prune_inline_roots` に消させない。F-377）。
type CommonTls = (
    Option<String>,
    Option<String>,
    Vec<SanMatcher>,
    Option<Arc<crate::mesh::identity::InlineRootsLease>>,
);

const CERT_PROVIDER: &str =
    "certificate providers are not supported as a validation context (use SDS or an inline trusted_ca)";

/// 共通の TLS 設定から（自分の証明書の名前・信頼アンカーの名前・SAN の条件・貸し出し）。
fn common_tls(c: &p::CommonTlsContext) -> R<CommonTls> {
    // 参照された秘密（ゲートウェイの credentialName・DestinationRule の credentialName 等）を SDS で購読し、
    // 準備の判定で待つ参照として集める（B-706）
    for sc in &c.tls_certificate_sds_secret_configs {
        crate::mesh::envoy::sds::reference(sc);
    }
    use p::common_tls_context::ValidationContextType as V0;
    match &c.validation_context_type {
        Some(V0::CombinedValidationContext(cv)) => {
            if let Some(s) = &cv.validation_context_sds_secret_config {
                crate::mesh::envoy::sds::reference(s);
            }
        }
        Some(V0::ValidationContextSdsSecretConfig(s)) => crate::mesh::envoy::sds::reference(s),
        _ => {}
    }
    let cert = c
        .tls_certificate_sds_secret_configs
        .first()
        .map(|s| s.name.clone());
    if c.custom_handshaker.is_some() {
        return Err("custom_handshaker is not supported".into());
    }
    use p::common_tls_context::ValidationContextType as V;
    let mut lease = None;
    let (roots, sans) = match &c.validation_context_type {
        // B-1025: 検証の指定は在るが信頼アンカーを読めない形を、指定の無い形（`None`・空の検証コンテキスト = 検証
        // しない）と分けて拒否する。以前はどちらも信頼アンカー無しになり、上流のどの証明書も通した
        Some(
            V::ValidationContextCertificateProvider(_)
            | V::ValidationContextCertificateProviderInstance(_),
        ) => return Err(CERT_PROVIDER.into()),
        Some(V::CombinedValidationContext(cv)) => {
            if cv.validation_context_certificate_provider.is_some()
                || cv
                    .validation_context_certificate_provider_instance
                    .is_some()
            {
                return Err(CERT_PROVIDER.into());
            }
            let Some(sds) = &cv.validation_context_sds_secret_config else {
                return Err("combined_validation_context without validation_context_sds_secret_config is not supported".into());
            };
            let sans = san_matchers(cv.default_validation_context.as_ref())?;
            // F-377: 既定の側の失効リストは SDS の信頼アンカーと合わせて検査する形を持たない（Envoy は 2 つを
            // 合わせる）。中身のある失効リストと葉だけの指定は、黙って捨てずに拒否する。空の失効リストは無いのと同じ
            if let Some(dv) = &cv.default_validation_context {
                // F-431: ここのファイルは読めても断る（空の物を除く）ので、読めない事を環境の失敗に数えない（数えると、無い
                // ファイルの方が、在って中身の在るファイルより緩い）
                let (crls, _) = wire::collect(|| revocation_lists(dv));
                if crls?.is_some() {
                    return Err("a certificate revocation list (crl) in default_validation_context is not supported; put it in the SDS validation context secret".into());
                }
                if dv.only_verify_leaf_cert_crl {
                    return Err("only_verify_leaf_cert_crl in default_validation_context is not supported; put it in the SDS validation context secret".into());
                }
            }
            (Some(sds.name.clone()), sans)
        }
        Some(V::ValidationContextSdsSecretConfig(s)) => (Some(s.name.clone()), Vec::new()),
        Some(V::ValidationContext(v)) => {
            // 扱えない検証の設定（インラインでない trusted_ca 等）は先に拒否する（B-442。以前は信頼アンカー無しとして
            // 扱い、どの証明書も通していた）
            let sans = san_matchers(Some(v))?;
            let crls = revocation_lists(v)?;
            // インラインの信頼アンカー（ゲートウェイの DestinationRule 等）。失効リストがあれば、その中身も名前に
            // 入れる（同じ信頼アンカーで失効リストの違う検証コンテキストを別のものにする。F-377）。使われなくなった
            // 名前は LDS・CDS の適用の後に消す（`identity::prune_inline_roots`）
            let name = match v.trusted_ca.as_ref().and_then(|d| d.inline()) {
                Some(pem) => {
                    let prefix = crate::mesh::identity::INLINE_ROOTS_PREFIX;
                    let sha = crate::mesh::identity::cert_sha256_hex(pem);
                    let n = match &crls {
                        None => format!("{prefix}{sha}"),
                        Some(l) => format!("{prefix}{sha}:crl:{}", l.id()),
                    };
                    lease = Some(crate::mesh::identity::set_inline_roots(
                        &n,
                        pem,
                        crls.as_ref(),
                    )?);
                    Some(n)
                }
                // 信頼アンカーの無い失効リストは検査する相手が無い（黙って捨てない）
                None if crls.is_some() => {
                    return Err("a certificate revocation list (crl) requires trusted_ca".into())
                }
                None => None,
            };
            (name, sans)
        }
        None => (None, Vec::new()),
    };
    // 信頼アンカー無しの SAN の条件は、誰でも作れる自己署名の証明書で満たせるので拒否する（Envoy と同じ。B-323）
    if roots.is_none() && !sans.is_empty() {
        return Err("subject alt name matchers require trusted_ca".into());
    }
    Ok((cert, roots, sans, lease))
}

/// TLS 1.2 のスイートの OpenSSL の形の名前（大小文字は問わない）。rustls に無い名前は `None`
fn tls12_suite(name: &str) -> Option<rustls::CipherSuite> {
    use rustls::CipherSuite as C;
    [
        (
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ),
        (
            "ECDHE-ECDSA-AES256-GCM-SHA384",
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        ),
        (
            "ECDHE-ECDSA-CHACHA20-POLY1305",
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ),
        (
            "ECDHE-RSA-AES128-GCM-SHA256",
            C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        ),
        (
            "ECDHE-RSA-AES256-GCM-SHA384",
            C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        ),
        (
            "ECDHE-RSA-CHACHA20-POLY1305",
            C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        ),
    ]
    .into_iter()
    .find(|(n, _)| n.eq_ignore_ascii_case(name))
    .map(|(_, s)| s)
}

fn curve(name: &str) -> Option<rustls::NamedGroup> {
    use rustls::NamedGroup as G;
    match name {
        "X25519" => Some(G::X25519),
        "P-256" => Some(G::secp256r1),
        "P-384" => Some(G::secp384r1),
        "P-521" => Some(G::secp521r1),
        "X25519MLKEM768" => Some(G::X25519MLKEM768),
        _ => None,
    }
}

/// 一覧の要素を名前に分ける。要素は `[A|B]`（同じ優先の組）の形と、区切り（`:`・`,`・`;`・空白）でつないだ形を取る
fn list_names(list: &[String]) -> impl Iterator<Item = &str> {
    list.iter()
        .flat_map(|s| s.split([':', ',', ';', ' ', '|', '[', ']']))
        .filter(|s| !s.is_empty())
}

/// 使わない名前の警告の行（同じ行は 1 度だけ出る）
fn dropped_names(field: &str, names: &[&str]) {
    if !names.is_empty() {
        wire::tell_once(crate::config::bounded_line(
            &format!(
                "[mesh] tls_params.{field}: ignoring names veil does not support: {}",
                names.join(", ")
            ),
            crate::config::MAX_LOAD_ERROR_BYTES,
        ));
    }
}

/// `tls_params` から rustls の構成の絞り（B-1027）。`None` = 絞りなし（指定の無い時と同じ構成）。守れない指定は誤り
/// （NACK）。一覧は許す物の並びなので、使えない名前は捨ててよい（名指しの無い物は増えない）。除く指定（`!`・`-`）は、
/// 捨てると許す範囲が広がるので断る。`prefer_client_ciphers` は受け側の欄（真なら、一覧の順でなくクライアントの順）。
/// 制御のスレッドで、訳す時にだけ呼ぶ。
fn tls_restriction(
    params: Option<&p::TlsParameters>,
    prefer_client_ciphers: bool,
) -> R<Option<crate::mesh::identity::TlsRestriction>> {
    use crate::mesh::identity::{TlsRestriction, PROVIDER};
    static TLS12_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
    static TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
    let Some(t) = params else { return Ok(None) };
    if !t.signature_algorithms.is_empty() {
        return Err("tls_params.signature_algorithms is not supported".into());
    }
    // veil が話すのは TLS 1.2 と 1.3。最小が 1.2 より古い指定は、1.2 から（指定より厳しい側）
    let min13 = match t.tls_minimum_protocol_version {
        0..=3 => false,
        4 => true,
        v => {
            return Err(format!(
                "unknown tls_params.tls_minimum_protocol_version {v}"
            ))
        }
    };
    let max13 = match t.tls_maximum_protocol_version {
        0 | 4 => true,
        3 => false,
        1 | 2 => {
            return Err(
                "a tls_params maximum protocol version below TLS 1.2 is not supported".into(),
            )
        }
        v => {
            return Err(format!(
                "unknown tls_params.tls_maximum_protocol_version {v}"
            ))
        }
    };
    if min13 && !max13 {
        return Err("the tls_params minimum protocol version is above the maximum".into());
    }
    let mut tls12 = !min13;
    let mut provider = (**PROVIDER).clone();

    // `cipher_suites` は TLS 1.2 だけに効く（TLS 1.3 のスイートは変えない）
    let mut listed_only = false;
    let mut tls12_off = false;
    let mut dropped = Vec::new();
    if tls12 && !t.cipher_suites.is_empty() {
        let mut listed: Vec<rustls::SupportedCipherSuite> = Vec::new();
        for name in list_names(&t.cipher_suites) {
            if name.starts_with(['!', '-']) {
                return Err(format!(
                    "tls_params.cipher_suites: the exclusion \"{}\" is not supported",
                    crate::config::shown(name)
                ));
            }
            let found = tls12_suite(name)
                .and_then(|id| PROVIDER.cipher_suites.iter().find(|s| s.suite() == id));
            match found {
                Some(s) if listed.iter().any(|l| l.suite() == s.suite()) => {}
                Some(s) => listed.push(*s),
                None => dropped.push(name),
            }
        }
        provider.cipher_suites.retain(|s| s.tls13().is_some());
        if listed.is_empty() {
            if !max13 {
                return Err("tls_params.cipher_suites: none of the listed suites is supported, and TLS 1.3 is not allowed".into());
            }
            tls12 = false;
            tls12_off = true;
        } else {
            listed_only = true;
            provider.cipher_suites.extend(listed);
        }
    }

    let mut unknown_curves = Vec::new();
    if !t.ecdh_curves.is_empty() {
        let mut groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup> = Vec::new();
        for name in list_names(&t.ecdh_curves) {
            let found = curve(name).and_then(|g| PROVIDER.kx_groups.iter().find(|k| k.name() == g));
            match found {
                Some(k) if groups.iter().any(|l| l.name() == k.name()) => {}
                Some(k) => groups.push(*k),
                None => unknown_curves.push(name),
            }
        }
        // TLS 1.3 を許さない時は、TLS 1.2 で使える群が要る（無ければどの握手もできない）
        if !groups
            .iter()
            .any(|g| max13 || g.usable_for_version(rustls::ProtocolVersion::TLSv1_2))
        {
            return Err("tls_params.ecdh_curves: none of the listed curves is supported".into());
        }
        provider.kx_groups = groups;
    }

    dropped_names("cipher_suites", &dropped);
    dropped_names("ecdh_curves", &unknown_curves);
    if tls12_off {
        // 捨てた名前の行だけでは、TLS 1.2 のクライアントが断られる理由が分からない（空の一覧は捨てた名前も無い）
        wire::tell_once(
            "[mesh] tls_params.cipher_suites: no listed name is supported, so TLS 1.2 is turned off (TLS 1.3 only)"
                .to_string(),
        );
    }
    // rustls の `ignore_client_order` は版ごとに分けられず、立てると TLS 1.3 の選び方まで veil の順に変わる（指定に無い変化で、
    // 暗号の費用が増え得る）。TLS 1.2 のスイートは全部 ECDHE + AEAD で、クライアントの順でも許す集合の中からしか選ばれないので、
    // TLS 1.3 を許す時は、一覧を許す集合としてだけ効かせる
    let server_order = listed_only && !max13 && !prefer_client_ciphers;
    let versions = match (tls12, max13) {
        (true, true) if !listed_only && t.ecdh_curves.is_empty() => return Ok(None),
        (true, true) => rustls::DEFAULT_VERSIONS,
        (true, false) => TLS12_ONLY,
        (false, _) => TLS13_ONLY,
    };
    Ok(Some(TlsRestriction {
        provider: Arc::new(provider),
        versions,
        server_order,
    }))
}

fn downstream_tls(ctx: &p::DownstreamTlsContext) -> R<Arc<DownstreamTls>> {
    let common = ctx.common_tls_context.clone().unwrap_or_default();
    let (cert, roots, sans, _lease) = common_tls(&common)?;
    let restriction = tls_restriction(common.tls_params.as_ref(), ctx.prefer_client_ciphers)?;
    let cert_name = cert.unwrap_or_else(|| "default".to_string());
    let require = ctx
        .require_client_certificate
        .as_ref()
        .map(|b| b.value)
        .unwrap_or(false)
        // SAN の条件は、クライアント証明書を必須にする（`common.proto` の `trusted_ca` の説明）。任意のままだと、証明書を
        // 出さない相手が条件を素通りする（B-1025）
        || !sans.is_empty();
    // B-442: クライアント証明書を必須にするのに信頼アンカーが無ければ拒否する（以前は証明書を求めずに受けていた）
    if require && roots.is_none() {
        return Err("require_client_certificate needs a trusted CA (validation context)".into());
    }
    // istio-peer-exchange（TCP の metadata exchange）は交渉しない（交換を実装するまで。交渉すると
    // Envoy のクライアントがストリームの先頭に交換のヘッダを書く）
    let alpn: Vec<Vec<u8>> = common
        .alpn_protocols
        .iter()
        .filter(|a| a.as_str() != "istio-peer-exchange")
        .map(|a| a.as_bytes().to_vec())
        .collect();
    let server_config = crate::mesh::identity::server_config_with(
        &cert_name,
        roots.as_deref(),
        sans.clone(),
        require,
        &alpn,
        restriction.as_ref(),
    )?;
    let server_config_no_alpn = crate::mesh::identity::server_config_with(
        &cert_name,
        roots.as_deref(),
        sans.clone(),
        require,
        &[],
        restriction.as_ref(),
    )?;
    Ok(Arc::new(DownstreamTls {
        require_client_cert: require,
        alpn,
        san_matchers: sans,
        cert_name,
        validation_name: roots,
        server_config,
        server_config_no_alpn,
    }))
}

/// `auto_sni` はクラスタが要求の Host を TLS の名前にするか（[`ClusterCfg::auto_sni`]）。そのときは HTTP の接続の
/// 名前が IP でも証明書を検査する（B-375）。
pub fn upstream_tls(ctx: &p::UpstreamTlsContext, auto_sni: bool) -> R<Arc<UpstreamTls>> {
    let common = ctx.common_tls_context.clone().unwrap_or_default();
    let (cert, roots, sans, _lease) = common_tls(&common)?;
    let restriction = tls_restriction(common.tls_params.as_ref(), false)?;
    // B-1025: SNI の名前での SAN の検査。SAN の条件の無い検証は SNI の名前を検査するので、信頼アンカーと SNI が在れば
    // そのまま効く（IP の名前も検査する）。効かない形は拒否する（以前は読まなかった）
    let by_sni = ctx.auto_sni_san_validation;
    if by_sni && (roots.is_none() || !sans.is_empty() || (ctx.sni.is_empty() && !auto_sni)) {
        return Err("auto_sni_san_validation needs a trusted CA and an SNI, and cannot be combined with subject alt name matchers".into());
    }
    let xds_alpn: Vec<&[u8]> = common.alpn_protocols.iter().map(|a| a.as_bytes()).collect();
    let mesh_mtls = common
        .alpn_protocols
        .iter()
        .any(|a| a == "istio" || a == "istio-peer-exchange");
    // TCP: istio-peer-exchange は提示しない（受け側の Envoy が metadata exchange を始めるため。
    // 交換を実装するまでは `istio` だけでフィルタチェーンに一致させる）
    let tcp_alpn: Vec<&[u8]> = xds_alpn
        .iter()
        .copied()
        .filter(|a| *a != b"istio-peer-exchange")
        .collect();
    let (h1, h2): (Vec<&[u8]>, Vec<&[u8]>) = if mesh_mtls {
        (
            vec![b"istio-http/1.1", b"istio", b"http/1.1"],
            vec![b"istio-h2", b"istio", b"h2"],
        )
    } else if xds_alpn.is_empty() {
        (vec![b"http/1.1"], vec![b"h2", b"http/1.1"])
    } else {
        (xds_alpn.clone(), xds_alpn.clone())
    };
    let mk = |alpn: &[&[u8]], verify_ip_name: bool| {
        crate::mesh::identity::client_config_with(
            cert.as_deref(),
            roots.as_deref(),
            sans.clone(),
            alpn,
            verify_ip_name,
            restriction.as_ref(),
        )
    };
    Ok(Arc::new(UpstreamTls {
        id: TlsId::issue(),
        sni: ctx.sni.clone(),
        san_matchers: sans.clone(),
        tcp: mk(&tcp_alpn, by_sni)?,
        h1: mk(&h1, auto_sni || by_sni)?,
        h2: mk(&h2, auto_sni || by_sni)?,
        mesh_mtls,
        transport: None,
        principal: match sans.as_slice() {
            [m] => match &m.matcher.pattern {
                StrMatch::Exact(id) if id.starts_with("spiffe://") => Some(Arc::from(id.as_str())),
                _ => None,
            },
            _ => None,
        },
        trust_gen: crate::mesh::identity::trust_generation(),
        regen: Default::default(),
    }))
}

/// 中身（`typed_config`）の無い transport socket。平文でよいのは `raw_buffer` だけ（TLS の指定を平文として受けない。
/// B-1025）。
fn unconfigured_socket(ts: &p::TransportSocket) -> R<()> {
    match ts.name.as_str() {
        "envoy.transport_sockets.raw_buffer" | "raw_buffer" => Ok(()),
        n => Err(format!(
            "transport socket '{}' without typed_config",
            crate::config::shown(n)
        )),
    }
}

/// 平文と読める transport socket か。TLS のほか、読めない物も平文でないとする
fn plaintext_socket(ts: &p::TransportSocket) -> bool {
    match &ts.typed_config {
        None => unconfigured_socket(ts).is_ok(),
        Some(any) if any.type_url == p::T_INTERNAL_UPSTREAM => {
            wire::decode_any_lossy::<p::InternalUpstreamTransport>(any, p::T_INTERNAL_UPSTREAM)
                .ok()
                .and_then(|(iu, _)| iu.transport_socket)
                .is_some_and(|ts| plaintext_socket(&ts))
        }
        Some(any) => any.type_url == T_RAW_BUFFER,
    }
}

/// クラスタが、上流への接続のどれかに TLS を求めるか（読めない送り方も、求める側に数える）。断った更新の側に使う
/// ので、TLS を多めに言ってよい
// F-431
pub(super) fn asks_for_tls(c: &p::Cluster) -> bool {
    let matched = c.transport_socket_matches.iter();
    c.transport_socket
        .iter()
        .map(Some)
        .chain(matched.map(|m| m.transport_socket.as_ref()))
        .any(|ts| ts.is_none_or(|ts| !plaintext_socket(ts)))
}

/// クラスタに平文で送る道が在るか。数え方は、変換（[`cluster_with`]）と接続先ごとの選び方（`ClusterCfg::tls_for`）に
/// 合わせる: 一致の表を前から見て、条件の空の項（文字列の値が 1 つも無い物も空）で終わり。抜ければ `transport_socket`。
/// ORIGINAL_DST の相手はメタデータを持たないので、条件の在る項は当たらない。当てた版に使うので、平文の道を多めに言って
/// よい
// F-431
pub(super) fn allows_plaintext(c: &p::Cluster) -> bool {
    let original_dst = c.r#type == 4;
    for m in &c.transport_socket_matches {
        let unconditional = m
            .r#match
            .as_ref()
            .is_none_or(|s| struct_strings(s).is_empty());
        if original_dst && !unconditional {
            continue;
        }
        if m.transport_socket.as_ref().is_some_and(plaintext_socket) {
            return true;
        }
        if unconditional {
            return false;
        }
    }
    c.transport_socket.as_ref().is_none_or(plaintext_socket)
}

/// クラスタの 2 つの版で、相手ごとの平文・TLS の分かれ方が同じか。種類、一致の表の条件の並び、項ごとと表を抜けた時の
/// 平文かどうか、表が在れば接続先（静的・DNS のクラスタは、接続先のメタデータが送り方を選ぶ）を比べる。TLS の中身
/// （CA・SAN・SNI）は比べない
// F-431
pub(super) fn same_tls_choice(a: &p::Cluster, b: &p::Cluster) -> bool {
    let (x, y) = (&a.transport_socket_matches, &b.transport_socket_matches);
    a.r#type == b.r#type
        && x.len() == y.len()
        && x.iter().zip(y).all(|(x, y)| {
            // `match` の無い項と、欄の無い `match` は同じ
            x.r#match
                .as_ref()
                .map(|s| &s.fields)
                .filter(|m| !m.is_empty())
                == y.r#match
                    .as_ref()
                    .map(|s| &s.fields)
                    .filter(|m| !m.is_empty())
                && x.transport_socket.as_ref().is_some_and(plaintext_socket)
                    == y.transport_socket.as_ref().is_some_and(plaintext_socket)
        })
        && a.transport_socket.as_ref().is_none_or(plaintext_socket)
            == b.transport_socket.as_ref().is_none_or(plaintext_socket)
        && (x.is_empty() || a.load_assignment == b.load_assignment)
}

fn transport_socket_upstream(
    ts: &p::TransportSocket,
    auto_sni: bool,
) -> R<Option<Arc<UpstreamTls>>> {
    let Some(any) = &ts.typed_config else {
        return unconfigured_socket(ts).map(|()| None);
    };
    if any.type_url == p::T_UPSTREAM_TLS {
        let ctx: p::UpstreamTlsContext = decode_any(any, p::T_UPSTREAM_TLS)
            .map_err(|e| format!("invalid UpstreamTlsContext: {e}"))?;
        return Ok(Some(upstream_tls(&ctx, auto_sni)?));
    }
    if any.type_url == T_RAW_BUFFER {
        return Ok(None);
    }
    if any.type_url == p::T_INTERNAL_UPSTREAM {
        // 内部リスナーへの接続（ambient の waypoint）。中の transport socket を使う
        let iu: p::InternalUpstreamTransport = decode_any(any, p::T_INTERNAL_UPSTREAM)
            .map_err(|e| format!("invalid InternalUpstreamTransport: {e}"))?;
        return match &iu.transport_socket {
            Some(ts) => transport_socket_upstream(ts, auto_sni),
            None => Err("InternalUpstreamTransport without transport_socket".into()),
        };
    }
    Err(format!(
        "unsupported upstream transport socket {}",
        any.type_url
    ))
}

// ---------------------------------------------------------------------------
// リスナー
// ---------------------------------------------------------------------------

/// 走査の指摘を見ない [`listener_with`]
pub fn listener(l: &p::Listener, reg: &mut Registry) -> R<MeshListener> {
    listener_with(l, &mut Unreads::default(), reg)
}

/// リスナーを変換する。`found` は資源の走査の指摘で、断る欄が鎖の中（一致の条件のほか）に在ればその鎖だけを閉じ、ほかに
/// 在ればリスナーを断る
pub fn listener_with(l: &p::Listener, found: &mut Unreads, reg: &mut Registry) -> R<MeshListener> {
    let mut chain_hits = |at: &[Seg]| -> R<Unreads> {
        let mut hits = found.take_under(at);
        match hits
            .take_under(&[Seg::Field("filter_chain_match")])
            .refusal()
        {
            Some(e) => Err(format!("listener {}: {e}", l.name)),
            None => Ok(hits),
        }
    };
    let mut hits = Vec::with_capacity(l.filter_chains.len());
    for i in 0..l.filter_chains.len() {
        hits.push(chain_hits(&[Seg::Field("filter_chains"), Seg::Index(i)])?);
    }
    let default_hits = chain_hits(&[Seg::Field("default_filter_chain")])?;
    if let Some(e) = found.refusal() {
        return Err(format!("listener {}: {e}", l.name));
    }
    let internal = l.internal_listener.is_some();
    let addr = match l.address.as_ref().and_then(|a| a.socket_addr()) {
        Some(a) => a,
        // 内部リスナーはアドレスを持たない（名前で引く）
        None if internal => SocketAddr::from(([0, 0, 0, 0], 0)),
        None => return Err(format!("listener {}: unsupported address", l.name)),
    };
    let direction = match l.traffic_direction {
        1 => Direction::Inbound,
        2 => Direction::Outbound,
        _ if l.name == "virtualInbound" => Direction::Inbound,
        _ if l.name == "virtualOutbound" => Direction::Outbound,
        _ => Direction::Unspecified,
    };
    let mut tls_inspector = false;
    let mut http_inspector = false;
    for lf in &l.listener_filters {
        let name = lf.name.as_str();
        let t = lf.typed_config.as_ref().map(inner_type).unwrap_or_default();
        // B-1294: 名前は調べる物を足すだけで、型が示す物を隠さない
        let tls = name == "envoy.filters.listener.tls_inspector" || t == T_TLS_INSPECTOR;
        let http = name == "envoy.filters.listener.http_inspector" || t == T_HTTP_INSPECTOR;
        tls_inspector |= tls;
        http_inspector |= http;
        let known = matches!(
            name,
            "envoy.filters.listener.original_dst" | "envoy.filters.listener.proxy_protocol"
        ) || t == T_ORIGINAL_DST;
        if !(tls || http || known) {
            ftlog::debug!(
                "[mesh] listener {}: ignoring listener filter {}",
                l.name,
                name
            );
        }
    }
    let chain = |fc: &p::FilterChain, at: Option<usize>, hits: Unreads, reg: &mut Registry| {
        filter_chain_or_closed(fc, at, hits, reg, direction, internal)
            .map(Arc::new)
            .map_err(|e| format!("listener {}: {}", l.name, e))
    };
    let mut chains = Vec::with_capacity(l.filter_chains.len());
    for ((i, fc), hits) in l.filter_chains.iter().enumerate().zip(hits) {
        chains.push(chain(fc, Some(i), hits, reg)?);
    }
    let default_chain = match &l.default_filter_chain {
        Some(fc) => Some(chain(fc, None, default_hits, reg)?),
        None => None,
    };
    let matcher = match &l.filter_chain_matcher {
        Some(m) => Some(
            chain_matcher(m, &l.filter_chains)
                .map_err(|e| format!("listener {}: {}", l.name, e))?,
        ),
        None => None,
    };
    let needs_sniff = tls_inspector
        || http_inspector
        || matcher.is_some()
        || chains.iter().any(|c| {
            c.m.transport.is_some()
                || !c.m.application_protocols.is_empty()
                || !c.m.server_names.is_empty()
        });
    Ok(MeshListener {
        name: l.name.clone(),
        addr,
        use_original_dst: l
            .use_original_dst
            .as_ref()
            .map(|b| b.value)
            .unwrap_or(false),
        bind_to_port: !internal && l.bind_to_port.as_ref().map(|b| b.value).unwrap_or(true),
        direction,
        chains,
        default_chain,
        tls_inspector,
        http_inspector,
        needs_sniff,
        internal,
        matcher,
    })
}

/// `filter_chain_matcher`（matcher_tree）を変換する。アクションはフィルタチェーンの名前（`StringValue`）。
fn chain_matcher(m: &p::XdsMatcher, chains: &[p::FilterChain]) -> R<ChainMatcher> {
    let tree = match &m.matcher_type {
        Some(p::xds_matcher::MatcherType::MatcherTree(t)) => t,
        Some(p::xds_matcher::MatcherType::MatcherList(_)) => {
            return Err("filter_chain_matcher: matcher_list is not supported".into());
        }
        None => return Err("filter_chain_matcher without a matcher".into()),
    };
    let input_ty = tree
        .input
        .as_ref()
        .and_then(|i| i.typed_config.as_ref())
        .map(|a| a.type_url.as_str())
        .unwrap_or("");
    let input = match input_ty.strip_prefix(T_MATCH_INPUTS).unwrap_or("") {
        "DestinationIPInput" => MatchInput::DstIp,
        "DestinationPortInput" => MatchInput::DstPort,
        "SourceIPInput" | "DirectSourceIPInput" => MatchInput::SrcIp,
        "SourcePortInput" => MatchInput::SrcPort,
        "ServerNameInput" => MatchInput::ServerName,
        "TransportProtocolInput" => MatchInput::TransportProtocol,
        "ApplicationProtocolInput" => MatchInput::ApplicationProtocol,
        _ => {
            return Err(format!(
                "filter_chain_matcher: unsupported input {}",
                input_ty
            ))
        }
    };
    let on = |o: &p::XdsOnMatch| on_match(o, chains);
    let map = match &tree.tree_type {
        Some(p::xds_matcher::TreeType::ExactMatchMap(mm)) => {
            let mut h = HashMap::new();
            for (k, v) in &mm.map {
                h.insert(k.clone(), on(v)?);
            }
            MatchMap::Exact(h)
        }
        Some(p::xds_matcher::TreeType::PrefixMatchMap(mm)) => MatchMap::Prefix(
            mm.map
                .iter()
                .map(|(k, v)| Ok((k.clone(), on(v)?)))
                .collect::<R<_>>()?,
        ),
        Some(p::xds_matcher::TreeType::CustomMatch(c)) => {
            let any = c
                .typed_config
                .as_ref()
                .ok_or("custom_match without config")?;
            let ipm: p::XdsIpMatcher = decode_any(any, p::T_IP_MATCHER)
                .map_err(|e| format!("unsupported custom_match {}: {e}", any.type_url))?;
            let mut v = Vec::new();
            for rm in &ipm.range_matchers {
                let Some(o) = &rm.on_match else { continue };
                v.push((rm.ranges.iter().map(cidr).collect::<R<_>>()?, on(o)?));
            }
            MatchMap::Ip(v)
        }
        None => return Err("matcher_tree without a map".into()),
    };
    let on_no_match = match &m.on_no_match {
        Some(o) => Some(Box::new(on(o)?)),
        None => None,
    };
    Ok(ChainMatcher {
        input,
        map,
        on_no_match,
    })
}

fn on_match(o: &p::XdsOnMatch, chains: &[p::FilterChain]) -> R<ChainOnMatch> {
    match &o.on_match {
        Some(p::xds_matcher::OnMatch::Matcher(m)) => {
            Ok(ChainOnMatch::Matcher(Box::new(chain_matcher(m, chains)?)))
        }
        Some(p::xds_matcher::OnMatch::Action(a)) => {
            let name = match &a.typed_config {
                Some(any) if any.type_url == T_STRING_VALUE => {
                    decode_any::<p::StringValue>(any, &any.type_url)
                        .map_err(|e| format!("filter_chain_matcher: {e}"))?
                        .value
                }
                _ => a.name.clone(),
            };
            chains
                .iter()
                .position(|c| c.name == name)
                .map(ChainOnMatch::Chain)
                .ok_or_else(|| format!("filter_chain_matcher: no filter chain named {}", name))
        }
        None => Err("on_match without an action".into()),
    }
}

/// 鎖の一致のポート（1〜65535）。16 ビットに切り詰めると、別のポートに一致する（65616 が 80 になる）
// B-1296
fn match_port(value: u32, field: &str) -> R<u16> {
    u16::try_from(value)
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("invalid {field} {value}"))
}

fn chain_match(m: &p::FilterChainMatch) -> R<ChainMatch> {
    Ok(ChainMatch {
        dst_port: m
            .destination_port
            .as_ref()
            .map(|p| match_port(p.value, "destination_port"))
            .transpose()?,
        prefix_ranges: m.prefix_ranges.iter().map(cidr).collect::<R<_>>()?,
        server_names: m
            .server_names
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect(),
        transport: match m.transport_protocol.as_str() {
            "tls" => Some(TransportProto::Tls),
            "raw_buffer" => Some(TransportProto::RawBuffer),
            "" => None,
            other => return Err(format!("unsupported transport_protocol {}", other)),
        },
        application_protocols: m.application_protocols.clone(),
        source_prefix_ranges: m.source_prefix_ranges.iter().map(cidr).collect::<R<_>>()?,
        source_ports: m
            .source_ports
            .iter()
            .map(|p| match_port(*p, "source_ports"))
            .collect::<R<_>>()?,
    })
}

/// 何もしないネットワークフィルタ（観測・peer exchange 等。veil が別の仕組みで行う）。名前で読み飛ばすのは、型が無い物
/// （`untyped`）とその名前の型の物だけ。型の違う物は、型の規則で読む
// B-1294
fn is_passive_network_filter(name: &str, untyped: bool, ty: &str) -> bool {
    match name {
        "istio.metadata_exchange" if untyped => true,
        "envoy.filters.network.connection_limit" if untyped || ty == T_CONNECTION_LIMIT => true,
        // `set_filter_state` は waypoint の宛先・相手の ID の受け渡し。veil は接続の文脈で直接渡す
        _ => ty == p::T_METADATA_EXCHANGE || ty == T_NET_SET_FILTER_STATE,
    }
}

/// 閉じた鎖を見分ける一致の条件の要約（ポート・`transport_protocol`・宛先の CIDR・SNI。並びは最初の 2 個と残りの数）。
/// 切れても残るように、短い物を先に書く。どれも無ければ空
// B-1253
fn match_summary(m: &ChainMatch) -> String {
    const SHOWN: usize = 2;
    const MAX_NAME_BYTES: usize = 48;
    const MAX_BYTES: usize = 160;
    fn head<T>(items: &[T], show: impl Fn(&T) -> String) -> String {
        let mut out = items
            .iter()
            .take(SHOWN)
            .map(show)
            .collect::<Vec<_>>()
            .join(",");
        if items.len() > SHOWN {
            out.push_str(&format!(" +{} more", items.len() - SHOWN));
        }
        out
    }
    let mut parts = Vec::new();
    if let Some(port) = m.dst_port {
        parts.push(format!("port={port}"));
    }
    match m.transport {
        Some(TransportProto::Tls) => parts.push("transport=tls".to_string()),
        Some(TransportProto::RawBuffer) => parts.push("transport=raw_buffer".to_string()),
        None => {}
    }
    if !m.prefix_ranges.is_empty() {
        let dst = head(&m.prefix_ranges, |c| format!("{}/{}", c.addr, c.len));
        parts.push(format!("dst={dst}"));
    }
    if !m.server_names.is_empty() {
        let sni = head(&m.server_names, |s| {
            crate::config::single_line(s, MAX_NAME_BYTES)
        });
        parts.push(format!("sni={sni}"));
    }
    crate::config::bounded_line(&parts.join(" "), MAX_BYTES)
}

/// 受け口の鎖 1 本を変換する。`at` は受け口の中の鎖の位置（既定の鎖は `None`）。`Err`（受け口ごと断る）は一致の条件を
/// 読めない時だけ。ほかの失敗と、鎖の中の断る欄（`hits`）は、一致の条件をそのままにした閉じる鎖にして、理由を NACK へ足す
/// （一致する接続が、ほかの鎖へ落ちないように）。閉じた鎖は、`reg` にも SDS の参照にも何も残さない
// B-1253
fn filter_chain_or_closed(
    fc: &p::FilterChain,
    at: Option<usize>,
    hits: Unreads,
    reg: &mut Registry,
    direction: Direction,
    internal: bool,
) -> R<FilterChain> {
    let m = match &fc.filter_chain_match {
        Some(m) => chain_match(m)?,
        None => ChainMatch::default(),
    };
    let refusal = hits.refusal();
    let built = match refusal {
        Some(e) => {
            wire::note(hits.handled());
            Err(e)
        }
        None => reg.attempt(|reg| {
            crate::mesh::envoy::sds::tentative(|| filter_chain(fc, reg, direction, internal))
        }),
    };
    Ok(built.unwrap_or_else(|e| {
        // 制御プレーン（istiod）は鎖に名前を付けないので、位置と一致の条件でどの鎖かを分ける。理由が同じ鎖が増えた時も
        // NACK の文が変わる
        let what = match at {
            Some(i) => format!("filter chain #{i}"),
            None => "default filter chain".to_string(),
        };
        let mut matched = match_summary(&m);
        if !matched.is_empty() {
            matched = format!(" ({matched})");
        }
        note_closed(format!(
            "{what} \"{}\"{matched}: {e}; connections that match it are closed",
            crate::config::bounded_line(&fc.name, crate::config::MAX_PART_BYTES)
        ));
        FilterChain {
            name: fc.name.clone(),
            m,
            tls: None,
            action: ChainAction::Close,
            stats: false,
        }
    }))
}

/// 働きを変える欄の無いフィルタを読み飛ばした事の警告（同じ文は 1 回だけ）。場所の名前（鎖の名前・`stat_prefix`）は外から
/// 変えられ、覚える枠（[`wire::tell_once`]）を使い切ると以後の警告が止まるので、警告の行には入れず `debug!` に出す
// B-1253・B-1254
fn skipped(filter: &str, at: &str, why: &str) {
    wire::tell_once(format!("[mesh] ignoring filter {filter} ({why})"));
    ftlog::debug!(
        "[mesh] \"{}\": ignoring filter {filter}",
        crate::config::bounded_line(at, crate::config::MAX_PART_BYTES)
    );
}

/// `mongo_proxy` は、働きを変える欄（`delay`・`emit_dynamic_metadata`）が無ければ統計と記録だけ。在る・復号できない時は
/// `Err`（鎖を閉じる）
// B-1254
fn observing_mongo_proxy(any: Option<&p::Any>) -> R<()> {
    let any = any
        .filter(|a| a.type_url == p::T_MONGO_PROXY)
        .ok_or("mongo_proxy without a MongoProxy config")?;
    let (m, found) = wire::decode_lossy::<p::MongoProxy>(&any.value)?;
    if found.refusal().is_some() || m.delay.is_some() || m.emit_dynamic_metadata {
        wire::note(found.handled());
        return Err(
            "unsupported network filter envoy.filters.network.mongo_proxy with delay, emit_dynamic_metadata or unknown fields"
                .into(),
        );
    }
    Ok(())
}

/// `internal` は内部リスナーの鎖か（`tunneling_config` が効くのは内部リスナーだけ）
fn filter_chain(
    fc: &p::FilterChain,
    reg: &mut Registry,
    direction: Direction,
    internal: bool,
) -> R<FilterChain> {
    let m = match &fc.filter_chain_match {
        Some(m) => chain_match(m)?,
        None => ChainMatch::default(),
    };
    let tls = match &fc.transport_socket {
        Some(ts) => match &ts.typed_config {
            Some(any) if any.type_url == p::T_DOWNSTREAM_TLS => {
                let ctx: p::DownstreamTlsContext = decode_any(any, p::T_DOWNSTREAM_TLS)
                    .map_err(|e| format!("invalid DownstreamTlsContext: {e}"))?;
                Some(downstream_tls(&ctx)?)
            }
            Some(any) if any.type_url == T_RAW_BUFFER => None,
            None => {
                unconfigured_socket(ts)?;
                None
            }
            Some(any) => return Err(format!("unsupported transport socket {}", any.type_url)),
        },
        None => None,
    };
    let mut action = None;
    let mut stats = false;
    // B-316: network RBAC はチェーンに複数並び得る（Istio は DENY・AUDIT・ALLOW を別のフィルタにする）。
    // すべてを順に適用する（以前は最後の 1 つだけを残し、ALLOW と併用した DENY が効いていなかった。F3）
    let mut tcp_rbac: Vec<Arc<RbacCfg>> = Vec::new();
    for f in &fc.filters {
        let ty = f.typed_config.as_ref().map(inner_type).unwrap_or_default();
        let untyped = f.typed_config.is_none();
        if (untyped && f.name == "istio.stats") || ty == T_STATS {
            stats = true;
            continue;
        }
        if is_passive_network_filter(&f.name, untyped, &ty) {
            continue;
        }
        // B-1238: 相手の観測のラベル（baggage）を渡すだけのフィルタ。クラスタの側の `UpstreamConfig` と組で読み飛ばす
        if ty == p::T_PEER_METADATA_NETWORK {
            wire::warn_value::<p::FilterChain>(3);
            continue;
        }
        if ty == p::T_HCM || f.name == "envoy.filters.network.http_connection_manager" {
            let any = f.typed_config.as_ref().ok_or("HCM without config")?;
            let (hcm, mut found) =
                wire::decode_any_lossy::<p::HttpConnectionManager>(any, p::T_HCM)
                    .map_err(|e| format!("invalid HttpConnectionManager: {e}"))?;
            // インラインの表の断る欄は、RDS の表と同じに表の中で閉じる。ほかは鎖ごと
            let mut table = Unreads::default();
            if let Some(p::hcm::RouteSpecifier::RouteConfig(_)) = &hcm.route_specifier {
                table = found.take_under(&[Seg::Field("route_config")]);
            }
            wire::settle_found::<p::HttpConnectionManager>(found)
                .map_err(|e| format!("invalid HttpConnectionManager: {e}"))?;
            // HTTP の標準メトリクスは HCM の HTTP フィルタの `istio.stats`（無いリスナー＝管理用は数えない）
            if hcm.http_filters.iter().any(|hf| match &hf.typed_config {
                Some(a) => inner_type(a) == T_STATS,
                None => hf.name == "istio.stats",
            }) {
                stats = true;
            }
            action = Some(ChainAction::Http(Arc::new(http_cm(
                &hcm,
                table,
                reg,
                direction,
                std::mem::take(&mut tcp_rbac),
            )?)));
            continue;
        }
        if ty == p::T_TCP_PROXY || f.name == "envoy.filters.network.tcp_proxy" {
            let any = f.typed_config.as_ref().ok_or("tcp_proxy without config")?;
            let tp: p::TcpProxy =
                decode_any(any, p::T_TCP_PROXY).map_err(|e| format!("invalid TcpProxy: {e}"))?;
            // B-1277: CONNECT を張るのは内部リスナーだけで、POST のトンネルは張れない。効かない所で受けると、トンネルに
            // 入れるはずの中身がそのまま流れるので、鎖を閉じる
            if let Some(t) = &tp.tunneling_config {
                if !internal {
                    return Err(
                        "TcpProxy.tunneling_config (12) is only supported on internal listeners"
                            .into(),
                    );
                }
                if t.use_post {
                    return Err("TcpProxy.tunneling_config with use_post is not supported".into());
                }
            }
            action = Some(ChainAction::Tcp(Arc::new(tcp_proxy(
                &tp,
                reg,
                std::mem::take(&mut tcp_rbac),
            )?)));
            continue;
        }
        if ty == T_NET_RBAC || f.name == "envoy.filters.network.rbac" {
            let any = f.typed_config.as_ref().ok_or("rbac without config")?;
            tcp_rbac.push(Arc::new(super::rbac::network_rbac(any)?));
            continue;
        }
        // B-1254: Istio はポート名 `mongo` のサービスにこのフィルタを足す
        if ty == p::T_MONGO_PROXY || f.name == "envoy.filters.network.mongo_proxy" {
            observing_mongo_proxy(f.typed_config.as_ref())?;
            skipped(
                "envoy.filters.network.mongo_proxy",
                &fc.name,
                "veil does not collect MongoDB statistics",
            );
            continue;
        }
        return Err(format!("unsupported network filter {} ({})", f.name, ty));
    }
    Ok(FilterChain {
        name: fc.name.clone(),
        m,
        tls,
        action: action.unwrap_or(ChainAction::Close),
        stats,
    })
}

fn tcp_proxy(tp: &p::TcpProxy, reg: &mut Registry, rbac: Vec<Arc<RbacCfg>>) -> R<TcpProxyCfg> {
    let mut clusters = Vec::new();
    match &tp.cluster_specifier {
        Some(p::tcp_proxy::ClusterSpecifier::Cluster(c)) => clusters.push((reg.cluster_slot(c), 1)),
        Some(p::tcp_proxy::ClusterSpecifier::WeightedClusters(w)) => {
            for c in &w.clusters {
                clusters.push((reg.cluster_slot(&c.name), c.weight));
            }
        }
        None => return Err("tcp_proxy without cluster".into()),
    }
    let total_weight = clusters.iter().map(|(_, w)| *w).sum();
    Ok(TcpProxyCfg {
        stat_prefix: tp.stat_prefix.clone(),
        clusters,
        total_weight,
        idle_timeout: dur_nonzero(&tp.idle_timeout).or(Some(Duration::from_secs(3600))),
        rbac,
        access_logs: crate::mesh::accesslog::translate(&tp.access_log),
        // CONNECT の `:authority` に書く
        tunnel: tp
            .tunneling_config
            .as_ref()
            .map(|t| -> R<Arc<str>> {
                config_host("tunneling_config.hostname", &t.hostname)?;
                Ok(Arc::from(t.hostname.as_str()))
            })
            .transpose()?,
    })
}

/// `table` は、インラインの表の中の断る欄
fn http_cm(
    hcm: &p::HttpConnectionManager,
    mut table: Unreads,
    reg: &mut Registry,
    direction: Direction,
    tcp_rbac: Vec<Arc<RbacCfg>>,
) -> R<HttpCm> {
    let routes = match &hcm.route_specifier {
        Some(p::hcm::RouteSpecifier::Rds(r)) => RouteRef::Rds(reg.route_slot(&r.route_config_name)),
        Some(p::hcm::RouteSpecifier::RouteConfig(rc)) => {
            // 表の直下の断る欄: 前の表の在る受け口は前の版のまま、無ければ空の表（どの要求にも 404）
            let t = match table.refusal_outside("virtual_hosts") {
                Some(e) => {
                    note_closed(format!(
                        "route table \"{}\": {e}; every request on this filter chain gets a 404",
                        crate::config::bounded_line(&rc.name, crate::config::MAX_PART_BYTES)
                    ));
                    table.keep_refused();
                    wire::note(table.handled());
                    RouteTable::empty(&rc.name)
                }
                None => route_table_with(rc, &mut table, reg)?,
            };
            RouteRef::Inline(Arc::new(t))
        }
        None => return Err("HCM without routes".into()),
    };
    let mut filters = Vec::new();
    let mut peer_metadata = false;
    let mut istio_alpn = false;
    for r in tcp_rbac {
        filters.push(HttpFilterCfg::Rbac(r));
    }
    for f in &hcm.http_filters {
        if f.disabled {
            continue;
        }
        if let Some(cd) = &f.config_discovery {
            // ECDS（Istio の WasmPlugin）。届くまでは既定の設定があればそれを使う
            let slot = reg.ecds_slot(&f.name);
            if slot.filter.load().is_none() {
                if let Some(def) = &cd.default_config {
                    match ecds_filter(&f.name, def) {
                        Ok(fc) => slot.filter.store(Some(Arc::new(fc))),
                        // 受け口は当てる（届くまでこの鎖の要求は 500）。理由は NACK に載せる
                        Err(e) => note_closed(format!(
                            "ECDS default for {}: {e}; requests on this filter chain get a 500 until ECDS delivers the filter",
                            crate::config::bounded_line(&f.name, crate::config::MAX_PART_BYTES)
                        )),
                    }
                }
            }
            filters.push(HttpFilterCfg::Ecds(slot));
            continue;
        }
        let ty = f.typed_config.as_ref().map(inner_type).unwrap_or_default();
        // B-1289: 名前は誰でも付けられるので、名前で読むのは、型がその名前の物か型の無い物だけ。型の違う物は、下の型で決める
        // 道へ流す（知らない型は鎖を閉じる）。型の在る `istio.alpn` と統計のフィルタは、下の道が同じ扱いをする
        let untyped = f.typed_config.is_none();
        match f.name.as_str() {
            "envoy.filters.http.router" if untyped || ty == T_ROUTER => continue,
            "istio.metadata_exchange" if untyped || PEER_EXCHANGE_TYPES.contains(&ty.as_str()) => {
                peer_metadata = true;
                continue;
            }
            "istio.alpn" if untyped => {
                istio_alpn = true;
                continue;
            }
            "istio.stats" | "envoy.filters.http.grpc_stats" if untyped => continue,
            CORS_FILTER if untyped || ty == T_HCM_CORS => {
                filters.push(HttpFilterCfg::Cors);
                continue;
            }
            FAULT_FILTER if untyped || ty == p::T_FAULT => {
                let fault = match f
                    .typed_config
                    .as_ref()
                    .map(http_fault)
                    .transpose()?
                    .flatten()
                {
                    Some(hf) => fault_cfg(&hf)?,
                    None => no_fault(),
                };
                filters.push(HttpFilterCfg::Fault(Arc::new(fault)));
                continue;
            }
            _ => {}
        }
        // B-1254: 働きを変える欄の無いフィルタは読み飛ばす。名前は誰でも付けられるので、型 URL の全体で決める
        if ty == p::T_GRPC_WEB {
            skipped(
                "envoy.filters.http.grpc_web",
                &hcm.stat_prefix,
                "veil does not translate gRPC-Web; requests are forwarded as they are",
            );
            continue;
        }
        // 宛先の名前を引くのはクラスタの側で、veil はそのクラスタを断る（[`cluster`]）
        if ty == p::T_DFP_HTTP {
            skipped(
                "envoy.filters.http.dynamic_forward_proxy",
                &hcm.stat_prefix,
                "clusters of type envoy.clusters.dynamic_forward_proxy are rejected",
            );
            continue;
        }
        if ty == crate::mesh::jwt::T_JWT || f.name == "envoy.filters.http.jwt_authn" {
            let any = f.typed_config.as_ref().ok_or("jwt_authn without config")?;
            filters.push(HttpFilterCfg::Jwt(Arc::new(crate::mesh::jwt::translate(
                any,
            )?)));
            continue;
        }
        if ty == T_HTTP_RBAC || f.name == "envoy.filters.http.rbac" {
            let any = f.typed_config.as_ref().ok_or("rbac without config")?;
            filters.push(HttpFilterCfg::Rbac(Arc::new(super::rbac::http_rbac(any)?)));
            continue;
        }
        if PEER_EXCHANGE_TYPES.contains(&ty.as_str()) {
            // ヘッダでの交換（`istio_headers`）だけを扱う。waypoint の workload_discovery だけの設定は観測用
            peer_metadata |= f.typed_config.as_ref().is_none_or(|a| {
                !is_typed_struct(a) || typed_struct_json(a).contains("istio_headers")
            });
            continue;
        }
        if ty == T_HTTP_SET_FILTER_STATE {
            continue;
        }
        if ty == T_ALPN {
            istio_alpn = true;
            continue;
        }
        if ty == T_STATS || ty == T_GRPC_STATS {
            continue;
        }
        if f.is_optional {
            ftlog::debug!("[mesh] ignoring optional HTTP filter {} ({})", f.name, ty);
            continue;
        }
        return Err(format!("unsupported HTTP filter {} ({})", f.name, ty));
    }
    // upgrade の種類ごとのフィルタの鎖は組めない。捨てると、そのフィルタ（認可を含み得る）を通さずに upgrade を通す
    if let Some(u) = hcm.upgrade_configs.iter().find(|u| !u.filters.is_empty()) {
        return Err(format!(
            "unsupported upgrade_configs filters for \"{}\"",
            crate::config::shown(&u.upgrade_type)
        ));
    }
    let scd = hcm
        .set_current_client_cert_details
        .clone()
        .unwrap_or_default();
    let trace_sampling = hcm
        .tracing
        .as_ref()
        .and_then(|t| t.random_sampling.as_ref())
        .map(|p| (p.value * 10_000.0) as u32)
        .unwrap_or(0);
    let tracer = hcm
        .tracing
        .as_ref()
        .map(|t| crate::mesh::tracing::from_full(t, reg))
        .transpose()?
        .flatten()
        .map(Arc::new);
    Ok(HttpCm {
        stat_prefix: hcm.stat_prefix.clone(),
        routes,
        codec: match hcm.codec_type {
            1 => Codec::Http1,
            2 => Codec::Http2,
            _ => Codec::Auto,
        },
        server_name: Bytes::from(if hcm.server_name.is_empty() {
            "envoy".to_string()
        } else {
            config_value("server_name", hcm.server_name.as_bytes())?;
            hcm.server_name.clone()
        }),
        xfcc: match hcm.forward_client_cert_details {
            1 => XfccMode::ForwardOnly,
            2 => XfccMode::AppendForward,
            3 => XfccMode::SanitizeSet,
            4 => XfccMode::AlwaysForwardOnly,
            _ => XfccMode::Sanitize,
        },
        xfcc_subject: scd.subject.as_ref().map(|b| b.value).unwrap_or(false),
        xfcc_uri: scd.uri,
        xfcc_dns: scd.dns,
        generate_request_id: hcm
            .generate_request_id
            .as_ref()
            .map(|b| b.value)
            .unwrap_or(true),
        use_remote_address: hcm
            .use_remote_address
            .as_ref()
            .map(|b| b.value)
            .unwrap_or(false),
        xff_num_trusted_hops: hcm.xff_num_trusted_hops,
        // normalize_path を書かない HCM も正規化する（Envoy の既定は実行時の設定で off だが、Istio は常に on で送る。
        // 照合と上流の解釈のずれを既定で残さない）
        path_normalization: crate::mesh::path_norm::PathNormalization {
            normalize: hcm.normalize_path.as_ref().map(|b| b.value).unwrap_or(true),
            merge_slashes: hcm.merge_slashes,
            escaped_slashes: crate::mesh::path_norm::EscapedSlashes::from_xds(
                hcm.path_with_escaped_slashes_action,
            ),
        },
        // B-1306
        underscore_names: UnderscoreNames::from_xds(
            hcm.common_http_protocol_options
                .as_ref()
                .map_or(0, |o| o.headers_with_underscores_action),
        )?,
        websocket: websocket_setting(
            hcm.upgrade_configs
                .iter()
                .map(|u| (u.upgrade_type.as_str(), u.enabled.as_ref().map(|b| b.value))),
        )
        .unwrap_or(false),
        filters,
        peer_metadata,
        istio_alpn,
        direction,
        stream_idle_timeout: dur_nonzero(&hcm.stream_idle_timeout),
        trace_sampling,
        access_logs: crate::mesh::accesslog::translate(&hcm.access_log),
        tracer,
        linkerd: false,
    })
}

/// `upgrade_configs`（種類と `enabled`。指定の無い `enabled` は有効）の websocket の値。指定が無ければ `None`。同じ種類が
/// 複数在って食い違えば、無効に倒す
fn websocket_setting<'a>(configs: impl Iterator<Item = (&'a str, Option<bool>)>) -> Option<bool> {
    configs
        .filter(|(kind, _)| kind.eq_ignore_ascii_case("websocket"))
        .map(|(_, enabled)| enabled.unwrap_or(true))
        .reduce(|a, b| a && b)
}

/// 何も起こさないフォルトの指定
fn no_fault() -> FaultCfg {
    FaultCfg {
        delay: None,
        abort_http: None,
        abort_grpc: None,
        headers: Vec::new(),
    }
}

fn fault_cfg(f: &p::HttpFault) -> R<FaultCfg> {
    // B-725: 断る応答は最後の応答なので 200〜599（Envoy の検証も `gte: 200, lt: 600`。0 は HTTP の abort が無い）
    if let Some(a) = &f.abort {
        if a.http_status != 0 {
            final_status(a.http_status, "fault abort http_status")?;
        }
    }
    Ok(FaultCfg {
        delay: f.delay.as_ref().and_then(|d| {
            Some((
                d.fixed_delay.as_ref()?.to_std(),
                d.percentage
                    .as_ref()
                    .map(|p| p.per_million())
                    .unwrap_or(1_000_000),
            ))
        }),
        abort_http: f.abort.as_ref().and_then(|a| {
            (a.http_status != 0).then(|| {
                (
                    a.http_status as u16,
                    a.percentage
                        .as_ref()
                        .map(|p| p.per_million())
                        .unwrap_or(1_000_000),
                )
            })
        }),
        abort_grpc: f.abort.as_ref().and_then(|a| {
            (a.http_status == 0 && a.grpc_status != 0).then(|| {
                (
                    a.grpc_status,
                    a.percentage
                        .as_ref()
                        .map(|p| p.per_million())
                        .unwrap_or(1_000_000),
                )
            })
        }),
        headers: f.headers.iter().map(header_match).collect::<R<_>>()?,
    })
}

// ---------------------------------------------------------------------------
// ルート
// ---------------------------------------------------------------------------

/// 走査の指摘を見ない [`route_table_with`]
pub fn route_table(rc: &p::RouteConfiguration, reg: &mut Registry) -> R<RouteTable> {
    route_table_with(rc, &mut Unreads::default(), reg)
}

/// 表を変換する。`found` は資源の走査の指摘で、断る欄が仮想ホストの中に在ればその中で閉じ（`virtual_host`）、表の直下に
/// 在れば表を断る
pub fn route_table_with(
    rc: &p::RouteConfiguration,
    found: &mut Unreads,
    reg: &mut Registry,
) -> R<RouteTable> {
    if let Some(e) = found.refusal_outside("virtual_hosts") {
        return Err(e);
    }
    let mut t = RouteTable::empty(&rc.name);
    t.ignore_port = rc.ignore_port_in_host_matching;
    t.request_ops = header_ops(
        "request_headers_to_add",
        &rc.request_headers_to_add,
        &rc.request_headers_to_remove,
    )?;
    t.response_ops = header_ops(
        "response_headers_to_add",
        &rc.response_headers_to_add,
        &rc.response_headers_to_remove,
    )?;
    for vh in &rc.virtual_hosts {
        let idx = t.vhosts.len();
        let mark = notes_mark();
        let hits = found.take_under(&[Seg::Field("virtual_hosts"), Seg::Index(idx)]);
        t.vhosts.push(virtual_host(vh, hits, reg));
        prefix_notes(mark, || format!("vhost {}: ", vh.name));
        for d in &vh.domains {
            let d = d.to_ascii_lowercase();
            if d == "*" {
                t.catch_all.get_or_insert(idx);
            } else if let Some(suf) = d.strip_prefix('*') {
                t.suffix.push((suf.to_string(), idx));
            } else if let Some(pre) = d.strip_suffix('*') {
                t.prefix.push((pre.to_string(), idx));
            } else {
                t.exact.entry(d).or_insert(idx);
            }
        }
    }
    t.suffix.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    t.prefix.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    Ok(t)
}

fn retry_policy(rp: &p::RetryPolicy) -> Arc<RetryPolicy> {
    let mut r = RetryPolicy {
        num_retries: rp.num_retries.as_ref().map(|n| n.value).unwrap_or(1),
        per_try_timeout: dur_nonzero(&rp.per_try_timeout),
        on_5xx: false,
        on_gateway_error: false,
        on_connect_failure: false,
        on_reset: false,
        on_refused_stream: false,
        on_reset_before_request: false,
        on_retriable_status: false,
        retriable_status_codes: rp
            .retriable_status_codes
            .iter()
            // 16 ビットを超える値は、どの応答のステータスにも一致しない
            .filter_map(|c| u16::try_from(*c).ok())
            .collect(),
        grpc_codes: Vec::new(),
    };
    for tok in rp.retry_on.split(',').map(str::trim) {
        match tok {
            "5xx" => r.on_5xx = true,
            "gateway-error" => r.on_gateway_error = true,
            "connect-failure" => r.on_connect_failure = true,
            "reset" => r.on_reset = true,
            "refused-stream" => r.on_refused_stream = true,
            "reset-before-request" => r.on_reset_before_request = true,
            "retriable-status-codes" => r.on_retriable_status = true,
            "cancelled" => r.grpc_codes.push(1),
            "deadline-exceeded" => r.grpc_codes.push(4),
            "resource-exhausted" => r.grpc_codes.push(8),
            "internal" => r.grpc_codes.push(13),
            "unavailable" => r.grpc_codes.push(14),
            _ => {}
        }
    }
    Arc::new(r)
}

/// HTTPFault を読む。型の違う物は使わない（警告）。型が合って復号できない物は拒否する（捨てると、指定した fault が
/// 黙って消える。F-431）
fn http_fault(any: &p::Any) -> R<Option<p::HttpFault>> {
    if any.type_url != p::T_FAULT {
        ignored_type("envoy.filters.http.fault", any);
        return Ok(None);
    }
    decode_any(any, p::T_FAULT)
        .map(Some)
        .map_err(|e| format!("envoy.filters.http.fault: {e}"))
}

fn ignored_type(filter: &str, any: &p::Any) {
    wire::tell_once(format!(
        "[mesh] ignoring {filter} of type \"{}\"",
        crate::config::shown(&any.type_url)
    ));
}

fn per_filter_fault(m: &HashMap<String, p::Any>) -> R<Option<Arc<FaultCfg>>> {
    let Some(any) = m.get(FAULT_FILTER) else {
        return Ok(None);
    };
    // B-1290: 包みの `disabled` は、この段でフォルトを効かせない指定。指定なしにすると、仮想ホストか HCM の指定が効く
    if filter_config_wrapper(any).is_some_and(|w| w.disabled) {
        return Ok(Some(Arc::new(no_fault())));
    }
    http_fault(any)?
        .map(|f| fault_cfg(&f).map(Arc::new))
        .transpose()
}

/// `typed_per_filter_config` の値が `route.v3.FilterConfig` の包みで、復号できれば、その中身
fn filter_config_wrapper(any: &p::Any) -> Option<p::RouteFilterConfig> {
    if any.type_url != T_ROUTE_FILTER_CONFIG {
        return None;
    }
    decode_any::<p::RouteFilterConfig>(any, T_ROUTE_FILTER_CONFIG).ok()
}

const CORS_FILTER: &str = "envoy.filters.http.cors";
const FAULT_FILTER: &str = "envoy.filters.http.fault";
const T_CORS: &str = "type.googleapis.com/envoy.extensions.filters.http.cors.v3.CorsPolicy";
/// HCM の HTTP フィルタとしての CORS・router の設定の型（[`T_CORS`] はルート単位の上書きの型）
const T_HCM_CORS: &str = "type.googleapis.com/envoy.extensions.filters.http.cors.v3.Cors";
const T_ROUTER: &str = "type.googleapis.com/envoy.extensions.filters.http.router.v3.Router";
const T_ROUTE_FILTER_CONFIG: &str = "type.googleapis.com/envoy.config.route.v3.FilterConfig";

fn per_filter_cors(
    m: &HashMap<String, p::Any>,
    legacy: Option<&p::CorsPolicy>,
) -> R<Option<Arc<CorsCfg>>> {
    match m.get(CORS_FILTER) {
        Some(any) => cors_override(any).map(Some),
        None => legacy
            .map(|c| {
                let enabled = cors_enabled(c.filter_enabled.as_ref());
                let cfg = cors_cfg(c)?;
                Ok(if enabled { cfg } else { inert_cors() })
            })
            .transpose(),
    }
}

/// `typed_per_filter_config` の CORS の値 1 つ。値が在る限り「指定なし」にしない（指定なしは仮想ホストの指定を引き継ぐ）。
/// 使えない形は、効かせない指定にする
// B-1232: `disabled: true` の包みや知らない型を「指定なし」にして、ルートで切ったつもりの CORS に仮想ホストの指定が効いた
fn cors_override(any: &p::Any) -> R<Arc<CorsCfg>> {
    if any.type_url == T_CORS {
        return filter_cors_cfg(any);
    }
    if any.type_url != T_ROUTE_FILTER_CONFIG {
        ignored_type("envoy.filters.http.cors", any);
        return Ok(inert_cors());
    }
    let w = decode_any::<p::RouteFilterConfig>(any, T_ROUTE_FILTER_CONFIG)
        .map_err(|e| format!("envoy.filters.http.cors: {e}"))?;
    if w.disabled {
        return Ok(inert_cors());
    }
    match &w.config {
        Some(inner) if inner.type_url == T_CORS => match filter_cors_cfg(inner) {
            // 任意の指定は、読めなければ捨ててよい
            Err(e) if w.is_optional => {
                wire::tell_once(format!(
                    "[mesh] ignoring optional CORS policy: {}",
                    crate::config::shown(&e)
                ));
                Ok(inert_cors())
            }
            r => r,
        },
        other => {
            ignored_type("envoy.filters.http.cors", other.as_ref().unwrap_or(any));
            Ok(inert_cors())
        }
    }
}

/// `filters.http.cors.v3.CorsPolicy`。復号できない物は拒否する（捨てると、ルートの CORS の指定が黙って消える。F-431）
fn filter_cors_cfg(any: &p::Any) -> R<Arc<CorsCfg>> {
    let c = decode_any::<p::CorsFilterPolicy>(any, T_CORS)
        .map_err(|e| format!("envoy.filters.http.cors: {e}"))?;
    let enabled = cors_enabled(c.filter_enabled.as_ref());
    let cfg = cors_cfg(&p::CorsPolicy {
        allow_origin_string_match: c.allow_origin_string_match,
        allow_methods: c.allow_methods,
        allow_headers: c.allow_headers,
        expose_headers: c.expose_headers,
        max_age: c.max_age,
        allow_credentials: c.allow_credentials,
        filter_enabled: c.filter_enabled,
        forward_not_matching_preflights: c.forward_not_matching_preflights,
    })?;
    Ok(if enabled { cfg } else { inert_cors() })
}

/// veil は CORS の指定を、要求の全部に効かせるか、全く効かせないかのどちらかにする。一部の要求にだけ効かせる指定
/// （`filter_enabled` が 1〜99%）は、効かせずに（許可を足さない側）NACK の理由に載せる。0% は指定どおり効かせない。
/// 戻り値は効かせるか
fn cors_enabled(filter_enabled: Option<&p::RuntimeFractionalPercent>) -> bool {
    let Some(f) = filter_enabled else {
        return true;
    };
    let share = f.default_value.as_ref().map_or(0, |v| v.per_million());
    if (1..1_000_000).contains(&share) {
        note_closed_leaf(
            "cors.filter_enabled below 100% is not supported: this CORS policy allows no origin"
                .into(),
        );
    }
    share >= 1_000_000
}

/// 効かせない CORS の指定: どの origin も許さず、合わない preflight は上流へ渡す。指定を「無し」（`None`）にすると、ルートで
/// 切った指定の代わりに仮想ホストの指定が効くので、何も足さない指定として残す
fn inert_cors() -> Arc<CorsCfg> {
    Arc::new(CorsCfg {
        allow_origins: Vec::new(),
        allow_any_origin: false,
        allow_methods: Bytes::new(),
        allow_headers: Bytes::new(),
        expose_headers: Bytes::new(),
        max_age: Bytes::new(),
        allow_credentials: false,
        forward_unmatched_preflights: true,
    })
}

fn cors_cfg(c: &p::CorsPolicy) -> R<Arc<CorsCfg>> {
    // 応答のヘッダにそのまま書く値
    for (field, v) in [
        ("cors.allow_methods", &c.allow_methods),
        ("cors.allow_headers", &c.allow_headers),
        ("cors.expose_headers", &c.expose_headers),
        ("cors.max_age", &c.max_age),
    ] {
        config_value(field, v.as_bytes())?;
    }
    Ok(Arc::new(CorsCfg {
        // B-1196: exact の `*` はどの origin も許す（istio/api の `CorsPolicy` の origin の一覧の「Wildcard * will allow all
        // origins」。文字どおりの照合では、`Origin` が `*` になる事は無いので、何にも一致しない指定になる）
        allow_any_origin: c
            .allow_origin_string_match
            .iter()
            .any(|m| matches!(&m.pattern, Some(p::string_matcher::Pattern::Exact(s)) if s == "*")),
        forward_unmatched_preflights: c
            .forward_not_matching_preflights
            .as_ref()
            .is_none_or(|b| b.value),
        allow_origins: c
            .allow_origin_string_match
            .iter()
            .map(string_matcher)
            .collect::<R<_>>()?,
        allow_methods: Bytes::from(c.allow_methods.clone()),
        allow_headers: Bytes::from(c.allow_headers.clone()),
        expose_headers: Bytes::from(c.expose_headers.clone()),
        max_age: Bytes::from(c.max_age.clone()),
        allow_credentials: c.allow_credentials.as_ref().is_some_and(|b| b.value),
    }))
}

/// メッシュが自分で返す応答（直接の応答・フォルトの注入の abort）のステータス。最後の応答なので 200〜599 だけを受け、
/// ほかは設定を拒否する（Envoy の検証も `gte: 200, lt: 600`。拒否したリソースは前の設定のまま。B-725: 以前は 1xx も受けて
/// 長さも本文も無い 1xx を最後の応答として送り、HTTP/2 は malformed、HTTP/1.1 のクライアントは最後の応答を待ち続けた。
/// `u16` に切り詰めて別の値にもしていた）
fn final_status(status: u32, what: &str) -> R<u16> {
    if (200..=599).contains(&status) {
        Ok(status as u16)
    } else {
        Err(format!("{what} {status} is not in 200..=599"))
    }
}

/// 平文の要求を HTTPS へ回すか（`VirtualHost.require_tls`）。評価できない値は断る: 落とすと平文のまま中継する（B-1022）。
/// `EXTERNAL_ONLY` は要求が内部から来たかの判定が要るが、veil はそれを持たない（istiod は `NONE` と `ALL` だけを送る）
fn require_tls(v: i32) -> R<bool> {
    match v {
        0 => Ok(false),
        1 => Err("require_tls EXTERNAL_ONLY is not supported".into()),
        2 => Ok(true),
        v => Err(format!("unknown require_tls value {v}")),
    }
}

/// 仮想ホストの段の動作と書き換え（要求・応答のヘッダの操作・CORS・フォルト）
type VirtualHostBehaviour = (
    HeaderOps,
    HeaderOps,
    Option<Arc<CorsCfg>>,
    Option<Arc<FaultCfg>>,
);

fn virtual_host_behaviour(vh: &p::VirtualHost) -> R<VirtualHostBehaviour> {
    known_overrides(&vh.typed_per_filter_config)?;
    Ok((
        header_ops(
            "request_headers_to_add",
            &vh.request_headers_to_add,
            &vh.request_headers_to_remove,
        )?,
        header_ops(
            "response_headers_to_add",
            &vh.response_headers_to_add,
            &vh.response_headers_to_remove,
        )?,
        per_filter_cors(&vh.typed_per_filter_config, vh.cors.as_ref())?,
        per_filter_fault(&vh.typed_per_filter_config)?,
    ))
}

/// 仮想ホストを変換する。最初に一致したルートを使うので、一致の条件を読めないルートより前はそのまま生かし、そのルートから後ろは
/// 全部に一致する閉じたルート 1 本に替える（読めないルートに当たるはずの要求を、後ろのルートへ落とさない）。仮想ホストの段の
/// 値（`require_tls`・動作・書き換え）を読めなければ、その全部のルートを閉じる。`hits`（この仮想ホストの中の断る欄）も同じに
/// 取り分ける: 一致の条件の中・ルートのほかの所・仮想ホストの直下
fn virtual_host(vh: &p::VirtualHost, mut hits: Unreads, reg: &mut Registry) -> VirtualHost {
    let host_refusal = hits.refusal_outside("routes");
    if !hits.is_empty() {
        wire::note(hits.clone().handled());
    }
    let mut routes = Vec::with_capacity(vh.routes.len());
    for (i, r) in vh.routes.iter().enumerate() {
        let mark = notes_mark();
        let mut own = hits.take_under(&[Seg::Field("routes"), Seg::Index(i)]);
        let mut read = match own.take_under(&[Seg::Field("match")]).refusal() {
            Some(e) => Err(e),
            None => route(r, reg),
        };
        if let (Ok(read), Some(e)) = (&mut read, own.refusal()) {
            note_closed(format!("{e}; this route answers 500"));
            Behaviour::closed().apply(read);
        }
        let unreadable = read.is_err();
        routes.push(read.unwrap_or_else(|e| {
            note_closed(format!(
                "{e}; this route and every route after it in this virtual host answer 500"
            ));
            closed_rest(r)
        }));
        // 名前の無いルートが在るので、位置も付ける
        prefix_notes(mark, || format!("route {}[{}]: ", r.name, i));
        if unreadable {
            break;
        }
    }
    let host = host_refusal
        .map_or(Ok(()), Err)
        .and_then(|()| require_tls(vh.require_tls))
        .and_then(|require_tls| virtual_host_behaviour(vh).map(|b| (require_tls, b)));
    let (require_tls, (request_ops, response_ops, cors, fault)) = host.unwrap_or_else(|e| {
        note_closed(format!("{e}; every route of this virtual host answers 500"));
        for r in &mut routes {
            Behaviour::closed().apply(r);
        }
        let closed = (
            HeaderOps::default(),
            HeaderOps::default(),
            Some(inert_cors()),
            None,
        );
        (false, closed)
    });
    VirtualHost {
        name: vh.name.clone(),
        require_tls,
        routes,
        request_ops,
        response_ops,
        include_attempt_count: vh.include_request_attempt_count,
        retry: vh.retry_policy.as_ref().map(retry_policy),
        cors,
        fault,
    }
}

/// veil の読む上書きか。鍵が cors・fault で、値（か `route.v3.FilterConfig` の包みの中身）がその型の物。包みは、中身が
/// 無い物と `disabled` の物も読む（中身を使わない）
// B-1295: 鍵だけを見ると、cors の鍵に書いたルート単位の認可などを黙って捨てる
fn is_read_override(key: &str, v: &p::Any) -> bool {
    let own = match key {
        CORS_FILTER => T_CORS,
        FAULT_FILTER => p::T_FAULT,
        _ => return false,
    };
    if v.type_url != T_ROUTE_FILTER_CONFIG {
        return inner_type(v) == own;
    }
    filter_config_wrapper(v)
        .is_some_and(|w| w.disabled || w.config.as_ref().is_none_or(|c| inner_type(c) == own))
}

/// `typed_per_filter_config` の項が、veil の読む物（[`is_read_override`]）か、書き手が無視してよいとした物
/// （`route.v3.FilterConfig` の `is_optional`）だけか。ほかの項（ルート単位の認可・流量の制限など）を捨てると、そのルートだけ
/// 緩く動くので、置かれた段を閉じる
// B-1028
fn known_overrides(m: &HashMap<String, p::Any>) -> R<()> {
    let unknown = m
        .iter()
        .filter(|(k, v)| {
            if is_read_override(k, v) {
                return false;
            }
            let optional = filter_config_wrapper(v).is_some_and(|w| w.is_optional);
            if optional {
                ftlog::debug!(
                    "[mesh] ignoring optional typed_per_filter_config \"{}\"",
                    crate::config::shown(k)
                );
            }
            !optional
        })
        .map(|(k, _)| k)
        .min();
    match unknown {
        Some(k) => Err(format!(
            "unsupported typed_per_filter_config \"{}\"",
            crate::config::shown(k)
        )),
        None => Ok(()),
    }
}

/// `RouteMatch` のパスの条件。veil が評価できない条件が在る・パスの指定が無い（読めない種類を含む。xDS では必須）なら断る:
/// 落とすと、条件で絞ったルート・規則が、誰にでも・どのパスにも一致する（B-1023）
pub(crate) fn path_match(m: &p::RouteMatch) -> R<PathMatch> {
    use p::route_match::PathSpecifier as PS;
    for (set, field) in [
        (m.tls_context.is_some(), "tls_context"),
        (!m.filter_state.is_empty(), "filter_state"),
        (!m.cookies.is_empty(), "cookies"),
    ] {
        if set {
            return Err(format!("unsupported match condition: {field}"));
        }
    }
    Ok(match &m.path_specifier {
        Some(PS::Prefix(s)) if s.is_empty() || s == "/" => PathMatch::Any,
        Some(PS::Prefix(s)) => PathMatch::Prefix(s.clone()),
        Some(PS::Path(s)) => PathMatch::Exact(s.clone()),
        Some(PS::SafeRegex(re)) => PathMatch::Regex(FullRegex::new(&re.regex)?),
        Some(PS::PathSeparatedPrefix(s)) => PathMatch::Separated(s.clone()),
        Some(PS::ConnectMatcher(_)) => PathMatch::Connect,
        Some(PS::PathMatchPolicy(_)) => {
            return Err("unsupported match condition: path_match_policy".into())
        }
        None => return Err("match without a supported path specifier".into()),
    })
}

fn route(r: &p::Route, reg: &mut Registry) -> R<MeshRoute> {
    let m = r.r#match.clone().unwrap_or_default();
    let case_sensitive = m.case_sensitive.as_ref().map(|b| b.value).unwrap_or(true);
    let path = path_match(&m)?;
    let headers = m.headers.iter().map(header_match).collect::<R<Vec<_>>>()?;
    let query = m
        .query_parameters
        .iter()
        .map(|q| {
            Ok(QueryMatch {
                name: q.name.clone(),
                value: match &q.specifier {
                    Some(p::query_parameter_matcher::Specifier::StringMatch(sm)) => {
                        Some(string_matcher(sm)?)
                    }
                    Some(p::query_parameter_matcher::Specifier::PresentMatch(true)) => None,
                    // B-1275: 「在るだけ」に読み替えると、広く一致する
                    Some(p::query_parameter_matcher::Specifier::PresentMatch(false)) | None => {
                        return Err(format!(
                            "unsupported query parameter matcher for \"{}\"",
                            crate::config::shown(&q.name)
                        ))
                    }
                },
            })
        })
        .collect::<R<Vec<_>>>()?;
    let claims = m
        .dynamic_metadata
        .iter()
        .map(super::rbac::claim_match)
        .collect::<R<Vec<_>>>()?;
    let fraction = m
        .runtime_fraction
        .as_ref()
        .map(|f| {
            // B-1275: 条件を捨てると、全部に一致する
            f.default_value
                .as_ref()
                .map(|p| p.per_million())
                .ok_or("runtime_fraction without a default_value")
        })
        .transpose()?;
    let mut route = MeshRoute {
        // アクセスログの `%ROUTE_NAME%` に入る。制御文字で行を増やさせない（B-1243）
        name: crate::config::bounded_line(&r.name, usize::MAX),
        path,
        case_sensitive,
        headers,
        query,
        rare: (fraction.is_some() || !claims.is_empty())
            .then(|| Box::new(RareMatch { fraction, claims })),
        grpc_only: m.grpc.is_some(),
        action: RouteAction::NonForwarding,
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        operation: Bytes::from(
            r.decorator
                .as_ref()
                .map(|d| d.operation.clone())
                .unwrap_or_default(),
        ),
        fault: None,
        cors: None,
        rbac: None,
        failures: Vec::new(),
    };
    // 一致の条件は読めたので、動作と書き換えの失敗はこのルートだけを閉じる（次のルートへは落とさない）
    route_behaviour(r, reg)
        .unwrap_or_else(|e| {
            note_closed(format!("{e}; this route answers 500"));
            Behaviour::closed()
        })
        .apply(&mut route);
    Ok(route)
}

/// 一致の条件を読めないルート `r` と、その後ろの全部の代わりに置く、全部の要求に一致する閉じたルート
fn closed_rest(r: &p::Route) -> MeshRoute {
    let mut route = MeshRoute {
        name: crate::config::bounded_line(&r.name, usize::MAX),
        path: PathMatch::Any,
        case_sensitive: true,
        headers: Vec::new(),
        query: Vec::new(),
        rare: None,
        grpc_only: false,
        action: RouteAction::NonForwarding,
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        operation: Bytes::new(),
        fault: None,
        cors: None,
        rbac: None,
        failures: Vec::new(),
    };
    Behaviour::closed().apply(&mut route);
    route
}

/// ルートの、一致の条件でない部分（動作と書き換え）
struct Behaviour {
    action: RouteAction,
    request_ops: HeaderOps,
    response_ops: HeaderOps,
    fault: Option<Arc<FaultCfg>>,
    cors: Option<Arc<CorsCfg>>,
}

impl Behaviour {
    /// 閉じたルート: 上流へ送らず 500 で答える。仮想ホストの CORS を引き継がない
    fn closed() -> Self {
        Behaviour {
            action: RouteAction::Direct {
                status: CLOSED_ROUTE_STATUS,
                body: Bytes::from_static(CLOSED_ROUTE_BODY),
            },
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            fault: None,
            cors: Some(inert_cors()),
        }
    }

    fn apply(self, r: &mut MeshRoute) {
        r.action = self.action;
        r.request_ops = self.request_ops;
        r.response_ops = self.response_ops;
        r.fault = self.fault;
        r.cors = self.cors;
    }
}

fn route_behaviour(r: &p::Route, reg: &mut Registry) -> R<Behaviour> {
    known_overrides(&r.typed_per_filter_config)?;
    let action = match &r.action {
        Some(p::route::Action::Route(ra)) => RouteAction::Forward(Arc::new(forward(ra, reg)?)),
        Some(p::route::Action::Redirect(rd)) => RouteAction::Redirect(Arc::new(redirect_cfg(rd)?)),
        Some(p::route::Action::DirectResponse(d)) => RouteAction::Direct {
            status: final_status(d.status, "direct_response status")?,
            body: d
                .body
                .as_ref()
                .and_then(|b| b.inline())
                .map(Bytes::copy_from_slice)
                .unwrap_or_default(),
        },
        Some(p::route::Action::NonForwardingAction(_)) => RouteAction::NonForwarding,
        None => return Err("route without action".into()),
    };
    let cors_legacy = match &r.action {
        Some(p::route::Action::Route(ra)) => ra.cors.as_ref(),
        _ => None,
    };
    Ok(Behaviour {
        action,
        request_ops: header_ops(
            "request_headers_to_add",
            &r.request_headers_to_add,
            &r.request_headers_to_remove,
        )?,
        response_ops: header_ops(
            "response_headers_to_add",
            &r.response_headers_to_add,
            &r.response_headers_to_remove,
        )?,
        fault: per_filter_fault(&r.typed_per_filter_config)?,
        cors: per_filter_cors(&r.typed_per_filter_config, cors_legacy)?,
    })
}

/// `redirect`。`location` に書く値を調べる
fn redirect_cfg(rd: &p::RedirectAction) -> R<RedirectCfg> {
    config_host("redirect.host_redirect", &rd.host_redirect)?;
    config_value("redirect.scheme_redirect", rd.scheme_redirect.as_bytes())?;
    config_path("redirect.path_redirect", &rd.path_redirect)?;
    config_path("redirect.prefix_rewrite", &rd.prefix_rewrite)?;
    Ok(RedirectCfg {
        host: (!rd.host_redirect.is_empty()).then(|| rd.host_redirect.clone()),
        port: (rd.port_redirect != 0)
            .then(|| u16::try_from(rd.port_redirect))
            .transpose()
            .map_err(|_| format!("invalid redirect.port_redirect {}", rd.port_redirect))?,
        scheme: if rd.https_redirect {
            Some("https".into())
        } else {
            (!rd.scheme_redirect.is_empty()).then(|| rd.scheme_redirect.clone())
        },
        path: (!rd.path_redirect.is_empty()).then(|| rd.path_redirect.clone()),
        prefix_rewrite: (!rd.prefix_rewrite.is_empty()).then(|| rd.prefix_rewrite.clone()),
        strip_query: rd.strip_query,
        status: match rd.response_code {
            1 => 302,
            2 => 303,
            3 => 307,
            4 => 308,
            _ => 301,
        },
    })
}

fn forward(ra: &p::RouteAction, reg: &mut Registry) -> R<ForwardAction> {
    use p::route_action::ClusterSpecifier as CS;
    let target = match &ra.cluster_specifier {
        Some(CS::Cluster(c)) => ClusterTarget::Single(reg.cluster_slot(c)),
        Some(CS::ClusterHeader(h)) => ClusterTarget::Header(h.to_ascii_lowercase()),
        Some(CS::WeightedClusters(w)) => {
            let clusters = w
                .clusters
                .iter()
                .map(|c| -> R<WeightedTarget> {
                    config_host(
                        "weighted_clusters.host_rewrite_literal",
                        &c.host_rewrite_literal,
                    )?;
                    Ok(WeightedTarget {
                        cluster: reg.cluster_slot(&c.name),
                        weight: c.weight.as_ref().map(|w| w.value).unwrap_or(0),
                        request_ops: header_ops(
                            "weighted_clusters.request_headers_to_add",
                            &c.request_headers_to_add,
                            &c.request_headers_to_remove,
                        )?,
                        response_ops: header_ops(
                            "weighted_clusters.response_headers_to_add",
                            &c.response_headers_to_add,
                            &c.response_headers_to_remove,
                        )?,
                        host_rewrite: (!c.host_rewrite_literal.is_empty())
                            .then(|| Bytes::from(c.host_rewrite_literal.clone())),
                    })
                })
                .collect::<R<Vec<_>>>()?;
            let total = w
                .total_weight
                .as_ref()
                .map(|t| t.value)
                .unwrap_or_else(|| clusters.iter().map(|c| c.weight).sum());
            ClusterTarget::Weighted { clusters, total }
        }
        None => return Err("route action without cluster".into()),
    };
    let host_rewrite = match &ra.host_rewrite {
        Some(p::route_action::HostRewrite::HostRewriteLiteral(h)) => {
            config_host("host_rewrite_literal", h)?;
            Some(Bytes::from(h.clone()))
        }
        None => None,
    };
    let regex_rewrite = match &ra.regex_rewrite {
        Some(rr) => Some(regex_rewrite(rr)?),
        None => None,
    };
    let hash = ra
        .hash_policy
        .iter()
        .filter_map(|h| match &h.specifier {
            Some(p::hash_policy::Specifier::Header(hh)) => {
                Some(HashPolicy::Header(hh.header_name.to_ascii_lowercase()))
            }
            Some(p::hash_policy::Specifier::Cookie(c)) => Some(HashPolicy::Cookie(c.name.clone())),
            Some(p::hash_policy::Specifier::ConnectionProperties(c)) if c.source_ip => {
                Some(HashPolicy::SourceIp)
            }
            Some(p::hash_policy::Specifier::QueryParameter(q)) => {
                Some(HashPolicy::Query(q.name.clone()))
            }
            _ => None,
        })
        .collect();
    let mirrors = ra
        .request_mirror_policies
        .iter()
        .filter(|m| !m.cluster.is_empty())
        .map(|m| {
            (
                reg.cluster_slot(&m.cluster),
                m.runtime_fraction
                    .as_ref()
                    .and_then(|f| f.default_value.as_ref())
                    .map(|p| p.per_million())
                    .unwrap_or(1_000_000),
                !m.disable_shadow_host_suffix_append,
            )
        })
        .collect();
    let websocket = websocket_setting(
        ra.upgrade_configs
            .iter()
            .map(|u| (u.upgrade_type.as_str(), u.enabled.as_ref().map(|b| b.value))),
    );
    let connect_terminate = ra
        .upgrade_configs
        .iter()
        .any(|u| u.upgrade_type.eq_ignore_ascii_case("CONNECT") && u.connect_config.is_some());
    Ok(ForwardAction {
        connect_terminate,
        cluster_not_found: match ra.cluster_not_found_response_code {
            1 => 404,
            2 => 500,
            _ => 503,
        },
        target,
        // 要求を送り終えてから数える（応答の窓）。Istio は既定で 0s（無制限）を明示する。未指定の Envoy の既定は 15s
        timeout: RouteTimeout::new(
            if ra.timeout.is_some() {
                dur_nonzero(&ra.timeout)
            } else {
                Some(Duration::from_secs(15))
            },
            None,
        ),
        idle_timeout: dur_nonzero(&ra.idle_timeout),
        retry: ra.retry_policy.as_ref().map(retry_policy),
        prefix_rewrite: {
            config_path("prefix_rewrite", &ra.prefix_rewrite)?;
            (!ra.prefix_rewrite.is_empty()).then(|| Bytes::from(ra.prefix_rewrite.clone()))
        },
        regex_rewrite,
        host_rewrite,
        mirrors,
        hash,
        websocket,
    })
}

// ---------------------------------------------------------------------------
// クラスタ・エンドポイント
// ---------------------------------------------------------------------------

/// Envoy の `OutlierDetection`。読むのは連続 5xx・連続ゲートウェイの失敗の回数、外す時間とその延び・上限・ゆらぎ・`interval`
/// （B-728）、外れの上限（B-733）。無いフィールドは Envoy の `DetectorConfig` の既定（ゲートウェイの失敗だけは、強制の割合を
/// 読むまで検出しない。B-734）。`max_ejection_time` が `base_ejection_time` より短いクラスタは Envoy と同じく拒否する。
fn outlier_detection(name: &str, o: &p::OutlierDetection) -> R<OutlierCfg> {
    let u32_or = |v: &Option<p::UInt32Value>, d: u32| v.as_ref().map_or(d, |x| x.value);
    let base_ejection = dur(&o.base_ejection_time).unwrap_or(Duration::from_secs(30));
    let max_ejection =
        dur(&o.max_ejection_time).unwrap_or_else(|| base_ejection.max(Duration::from_secs(300)));
    if max_ejection < base_ejection {
        return Err(format!(
            "cluster {name}: outlier detection max_ejection_time ({max_ejection:?}) is shorter than base_ejection_time ({base_ejection:?})"
        ));
    }
    Ok(OutlierCfg {
        consecutive_5xx: u32_or(&o.consecutive_5xx, 5),
        consecutive_gateway: u32_or(&o.consecutive_gateway_failure, 0),
        base_ejection,
        max_ejection_percent: u32_or(&o.max_ejection_percent, 10).min(100),
        always_eject_one: o.always_eject_one_host.as_ref().is_some_and(|b| b.value),
        interval: dur(&o.interval).unwrap_or(Duration::from_secs(10)),
        readmit: Readmit::Envoy {
            max_ejection,
            jitter: dur(&o.max_ejection_time_jitter).unwrap_or_default(),
        },
    })
}

/// 走査の指摘を見ない [`cluster_with`]
pub fn cluster(c: &p::Cluster) -> R<ClusterCfg> {
    cluster_with(c, &Unreads::default())
}

/// クラスタを変換する。`found` は資源の走査の指摘で、断る欄が在ればクラスタを断る
pub fn cluster_with(c: &p::Cluster, found: &Unreads) -> R<ClusterCfg> {
    if let Some(e) = found.refusal() {
        return Err(format!("cluster {}: {e}", c.name));
    }
    let kind = match c.r#type {
        0 => ClusterKind::Static,
        1 | 2 => ClusterKind::StrictDns,
        3 => ClusterKind::Eds,
        4 => ClusterKind::OriginalDst,
        t => return Err(format!("cluster {}: unsupported type {}", c.name, t)),
    };
    // B-1254: 要求の宛先の名前を引くクラスタは作れない。静的な空のクラスタにも、元の宛先への素通しにもせず断る
    // （このクラスタへのルートは、クラスタが無いとして 503）
    if let Some(ct) = &c.cluster_type {
        if ct.name == "envoy.clusters.dynamic_forward_proxy" {
            return Err(format!(
                "cluster {}: cluster type envoy.clusters.dynamic_forward_proxy is not supported",
                c.name
            ));
        }
        wire::warn_value::<p::Cluster>(38);
    }
    let lb = match c.lb_policy {
        1 => LbPolicy::LeastRequest,
        2 => LbPolicy::RingHash,
        3 => LbPolicy::Random,
        5 => LbPolicy::Maglev,
        _ => LbPolicy::RoundRobin,
    };
    let hpo = c
        .typed_extension_protocol_options
        .get("envoy.extensions.upstreams.http.v3.HttpProtocolOptions")
        .map(|any| {
            // 読めなければ拒否する（捨てると `auto_san_validation` も消える。B-1025）
            decode_any::<p::HttpProtocolOptions>(any, p::T_HTTP_PROTOCOL_OPTIONS)
                .map_err(|e| format!("cluster {}: invalid HttpProtocolOptions: {e}", c.name))
        })
        .transpose()?;
    // veil が自分でする istio の metadata exchange のほかの上流フィルタは実行できないので、断る（黙って捨てない）
    for f in &c.filters {
        match f.typed_config.as_ref().map(inner_type).as_deref() {
            Some(p::T_METADATA_EXCHANGE) => {}
            // 観測のラベル（baggage）を読むだけのフィルタで、安全上の意味は無い。断ると、この設定の waypoint の
            // EDS のクラスタが全部使えなくなるので、警告の側
            Some(p::T_PEER_METADATA_UPSTREAM) => wire::warn_value::<p::Cluster>(40),
            other => {
                return Err(format!(
                    "cluster {}: unsupported upstream filter \"{}\"",
                    c.name,
                    crate::config::shown(other.unwrap_or("without a typed_config"))
                ))
            }
        }
    }
    // B-375: Istio は DestinationRule の TLS（SIMPLE・MUTUAL）に `sni`・`subjectAltNames` を書かないとき、
    // auto_sni・auto_san_validation を付ける（要求の Host を SNI にして、その名前で証明書を検査する）。読まずに
    // 宛先の IP を名前にして繋ぎ、信頼アンカーにつながる証明書なら宛先を問わず通していた
    let auto_sni = hpo
        .as_ref()
        .and_then(|h| h.upstream_http_protocol_options.as_ref())
        .is_some_and(|u| u.auto_sni || u.auto_san_validation);
    let mut tls_matches = Vec::new();
    for (i, m) in c.transport_socket_matches.iter().enumerate() {
        // B-1314: 文字列でない条件を落とすと、残りだけで一致する（全部落ちれば、何にでも一致する）
        if let Some(key) = m.r#match.as_ref().and_then(non_string_key) {
            return Err(format!(
                "cluster {}: transport_socket_matches[{i}]: match value of \"{}\" is not a string",
                c.name,
                crate::config::shown(key)
            ));
        }
        let crit = m.r#match.as_ref().map(struct_strings).unwrap_or_default();
        let tls = match &m.transport_socket {
            Some(ts) => transport_socket_upstream(ts, auto_sni)
                .map_err(|e| format!("cluster {}: {}", c.name, e))?,
            // B-1032: 平文は `raw_buffer` と書いて来る。何も書いていない物を平文と読まない
            None => {
                return Err(format!(
                    "cluster {}: transport socket match without a transport_socket",
                    c.name
                ))
            }
        };
        tls_matches.push((crit, tls));
    }
    let mut tls_default = match &c.transport_socket {
        Some(ts) => transport_socket_upstream(ts, auto_sni)
            .map_err(|e| format!("cluster {}: {}", c.name, e))?,
        None => None,
    };
    // B-1315: ORIGINAL_DST の相手はメタデータを持たないので、一致の表で当たるのは条件の空の項だけ。ワーカーは
    // この種類のクラスタでは `tls_default` だけを見るので、ここで解く
    if kind == ClusterKind::OriginalDst {
        if let Some((_, tls)) = tls_matches.iter().find(|(crit, _)| crit.is_empty()) {
            tls_default = tls.clone();
        }
    }
    let mut proto = UpstreamProto::Http1;
    let mut idle_timeout = Duration::from_secs(3600);
    let mut max_requests_per_conn = 0;
    {
        if let Some(hpo) = &hpo {
            proto = match &hpo.upstream_protocol_options {
                Some(p::http_protocol_options::UpstreamProtocolOptions::ExplicitHttpConfig(e)) => {
                    if e.http2_protocol_options.is_some() {
                        UpstreamProto::Http2
                    } else {
                        UpstreamProto::Http1
                    }
                }
                Some(
                    p::http_protocol_options::UpstreamProtocolOptions::UseDownstreamProtocolConfig(
                        _,
                    ),
                ) => UpstreamProto::UseDownstream,
                Some(p::http_protocol_options::UpstreamProtocolOptions::AutoConfig(_)) => {
                    UpstreamProto::UseDownstream
                }
                None => UpstreamProto::Http1,
            };
            if let Some(common) = &hpo.common_http_protocol_options {
                if let Some(d) = dur_nonzero(&common.idle_timeout) {
                    idle_timeout = d;
                }
                if let Some(m) = &common.max_requests_per_connection {
                    max_requests_per_conn = m.value;
                }
            }
        }
    }
    let th = c
        .circuit_breakers
        .as_ref()
        .and_then(|cb| cb.thresholds.iter().find(|t| t.priority == 0).cloned())
        .unwrap_or_default();
    let lim = |v: &Option<p::UInt32Value>, d: u32| v.as_ref().map(|x| x.value).unwrap_or(d);
    let outlier = match &c.outlier_detection {
        Some(o) => Some(outlier_detection(&c.name, o)?),
        None => None,
    };
    let (mut service_host, mut service_name, mut service_namespace) =
        (Bytes::new(), Bytes::new(), Bytes::new());
    if let Some(md) = &c.metadata {
        if let Some(istio) = md.filter_metadata.get("istio") {
            if let Some(svc) = istio
                .fields
                .get("services")
                .and_then(|v| v.as_list())
                .and_then(|l| l.values.first())
                .and_then(|v| v.as_struct())
            {
                service_host = Bytes::from(svc.get_str("host").unwrap_or("").to_string());
                service_name = Bytes::from(svc.get_str("name").unwrap_or("").to_string());
                service_namespace = Bytes::from(svc.get_str("namespace").unwrap_or("").to_string());
            }
        }
    }
    let bind = c
        .upstream_bind_config
        .as_ref()
        .and_then(|b| b.source_address.as_ref())
        .and_then(|sa| {
            let ip: std::net::IpAddr = sa.address.parse().ok()?;
            Some((ip, sa.port_value))
        })
        .map(|(ip, port)| {
            u16::try_from(port)
                .map(|port| SocketAddr::new(ip, port))
                .map_err(|_| format!("invalid upstream_bind_config.source_address port {port}"))
        })
        .transpose()?;
    let eds_name = c
        .eds_cluster_config
        .as_ref()
        .map(|e| e.service_name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| c.name.clone());
    let svc_labels =
        crate::mesh::stats::service_labels(&service_host, &service_name, &service_namespace);
    let port_override = c
        .original_dst_lb_config
        .as_ref()
        .and_then(|o| o.upstream_port_override.as_ref())
        .map(|p| {
            u16::try_from(p.value)
                .map_err(|_| format!("invalid upstream_port_override {}", p.value))
        })
        .transpose()?;
    Ok(ClusterCfg {
        port_override,
        svc_labels,
        // アクセスログの `%UPSTREAM_CLUSTER%` に入る。制御文字で行を増やさせない（B-1243。引くのは資源の名前で、この欄ではない）
        name: crate::config::bounded_line(&c.name, usize::MAX),
        kind,
        lb,
        connect_timeout: dur(&c.connect_timeout).unwrap_or(Duration::from_secs(5)),
        bind,
        tls_matches,
        tls_default,
        auto_sni,
        proto,
        idle_timeout,
        max_requests_per_conn,
        outlier,
        max_connections: lim(&th.max_connections, 1024),
        max_pending: lim(&th.max_pending_requests, 1024),
        max_requests: lim(&th.max_requests, 1024),
        max_retries: lim(&th.max_retries, 3),
        service_host,
        service_name,
        service_namespace,
        eds_name,
    })
}

/// 静的クラスタ（`load_assignment`）・STRICT_DNS のエンドポイント。名前の解決はこのスレッドで行う
/// （制御プレーン用の専用スレッド）。
pub fn static_endpoints(c: &p::Cluster) -> Option<EndpointSet> {
    let la = c.load_assignment.as_ref()?;
    Some(endpoint_set(la, c.r#type == 1 || c.r#type == 2))
}

pub fn endpoint_set(la: &p::ClusterLoadAssignment, resolve_names: bool) -> EndpointSet {
    let mut eps = Vec::new();
    for loc in &la.endpoints {
        let locality = loc
            .locality
            .as_ref()
            .map(|l| (l.region.clone(), l.zone.clone(), l.sub_zone.clone()))
            .unwrap_or_default();
        for lb in &loc.lb_endpoints {
            let Some(ep) = &lb.endpoint else { continue };
            let Some(addr_msg) = &ep.address else {
                continue;
            };
            // 16 ビットに切り詰めると、別のポートへつなぐ
            if matches!(&addr_msg.address, Some(p::address::Address::SocketAddress(sa))
                if sa.port_value > u32::from(u16::MAX))
            {
                wire::tell_once("[mesh] ignoring an endpoint whose port is out of range".into());
                continue;
            }
            // 内部アドレス: 元の宛先はメタデータ `envoy.filters.listener.original_dst.local`
            let internal = match &addr_msg.address {
                Some(p::address::Address::EnvoyInternalAddress(ia)) => {
                    Some(Arc::<str>::from(ia.server_listener_name.as_str()))
                }
                _ => None,
            };
            let addrs: Vec<SocketAddr> = match addr_msg.socket_addr() {
                None if internal.is_some() => vec![lb
                    .metadata
                    .as_ref()
                    .and_then(|m| m.filter_metadata.get("envoy.filters.listener.original_dst"))
                    .and_then(|s| s.get_str("local"))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))],
                Some(a) => vec![a],
                None if resolve_names => match &addr_msg.address {
                    Some(p::address::Address::SocketAddress(sa)) => {
                        resolve(&sa.address, sa.port_value as u16)
                    }
                    _ => Vec::new(),
                },
                None => Vec::new(),
            };
            for addr in addrs {
                let mut me = MeshEndpoint::new(addr);
                me.weight = lb
                    .load_balancing_weight
                    .as_ref()
                    .map(|w| w.value)
                    .unwrap_or(1)
                    .max(1);
                me.healthy = matches!(lb.health_status, 0 | 1 | 5);
                me.priority = loc.priority;
                me.locality = locality.clone();
                me.internal = internal.clone();
                if let Some(md) = &lb.metadata {
                    if let Some(m) = md.filter_metadata.get("envoy.transport_socket_match") {
                        me.socket_match = struct_strings(m);
                    }
                    if let Some(w) = md
                        .filter_metadata
                        .get("istio")
                        .and_then(|s| s.get_str("workload"))
                    {
                        me.workload = Bytes::from(w.to_string());
                    }
                }
                eps.push(me);
            }
        }
    }
    EndpointSet::new(eps)
}

// 理由付き allow: xDS の適用スレッド（制御プレーン用の専用スレッド）でだけ呼ぶ。
#[allow(clippy::disallowed_methods)]
fn resolve(host: &str, port: u16) -> Vec<SocketAddr> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .unwrap_or_default()
}

#[cfg(test)]
// 理由付き allow: テストは同期 I/O（std::net・std::fs）で前提を作る（データプレーンの外）。
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mesh::route_condition_tests::{cat, f, n};
    use crate::mesh::state::Registry;

    /// B-728・B-733: `OutlierDetection` の読み。無いフィールドは Envoy の既定（上限 10 %、`max_ejection_time` は 300 秒と base の
    /// 大きい方、ゆらぎ 0、`always_eject_one_host` は偽）、割合は 100 で止め、0 は 0 のまま。`max_ejection_time` が base より
    /// 短いものは拒否する
    #[test]
    fn outlier_detection_is_read_like_envoy() {
        let u = |v: u32| Some(p::UInt32Value { value: v });
        let d = |s: i64| {
            Some(p::Duration {
                seconds: s,
                nanos: 0,
            })
        };
        let o = outlier_detection("c", &p::OutlierDetection::default()).unwrap();
        assert_eq!(o.consecutive_5xx, 5);
        assert_eq!(o.base_ejection, Duration::from_secs(30));
        assert_eq!(o.interval, Duration::from_secs(10));
        assert_eq!((o.max_ejection_percent, o.always_eject_one), (10, false));
        assert_eq!(
            o.readmit,
            Readmit::Envoy {
                max_ejection: Duration::from_secs(300),
                jitter: Duration::ZERO
            }
        );
        let o = outlier_detection(
            "c",
            &p::OutlierDetection {
                consecutive_5xx: u(7),
                base_ejection_time: d(400),
                max_ejection_percent: u(150),
                max_ejection_time_jitter: d(3),
                always_eject_one_host: Some(p::BoolValue { value: true }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(o.consecutive_5xx, 7);
        assert_eq!((o.max_ejection_percent, o.always_eject_one), (100, true));
        assert_eq!(
            o.readmit,
            Readmit::Envoy {
                max_ejection: Duration::from_secs(400),
                jitter: Duration::from_secs(3)
            },
            "max_ejection_time defaults to base when base is longer than 300 s"
        );
        let o = outlier_detection(
            "c",
            &p::OutlierDetection {
                max_ejection_time: d(60),
                max_ejection_percent: u(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(o.max_ejection_percent, 0);
        assert!(
            matches!(o.readmit, Readmit::Envoy { max_ejection, .. } if max_ejection == Duration::from_secs(60))
        );
        let e = outlier_detection(
            "c",
            &p::OutlierDetection {
                base_ejection_time: d(60),
                max_ejection_time: d(30),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(e.contains("max_ejection_time"), "{e}");
    }

    /// B-442: 扱えない検証の設定（インラインでない trusted_ca・ピン留め・他の信頼アンカー）は、信頼アンカー無し
    /// （どの証明書も通す）として受けずに拒否する。必須のクライアント証明書に信頼アンカーが無いのも拒否する
    #[test]
    fn unsupported_validation_is_rejected() {
        use p::common_tls_context::ValidationContextType as V;
        let ctx = |v: p::CertificateValidationContext| p::CommonTlsContext {
            validation_context_type: Some(V::ValidationContext(v)),
            ..Default::default()
        };
        let source = |s: p::data_source::Specifier| p::DataSource { specifier: Some(s) };
        let bad = [
            p::CertificateValidationContext {
                trusted_ca: Some(source(p::data_source::Specifier::Filename(
                    "/etc/ssl/certs/ca-certificates.crt".into(),
                ))),
                ..Default::default()
            },
            p::CertificateValidationContext {
                trusted_ca: Some(source(p::data_source::Specifier::EnvironmentVariable(
                    "CA_BUNDLE".into(),
                ))),
                ..Default::default()
            },
            p::CertificateValidationContext {
                verify_certificate_hash: vec!["00".repeat(32)],
                ..Default::default()
            },
            p::CertificateValidationContext {
                verify_certificate_spki: vec!["A".repeat(44)],
                ..Default::default()
            },
            p::CertificateValidationContext {
                require_signed_certificate_timestamp: Some(p::BoolValue { value: true }),
                ..Default::default()
            },
            p::CertificateValidationContext {
                system_root_certs: Some(p::Unparsed {}),
                ..Default::default()
            },
            p::CertificateValidationContext {
                ca_certificate_provider_instance: Some(p::Unparsed {}),
                ..Default::default()
            },
        ];
        for v in bad {
            assert!(common_tls(&ctx(v.clone())).is_err(), "{v:?}");
            // 結合した検証の既定の側にあっても同じ
            let combined = p::CommonTlsContext {
                validation_context_type: Some(V::CombinedValidationContext(
                    p::CombinedCertificateValidationContext {
                        default_validation_context: Some(v),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            };
            assert!(common_tls(&combined).is_err());
        }
        // 検証の設定が空なら従来どおり信頼アンカー無し
        let (_, roots, _, _) = common_tls(&ctx(Default::default())).unwrap();
        assert!(roots.is_none());
        let downstream = |require: bool| p::DownstreamTlsContext {
            common_tls_context: Some(ctx(Default::default())),
            require_client_certificate: Some(p::BoolValue { value: require }),
            ..Default::default()
        };
        assert!(downstream_tls(&downstream(true)).is_err());
    }

    /// F-377・B-704: 失効リストの与え方（Envoy と同じ）。空・空白だけのファイル（istio-agent が既定で送る空の
    /// `ca-crl.pem`）は失効リストなし、読めないファイル・壊れた中身・環境変数は拒否（文はパスを名指し、中身を載せない）
    #[test]
    fn crl_sources_follow_envoy() {
        use crate::mesh::identity::test_pki::*;
        use p::data_source::Specifier as S;
        let ca = root("tr-crl-src-ca");
        let list = crl_pem(&ca, &[5], false);
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, body: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path.to_str().unwrap().to_string()
        };
        let vc = |s: Option<S>, only_leaf: bool| p::CertificateValidationContext {
            crl: Some(p::DataSource { specifier: s }),
            only_verify_leaf_cert_crl: only_leaf,
            ..Default::default()
        };
        // crl が無い・中身の指定が無い・空
        assert!(revocation_lists(&Default::default()).unwrap().is_none());
        assert!(revocation_lists(&vc(None, false)).unwrap().is_none());
        assert!(
            revocation_lists(&vc(Some(S::InlineBytes(Vec::new())), false))
                .unwrap()
                .is_none()
        );
        assert!(
            revocation_lists(&vc(Some(S::InlineString(" \n".into())), true))
                .unwrap()
                .is_none()
        );
        assert!(
            revocation_lists(&vc(Some(S::Filename(file("empty.pem", b""))), false))
                .unwrap()
                .is_none()
        );
        assert!(
            revocation_lists(&vc(Some(S::Filename(file("ws.pem", b"\n \r\n\t"))), false))
                .unwrap()
                .is_none()
        );
        // 中身のある失効リスト（インライン・ファイル）。葉だけの指定もそのまま渡す
        let l = revocation_lists(&vc(Some(S::InlineString(list.clone())), true))
            .unwrap()
            .unwrap();
        assert_eq!(l.crls.len(), 1);
        assert!(l.only_leaf);
        let l = revocation_lists(&vc(Some(S::InlineBytes(list.clone().into_bytes())), false))
            .unwrap()
            .unwrap();
        assert!(!l.only_leaf);
        let good = file("ca-crl.pem", list.as_bytes());
        assert_eq!(
            revocation_lists(&vc(Some(S::Filename(good)), false))
                .unwrap()
                .unwrap()
                .crls
                .len(),
            1
        );
        // 読めないファイル（無い・ディレクトリ）
        let missing = dir.path().join("missing.pem").to_str().unwrap().to_string();
        let e = revocation_lists(&vc(Some(S::Filename(missing.clone())), false)).unwrap_err();
        assert!(e.contains(&missing), "{e}");
        let d = dir.path().to_str().unwrap().to_string();
        let e = revocation_lists(&vc(Some(S::Filename(d.clone())), false)).unwrap_err();
        assert!(e.contains(&d) && e.contains("not a regular file"), "{e}");
        // 壊れた中身（パスを名指し、中身は載せない）
        let bad = file("bad.pem", b"s3cr3t-not-a-crl");
        let e = revocation_lists(&vc(Some(S::Filename(bad.clone())), false)).unwrap_err();
        assert!(e.contains(&bad) && !e.contains("s3cr3t"), "{e}");
        // 環境変数
        let e =
            revocation_lists(&vc(Some(S::EnvironmentVariable("CRL".into())), false)).unwrap_err();
        assert!(e.contains("environment variable"), "{e}");
        // FIFO: 開くときに書き手を待たず（`O_NONBLOCK`）、普通のファイルでないとして断る（SDS・xDS のスレッドを
        // 止めない）。待ってしまう退行は時間切れで落とす
        let fifo = dir.path().join("fifo.pem");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c` は NUL で終わるパスで、呼び出しの間生きている。mkfifo はそのパスに FIFO を作るだけ
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let fifo = fifo.to_str().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let vc_fifo = vc(Some(S::Filename(fifo.clone())), false);
        std::thread::spawn(move || {
            let _ = tx.send(revocation_lists(&vc_fifo).map(|l| l.is_some()));
        });
        let e = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("reading a FIFO as a revocation list blocked")
            .unwrap_err();
        assert!(e.contains(&fifo) && e.contains("not a regular file"), "{e}");
        // 装置へのシンボリックリンク
        let dev = dir.path().join("dev.pem");
        std::os::unix::fs::symlink("/dev/zero", &dev).unwrap();
        let dev = dev.to_str().unwrap().to_string();
        let e = revocation_lists(&vc(Some(S::Filename(dev.clone())), false)).unwrap_err();
        assert!(e.contains(&dev) && e.contains("not a regular file"), "{e}");
        // 上限より 1 バイト大きいファイル（疎なファイル）
        let big = dir.path().join("big.pem");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(CRL_FILE_MAX + 1)
            .unwrap();
        let big = big.to_str().unwrap().to_string();
        let e = revocation_lists(&vc(Some(S::Filename(big.clone())), false)).unwrap_err();
        assert!(e.contains(&big) && e.contains("larger than"), "{e}");
    }

    /// F-377: 置き場所。インラインの検証コンテキスト（自前の trusted_ca）は検査し、結合した検証の既定の側の中身の
    /// ある失効リストと葉だけの指定は SDS の秘密へ置くよう拒否する（空は受ける）。trusted_ca の無い失効リストは拒否
    #[test]
    fn crl_placement_in_tls_contexts() {
        use crate::mesh::identity::test_pki::*;
        use p::common_tls_context::ValidationContextType as V;
        use p::data_source::Specifier as S;
        let ca = root("tr-crl-place-ca");
        let list = crl_pem(&ca, &[9], false);
        let inline = |s: &str| {
            Some(p::DataSource {
                specifier: Some(S::InlineString(s.to_string())),
            })
        };
        let ctx = |v: p::CertificateValidationContext| p::CommonTlsContext {
            validation_context_type: Some(V::ValidationContext(v)),
            ..Default::default()
        };
        // インラインの信頼アンカー + 失効リスト: 名前に失効リストの印が入り、失効リストが効く
        let (_, roots, _, _lease_list) = common_tls(&ctx(p::CertificateValidationContext {
            trusted_ca: inline(&ca.pem),
            crl: inline(&list),
            ..Default::default()
        }))
        .unwrap();
        let n = roots.unwrap();
        assert!(n.contains(":crl:"), "{n}");
        assert_eq!(crate::mesh::identity::roots(&n).unwrap().crl_count, 1);
        // 空の失効リストは失効リストなし（名前も失効リストの無いものと同じ）
        let (_, roots_empty, _, _lease_empty) = common_tls(&ctx(p::CertificateValidationContext {
            trusted_ca: inline(&ca.pem),
            crl: inline(""),
            ..Default::default()
        }))
        .unwrap();
        let (_, roots_none, _, _lease_none) = common_tls(&ctx(p::CertificateValidationContext {
            trusted_ca: inline(&ca.pem),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(roots_empty, roots_none);
        let n = roots_none.unwrap();
        assert!(!n.contains(":crl:"));
        assert_eq!(crate::mesh::identity::roots(&n).unwrap().crl_count, 0);
        // trusted_ca の無い失効リスト
        assert!(common_tls(&ctx(p::CertificateValidationContext {
            crl: inline(&list),
            ..Default::default()
        }))
        .unwrap_err()
        .contains("requires trusted_ca"));
        // 結合した検証（Istio の ISTIO_MUTUAL）の既定の側
        let combined = |dv: p::CertificateValidationContext| p::CommonTlsContext {
            validation_context_type: Some(V::CombinedValidationContext(
                p::CombinedCertificateValidationContext {
                    default_validation_context: Some(dv),
                    validation_context_sds_secret_config: Some(p::SdsSecretConfig {
                        name: "ROOTCA".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let e = common_tls(&combined(p::CertificateValidationContext {
            crl: inline(&list),
            ..Default::default()
        }))
        .unwrap_err();
        assert!(e.contains("SDS validation context secret"), "{e}");
        let e = common_tls(&combined(p::CertificateValidationContext {
            only_verify_leaf_cert_crl: true,
            ..Default::default()
        }))
        .unwrap_err();
        assert!(e.contains("only_verify_leaf_cert_crl"), "{e}");
        let (_, roots, _, _) = common_tls(&combined(p::CertificateValidationContext {
            crl: inline("\n"),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(roots.as_deref(), Some("ROOTCA"));
    }

    /// B-375: `upstream_http_protocol_options` の auto_sni・auto_san_validation を読む
    #[test]
    fn cluster_reads_auto_sni() {
        use prost::Message;
        let with = |u: Option<p::UpstreamHttpProtocolOptions>| {
            let mut c = p::Cluster {
                name: "outbound|443||api.example.com".into(),
                r#type: 0,
                ..Default::default()
            };
            c.typed_extension_protocol_options.insert(
                "envoy.extensions.upstreams.http.v3.HttpProtocolOptions".into(),
                p::Any {
                    type_url: p::T_HTTP_PROTOCOL_OPTIONS.into(),
                    value: p::HttpProtocolOptions {
                        upstream_http_protocol_options: u,
                        ..Default::default()
                    }
                    .encode_to_vec(),
                },
            );
            cluster(&c).unwrap().auto_sni
        };
        assert!(!with(None));
        assert!(with(Some(p::UpstreamHttpProtocolOptions {
            auto_sni: true,
            auto_san_validation: true,
        })));
        assert!(with(Some(p::UpstreamHttpProtocolOptions {
            auto_sni: false,
            auto_san_validation: true,
        })));
        assert!(!with(Some(p::UpstreamHttpProtocolOptions::default())));
    }

    /// B-316: 1 つのチェーンの network RBAC（Istio は DENY と ALLOW を別のフィルタにする）をすべて残す
    #[test]
    fn filter_chain_keeps_every_network_rbac() {
        use crate::mesh::xds::rbac::{Rbac, RbacFilterNetwork};
        use prost::Message;
        let rbac = |action: i32| p::Filter {
            name: "envoy.filters.network.rbac".into(),
            typed_config: Some(p::Any {
                type_url: "type.googleapis.com/envoy.extensions.filters.network.rbac.v3.RBAC"
                    .into(),
                value: RbacFilterNetwork {
                    rules: Some(Rbac {
                        action,
                        policies: Default::default(),
                    }),
                    shadow_rules: None,
                    matcher: None,
                }
                .encode_to_vec(),
            }),
        };
        let tcp = p::Filter {
            name: "envoy.filters.network.tcp_proxy".into(),
            typed_config: Some(p::Any {
                type_url: p::T_TCP_PROXY.into(),
                value: p::TcpProxy {
                    stat_prefix: "t".into(),
                    cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster("c".into())),
                    ..Default::default()
                }
                .encode_to_vec(),
            }),
        };
        let fc = p::FilterChain {
            name: "tcp".into(),
            filters: vec![rbac(1), rbac(0), tcp],
            ..Default::default()
        };
        let mut reg = Registry::default();
        let chain = filter_chain(&fc, &mut reg, Direction::Inbound, false).unwrap();
        let ChainAction::Tcp(tp) = &chain.action else {
            panic!("expected a TCP chain");
        };
        assert_eq!(tp.rbac.len(), 2);
        assert!(matches!(
            tp.rbac[0].action,
            crate::mesh::model::RbacAction::Deny
        ));
        assert!(matches!(
            tp.rbac[1].action,
            crate::mesh::model::RbacAction::Allow
        ));
    }

    /// waypoint の `main_internal` と同じ形の `filter_chain_matcher`（宛先 IP → 宛先ポート → チェーン名）。
    #[test]
    fn filter_chain_matcher_selects_by_destination_ip_and_port() {
        use prost::Message;
        let tec = |name: &str, ty: &str, value: Vec<u8>| p::TypedExtensionConfig {
            name: name.into(),
            typed_config: Some(p::Any {
                type_url: format!("type.googleapis.com/{}", ty),
                value,
            }),
        };
        let action = |chain: &str| p::XdsOnMatch {
            on_match: Some(p::xds_matcher::OnMatch::Action(tec(
                chain,
                "google.protobuf.StringValue",
                p::StringValue {
                    value: chain.into(),
                }
                .encode_to_vec(),
            ))),
        };
        let by_port = p::XdsMatcher {
            matcher_type: Some(p::xds_matcher::MatcherType::MatcherTree(
                p::XdsMatcherTree {
                    input: Some(tec(
                        "port",
                        "envoy.extensions.matching.common_inputs.network.v3.DestinationPortInput",
                        Vec::new(),
                    )),
                    tree_type: Some(p::xds_matcher::TreeType::ExactMatchMap(p::XdsMatchMap {
                        map: [("80".to_string(), action("svc-80"))].into_iter().collect(),
                    })),
                },
            )),
            on_no_match: None,
        };
        let ipm = p::XdsIpMatcher {
            range_matchers: vec![p::XdsIpRangeMatcher {
                ranges: vec![p::CidrRange {
                    address_prefix: "10.96.0.10".into(),
                    prefix_len: Some(p::UInt32Value { value: 32 }),
                }],
                on_match: Some(p::XdsOnMatch {
                    on_match: Some(p::xds_matcher::OnMatch::Matcher(Box::new(by_port))),
                }),
            }],
        };
        let m = p::XdsMatcher {
            matcher_type: Some(p::xds_matcher::MatcherType::MatcherTree(
                p::XdsMatcherTree {
                    input: Some(tec(
                        "ip",
                        "envoy.extensions.matching.common_inputs.network.v3.DestinationIPInput",
                        Vec::new(),
                    )),
                    tree_type: Some(p::xds_matcher::TreeType::CustomMatch(tec(
                        "ip",
                        "xds.type.matcher.v3.IPMatcher",
                        ipm.encode_to_vec(),
                    ))),
                },
            )),
            on_no_match: Some(Box::new(action("direct"))),
        };
        let chains = vec![
            p::FilterChain {
                name: "svc-80".into(),
                ..Default::default()
            },
            p::FilterChain {
                name: "direct".into(),
                ..Default::default()
            },
        ];
        // ワイヤ形式を経由して変換する
        let m = p::XdsMatcher::decode(m.encode_to_vec().as_slice()).unwrap();
        let cm = chain_matcher(&m, &chains).unwrap();
        let facts = |dst: &str| ConnFacts {
            dst: Some(dst.parse().unwrap()),
            src: None,
            sni: None,
            transport: None,
            alpn: &[],
        };
        assert_eq!(cm.eval(&facts("10.96.0.10:80")), Some(0));
        assert_eq!(cm.eval(&facts("10.96.0.10:81")), Some(1));
        assert_eq!(cm.eval(&facts("10.96.0.11:80")), Some(1));
    }

    /// 規模の試験（F-218）: サービス数 × エンドポイント数の EDS を適用し、1 件の更新の時間・メモリと、更新中の
    /// エンドポイントの選択（データプレーンの処理）の落ち込みを測る。既定は 500 × 10（速い）、
    /// `VEIL_MESH_SCALE_SERVICES=5000` で設計の規模（5,000 サービス・50,000 エンドポイント）。結果は標準出力。
    #[test]
    fn eds_scale_update_cost() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let services: usize = std::env::var("VEIL_MESH_SCALE_SERVICES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500);
        let per = 10usize;
        let la = |svc: usize, gen: usize| p::ClusterLoadAssignment {
            cluster_name: format!("outbound|80||svc-{svc}.ns.svc.cluster.local"),
            endpoints: vec![p::LocalityLbEndpoints {
                locality: None,
                lb_endpoints: (0..per)
                    .map(|i| p::LbEndpoint {
                        endpoint: Some(p::Endpoint {
                            address: Some(p::Address {
                                address: Some(p::address::Address::SocketAddress(
                                    p::SocketAddress {
                                        address: format!(
                                            "10.{}.{}.{}",
                                            (svc / 250) % 250,
                                            svc % 250,
                                            (i + gen) % 250 + 1
                                        ),
                                        port_value: 8080,
                                    },
                                )),
                            }),
                        }),
                        health_status: 1,
                        metadata: None,
                        load_balancing_weight: None,
                    })
                    .collect(),
                priority: 0,
            }],
        };
        let rss_kb = || {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("VmRSS:"))
                        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                })
                .unwrap_or(0)
        };
        let rss0 = rss_kb();
        let slots: Vec<Arc<ClusterSlot>> = (0..services)
            .map(|i| Arc::new(ClusterSlot::new(&format!("svc-{i}"))))
            .collect();
        let t0 = std::time::Instant::now();
        for (i, s) in slots.iter().enumerate() {
            s.replace_endpoints(endpoint_set(&la(i, 0), false));
        }
        let initial = t0.elapsed();
        let rss1 = rss_kb();
        // 更新中のエンドポイントの選択の回数（別スレッドで回し続ける）
        let stop = Arc::new(AtomicBool::new(false));
        let picks = Arc::new(AtomicU64::new(0));
        let cfg = Arc::new(ClusterCfg {
            name: "c".into(),
            kind: ClusterKind::Eds,
            lb: LbPolicy::LeastRequest,
            connect_timeout: Duration::from_secs(1),
            bind: None,
            tls_matches: Vec::new(),
            tls_default: None,
            auto_sni: false,
            proto: UpstreamProto::Http1,
            idle_timeout: Duration::from_secs(60),
            max_requests_per_conn: 0,
            outlier: None,
            max_connections: 1024,
            max_pending: 1024,
            max_requests: 1024,
            max_retries: 3,
            service_host: Bytes::new(),
            service_name: Bytes::new(),
            service_namespace: Bytes::new(),
            eds_name: "c".into(),
            svc_labels: None,
            port_override: None,
        });
        for s in &slots {
            s.cfg.store(Arc::new(Some(cfg.clone())));
        }
        let run = |secs: u64| {
            let (stop, picks, slots) = (stop.clone(), picks.clone(), slots.clone());
            std::thread::spawn(move || {
                let mut i = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let s = &slots[i % slots.len()];
                    if let Ok(p) = crate::mesh::upstream::pick(s, None, None, &[]) {
                        p.begin();
                        p.end(false, false);
                    }
                    picks.fetch_add(1, Ordering::Relaxed);
                    i = i.wrapping_add(7919);
                }
                let _ = secs;
            })
        };
        // 更新なし
        let h = run(1);
        // 理由付き allow: 試験のスレッドで時間を測る
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        let idle_rate = picks.swap(0, Ordering::Relaxed) as f64 / 0.5;
        stop.store(false, Ordering::Relaxed);
        // 更新あり（全サービスのエンドポイントを 1 件ずつ入れ替え続ける）
        let h = run(1);
        let t1 = std::time::Instant::now();
        let mut updates = 0usize;
        while t1.elapsed() < Duration::from_millis(500) {
            let i = updates % services;
            slots[i].replace_endpoints(endpoint_set(&la(i, updates / services + 1), false));
            updates += 1;
        }
        let busy = t1.elapsed();
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        let busy_rate = picks.load(Ordering::Relaxed) as f64 / busy.as_secs_f64();
        let per_update_us = busy.as_secs_f64() * 1e6 / updates.max(1) as f64;
        println!(
            "eds scale: services={} endpoints={} initial={:?} ({:.1} us/service) rss=+{} kB \
             update={:.1} us/service picks/s idle={:.0} during-updates={:.0} ({:.1}%)",
            services,
            services * per,
            initial,
            initial.as_secs_f64() * 1e6 / services as f64,
            rss1.saturating_sub(rss0),
            per_update_us,
            idle_rate,
            busy_rate,
            busy_rate / idle_rate.max(1.0) * 100.0
        );
        assert!(
            per_update_us < 5_000.0,
            "one EDS update must stay well below 5 ms"
        );
    }

    #[test]
    fn route_table_selects_vhost_like_envoy() {
        let rc = p::RouteConfiguration {
            name: "80".into(),
            virtual_hosts: vec![
                p::VirtualHost {
                    name: "whoami".into(),
                    domains: vec![
                        "whoami.demo.svc.cluster.local".into(),
                        "whoami".into(),
                        "10.96.0.5".into(),
                    ],
                    routes: vec![p::Route {
                        name: "default".into(),
                        r#match: Some(p::RouteMatch {
                            path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                            ..Default::default()
                        }),
                        action: Some(p::route::Action::Route(p::RouteAction {
                            cluster_specifier: Some(p::route_action::ClusterSpecifier::Cluster(
                                "outbound|80||whoami.demo.svc.cluster.local".into(),
                            )),
                            timeout: Some(p::Duration {
                                seconds: 0,
                                nanos: 0,
                            }),
                            ..Default::default()
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                p::VirtualHost {
                    name: "wild".into(),
                    domains: vec!["*.example.com".into()],
                    ..Default::default()
                },
                p::VirtualHost {
                    name: "allow_any".into(),
                    domains: vec!["*".into()],
                    ..Default::default()
                },
            ],
            ignore_port_in_host_matching: true,
            ..Default::default()
        };
        let mut reg = Registry::default();
        let t = route_table(&rc, &mut reg).unwrap();
        assert_eq!(t.select_vhost(b"whoami").unwrap().name, "whoami");
        assert_eq!(t.select_vhost(b"WHOAMI:80").unwrap().name, "whoami");
        assert_eq!(t.select_vhost(b"10.96.0.5:80").unwrap().name, "whoami");
        assert_eq!(t.select_vhost(b"a.example.com").unwrap().name, "wild");
        assert_eq!(t.select_vhost(b"other").unwrap().name, "allow_any");
        let r = &t.vhosts[0].routes[0];
        match &r.action {
            RouteAction::Forward(f) => {
                assert!(f.timeout.is_none(), "Istio の 0s は無制限");
                assert!(reg
                    .clusters
                    .contains_key("outbound|80||whoami.demo.svc.cluster.local"));
            }
            _ => panic!(),
        }
    }

    /// B-725: 直接の応答とフォルトの注入の abort のステータスは 200〜599 だけ（Envoy の検証と同じ）。1xx・範囲外は設定を
    /// 拒否し（RDS・LDS の NACK。拒否したリソースは前の設定のまま）、どのルートか分かる理由を返す
    #[test]
    fn local_reply_statuses_outside_200_to_599_are_rejected() {
        let direct = |status: u32| p::Route {
            name: "d".into(),
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                ..Default::default()
            }),
            action: Some(p::route::Action::DirectResponse(p::DirectResponseAction {
                status,
                body: None,
            })),
            ..Default::default()
        };
        let mut reg = Registry::default();
        // 直接の応答のステータスはルートの動作なので、そのルートを閉じる（500）
        for bad in [0, 100, 103, 199, 600, 65_736] {
            let (r, notes) =
                crate::mesh::httpcore::collect_notes(|| route(&direct(bad), &mut reg).unwrap());
            let e = notes.closed_summary().expect("closed");
            assert!(e.contains(&format!("direct_response status {bad}")), "{e}");
            assert!(
                matches!(r.action, RouteAction::Direct { status: 500, .. }),
                "{bad}"
            );
        }
        for ok in [200, 204, 304, 599] {
            match route(&direct(ok), &mut reg).unwrap().action {
                RouteAction::Direct { status, .. } => assert_eq!(u32::from(status), ok),
                _ => panic!(),
            }
        }
        // 経路の表（RDS）でも同じ（理由にルートとバーチャルホストの名前が付く）
        let rc = p::RouteConfiguration {
            name: "rc".into(),
            virtual_hosts: vec![p::VirtualHost {
                name: "vh".into(),
                domains: vec!["*".into()],
                routes: vec![direct(103)],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (t, notes) =
            crate::mesh::httpcore::collect_notes(|| route_table(&rc, &mut reg).unwrap());
        let e = notes.closed_summary().expect("closed");
        assert!(e.contains("vhost vh") && e.contains("route d"), "{e}");
        assert!(matches!(
            t.vhosts[0].routes[0].action,
            RouteAction::Direct { status: 500, .. }
        ));
        let abort = |http_status: u32| p::HttpFault {
            abort: Some(p::FaultAbort {
                http_status,
                ..Default::default()
            }),
            ..Default::default()
        };
        for bad in [100, 103, 199, 600] {
            let e = fault_cfg(&abort(bad)).expect_err("rejected");
            assert!(e.contains(&format!("fault abort http_status {bad}")), "{e}");
        }
        assert_eq!(
            fault_cfg(&abort(503)).unwrap().abort_http.map(|a| a.0),
            Some(503)
        );
        // 0 は HTTP の abort が無い（gRPC の abort だけのもの）
        assert!(fault_cfg(&abort(0)).unwrap().abort_http.is_none());
    }

    fn regex(re: &str) -> p::RegexMatcher {
        p::RegexMatcher { regex: re.into() }
    }

    fn regex_string(re: &str) -> p::StringMatcher {
        p::StringMatcher {
            ignore_case: false,
            pattern: Some(p::string_matcher::Pattern::SafeRegex(regex(re))),
        }
    }

    fn regex_route(re: &str) -> p::Route {
        p::Route {
            name: "strict".into(),
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::SafeRegex(regex(re))),
                ..Default::default()
            }),
            action: Some(p::route::Action::NonForwardingAction(p::Empty {})),
            ..Default::default()
        }
    }

    /// B-1024: `safe_regex` は値の全体への一致（regex.proto「matched against the full string, not as a partial match」）。
    /// 枝の順・量指定子の貪欲さ・頭の旗で変わらない
    #[test]
    fn b1024_safe_regex_is_a_full_match() {
        let cases = [
            ("/admin|/admin/x", "/admin", true),
            ("/admin|/admin/x", "/admin/x", true),
            ("/admin/x|/admin", "/admin/x", true),
            ("/admin|/admin/x", "/admin/xy", false),
            ("/admin|/admin/x", "/z/admin", false),
            ("a|b", "ab", false),
            ("a*?", "aaa", true),
            ("/a(/b)??", "/a/b", true),
            ("(?i)/admin|/admin/x", "/ADMIN/X", true),
            ("(?i)/admin|/admin/x", "/ADMIN/XY", false),
            ("(?m)/a", "/a\n/b", false),
            ("(?m)^/a$", "/b\n/a", false),
            ("(?m)^/a$", "/a", true),
            ("^/a$", "/a\n", false),
            ("/a.*", "/a\nb", false),
            ("(?s)/a.*", "/a\nb", true),
            ("(?x) /a ", "/a", true),
            ("", "", true),
            ("", "a", false),
        ];
        let wrong: Vec<_> = cases
            .iter()
            .filter(|(re, v, want)| {
                string_matcher(&regex_string(re))
                    .unwrap()
                    .matches(v.as_bytes())
                    != Ok(*want)
            })
            .collect();
        assert!(wrong.is_empty(), "wrong: {wrong:?}");
        // B-1072: UTF-8 でない値は、不一致でなく「評価できない」
        for re in ["(?s).*", "a", ""] {
            let m = string_matcher(&regex_string(re)).unwrap();
            assert_eq!(m.matches(b"a\xff"), Err(Unevaluable), "{re}");
        }
    }

    /// B-1024: 作れない正規表現は、どの欄でもリソースを拒否する（NACK）。括弧が釣り合わない物（包むと別の意味で作れてしまう）と、
    /// 行末のコメントで終わる物（包んだ括弧を飲む）も
    #[test]
    fn b1024_unusable_regex_is_rejected_in_every_field() {
        let mut reg = Registry::default();
        let mut accepted = Vec::new();
        for re in ["(", "\\", "/a)|(?:/b", "(?x)/a # note", "(?=/a)/a"] {
            let mut check = |what: &str, ok: bool| {
                if ok {
                    accepted.push(format!("{what} {re}"));
                }
            };
            check("string", string_matcher(&regex_string(re)).is_ok());
            let header = p::HeaderMatcher {
                name: "x".into(),
                specifier: Some(p::header_matcher::Specifier::SafeRegexMatch(regex(re))),
                ..Default::default()
            };
            check("header", header_match(&header).is_ok());
            check("path", route(&regex_route(re), &mut reg).is_ok());
            let mut query = regex_route("/a");
            query.r#match.as_mut().unwrap().query_parameters = vec![p::QueryParameterMatcher {
                name: "q".into(),
                specifier: Some(p::query_parameter_matcher::Specifier::StringMatch(
                    regex_string(re),
                )),
            }];
            check("query", route(&query, &mut reg).is_ok());
            let san = p::CertificateValidationContext {
                match_subject_alt_names: vec![regex_string(re)],
                ..Default::default()
            };
            check("san", san_matchers(Some(&san)).is_ok());
        }
        assert!(accepted.is_empty(), "accepted: {accepted:?}");
    }

    /// B-1024: ルートの正規表現（パス・ヘッダ・クエリ）と SAN の条件も値の全体に一致する（外れると、次の緩いルートに当たる）
    #[test]
    fn b1024_route_regex_selects_the_strict_route() {
        let mut reg = Registry::default();
        let mut r = regex_route("/admin|/admin/x");
        let none = |_: &str| None;
        let path = route(&r, &mut reg).unwrap();
        for (p, want) in [
            ("/admin", true),
            ("/admin/x", true),
            ("/admin/xy", false),
            ("/z/admin/x", false),
        ] {
            assert_eq!(
                path.matches(p.as_bytes(), b"", &none, false, &[]),
                Ok(want),
                "{p}"
            );
        }
        let m = r.r#match.as_mut().unwrap();
        m.path_specifier = Some(p::route_match::PathSpecifier::Prefix("/".into()));
        m.headers = vec![p::HeaderMatcher {
            name: "X-Role".into(),
            specifier: Some(p::header_matcher::Specifier::StringMatch(regex_string(
                "ops|ops-admin",
            ))),
            ..Default::default()
        }];
        m.query_parameters = vec![p::QueryParameterMatcher {
            name: "v".into(),
            specifier: Some(p::query_parameter_matcher::Specifier::StringMatch(
                regex_string("1|10"),
            )),
        }];
        let both = route(&r, &mut reg).unwrap();
        let role = |v: &'static str| {
            move |n: &str| (n == "x-role").then(|| Bytes::from_static(v.as_bytes()))
        };
        for (query, r, want) in [
            (&b"v=10"[..], "ops-admin", true),
            (b"v=100", "ops-admin", false),
            (b"v=10", "ops-admins", false),
        ] {
            assert_eq!(
                both.matches(b"/", query, &role(r), false, &[]),
                Ok(want),
                "{r}"
            );
        }
        let san = san_matchers(Some(&p::CertificateValidationContext {
            match_subject_alt_names: vec![regex_string("spiffe://td/a|spiffe://td/ab")],
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(san[0].matcher.matches(b"spiffe://td/ab"), Ok(true));
        assert_eq!(san[0].matcher.matches(b"spiffe://td/abc"), Ok(false));
    }

    /// `regex_rewrite` の在るルートで書き換えたパス（作れなければ `Err`）
    fn regex_rewritten(re: &str, substitution: &str, path: &str) -> R<String> {
        let mut r = regex_route(".*");
        r.action = Some(p::route::Action::Route(p::RouteAction {
            cluster_specifier: Some(p::route_action::ClusterSpecifier::Cluster("c".into())),
            regex_rewrite: Some(p::RegexMatchAndSubstitute {
                pattern: Some(regex(re)),
                substitution: substitution.into(),
            }),
            ..Default::default()
        }));
        let rc = p::RouteConfiguration {
            virtual_hosts: vec![p::VirtualHost {
                domains: vec!["*".into()],
                routes: vec![r],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (table, notes) =
            crate::mesh::httpcore::collect_notes(|| route_table(&rc, &mut Registry::default()));
        let table = table?;
        // 作れない書き換えのルートは閉じる
        if let Some(why) = notes.closed_summary() {
            return Err(why);
        }
        let RouteAction::Forward(action) = &table.vhosts[0].routes[0].action else {
            unreachable!()
        };
        let f = crate::mesh::l7::Forward {
            action: action.clone(),
            table: Arc::new(table),
            vh: 0,
            route: 0,
            cluster: Arc::new(ClusterSlot::new("c")),
            weighted: None,
            hash: None,
            delay: None,
            cors: None,
            jwt_remove: Vec::new(),
            span: None,
            #[cfg(feature = "wasm")]
            wasm: Default::default(),
        };
        let out = crate::mesh::l7::rewritten_path(&f, path.as_bytes()).unwrap();
        Ok(String::from_utf8(out.to_vec()).unwrap())
    }

    /// HCM のバイト列（原本の番号。ルート表は inline）に `UpgradeConfig` の欄の並び `upgrade` を足して変換し、websocket を
    /// 許すかを返す。読まない欄が無い事も見る
    fn hcm_websocket(upgrade: Vec<u8>) -> R<bool> {
        let bytes = cat(&[f(2, "hcm"), f(4, f(1, "rc")), f(23, upgrade)]);
        let (hcm, found) = wire::decode_lossy::<p::HttpConnectionManager>(&bytes)?;
        assert!(found.is_empty(), "{found:?}");
        let mut reg = Registry::default();
        http_cm(
            &hcm,
            Unreads::default(),
            &mut reg,
            Direction::Inbound,
            Vec::new(),
        )
        .map(|h| h.websocket)
    }

    /// 同じ種類の `upgrade_configs` が 2 つ在って `enabled` が食い違えば、HCM もルートも無効
    #[test]
    fn b1193_conflicting_websocket_upgrade_configs_disable_websocket() {
        let entry = |on: bool| f(23, cat(&[f(1, "websocket"), f(3, n(1, i64::from(on)))]));
        for (a, b, want) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let bytes = cat(&[f(2, "hcm"), f(4, f(1, "rc")), entry(a), entry(b)]);
            let (hcm, _) = wire::decode_lossy::<p::HttpConnectionManager>(&bytes).unwrap();
            let got = http_cm(
                &hcm,
                Unreads::default(),
                &mut Registry::default(),
                Direction::Inbound,
                Vec::new(),
            )
            .map(|h| h.websocket);
            assert_eq!(got, Ok(want), "hcm {a} {b}");
            let route = |on: bool| p::UpgradeConfig {
                upgrade_type: "websocket".into(),
                enabled: Some(p::BoolValue { value: on }),
                connect_config: None,
            };
            let ra = p::RouteAction {
                cluster_specifier: Some(p::route_action::ClusterSpecifier::Cluster("c".into())),
                upgrade_configs: vec![route(a), route(b)],
                ..Default::default()
            };
            let got = forward(&ra, &mut Registry::default()).map(|f| f.websocket);
            assert_eq!(got, Ok(Some(want)), "route {a} {b}");
        }
    }

    /// B-1184: HCM の `UpgradeConfig` は `filters` = 2・`enabled` = 3（ルートの型は `enabled` = 2）
    #[test]
    fn b1184_hcm_upgrade_enabled_false_disables_websocket() {
        let entry = |name: &str, more: Vec<u8>| cat(&[f(1, name), more]);
        let (on, off) = (f(3, n(1, 1)), f(3, []));
        assert_eq!(hcm_websocket(entry("websocket", Vec::new())), Ok(true));
        assert_eq!(hcm_websocket(entry("WebSocket", on.clone())), Ok(true));
        assert_eq!(hcm_websocket(entry("websocket", off)), Ok(false));
        assert_eq!(hcm_websocket(entry("CONNECT", on)), Ok(false));
        // upgrade ごとのフィルタの鎖は組めないので断る
        let filters = f(2, f(1, "envoy.filters.http.rbac"));
        let got = hcm_websocket(entry("websocket", filters));
        assert!(
            matches!(&got, Err(e) if e.contains("upgrade_configs filters")),
            "{got:?}"
        );
    }

    /// `allow_origin_string_match` を除く、2 つの `CorsPolicy` で番号が同じ欄（`allow_methods` = 2 〜
    /// `allow_credentials` = 6）
    fn cors_common() -> Vec<u8> {
        cat(&[
            f(2, "GET"),
            f(3, "x-allow"),
            f(4, "x-expose"),
            f(5, "600"),
            f(6, n(1, 1)),
        ])
    }

    /// `typed_per_filter_config` の CORS（filters.http.cors.v3）を変換し、指摘の種類（断る・警告）と一緒に返す
    fn filter_cors(body: Vec<u8>) -> (Arc<CorsCfg>, Vec<String>, Vec<String>) {
        let any = p::Any {
            type_url: "type.googleapis.com/envoy.extensions.filters.http.cors.v3.CorsPolicy".into(),
            value: body,
        };
        let m = HashMap::from([("envoy.filters.http.cors".to_string(), any)]);
        let (got, found) = wire::collect(|| per_filter_cors(&m, None));
        (
            got.unwrap().unwrap(),
            kinds(&found.refused),
            kinds(&found.warned),
        )
    }

    /// `VirtualHost.cors`・`RouteAction.cors` の CORS（route.v3）を変換し、指摘の種類と一緒に返す
    fn route_cors(body: Vec<u8>) -> (Arc<CorsCfg>, Vec<String>, Vec<String>) {
        let (c, mut found) = wire::decode_lossy::<p::CorsPolicy>(&body).unwrap();
        let (got, inner) = wire::collect(|| per_filter_cors(&HashMap::new(), Some(&c)));
        found.absorb(inner);
        (
            got.unwrap().unwrap(),
            kinds(&found.refused),
            kinds(&found.warned),
        )
    }

    fn kinds(found: &[wire::Unread]) -> Vec<String> {
        let mut out: Vec<String> = found.iter().map(wire::Unread::kind).collect();
        out.sort();
        out
    }

    fn assert_cors(c: &CorsCfg) {
        let allowed = |origin: &[u8]| match_any(&c.allow_origins, |m| m.matches(origin));
        assert_eq!(allowed(b"https://a.example"), Ok(true), "{c:?}");
        assert_eq!(allowed(b"https://b.example"), Ok(false), "{c:?}");
        assert_eq!(&c.allow_methods[..], b"GET");
        assert_eq!(&c.allow_headers[..], b"x-allow");
        assert_eq!(&c.expose_headers[..], b"x-expose");
        assert_eq!(&c.max_age[..], b"600");
        assert!(c.allow_credentials);
    }

    fn assert_inert_cors(c: &CorsCfg) {
        assert!(!c.allows(b"https://a.example"), "{c:?}");
        assert!(
            c.forward_unmatched_preflights && !c.allow_credentials,
            "{c:?}"
        );
    }

    /// B-1174: `filter_enabled` が 0% の指定は、応答にも preflight にも許可のヘッダを足さない。ルートで 0% なら、仮想ホストの
    /// 100% の指定も効かない（実際の要求で見る）
    #[test]
    fn b1174_filter_enabled_zero_percent_adds_no_permission() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        use crate::mesh::testing::{self, values, Opts};
        let body = |percent: i64| {
            cat(&[
                f(11, f(1, "https://a.example")),
                cors_common(),
                f(9, f(1, n(1, percent))),
                f(13, n(1, 1)),
            ])
        };
        let upstream = testing::upstream(
            8,
            Some(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
        );
        for (vhost, route) in [(None, 0), (Some(100), 0), (Some(0), 0), (None, 50)] {
            let mut m = testing::mesh(Opts {
                filters: vec![HttpFilterCfg::Cors],
                upstream: Some(upstream),
                ..Opts::default()
            });
            {
                let ctx = Arc::get_mut(&mut m.ctx).unwrap();
                let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
                let RouteRef::Inline(t) = &mut hcm.routes else {
                    unreachable!()
                };
                let vh = &mut Arc::get_mut(t).unwrap().vhosts[0];
                vh.cors = vhost.map(|p| route_cors(body(p)).0);
                vh.routes[0].cors = Some(route_cors(body(route)).0);
            }
            let case = format!("vhost {vhost:?}, route {route}");
            crate::runtime::block_on(async move {
                for req in [
                    &b"GET / HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\r\n"[..],
                    b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\
                      access-control-request-method: GET\r\n\r\n",
                ] {
                    let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
                    assert_eq!(r.status, 200, "{case} {r:?}");
                    for name in [
                        "access-control-allow-origin",
                        "access-control-allow-credentials",
                        "access-control-allow-methods",
                    ] {
                        assert!(values(&r.headers, name).is_empty(), "{case} {name} {r:?}");
                    }
                }
            });
        }
    }

    /// B-1174: `filters.http.cors.v3.CorsPolicy` は `allow_origin_string_match` = 1・`filter_enabled` = 7・
    /// `forward_not_matching_preflights` = 10
    #[test]
    fn b1174_filter_cors_policy_uses_its_own_field_numbers() {
        let body = |more: Vec<u8>| cat(&[f(1, f(1, "https://a.example")), cors_common(), more]);
        // istiod が送る形（100%・上流へ渡す）は指摘が無い
        let istio = cat(&[f(7, f(1, n(1, 100))), f(10, n(1, 1))]);
        let (c, refused, warned) = filter_cors(body(istio));
        assert_cors(&c);
        assert_eq!((refused, warned), (Vec::new(), Vec::new()));
        assert!(c.forward_unmatched_preflights && !c.allow_any_origin);
        // 合わない preflight を渡さない指定は読む（B-1195）
        let (c, ..) = filter_cors(body(cat(&[f(7, f(1, n(1, 100))), f(10, [])])));
        assert!(!c.forward_unmatched_preflights, "{c:?}");
        // 一部の要求にだけ効かせる指定は、効かせずに NACK の理由に載せる。0% は指定どおりなので載せない
        for (percent, told) in [(0, false), (1, true), (99, true), (100, false)] {
            let policy = body(f(7, f(1, n(1, percent))));
            let (_, notes) = crate::mesh::httpcore::collect_notes(|| filter_cors(policy));
            let why = notes.leaves_summary().unwrap_or_default();
            assert_eq!(
                why.contains("cors.filter_enabled"),
                told,
                "{percent}: {why}"
            );
            assert_eq!(notes.stopped_summary(), None);
        }
        let strict = cat(&[f(7, f(1, n(1, 50))), f(8, []), f(9, n(1, 1)), f(10, [])]);
        let (c, refused, warned) = filter_cors(body(strict));
        assert_inert_cors(&c);
        assert_eq!(refused, Vec::<String>::new());
        assert_eq!(
            warned,
            [
                "CorsFilterPolicy.allow_private_network_access (9)",
                "CorsFilterPolicy.shadow_enabled (8)"
            ]
        );
    }

    /// B-1174: `route.v3.CorsPolicy` は `allow_origin_string_match` = 11・`filter_enabled` = 9・
    /// `forward_not_matching_preflights` = 13
    #[test]
    fn b1174_route_cors_policy_uses_its_own_field_numbers() {
        let body = |more: Vec<u8>| cat(&[f(11, f(1, "https://a.example")), cors_common(), more]);
        let istio = cat(&[f(9, f(1, n(1, 100))), f(13, n(1, 1))]);
        let (c, refused, warned) = route_cors(body(istio));
        assert_cors(&c);
        assert_eq!((refused, warned), (Vec::new(), Vec::new()));
        assert!(c.forward_unmatched_preflights);
        let (c, ..) = route_cors(body(cat(&[f(9, f(1, n(1, 100))), f(13, [])])));
        assert!(!c.forward_unmatched_preflights, "{c:?}");
        // `filter_enabled` が在って割合が無ければ 0%
        let strict = cat(&[f(9, []), f(10, []), f(12, n(1, 1)), f(13, [])]);
        let (c, refused, warned) = route_cors(body(strict));
        assert_inert_cors(&c);
        assert_eq!(refused, Vec::<String>::new());
        assert_eq!(
            warned,
            [
                "CorsPolicy.allow_private_network_access (12)",
                "CorsPolicy.shadow_enabled (10)"
            ]
        );
    }

    /// B-1196: exact の `*` はどの origin も許す。ほかの照合の `*` は文字のまま
    #[test]
    fn b1196_exact_star_allows_any_origin() {
        // `StringMatcher`: exact = 1・prefix = 2
        let cors = |matcher: Vec<u8>| filter_cors(cat(&[f(1, matcher), f(6, n(1, 1))])).0;
        let c = cors(f(1, "*"));
        assert!(c.allow_any_origin, "{c:?}");
        for origin in [&b"https://a.example"[..], b"null", b"https://a\xff"] {
            assert!(c.allows(origin), "{origin:?}");
        }
        for matcher in [f(1, "*.example"), f(1, "https://*"), f(2, "*")] {
            let c = cors(matcher);
            assert!(!c.allow_any_origin, "{c:?}");
            assert!(!c.allows(b"https://a.example"), "{c:?}");
        }
        // route.v3 の型（origin は 11）も同じ
        assert!(route_cors(f(11, f(1, "*"))).0.allow_any_origin);
    }

    /// F-431: `envoy.config.cluster.v3.Filter` の `typed_config` は 2。istio の metadata exchange（`TypedStruct` で包む形も）の
    /// ほかは指摘する。waypoint の観測のフィルタは、断らずに警告
    #[test]
    fn f431_unknown_upstream_filter_is_refused_but_not_metadata_exchange() {
        let both = |filters: &[Vec<u8>]| {
            let mut bytes = f(1, "c");
            for x in filters {
                bytes.extend(f(40, x));
            }
            let (c, mut found) = wire::decode_lossy::<p::Cluster>(&bytes).unwrap();
            let (res, inner) = wire::collect(|| cluster(&c));
            found.absorb(inner);
            assert_eq!(kinds(&found.refused), Vec::<String>::new());
            (res.err().unwrap_or_default(), kinds(&found.warned))
        };
        let refused = |filters: &[Vec<u8>]| both(filters).0;
        let filter = |config: Vec<u8>| cat(&[f(1, "x"), f(2, config)]);
        let direct = |url: &str| filter(f(1, url));
        let wrapped = |url: &str| filter(cat(&[f(1, p::T_TYPED_STRUCT_UDPA), f(2, f(1, url))]));
        let rbac = "type.googleapis.com/envoy.extensions.filters.network.rbac.v3.RBAC";
        for mx in [
            direct(p::T_METADATA_EXCHANGE),
            wrapped(p::T_METADATA_EXCHANGE),
        ] {
            assert_eq!(refused(&[mx]), "");
        }
        for other in [direct(rbac), wrapped(rbac), f(1, "no-config")] {
            let mx = wrapped(p::T_METADATA_EXCHANGE);
            let e = refused(&[mx, other]);
            assert!(e.contains("unsupported upstream filter"), "{e}");
        }
        // istiod は `TypedStruct` で包んで送る。断らず、警告だけ
        for peer in [
            direct(p::T_PEER_METADATA_UPSTREAM),
            wrapped(p::T_PEER_METADATA_UPSTREAM),
        ] {
            let (refused, warned) = both(&[peer]);
            assert_eq!(refused, "");
            assert_eq!(warned, ["Cluster.filters (40)"]);
        }
    }

    /// B-1238: waypoint の `peer_metadata` のネットワークフィルタ（`TypedStruct` で包む形も）は、警告して読み飛ばし、
    /// 後ろの `tcp_proxy` は当たる。似た名前の型と、ほかのフィルタは今までどおり断る
    #[test]
    fn b1238_peer_metadata_network_filter_is_skipped_with_a_warning() {
        use prost::Message;
        let any = |url: &str, value: Vec<u8>| p::Any {
            type_url: url.into(),
            value,
        };
        let tcp = p::Filter {
            name: "envoy.filters.network.tcp_proxy".into(),
            typed_config: Some(any(
                p::T_TCP_PROXY,
                p::TcpProxy {
                    cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster("c".into())),
                    ..Default::default()
                }
                .encode_to_vec(),
            )),
        };
        let chain = |typed_config: p::Any| {
            let fc = p::FilterChain {
                filters: vec![
                    p::Filter {
                        name: "peer_metadata".into(),
                        typed_config: Some(typed_config),
                    },
                    tcp.clone(),
                ],
                ..Default::default()
            };
            wire::collect(|| filter_chain(&fc, &mut Registry::default(), Direction::Outbound, true))
        };
        let direct = |url: &str| any(url, Vec::new());
        let wrapped = |url: &str| any(p::T_TYPED_STRUCT_UDPA, f(1, url));
        for config in [
            direct(p::T_PEER_METADATA_NETWORK),
            wrapped(p::T_PEER_METADATA_NETWORK),
        ] {
            let (got, found) = chain(config);
            let got = got.expect("accepted");
            assert!(
                matches!(got.action, ChainAction::Tcp(_)),
                "{:?}",
                got.action
            );
            assert_eq!(kinds(&found.refused), Vec::<String>::new());
            assert_eq!(kinds(&found.warned), ["FilterChain.filters (3)"]);
        }
        for url in [
            format!("{}X", p::T_PEER_METADATA_NETWORK),
            p::T_PEER_METADATA_NETWORK.replace("peer_metadata", "peer_metadata_v2"),
        ] {
            let (got, _) = chain(direct(&url));
            let e = got.expect_err("rejected");
            assert!(e.contains("unsupported network filter"), "{e}");
        }
    }

    /// B-1187: `WeightedCluster.ClusterWeight.host_rewrite_literal` は 11。読み、読まない欄に数えない。空は指定なし
    #[test]
    fn b1187_weighted_cluster_host_rewrite_literal_is_read() {
        let weight = |bytes: Vec<u8>| {
            let (c, found) = wire::decode_lossy::<p::ClusterWeight>(&bytes).unwrap();
            assert_eq!(kinds(&found.refused), Vec::<String>::new());
            assert_eq!(kinds(&found.warned), Vec::<String>::new());
            c
        };
        let clusters = vec![
            weight(cat(&[f(1, "a"), f(11, "dest.example")])),
            weight(f(1, "b")),
        ];
        let ra = p::RouteAction {
            cluster_specifier: Some(p::route_action::ClusterSpecifier::WeightedClusters(
                p::WeightedCluster {
                    clusters,
                    total_weight: None,
                },
            )),
            ..Default::default()
        };
        let fa = forward(&ra, &mut Registry::default()).unwrap();
        let ClusterTarget::Weighted { clusters, .. } = &fa.target else {
            panic!("not weighted")
        };
        let hosts: Vec<Option<&[u8]>> =
            clusters.iter().map(|c| c.host_rewrite.as_deref()).collect();
        assert_eq!(hosts, [Some(&b"dest.example"[..]), None]);
    }

    /// B-1024: `regex_rewrite` は全体一致にしない（一致した所を全部置き換える）。置き換えの文字列の `\1` は番号の 1 桁だけで、
    /// `$` はただの文字（以前は `\1two` を `1two` という名前の参照と読み、その部分がパスから消えた）。最初の 4 つは
    /// route_components.proto の説明の例
    #[test]
    fn b1024_regex_rewrite_replaces_every_match() {
        for (re, sub, path, want) in [
            (
                "^/service/([^/]+)(/.*)$",
                r"\2/instance/\1",
                "/service/foo/v1/api",
                "/v1/api/instance/foo",
            ),
            ("one", "two", "/xxx/one/yyy/one/zzz", "/xxx/two/yyy/two/zzz"),
            (
                "^(.*?)one(.*)$",
                r"\1two\2",
                "/xxx/one/yyy/one/zzz",
                "/xxx/two/yyy/one/zzz",
            ),
            ("(?i)/xxx/", "/yyy/", "/aaa/XxX/bbb", "/aaa/yyy/bbb"),
            ("(o)ne", r"\10", "/one?x=one", "/o0?x=one"),
            ("one", "$1", "/one", "/$1"),
            ("one", r"[\0]\\", "/one", r"/[one]\"),
        ] {
            assert_eq!(
                regex_rewritten(re, sub, path).as_deref(),
                Ok(want),
                "{re} -> {sub}"
            );
        }
        // 読めない参照（無い番号・知らないエスケープ）と作れない正規表現のルートは使わない
        for (re, sub) in [("(o)ne", r"\2"), ("one", r"\x"), ("one", "\\"), ("(", "")] {
            assert!(regex_rewritten(re, sub, "/one").is_err(), "{re} -> {sub}");
        }
    }

    /// F-431: 復号できない HTTPFault・CORS の指定は拒否する（以前は「指定なし」になった）。型の違う `Any` は、今まで
    /// どおり使わない
    #[test]
    fn undecodable_fault_and_cors_are_refused() {
        use prost::Message;
        let any = |url: &str, value: &[u8]| p::Any {
            type_url: url.into(),
            value: value.to_vec(),
        };
        let per =
            |key: &str, a: p::Any| -> HashMap<String, p::Any> { [(key.to_string(), a)].into() };
        let fault = |a| per_filter_fault(&per("envoy.filters.http.fault", a));
        let cors = |a| per_filter_cors(&per("envoy.filters.http.cors", a), None);
        // 0x08 は、値の無い鍵（切れた列）
        let e = fault(any(p::T_FAULT, &[0x08])).expect_err("refused");
        assert!(e.contains("envoy.filters.http.fault"), "{e}");
        let e = cors(any(T_CORS, &[0x08])).expect_err("refused");
        assert!(e.contains("envoy.filters.http.cors"), "{e}");
        assert!(fault(any("type.googleapis.com/x.Y", &[0x08]))
            .unwrap()
            .is_none());
        // B-1232: CORS は「指定なし」にしない（仮想ホストの指定を引き継がせない）
        assert_inert_cors(
            &cors(any("type.googleapis.com/x.Y", &[0x08]))
                .unwrap()
                .unwrap(),
        );
        assert!(fault(any(p::T_FAULT, &[])).unwrap().is_some());
        assert!(cors(any(T_CORS, &[])).unwrap().is_some());

        // HCM の HTTP フィルタの fault も同じ
        let listener = |value: &[u8]| {
            let hcm = p::HttpConnectionManager {
                http_filters: vec![p::HttpFilter {
                    name: "envoy.filters.http.fault".into(),
                    typed_config: Some(any(p::T_FAULT, value)),
                    ..Default::default()
                }],
                route_specifier: Some(p::hcm::RouteSpecifier::Rds(p::Rds {
                    route_config_name: "80".into(),
                })),
                ..Default::default()
            };
            let fc = p::FilterChain {
                name: "http".into(),
                filters: vec![p::Filter {
                    name: "envoy.filters.network.http_connection_manager".into(),
                    typed_config: Some(any(p::T_HCM, &hcm.encode_to_vec())),
                }],
                ..Default::default()
            };
            let mut reg = Registry::default();
            filter_chain(&fc, &mut reg, Direction::Inbound, false).map(|_| ())
        };
        listener(&[]).unwrap();
        let e = listener(&[0x08]).unwrap_err();
        assert!(e.contains("envoy.filters.http.fault"), "{e}");
    }

    fn b1218_header(name: &str, value: &str) -> p::HeaderValueOption {
        p::HeaderValueOption {
            header: Some(p::HeaderValue {
                key: name.into(),
                value: value.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn b1218_action(rc: &mut p::RouteConfiguration) -> &mut p::RouteAction {
        let Some(p::route::Action::Route(ra)) = &mut rc.virtual_hosts[0].routes[0].action else {
            panic!("not a forwarding route")
        };
        ra
    }

    /// ルートの動作を `redirect` に替えて、欄を作る
    fn b1218_redirect(rc: &mut p::RouteConfiguration, rd: p::RedirectAction) {
        rc.virtual_hosts[0].routes[0].action = Some(p::route::Action::Redirect(rd));
    }

    fn b1218_weighted(rc: &mut p::RouteConfiguration) -> &mut p::ClusterWeight {
        let ra = b1218_action(rc);
        ra.cluster_specifier = Some(p::route_action::ClusterSpecifier::WeightedClusters(
            p::WeightedCluster {
                clusters: vec![p::ClusterWeight {
                    name: "c".into(),
                    ..Default::default()
                }],
                total_weight: None,
            },
        ));
        let Some(p::route_action::ClusterSpecifier::WeightedClusters(w)) =
            &mut ra.cluster_specifier
        else {
            unreachable!()
        };
        &mut w.clusters[0]
    }

    /// 1 つの仮想ホスト・1 つのルートの RouteConfiguration を `edit` で作り替えて変換する
    fn b1218_table(edit: impl FnOnce(&mut p::RouteConfiguration)) -> R<()> {
        let mut rc = p::RouteConfiguration {
            virtual_hosts: vec![p::VirtualHost {
                domains: vec!["*".into()],
                routes: vec![p::Route {
                    r#match: Some(p::RouteMatch {
                        path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                        ..Default::default()
                    }),
                    action: Some(p::route::Action::Route(p::RouteAction {
                        cluster_specifier: Some(p::route_action::ClusterSpecifier::Cluster(
                            "c".into(),
                        )),
                        ..Default::default()
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        edit(&mut rc);
        let (table, notes) =
            crate::mesh::httpcore::collect_notes(|| route_table(&rc, &mut Registry::default()));
        let table = table?;
        // 閉じたルートは、断った値を持たない直接の 500 になっていて、一致の条件は残る
        let Some(reason) = notes.closed_summary() else {
            return Ok(());
        };
        let r = &table.vhosts[0].routes[0];
        assert!(
            matches!(r.action, RouteAction::Direct { status: 500, .. }),
            "{reason}: {:?}",
            r.action
        );
        assert!(
            r.request_ops.is_empty() && r.response_ops.is_empty(),
            "{reason}"
        );
        assert!(table.vhosts[0].request_ops.is_empty(), "{reason}");
        assert!(table.vhosts[0].response_ops.is_empty(), "{reason}");
        assert!(matches!(r.path, PathMatch::Any), "{reason}");
        // 仮想ホストの CORS を引き継がず、どの origin も許さない自分の指定を持つ
        let cors = r
            .cors
            .as_ref()
            .unwrap_or_else(|| panic!("{reason}: the closed route inherits CORS"));
        assert!(!cors.allows(b"https://a.example"), "{reason}");
        Err(reason)
    }

    type B1218Set = fn(&mut p::RouteConfiguration, String);
    type B1218Add = fn(&mut p::RouteConfiguration, p::HeaderValueOption);

    /// 欄ごとに、`bad` の値の在るルートは欄の名前を含む理由で閉じ（ルート表の段の値は表を断る）、`good` の値は通す
    fn b1218_check(cases: &[(&str, B1218Set)], bad: &[&str], good: &[&str]) {
        for (field, set) in cases {
            for v in bad {
                let got = b1218_table(|rc| set(rc, v.to_string()));
                assert!(
                    matches!(&got, Err(e) if e.contains(field)),
                    "{field} {v:?}: {got:?}"
                );
            }
            for v in good {
                let got = b1218_table(|rc| set(rc, v.to_string()));
                assert!(got.is_ok(), "{field} {v:?}: {got:?}");
            }
        }
    }

    const B1218_CRLF: [&str; 3] = ["a\rb", "a\nx-injected: 1", "a\0b"];

    /// B-1218: ヘッダの値に書く欄（足し込み・CORS・リダイレクトの方式）は CR・LF・NUL を断る
    #[test]
    fn b1218_header_values_with_cr_lf_nul_are_refused() {
        let cases: &[(&str, B1218Set)] = &[
            ("request_headers_to_add", |rc, v| {
                rc.request_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("response_headers_to_add", |rc, v| {
                rc.response_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("request_headers_to_add", |rc, v| {
                rc.virtual_hosts[0].request_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("response_headers_to_add", |rc, v| {
                rc.virtual_hosts[0].response_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("request_headers_to_add", |rc, v| {
                rc.virtual_hosts[0].routes[0].request_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("response_headers_to_add", |rc, v| {
                rc.virtual_hosts[0].routes[0].response_headers_to_add =
                    vec![b1218_header("x-a", &v)]
            }),
            ("weighted_clusters.request_headers_to_add", |rc, v| {
                b1218_weighted(rc).request_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("weighted_clusters.response_headers_to_add", |rc, v| {
                b1218_weighted(rc).response_headers_to_add = vec![b1218_header("x-a", &v)]
            }),
            ("request_headers_to_add", |rc, v| {
                let mut h = b1218_header("x-a", "");
                h.header.as_mut().unwrap().raw_value = v.into_bytes();
                rc.request_headers_to_add = vec![h];
            }),
            ("cors.allow_methods", |rc, v| {
                rc.virtual_hosts[0].cors = Some(p::CorsPolicy {
                    allow_methods: v,
                    ..Default::default()
                })
            }),
            ("cors.allow_headers", |rc, v| {
                rc.virtual_hosts[0].cors = Some(p::CorsPolicy {
                    allow_headers: v,
                    ..Default::default()
                })
            }),
            ("cors.expose_headers", |rc, v| {
                b1218_action(rc).cors = Some(p::CorsPolicy {
                    expose_headers: v,
                    ..Default::default()
                })
            }),
            ("cors.max_age", |rc, v| {
                b1218_action(rc).cors = Some(p::CorsPolicy {
                    max_age: v,
                    ..Default::default()
                })
            }),
            ("cors.allow_headers", |rc, v| {
                use prost::Message as _;
                let c = p::CorsFilterPolicy {
                    allow_headers: v,
                    ..Default::default()
                };
                rc.virtual_hosts[0].routes[0]
                    .typed_per_filter_config
                    .insert(
                        "envoy.filters.http.cors".into(),
                        p::Any {
                            type_url: T_CORS.into(),
                            value: c.encode_to_vec(),
                        },
                    );
            }),
            ("redirect.scheme_redirect", |rc, v| {
                b1218_redirect(
                    rc,
                    p::RedirectAction {
                        scheme_redirect: v,
                        ..Default::default()
                    },
                )
            }),
        ];
        b1218_check(
            cases,
            &B1218_CRLF,
            &["", "GET, POST", "x-a, x-b", "a b\tc", "https"],
        );
    }

    /// B-1218: `Host`・`:authority`・`location` のホストに書く欄は、空白と制御文字も断る
    #[test]
    fn b1218_hosts_with_whitespace_or_cr_lf_nul_are_refused() {
        let cases: &[(&str, B1218Set)] = &[
            ("host_rewrite_literal", |rc, v| {
                b1218_action(rc).host_rewrite =
                    Some(p::route_action::HostRewrite::HostRewriteLiteral(v))
            }),
            ("weighted_clusters.host_rewrite_literal", |rc, v| {
                b1218_weighted(rc).host_rewrite_literal = v
            }),
            ("redirect.host_redirect", |rc, v| {
                b1218_redirect(
                    rc,
                    p::RedirectAction {
                        host_redirect: v,
                        ..Default::default()
                    },
                )
            }),
        ];
        let mut bad = B1218_CRLF.to_vec();
        bad.extend(["a b", "a\tb", "a\x7fb"]);
        b1218_check(
            cases,
            &bad,
            &["", "svc.ns.svc.cluster.local", "a.example:8080", "[::1]:80"],
        );
    }

    /// B-1218: 要求の行と `location` のパスに書く欄は、空白・制御文字・`#` も断る
    #[test]
    fn b1218_paths_with_whitespace_fragment_or_cr_lf_nul_are_refused() {
        let cases: &[(&str, B1218Set)] = &[
            ("prefix_rewrite", |rc, v| {
                b1218_action(rc).prefix_rewrite = v
            }),
            ("regex_rewrite.substitution", |rc, v| {
                b1218_action(rc).regex_rewrite = Some(p::RegexMatchAndSubstitute {
                    pattern: Some(regex("^/(.*)$")),
                    substitution: v,
                })
            }),
            ("redirect.path_redirect", |rc, v| {
                b1218_redirect(
                    rc,
                    p::RedirectAction {
                        path_redirect: v,
                        ..Default::default()
                    },
                )
            }),
            ("redirect.prefix_rewrite", |rc, v| {
                b1218_redirect(
                    rc,
                    p::RedirectAction {
                        prefix_rewrite: v,
                        ..Default::default()
                    },
                )
            }),
        ];
        let mut bad = B1218_CRLF.to_vec();
        bad.extend(["/a b", "/a\tb", "/a\x7fb", "/a#b"]);
        b1218_check(
            cases,
            &bad,
            &["", "/echo", "/a?b=1&c=%20", "/\u{e9}", r"/v2/\1"],
        );
    }

    /// B-1218: 足し込めないヘッダの名前。`:` で始まる名前・`Host`・名前の形でない物は、要求の側でも応答の側でもルートを閉じる
    #[test]
    fn b1218_header_additions_with_reserved_names_are_refused() {
        let sides: &[(&str, B1218Add)] = &[
            ("request_headers_to_add", |rc, h| {
                rc.virtual_hosts[0].routes[0].request_headers_to_add = vec![h]
            }),
            ("response_headers_to_add", |rc, h| {
                rc.virtual_hosts[0].routes[0].response_headers_to_add = vec![h]
            }),
        ];
        for (field, set) in sides {
            for name in [
                ":path",
                ":authority",
                "Host",
                "",
                "x a",
                "x-a\r\nx-injected",
                "x-a:",
            ] {
                let got = b1218_table(|rc| set(rc, b1218_header(name, "v")));
                assert!(
                    matches!(&got, Err(e) if e.contains(field) && e.contains("cannot be added")),
                    "{field} {name:?}: {got:?}"
                );
            }
            for name in ["x-a", "X-Env", "proxy-authorization", "cache-control"] {
                let got = b1218_table(|rc| set(rc, b1218_header(name, "v")));
                assert!(got.is_ok(), "{field} {name:?}: {got:?}");
            }
        }
    }

    /// 足し込みと削除の全部の段（ルート表・仮想ホスト・ルート・重みつき宛先）の欄を持つ RouteConfiguration
    fn b1218_all_levels(add: &[p::HeaderValueOption], remove: &[String]) -> p::RouteConfiguration {
        let weighted = p::ClusterWeight {
            name: "c".into(),
            request_headers_to_add: add.to_vec(),
            request_headers_to_remove: remove.to_vec(),
            response_headers_to_add: add.to_vec(),
            response_headers_to_remove: remove.to_vec(),
            ..Default::default()
        };
        let route = p::Route {
            name: "r".into(),
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                ..Default::default()
            }),
            action: Some(p::route::Action::Route(p::RouteAction {
                cluster_specifier: Some(p::route_action::ClusterSpecifier::WeightedClusters(
                    p::WeightedCluster {
                        clusters: vec![weighted],
                        total_weight: None,
                    },
                )),
                ..Default::default()
            })),
            request_headers_to_add: add.to_vec(),
            request_headers_to_remove: remove.to_vec(),
            response_headers_to_add: add.to_vec(),
            response_headers_to_remove: remove.to_vec(),
            ..Default::default()
        };
        p::RouteConfiguration {
            virtual_hosts: vec![p::VirtualHost {
                name: "vh".into(),
                domains: vec!["*".into()],
                routes: vec![route],
                request_headers_to_add: add.to_vec(),
                request_headers_to_remove: remove.to_vec(),
                response_headers_to_add: add.to_vec(),
                response_headers_to_remove: remove.to_vec(),
                ..Default::default()
            }],
            request_headers_to_add: add.to_vec(),
            request_headers_to_remove: remove.to_vec(),
            response_headers_to_add: add.to_vec(),
            response_headers_to_remove: remove.to_vec(),
            ..Default::default()
        }
    }

    /// 全部の段の足し込みと削除の操作（要求と応答の順）
    fn b1218_all_ops(t: &RouteTable) -> Vec<&HeaderOps> {
        let (vh, r) = (&t.vhosts[0], &t.vhosts[0].routes[0]);
        let mut ops = vec![
            &t.request_ops,
            &t.response_ops,
            &vh.request_ops,
            &vh.response_ops,
            &r.request_ops,
            &r.response_ops,
        ];
        let RouteAction::Forward(f) = &r.action else {
            panic!("closed: {:?}", r.action)
        };
        let ClusterTarget::Weighted { clusters, .. } = &f.target else {
            panic!("not weighted")
        };
        ops.extend([&clusters[0].request_ops, &clusters[0].response_ops]);
        ops
    }

    /// プロキシが自分で決めるヘッダへの足し込み・上書きは、どの段でもその操作だけを落として指摘し、ほかの操作は当てて、
    /// ルートを閉じない
    #[test]
    fn b1218_proxy_set_header_additions_are_dropped_alone() {
        for name in [
            "content-length",
            "Transfer-Encoding",
            "Connection",
            "keep-alive",
            "proxy-connection",
            "TE",
            "trailer",
            "upgrade",
        ] {
            let rc = b1218_all_levels(
                &[b1218_header(name, "close"), b1218_header("x-kept", "v")],
                &[],
            );
            let (t, notes) =
                crate::mesh::httpcore::collect_notes(|| route_table(&rc, &mut Registry::default()));
            let t = t.expect("accepted");
            assert_eq!(notes.closed_summary(), None, "{name}");
            for ops in b1218_all_ops(&t) {
                let added: Vec<_> = ops.add.iter().map(|a| a.name.clone()).collect();
                assert_eq!(added, [&b"x-kept"[..]], "{name}");
            }
            let said = notes.ignored_summary().expect("noted");
            assert!(
                said.contains(&format!("header \"{name}\" is set by the proxy"))
                    && said.contains("vhost vh: route r[0]: "),
                "{said}"
            );
        }
    }

    /// B-1242: 本文の切れ目を決めるヘッダの削除は、どの段でも当てず、ほかの削除は当てる
    #[test]
    fn b1242_removal_of_framing_headers_is_dropped_at_every_level() {
        let remove: Vec<String> = ["Content-Length", "transfer-encoding", "x-gone", "upgrade"]
            .map(String::from)
            .into();
        let rc = b1218_all_levels(&[], &remove);
        let (t, notes) =
            crate::mesh::httpcore::collect_notes(|| route_table(&rc, &mut Registry::default()));
        let t = t.expect("accepted");
        assert_eq!(notes.closed_summary(), None);
        for ops in b1218_all_ops(&t) {
            assert_eq!(ops.remove, [&b"x-gone"[..], b"upgrade"]);
        }
        let said = notes.ignored_summary().expect("noted");
        for want in [
            "request_headers_to_remove: removal of \"Content-Length\" is ignored",
            "response_headers_to_remove: removal of \"transfer-encoding\" is ignored",
            "vhost vh: route r[0]: ",
        ] {
            assert!(said.contains(want), "{want}: {said}");
        }
    }

    /// B-1243: ルートとクラスタの名前の制御文字・行の区切りは置き換える（テキストのアクセスログの行を増やさせない）
    #[test]
    fn b1243_control_characters_in_route_and_cluster_names_are_escaped() {
        let forged = p::Route {
            name: "a\n[2026] \"GET /forged\" 200\r\u{2028}\u{85}b".into(),
            r#match: Some(p::RouteMatch {
                path_specifier: Some(p::route_match::PathSpecifier::Prefix("/".into())),
                ..Default::default()
            }),
            action: Some(p::route::Action::NonForwardingAction(p::Empty {})),
            ..Default::default()
        };
        let name = route(&forged, &mut Registry::default()).unwrap().name;
        let cluster = cluster(&p::Cluster {
            name: "outbound|80|v1\nforged|svc".into(),
            r#type: 3,
            ..Default::default()
        })
        .unwrap()
        .name;
        let cfg = crate::mesh::accesslog::AccessLogCfg {
            path: "/dev/stdout".into(),
            format: crate::mesh::accesslog::Format::Text(crate::mesh::accesslog::parse_format(
                "%ROUTE_NAME% %UPSTREAM_CLUSTER%\n",
            )),
        };
        let none = |_: &str| None;
        let line = crate::mesh::accesslog::format_line(
            &cfg,
            &crate::mesh::accesslog::Record {
                start: std::time::UNIX_EPOCH,
                protocol: "HTTP/1.1",
                code: 200,
                flags: "-",
                details: "",
                bytes_received: 0,
                bytes_sent: 0,
                duration_ms: 0,
                req: &none,
                resp: &none,
                upstream_host: None,
                cluster: &cluster,
                downstream_local: None,
                downstream_remote: None,
                sni: None,
                route_name: &name,
            },
        );
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        assert!(line.ends_with('\n'), "{line:?}");
        assert!(!line.contains(['\r', '\u{2028}', '\u{85}']), "{line:?}");
        assert!(line.starts_with("a\\n[2026]"), "{line:?}");
        assert!(line.contains("v1\\nforged"), "{line:?}");
    }

    /// B-1277: CONNECT を張らない所（内部リスナーのほか・POST）の `TcpProxy.tunneling_config` は、受けずに失敗にする（呼ぶ側が
    /// 鎖を閉じる）。受けると、中身がトンネルを通らずに流れる
    #[test]
    fn b1277_tunneling_config_that_cannot_tunnel_is_refused() {
        use prost::Message as _;
        for (use_post, internal) in [(false, false), (true, false), (true, true), (false, true)] {
            let tp = p::TcpProxy {
                cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster("c".into())),
                tunneling_config: Some(p::tcp_proxy::TunnelingConfig {
                    hostname: "a.example:80".into(),
                    use_post,
                }),
                ..Default::default()
            };
            let fc = p::FilterChain {
                name: "c".into(),
                filters: vec![p::Filter {
                    name: "envoy.filters.network.tcp_proxy".into(),
                    typed_config: Some(p::Any {
                        type_url: p::T_TCP_PROXY.into(),
                        value: tp.encode_to_vec(),
                    }),
                }],
                ..Default::default()
            };
            let got = filter_chain(&fc, &mut Registry::default(), Direction::Outbound, internal);
            let case = format!("use_post {use_post}, internal {internal}");
            match got {
                Ok(_) => assert!(internal && !use_post, "{case}: accepted"),
                Err(e) => assert!(
                    (!internal || use_post) && e.contains("TcpProxy.tunneling_config"),
                    "{case}: {e}"
                ),
            }
        }
    }

    /// B-1218: リスナーの側の欄（HCM の `server_name`・トレースのコレクタ・HBONE の CONNECT の宛先）
    #[test]
    fn b1218_listener_strings_are_checked() {
        use prost::Message as _;
        let chain = |name: &str, type_url: &str, value: Vec<u8>| {
            let fc = p::FilterChain {
                name: "c".into(),
                filters: vec![p::Filter {
                    name: name.into(),
                    typed_config: Some(p::Any {
                        type_url: type_url.into(),
                        value,
                    }),
                }],
                ..Default::default()
            };
            // CONNECT を張るのは内部リスナーだけ
            let internal = type_url == p::T_TCP_PROXY;
            filter_chain(&fc, &mut Registry::default(), Direction::Outbound, internal).map(|_| ())
        };
        let hcm = |server_name: &str, zipkin: Option<crate::mesh::tracing::ZipkinConfig>| {
            use crate::mesh::tracing::{HcmTracingFull, TracingHttp, T_ZIPKIN};
            let hcm = p::HttpConnectionManager {
                server_name: server_name.into(),
                tracing: zipkin.map(|z| HcmTracingFull {
                    provider: Some(TracingHttp {
                        typed_config: Some(p::Any {
                            type_url: T_ZIPKIN.into(),
                            value: z.encode_to_vec(),
                        }),
                    }),
                    ..Default::default()
                }),
                route_specifier: Some(p::hcm::RouteSpecifier::Rds(p::Rds {
                    route_config_name: "80".into(),
                })),
                ..Default::default()
            };
            chain(
                "envoy.filters.network.http_connection_manager",
                p::T_HCM,
                hcm.encode_to_vec(),
            )
        };
        let zipkin = |endpoint: &str, hostname: &str| {
            Some(crate::mesh::tracing::ZipkinConfig {
                collector_cluster: "outbound|9411||zipkin.istio-system.svc.cluster.local".into(),
                collector_endpoint: endpoint.into(),
                collector_hostname: hostname.into(),
                ..Default::default()
            })
        };
        let tunnel = |hostname: &str| {
            let tp = p::TcpProxy {
                cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster("c".into())),
                tunneling_config: Some(p::tcp_proxy::TunnelingConfig {
                    hostname: hostname.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            chain(
                "envoy.filters.network.tcp_proxy",
                p::T_TCP_PROXY,
                tp.encode_to_vec(),
            )
        };
        let refused = |got: R<()>, field: &str| {
            assert!(
                matches!(&got, Err(e) if e.contains(field)),
                "{field}: {got:?}"
            );
        };
        for bad in B1218_CRLF {
            refused(hcm(bad, None), "server_name");
        }
        for bad in ["/a\r\nx: 1", "/a b", "http://c/a\nb"] {
            refused(hcm("", zipkin(bad, "c")), "tracing collector path");
        }
        for bad in ["c\r\nx: 1", "c d"] {
            refused(
                hcm("", zipkin("/api/v2/spans", bad)),
                "tracing collector host",
            );
        }
        refused(
            hcm("", zipkin("http://c\r\nd/api/v2/spans", "")),
            "tracing collector host",
        );
        for bad in ["a.example:80\r\nx: 1", "a b"] {
            refused(tunnel(bad), "tunneling_config.hostname");
        }
        hcm("istio-envoy", zipkin("/api/v2/spans", "")).unwrap();
        hcm("", zipkin("http://zipkin:9411/api/v2/spans", "")).unwrap();
        tunnel("%DOWNSTREAM_LOCAL_ADDRESS%").unwrap();
    }

    /// B-1232: CORS の値が `route.v3.FilterConfig` の `disabled: true` の包みや知らない型なら、効かせない指定にする
    /// （仮想ホストの指定を引き継がせない）。実際の要求で、許可のヘッダが付かず preflight が上流へ届く事を見る
    #[test]
    fn b1232_disabled_or_unknown_route_cors_does_not_inherit_the_virtual_host() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        use crate::mesh::testing::{self, values, Opts};
        let allowing = any_of(
            T_CORS,
            cat(&[f(1, f(1, "https://a.example")), cors_common()]),
        );
        let wrapped = |fields: Vec<u8>| any_of(T_ROUTE_FILTER_CONFIG, fields);
        let cases = [
            ("disabled", wrapped(n(3, 1))),
            (
                "disabled with a config",
                wrapped(cat(&[
                    f(1, cat(&[f(1, T_CORS), f(2, &allowing.value)])),
                    n(3, 1),
                ])),
            ),
            (
                "unknown type in the wrapper",
                wrapped(f(1, f(1, "type.googleapis.com/x.Y"))),
            ),
            ("empty wrapper", wrapped(Vec::new())),
            (
                "optional and unreadable",
                wrapped(cat(&[f(1, cat(&[f(1, T_CORS), f(2, [0x08u8])])), n(2, 1)])),
            ),
            (
                "unknown type",
                any_of("type.googleapis.com/x.Y", Vec::new()),
            ),
        ];
        let upstream = testing::upstream(
            2 * cases.len(),
            Some(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nup"),
        );
        for (case, route_value) in cases {
            let cors = |a: p::Any| HashMap::from([("envoy.filters.http.cors".to_string(), a)]);
            let route = per_filter_cors(&cors(route_value), None).expect(case);
            let vhost = per_filter_cors(&cors(allowing.clone()), None).unwrap();
            assert_cors(vhost.as_ref().unwrap());
            let mut m = testing::mesh(Opts {
                filters: vec![HttpFilterCfg::Cors],
                upstream: Some(upstream),
                ..Opts::default()
            });
            {
                let ctx = Arc::get_mut(&mut m.ctx).unwrap();
                let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
                let RouteRef::Inline(t) = &mut hcm.routes else {
                    unreachable!()
                };
                let vh = &mut Arc::get_mut(t).unwrap().vhosts[0];
                vh.cors = vhost;
                vh.routes[0].cors = route;
            }
            crate::runtime::block_on(async move {
                for req in [
                    &b"GET / HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\r\n"[..],
                    b"OPTIONS / HTTP/1.1\r\nhost: svc\r\norigin: https://a.example\r\n\
                      access-control-request-method: GET\r\n\r\n",
                ] {
                    let r = testing::h1_exchange(&m.ctx, &[req]).await.remove(0);
                    assert_eq!((r.status, &r.body[..]), (200, &b"up"[..]), "{case} {r:?}");
                    for name in [
                        "access-control-allow-origin",
                        "access-control-allow-credentials",
                        "access-control-allow-methods",
                    ] {
                        assert!(values(&r.headers, name).is_empty(), "{case} {name} {r:?}");
                    }
                }
            });
        }
    }

    fn any_of(type_url: &str, value: Vec<u8>) -> p::Any {
        p::Any {
            type_url: type_url.into(),
            value,
        }
    }

    /// B-1232: 包みの中の CorsPolicy は今の道で読む。任意の指定でなければ、読めない中身は断る。知らない型は警告する
    #[test]
    fn b1232_wrapped_cors_policy_is_read() {
        let read = |fields: Vec<u8>| {
            let m = HashMap::from([(
                "envoy.filters.http.cors".to_string(),
                any_of(T_ROUTE_FILTER_CONFIG, fields),
            )]);
            wire::collect(|| per_filter_cors(&m, None))
        };
        let body = cat(&[f(1, f(1, "https://a.example")), cors_common()]);
        let inner = f(1, cat(&[f(1, T_CORS), f(2, &body)]));
        let (got, found) = read(inner);
        assert_cors(&got.unwrap().unwrap());
        assert_eq!(kinds(&found.warned), Vec::<String>::new());
        assert_eq!(kinds(&found.refused), Vec::<String>::new());

        let unreadable = f(1, cat(&[f(1, T_CORS), f(2, [0x08u8])]));
        let e = read(unreadable.clone()).0.expect_err("refused");
        assert!(e.contains("envoy.filters.http.cors"), "{e}");
        assert_inert_cors(&read(cat(&[unreadable, n(2, 1)])).0.unwrap().unwrap());
    }

    fn b1253_any(url: &str, value: Vec<u8>) -> p::Any {
        p::Any {
            type_url: url.into(),
            value,
        }
    }

    fn b1253_filter(name: &str, url: &str, value: Vec<u8>) -> p::Filter {
        p::Filter {
            name: name.into(),
            typed_config: Some(b1253_any(url, value)),
        }
    }

    fn b1253_tcp(cluster: &str) -> p::Filter {
        use prost::Message as _;
        let tp = p::TcpProxy {
            cluster_specifier: Some(p::tcp_proxy::ClusterSpecifier::Cluster(cluster.into())),
            ..Default::default()
        };
        b1253_filter(
            "envoy.filters.network.tcp_proxy",
            p::T_TCP_PROXY,
            tp.encode_to_vec(),
        )
    }

    fn b1253_hcm(http_filters: Vec<p::HttpFilter>) -> p::Filter {
        use prost::Message as _;
        let hcm = p::HttpConnectionManager {
            stat_prefix: "b1253".into(),
            route_specifier: Some(p::hcm::RouteSpecifier::Rds(p::Rds {
                route_config_name: "b1253-mid-rds".into(),
            })),
            http_filters,
            ..Default::default()
        };
        b1253_filter(
            "envoy.filters.network.http_connection_manager",
            p::T_HCM,
            hcm.encode_to_vec(),
        )
    }

    fn b1253_tls(secret: &str) -> p::TransportSocket {
        use prost::Message as _;
        let tls = p::DownstreamTlsContext {
            common_tls_context: Some(p::CommonTlsContext {
                tls_certificate_sds_secret_configs: vec![p::SdsSecretConfig {
                    name: secret.into(),
                    sds_config: None,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        p::TransportSocket {
            name: "envoy.transport_sockets.tls".into(),
            typed_config: Some(b1253_any(p::T_DOWNSTREAM_TLS, tls.encode_to_vec())),
        }
    }

    fn b1253_chain(name: &str, port: u32, filters: Vec<p::Filter>) -> p::FilterChain {
        p::FilterChain {
            name: name.into(),
            filter_chain_match: Some(p::FilterChainMatch {
                destination_port: Some(p::UInt32Value { value: port }),
                ..Default::default()
            }),
            filters,
            ..Default::default()
        }
    }

    fn b1253_listener(chains: Vec<p::FilterChain>) -> p::Listener {
        p::Listener {
            name: "b1253-l".into(),
            address: Some(p::Address {
                address: Some(p::address::Address::SocketAddress(p::SocketAddress {
                    address: "0.0.0.0".into(),
                    port_value: 41253,
                })),
            }),
            bind_to_port: Some(p::BoolValue { value: false }),
            filter_chains: chains,
            ..Default::default()
        }
    }

    /// 受け口の変換と、閉じた鎖の理由
    fn b1253_translate(l: &p::Listener, reg: &mut Registry) -> (R<MeshListener>, Option<String>) {
        let (res, notes) = crate::mesh::httpcore::collect_notes(|| listener(l, reg));
        (res, notes.closed_summary())
    }

    fn b1253_unknown() -> p::Filter {
        p::Filter {
            name: "envoy.filters.network.b1253_unknown".into(),
            typed_config: None,
        }
    }

    /// B-1253: 読めないフィルタの鎖だけを、一致の条件をそのままにして閉じる。閉じた鎖の SDS・RDS・ECDS・クラスタは
    /// 残さず、前から在るスロットは外さない
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_unreadable_chain_is_closed_alone() {
        use crate::mesh::envoy::sds;
        let ecds = p::HttpFilter {
            name: "b1253-mid-ecds".into(),
            config_discovery: Some(Default::default()),
            ..Default::default()
        };
        let mut mid = b1253_chain(
            "mid",
            2,
            vec![
                b1253_hcm(vec![ecds]),
                b1253_tcp("b1253-mid"),
                b1253_tcp("b1253-shared"),
                b1253_unknown(),
            ],
        );
        mid.transport_socket = Some(b1253_tls("kubernetes://b1253-mid"));
        let mut first = b1253_chain("first", 1, vec![b1253_tcp("b1253-a")]);
        first.transport_socket = Some(b1253_tls("kubernetes://b1253-first"));
        let last = b1253_chain("last", 3, vec![b1253_tcp("b1253-c")]);
        let mut reg = Registry::default();
        reg.cluster_slot("b1253-shared");
        let ((res, closed), refs) = sds::collect_refs(|| {
            b1253_translate(&b1253_listener(vec![first, mid, last]), &mut reg)
        });
        let ml = res.expect("the listener is applied");
        assert_eq!(ml.chains.len(), 3);
        let mid = &ml.chains[1];
        assert_eq!(mid.name, "mid");
        assert_eq!(mid.m.dst_port, Some(2));
        assert!(matches!(mid.action, ChainAction::Close), "{:?}", mid.action);
        assert!(mid.tls.is_none());
        for i in [0, 2] {
            assert!(matches!(ml.chains[i].action, ChainAction::Tcp(_)), "{i}");
        }
        assert!(ml.chains[0].tls.is_some());
        let closed = closed.expect("reported");
        assert!(
            closed.contains("filter chain #1 \"mid\" (port=2): unsupported network filter"),
            "{closed}"
        );
        assert!(!closed.contains("\"first\""), "{closed}");
        let mut clusters: Vec<&str> = reg.clusters.keys().map(String::as_str).collect();
        clusters.sort_unstable();
        assert_eq!(clusters, ["b1253-a", "b1253-c", "b1253-shared"]);
        assert!(reg.routes.is_empty(), "{:?}", reg.routes.keys());
        assert!(reg.ecds.is_empty(), "{:?}", reg.ecds.keys());
        let refs: Vec<&str> = refs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(refs, ["kubernetes://b1253-first"]);
        let wanted = sds::wanted_ads();
        assert!(wanted.contains("kubernetes://b1253-first"), "{wanted:?}");
        assert!(!wanted.contains("kubernetes://b1253-mid"), "{wanted:?}");
    }

    /// B-1253: 同じ受け口の、先に成功した鎖が足したスロットと秘密は、後の失敗した鎖が同じ名前を使っても残る
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1253_failed_chain_keeps_what_an_earlier_chain_added() {
        use crate::mesh::envoy::sds;
        let ecds = p::HttpFilter {
            name: "b1253-keep-ecds".into(),
            config_discovery: Some(Default::default()),
            ..Default::default()
        };
        let filters = vec![b1253_hcm(vec![ecds]), b1253_tcp("b1253-keep")];
        let mut first = b1253_chain("first", 1, filters.clone());
        first.transport_socket = Some(b1253_tls("kubernetes://b1253-keep"));
        let mut failed = first.clone();
        failed.name = "failed".into();
        failed.filters.push(b1253_unknown());
        let mut reg = Registry::default();
        let ((res, closed), refs) =
            sds::collect_refs(|| b1253_translate(&b1253_listener(vec![first, failed]), &mut reg));
        let ml = res.expect("applied");
        assert!(matches!(ml.chains[1].action, ChainAction::Close));
        assert!(closed.expect("reported").contains("\"failed\""));
        assert!(
            reg.clusters.contains_key("b1253-keep"),
            "{:?}",
            reg.clusters.keys()
        );
        assert!(
            reg.routes.contains_key("b1253-mid-rds"),
            "{:?}",
            reg.routes.keys()
        );
        assert!(
            reg.ecds.contains_key("b1253-keep-ecds"),
            "{:?}",
            reg.ecds.keys()
        );
        let refs: Vec<&str> = refs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(refs, ["kubernetes://b1253-keep"]);
        assert!(sds::wanted_ads().contains("kubernetes://b1253-keep"));
    }

    /// B-1253: 理由の文は鎖の位置と一致の条件で鎖を分ける。名前が空で理由が同じ鎖が 1 本から 2 本に増えると文が変わる
    #[test]
    fn b1253_closed_reason_tells_the_chains_apart() {
        let bad = |sni: &str| {
            let mut c = b1253_chain("", 443, vec![b1253_unknown()]);
            let m = c.filter_chain_match.as_mut().unwrap();
            m.transport_protocol = "tls".into();
            m.server_names = vec![sni.into()];
            c
        };
        let good = b1253_chain("", 80, vec![b1253_tcp("b1253-reason")]);
        let closed = |chains: Vec<p::FilterChain>| {
            let l = b1253_listener(chains);
            b1253_translate(&l, &mut Registry::default())
                .1
                .expect("reported")
        };
        let one = closed(vec![good.clone(), bad("*.a.com")]);
        let two = closed(vec![good, bad("*.a.com"), bad("*.b.com")]);
        assert_ne!(one, two);
        assert!(
            one.starts_with(
                "filter chain #1 \"\" (port=443 transport=tls sni=*.a.com): unsupported"
            ),
            "{one}"
        );
        assert!(
            two.contains("filter chain #2 \"\" (port=443 transport=tls sni=*.b.com): "),
            "{two}"
        );
    }

    /// B-1253: 既定の鎖と、長い SNI の並び・制御文字を含む SNI でも、理由の文は 1 行で短い
    #[test]
    fn b1253_closed_reason_is_bounded() {
        let mut long = b1253_chain("", 443, vec![b1253_unknown()]);
        let m = long.filter_chain_match.as_mut().unwrap();
        m.server_names = (0..100)
            .map(|i| format!("{i}\nforged.{}", "a".repeat(200)))
            .collect();
        m.prefix_ranges = (1..=3)
            .map(|i| p::CidrRange {
                address_prefix: format!("2001:db8:1111:2222:3333:4444:5555:{i}"),
                prefix_len: None,
            })
            .collect();
        let mut l = b1253_listener(vec![long]);
        l.default_filter_chain = Some(p::FilterChain {
            filters: vec![b1253_unknown()],
            ..Default::default()
        });
        let closed = b1253_translate(&l, &mut Registry::default())
            .1
            .expect("reported");
        assert!(!closed.contains('\n'), "{closed:?}");
        let (first, default) = closed.split_once("; default filter chain ").expect("both");
        assert!(default.starts_with("\"\": unsupported"), "{default}");
        let matched = first
            .split_once(" (")
            .and_then(|(_, rest)| rest.split_once("): "))
            .expect("match")
            .0;
        assert!(matched.len() <= 160 + 3, "{}: {matched}", matched.len());
        assert!(
            matched.starts_with("port=443 dst=2001:db8:")
                && matched.contains(" +1 more sni=0\\nforged."),
            "{matched}"
        );
    }

    /// B-1253: 読み飛ばしの警告の行に、外から変えられる名前を入れない（名前だけを替えながら作り直されても、覚える枠を
    /// 使い切らない）
    #[test]
    fn b1253_skip_warnings_do_not_carry_names() {
        wire::take_told();
        for name in ["b1253-one", "b1253-two"] {
            let mongo = b1253_filter(
                "envoy.filters.network.mongo_proxy",
                p::T_MONGO_PROXY,
                Vec::new(),
            );
            let grpc_web = p::HttpFilter {
                name: "envoy.filters.http.grpc_web".into(),
                typed_config: Some(b1253_any(p::T_GRPC_WEB, Vec::new())),
                ..Default::default()
            };
            let hcm = p::HttpConnectionManager {
                stat_prefix: name.into(),
                route_specifier: Some(p::hcm::RouteSpecifier::Rds(p::Rds {
                    route_config_name: "b1253-skip-rds".into(),
                })),
                http_filters: vec![grpc_web],
                ..Default::default()
            };
            let hcm = {
                use prost::Message as _;
                b1253_filter(
                    "envoy.filters.network.http_connection_manager",
                    p::T_HCM,
                    hcm.encode_to_vec(),
                )
            };
            let l = b1253_listener(vec![b1253_chain(name, 80, vec![mongo, hcm])]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            assert!(res.is_ok() && closed.is_none(), "{closed:?}");
        }
        let told: Vec<String> = wire::take_told()
            .into_iter()
            .filter(|l| l.contains("ignoring filter"))
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(!told.iter().any(|l| l.contains("b1253-")), "{told:?}");
    }

    /// B-1253: 一致の条件を読めない鎖は、どの接続を閉じればよいか分からないので、受け口ごと断る
    #[test]
    fn b1253_unreadable_chain_match_refuses_the_listener() {
        let mut bad = b1253_chain("bad", 2, vec![b1253_tcp("b1253-x")]);
        bad.filter_chain_match = Some(p::FilterChainMatch {
            transport_protocol: "quic".into(),
            ..Default::default()
        });
        let good = b1253_chain("good", 1, vec![b1253_tcp("b1253-y")]);
        let l = b1253_listener(vec![good.clone(), bad.clone()]);
        let e = b1253_translate(&l, &mut Registry::default()).0.unwrap_err();
        assert!(e.contains("unsupported transport_protocol"), "{e}");
        let mut l = b1253_listener(vec![good]);
        l.default_filter_chain = Some(bad);
        assert!(b1253_translate(&l, &mut Registry::default()).0.is_err());
    }

    /// B-1253: 読めない `default_filter_chain` は、閉じる既定の鎖になる
    #[test]
    fn b1253_unreadable_default_chain_is_closed() {
        let mut l = b1253_listener(vec![b1253_chain("good", 1, vec![b1253_tcp("b1253-y")])]);
        l.default_filter_chain = Some(p::FilterChain {
            name: "fallback".into(),
            filters: vec![b1253_unknown()],
            ..Default::default()
        });
        let (res, closed) = b1253_translate(&l, &mut Registry::default());
        let ml = res.expect("applied");
        let default = ml.default_chain.expect("kept");
        assert!(matches!(default.action, ChainAction::Close));
        assert!(matches!(ml.chains[0].action, ChainAction::Tcp(_)));
        let closed = closed.expect("reported");
        assert!(
            closed.contains("default filter chain \"fallback\""),
            "{closed}"
        );
    }

    /// B-1253: TLS の設定を読めない鎖は、その鎖だけを閉じる（平文で受けない）
    #[test]
    fn b1253_unreadable_tls_closes_only_that_chain() {
        let mut bad = b1253_chain("bad", 2, vec![b1253_tcp("b1253-x")]);
        bad.transport_socket = Some(p::TransportSocket {
            name: "envoy.transport_sockets.tls".into(),
            typed_config: Some(b1253_any(p::T_DOWNSTREAM_TLS, vec![0x08])),
        });
        let l = b1253_listener(vec![
            b1253_chain("good", 1, vec![b1253_tcp("b1253-y")]),
            bad,
        ]);
        let (res, closed) = b1253_translate(&l, &mut Registry::default());
        let ml = res.expect("applied");
        assert!(matches!(ml.chains[0].action, ChainAction::Tcp(_)));
        assert!(matches!(ml.chains[1].action, ChainAction::Close));
        assert!(ml.chains[1].tls.is_none());
        let closed = closed.expect("reported");
        assert!(closed.contains("invalid DownstreamTlsContext"), "{closed}");
    }

    /// B-1254: `mongo_proxy` は、働きを変える欄が無ければ警告して読み飛ばし、後ろの `tcp_proxy` が当たる。在る・
    /// 復号できない時は鎖を閉じる
    #[test]
    fn b1254_mongo_proxy_is_skipped_unless_it_changes_behaviour() {
        use prost::Message as _;
        let mongo = |typed_config: Option<p::Any>| {
            let filter = p::Filter {
                name: "envoy.filters.network.mongo_proxy".into(),
                typed_config,
            };
            let l = b1253_listener(vec![b1253_chain(
                "b1254-mongo",
                27017,
                vec![filter, b1253_tcp("b1254-mongo")],
            )]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            let ml = res.expect("applied");
            let tcp = matches!(ml.chains[0].action, ChainAction::Tcp(_));
            assert_eq!(tcp, closed.is_none(), "{closed:?}");
            assert_eq!(!tcp, matches!(ml.chains[0].action, ChainAction::Close));
            tcp
        };
        let config = |m: p::MongoProxy| Some(b1253_any(p::T_MONGO_PROXY, m.encode_to_vec()));
        let plain = p::MongoProxy {
            delay: None,
            emit_dynamic_metadata: false,
        };
        // istiod が書くのは `stat_prefix`（1）だけ
        wire::take_told();
        assert!(mongo(Some(b1253_any(
            p::T_MONGO_PROXY,
            f(1, "outbound|27017")
        ))));
        let told = wire::take_told();
        assert!(
            told.iter()
                .any(|l| l.contains("ignoring filter envoy.filters.network.mongo_proxy")),
            "{told:?}"
        );
        assert!(mongo(config(plain.clone())));
        assert!(!mongo(config(p::MongoProxy {
            delay: Some(Default::default()),
            ..plain.clone()
        })));
        assert!(!mongo(config(p::MongoProxy {
            emit_dynamic_metadata: true,
            ..plain.clone()
        })));
        // 知らない欄・壊れた列・別の型・設定なし
        assert!(!mongo(Some(b1253_any(p::T_MONGO_PROXY, f(9, "x")))));
        assert!(!mongo(Some(b1253_any(p::T_MONGO_PROXY, vec![0x08]))));
        assert!(!mongo(Some(b1253_any(
            p::T_TYPED_STRUCT_UDPA,
            f(1, p::T_MONGO_PROXY)
        ))));
        assert!(!mongo(None));
    }

    /// B-1254: `grpc_web` と `dynamic_forward_proxy` の HTTP フィルタは、型 URL の全体で読み飛ばす。名前だけが
    /// 同じ別の型は断る
    #[test]
    fn b1254_grpc_web_and_dfp_http_filters_are_skipped() {
        let hcm = |name: &str, url: &str| {
            let l = b1253_listener(vec![b1253_chain(
                "b1254-http",
                80,
                vec![b1253_hcm(vec![p::HttpFilter {
                    name: name.into(),
                    typed_config: Some(b1253_any(url, Vec::new())),
                    ..Default::default()
                }])],
            )]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            let ml = res.expect("applied");
            match &ml.chains[0].action {
                ChainAction::Http(h) => {
                    assert!(h.filters.is_empty());
                    assert!(closed.is_none(), "{closed:?}");
                    true
                }
                ChainAction::Close => false,
                other => panic!("{other:?}"),
            }
        };
        wire::take_told();
        assert!(hcm("envoy.filters.http.grpc_web", p::T_GRPC_WEB));
        assert!(hcm(
            "envoy.filters.http.dynamic_forward_proxy",
            p::T_DFP_HTTP
        ));
        let told = wire::take_told();
        for filter in ["grpc_web", "dynamic_forward_proxy"] {
            let want = format!("ignoring filter envoy.filters.http.{filter} ");
            assert!(told.iter().any(|l| l.contains(&want)), "{told:?}");
        }
        let other = "type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthz";
        assert!(!hcm("envoy.filters.http.grpc_web", other));
        assert!(!hcm("envoy.filters.http.dynamic_forward_proxy", other));
    }

    /// B-1289: HCM の HTTP フィルタは、読み飛ばす名前・読む名前に別の型（認可）を付けた物を認可として当て、知らない型は鎖を
    /// 閉じる。型がその名前の物か、型の無い物は、今までどおり名前で読む
    #[test]
    fn b1289_http_filter_names_do_not_hide_another_type() {
        const URL: &str = "type.googleapis.com/envoy.extensions.filters.http.";
        const RBAC: &str = "type.googleapis.com/envoy.extensions.filters.http.rbac.v3.RBAC";
        let chain = |name: &str, url: Option<&str>| {
            let l = b1253_listener(vec![b1253_chain(
                "b1289-http",
                80,
                vec![b1253_hcm(vec![p::HttpFilter {
                    name: name.into(),
                    typed_config: url.map(|u| b1253_any(u, Vec::new())),
                    ..Default::default()
                }])],
            )]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            let ml = res.expect("applied");
            match &ml.chains[0].action {
                ChainAction::Http(h) => Ok((h.clone(), closed)),
                ChainAction::Close => Err(closed.expect("reported")),
                other => panic!("{other:?}"),
            }
        };
        // (名前, その名前の型, その名前として読んだ時の (フィルタの数, peer_metadata, istio_alpn))
        let names = [
            (
                "envoy.filters.http.router",
                T_ROUTER.to_string(),
                (0, false, false),
            ),
            (
                "istio.metadata_exchange",
                "type.googleapis.com/io.istio.http.peer_metadata.Config".to_string(),
                (0, true, false),
            ),
            (
                "istio.alpn",
                "type.googleapis.com/istio.envoy.config.filter.http.alpn.v2alpha1.FilterConfig"
                    .to_string(),
                (0, false, true),
            ),
            (
                "istio.stats",
                "type.googleapis.com/stats.PluginConfig".to_string(),
                (0, false, false),
            ),
            (
                "envoy.filters.http.grpc_stats",
                format!("{URL}grpc_stats.v3.FilterConfig"),
                (0, false, false),
            ),
            (
                "envoy.filters.http.cors",
                T_HCM_CORS.to_string(),
                (1, false, false),
            ),
            (
                "envoy.filters.http.fault",
                p::T_FAULT.to_string(),
                (1, false, false),
            ),
        ];
        let unknown = format!("{URL}ext_authz.v3.ExtAuthz");
        let mut wrong = Vec::new();
        for (name, own, want) in names {
            for url in [Some(own.as_str()), None] {
                match chain(name, url) {
                    Ok((h, closed)) => {
                        let got = (h.filters.len(), h.peer_metadata, h.istio_alpn);
                        if got != want || closed.is_some() {
                            wrong.push(format!("{name} {url:?}: {got:?} {closed:?}"));
                        }
                    }
                    Err(why) => wrong.push(format!("{name} {url:?}: closed: {why}")),
                }
            }
            match chain(name, Some(RBAC)) {
                Ok((h, _)) => {
                    let rbac = matches!(h.filters[..], [HttpFilterCfg::Rbac(_)]);
                    if !rbac || h.peer_metadata || h.istio_alpn {
                        wrong.push(format!("{name} as RBAC: {:?}", h.filters.len()));
                    }
                }
                Err(why) => wrong.push(format!("{name} as RBAC: closed: {why}")),
            }
            match chain(name, Some(&unknown)) {
                Ok(_) => wrong.push(format!("{name} with an unknown type: open")),
                Err(why) if why.contains("unsupported HTTP filter") => {}
                Err(why) => wrong.push(format!("{name} with an unknown type: {why}")),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// 型 URL に語を足した別の型（後ろ・前）
    fn b1294_variants(url: &str) -> [String; 2] {
        const PREFIX: &str = "type.googleapis.com/";
        [
            format!("{url}X"),
            url.replacen(PREFIX, "type.googleapis.com/x.", 1),
        ]
    }

    fn b1294_wrapped(url: &str) -> p::Any {
        b1253_any(p::T_TYPED_STRUCT_UDPA, f(1, url))
    }

    /// B-1294: 読み飛ばす名前のネットワークフィルタは、型が無いか、その名前の型の時だけ読み飛ばす。別の型は型で読み（認可は
    /// 当てる）、型 URL に語を足した物は知らない型にする
    #[test]
    fn b1294_network_filters_are_matched_by_the_whole_type() {
        // Ok は (TCP の認可の数, 統計)、Err は鎖を閉じた理由
        let read = |name: &str, typed_config: Option<p::Any>| {
            let filter = p::Filter {
                name: name.into(),
                typed_config,
            };
            let l = b1253_listener(vec![b1253_chain("b1294", 80, vec![filter, b1253_tcp("c")])]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            let ml = res.expect("applied");
            match &ml.chains[0].action {
                ChainAction::Tcp(t) => Ok((t.rbac.len(), ml.chains[0].stats)),
                ChainAction::Close => Err(closed.expect("reported")),
                other => panic!("{other:?}"),
            }
        };
        let unsupported = |got: &Result<(usize, bool), String>| matches!(got, Err(why) if why.contains("unsupported network filter"));
        // (名前, その型, 型が無い時に読み飛ばすか, 統計を数えるか)
        let cases = [
            (
                "istio.metadata_exchange",
                p::T_METADATA_EXCHANGE,
                true,
                false,
            ),
            ("istio.stats", T_STATS, true, true),
            (
                "envoy.filters.network.connection_limit",
                T_CONNECTION_LIMIT,
                true,
                false,
            ),
            ("connect_authority", T_NET_SET_FILTER_STATE, false, false),
        ];
        let mut wrong = Vec::new();
        for (name, own, untyped_skips, stats) in cases {
            for config in [b1253_any(own, Vec::new()), b1294_wrapped(own)] {
                let got = read(name, Some(config));
                if got != Ok((0, stats)) {
                    wrong.push(format!("{name} with its type: {got:?}"));
                }
            }
            let got = read(name, None);
            let skipped = got == Ok((0, stats));
            if (untyped_skips && !skipped) || (!untyped_skips && !unsupported(&got)) {
                wrong.push(format!("{name} without a config: {got:?}"));
            }
            let got = read(name, Some(b1253_any(T_NET_RBAC, Vec::new())));
            if got != Ok((1, false)) {
                wrong.push(format!("{name} as RBAC: {got:?}"));
            }
            let unknown =
                "type.googleapis.com/envoy.extensions.filters.network.ratelimit.v3.RateLimit";
            let [after, before] = b1294_variants(own);
            for url in [unknown.to_string(), after, before] {
                for config in [b1253_any(&url, Vec::new()), b1294_wrapped(&url)] {
                    let got = read(name, Some(config));
                    if !unsupported(&got) {
                        wrong.push(format!("{name} as {url}: {got:?}"));
                    }
                }
            }
        }
        for url in b1294_variants(T_NET_RBAC) {
            let got = read("x", Some(b1253_any(&url, Vec::new())));
            if !unsupported(&got) {
                wrong.push(format!("x as {url}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// B-1294: HTTP フィルタと ECDS のフィルタの型も、URL の全体で比べる
    #[test]
    fn b1294_http_filter_types_are_matched_whole() {
        let read = |typed_config: p::Any| {
            let l = b1253_listener(vec![b1253_chain(
                "b1294-http",
                80,
                vec![b1253_hcm(vec![p::HttpFilter {
                    name: "x".into(),
                    typed_config: Some(typed_config),
                    ..Default::default()
                }])],
            )]);
            let (res, closed) = b1253_translate(&l, &mut Registry::default());
            match &res.expect("applied").chains[0].action {
                ChainAction::Http(_) => Ok(()),
                ChainAction::Close => Err(closed.expect("reported")),
                other => panic!("{other:?}"),
            }
        };
        let mut wrong = Vec::new();
        let [peer, exchange] = PEER_EXCHANGE_TYPES;
        for own in [
            peer,
            exchange,
            T_ALPN,
            T_STATS,
            T_GRPC_STATS,
            T_HTTP_SET_FILTER_STATE,
            T_HTTP_RBAC,
        ] {
            let got = read(b1253_any(own, Vec::new()));
            if got.is_err() {
                wrong.push(format!("{own}: {got:?}"));
            }
            // 認可は、包まれた形を読めない（閉じる）
            let got = read(b1294_wrapped(own));
            if got.is_ok() == (own == T_HTTP_RBAC) {
                wrong.push(format!("{own} in a TypedStruct: {got:?}"));
            }
            for url in b1294_variants(own) {
                for config in [b1253_any(&url, Vec::new()), b1294_wrapped(&url)] {
                    let got = read(config);
                    if !matches!(&got, Err(why) if why.contains("unsupported HTTP filter")) {
                        wrong.push(format!("{url}: {got:?}"));
                    }
                }
            }
        }
        for own in [peer, exchange, T_STATS, T_GRPC_STATS, T_HTTP_RBAC] {
            if let Err(why) = ecds_filter("e", &b1253_any(own, Vec::new())) {
                wrong.push(format!("ECDS {own}: {why}"));
            }
            for url in b1294_variants(own) {
                let got = ecds_filter("e", &b1253_any(&url, Vec::new())).map(|_| ());
                if !matches!(&got, Err(why) if why.contains("unsupported ECDS filter")) {
                    wrong.push(format!("ECDS {url}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// B-1294: transport socket・受け口のフィルタ・`filter_chain_matcher` の入力の型も、URL の全体で比べる
    #[test]
    fn b1294_other_extension_types_are_matched_whole() {
        let socket = |url: &str| p::TransportSocket {
            name: "envoy.transport_sockets.tls".into(),
            typed_config: Some(b1253_any(url, Vec::new())),
        };
        let downstream = |url: &str| {
            let fc = p::FilterChain {
                transport_socket: Some(socket(url)),
                ..Default::default()
            };
            filter_chain(&fc, &mut Registry::default(), Direction::Inbound, false).map(|_| ())
        };
        assert!(matches!(
            transport_socket_upstream(&socket(T_RAW_BUFFER), false),
            Ok(None)
        ));
        assert_eq!(downstream(T_RAW_BUFFER), Ok(()));
        for url in b1294_variants(T_RAW_BUFFER) {
            let e = transport_socket_upstream(&socket(&url), false)
                .map(|_| ())
                .expect_err(&url);
            assert!(e.contains("unsupported upstream transport socket"), "{e}");
            let e = downstream(&url).expect_err(&url);
            assert!(e.contains("unsupported transport socket"), "{e}");
        }

        // (tls_inspector, http_inspector)
        let sniff = |name: &str, url: Option<&str>| {
            let mut l = b1253_listener(vec![b1253_chain("s", 80, vec![b1253_tcp("c")])]);
            l.listener_filters = vec![p::ListenerFilter {
                name: name.into(),
                typed_config: url.map(|u| b1253_any(u, Vec::new())),
            }];
            let ml = listener(&l, &mut Registry::default()).expect("applied");
            (ml.tls_inspector, ml.http_inspector)
        };
        assert_eq!(sniff("x", Some(T_TLS_INSPECTOR)), (true, false));
        assert_eq!(sniff("x", Some(T_HTTP_INSPECTOR)), (false, true));
        for url in b1294_variants(T_TLS_INSPECTOR)
            .iter()
            .chain(&b1294_variants(T_HTTP_INSPECTOR))
        {
            assert_eq!(sniff("x", Some(url)), (false, false), "{url}");
        }
        // 名前は足すだけで、型の示す物を隠さない
        let name = "envoy.filters.listener.original_dst";
        assert_eq!(sniff(name, Some(T_TLS_INSPECTOR)), (true, false));
        let name = "envoy.filters.listener.tls_inspector";
        assert_eq!(sniff(name, Some(T_HTTP_INSPECTOR)), (true, true));
        assert_eq!(sniff(name, None), (true, false));

        let input = |url: &str| {
            let m = p::XdsMatcher {
                matcher_type: Some(p::xds_matcher::MatcherType::MatcherTree(
                    p::XdsMatcherTree {
                        input: Some(p::TypedExtensionConfig {
                            name: "port".into(),
                            typed_config: Some(b1253_any(url, Vec::new())),
                        }),
                        tree_type: Some(p::xds_matcher::TreeType::ExactMatchMap(
                            p::XdsMatchMap::default(),
                        )),
                    },
                )),
                on_no_match: None,
            };
            chain_matcher(&m, &[]).map(|_| ())
        };
        let own = format!("{T_MATCH_INPUTS}DestinationPortInput");
        assert_eq!(input(&own), Ok(()));
        let [after, before] = b1294_variants(&own);
        for url in [
            after,
            before,
            "type.googleapis.com/x.DestinationPortInput".into(),
        ] {
            let e = input(&url).expect_err(&url);
            assert!(e.contains("unsupported input"), "{e}");
        }
    }

    /// B-1296: 鎖の一致の `destination_port`・`source_ports` は 1〜65535 だけ。外の値は、切り詰めずに受け口を断る
    #[test]
    fn b1296_chain_match_ports_are_not_truncated() {
        let read = |destination: Option<u32>, sources: &[u32]| {
            let mut chain = b1253_chain("p", 80, vec![b1253_tcp("c")]);
            chain.filter_chain_match = Some(p::FilterChainMatch {
                destination_port: destination.map(|value| p::UInt32Value { value }),
                source_ports: sources.to_vec(),
                ..Default::default()
            });
            listener(&b1253_listener(vec![chain]), &mut Registry::default())
                .map(|ml| (ml.chains[0].m.dst_port, ml.chains[0].m.source_ports.clone()))
        };
        for bad in [0, 65536, 65616, u32::MAX] {
            let e = read(Some(bad), &[]).expect_err("destination_port");
            assert!(
                e.contains(&format!("invalid destination_port {bad}")),
                "{e}"
            );
            let e = read(None, &[80, bad]).expect_err("source_ports");
            assert!(e.contains(&format!("invalid source_ports {bad}")), "{e}");
        }
        for good in [1u16, 80, 65535] {
            let got = read(Some(good.into()), &[good.into()]);
            assert_eq!(got, Ok((Some(good), vec![good])));
        }
    }

    /// B-1296: ほかの、制御プレーンから来るポートとステータスも切り詰めない
    #[test]
    fn b1296_other_ports_and_codes_are_not_truncated() {
        let socket = |port_value: u32| p::SocketAddress {
            address: "10.0.0.1".into(),
            port_value,
        };
        let address = |port: u32| p::Address {
            address: Some(p::address::Address::SocketAddress(socket(port))),
        };
        assert_eq!(address(65616).socket_addr(), None);
        assert_eq!(address(65535).socket_addr().map(|a| a.port()), Some(65535));

        let endpoints = |port: u32, resolve_names: bool| {
            let la = p::ClusterLoadAssignment {
                endpoints: vec![p::LocalityLbEndpoints {
                    lb_endpoints: vec![p::LbEndpoint {
                        endpoint: Some(p::Endpoint {
                            address: Some(address(port)),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            endpoint_set(&la, resolve_names).endpoints.len()
        };
        for resolve_names in [false, true] {
            assert_eq!(endpoints(80, resolve_names), 1);
            assert_eq!(endpoints(65616, resolve_names), 0);
        }

        let port_override = |value: u32| {
            cluster(&p::Cluster {
                name: "c".into(),
                original_dst_lb_config: Some(p::OriginalDstLbConfig {
                    upstream_port_override: Some(p::UInt32Value { value }),
                }),
                ..Default::default()
            })
            .map(|c| c.port_override)
        };
        assert_eq!(port_override(65535), Ok(Some(65535)));
        let e = port_override(65616).expect_err("refused");
        assert!(e.contains("upstream_port_override 65616"), "{e}");
        let bind = |port: u32| {
            cluster(&p::Cluster {
                name: "c".into(),
                upstream_bind_config: Some(p::BindConfig {
                    source_address: Some(socket(port)),
                }),
                ..Default::default()
            })
            .map(|c| c.bind.map(|a| a.port()))
        };
        assert_eq!(bind(0), Ok(Some(0)));
        let e = bind(65616).expect_err("refused");
        assert!(e.contains("source_address port 65616"), "{e}");

        let redirect = |port_redirect: u32| {
            redirect_cfg(&p::RedirectAction {
                port_redirect,
                ..Default::default()
            })
            .map(|r| r.port)
        };
        assert_eq!(redirect(65535), Ok(Some(65535)));
        let e = redirect(65616).expect_err("refused");
        assert!(e.contains("port_redirect 65616"), "{e}");

        let retry = retry_policy(&p::RetryPolicy {
            retriable_status_codes: vec![65536 + 502, 503],
            ..Default::default()
        });
        assert_eq!(retry.retriable_status_codes, [503]);
    }
}
