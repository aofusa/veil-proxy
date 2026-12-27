//! HTTP Context for Proxy-Wasm
//!
//! Holds the state for a single HTTP request/response processing.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;

use super::capabilities::ModuleCapabilities;
use super::types::{HttpCallResponse, LocalResponse, Metric, PendingHttpCall};

/// ボディの Copy-on-Write バッファ（F-61）
///
/// ホスト側からは参照カウント共有の `Bytes` をゼロコピーで受け取り（`Shared`）、
/// WASM モジュールがボディを書き換えた時のみ所有 `Vec<u8>` へ昇格する（`Owned`）。
/// 読み取りのみのモジュール（大多数）ではボディの deep copy が一切発生しない。
pub enum BodyBuffer {
    /// ホストと共有する不変ボディ（読み取り専用、O(1) クローン）
    Shared(Bytes),
    /// モジュールが書き換えた後の所有ボディ
    Owned(Vec<u8>),
}

impl BodyBuffer {
    /// 空のバッファ
    pub fn empty() -> Self {
        BodyBuffer::Shared(Bytes::new())
    }

    /// バイトスライスとして参照
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            BodyBuffer::Shared(b) => b,
            BodyBuffer::Owned(v) => v,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    /// 可変参照を取得する（CoW: `Shared` は初回書き込み時のみコピーして `Owned` へ昇格）
    pub fn to_mut(&mut self) -> &mut Vec<u8> {
        if let BodyBuffer::Shared(b) = self {
            *self = BodyBuffer::Owned(b.to_vec());
        }
        match self {
            BodyBuffer::Owned(v) => v,
            BodyBuffer::Shared(_) => unreachable!("converted to Owned above"),
        }
    }

    /// `Bytes` として共有取得（`Shared` は O(1)、`Owned` はコピー。
    /// `Owned` になるのはモジュールが書き換えた後のみで稀）
    pub fn share(&self) -> Bytes {
        match self {
            BodyBuffer::Shared(b) => b.clone(),
            BodyBuffer::Owned(v) => Bytes::copy_from_slice(v),
        }
    }

    /// `Bytes` へ変換（`Shared` はそのまま、`Owned` はムーブ。いずれもコピーなし）
    pub fn into_bytes(self) -> Bytes {
        match self {
            BodyBuffer::Shared(b) => b,
            BodyBuffer::Owned(v) => Bytes::from(v),
        }
    }
}

impl Default for BodyBuffer {
    fn default() -> Self {
        Self::empty()
    }
}

/// 起動時に読んだファイル（名前 → 中身。F-271）
pub type PluginData = Arc<HashMap<String, Arc<[u8]>>>;

/// 空の `Arc<str>`（コンテキストを作るたびに確保しない。B-175）
fn empty_str() -> Arc<str> {
    static EMPTY: std::sync::OnceLock<Arc<str>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Arc::from("")).clone()
}

/// このスレッドの空の `Arc<str>`（要求の終わりに context を空へ戻すときに使う。[`empty_str`] はプロセスで 1 つなので、
/// 要求ごとに全ワーカーが同じ参照カウントを上げ下げする。F-318）
fn local_empty_str() -> Arc<str> {
    thread_local! {
        static EMPTY: Arc<str> = Arc::from("");
    }
    // スレッドの終わり（スレッドローカルの破棄の後）は共有のもの
    EMPTY.try_with(Arc::clone).unwrap_or_else(|_| empty_str())
}

/// 空の [`PluginData`]（共有。要求ごとに確保しない）
pub fn empty_plugin_data() -> PluginData {
    static EMPTY: std::sync::OnceLock<PluginData> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(HashMap::new())).clone()
}

/// ゲストに見せる要求の属性のうち、パス・メソッド・ヘッダの他のもの（B-408）。
///
/// `:authority`・`:scheme` の疑似ヘッダと `request.host`・`request.scheme`・`request.protocol`・`request.time` の
/// プロパティになる。要求ごとの [`super::RequestSessions`] に置き、要求のすべての段の context へ写す。
///
/// 接続の属性（B-562）は、ルートのモジュールのどれかが読める群（[`Self::attrs`]・[`super::attr_group`]）にあるときだけ
/// プロトコルの側が入れる（無ければ `conn` は `None`。どのモジュールも読めない〈読めないプロパティは値が無い〉）。接続の
/// 両端は接続ごとに 1 つの [`ConnAddrs`] を参照で持ち、要求ごとに写さない。大きさ（B-563）と応答の出どころ（B-564）は
/// ここに持たず、群のあるルートでだけ段の始まりに context の [`HttpContext::request_sizes`]・
/// [`HttpContext::code_details`] へ置く（群の無いルートの要求の属性は前と同じ大きさで、段ごとの写しも前と同じ）
#[derive(Clone)]
pub struct RequestInfo {
    /// `:authority`（HTTP/1.1 は `Host`）
    pub authority: std::sync::Arc<str>,
    /// `http` か `https`
    pub scheme: &'static str,
    /// `HTTP/1.0`・`HTTP/1.1`・`HTTP/2`・`HTTP/3`
    pub protocol: &'static str,
    /// 要求の開始時刻（`request.time`。読むときに壁時計へ直す。F-338）。プロトコルの側が持っている開始時刻をそのまま入れ、
    /// このために時刻を読まない（HTTP/2・HTTP/3 は要求のタスクの開始時刻、HTTP/1.1 と拡張 CONNECT のトンネルは実行器の
    /// 粗い時計〈`runtime::time::coarse_now`〉）
    pub start: std::time::Instant,
    /// 下流の接続の両端（`source.*`・`destination.*`。B-562）。ルートのモジュールのどれかが `source.*` か
    /// `destination.*` を読めるときだけ `Some`（接続ごとに 1 つ作ったものの参照）
    pub conn: Option<std::sync::Arc<ConnAddrs>>,
    /// ルートのモジュールのどれかが読める属性の群（[`super::attr_group`]。プロトコルの側が要求の並びから写す）。
    /// 大きさ・応答の出どころのプロパティは、この群があるときだけ context の値を読む
    pub attrs: u8,
}

/// 要求の大きさ（B-563。`request.size`・`request.total_size`）。
///
/// Envoy と同じく、本文のバイト数は「その段までに受けた分」（`StreamInfo::bytesReceived`）: 要求ヘッダの段は 0、要求本文の段は
/// その段が受けた分、その後の段（要求トレーラ・応答・ログ）は本文の全体。`request.size` は `Content-Length` があればその値、
/// 無ければ受けた分
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct RequestSizes {
    /// 要求ヘッダの大きさ（`request.total_size`。名前と値の長さの和。擬似ヘッダ〈HTTP/1.1 は要求の行と `Host` から作るもの〉を
    /// 含む。Envoy の `HeaderMap::byteSize`）
    pub header: u32,
    /// 要求の `Content-Length` の値（`request.size`。無い・0 なら 0 で、受けた分を見せる。0 の本文は受けた分も 0）
    pub content_length: u64,
    /// 本文の全体のバイト数（プロトコルが要求の入口で知っているもの。HTTP/1.1 は `Content-Length`、HTTP/2・HTTP/3 は受け終えた
    /// 本文。分からなければ〈HTTP/1.1 の chunked〉0 で、本文の段が数えた分だけになる）
    pub body: u64,
    /// 受けた本文のバイト数（Envoy の `bytesReceived`）。要求の並びでは本文の段が数えたもの、context ではその段から見える値
    /// （[`crate::wasm::RequestSessions`] が段の始まりに決める）
    pub received: u64,
}

impl RequestSizes {
    /// 要求の本文を受け終えた後の段の値（受けた分と、プロトコルが知っている本文の全体の大きい方）
    #[inline]
    pub(crate) fn finished(mut self) -> Self {
        self.received = self.received.max(self.body);
        self
    }
}

/// 下流の接続の両端のアドレス（Proxy-Wasm の `source.*`・`destination.*`。B-562）。
///
/// 接続ごとに、その接続で `source.*` か `destination.*` を読めるモジュールのルートの要求が最初に来たときに 1 つ作り、
/// 要求の属性（[`RequestInfo::conn`]）は参照を持つ（要求ごとにアドレスを写さない）。L4 のネットワークフィルタは接続ごとに
/// 1 つ作る（[`HttpContext::network_conn`]）。
///
/// IP のアドレスは Envoy と同じく IPv4 射影の IPv6 アドレス（`::ffff:a.b.c.d`。`[::]` で待ち受けたリスナーが IPv4 の
/// クライアントから受けた接続）を IPv4 にする（[`Self::new`]）。Unix ドメインソケットの接続は Envoy の pipe と同じく、
/// 両端ともリスナーのソケットの名前（[`Self::pipe`]）
#[derive(Debug)]
pub struct ConnAddrs {
    /// 接続の相手（受け付けたときのもの。読むときにスタックで `ip:port` にする）
    pub peer: std::net::SocketAddr,
    /// 接続の自分の側。分からない・読んでいなければ `None`（HTTP/1.1・HTTP/2 は `destination.*` を読めるモジュールの
    /// ルートの要求が来たときに接続ごとに 1 回だけ `getsockname` する。HTTP/3 はワーカーが受けているソケットのアドレス）
    pub local: Option<std::net::SocketAddr>,
    /// 自分の側を読んだ（読んでいなければ、`destination.*` を読めるモジュールのルートの要求が来たときに読んで作り直す）
    pub local_read: bool,
    /// Unix ドメインソケットの接続のとき、リスナーのソケットの名前（パス。抽象名前空間は NUL を `@` にしたもの）。`Some` なら
    /// `source.address`・`destination.address` はどちらもこの値で、ポートは無い（Envoy v1.36.0 の `PipeInstance`。相手の
    /// 名前は `getpeername` で分からないので、Envoy も自分の側の名前〈`getsockname`〉を相手のアドレスにする:
    /// `IoSocketHandleBaseImpl::peerAddress`・`TcpListenerImpl::onSocketEvent`）
    pub pipe: Option<Arc<[u8]>>,
}

impl ConnAddrs {
    /// IP の接続の両端。IPv4 射影の IPv6 アドレスは IPv4 にする（Envoy v1.36.0 の `addressFromSockAddr` が受け付けた接続の
    /// 相手と自分の側に `v6only = false` で行うのと同じ。`[::]` のリスナーに IPv4 のクライアントが繋ぐと、両端が
    /// `::ffff:a.b.c.d` で届く）。IPv6 のスコープ ID は残す
    pub fn new(
        peer: std::net::SocketAddr,
        local: Option<std::net::SocketAddr>,
        local_read: bool,
    ) -> Self {
        Self {
            peer: canonical_addr(peer),
            local: local.map(canonical_addr),
            local_read,
            pipe: None,
        }
    }

    /// 受け付けた接続（`fd`）の両端（B-562）。`local` なら自分の側を `getsockname` で読む。相手のポートが 0 なら（Unix
    /// ドメインソケットのリスナーが受けた接続の仮の値〈`127.0.0.1:0`〉。TCP・QUIC の相手のポートは 0 にならない）自分の側の
    /// 名前を読み、Unix ドメインソケットならその名前を両端にする（族を見てから変換するので、文字列を作るのは名前のときだけ）。
    /// `fd` が無い（接続を終えた後）・読めないときは自分の側が無い
    pub(crate) fn accepted(
        peer: std::net::SocketAddr,
        fd: Option<crate::runtime::handle::RawFd>,
        local: bool,
    ) -> Self {
        if local || peer.port() == 0 {
            if let Some(fd) = fd {
                match crate::runtime::tcp::socket_local_name(fd) {
                    Ok(crate::runtime::handle::LocalName::Inet(a)) => {
                        return Self::new(peer, Some(a), true)
                    }
                    Ok(crate::runtime::handle::LocalName::Unix { path, len }) => {
                        return Self {
                            peer,
                            local: None,
                            local_read: true,
                            pipe: Some(pipe_name(&path[..len.min(path.len())])),
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        Self::new(peer, None, local)
    }
}

/// IPv4 射影の IPv6 アドレス（`::ffff:a.b.c.d`）を IPv4 にする（それ以外はそのまま。IPv4 互換の `::a.b.c.d` は変えない。
/// Envoy の `IN6_IS_ADDR_V4MAPPED` と同じ）
pub(crate) fn canonical_addr(a: std::net::SocketAddr) -> std::net::SocketAddr {
    match a {
        std::net::SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => std::net::SocketAddr::new(v4.into(), v6.port()),
            None => a,
        },
        v4 => v4,
    }
}

/// `getsockname` の `sun_path`（[`crate::runtime::handle::LocalName::Unix`]）を Envoy の pipe の名前にする（Envoy v1.36.0 の
/// `PipeInstance::initHelper`）: パス名は最初の NUL まで、抽象名前空間（先頭が NUL）は長さ全部で、NUL をすべて `@` にする
pub(crate) fn pipe_name(path: &[u8]) -> Arc<[u8]> {
    if path.first() == Some(&0) {
        return path
            .iter()
            .map(|&c| if c == 0 { b'@' } else { c })
            .collect::<Vec<u8>>()
            .into();
    }
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    Arc::from(&path[..end])
}

/// 本文の段の要求ヘッダの表と、上流へ送る表（F-330: 本文の段に写さずに見せる）
pub(crate) enum UpstreamRequestHeaders {
    /// 上流へ送る表は context の外にある（本文の段の外）
    Elsewhere,
    /// context の `request_headers` が上流へ送る表そのもの（本文の段で、ゲストはまだ書き換えていない）
    InContext,
    /// ゲストが本文の段で最初に書き換える前の表（上流へはこちらを送る。本文の段の書き換えは上流へ届かない）
    Saved(Vec<(Vec<u8>, Vec<u8>)>),
}

/// 枠付けと接続のヘッダか（B-746。大文字小文字を区別しない）: `content-length`・`transfer-encoding`・`connection`・
/// `keep-alive`・`proxy-connection`・`upgrade`・`trailer`・`te`。転送する要求・応答ではホストが決め、フィルタの値は届けない。
/// ホスト関数の書き込みのたびに見るので、先に長さで分ける（ふつうの名前は長さの分岐 1 つで抜ける）
#[inline]
pub(crate) fn is_framing_name(name: &[u8]) -> bool {
    match name.len() {
        2 => name.eq_ignore_ascii_case(b"te"),
        7 => name.eq_ignore_ascii_case(b"upgrade") || name.eq_ignore_ascii_case(b"trailer"),
        10 => name.eq_ignore_ascii_case(b"connection") || name.eq_ignore_ascii_case(b"keep-alive"),
        14 => name.eq_ignore_ascii_case(b"content-length"),
        16 => name.eq_ignore_ascii_case(b"proxy-connection"),
        17 => name.eq_ignore_ascii_case(b"transfer-encoding"),
        _ => false,
    }
}

/// フィルタが枠付け・接続のヘッダ（[`is_framing_name`]）に触れる前の行の控え（B-746）。
///
/// ヘッダの表へ書くホスト関数が、対象の名前に最初に触れたときだけ作る（触れない要求は確保も走査もしない）。段の中では
/// フィルタが書いた値が表にあり（SDK のフィルタはそのまま動く）、エンジンが表を取り戻すところ
/// （[`HttpContext::take_request_headers`]・[`HttpContext::take_response_headers`]）で元の行に戻す。書き手はどのプロトコルでも
/// 元の行と本文の区切りから枠付けを決めるので、フィルタの値で食い違うことがない
#[derive(Default)]
pub(crate) struct SavedFraming {
    /// 要求ヘッダの表の元の行（触れていなければ `None`）
    request: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    /// 応答ヘッダの表の元の行（触れていなければ `None`）
    response: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    /// フィルタが応答ヘッダの表に `connection: close` を書いた（応答の後に閉じる求め）
    close: bool,
}

/// ヘッダの表のうち枠付け・接続の行の写し
fn framing_rows(table: &[(Vec<u8>, Vec<u8>)]) -> Vec<(Vec<u8>, Vec<u8>)> {
    table
        .iter()
        .filter(|(k, _)| is_framing_name(k))
        .cloned()
        .collect()
}

/// 2 つの表の枠付け・接続の行（名前と値の並び）が同じか（写さない）
fn same_framing_rows(a: &[(Vec<u8>, Vec<u8>)], b: &[(Vec<u8>, Vec<u8>)]) -> bool {
    a.iter()
        .filter(|(k, _)| is_framing_name(k))
        .eq(b.iter().filter(|(k, _)| is_framing_name(k)))
}

/// 枠付け・接続のヘッダへの 1 つの書き込み（[`HttpContext::note_response_framing`]）
#[derive(Clone, Copy)]
pub(crate) enum FramingWrite<'a> {
    /// 行を足す
    Add(&'a [u8]),
    /// その名前の行を全部この値の 1 行にする
    Replace(&'a [u8]),
    /// その名前の行を全部消す
    Remove,
}

/// [`HttpContext::reset_values`] で残すもの（モジュールのものはいつも残す）
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// 何も残さない（要求の終わり。[`HttpContext::recycle`]）
    Nothing,
    /// context の ID・要求の属性・メソッドとパス（[`HttpContext::enter_log`]）
    RequestLine,
    /// それとクライアントの IP（[`HttpContext::enter_request_body`]）
    RequestLineAndClient,
}

/// HTTP context for a single request
pub struct HttpContext {
    // === Context IDs ===
    /// Unique context ID
    pub context_id: i32,
    /// Root context ID
    pub root_context_id: i32,

    // === Request ===
    /// Request headers (binary)。ホスト関数が書き換えるときは `request_headers_mut`・`replace_request_headers` を
    /// 通す（本文の段は上流へ送る表を見せている）
    pub request_headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// 本文の段で `request_headers` が上流へ送る表か（F-330。[`UpstreamRequestHeaders`]）
    pub(crate) upstream_request_headers: UpstreamRequestHeaders,
    /// The rows a filter's framing or connection header writes replaced (`None`: the filter has not touched them)
    // B-746: 表を取り戻すとき・表を置き直すとき・context を空へ戻すときに必ず捨てる（残すと、使い回す context で次の要求に
    // 前の要求の行が見える）
    framing: Option<Box<SavedFraming>>,
    /// Request body（F-61: CoW バッファ。共有 Bytes で受け取り書き換え時のみ所有化）
    pub request_body: BodyBuffer,
    /// Request trailers (binary)
    pub request_trailers: Vec<(Vec<u8>, Vec<u8>)>,
    /// Request path
    pub request_path: std::sync::Arc<str>,
    /// Request method
    pub request_method: std::sync::Arc<str>,
    /// Request query string
    pub request_query: String,
    /// `:authority`・`:scheme`・プロトコル（B-408。無ければ `Host` ヘッダ・`https`・`HTTP/1.1`）。
    /// `Some` の context では、ホストが要求・応答ヘッダの表の疑似ヘッダを context から作り、ゲストには書き換えさせない。
    /// `None`（メッシュのデータプレーン）は呼び出し元が表に入れた疑似ヘッダをそのまま見せ、書き換えも受け取る
    pub request_info: Option<RequestInfo>,
    /// Is request body complete
    pub request_body_complete: bool,

    // === Response ===
    /// Response status code
    pub response_status: u16,
    /// Status of the response to the client, for `response.code` after the response-headers phase (0: none yet)
    // F-336: 応答ヘッダの段・ログの段は `response_status`（応答ヘッダの表の `:status` にもなる）。応答本文の段等は表に
    // `:status` を見せず（Envoy と同じ）、`response.code` だけをこれで見せる（要求の並びから。`set_request_attrs`）
    pub response_code: u16,
    /// Response headers (binary)
    pub response_headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// Response body（F-61: CoW バッファ）
    pub response_body: BodyBuffer,
    /// Response trailers (binary)
    pub response_trailers: Vec<(Vec<u8>, Vec<u8>)>,
    /// Is response body complete
    pub response_body_complete: bool,

    // === Metadata ===
    /// Client IP address
    pub client_ip: std::sync::Arc<str>,
    /// Plugin name
    pub plugin_name: Arc<str>,
    /// Proxy-Wasm の root_id（設定されたモジュールのみ。F-222。無いときのプロパティは空の文字列。B-1008）
    pub plugin_root_id: Option<Arc<str>>,
    /// Plugin configuration（ルート単位で実効値が解決されている場合はその値。F-148）
    pub plugin_configuration: Arc<[u8]>,
    /// VM configuration
    pub vm_configuration: Arc<[u8]>,
    /// 起動時に読んだファイル（`[[wasm.modules]] data_files`。プロパティ `plugin_data.<名前>`。F-271）
    pub plugin_data: PluginData,

    // === Modification Flags ===
    /// Request headers modified
    pub request_headers_modified: bool,
    /// Request body modified
    pub request_body_modified: bool,
    /// ゲストが要求のパス・メソッドを書き換えた（`proxy_set_property` の `request.path`・`request.method`。F-329: 要求の段を
    /// 続けて呼ばない）
    pub request_line_overridden: bool,
    /// Response headers modified
    pub response_headers_modified: bool,
    /// Response body modified
    pub response_body_modified: bool,

    // === Local Response ===
    /// Local response to send (if set)
    pub local_response: Option<LocalResponse>,
    /// Response code details of the request (`response.code_details`; `None`: no response yet)
    // B-564: 応答の出どころを読めるルート（要求の属性の群。要求の属性の無い context は常に）でだけ、段の始まりに要求の並び
    // （`RequestSessions`）から置き直す（`FilterEngine::set_request_attrs`。要求の並びの無い context は段の始まりに空にする）。
    // フィルタの `proxy_send_local_response` はこの context に置き（ローカル応答の値には持たない）、エンジンがローカル応答を
    // 取り出すところで要求の並びへ渡す。`reset_values` は戻さない: 群の無いルートでは置かず、読むときに群を見る
    // （`get_property_value`）ので、前の要求の値は見えない
    pub code_details: Option<super::types::CodeDetails>,
    /// Request sizes (`request.size`, `request.total_size`)
    // B-563: 大きさを読めるルートでだけ段の始まりに要求の並びから置き直す（`code_details` と同じく戻さず、読むときに群を見る）。
    // 要求ヘッダの段から続けて呼ぶ本文の段・ログの段（F-329）は context を開き直さないので、その段の入口で足す
    // （`enter_request_body`・`finish_request_sizes`）
    pub request_sizes: RequestSizes,
    /// The log phase (`proxy_on_log`) is running: the header and trailer maps are read-only
    // F-336: Envoy と同じく、ログの段のヘッダ・トレーラの表への書き込みは `BadArgument`（貸したローカル応答のヘッダを
    // 書き換えさせない）
    pub log_phase: bool,

    // === Network Filter (L4, F-133) ===
    /// Downstream (client → proxy) connection data（`BufferType::DownstreamData=2`）。
    /// HTTP コンテキストでは未使用（空のまま = 追加コストなし）。
    pub downstream_data: BodyBuffer,
    /// Downstream data がモジュールにより書き換えられたか。
    pub downstream_data_modified: bool,
    /// Upstream (proxy → backend) connection data（`BufferType::UpstreamData=3`）。
    pub upstream_data: BodyBuffer,
    /// Upstream data がモジュールにより書き換えられたか。
    pub upstream_data_modified: bool,
    /// 下流の接続の両端（`source.*`・`destination.*`。network filter 専用。B-562）。L4 のリスナーのモジュールのどれかが
    /// `source.*` か `destination.*` を読めるときだけ、接続ごとに 1 つ作ったものを置く。HTTP の context は置かない（要求の
    /// 属性の [`RequestInfo::conn`] を読む）
    pub network_conn: Option<Arc<ConnAddrs>>,
    /// `proxy_close_stream` が呼ばれ、接続クローズが要求されたか（network filter 専用。
    /// Proxy-Wasm ABI の Action には Close が無いため、host 関数呼び出しで検知する）。
    pub close_requested: bool,
    /// `proxy_continue_stream` が呼ばれたか（B-320: Pause したフィルタが `http_call` の応答で再開を
    /// 決めたかを見る。`settle` が呼ぶ前に倒す）
    pub stream_resumed: bool,

    // === HTTP Calls ===
    /// Pending HTTP calls
    pub pending_http_calls: HashMap<u32, PendingHttpCall>,
    /// ゲストの `proxy_http_call` を、誰が・いつ行うか（B-959・B-966。[`Self::add_http_call`]）
    pub(crate) http_calls: HttpCalls,
    /// コールバックを 1 つ届けるためだけに起こしたインスタンス・起動時の検査の、起動の間だけ真: ゲストの外への呼び出し
    /// （`proxy_http_call`・gRPC）は OK と ID を返すだけで送らない（B-966。起動のたびに呼び出しを出すモジュールで、応答を
    /// 届けるための起動がまた呼び出しを出し、終わらずに増え続けた）
    pub(crate) discard_calls: bool,
    /// [`Self::discard_calls`] の間に捨てた・使い回すインスタンスの root のコールバックがもう渡した（[`HttpCalls::Root`]）
    /// `http_call` の数。`max_http_calls` の判定には数える（[`Self::http_call_count`]。数えないと、上限を超えて出すモジュールが
    /// 検査を通り、要求の段の起動で失敗する）
    pub(crate) discarded_http_calls: usize,
    /// ワーカーが今の巡で行う呼び出し（[`Self::next_http_call_round`]。出した順の逆に並べ、末尾から取る）。まだ始めて
    /// いないものはここに残るので、段が早く終わっても・フューチャが落ちても、送る側へ移る（B-959）
    http_call_queue: Vec<PendingHttpCall>,
    /// HTTP call responses (token -> response)
    pub http_call_responses: HashMap<u32, HttpCallResponse>,
    /// Current HTTP call token being processed
    pub current_http_call_token: Option<u32>,

    // === Metrics ===
    /// Defined metrics (id -> metric)
    ///
    /// Kept for compatibility: the values of `proxy_define_metric` live as long as the instance, not the request, so the
    /// host functions do not use this table.
    pub metrics: HashMap<i32, Metric>,
    /// Next metric ID
    pub next_metric_id: i32,

    // === Shared Data ===
    /// Shared data（モジュールの表の共有。B-179: 以前は context ごとに作り、要求をまたいで共有されなかった）
    pub shared_data: Arc<super::shared_data::SharedData>,

    // === Custom Properties ===
    /// User-defined properties (set via proxy_set_property)
    pub custom_properties: HashMap<String, Vec<u8>>,

    // === Capabilities ===
    /// Module capabilities
    pub capabilities: Arc<ModuleCapabilities>,

    // === Timer ===
    /// Tick period in milliseconds (0 = disabled)
    pub tick_period_ms: u32,

    // === gRPC Calls (feature = "grpc") ===
    /// Pending gRPC calls (call_id -> (path, message, timeout_ms))
    /// F-160: message は `Bytes`。ホスト関数側で `Vec<u8>` から 1 度だけ変換した
    /// ものを保持し、ここへ入れる際の `clone()` は参照カウントのみで完結する。
    #[cfg(feature = "grpc")]
    pub pending_grpc_calls: HashMap<u32, (String, Bytes, u32)>,
    /// Cancelled gRPC call IDs
    #[cfg(feature = "grpc")]
    pub cancelled_grpc_calls: std::collections::HashSet<u32>,

    // === gRPC Streams (feature = "grpc") ===
    /// Active gRPC streams (stream_id -> GrpcStream)
    #[cfg(feature = "grpc")]
    pub pending_grpc_streams: HashMap<u32, GrpcStream>,

    // === gRPC Receive State (feature = "grpc", F-134) ===
    // `MapType::GrpcReceiveInitialMetadata`(4) / `GrpcReceiveTrailingMetadata`(5) /
    // `BufferType::GrpcReceiveBuffer`(5) のバックストア。`proxy_on_grpc_receive*`
    // コールバック実行前に engine.rs がここへ書き込み、ゲストが
    // `proxy_get_header_map_pairs`/`proxy_get_buffer_bytes` で読み出せるようにする
    // （従来は認識されない MapType/BufferType として BadArgument になっていた）。
    /// 直近の gRPC 受信初期メタデータ
    #[cfg(feature = "grpc")]
    pub grpc_receive_initial_metadata: Vec<(Vec<u8>, Vec<u8>)>,
    /// 直近の gRPC 受信メッセージ本体
    #[cfg(feature = "grpc")]
    pub grpc_receive_message: Bytes,
    /// 直近の gRPC 受信トレーリングメタデータ
    #[cfg(feature = "grpc")]
    pub grpc_receive_trailing_metadata: Vec<(Vec<u8>, Vec<u8>)>,
}

/// gRPC stream state
#[cfg(feature = "grpc")]
#[derive(Debug, Clone)]
pub struct GrpcStream {
    /// Stream ID
    pub stream_id: u32,
    /// Upstream service name
    pub upstream: String,
    /// gRPC service name
    pub service: String,
    /// gRPC method name
    pub method: String,
    /// Stream state
    pub state: GrpcStreamState,
    /// Initial metadata（直列化バイト列のまま保持。F-160）
    /// `GrpcMetadataBlob` はクレート内部専用の型のため、フィールドも
    /// `pub(crate)` にする（`GrpcStream` は crate 内でのみ組み立てられる）。
    pub(crate) initial_metadata: super::host::grpc::GrpcMetadataBlob,
}

/// gRPC stream state
#[cfg(feature = "grpc")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcStreamState {
    /// Stream is open for bidirectional communication
    Open,
    /// Client has closed their send side (half-closed)
    HalfClosed,
    /// Stream is fully closed
    Closed,
}

/// ゲストの `proxy_http_call` を、誰が・いつ行うか（[`HttpContext::add_http_call`]）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HttpCalls {
    /// すぐに tick のスレッドの登録へ入れる（ワーカーの取り出さない、要求の外のコールバックと L4）
    Direct,
    /// 使い回さないインスタンスの要求の段と、使い回すインスタンスの起動: `pending_http_calls` に溜め、段の終わりに、ワーカーが
    /// 行わなかったものを tick のスレッドの登録へ移す
    Held,
    /// 使い回すインスタンス（番号）の要求の段: 溜めるのは同じで、段の終わりに、ワーカーが行わなかったものを
    /// [`super::root::send`] へ渡す（応答はそのインスタンスの root へ届く）
    Instance(u32),
    /// 使い回すインスタンス（番号）の root のコールバック: すぐに [`super::root::send`] へ渡し、上限を超えたらゲストに失敗を返す
    Root(u32),
}

/// HTTP の呼び出しのトークン・gRPC の呼び出しとストリームの ID（1..=i32::MAX）。
///
/// B-320: プロセスで一意にする。以前はコンテキストごとに 1 から数えていて、コールバックごとに作るコンテキストの
/// 間で同じ ID になり、gRPC の実行器の表（モジュール名・ID で引く）で同じモジュールの別の要求の呼び出しへ
/// 送ったり、取り消したり、置き換えたりできた（F48）
fn next_unique_id() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % (i32::MAX as u32) + 1
}

/// 要求の段の途中で context が捨てられる道（インスタンスを作る途中の失敗・捨てるインスタンス・準備の失敗・
/// フューチャが落ちた）の全部で、始めていない呼び出しを、送る側へ移す（B-959）。使い回すインスタンスは、返すときの
/// `recycle` で移す
impl Drop for HttpContext {
    fn drop(&mut self) {
        if self.http_calls != HttpCalls::Direct {
            self.flush_http_calls();
        }
    }
}

impl HttpContext {
    /// Create a new HTTP context
    ///
    /// モジュールに属さない context（試験等）。shared data は自分だけの表を作る。要求ごとの context は
    /// `for_module`（B-175: 要求ごとに作るので確保しない。権限・shared data の表は `Arc` で共有、空の文字列も共有）。
    pub fn new(context_id: i32, capabilities: impl Into<Arc<ModuleCapabilities>>) -> Self {
        Self::with_shared_data(context_id, capabilities, Arc::default())
    }

    /// モジュールの要求の context（権限と shared data の表はモジュールのものを共有する。B-179）
    pub(crate) fn for_module(context_id: i32, module: &super::registry::LoadedModule) -> Self {
        Self::with_shared_data(
            context_id,
            module.capabilities.clone(),
            module.shared_data.clone(),
        )
    }

    fn with_shared_data(
        context_id: i32,
        capabilities: impl Into<Arc<ModuleCapabilities>>,
        shared_data: Arc<super::shared_data::SharedData>,
    ) -> Self {
        let capabilities = capabilities.into();
        Self {
            context_id,
            root_context_id: 0,
            request_headers: Vec::new(),
            upstream_request_headers: UpstreamRequestHeaders::Elsewhere,
            framing: None,
            request_body: BodyBuffer::empty(),
            request_trailers: Vec::new(),
            request_path: empty_str(),
            request_method: empty_str(),
            request_query: String::new(),
            request_info: None,
            request_body_complete: false,
            response_status: 0,
            response_code: 0,
            response_headers: Vec::new(),
            response_body: BodyBuffer::empty(),
            response_trailers: Vec::new(),
            response_body_complete: false,
            client_ip: empty_str(),
            plugin_name: empty_str(),
            plugin_root_id: None,
            plugin_configuration: crate::wasm_plugin_config::empty_configuration(),
            vm_configuration: crate::wasm_plugin_config::empty_configuration(),
            plugin_data: empty_plugin_data(),
            request_headers_modified: false,
            request_body_modified: false,
            request_line_overridden: false,
            response_headers_modified: false,
            response_body_modified: false,
            local_response: None,
            code_details: None,
            request_sizes: RequestSizes::default(),
            log_phase: false,
            downstream_data: BodyBuffer::empty(),
            downstream_data_modified: false,
            upstream_data: BodyBuffer::empty(),
            upstream_data_modified: false,
            network_conn: None,
            close_requested: false,
            stream_resumed: false,
            pending_http_calls: HashMap::new(),
            http_calls: HttpCalls::Direct,
            discard_calls: false,
            discarded_http_calls: 0,
            http_call_queue: Vec::new(),
            http_call_responses: HashMap::new(),
            current_http_call_token: None,
            metrics: HashMap::new(),
            next_metric_id: 1,
            shared_data,
            custom_properties: HashMap::new(),
            capabilities,
            tick_period_ms: 0,
            #[cfg(feature = "grpc")]
            pending_grpc_calls: HashMap::new(),
            #[cfg(feature = "grpc")]
            cancelled_grpc_calls: std::collections::HashSet::new(),
            #[cfg(feature = "grpc")]
            pending_grpc_streams: HashMap::new(),
            #[cfg(feature = "grpc")]
            grpc_receive_initial_metadata: Vec::new(),
            #[cfg(feature = "grpc")]
            grpc_receive_message: Bytes::new(),
            #[cfg(feature = "grpc")]
            grpc_receive_trailing_metadata: Vec::new(),
        }
    }

    /// 要求の終わりに、モジュールのもの（権限・shared data・プラグインの名前・ルート ID・設定・VM の設定・ファイル）を
    /// 残して、[`Self::for_module`] で作ったときと同じ空の状態へ戻す（F-318）。
    ///
    /// 使い回すインスタンスの context を要求ごとに作り直すと、モジュールの `Arc` を全部複製し直して捨てる（全ワーカーが
    /// 同じ行へ書く）。
    pub(crate) fn recycle(&mut self) {
        self.reset_values(Keep::Nothing);
    }

    /// 同じモジュールの、空の context（モジュールのものだけを共有する。F-425）
    pub(crate) fn empty_like(&self) -> Self {
        let mut ctx = Self::with_shared_data(
            // root
            1,
            Arc::clone(&self.capabilities),
            Arc::clone(&self.shared_data),
        );
        ctx.plugin_name = Arc::clone(&self.plugin_name);
        ctx.plugin_root_id = self.plugin_root_id.clone();
        ctx.plugin_configuration = Arc::clone(&self.plugin_configuration);
        ctx.vm_configuration = Arc::clone(&self.vm_configuration);
        ctx.plugin_data = self.plugin_data.clone();
        ctx.http_calls = self.http_calls;
        ctx
    }

    /// 要求の状態を、同じモジュールの別の context（[`Self::empty_like`]）と入れ替える（F-425。`http_call` を待つ間、
    /// インスタンスを返す要求の状態を取り出す・戻す。モジュールのものは両方が同じものを共有している）
    pub(crate) fn swap_request(&mut self, other: &mut Self) {
        std::mem::swap(self, other);
    }

    /// モジュールのものと `keep` のものを残して空の状態へ戻す（[`Self::recycle`]・[`Self::enter_log`]・
    /// [`Self::enter_request_body`]）。全フィールドを列挙する（足したフィールドを戻し忘れたらコンパイルで分かる）。
    ///
    /// F-331: 残すものは触らない（以前は要求の段の値を残すときも、メソッド・パスを空の文字列と入れ替えてから全部を戻し、
    /// 元へ戻していた。入れ替えのたびに参照カウントの加算・減算になる）。空の文字列はもう空なら置き直さない
    fn reset_values(&mut self, keep: Keep) {
        self.flush_http_calls();
        let HttpContext {
            context_id,
            root_context_id,
            request_headers,
            upstream_request_headers,
            framing,
            request_body,
            request_trailers,
            request_path,
            request_method,
            request_query,
            request_info,
            request_body_complete,
            response_status,
            response_code,
            response_headers,
            response_body,
            response_trailers,
            response_body_complete,
            client_ip,
            plugin_name: _,
            plugin_root_id: _,
            plugin_configuration: _,
            vm_configuration: _,
            plugin_data: _,
            request_headers_modified,
            request_body_modified,
            request_line_overridden,
            response_headers_modified,
            response_body_modified,
            local_response,
            // B-563・B-564: 戻さない（群のあるルートでだけ段の始まりに置き直し、読むときに群を見る。フィールドの説明）
            code_details: _,
            request_sizes: _,
            log_phase,
            downstream_data,
            downstream_data_modified,
            upstream_data,
            upstream_data_modified,
            // L4 の context（呼び出しごとに新しいインスタンスで作る）だけが置く。HTTP の context は置かないので戻さない
            network_conn: _,
            close_requested,
            stream_resumed,
            // 上で空にした。行き先はインスタンスのもの（B-959・B-966）
            pending_http_calls: _,
            http_calls: _,
            // 要求の段では立てない・数えない（B-966。root のコールバックの後は `leave_root_callback` が戻す）
            discard_calls: _,
            discarded_http_calls: _,
            http_call_queue: _,
            http_call_responses,
            current_http_call_token,
            metrics,
            next_metric_id,
            shared_data: _,
            custom_properties,
            capabilities: _,
            tick_period_ms,
            #[cfg(feature = "grpc")]
            pending_grpc_calls,
            #[cfg(feature = "grpc")]
            cancelled_grpc_calls,
            #[cfg(feature = "grpc")]
            pending_grpc_streams,
            #[cfg(feature = "grpc")]
            grpc_receive_initial_metadata,
            #[cfg(feature = "grpc")]
            grpc_receive_message,
            #[cfg(feature = "grpc")]
            grpc_receive_trailing_metadata,
        } = self;
        let clear_str = |s: &mut Arc<str>| {
            if !s.is_empty() {
                *s = local_empty_str();
            }
        };
        if keep == Keep::Nothing {
            *context_id = 1;
            *root_context_id = 0;
            clear_str(request_path);
            clear_str(request_method);
            request_query.clear();
            *request_info = None;
        }
        if keep != Keep::RequestLineAndClient {
            clear_str(client_ip);
        }
        request_headers.clear();
        *upstream_request_headers = UpstreamRequestHeaders::Elsewhere;
        *framing = None;
        *request_body = BodyBuffer::empty();
        request_trailers.clear();
        *request_body_complete = false;
        *response_status = 0;
        *response_code = 0;
        response_headers.clear();
        *response_body = BodyBuffer::empty();
        response_trailers.clear();
        *response_body_complete = false;
        *request_headers_modified = false;
        *request_body_modified = false;
        *request_line_overridden = false;
        *response_headers_modified = false;
        *response_body_modified = false;
        *local_response = None;
        *log_phase = false;
        *downstream_data = BodyBuffer::empty();
        *downstream_data_modified = false;
        *upstream_data = BodyBuffer::empty();
        *upstream_data_modified = false;
        *close_requested = false;
        *stream_resumed = false;
        http_call_responses.clear();
        *current_http_call_token = None;
        metrics.clear();
        *next_metric_id = 1;
        custom_properties.clear();
        *tick_period_ms = 0;
        #[cfg(feature = "grpc")]
        {
            pending_grpc_calls.clear();
            cancelled_grpc_calls.clear();
            pending_grpc_streams.clear();
            grpc_receive_initial_metadata.clear();
            *grpc_receive_message = Bytes::new();
            grpc_receive_trailing_metadata.clear();
        }
    }

    /// Set request data
    ///
    /// F-43: 文字列は `Arc<str>` 共有・ヘッダは所有権ムーブで受け取り、
    /// per-module の deep copy を排除する。
    pub fn set_request(
        &mut self,
        method: std::sync::Arc<str>,
        path: std::sync::Arc<str>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        client_ip: std::sync::Arc<str>,
    ) {
        self.set_request_line(method, path);
        self.request_headers = headers;
        // B-746: 表を置く前（`proxy_on_context_create`・`proxy_on_delete`）の書き込みの控えは、この表のものではない
        self.framing = None;
        self.client_ip = client_ip;
    }

    /// メソッドとパス（クエリ文字列も）を置く
    pub fn set_request_line(&mut self, method: std::sync::Arc<str>, path: std::sync::Arc<str>) {
        // Extract query string（前の context の確保を使い回す。F-319）
        self.request_query.clear();
        if let Some(pos) = path.find('?') {
            self.request_query.push_str(&path[pos + 1..]);
        }
        self.request_method = method;
        self.request_path = path;
    }

    /// `:authority`（B-408）。要求の属性が無ければ表の `:authority`（メッシュのデータプレーンが入れる）か `Host` ヘッダ
    pub fn request_authority(&self) -> Option<&[u8]> {
        match &self.request_info {
            Some(info) => Some(info.authority.as_bytes()),
            None => self
                .request_headers
                .iter()
                .find(|(k, _)| k == b":authority")
                .or_else(|| {
                    self.request_headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(b"host"))
                })
                .map(|(_, v)| v.as_slice()),
        }
    }

    /// `:scheme`（B-408）。要求の属性が無ければ表の `:scheme` が `http` のときだけ `http`
    pub fn request_scheme(&self) -> &'static str {
        match &self.request_info {
            Some(info) => info.scheme,
            None if self
                .request_headers
                .iter()
                .any(|(k, v)| k == b":scheme" && v == b"http") =>
            {
                "http"
            }
            None => "https",
        }
    }

    /// `request.protocol`（B-408）
    pub fn request_protocol(&self) -> &'static str {
        self.request_info
            .as_ref()
            .map_or("HTTP/1.1", |i| i.protocol)
    }

    /// Set request body（F-61: 共有 `Bytes` をゼロコピーで受け取る）
    pub fn set_request_body(&mut self, body: Bytes, complete: bool) {
        self.request_body = BodyBuffer::Shared(body);
        self.request_body_complete = complete;
    }

    /// Set response data
    pub fn set_response(&mut self, status: u16, headers: Vec<(Vec<u8>, Vec<u8>)>) {
        self.response_status = status;
        self.response_headers = headers;
        // B-746: `set_request` と同じ
        self.framing = None;
    }

    /// Set response body（F-61: 共有 `Bytes` をゼロコピーで受け取る）
    pub fn set_response_body(&mut self, body: Bytes, complete: bool) {
        self.response_body = BodyBuffer::Shared(body);
        self.response_body_complete = complete;
    }

    /// Get next HTTP call token
    pub fn allocate_http_call_token(&mut self) -> u32 {
        next_unique_id()
    }

    /// ゲストの `proxy_http_call` を受ける。1 つの呼び出しは、ワーカーか tick のスレッドのどちらか一方が 1 回だけ行う
    /// （B-959）。
    ///
    /// - 要求の段（[`HttpCalls::Held`]・[`HttpCalls::Instance`]）: この context だけが持つ。Pause した段なら、ワーカーが 1 件ずつ取り出して
    ///   行う（`FilterEngine::resolve_pending_http_calls_inline`）。ワーカーが始めなかったもの（待たずに続けた段・
    ///   `on_log` で出したもの・応答のコールバックが答えを決めたかトラップした後の残り・フューチャが落ちた時の残り）は、
    ///   段の終わりか context を捨てる時に、tick のスレッドの登録へ移す（使い回すインスタンスは、同じワーカーの
    ///   [`super::root`] へ。[`Self::flush_http_calls`]）。
    /// - 使い回すインスタンスの root のコールバック（[`HttpCalls::Root`]）: すぐに同じワーカーの [`super::root`] へ渡す。
    /// - それ以外（`on_done`・tick・キューの通知・`http_call` と gRPC の応答・L4）: ワーカーは取り出さないので、すぐに
    ///   tick のスレッドの登録へ入れる。ここに残すのは数（`max_http_calls`）のため。
    /// - 起動時の検査と、コールバックのためだけに起こしたインスタンスの起動の間（[`Self::discard_calls`]）: 誰も行わない
    ///   （B-966）
    ///
    /// tick のスレッドの登録が上限に達していて入れられなければ false（B-971。呼び出しは捨てた）
    #[must_use]
    pub(crate) fn add_http_call(&mut self, call: PendingHttpCall) -> bool {
        if self.discard_calls {
            self.discarded_http_calls += 1;
            return true;
        }
        match self.http_calls {
            HttpCalls::Held | HttpCalls::Instance(_) => {}
            HttpCalls::Direct => {
                if !super::persistent_context::register_global_pending_call(
                    &self.plugin_name,
                    call.token,
                    call.clone(),
                ) {
                    return false;
                }
            }
            HttpCalls::Root(instance) => {
                let sent = super::root::send(instance, &self.plugin_name, call, true);
                self.discarded_http_calls += usize::from(sent);
                return sent;
            }
        }
        self.pending_http_calls.insert(call.token, call);
        true
    }

    /// ゲストの `proxy_set_tick_period_milliseconds`。起動の済んだ使い回すインスタンスでは、すぐに効く（B-967）。起動の間は
    /// 置くだけで、起動が済んだときに効く（使い回さないインスタンスと検査では、置くだけ）
    pub(crate) fn set_tick_period(&mut self, period_ms: u32) {
        match self.http_calls {
            HttpCalls::Instance(instance) | HttpCalls::Root(instance) => {
                super::root::set_tick_period(instance, period_ms);
            }
            HttpCalls::Direct | HttpCalls::Held => self.tick_period_ms = period_ms,
        }
    }

    /// 使い回すインスタンスの root のコールバックが済んだ
    pub(crate) fn leave_root_callback(&mut self) {
        if let HttpCalls::Root(instance) = self.http_calls {
            self.http_calls = HttpCalls::Instance(instance);
            self.discarded_http_calls = 0;
        }
    }

    /// `max_http_calls` と比べる数（溜めている呼び出しと、送らずに捨てた呼び出し）
    pub(crate) fn http_call_count(&self) -> usize {
        self.pending_http_calls.len() + self.discarded_http_calls
    }

    /// 溜めている呼び出しを、出した順に取り出す
    fn take_http_calls_in_order(&mut self) -> Vec<PendingHttpCall> {
        let mut calls: Vec<PendingHttpCall> =
            self.pending_http_calls.drain().map(|(_, c)| c).collect();
        calls.sort_unstable_by_key(|c| c.token);
        calls
    }

    /// ワーカーが次に行う巡を用意して、その数を返す（巡の中で新しく出した呼び出しは、次の巡。`max_http_calls` が数えるのは
    /// 次の巡の分だけ）
    pub(crate) fn next_http_call_round(&mut self) -> usize {
        if self.http_call_queue.is_empty() && !self.pending_http_calls.is_empty() {
            self.http_call_queue = self.take_http_calls_in_order();
            self.http_call_queue.reverse();
        }
        self.http_call_queue.len()
    }

    /// 巡の次の呼び出しを 1 件取り出す（取り出したものは、送る側へは移らない。B-959）
    pub(crate) fn take_queued_http_call(&mut self) -> Option<PendingHttpCall> {
        self.http_call_queue.pop()
    }

    /// 溜めている呼び出しを空にする。要求の段で溜めたものは、出した順に送る側へ移す（B-959。使い回すインスタンスは同じ
    /// ワーカーの [`super::root`]、ほかは tick のスレッドの登録）
    fn flush_http_calls(&mut self) {
        if self.pending_http_calls.is_empty() && self.http_call_queue.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.http_call_queue);
        let pending = self.take_http_calls_in_order();
        let calls = queued.into_iter().rev().chain(pending);
        // B-971: ゲストにはもう OK を返しているので、上限を超えた分は捨てる（数えと警告は、受ける側が出す）
        match self.http_calls {
            HttpCalls::Direct => {}
            HttpCalls::Held => {
                for call in calls {
                    let _ = super::persistent_context::register_global_pending_call(
                        &self.plugin_name,
                        call.token,
                        call,
                    );
                }
            }
            HttpCalls::Instance(instance) | HttpCalls::Root(instance) => {
                let by_root = matches!(self.http_calls, HttpCalls::Root(_));
                for call in calls {
                    let _ = super::root::send(instance, &self.plugin_name, call, by_root);
                }
            }
        }
    }

    /// 捨てるインスタンスの要求の段の終わり: ワーカーが行わなかった呼び出しを送る側へ移し、溜めるのをやめる（B-959）
    pub(crate) fn release_http_calls(&mut self) {
        self.flush_http_calls();
        self.http_calls = HttpCalls::Direct;
    }

    /// Get next metric ID
    pub fn allocate_metric_id(&mut self) -> i32 {
        let id = self.next_metric_id;
        self.next_metric_id += 1;
        id
    }

    /// Check if request headers are modified
    pub fn has_request_modifications(&self) -> bool {
        self.request_headers_modified || self.request_body_modified
    }

    /// Check if response headers are modified
    pub fn has_response_modifications(&self) -> bool {
        self.response_headers_modified || self.response_body_modified
    }

    /// Check if local response should be sent
    pub fn should_send_local_response(&self) -> bool {
        self.local_response.is_some()
    }

    /// まだ解決していない外部呼び出し（`proxy_http_call`・gRPC の呼び出しとストリーム）があるか（F-329。続けて呼ぶ段の条件）
    pub(crate) fn has_pending_calls(&self) -> bool {
        #[cfg(feature = "grpc")]
        if !self.pending_grpc_calls.is_empty() || !self.pending_grpc_streams.is_empty() {
            return true;
        }
        !self.pending_http_calls.is_empty()
    }

    /// 要求ヘッダの段に続けて呼ぶ要求本文の段の context にする（F-329）。本文の段を別に呼んでいたときと同じ見え方:
    /// ヘッダの段で置いた値は消し、要求の属性・メソッド・パス・クライアントの IP を残して、`headers`（ヘッダの段の後の
    /// ヘッダ。上流へ送るもの）と全量の本文を置く。
    ///
    /// F-330: `headers` は写さずに置く。ゲストが本文の段で書き換えるときは、最初の書き換えの前の表を取っておき、上流へは
    /// それを送る（本文の段のヘッダの書き換えは上流へ届かない。[`Self::take_upstream_request_headers`]）
    pub(crate) fn enter_request_body(&mut self, headers: Vec<(Vec<u8>, Vec<u8>)>, body: Bytes) {
        self.reset_values(Keep::RequestLineAndClient);
        self.request_headers = headers;
        self.upstream_request_headers = UpstreamRequestHeaders::InContext;
        // B-563: 要求ヘッダの段から続けて呼ぶ本文の段（F-329）は context を開き直さないので、受けた本文のバイト数をここで
        // 足す（大きさを読めるルートだけ。要求の並びには呼び出し元が足してある）
        if self
            .request_info
            .as_ref()
            .is_some_and(|i| i.attrs & super::attr_group::SIZES != 0)
        {
            self.request_sizes.received = self
                .request_sizes
                .received
                .saturating_add(body.len() as u64);
        }
        self.set_request_body(body, true);
    }

    /// 要求の本文を受け終えた後の段の大きさにする（B-563。要求の段から続けて呼ぶローカル応答のログの段。大きさを読める
    /// ルートだけ）
    pub(crate) fn finish_request_sizes(&mut self) {
        if self
            .request_info
            .as_ref()
            .is_some_and(|i| i.attrs & super::attr_group::SIZES != 0)
        {
            self.request_sizes = self.request_sizes.finished();
        }
    }

    /// ゲストが書き換える要求ヘッダの表（F-330: 本文の段で上流へ送る表を見せているなら、書き換える前に取っておく）
    pub(crate) fn request_headers_mut(&mut self) -> &mut Vec<(Vec<u8>, Vec<u8>)> {
        if matches!(
            self.upstream_request_headers,
            UpstreamRequestHeaders::InContext
        ) {
            self.upstream_request_headers =
                UpstreamRequestHeaders::Saved(self.request_headers.clone());
        }
        &mut self.request_headers
    }

    /// ゲストが要求ヘッダの表を置き換える（F-330: 本文の段で上流へ送る表を見せているなら、写さずに前の表を取っておく）
    pub(crate) fn replace_request_headers(&mut self, headers: Vec<(Vec<u8>, Vec<u8>)>) {
        let old = std::mem::replace(&mut self.request_headers, headers);
        if matches!(
            self.upstream_request_headers,
            UpstreamRequestHeaders::InContext
        ) {
            self.upstream_request_headers = UpstreamRequestHeaders::Saved(old);
        }
    }

    /// ゲストが要求ヘッダの表の枠付け・接続のヘッダに触れる前に呼ぶ（B-746。最初の 1 回だけ元の行を控える）
    #[cold]
    pub(crate) fn note_request_framing(&mut self) {
        let saved = self.framing.get_or_insert_with(Default::default);
        if saved.request.is_none() {
            saved.request = Some(framing_rows(&self.request_headers));
        }
    }

    /// ゲストが要求ヘッダの表を `new` で置き換える前に呼ぶ（B-746）。表の全部を読んで 1 つだけ変えて戻す書き方（SDK の
    /// `set_http_request_headers`）はふつう枠付けの行を変えないので、同じなら控えない（走査だけで、確保しない）
    #[inline]
    pub(crate) fn note_request_framing_table(&mut self, new: &[(Vec<u8>, Vec<u8>)]) {
        if !same_framing_rows(&self.request_headers, new) {
            self.note_request_framing();
        }
    }

    /// ゲストが応答ヘッダの表の枠付け・接続のヘッダ `name` に書く前に呼ぶ（B-746。最初の 1 回だけ元の行を控える）。
    /// `connection` の値に `close` の token があれば、応答の後に閉じる求めとして覚える
    #[cold]
    pub(crate) fn note_response_framing(&mut self, name: &[u8], write: FramingWrite<'_>) {
        let saved = self.framing.get_or_insert_with(Default::default);
        if saved.response.is_none() {
            saved.response = Some(framing_rows(&self.response_headers));
        }
        if name.eq_ignore_ascii_case(b"connection") {
            let asks = |v: &[u8]| crate::http_utils::has_token(v, b"close");
            match write {
                FramingWrite::Add(v) => saved.close |= asks(v),
                FramingWrite::Replace(v) => saved.close = asks(v),
                FramingWrite::Remove => saved.close = false,
            }
        }
    }

    /// ゲストが応答ヘッダの表を `new` で置き換える前に呼ぶ（B-746）。枠付けの行が今の表と同じなら控えない
    /// （[`HttpContext::note_request_framing_table`] と同じ）
    #[inline]
    pub(crate) fn note_response_framing_table(&mut self, new: &[(Vec<u8>, Vec<u8>)]) {
        if !same_framing_rows(&self.response_headers, new) {
            self.note_replaced_response_framing(new);
        }
    }

    /// 枠付けの行を変える応答ヘッダの表の置き換え。読んだ組を戻す往復では上流の `connection: close` も並ぶので、元の行に
    /// 無かった `close` だけを閉じる求めにする
    #[cold]
    fn note_replaced_response_framing(&mut self, new: &[(Vec<u8>, Vec<u8>)]) {
        let saved = self.framing.get_or_insert_with(Default::default);
        let rows = saved
            .response
            .get_or_insert_with(|| framing_rows(&self.response_headers));
        let closes = |t: &[(Vec<u8>, Vec<u8>)]| {
            crate::http_utils::header_has_token(t, b"connection", b"close")
        };
        saved.close = closes(new) && (saved.close || !closes(rows));
    }

    /// 枠付けの行の控えがあるか（試験）
    #[cfg(test)]
    pub(crate) fn has_saved_framing(&self) -> bool {
        self.framing.is_some()
    }

    /// 要求ヘッダの表を取り出す（要求ヘッダの段の出口。ムーブ）。フィルタが枠付け・接続のヘッダに触れていれば元の行に
    /// 戻す（B-746）
    #[inline]
    pub(crate) fn take_request_headers(&mut self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut table = std::mem::take(&mut self.request_headers);
        if let Some(saved) = self.framing.take() {
            restore_request_framing(*saved, &mut table);
        }
        table
    }

    /// 応答ヘッダの表を取り出す（応答ヘッダの段の出口。ムーブ）。フィルタが枠付け・接続のヘッダに触れていれば元の行に
    /// 戻し、閉じる求めを要求の並びに置く（B-746）
    #[inline]
    pub(crate) fn take_response_headers(
        &mut self,
        sessions: Option<&super::RequestSessions>,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut table = std::mem::take(&mut self.response_headers);
        if let Some(saved) = self.framing.take() {
            restore_response_framing(*saved, &mut table, sessions);
        }
        table
    }

    /// 本文の段を呼んだ要求の、上流へ送る要求ヘッダ（F-330。本文の段で書き換えられていれば書き換える前の表、そうでなければ
    /// context の表を取り出す）。本文の段を呼んでいなければ `None`
    pub(crate) fn take_upstream_request_headers(&mut self) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        match std::mem::replace(
            &mut self.upstream_request_headers,
            UpstreamRequestHeaders::Elsewhere,
        ) {
            UpstreamRequestHeaders::Elsewhere => None,
            UpstreamRequestHeaders::InContext => Some(std::mem::take(&mut self.request_headers)),
            UpstreamRequestHeaders::Saved(h) => Some(h),
        }
    }

    /// ローカル応答の要求の `proxy_on_log` の前に、context を応答の後に別に呼んでいたログの段と同じ見え方にする（F-329）。
    /// 要求の段の値（ヘッダ・本文・トレーラ・クライアントの IP・ゲストが置いたプロパティ・メトリクス・ローカル応答等）を
    /// 消し、context の ID・要求の属性・メソッドとパス（[`HttpContext::set_request_line`]）だけを残す（段の間の `recycle` と
    /// セッションが入れ直す要求の属性〈`set_request_attrs`〉の後と同じ）。ログの段の応答の値は続けて
    /// [`Self::enter_log_phase`] で置く
    pub(crate) fn enter_log(&mut self) {
        self.reset_values(Keep::RequestLine);
    }

    /// `proxy_on_log` の直前（F-336）: 応答のステータス（`response.code`・応答ヘッダの表の `:status`。0 は無い）を置き、
    /// `lent`（ローカル応答のヘッダ。プロキシした応答は空）を応答ヘッダの表と入れ替えて読み取り専用で見せる（写さない。
    /// ヘッダ・トレーラの表への書き込みは `BadArgument`）。context のほかの値は変えない（`proxy_on_context_create` が
    /// 置いた値をログの段で使う）。呼んだ後は、ゲストがトラップしても必ず [`Self::leave_log_phase`] で戻す
    pub(crate) fn enter_log_phase(&mut self, status: u16, lent: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        self.response_status = status;
        // B-564: 応答の出どころ（`code_details`）は変えない: ローカル応答はそれを決めた `proxy_send_local_response` が同じ
        // context に置いた details、プロキシした応答は段の前に要求の並びから写した値
        std::mem::swap(&mut self.response_headers, lent);
        self.log_phase = true;
    }

    /// `proxy_on_log` の後（F-336）: 貸したヘッダを `lent` へ戻し、ログの段の値を消す（続く `proxy_on_delete` には
    /// 見せない。Envoy と同じ）
    pub(crate) fn leave_log_phase(&mut self, lent: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        std::mem::swap(&mut self.response_headers, lent);
        self.response_status = 0;
        self.log_phase = false;
    }

    /// Get next gRPC call ID
    #[cfg(feature = "grpc")]
    pub fn next_grpc_call_id(&mut self) -> u32 {
        next_unique_id()
    }

    /// Get next gRPC stream ID
    #[cfg(feature = "grpc")]
    pub fn next_grpc_stream_id(&mut self) -> u32 {
        next_unique_id()
    }

    /// Register a pending gRPC call
    #[cfg(feature = "grpc")]
    pub fn register_grpc_call(
        &mut self,
        call_id: u32,
        path: String,
        message: Bytes,
        timeout_ms: u32,
    ) {
        self.pending_grpc_calls
            .insert(call_id, (path, message, timeout_ms));
    }

    /// Cancel a gRPC call
    #[cfg(feature = "grpc")]
    pub fn cancel_grpc_call(&mut self, call_id: u32) -> bool {
        if self.pending_grpc_calls.remove(&call_id).is_some() {
            self.cancelled_grpc_calls.insert(call_id);
            true
        } else {
            false
        }
    }

    /// Take pending HTTP calls for execution
    pub fn take_pending_http_calls(&mut self) -> HashMap<u32, crate::wasm::types::PendingHttpCall> {
        std::mem::take(&mut self.pending_http_calls)
    }

    /// Check if there are pending HTTP calls
    pub fn has_pending_http_calls(&self) -> bool {
        !self.pending_http_calls.is_empty()
    }

    /// Take pending gRPC calls for execution
    #[cfg(feature = "grpc")]
    pub fn take_pending_grpc_calls(&mut self) -> HashMap<u32, (String, Bytes, u32)> {
        std::mem::take(&mut self.pending_grpc_calls)
    }
}

/// 要求ヘッダの表の枠付け・接続の行を、フィルタが触れる前のものに戻す（B-746）。足した・替えた値は届けない。枠付けを変えない
/// 次のものだけは、フィルタの書いたとおりにする:
///
/// - `upgrade` を消した: 消したままにする（アップグレードを止めるフィルタの指示。その要求は普通の要求として上流へ渡す）
/// - `te` が `trailers` ちょうど: 1 行だけ届ける（gRPC の要求に直すフィルタ。gRPC の上流は `te: trailers` を求める）。消した
///   ときは消したままにする。ほかの値（`gzip`・`trailers, deflate`）は元の行に戻す
#[cold]
fn restore_request_framing(saved: SavedFraming, table: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    let Some(rows) = saved.request else {
        return;
    };
    let is_upgrade = |k: &[u8]| k.eq_ignore_ascii_case(b"upgrade");
    let is_te = |k: &[u8]| k.eq_ignore_ascii_case(b"te");
    let keeps_upgrade = table.iter().any(|(k, _)| is_upgrade(k));
    let has_te = table.iter().any(|(k, _)| is_te(k));
    // `te` が無くても真（`all`）。元の `te` の行を使うのは、フィルタの後の表に `trailers` でない `te` があるときだけ
    let filter_te = table
        .iter()
        .filter(|(k, _)| is_te(k))
        .all(|(_, v)| v.trim_ascii().eq_ignore_ascii_case(b"trailers"));
    table.retain(|(k, _)| !is_framing_name(k));
    table.extend(
        rows.into_iter()
            .filter(|(k, _)| (keeps_upgrade || !is_upgrade(k)) && !(filter_te && is_te(k))),
    );
    if has_te && filter_te {
        table.push((b"te".to_vec(), b"trailers".to_vec()));
    }
}

/// 応答ヘッダの表の枠付け・接続の行を、フィルタが触れる前のものに戻す（B-746）。フィルタが `connection: close` を書いて
/// いれば、ヘッダは届けずに閉じる求めとして要求の並びに置く（HTTP/1.1 の書き手が自分の `Connection: close` を書いて閉じる）
#[cold]
fn restore_response_framing(
    saved: SavedFraming,
    table: &mut Vec<(Vec<u8>, Vec<u8>)>,
    sessions: Option<&super::RequestSessions>,
) {
    let Some(rows) = saved.response else {
        return;
    };
    table.retain(|(k, _)| !is_framing_name(k));
    table.extend(rows);
    if let (true, Some(s)) = (saved.close, sessions) {
        s.set_close_requested(true);
    }
}

/// Host state for Wasmtime
pub struct HostState {
    /// HTTP context
    pub http_ctx: HttpContext,
    /// インスタンスのエクスポートの関数（引いたものをインスタンスの寿命の間使い回す。F-318）
    pub(crate) exports: super::exports::GuestExports,
    /// CPU の上限・yield の計量（`[wasm] metering = "clock"`。F-319）
    pub(crate) meter: super::metering::Meter,
    /// ゲストが定義したメトリクス（root のもの。インスタンスの寿命の間残る。F-425）
    pub(crate) metrics: super::host::metrics::GuestMetrics,
    /// 使い回さないインスタンスの枠（ストアと一緒に返る。使い回すインスタンスは `None`。F-425）
    pub(crate) permit: Option<super::resident_set::InstancePermit>,
}

impl HostState {
    /// Create a new host state
    pub fn new(http_ctx: HttpContext) -> Self {
        Self {
            http_ctx,
            exports: Default::default(),
            meter: Default::default(),
            metrics: Default::default(),
            permit: None,
        }
    }
}
