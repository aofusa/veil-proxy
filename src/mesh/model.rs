//! メッシュモデル（F-218）: 制御プレーンに依存しない中間表現。
//!
//! Envoy の xDS（F-222）も Linkerd の proxy-api（F-223）もここへ変換する。各値は作ったら変えない
//! （更新は新しい値を作って [`super::state`] の `ArcSwap` を差し替える）。ルート・クラスタの参照は
//! 名前ではなく共有のスロット（[`RouteSlot`]・[`ClusterSlot`]）を持ち、要求ごとに名前で表を引かない。

use arc_swap::ArcSwap;
use bytes::Bytes;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------
// 文字列・ヘッダの照合
// ---------------------------------------------------------------------------

/// 規則の結果が、veil の評価できない値（正規表現で見る UTF-8 でない値・アドレスとして読めない `X-Forwarded-For` の項目）に
/// 依った印。一致とも不一致ともしない（どちらかに決めると、DENY・ALLOW・否定のどれかの向きで認可が外れる）。認可は 403、
/// ルートは 400 で断る
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unevaluable;

/// 照合の結果（一致・不一致・評価できない）。合わせ方は 3 値の論理: AND は 1 つでも偽なら偽、OR は 1 つでも真なら真で、
/// どちらでも決まらず評価できない値が残ったときだけ評価できない。結果が書かれた順に依らず、評価できない値がどちらに転んでも
/// 同じ要求は断らない
pub type Matched = Result<bool, Unevaluable>;

/// 全部に一致するか（AND）。一致しない最初の条件で止める
// B-1072: 普通の値だけの要求は、印を持たず、評価できない値を見た後だけ残りを冷たい関数で見る（要求の経路。前の `Iterator::all` と
// 同じく、続けるかの比べだけで回る）
#[inline]
pub fn match_all<T>(list: &[T], f: impl Fn(&T) -> Matched) -> Matched {
    let mut it = list.iter();
    while let Some(x) = it.next() {
        match f(x) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(Unevaluable) => return settled_by_rest(it.as_slice(), false, f),
        }
    }
    Ok(true)
}

/// いずれかに一致するか（OR）。一致する最初の条件で止める
#[inline]
pub fn match_any<T>(list: &[T], f: impl Fn(&T) -> Matched) -> Matched {
    let mut it = list.iter();
    while let Some(x) = it.next() {
        match f(x) {
            Ok(false) => {}
            Ok(true) => return Ok(true),
            Err(Unevaluable) => return settled_by_rest(it.as_slice(), true, f),
        }
    }
    Ok(false)
}

/// 評価できない値を見た後の続き: 残りに `decisive`（AND なら偽、OR なら真）が 1 つでも在れば、結果はそれに決まる
#[cold]
fn settled_by_rest<T>(rest: &[T], decisive: bool, f: impl Fn(&T) -> Matched) -> Matched {
    if rest.iter().any(|x| f(x) == Ok(decisive)) {
        Ok(decisive)
    } else {
        Err(Unevaluable)
    }
}

/// 2 つの条件の AND（`b` は `a` が偽なら見ない）
#[inline]
pub fn match_both(a: Matched, b: impl FnOnce() -> Matched) -> Matched {
    match a {
        Ok(false) => a,
        _ => match b() {
            Ok(true) => a,
            b => b,
        },
    }
}

/// 制御プレーンが書いた、値の**全体**に一致する正規表現（xDS の `safe_regex`・Linkerd の `regex`）。メッシュの照合の正規表現は
/// この型だけで持つ（部分一致の `Regex` を置けない。書き換えの `regex_rewrite` だけは全体一致でない）。
// B-1024: 作る時に `\A(?:…)\z` で包み、照合は `is_match` だけ。`find` の範囲が全体かを見る形は、左の枝・短い一致を優先する
// ので、`/admin|/admin/x` が `/admin/x` に一致しない（DENY の規則・厳しいルートが外れる）
#[derive(Debug, Clone)]
pub struct FullRegex(regex::Regex);

impl FullRegex {
    /// 作れない物は `Err`（呼び出し元はその設定を拒否する。「一致しない規則」として受けると DENY が効かない）
    pub fn new(re: &str) -> Result<Self, String> {
        let invalid = |e: regex::Error| format!("invalid regex '{re}': {e}");
        // 書かれたままでも作れる事を先に見る（`a)|(?:b` は、包むと括弧が釣り合って別の意味で作れてしまう）。
        // `(?x)` の行末のコメントで終わる物は、包んだ括弧を飲むので次で断る
        regex::Regex::new(re).map_err(invalid)?;
        // `\A`・`\z` は `(?m)` の下でも値の端（`^`・`$` は行の端になる）
        regex::Regex::new(&format!(r"\A(?:{re})\z"))
            .map(FullRegex)
            .map_err(invalid)
    }

    /// 値の全体に一致するか。UTF-8 でない値は評価できない（不一致にすると、`admin,\xff` が `.*admin.*` の DENY を外れる）
    // B-1072: 検証は前から照合の前に 1 回在る（足していない）
    #[inline]
    pub fn is_match(&self, v: &[u8]) -> Matched {
        match std::str::from_utf8(v) {
            Ok(s) => Ok(self.0.is_match(s)),
            Err(_) => Err(Unevaluable),
        }
    }

    /// 包んだ形（長さの比較・表示用）
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Envoy の `StringMatcher`。
#[derive(Debug, Clone)]
pub enum StrMatch {
    Exact(String),
    Prefix(String),
    Suffix(String),
    Contains(String),
    Regex(FullRegex),
}

#[derive(Debug, Clone)]
pub struct StringMatcher {
    pub pattern: StrMatch,
    pub ignore_case: bool,
}

impl StringMatcher {
    pub fn exact(s: &str) -> Self {
        StringMatcher {
            pattern: StrMatch::Exact(s.to_string()),
            ignore_case: false,
        }
    }

    pub fn matches(&self, v: &[u8]) -> Matched {
        let eq = |a: &[u8], b: &[u8]| {
            if self.ignore_case {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        Ok(match &self.pattern {
            StrMatch::Exact(s) => eq(v, s.as_bytes()),
            StrMatch::Prefix(s) => v.len() >= s.len() && eq(&v[..s.len()], s.as_bytes()),
            StrMatch::Suffix(s) => v.len() >= s.len() && eq(&v[v.len() - s.len()..], s.as_bytes()),
            StrMatch::Contains(s) => {
                if s.is_empty() {
                    return Ok(true);
                }
                if self.ignore_case {
                    v.windows(s.len())
                        .any(|w| w.eq_ignore_ascii_case(s.as_bytes()))
                } else {
                    memchr::memmem::find(v, s.as_bytes()).is_some()
                }
            }
            // `ignore_case` は正規表現には効かない（string.proto）
            StrMatch::Regex(re) => return re.is_match(v),
        })
    }
}

/// 照合できる証明書の SAN の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SanKind {
    Dns,
    Uri,
}

/// 証明書の SAN の条件。`kind` が在れば、その種類の SAN だけと照合する（`match_typed_subject_alt_names`。B-1025）。
#[derive(Debug, Clone)]
pub struct SanMatcher {
    pub kind: Option<SanKind>,
    pub matcher: StringMatcher,
}

impl SanMatcher {
    /// 種類を問わず、値の全体が一致する SAN。
    pub fn exact(s: &str) -> Self {
        SanMatcher {
            kind: None,
            matcher: StringMatcher::exact(s),
        }
    }
}

/// ヘッダの条件（`RouteMatch.headers`）。
#[derive(Debug, Clone)]
pub struct HeaderMatch {
    /// 小文字の名前
    pub name: String,
    pub kind: HeaderMatchKind,
    pub invert: bool,
    pub treat_missing_as_empty: bool,
}

#[derive(Debug, Clone)]
pub enum HeaderMatchKind {
    Present(bool),
    /// 値の全体が 10 進の整数（符号は任意）で、範囲に入る（`range_match`。B-1103）
    Range(std::ops::Range<i64>),
    Str(StringMatcher),
}

impl HeaderMatch {
    /// `value` はヘッダの値（無ければ `None`。複数あれば `,` で連結した値）。
    pub fn matches(&self, value: Option<&[u8]>) -> Matched {
        let r = match (&self.kind, value) {
            (HeaderMatchKind::Present(p), v) => Ok(v.is_some() == *p),
            // 値の照合は、ヘッダが無ければ `invert` でも一致しない（反転の前に決まる）。`treat_missing_header_as_empty` の時だけ、
            // 空の値として照合して反転する（`route_components.proto` の定義。`Present` は別: 無いヘッダの `invert` は一致）
            (_, None) if !self.treat_missing_as_empty => return Ok(false),
            (HeaderMatchKind::Str(m), v) => m.matches(v.unwrap_or_default()),
            // 数字と符号でないバイトの在る値（UTF-8 でない物も）と i64 に入らない値は、範囲の整数でないと決まる
            (HeaderMatchKind::Range(r), v) => Ok(v
                .and_then(|v| std::str::from_utf8(v).ok()?.parse().ok())
                .is_some_and(|n: i64| r.contains(&n))),
        };
        // 評価できない値は、`invert` でも評価できないまま
        r.map(|m| m != self.invert)
    }
}

#[derive(Debug, Clone)]
pub struct QueryMatch {
    pub name: String,
    /// `None` は存在だけ
    pub value: Option<StringMatcher>,
}

/// IP の範囲。
#[derive(Debug, Clone, Copy)]
pub struct Cidr {
    pub addr: IpAddr,
    pub len: u8,
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let len = self.len.min(32) as u32;
                if len == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - len);
                (u32::from(a) & mask) == (u32::from(b) & mask)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let len = self.len.min(128) as u32;
                if len == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - len);
                (u128::from(a) & mask) == (u128::from(b) & mask)
            }
            // IPv4 射影の IPv6
            (IpAddr::V4(_), IpAddr::V6(b)) => b
                .to_ipv4_mapped()
                .is_some_and(|v4| self.contains(IpAddr::V4(v4))),
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// ヘッダの書き換え
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendAction {
    /// 既にあれば追加、無ければ追加（Envoy の APPEND_IF_EXISTS_OR_ADD）
    Append,
    /// 無いときだけ追加
    AddIfAbsent,
    /// 上書き（無ければ追加）
    Overwrite,
    /// あるときだけ上書き
    OverwriteIfExists,
}

#[derive(Debug, Clone)]
pub struct HeaderAdd {
    /// 小文字の名前
    pub name: Bytes,
    pub value: Bytes,
    pub action: AppendAction,
}

/// 要求または応答のヘッダの書き換え（削除 → 追加の順）。
#[derive(Debug, Clone, Default)]
pub struct HeaderOps {
    pub remove: Vec<Bytes>,
    pub add: Vec<HeaderAdd>,
}

impl HeaderOps {
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.add.is_empty()
    }

    /// `headers`（小文字の名前）に適用する。
    pub fn apply(&self, headers: &mut Vec<(Bytes, Bytes)>) {
        for r in &self.remove {
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(r));
        }
        for a in &self.add {
            let exists = headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(&a.name));
            match a.action {
                AppendAction::Append => headers.push((a.name.clone(), a.value.clone())),
                AppendAction::AddIfAbsent => {
                    if !exists {
                        headers.push((a.name.clone(), a.value.clone()));
                    }
                }
                AppendAction::Overwrite | AppendAction::OverwriteIfExists => {
                    if exists {
                        headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&a.name));
                        headers.push((a.name.clone(), a.value.clone()));
                    } else if a.action == AppendAction::Overwrite {
                        headers.push((a.name.clone(), a.value.clone()));
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// リスナー・フィルタチェーン
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Inbound,
    Outbound,
    Unspecified,
}

/// 受け口。
#[derive(Debug)]
pub struct MeshListener {
    pub name: String,
    pub addr: SocketAddr,
    /// 元の宛先で別のリスナーへ渡す（Envoy の `use_original_dst`。virtualOutbound）
    pub use_original_dst: bool,
    /// 自分でポートを開く（`bind_to_port`。false は元の宛先で渡されるだけのリスナー）
    pub bind_to_port: bool,
    pub direction: Direction,
    pub chains: Vec<Arc<FilterChain>>,
    pub default_chain: Option<Arc<FilterChain>>,
    /// TLS の ClientHello を調べる（`tls_inspector`）
    pub tls_inspector: bool,
    /// 平文の HTTP を調べる（`http_inspector`）
    pub http_inspector: bool,
    /// フィルタチェーンの選択に送信元・宛先 IP・SNI・ALPN を見るか（見ないなら先読みを省く）
    pub needs_sniff: bool,
    /// Envoy の内部リスナー（ポートを持たず、HBONE の CONNECT の終端・内部アドレスのエンドポイントから渡される）
    pub internal: bool,
    /// `filter_chain_matcher`（あれば `chains` の条件より優先する。ambient の waypoint）
    pub matcher: Option<ChainMatcher>,
}

/// `filter_chain_matcher`（xds.type.matcher.v3 の matcher_tree）を評価する形。
#[derive(Debug)]
pub struct ChainMatcher {
    pub input: MatchInput,
    pub map: MatchMap,
    pub on_no_match: Option<Box<ChainOnMatch>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchInput {
    DstIp,
    DstPort,
    SrcIp,
    SrcPort,
    ServerName,
    TransportProtocol,
    ApplicationProtocol,
}

#[derive(Debug)]
pub enum MatchMap {
    Exact(HashMap<String, ChainOnMatch>),
    Prefix(Vec<(String, ChainOnMatch)>),
    /// IP の範囲（最長一致）
    Ip(Vec<(Vec<Cidr>, ChainOnMatch)>),
}

#[derive(Debug)]
pub enum ChainOnMatch {
    /// `chains` の添字
    Chain(usize),
    Matcher(Box<ChainMatcher>),
}

impl ChainMatcher {
    /// 一致したフィルタチェーンの添字。
    pub fn eval(&self, f: &ConnFacts<'_>) -> Option<usize> {
        let value: Option<String> = match self.input {
            MatchInput::DstIp => f.dst.map(|a| a.ip().to_string()),
            MatchInput::DstPort => f.dst.map(|a| a.port().to_string()),
            MatchInput::SrcIp => f.src.map(|a| a.ip().to_string()),
            MatchInput::SrcPort => f.src.map(|a| a.port().to_string()),
            MatchInput::ServerName => f.sni.map(|s| s.to_string()),
            MatchInput::TransportProtocol => f.transport.map(|t| {
                match t {
                    TransportProto::Tls => "tls",
                    TransportProto::RawBuffer => "raw_buffer",
                }
                .to_string()
            }),
            MatchInput::ApplicationProtocol => f.alpn.first().map(|s| s.to_string()),
        };
        let hit = match (&self.map, &value) {
            (MatchMap::Exact(m), Some(v)) => m.get(v),
            (MatchMap::Prefix(v), Some(val)) => v
                .iter()
                .filter(|(p, _)| val.starts_with(p.as_str()))
                .max_by_key(|(p, _)| p.len())
                .map(|(_, m)| m),
            (MatchMap::Ip(v), Some(val)) => match val.parse::<IpAddr>() {
                Ok(ip) => v
                    .iter()
                    .filter_map(|(ranges, m)| {
                        ranges
                            .iter()
                            .filter(|r| r.contains(ip))
                            .map(|r| r.len)
                            .max()
                            .map(|len| (len, m))
                    })
                    .max_by_key(|(len, _)| *len)
                    .map(|(_, m)| m),
                Err(_) => None,
            },
            _ => None,
        };
        let resolved = hit.and_then(|m| m.eval(f));
        resolved.or_else(|| self.on_no_match.as_ref().and_then(|m| m.eval(f)))
    }
}

impl ChainOnMatch {
    fn eval(&self, f: &ConnFacts<'_>) -> Option<usize> {
        match self {
            ChainOnMatch::Chain(i) => Some(*i),
            ChainOnMatch::Matcher(m) => m.eval(f),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportProto {
    RawBuffer,
    Tls,
}

/// フィルタチェーンの選択条件（Envoy の `FilterChainMatch`）。空の条件は何にでも一致する。
#[derive(Debug, Default)]
pub struct ChainMatch {
    pub dst_port: Option<u16>,
    pub prefix_ranges: Vec<Cidr>,
    pub server_names: Vec<String>,
    pub transport: Option<TransportProto>,
    pub application_protocols: Vec<String>,
    pub source_prefix_ranges: Vec<Cidr>,
    pub source_ports: Vec<u16>,
}

/// 接続の属性（フィルタチェーンの選択に使う）。
#[derive(Debug, Clone, Default)]
pub struct ConnFacts<'a> {
    pub dst: Option<SocketAddr>,
    pub src: Option<SocketAddr>,
    pub sni: Option<&'a str>,
    pub transport: Option<TransportProto>,
    /// TLS なら ClientHello の ALPN、平文なら検出したプロトコル（`http/1.1`・`h2c`）
    pub alpn: &'a [&'a str],
}

#[derive(Debug)]
pub struct FilterChain {
    pub name: String,
    pub m: ChainMatch,
    /// 終端する TLS（mTLS のサーバ側）
    pub tls: Option<Arc<DownstreamTls>>,
    pub action: ChainAction,
    /// この経路の観測（`istio.stats` 等）を有効にするか
    pub stats: bool,
}

#[derive(Debug)]
pub enum ChainAction {
    Http(Arc<HttpCm>),
    Tcp(Arc<TcpProxyCfg>),
    /// 何もせず閉じる（BlackHole）
    Close,
}

/// TLS の終端（サーバ側）の設定。
#[derive(Debug)]
pub struct DownstreamTls {
    pub require_client_cert: bool,
    pub alpn: Vec<Vec<u8>>,
    /// クライアント証明書の SAN の条件（空 = 検証済みなら何でも）
    pub san_matchers: Vec<SanMatcher>,
    /// 自分の証明書の SDS 名（Istio は `default`）
    pub cert_name: String,
    /// 信頼アンカーの SDS 名（Istio は `ROOTCA`）
    pub validation_name: Option<String>,
    /// rustls のサーバ設定（証明書・信頼アンカーは差し替え可能なリゾルバを経由する）
    pub server_config: Arc<rustls::ServerConfig>,
    /// ALPN を交渉しない設定。クライアントの ALPN と重ならないときに使う（rustls は ALPN の不一致で
    /// ハンドシェイクを止めるが、Envoy（BoringSSL）は交渉しないで続ける。Istio の TCP の mTLS は
    /// `istio` だけを提示し、受け側の Envoy は `istio-peer-exchange, h2, http/1.1` を持つ）
    pub server_config_no_alpn: Arc<rustls::ServerConfig>,
}

impl DownstreamTls {
    /// ClientHello の ALPN に合わせて設定を選ぶ。
    pub fn config_for(&self, client_alpn: &[String]) -> Arc<rustls::ServerConfig> {
        if client_alpn.is_empty()
            || self
                .alpn
                .iter()
                .any(|a| client_alpn.iter().any(|c| c.as_bytes() == a.as_slice()))
        {
            self.server_config.clone()
        } else {
            self.server_config_no_alpn.clone()
        }
    }
}

/// クライアント証明書の転送（`forward_client_cert_details`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XfccMode {
    Sanitize,
    ForwardOnly,
    AppendForward,
    SanitizeSet,
    AlwaysForwardOnly,
}

/// クライアントの要求の、名前に `_` を含むヘッダとトレーラの扱い（HCM の `headers_with_underscores_action`）。
/// `Default` は持たない: `HttpCm` を作る所が増えた時に、黙って「通す」にならないように、値を書かせる
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnderscoreNames {
    /// そのまま通す（欄が無い時も。名前を見ない）
    Allow,
    /// 要求を断る
    Reject,
    /// そのヘッダを、初めから無かった物として除く
    Drop,
}

impl UnderscoreNames {
    /// xDS の列挙値から。知らない値を「通す」に丸めない
    pub fn from_xds(v: i32) -> Result<Self, String> {
        match v {
            0 => Ok(UnderscoreNames::Allow),
            1 => Ok(UnderscoreNames::Reject),
            2 => Ok(UnderscoreNames::Drop),
            _ => Err(format!("unknown headers_with_underscores_action {v}")),
        }
    }
}

/// HTTP の接続マネージャ（Envoy の HCM）。
#[derive(Debug)]
pub struct HttpCm {
    pub stat_prefix: String,
    pub routes: RouteRef,
    pub codec: Codec,
    pub server_name: Bytes,
    pub xfcc: XfccMode,
    pub xfcc_subject: bool,
    pub xfcc_uri: bool,
    pub xfcc_dns: bool,
    pub generate_request_id: bool,
    /// 接続の相手のアドレスを X-Forwarded-For に足す（Envoy の `use_remote_address`。ゲートウェイ）
    pub use_remote_address: bool,
    /// X-Forwarded-For の右から信頼するホップの数（Envoy の `xff_num_trusted_hops`）。RBAC の remote_ip の元
    pub xff_num_trusted_hops: u32,
    /// 要求のパスの正規化（ルート・RBAC・JWT の照合の前。F-236 の F5）
    pub path_normalization: crate::mesh::path_norm::PathNormalization,
    /// 名前に `_` を含む要求のヘッダの扱い（どのフィルタより前）
    pub underscore_names: UnderscoreNames,
    pub websocket: bool,
    /// HTTP フィルタ（順序どおり。fault・cors・rbac 等。未知で任意のものは除いてある）
    pub filters: Vec<HttpFilterCfg>,
    /// Istio の peer metadata の交換（ヘッダ）をするか
    pub peer_metadata: bool,
    /// Istio の ALPN の上書き（`istio.alpn`）。上流の ALPN を `istio-http/1.1` 等にする
    pub istio_alpn: bool,
    pub direction: Direction,
    pub stream_idle_timeout: Option<Duration>,
    /// トレースのサンプリング（百万分率）
    pub trace_sampling: u32,
    /// アクセスログ（Istio の Telemetry API。空なら何もしない）
    pub access_logs: Vec<Arc<crate::mesh::accesslog::AccessLogCfg>>,
    /// 分散トレース（Zipkin。None なら B3 を素通しするだけ）
    pub tracer: Option<Arc<crate::mesh::tracing::TracerCfg>>,
    /// Linkerd の取り決め（`server`・`x-envoy-*`・`x-forwarded-proto` を付けない、inbound で
    /// `l5d-client-id`、ローカル応答に `l5d-proxy-error`。F-223）
    pub linkerd: bool,
}

impl HttpCm {
    /// クライアントの接続を直に受ける（手前に信頼するプロキシの段が無い）受け口か。受けた転送系のヘッダを信頼しない
    #[inline]
    pub fn is_edge(&self) -> bool {
        self.use_remote_address && self.xff_num_trusted_hops == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Auto,
    Http1,
    Http2,
}

#[derive(Debug)]
pub enum HttpFilterCfg {
    Fault(Arc<FaultCfg>),
    Cors,
    Rbac(Arc<crate::mesh::model::RbacCfg>),
    /// JWT の検証（Istio の RequestAuthentication。F-220）
    Jwt(Arc<crate::mesh::jwt::JwtCfg>),
    /// ECDS で届くフィルタ（Istio の WasmPlugin。F-222）
    Ecds(Arc<EcdsSlot>),
    /// Proxy-Wasm のプラグイン（ECDS の中身）
    #[cfg(feature = "wasm")]
    Wasm(Arc<crate::mesh::wasm::MeshWasm>),
    /// 何もしない（読み込めなかった FAIL_OPEN のプラグイン）
    Noop,
}

/// ECDS の 1 リソースのスロット（HCM のフィルタはこれを共有し、ECDS の更新で中身を差し替える）。
pub struct EcdsSlot {
    pub name: String,
    /// 届くまでは `None`（Envoy はリスナーのウォーミングで待つ。veil は要求を少し待たせてから 500）
    pub filter: arc_swap::ArcSwapOption<HttpFilterCfg>,
}

impl std::fmt::Debug for EcdsSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EcdsSlot")
            .field("name", &self.name)
            .finish()
    }
}

/// ルート表への参照（RDS の名前で共有するスロットか、インライン）。
#[derive(Debug, Clone)]
pub enum RouteRef {
    Rds(Arc<RouteSlot>),
    Inline(Arc<RouteTable>),
}

impl RouteRef {
    pub fn load(&self) -> Arc<RouteTable> {
        match self {
            RouteRef::Rds(s) => s.table.load_full(),
            RouteRef::Inline(t) => t.clone(),
        }
    }
}

/// RDS の名前ごとのスロット（LDS・RDS の届く順序に依らず同じ `Arc` を共有する）。
#[derive(Debug)]
pub struct RouteSlot {
    pub name: String,
    pub table: ArcSwap<RouteTable>,
    /// RDS が一度でも届いたか（届くまでは空の表＝404。Envoy のウォーミングに相当）
    pub ready: std::sync::atomic::AtomicBool,
}

impl RouteSlot {
    pub fn new(name: &str) -> Self {
        RouteSlot {
            name: name.to_string(),
            table: ArcSwap::from_pointee(RouteTable::empty(name)),
            ready: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[derive(Debug)]
pub struct TcpProxyCfg {
    pub stat_prefix: String,
    pub clusters: Vec<(Arc<ClusterSlot>, u32)>,
    pub total_weight: u32,
    pub idle_timeout: Option<Duration>,
    /// TCP の認可（Envoy の network RBAC。Istio の AuthorizationPolicy の TCP 規則）。チェーンの順に
    /// すべてを満たしたときだけ通す（B-316）
    pub rbac: Vec<Arc<RbacCfg>>,
    pub access_logs: Vec<Arc<crate::mesh::accesslog::AccessLogCfg>>,
    /// HTTP/2 CONNECT のトンネル（HBONE）の `:authority` の書式（`tunneling_config.hostname`）
    pub tunnel: Option<Arc<str>>,
}

impl TcpProxyCfg {
    pub fn pick(&self) -> Option<&Arc<ClusterSlot>> {
        if self.clusters.len() <= 1 || self.total_weight == 0 {
            return self.clusters.first().map(|(c, _)| c);
        }
        let mut r = crate::mesh::httpcore::rand_u32() % self.total_weight;
        for (c, w) in &self.clusters {
            if r < *w {
                return Some(c);
            }
            r -= *w;
        }
        self.clusters.last().map(|(c, _)| c)
    }
}

// ---------------------------------------------------------------------------
// ルート
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct RouteTable {
    pub name: String,
    pub vhosts: Vec<VirtualHost>,
    /// 完全一致のドメイン（小文字）→ vhosts の添字
    pub exact: HashMap<String, usize>,
    /// `*.example.com` 型（接尾辞、長い順）
    pub suffix: Vec<(String, usize)>,
    /// `example.*` 型（接頭辞、長い順）
    pub prefix: Vec<(String, usize)>,
    pub catch_all: Option<usize>,
    /// ホスト名の条件の在るルート（Linkerd）。在る表は、最初の仮想ホストが全部のルートを持ち、`exact`・`suffix`・`prefix`・
    /// `catch_all` は空 = [`Self::select_vhost`] が `None` を返した後にだけ見る（ほかの表の要求に分岐を足さない）
    pub by_host: Option<Box<crate::mesh::host_routes::HostRoutes>>,
    pub ignore_port: bool,
    pub request_ops: HeaderOps,
    pub response_ops: HeaderOps,
}

/// Host の末尾のポートを外す（IPv6 の `[..]:port` に注意）。
fn strip_port(h: &[u8]) -> &[u8] {
    if let Some(pos) = h.iter().rposition(|&b| b == b':') {
        if h.first() == Some(&b'[') {
            if pos > 0 && h[pos - 1] == b']' {
                return &h[..pos];
            }
            return h;
        }
        if h[pos + 1..].iter().all(|b| b.is_ascii_digit()) {
            return &h[..pos];
        }
    }
    h
}

impl RouteTable {
    pub fn empty(name: &str) -> Self {
        RouteTable {
            name: name.to_string(),
            vhosts: Vec::new(),
            exact: HashMap::new(),
            suffix: Vec::new(),
            prefix: Vec::new(),
            catch_all: None,
            by_host: None,
            ignore_port: true,
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
        }
    }

    /// Host（`:authority`）から仮想ホストを選ぶ（Envoy と同じ優先順: 完全一致 → 接尾辞 → 接頭辞 → `*`）。
    pub fn select_vhost(&self, host: &[u8]) -> Option<&VirtualHost> {
        let mut buf = [0u8; 256];
        // B-1136: 256 バイトを超える名前も小文字にする（しないと大文字を混ぜた長い Host がワイルドカードの仮想ホストから
        // 外れて `*` へ落ち、`require_tls` を外せる）。確保するのはこの時だけ
        let long;
        let h: &[u8] = if host.len() <= buf.len() {
            for (d, s) in buf.iter_mut().zip(host.iter()) {
                *d = s.to_ascii_lowercase();
            }
            &buf[..host.len()]
        } else {
            long = host.to_ascii_lowercase();
            &long
        };
        let key = std::str::from_utf8(h).unwrap_or("");
        if let Some(&i) = self.exact.get(key) {
            return self.vhosts.get(i);
        }
        let no_port = std::str::from_utf8(strip_port(h)).unwrap_or("");
        if self.ignore_port || no_port.len() != key.len() {
            if let Some(&i) = self.exact.get(no_port) {
                return self.vhosts.get(i);
            }
        }
        // ワイルドカードはバイト列で比べる（UTF-8 でない Host を空の名前にすると `*` へ落ちる）
        let name = if self.ignore_port { strip_port(h) } else { h };
        for (suf, i) in &self.suffix {
            if name.len() > suf.len() && name.ends_with(suf.as_bytes()) {
                return self.vhosts.get(*i);
            }
        }
        for (pre, i) in &self.prefix {
            if name.len() > pre.len() && name.starts_with(pre.as_bytes()) {
                return self.vhosts.get(*i);
            }
        }
        self.catch_all.and_then(|i| self.vhosts.get(i))
    }
}

#[derive(Debug)]
pub struct VirtualHost {
    pub name: String,
    /// TLS で届いていない要求を、ルートを見ずに HTTPS へ回す（`require_tls` の `ALL`。Istio の Gateway の `httpsRedirect`）
    pub require_tls: bool,
    pub routes: Vec<MeshRoute>,
    pub request_ops: HeaderOps,
    pub response_ops: HeaderOps,
    pub include_attempt_count: bool,
    pub retry: Option<Arc<RetryPolicy>>,
    pub cors: Option<Arc<CorsCfg>>,
    pub fault: Option<Arc<FaultCfg>>,
}

#[derive(Debug)]
pub enum PathMatch {
    Prefix(String),
    Exact(String),
    /// `/a` は `/a` と `/a/...` に一致
    Separated(String),
    Regex(FullRegex),
    Any,
    /// `connect_matcher`（CONNECT の要求だけ）
    Connect,
}

#[derive(Debug)]
pub struct MeshRoute {
    pub name: String,
    pub path: PathMatch,
    pub case_sensitive: bool,
    pub headers: Vec<HeaderMatch>,
    pub query: Vec<QueryMatch>,
    /// 少ないルートだけが持つ条件
    // B-1023: 条件を持たないルートの照合に分岐を足さないように、前から在る割合の条件と 1 つの欄にまとめる
    pub rare: Option<Box<RareMatch>>,
    /// gRPC の要求だけに一致
    pub grpc_only: bool,
    pub action: RouteAction,
    pub request_ops: HeaderOps,
    pub response_ops: HeaderOps,
    /// Istio の `decorator.operation`（トレースの操作名）
    pub operation: Bytes,
    pub fault: Option<Arc<FaultCfg>>,
    pub cors: Option<Arc<CorsCfg>>,
    /// ルート単位の認可（Linkerd の HTTPRoute を対象にした AuthorizationPolicy。F-223）
    pub rbac: Option<Arc<RbacCfg>>,
    /// 上流へ送らずに返す失敗（Linkerd のルートのフィルタ。HCM の fault のフィルタに依らず、いつも効く）
    pub failures: Vec<InjectedFailure>,
}

/// 上流へ送らずに返す、決まった失敗（Linkerd の `FailureInjector`）。並びは順に見て、最初に当たった物を返す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedFailure {
    /// gRPC でない要求への HTTP のステータス
    pub status: u16,
    /// gRPC の要求への `grpc-status`（成功に見える 0 にしない）
    pub grpc: u32,
    /// 当たる割合（百万分率）
    pub per_million: u32,
}

impl InjectedFailure {
    /// 送り先・フィルタを読めない所へ来た要求への失敗（いつも 500。gRPC は UNKNOWN）
    pub const UNREADABLE: InjectedFailure = InjectedFailure {
        status: 500,
        grpc: 2,
        per_million: 1_000_000,
    };
}

/// 少ないルートだけが持つ条件（全部の AND）。
#[derive(Debug, Default)]
pub struct RareMatch {
    /// 一致させる割合（百万分率。None は常に）
    pub fraction: Option<u32>,
    /// 検証済みの JWT の claim（`dynamic_metadata`）
    pub claims: Vec<ClaimMatch>,
}

/// 検証済みの JWT の payload への条件（Istio の `@request.auth.claims`）。
#[derive(Debug)]
pub struct ClaimMatch {
    /// `["payload", <claim>…]`（[`crate::mesh::jwt::lookup`]）
    pub path: Vec<String>,
    pub value: MetaMatch,
    pub invert: bool,
}

impl RareMatch {
    /// 検証済みの JWT の無い要求では、claim は「無い」（`invert` の条件だけが一致する）
    fn matches(&self, jwt: &[crate::mesh::jwt::Verified]) -> Matched {
        let by_claims = match_all(&self.claims, |c| {
            let m = c.value.matches(crate::mesh::jwt::lookup(jwt, &c.path));
            m.map(|m| m != c.invert)
        });
        match_both(by_claims, || {
            Ok(self
                .fraction
                .is_none_or(|f| crate::mesh::httpcore::rand_u32() % 1_000_000 < f))
        })
    }
}

impl MeshRoute {
    /// パス（クエリ抜き）・ヘッダ・クエリ・検証済みの JWT（`jwt`）で一致するか。条件どうしは AND（評価できない条件が在っても、ほかの
    /// 条件が偽なら一致しない）。
    pub fn matches(
        &self,
        path: &[u8],
        query: &[u8],
        header: &dyn Fn(&str) -> Option<Bytes>,
        is_grpc: bool,
        jwt: &[crate::mesh::jwt::Verified],
    ) -> Matched {
        if self.grpc_only && !is_grpc {
            return Ok(false);
        }
        let by_path = match &self.path {
            PathMatch::Any => Ok(true),
            PathMatch::Connect => Ok(header(":method").is_some_and(|m| m.as_ref() == b"CONNECT")),
            PathMatch::Prefix(p) => Ok(path.len() >= p.len()
                && if self.case_sensitive {
                    &path[..p.len()] == p.as_bytes()
                } else {
                    path[..p.len()].eq_ignore_ascii_case(p.as_bytes())
                }),
            PathMatch::Exact(p) => Ok(if self.case_sensitive {
                path == p.as_bytes()
            } else {
                path.eq_ignore_ascii_case(p.as_bytes())
            }),
            PathMatch::Separated(p) => Ok(path.len() >= p.len()
                && &path[..p.len()] == p.as_bytes()
                && (path.len() == p.len() || path[p.len()] == b'/')),
            PathMatch::Regex(re) => re.is_match(path),
        };
        let by_headers = || match_all(&self.headers, |h| h.matches(header(&h.name).as_deref()));
        let by_query = || {
            match_all(&self.query, |q| {
                match (&q.value, query_value(query, q.name.as_bytes())) {
                    (None, Some(_)) => Ok(true),
                    (Some(m), Some(v)) => m.matches(v),
                    (_, None) => Ok(false),
                }
            })
        };
        let by_rare = || match &self.rare {
            None => Ok(true),
            Some(r) => r.matches(jwt),
        };
        match_both(by_path, || {
            match_both(by_headers(), || match_both(by_query(), by_rare))
        })
    }
}

/// クエリ文字列から名前の値を探す（デコードしない）。
pub fn query_value<'a>(query: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    for pair in query.split(|&b| b == b'&') {
        let (k, v) = match pair.iter().position(|&b| b == b'=') {
            Some(i) => (&pair[..i], &pair[i + 1..]),
            None => (pair, &b""[..]),
        };
        if k == name {
            return Some(v);
        }
    }
    None
}

#[derive(Debug)]
pub enum RouteAction {
    Forward(Arc<ForwardAction>),
    Redirect(Arc<RedirectCfg>),
    Direct {
        status: u16,
        body: Bytes,
    },
    /// 転送しない（Istio のゲートウェイの一部で使う）
    NonForwarding,
}

#[derive(Debug)]
pub struct ForwardAction {
    pub target: ClusterTarget,
    /// ルートの期限（None = 無制限。Istio の既定は 0s = 無制限）
    pub timeout: Option<RouteTimeout>,
    pub idle_timeout: Option<Duration>,
    pub retry: Option<Arc<RetryPolicy>>,
    pub prefix_rewrite: Option<Bytes>,
    /// 一致した所を全部置き換える（全体一致ではない）。置き換えの文字列は regex クレートの書き方（`${1}`・`$$`）
    pub regex_rewrite: Option<(regex::Regex, String)>,
    pub host_rewrite: Option<Bytes>,
    /// ミラー先（クラスタ, 百万分率, Host に `-shadow` を付けるか）
    pub mirrors: Vec<(Arc<ClusterSlot>, u32, bool)>,
    pub hash: Vec<HashPolicy>,
    pub websocket: Option<bool>,
    /// CONNECT を終端して中身を内部リスナーへ渡す（HBONE。`upgrade_configs` の `connect_config`）
    pub connect_terminate: bool,
    /// ルートのクラスタが無いときのステータス（`cluster_not_found_response_code`）
    pub cluster_not_found: u16,
}

/// ルートの期限。どちらも応答のヘッダが届くまでを見る（数え方は `limits`）。少なくとも一方は在る。
// 期限の無いルートの分岐を 1 つのままにするため、`ForwardAction` の欄は 1 つにする（B-777）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteTimeout {
    /// 応答の窓: 要求を上流へ送り終えた時点から（Istio の `timeout`・Linkerd の `timeouts.response`）
    pub response: Option<Duration>,
    /// ストリームの全体の上限: 要求の始まりから（Linkerd の `timeouts.request`・古い `request_timeout`）
    pub stream: Option<Duration>,
}

impl RouteTimeout {
    pub fn new(response: Option<Duration>, stream: Option<Duration>) -> Option<Self> {
        (response.is_some() || stream.is_some()).then_some(RouteTimeout { response, stream })
    }
}

#[derive(Debug)]
pub enum ClusterTarget {
    Single(Arc<ClusterSlot>),
    Weighted {
        clusters: Vec<WeightedTarget>,
        total: u32,
    },
    /// 失敗を返す項目の在る分配（Linkerd の無効なバックエンド）。失敗の項目も重みの分だけ選ばれる
    // B-1021: 失敗の無い分配の道に分岐を足さないように、`Weighted` と分ける
    WithFailures {
        targets: Vec<FailableTarget>,
        total: u32,
    },
    /// 要求ヘッダの値をクラスタ名とする
    Header(String),
}

#[derive(Debug)]
pub struct WeightedTarget {
    pub cluster: Arc<ClusterSlot>,
    pub weight: u32,
    pub request_ops: HeaderOps,
    pub response_ops: HeaderOps,
    /// この宛先へ送る Host（ルートの `host_rewrite` が無いときだけ使う。[`super::l7::Forward::host_rewrite`]）
    pub host_rewrite: Option<Bytes>,
}

/// 失敗を返すことの在る行き先。
#[derive(Debug)]
pub struct FailableTarget {
    /// `None` は送り先が無い（`failures` のどれにも当たらない要求も失敗にする）
    pub cluster: Option<Arc<ClusterSlot>>,
    pub weight: u32,
    pub failures: Vec<InjectedFailure>,
    /// この宛先を選んだ要求と応答のヘッダの書き換え（Linkerd の backendRef の段のフィルタ。無ければ空）
    pub request_ops: HeaderOps,
    pub response_ops: HeaderOps,
}

#[derive(Debug, Clone)]
pub enum HashPolicy {
    Header(String),
    Cookie(String),
    SourceIp,
    Query(String),
}

#[derive(Debug)]
pub struct RetryPolicy {
    pub num_retries: u32,
    pub per_try_timeout: Option<Duration>,
    pub on_5xx: bool,
    pub on_gateway_error: bool,
    pub on_connect_failure: bool,
    pub on_reset: bool,
    pub on_refused_stream: bool,
    pub on_reset_before_request: bool,
    pub on_retriable_status: bool,
    pub retriable_status_codes: Vec<u16>,
    /// gRPC のステータス（cancelled=1, deadline-exceeded=4, resource-exhausted=8, unavailable=14, internal=13）
    pub grpc_codes: Vec<u32>,
}

#[derive(Debug)]
pub struct RedirectCfg {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub scheme: Option<String>,
    pub path: Option<String>,
    pub prefix_rewrite: Option<String>,
    pub strip_query: bool,
    pub status: u16,
}

#[derive(Debug)]
pub struct FaultCfg {
    pub delay: Option<(Duration, u32)>,
    pub abort_http: Option<(u16, u32)>,
    pub abort_grpc: Option<(u32, u32)>,
    pub headers: Vec<HeaderMatch>,
}

#[derive(Debug)]
pub struct CorsCfg {
    pub allow_origins: Vec<StringMatcher>,
    /// 照合に exact の `*` が在る（どの origin も許す。変換の時に 1 度だけ判定する。B-1196）
    pub allow_any_origin: bool,
    pub allow_methods: Bytes,
    pub allow_headers: Bytes,
    pub expose_headers: Bytes,
    pub max_age: Bytes,
    pub allow_credentials: bool,
    /// origin の合わない preflight を上流へ渡す（`forward_not_matching_preflights`。指定が無ければ真。偽なら veil が 403 で
    /// 答える。B-1195）
    pub forward_unmatched_preflights: bool,
}

impl CorsCfg {
    /// `origin` を許すか。評価できない値は許さない（`allow_any_origin` なら値を見ない）
    #[inline]
    pub fn allows(&self, origin: &[u8]) -> bool {
        self.allow_any_origin || match_any(&self.allow_origins, |m| m.matches(origin)) == Ok(true)
    }
}

// ---------------------------------------------------------------------------
// 認可（F-220）
// ---------------------------------------------------------------------------

/// Envoy の RBAC フィルタ（Istio の AuthorizationPolicy）。
#[derive(Debug)]
pub struct RbacCfg {
    /// ALLOW / DENY / LOG
    pub action: RbacAction,
    pub policies: Vec<(String, RbacPolicy)>,
    /// shadow（dry-run）なら判定だけして通す
    pub shadow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RbacAction {
    Allow,
    Deny,
    Log,
}

#[derive(Debug)]
pub struct RbacPolicy {
    /// いずれかに一致（OR）
    pub permissions: Vec<RbacPermission>,
    pub principals: Vec<RbacPrincipal>,
}

#[derive(Debug)]
pub enum RbacPermission {
    Any,
    And(Vec<RbacPermission>),
    Or(Vec<RbacPermission>),
    Not(Box<RbacPermission>),
    Header(HeaderMatch),
    Path(StringMatcher),
    DestIp(Cidr),
    DestPort(u16),
    Sni(StringMatcher),
}

#[derive(Debug)]
pub enum RbacPrincipal {
    Any,
    And(Vec<RbacPrincipal>),
    Or(Vec<RbacPrincipal>),
    Not(Box<RbacPrincipal>),
    /// 認証済みの主体（SAN の URI 等）。`None` は「認証済みなら誰でも」
    Authenticated(Option<StringMatcher>),
    SourceIp(Cidr),
    DirectRemoteIp(Cidr),
    RemoteIp(Cidr),
    Header(HeaderMatch),
    /// 要求のパス（Envoy の principal の `url_path`。permission の `Path` と同じ照合）
    Path(StringMatcher),
    /// JWT 等のメタデータ（`envoy.filters.http.jwt_authn` の `payload.iss` 等）
    Metadata {
        filter: String,
        path: Vec<String>,
        value: MetaMatch,
    },
}

/// メタデータの値の照合（Envoy の `ValueMatcher`）。
#[derive(Debug)]
pub enum MetaMatch {
    Str(StringMatcher),
    /// 配列のいずれかの要素が一致
    List(Box<MetaMatch>),
    Or(Vec<MetaMatch>),
    Present(bool),
    Bool(bool),
}

impl MetaMatch {
    pub fn matches(&self, v: Option<&serde_json::Value>) -> Matched {
        match self {
            MetaMatch::Present(p) => Ok(v.is_some() == *p),
            MetaMatch::Or(list) => match_any(list, |m| m.matches(v)),
            MetaMatch::Str(m) => match v {
                Some(serde_json::Value::String(s)) => m.matches(s.as_bytes()),
                _ => Ok(false),
            },
            MetaMatch::Bool(b) => Ok(matches!(v, Some(serde_json::Value::Bool(x)) if x == b)),
            MetaMatch::List(inner) => match v {
                Some(serde_json::Value::Array(a)) => match_any(a, |e| inner.matches(Some(e))),
                _ => Ok(false),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// クラスタ・エンドポイント
// ---------------------------------------------------------------------------

/// クラスタの名前ごとのスロット。CDS の更新は `cfg` を差し替え、EDS の更新は `endpoints` を差し替える。
#[derive(Debug)]
pub struct ClusterSlot {
    pub name: String,
    pub cfg: ArcSwap<Option<Arc<ClusterCfg>>>,
    pub endpoints: ArcSwap<EndpointSet>,
    /// 最小要求数（LEAST_REQUEST）用の同時要求数を持つエンドポイントごとの表は EndpointSet 側
    pub stats: ClusterStats,
    /// スロットを作った時（= 端点の購読を頼んだ時）。最初の端点を待つ期限をここから数える（B-1335）
    #[cfg(feature = "mesh-linkerd")]
    pub requested: std::time::Instant,
}

impl ClusterSlot {
    pub fn new(name: &str) -> Self {
        ClusterSlot {
            name: name.to_string(),
            cfg: ArcSwap::from_pointee(None),
            endpoints: ArcSwap::from_pointee(EndpointSet::default()),
            stats: ClusterStats::default(),
            #[cfg(feature = "mesh-linkerd")]
            requested: std::time::Instant::now(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ClusterStats {
    /// 処理中の要求（サーキットブレーカの上限。`upstream::admit`）
    pub active_rq: AtomicU64,
    pub upstream_rq_total: AtomicU64,
    pub upstream_cx_total: AtomicU64,
    pub upstream_rq_5xx: AtomicU64,
    pub upstream_cx_connect_fail: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterKind {
    Eds,
    Static,
    StrictDns,
    OriginalDst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LbPolicy {
    RoundRobin,
    LeastRequest,
    Random,
    RingHash,
    Maglev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamProto {
    Http1,
    Http2,
    /// 下流と同じ
    UseDownstream,
}

#[derive(Debug)]
pub struct ClusterCfg {
    pub name: String,
    pub kind: ClusterKind,
    pub lb: LbPolicy,
    pub connect_timeout: Duration,
    pub bind: Option<SocketAddr>,
    /// エンドポイントのメタデータ（`envoy.transport_socket_match`）で選ぶ TLS。順に評価し、最初の一致を使う
    pub tls_matches: Vec<(Vec<(String, String)>, Option<Arc<UpstreamTls>>)>,
    /// `transport_socket`（matches が無いときの既定）
    pub tls_default: Option<Arc<UpstreamTls>>,
    /// 要求の Host（ポートを除く）を TLS の名前（SNI・証明書の検査）にする（`HttpProtocolOptions` の
    /// `upstream_http_protocol_options` の auto_sni・auto_san_validation。HTTP の要求だけ。B-375）
    pub auto_sni: bool,
    pub proto: UpstreamProto,
    pub idle_timeout: Duration,
    pub max_requests_per_conn: u32,
    pub outlier: Option<OutlierCfg>,
    pub max_connections: u32,
    pub max_pending: u32,
    pub max_requests: u32,
    pub max_retries: u32,
    /// Istio の `metadata.filter_metadata.istio.services`（観測の destination_service 等）
    pub service_host: Bytes,
    pub service_name: Bytes,
    pub service_namespace: Bytes,
    /// EDS のサービス名（EDS の更新を探す鍵）
    pub eds_name: String,
    /// 観測の宛先サービスのラベル（`service_*` から作る）
    pub svc_labels: Option<Arc<crate::mesh::stats::ServiceLabels>>,
    /// ORIGINAL_DST のポートの置き換え（`original_dst_lb_config.upstream_port_override`。HBONE は 15008）
    pub port_override: Option<u16>,
}

impl ClusterCfg {
    /// エンドポイントのメタデータに対応する TLS を選ぶ。
    pub fn tls_for(&self, ep: &MeshEndpoint) -> Option<&Arc<UpstreamTls>> {
        if self.tls_matches.is_empty() {
            return self.tls_default.as_ref();
        }
        for (m, tls) in &self.tls_matches {
            if m.iter()
                .all(|(k, v)| ep.socket_match.iter().any(|(ek, ev)| ek == k && ev == v))
            {
                return tls.as_ref();
            }
        }
        self.tls_default.as_ref()
    }
}

#[derive(Debug, Clone)]
pub struct OutlierCfg {
    pub consecutive_5xx: u32,
    pub consecutive_gateway: u32,
    /// 最初に外す時間（Envoy の `base_ejection_time`、Linkerd の `min_backoff`）
    pub base_ejection: Duration,
    /// 外れているものに 1 足した割合がこれ以下のときだけ外す（%。0 は外さない。B-733）
    pub max_ejection_percent: u32,
    /// 外れているものが無ければ、上限を超えても 1 つは外す（Envoy の `always_eject_one_host`。B-733）
    pub always_eject_one: bool,
    /// Envoy の `interval`（続けて外した回数を、外していない間この時間ごとに 1 減らす。B-728）
    pub interval: Duration,
    /// 外した後の戻し方（B-728）
    pub readmit: Readmit,
}

/// 外れ値検出で外した後の戻し方（B-728）。
#[derive(Debug, Clone, PartialEq)]
pub enum Readmit {
    /// Envoy: 外す時間 = `base_ejection` × 続けて外した回数（`max_ejection` で止める）+ 0〜`jitter` のゆらぎ。時間が過ぎたら
    /// 次に選ばれたときに戻す（探りは無い）。回数は外していない間 `interval` ごとに 1 減る（次に外すときに数える）
    Envoy {
        max_ejection: Duration,
        jitter: Duration,
    },
    /// Linkerd（consecutive failure accrual）: 罰 = `base_ejection` × 2^(罰の回数)、`max_backoff` まで、罰の `jitter_ratio`
    /// 倍までのゆらぎ（足して `max_backoff` を超えない）。罰が明けたら探りの 1 要求だけを通し、成功で戻し（次の罰は最小
    /// から）、失敗で次の罰へ
    Linkerd {
        max_backoff: Duration,
        jitter_ratio: f32,
    },
}

/// 上流への TLS の設定の通し番号（プロセス全体で 1 から。使い回さない。0 は平文）。上流の接続のプールの鍵に使う。
///
/// 番地で見分けると、解放された設定の番地に置かれた別の設定が、古い条件（CA・SAN・版・自分の証明書）で張った接続を
/// 引く。複製できない型にして、2 つの設定が同じ番号を持たないようにする。
// B-1380
#[derive(Debug)]
pub struct TlsId(u64);

impl TlsId {
    /// 次の番号を採る（設定を作る時だけ。ワーカー間で共有する書き込み）
    pub fn issue() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        TlsId(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.0
    }
}

/// 上流への TLS（mTLS のクライアント側）。ALPN ごとに rustls の設定を持つ。
#[derive(Debug)]
pub struct UpstreamTls {
    pub id: TlsId,
    pub sni: String,
    pub san_matchers: Vec<SanMatcher>,
    /// xDS の ALPN（TCP の転送で使う）
    pub tcp: Arc<rustls::ClientConfig>,
    /// HTTP/1.1 の要求（Istio は `istio-http/1.1, istio, http/1.1`）
    pub h1: Arc<rustls::ClientConfig>,
    /// HTTP/2 の要求（Istio は `istio-h2, istio, h2`）
    pub h2: Arc<rustls::ClientConfig>,
    /// メッシュの mTLS（Istio の ISTIO_MUTUAL。テレメトリの connection_security_policy）
    pub mesh_mtls: bool,
    /// Linkerd の opaque transport（ALPN `transport.l5d.io/v1`。F-223）
    pub transport: Option<Arc<rustls::ClientConfig>>,
    /// 上流の ID（SAN の期待値が SPIFFE ID 1 つだけのとき。検証を通った相手はこの ID。outbound の
    /// destination_principal。Envoy は上流の証明書の URI SAN を使う）
    pub principal: Option<Arc<str>>,
    /// 上の設定（`tcp`・`h1`・`h2`・`transport`）を作ったときの信頼の世代（`identity::trust_generation`。B-705）
    pub trust_gen: u64,
    /// 信頼の世代が進んだ後の接続に使う設定（セッションの表だけを新しくした写し。その世代の最初の接続で作る。B-705）
    pub regen: arc_swap::ArcSwapOption<UpTlsConfigs>,
}

/// 信頼の世代（B-705）が進んだ後に作り直した、上流への TLS の設定の組。
#[derive(Debug)]
pub struct UpTlsConfigs {
    pub gen: u64,
    pub tcp: Arc<rustls::ClientConfig>,
    pub h1: Arc<rustls::ClientConfig>,
    pub h2: Arc<rustls::ClientConfig>,
    pub transport: Option<Arc<rustls::ClientConfig>>,
}

/// 上流への接続の使い道（どの rustls の設定を使うか）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpTlsUse {
    Tcp,
    H1,
    H2,
    /// Linkerd の opaque transport（`transport` が無ければ `tcp`。呼び手は `transport.is_some()` を確かめてから使う）
    Transport,
}

impl UpstreamTls {
    /// 接続に使う rustls の設定（B-705）。
    ///
    /// TLS のセッションの再開は証明書の検証を飛ばすので、信頼アンカーか失効リストの中身が変わった（信頼の世代が
    /// 進んだ）後の接続は、前の世代のセッションを使わない設定で張る。設定はセッションの表だけを新しくした写しで、
    /// 世代ごとに 1 回作る（その世代の最初の接続）。前の世代の接続が後から受けたチケットは、その接続の設定（前の
    /// 表）へ入るので、新しい接続では使われない（Envoy は秘密が変わると TLS のコンテキストを作り直す）。
    /// 世代が変わっていなければ、費用は世代の読み取りと比較だけ。
    #[inline]
    pub fn config(&self, u: UpTlsUse) -> Arc<rustls::ClientConfig> {
        let gen = crate::mesh::identity::trust_generation();
        if gen == self.trust_gen {
            return match u {
                UpTlsUse::Tcp => self.tcp.clone(),
                UpTlsUse::H1 => self.h1.clone(),
                UpTlsUse::H2 => self.h2.clone(),
                UpTlsUse::Transport => self.transport.as_ref().unwrap_or(&self.tcp).clone(),
            };
        }
        self.regenerated(gen, u)
    }

    #[cold]
    fn regenerated(&self, gen: u64, u: UpTlsUse) -> Arc<rustls::ClientConfig> {
        let pick = |c: &UpTlsConfigs| match u {
            UpTlsUse::Tcp => c.tcp.clone(),
            UpTlsUse::H1 => c.h1.clone(),
            UpTlsUse::H2 => c.h2.clone(),
            UpTlsUse::Transport => c.transport.as_ref().unwrap_or(&c.tcp).clone(),
        };
        if let Some(c) = &*self.regen.load() {
            if c.gen >= gen {
                return pick(c);
            }
        }
        // セッションの表だけを新しくした写し（検証器・証明書のリゾルバ・ALPN は同じ。検証器は信頼アンカーを
        // ハンドシェイクのたびに名前で引くので、新しい世代で検証する）
        let fresh_store = |c: &Arc<rustls::ClientConfig>| {
            let mut n = (**c).clone();
            n.resumption = rustls::client::Resumption::default();
            Arc::new(n)
        };
        let fresh = Arc::new(UpTlsConfigs {
            gen,
            tcp: fresh_store(&self.tcp),
            h1: fresh_store(&self.h1),
            h2: fresh_store(&self.h2),
            transport: self.transport.as_ref().map(fresh_store),
        });
        self.regen.rcu(|cur| match cur {
            Some(c) if c.gen >= gen => Some(Arc::clone(c)),
            _ => Some(Arc::clone(&fresh)),
        });
        match &*self.regen.load() {
            Some(c) => pick(c),
            None => pick(&fresh),
        }
    }
}

#[derive(Debug, Default)]
pub struct EndpointSet {
    pub endpoints: Vec<MeshEndpoint>,
    /// 健康なエンドポイントの添字（優先度 0 のうち健康なもの。全滅なら全員＝パニック）
    pub healthy: Vec<usize>,
    pub rr: AtomicUsize,
    /// `weights` の和。`healthy` の数と同じなら重みは全部等しい（単純なラウンドロビン）
    pub total_weight: u64,
    /// `healthy` と同じ並びの各エンドポイントの重みを、それらの重みの最大公約数で割ったもの（1 以上。Linkerd の宛先は
    /// 全部 10000 なので 1 になる。B-710）
    pub weights: Vec<u32>,
}

#[derive(Debug)]
pub struct MeshEndpoint {
    pub addr: SocketAddr,
    pub weight: u32,
    pub healthy: bool,
    pub priority: u32,
    pub locality: (String, String, String),
    /// `envoy.transport_socket_match` のメタデータ
    pub socket_match: Vec<(String, String)>,
    /// Istio の `istio.workload`（"name;namespace;canonical;revision;cluster"）
    pub workload: Bytes,
    /// 内部アドレス（`envoy_internal_address`）の内部リスナーの名前。`addr` はそのとき元の宛先
    /// （メタデータ `envoy.filters.listener.original_dst.local`）
    pub internal: Option<Arc<str>>,
    /// エンドポイントごとの TLS（Linkerd の `TlsIdentity`。クラスタの TLS より優先する）
    pub tls: Option<Arc<UpstreamTls>>,
    /// HTTP/1.1 の要求を HTTP/2 に昇格して送る（Linkerd の `ProtocolHint.H2`、`l5d-orig-proto`）
    pub h2_upgrade: bool,
    /// opaque transport の受け口のポート（Linkerd の `OpaqueTransport.inbound_port`。transport header を送る）
    pub tagged_port: Option<u16>,
    /// 観測のラベル（Prometheus の書式で連結済み。Linkerd の `metric_labels`）
    pub metric_labels: Option<Arc<str>>,
    /// 負荷分散・外れ値検出の状態（EDS の更新で同じアドレスのエンドポイントに引き継ぐ。F-218）
    pub state: Arc<EndpointState>,
}

/// エンドポイントの動的な状態。
#[derive(Debug, Default)]
pub struct EndpointState {
    /// 同時要求数（LEAST_REQUEST）
    pub active: AtomicUsize,
    /// 外れ値検出の続けての失敗の数（成功した要求は、0 でないときだけ 0 を書く）
    pub consecutive_5xx: AtomicUsize,
    /// 外れの 1 語（`httpcore::now_ms` のミリ秒。B-728）: 0 = 外していない（戻した）、`> 今` = 外している、
    /// `0 < v ≤ 今` = 時間が過ぎた（Envoy は次に選ばれたときに 0 へ戻す。Linkerd は次に選んだ要求が探り）。最下位のビットが
    /// 1 なら Linkerd の探りの最中（値は探りの期限）、0 なら罰。外していないエンドポイントの選択は、この 1 回の読みと 0 との
    /// 比べだけ
    pub ejected_until_ms: AtomicU64,
    /// 続けて外した回数（Envoy: 外す時間の倍数。戻した後に `interval` ごとに減る。Linkerd: 続けての罰の回数。戻した後の
    /// 最初の罰で 1 から数え直す）
    pub ejections: AtomicU32,
    /// 罰を始めた通しの回数（Linkerd の探りが、どの罰の後の探りかを見分ける印。期限を過ぎてから届いた前の罰の探りの結果で、
    /// 後の罰の探りを決めない）
    pub penalties: AtomicU32,
    /// 戻した時刻（外す時間の過ぎた時刻。Envoy の回数の減りを次に外すときに数える。0 は戻したことが無い）
    pub readmitted_ms: AtomicU64,
}

impl MeshEndpoint {
    pub fn new(addr: SocketAddr) -> Self {
        MeshEndpoint {
            addr,
            weight: 1,
            healthy: true,
            priority: 0,
            locality: Default::default(),
            socket_match: Vec::new(),
            workload: Bytes::new(),
            internal: None,
            tls: None,
            h2_upgrade: false,
            tagged_port: None,
            metric_labels: None,
            state: Arc::new(EndpointState::default()),
        }
    }

    pub fn is_ejected(&self, now_ms: u64) -> bool {
        self.state.ejected_until_ms.load(Ordering::Relaxed) > now_ms
    }
}

impl EndpointSet {
    pub fn new(endpoints: Vec<MeshEndpoint>) -> Self {
        let mut healthy: Vec<usize> = endpoints
            .iter()
            .enumerate()
            .filter(|(_, e)| e.healthy && e.priority == 0)
            .map(|(i, _)| i)
            .collect();
        if healthy.is_empty() {
            // 優先度 0 が全滅なら、健康な次の優先度を使う
            let min_prio = endpoints
                .iter()
                .filter(|e| e.healthy)
                .map(|e| e.priority)
                .min();
            if let Some(p) = min_prio {
                healthy = endpoints
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.healthy && e.priority == p)
                    .map(|(i, _)| i)
                    .collect();
            }
        }
        if healthy.is_empty() {
            // パニックモード（全員を対象にする。Envoy の healthy_panic_threshold）
            healthy = (0..endpoints.len()).collect();
        }
        // 重みを最大公約数で割る（等しい重み〈Linkerd の 10000 ずつ〉は重みの無い場合と同じになる。B-710）
        let g = healthy
            .iter()
            .fold(0u32, |g, &i| gcd(g, endpoints[i].weight.max(1)))
            .max(1);
        let weights: Vec<u32> = healthy
            .iter()
            .map(|&i| endpoints[i].weight.max(1) / g)
            .collect();
        let total_weight = weights.iter().map(|&w| w as u64).sum();
        EndpointSet {
            endpoints,
            healthy,
            rr: AtomicUsize::new(0),
            total_weight,
            weights,
        }
    }

    /// 前の集合から、同じアドレスのエンドポイントの状態（同時要求数・外れ値検出）とラウンドロビンの位置を
    /// 引き継ぐ（Envoy も EDS の更新でホストの状態を保つ。処理中の要求は共有した状態を減らす）。
    pub fn carry_from(mut self, prev: &EndpointSet) -> Self {
        if prev.endpoints.is_empty() {
            return self;
        }
        let old: HashMap<(SocketAddr, bool), &Arc<EndpointState>> = prev
            .endpoints
            .iter()
            .map(|e| ((e.addr, e.internal.is_some()), &e.state))
            .collect();
        for e in &mut self.endpoints {
            if let Some(s) = old.get(&(e.addr, e.internal.is_some())) {
                e.state = Arc::clone(s);
            }
        }
        self.rr = AtomicUsize::new(prev.rr.load(Ordering::Relaxed));
        self
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl ClusterSlot {
    /// エンドポイントの集合を差し替える（状態は同じアドレスに引き継ぐ）。
    pub fn replace_endpoints(&self, set: EndpointSet) -> Arc<EndpointSet> {
        let set = Arc::new(set.carry_from(&self.endpoints.load()));
        self.endpoints.store(set.clone());
        set
    }
}
