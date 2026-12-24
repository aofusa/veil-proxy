//! WASM HTTP Call Executor
//!
//! The HTTP/1.1 client behind `proxy_http_call`: an asynchronous one on the worker's runtime for calls made while a
//! request waits, and a blocking one for calls the tick thread runs.
//!
//! F-132: このモジュールにはボディフィルタ（`on_request_body` / `on_response_body`）
//! を h1/h2/h3 の各プロトコル経路から共用するためのヘルパも置く（現状 HTTP/3 のみ配線）。

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::engine::{BodyFilterResult, FilterEngine};
use super::persistent_context::GlobalPendingCall;
use super::types::{HttpCallResponse, LocalResponse};
use crate::config::ProxyTarget;
use crate::http_utils::{ChunkedDecoder, ChunkedFeedResult, ChunkedState, Framing, FramingHeaders};
use crate::pool::{buf_get, buf_put};
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
use crate::upstream_tls::TlsProfile;

/// ボディフィルタ適用結果（h1/h2/h3 共有）。
///
/// 守れない Pause はエンジンが失敗として `failure_policy` で扱う（B-300・F-293）ので、ここには来ない。
pub enum WasmBodyOutcome {
    /// フィルタ後の本文で継続する。
    Continue(bytes::Bytes),
    /// WASM モジュールがローカル応答を要求した。
    LocalResponse(LocalResponse),
}

/// リクエストボディに WASM `on_request_body` を適用する。
///
/// `modules` が空なら一切コストをかけずそのまま返す
/// （ホットパス絶対規則: WASM 未設定時は一切コストを増やさない）。
/// `end_of_stream` は呼び出し元がボディ全体を保持しているかどうかを示す
/// （HTTP/3 の Proxy 経路は WASM 適用時に必ず `Decision::Buffer` に落ちるため常に true）。
///
/// F-271: HTTP/1.1・HTTP/2・HTTP/3 の 3 経路がこの関数を共有する。`request` を渡すと、本文のコールバックから
/// 要求のメソッド・パス（プロパティ `request.path`）・ヘッダが見える。
pub async fn apply_wasm_request_body(
    engine: &FilterEngine,
    modules: &crate::wasm_plugin_config::WasmModules,
    body: bytes::Bytes,
    end_of_stream: bool,
    request: Option<&super::RequestMeta<'_>>,
) -> WasmBodyOutcome {
    if modules.is_empty() {
        return WasmBodyOutcome::Continue(body);
    }
    // 呼び出し元の future に本体（数 KB）を埋め込まない（Wasm を使わない要求の move が重くなる。B-240）
    match Box::pin(engine.on_request_body_with_modules(
        modules,
        body,
        end_of_stream,
        request,
        modules.sessions(),
    ))
    .await
    {
        BodyFilterResult::Continue { body } => WasmBodyOutcome::Continue(body),
        BodyFilterResult::LocalResponse(resp) => WasmBodyOutcome::LocalResponse(resp),
    }
}

/// レスポンスボディに WASM `on_response_body` を適用する。
///
/// `modules` が空なら一切コストをかけずそのまま返す。
pub async fn apply_wasm_response_body(
    engine: &FilterEngine,
    modules: &crate::wasm_plugin_config::WasmModules,
    body: bytes::Bytes,
    end_of_stream: bool,
) -> WasmBodyOutcome {
    if modules.is_empty() {
        return WasmBodyOutcome::Continue(body);
    }
    // 呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
    match Box::pin(engine.on_response_body_with_modules(
        modules,
        body,
        end_of_stream,
        modules.sessions(),
    ))
    .await
    {
        BodyFilterResult::Continue { body } => WasmBodyOutcome::Continue(body),
        BodyFilterResult::LocalResponse(resp) => WasmBodyOutcome::LocalResponse(resp),
    }
}

/// レスポンスヘッダの `content-length` を新しい本文長へ更新する。
///
/// B-46: WASM がレスポンス本文を書き換えた場合、古い `content-length` を残したまま
/// 送出すると本文長と不一致になり、nghttp3 が malformed message として
/// `H3_MESSAGE_ERROR` で拒否する（既存ヘッダ重複追加も同様に拒否される）。
/// 既存の `content-length`（大小文字問わず）をすべて除去してから新しい値を 1 つ追加する。
pub fn set_content_length_header(headers: &mut Vec<(Vec<u8>, Vec<u8>)>, len: usize) {
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case(b"content-length"));
    headers.push((b"content-length".to_vec(), len.to_string().into_bytes()));
}

/// `[wasm] http_call_max_timeout_ms`（F-282）
static MAX_TIMEOUT_MS: AtomicU32 = AtomicU32::new(crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS);

/// `[wasm] http_call_max_timeout_ms` を反映する（起動時・リロード時）
pub fn set_max_timeout_ms(ms: u32) {
    MAX_TIMEOUT_MS.store(ms.max(1), Ordering::Relaxed);
}

/// ゲストの `timeout_ms` を上限で打ち切る（ホスト関数で負の値は 0 にしてある。0 は 1ms）
fn clamp_timeout(timeout_ms: u32) -> Duration {
    let cap = MAX_TIMEOUT_MS.load(Ordering::Relaxed).max(1);
    Duration::from_millis(timeout_ms.clamp(1, cap) as u64)
}

/// `[wasm] http_call_max_response_bytes`（B-950）
static MAX_RESPONSE_BYTES: AtomicUsize =
    AtomicUsize::new(crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES);

/// `[wasm] http_call_max_response_bytes` を反映する（起動時・リロード時）
pub fn set_max_response_bytes(bytes: usize) {
    MAX_RESPONSE_BYTES.store(bytes, Ordering::Relaxed);
}

/// 溜める応答の本文の上限。0（上限なし）でも、本文の大きさを `i32` でゲストへ渡す ABI の限りで止める
fn body_limit(configured: usize) -> usize {
    const ABI_MAX: usize = i32::MAX as usize;
    match configured {
        0 => ABI_MAX,
        n => n.min(ABI_MAX),
    }
}

/// 1 回の呼び出しの限り（呼び出しを始めるときに 1 度だけ読む）
#[derive(Clone, Copy)]
struct Limits {
    /// 接続・TLS・送り・受けの全体の期限（Envoy の `timeout_milliseconds` と同じ意味）
    total: Duration,
    /// 溜める応答の本文の上限（バイト）
    body: usize,
}

impl Limits {
    fn of(pending: &GlobalPendingCall) -> Self {
        Self {
            total: clamp_timeout(pending.call.timeout_ms),
            body: body_limit(MAX_RESPONSE_BYTES.load(Ordering::Relaxed)),
        }
    }

    fn timed_out(&self) -> String {
        format!("timed out after {} ms", self.total.as_millis())
    }
}

/// `http_call` をワーカーのランタイムの上で行う（B-950）。
///
/// 接続と TLS は、プロキシが同じ上流のサーバへつなぐ時と同じ部品を通す（名前解決のキャッシュ・Unix ドメインソケット・
/// capability mode の接続ブローカー、上流の TLS の設定）。期限は全体に 1 つで、満了するか、このフューチャが落ちたら
/// （クライアントが去った・要求の期限）、ソケットを閉じて終わる。
///
/// ランタイムのドライバのあるスレッドで呼ぶ。フューチャは大きい（TLS の握手を含む）ので、呼ぶ側で `Box::pin` する。
pub(super) async fn execute_http_call_on_worker(
    pending: GlobalPendingCall,
    target: ProxyTarget,
    tls: TlsProfile,
) -> HttpCallResponse {
    let limits = Limits::of(&pending);
    let result = call_on_worker(&pending, &target, tls, limits).await;
    into_guest_response(&pending, result)
}

async fn call_on_worker(
    pending: &GlobalPendingCall,
    target: &ProxyTarget,
    tls: TlsProfile,
    limits: Limits,
) -> Result<HttpCallResponse, String> {
    let exchange = async {
        let request = build_http_request(&target.host, pending)?;
        let addr = target.conn_addr();
        let tcp = crate::proxy::connect_target(target, addr.as_str())
            .await
            .map_err(|e| format!("Connection failed: {e}"))?;
        let _ = tcp.set_nodelay(true);
        if !target.use_tls {
            return round_trip(tcp, request, limits.body).await;
        }
        let connector = crate::config::tls_connector(tls);
        // 小さい往復 1 回なので kTLS へは移さない。移すと、kTLS を張れない環境（`ktls_fallback_enabled = false` なら
        // 接続を断る）で、ユーザー空間の TLS なら通る呼び出しが失敗になる（B-950）
        #[cfg(veil_ktls)]
        let connector = connector.with_ktls(false);
        let stream = connector
            .connect(tcp, target.sni())
            .await
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
        round_trip(stream, request, limits.body).await
    };
    match crate::runtime::timeout(limits.total, exchange).await {
        Ok(result) => result,
        Err(_) => Err(limits.timed_out()),
    }
}

/// ユーザー空間の TLS の読み取りを、譲らずに続ける回数（B-612。`proxy::h1` の読み捨てと同じ）
const READS_PER_TURN: u32 = 16;

/// 要求を 1 つ送り、応答を溜める。接続は使い回さず、戻る時に閉じる
async fn round_trip<S>(
    mut stream: S,
    request: Vec<u8>,
    max_body: usize,
) -> Result<HttpCallResponse, String>
where
    S: AsyncReadRent + AsyncWriteRentExt,
{
    let mut reader = ResponseReader::new(crate::http_utils::request_is_head(&request), max_body);
    // 送りの失敗だけでは決めない: 相手は、本文を読み切らずに応答を書いて閉じることがある（B-851 と同じ規則）
    let write_error = stream.write_all(request).await.0.err();
    // 受信の列にデータがある間、待たずに終わり続ける読み取り（ユーザー空間の TLS）だけ、数えて譲る（B-612）
    let yields = stream.reads_may_complete_inline();
    let mut reads = 0u32;
    let read = loop {
        if yields {
            reads += 1;
            if reads == READS_PER_TURN {
                reads = 0;
                crate::runtime::yield_now().await;
            }
        }
        let (res, mut buf) = stream.read(buf_get()).await;
        let step = match res {
            Ok(0) => reader.end(stream.eof_was_clean()).map(|()| true),
            Ok(n) => {
                buf.set_valid_len(n);
                reader.feed(buf.as_valid_slice())
            }
            Err(e) => Err(format!("Read failed: {e}")),
        };
        buf_put(buf);
        match step {
            Ok(false) => {}
            Ok(true) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    reader.finish(read, write_error)
}

/// `http_call` を、呼んだスレッドを止めて行う（tick のスレッドとランタイムの無いスレッド）。ワーカーでは
/// `execute_http_call_on_worker` を使う。限り（全体の期限・応答の量）・TLS の設定・応答の読み方は同じ。
///
/// 失敗は `504`（`x-wasm-error: http_call_failed`、理由は本文）にして返す。
pub fn execute_http_call_safe(
    pending: &GlobalPendingCall,
    target: &ProxyTarget,
    tls: TlsProfile,
) -> HttpCallResponse {
    let result = call_blocking(pending, target, tls, Limits::of(pending));
    into_guest_response(pending, result)
}

fn call_blocking(
    pending: &GlobalPendingCall,
    target: &ProxyTarget,
    tls: TlsProfile,
    limits: Limits,
) -> Result<HttpCallResponse, String> {
    let until = Instant::now() + limits.total;
    let request = build_http_request(&target.host, pending)?;
    // 名前解決は期限で止められないので、ここではしない（ホスト名・Unix ドメインソケットの上流は失敗にする）
    let addr = target
        .socket_addr
        .ok_or_else(|| format!("Invalid address: {} is not an IP address", target.host))?;
    let sock = crate::upstream::tcp_connect_timeout(&addr, limits.total)
        .map_err(|e| format!("Connection failed: {e}"))?;
    let mut sock = DeadlineStream {
        sock,
        until,
        expired: false,
    };
    let result = if target.use_tls {
        let name = rustls::pki_types::ServerName::try_from(target.sni().to_string())
            .map_err(|_| format!("Invalid server name: {}", target.sni()))?;
        let config = crate::config::tls_connector(tls).client_config();
        let mut conn = rustls::ClientConnection::new(config, name)
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
        let mut stream = rustls::Stream::new(&mut conn, &mut sock);
        round_trip_blocking(&mut stream, &request, limits.body)
    } else {
        round_trip_blocking(&mut sock, &request, limits.body)
    };
    // 期限の満了は、どの読み書きで起きても同じ理由にする
    result.map_err(|e| if sock.expired { limits.timed_out() } else { e })
}

fn round_trip_blocking<S: Read + Write>(
    stream: &mut S,
    request: &[u8],
    max_body: usize,
) -> Result<HttpCallResponse, String> {
    let mut reader = ResponseReader::new(crate::http_utils::request_is_head(request), max_body);
    let write_error = stream
        .write_all(request)
        .and_then(|()| stream.flush())
        .err();
    let mut buf = [0u8; 16 * 1024];
    let read = loop {
        let step = match stream.read(&mut buf) {
            Ok(0) => reader.end(true).map(|()| true),
            Ok(n) => reader.feed(&buf[..n]),
            // rustls は close_notify の無い EOF を誤りで知らせる
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                reader.end(false).map(|()| true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            Err(e) => Err(format!("Read failed: {e}")),
        };
        match step {
            Ok(false) => {}
            Ok(true) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    reader.finish(read, write_error)
}

/// 読み書きの 1 回ごとに、全体の期限の残りをソケットの期限にするブロッキングのソケット（少しずつ送る相手でも期限で終わる）
struct DeadlineStream {
    sock: std::net::TcpStream,
    until: Instant,
    /// 期限が満了した
    expired: bool,
}

impl DeadlineStream {
    fn remaining(&mut self) -> std::io::Result<Duration> {
        match self.until.checked_duration_since(Instant::now()) {
            // 0 はソケットの期限として渡せない
            Some(d) if !d.is_zero() => Ok(d),
            _ => {
                self.expired = true;
                Err(std::io::ErrorKind::TimedOut.into())
            }
        }
    }

    /// ソケットの期限の満了（OS によって `WouldBlock` か `TimedOut`）を記録する
    fn note(&mut self, res: std::io::Result<usize>) -> std::io::Result<usize> {
        if let Err(e) = &res {
            self.expired |= matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            );
        }
        res
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.sock.set_read_timeout(Some(left))?;
        let res = self.sock.read(buf);
        self.note(res)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.sock.set_write_timeout(Some(left))?;
        let res = self.sock.write(buf);
        self.note(res)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

/// 呼び出しの結果を、ゲストへ渡す応答にする（失敗は 504 と理由の本文）
fn into_guest_response(
    pending: &GlobalPendingCall,
    result: Result<HttpCallResponse, String>,
) -> HttpCallResponse {
    match result {
        Ok(response) => {
            ftlog::debug!(
                "[wasm:http_call] HTTP call completed: status={} body_len={}",
                response.status_code,
                response.body.len()
            );
            response
        }
        Err(e) => {
            crate::logging::log_throttled!(
                error,
                "[wasm:http_call] HTTP call failed: module='{}' error={}",
                pending.module_name,
                e
            );
            HttpCallResponse {
                status_code: 504,
                headers: vec![(b"x-wasm-error".to_vec(), b"http_call_failed".to_vec())],
                body: format!("HTTP call failed: {}", e).into_bytes(),
                trailers: Vec::new(),
            }
        }
    }
}

/// HTTP/1.1 の要求を組み立てる。
///
/// モジュールが渡した `:method`・`:path`・ヘッダは検査し、CR・LF 等で要求を分けられる値は断る（モジュールが
/// クライアントの要求の値をそのまま渡すと、呼び出し先へ別の要求を足せた）。本文の長さと接続の扱い
/// （`Host`・`Content-Length`・`Transfer-Encoding`・`Connection`）は veil が決め、モジュールの値は使わない。
/// 本文はバイト列のまま付ける（以前は UTF-8 として読み直していて、バイナリの本文が変わり `Content-Length` と
/// 食い違っていた）
fn build_http_request(host: &str, pending: &GlobalPendingCall) -> Result<Vec<u8>, String> {
    let headers = &pending.call.headers;
    let pseudo = |name: &[u8]| {
        headers
            .iter()
            .find(|(k, _)| k.as_slice() == name)
            .map(|(_, v)| v.as_slice())
    };
    let method = pseudo(b":method").unwrap_or(b"GET");
    let path = pseudo(b":path").unwrap_or(b"/");
    if !crate::http_utils::is_valid_header_name(method) {
        return Err("invalid :method in http_call".to_string());
    }
    if path.is_empty() || path.iter().any(|&b| b <= 0x20 || b == 0x7f) {
        return Err("invalid :path in http_call".to_string());
    }
    let body = &pending.call.body;

    let mut request = Vec::with_capacity(256 + body.len());
    request.extend_from_slice(method);
    request.push(b' ');
    request.extend_from_slice(path);
    request.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(b"\r\n");
    for (key, value) in headers {
        if key.first().copied() == Some(b':') {
            continue;
        }
        if !crate::http_utils::is_valid_header_name(key)
            || !crate::http_utils::is_valid_header_value(value)
        {
            return Err("invalid header in http_call".to_string());
        }
        if [
            b"host".as_slice(),
            b"content-length",
            b"transfer-encoding",
            b"connection",
        ]
        .iter()
        .any(|n| key.eq_ignore_ascii_case(n))
        {
            continue;
        }
        request.extend_from_slice(key);
        request.extend_from_slice(b": ");
        request.extend_from_slice(value);
        request.extend_from_slice(b"\r\n");
    }
    if !body.is_empty() {
        request.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    request.extend_from_slice(b"Connection: close\r\n\r\n");
    request.extend_from_slice(body);
    Ok(request)
}

/// 応答の読み取りの段
enum ReadState {
    /// 状態行と見出し（1xx を含む）。最終の応答の見出しが揃うまで溜める
    Head(HeadBuf),
    /// `Content-Length` の残り
    Length(usize),
    /// chunked と、トレーラの行（終わりの空行まで）
    Chunked(Box<ChunkedDecoder>, Vec<u8>),
    /// 接続の終わりまで
    UntilClose,
}

/// 溜めている応答の見出し。細切れに届いても、届くたびに先頭から解析し直さない（状態行の行が揃った時と、空行が届いた時だけ
/// 解析する。64 KiB の見出しを 1 バイトずつ送る相手に、CPU を使わせない）
#[derive(Default)]
struct HeadBuf {
    data: Vec<u8>,
    /// 空行を探し終えた位置
    scanned: usize,
    /// 最初の行が揃った時の解析を済ませた
    checked: bool,
}

impl HeadBuf {
    /// 次の空行（見出しの終わりかもしれない所）まで進む。届いた分に無ければ偽
    fn next_blank_line(&mut self) -> bool {
        while let Some(p) = memchr::memchr(b'\n', &self.data[self.scanned..]) {
            let lf = self.scanned + p;
            match &self.data[lf + 1..] {
                [b'\n', ..] | [b'\r', b'\n', ..] => {
                    self.scanned = lf + 1;
                    return true;
                }
                // 続きが届くまで決まらない
                [] | [b'\r'] => {
                    self.scanned = lf;
                    return false;
                }
                _ => self.scanned = lf + 1,
            }
        }
        self.scanned = self.data.len();
        false
    }

    /// 揃った見出しを解析する。まだ揃っていなければ `None`
    fn parse(&mut self) -> Result<Option<ResponseHead>, String> {
        loop {
            let blank = self.next_blank_line();
            if !blank && (self.checked || !self.data.contains(&b'\n')) {
                return Ok(None);
            }
            self.checked = true;
            let parsed = parse_response_head(&self.data)?;
            // 先頭の余分な空行は見出しの終わりではない。次の空行を探す
            if parsed.is_some() || !blank {
                return Ok(parsed);
            }
        }
    }
}

/// HTTP/1.1 の応答を、届いた分ずつ受けて組み立てる（I/O をしない。ワーカーの経路と tick のスレッドの経路で共有する）
struct ResponseReader {
    is_head: bool,
    max_body: usize,
    state: ReadState,
    /// [`ResponseReader::feed`] が `true` を返すか [`ResponseReader::end`] が `Ok` なら完成している
    response: HttpCallResponse,
}

impl ResponseReader {
    fn new(is_head: bool, max_body: usize) -> Self {
        Self {
            is_head,
            max_body,
            state: ReadState::Head(HeadBuf::default()),
            response: HttpCallResponse {
                status_code: 0,
                headers: Vec::new(),
                body: Vec::new(),
                trailers: Vec::new(),
            },
        }
    }

    fn too_large(&self) -> String {
        format!("response body exceeds the {} byte limit", self.max_body)
    }

    /// 本文に足す（上限を超えたら誤り）
    fn push_body(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() > self.max_body - self.response.body.len() {
            return Err(self.too_large());
        }
        self.response.body.extend_from_slice(data);
        Ok(())
    }

    /// 届いたバイトを受ける。応答が終わりまで揃ったら `true`（その後ろのバイトは捨てる）
    fn feed(&mut self, data: &[u8]) -> Result<bool, String> {
        let ReadState::Head(head) = &mut self.state else {
            return self.feed_body(data);
        };
        head.data.extend_from_slice(data);
        loop {
            let Some(parsed) = head.parse()? else {
                if head.data.len() > crate::pool::MAX_RESPONSE_HEADER_SIZE {
                    return Err("response header section is too large".to_string());
                }
                return Ok(false);
            };
            if parsed.len > crate::pool::MAX_RESPONSE_HEADER_SIZE {
                return Err("response header section is too large".to_string());
            }
            match parsed.status {
                // 切り替えを頼んでいないので、101 は最終の応答にできない（B-884 と同じ規則）
                101 => return Err("unexpected 101 response".to_string()),
                100..=199 => {
                    head.data.drain(..parsed.len);
                    (head.scanned, head.checked) = (0, false);
                }
                0..=99 => return Err("Invalid status code".to_string()),
                _ => {
                    let rest = head.data.split_off(parsed.len);
                    return self.start_body(parsed, &rest);
                }
            }
        }
    }

    /// 最終の応答の見出しから本文の枠を決め、一緒に届いた分を読む
    fn start_body(&mut self, head: ResponseHead, rest: &[u8]) -> Result<bool, String> {
        self.response.status_code = head.status;
        self.response.headers = head.headers;
        if self.is_head || matches!(head.status, 204 | 304) {
            return Ok(true);
        }
        let framing = head.framing;
        if framing.invalid {
            return Err("invalid Content-Length or Transfer-Encoding in the response".to_string());
        }
        self.state = if framing.chunked {
            // 上限は 0 だと「制限なし」になるので 1 以上（`body_limit` は 0 を返さない）
            let decoder = ChunkedDecoder::new_request(self.max_body.max(1) as u64);
            ReadState::Chunked(Box::new(decoder), Vec::new())
        } else if let Some(len) = framing.content_length {
            if len > self.max_body {
                return Err(self.too_large());
            }
            // 名乗った長さをそのまま確保しない（届かない分のメモリを使わせない）
            self.response.body.reserve(len.min(64 * 1024));
            ReadState::Length(len)
        } else {
            ReadState::UntilClose
        };
        self.feed_body(rest)
    }

    fn feed_body(&mut self, data: &[u8]) -> Result<bool, String> {
        match &mut self.state {
            ReadState::Head(_) => Ok(false),
            ReadState::Length(left) => {
                let take = data.len().min(*left);
                *left -= take;
                let done = *left == 0;
                self.push_body(&data[..take])?;
                Ok(done)
            }
            ReadState::UntilClose => self.push_body(data).map(|()| false),
            ReadState::Chunked(decoder, trailers) => {
                let mut at = 0;
                while at < data.len() {
                    if decoder.state == ChunkedState::ReadingChunkData {
                        // 本文の量は、デコーダがチャンクの大きさの行で上限と比べている
                        let span = decoder.next_data_span(&data[at..]);
                        let from = at + span.data_start;
                        self.response
                            .body
                            .extend_from_slice(&data[from..from + span.data_len]);
                        at += span.consumed;
                        continue;
                    }
                    let in_trailers = matches!(
                        decoder.state,
                        ChunkedState::ReadingTrailerLine | ChunkedState::ExpectingTrailerLF
                    );
                    let step = decoder.feed_byte(data[at]);
                    if in_trailers {
                        trailers.push(data[at]);
                    }
                    at += 1;
                    match step {
                        ChunkedFeedResult::Continue => {}
                        ChunkedFeedResult::Complete => {
                            self.response.trailers = parse_trailers(trailers);
                            return Ok(true);
                        }
                        ChunkedFeedResult::SizeLimitExceeded => return Err(self.too_large()),
                        ChunkedFeedResult::Invalid => {
                            return Err("invalid chunked encoding in the response".to_string())
                        }
                    }
                }
                Ok(false)
            }
        }
    }

    /// 相手が閉じた。`clean` は正しい終わりか（TLS は close_notify を受けたときだけ。F-282）
    fn end(&self, clean: bool) -> Result<(), String> {
        match &self.state {
            ReadState::Head(head) if head.data.is_empty() => Err("Empty response".to_string()),
            ReadState::Head(_) => {
                Err("connection closed in the middle of the response headers".to_string())
            }
            ReadState::UntilClose if clean => Ok(()),
            _ => Err("connection closed in the middle of the response body".to_string()),
        }
    }

    /// 読みと送りの結果から、呼び出しの結果を決める（ワーカーと tick のスレッドの経路で共有する）。
    ///
    /// - 揃った応答は、送りが失敗していても渡す（相手は、本文を読み切らずに応答を書いて閉じることがある）。
    /// - ただし、接続の終わりで本文の終わりを決めた応答は、送りが `BrokenPipe` 以外で失敗していれば失敗にする: ソケットの誤り
    ///   （リセット等）は 1 度しか返らないので、送りが受け取ると、読みは残りの後にただの終わりになる（途中までの本文かもしれない）。
    fn finish(
        self,
        read: Result<(), String>,
        write_error: Option<std::io::Error>,
    ) -> Result<HttpCallResponse, String> {
        match (read, write_error) {
            (Ok(()), Some(e))
                if matches!(self.state, ReadState::UntilClose)
                    && e.kind() != std::io::ErrorKind::BrokenPipe =>
            {
                Err(format!("Write failed: {e}"))
            }
            (Ok(()), _) => Ok(self.response),
            (Err(_), Some(e)) => Err(format!("Write failed: {e}")),
            (Err(e), None) => Err(e),
        }
    }
}

/// 解析した応答の見出し
struct ResponseHead {
    /// 見出しの終わりの位置（本文の始まり）
    len: usize,
    status: u16,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    framing: Framing,
}

/// 応答の見出しを 1 つ解析する。まだ揃っていなければ `None`。
///
/// 今までつながっていた相手の応答を断らないため、文法の細かい誤りは緩く読む（名前の後ろの空白・状態行の余分な空白を許し、
/// 読めない行〈折り返しの続きを含む〉は飛ばす）。見出しの数は、大きさの上限の中なら断らない
fn parse_response_head(data: &[u8]) -> Result<Option<ResponseHead>, String> {
    let mut storage = [httparse::EMPTY_HEADER; 64];
    match parse_response_head_in(data, &mut storage) {
        Err(httparse::Error::TooManyHeaders) => {
            // 1 つの見出しは改行で終わる（途中までの最後の行の分を 1 つ足す）
            let lines = memchr::memchr_iter(b'\n', data).count() + 1;
            let mut storage = vec![httparse::EMPTY_HEADER; lines];
            parse_response_head_in(data, &mut storage)
        }
        r => r,
    }
    .map_err(|e| format!("Invalid response: {e}"))
}

fn parse_response_head_in<'b>(
    data: &'b [u8],
    storage: &mut [httparse::Header<'b>],
) -> Result<Option<ResponseHead>, httparse::Error> {
    let mut response = httparse::Response::new(storage);
    let status = httparse::ParserConfig::default()
        .allow_spaces_after_header_name_in_responses(true)
        .allow_multiple_spaces_in_response_status_delimiters(true)
        .ignore_invalid_headers_in_responses(true)
        .parse_response(&mut response, data)?;
    let httparse::Status::Complete(len) = status else {
        return Ok(None);
    };
    let status = response.code.unwrap_or(0);
    // F-62: Proxy-Wasm SDK の get_http_call_response_headers は Envoy 互換の `:status` 擬似ヘッダを期待するため
    // 先頭に付与する
    let mut headers = Vec::with_capacity(response.headers.len() + 1);
    headers.push((b":status".to_vec(), status.to_string().into_bytes()));
    let mut framing = FramingHeaders::default();
    for h in response.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            framing.content_length(h.value);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            framing.transfer_encoding(h.value);
        }
        headers.push((h.name.as_bytes().to_vec(), h.value.trim_ascii().to_vec()));
    }
    Ok(Some(ResponseHead {
        len,
        status,
        headers,
        framing: framing.finish(),
    }))
}

/// トレーラの行を名前と値にする（見出しとして正しくない行は飛ばす）
fn parse_trailers(raw: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    raw.split(|&b| b == b'\n')
        .filter_map(|line| {
            let colon = line.iter().position(|&b| b == b':')?;
            let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
            (crate::http_utils::is_valid_header_name(name)
                && crate::http_utils::is_valid_header_value(value))
            .then(|| (name.to_vec(), value.to_vec()))
        })
        .collect()
}

#[cfg(test)]
mod tests {

    /// F-282: ゲストの timeout_ms は上限で打ち切る（負の値はホスト関数で 0 にしてある）
    #[test]
    fn http_call_timeout_is_clamped() {
        set_max_timeout_ms(crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS);
        assert_eq!(clamp_timeout(u32::MAX), Duration::from_millis(60_000));
        assert_eq!(clamp_timeout(0), Duration::from_millis(1));
        assert_eq!(clamp_timeout(250), Duration::from_millis(250));
    }

    use super::*;
    use crate::wasm::types::PendingHttpCall;

    #[test]
    fn test_build_http_request() {
        let pending = GlobalPendingCall {
            module_name: "test".to_string(),
            token: 1,
            call: PendingHttpCall {
                token: 1,
                upstream: "backend".to_string(),
                timeout_ms: 5000,
                headers: vec![
                    (b":method".to_vec(), b"GET".to_vec()),
                    (b":path".to_vec(), b"/api/test".to_vec()),
                    (b"user-agent".to_vec(), b"wasm-client".to_vec()),
                ],
                body: vec![],
                trailers: vec![],
            },
        };

        let request =
            String::from_utf8(build_http_request("example.com", &pending).unwrap()).unwrap();

        assert!(request.starts_with("GET /api/test HTTP/1.1\r\n"));
        assert!(request.contains("Host: example.com\r\n"));
        assert!(request.contains("user-agent: wasm-client\r\n"));
        assert!(request.ends_with("\r\n\r\n"));
    }

    /// モジュールが渡した値で要求を分けられない（CR・LF を含む値・token でない名前・空白を含む `:path` は断る）。
    /// 枠組みのヘッダはモジュールの値を使わず、本文はバイト列のまま長さどおりに付く
    #[test]
    fn build_http_request_rejects_injection_and_keeps_binary_body() {
        let call = |headers: Vec<(&[u8], &[u8])>, body: &[u8]| GlobalPendingCall {
            module_name: "test".to_string(),
            token: 1,
            call: PendingHttpCall {
                token: 1,
                upstream: "backend".to_string(),
                timeout_ms: 5000,
                headers: headers
                    .into_iter()
                    .map(|(k, v)| (k.to_vec(), v.to_vec()))
                    .collect(),
                body: body.to_vec(),
                trailers: vec![],
            },
        };
        for bad in [
            vec![(b":path".as_slice(), b"/a HTTP/1.1\r\nX: y".as_slice())],
            vec![(b":method".as_slice(), b"GET /x".as_slice())],
            vec![(
                b"x-user".as_slice(),
                b"a\r\n\r\nGET /admin HTTP/1.1".as_slice(),
            )],
            vec![(b"x-user".as_slice(), b"a\nb".as_slice())],
            vec![(b"bad name".as_slice(), b"v".as_slice())],
        ] {
            assert!(build_http_request("example.com", &call(bad, b"")).is_err());
        }
        let body = [0xffu8, 0xfe, b'\r', b'\n', 0x00, 0x80];
        let req = build_http_request(
            "example.com",
            &call(
                vec![
                    (b":method".as_slice(), b"POST".as_slice()),
                    (b":path", b"/upload"),
                    (b"Content-Length", b"1"),
                    (b"transfer-encoding", b"chunked"),
                    (b"Host", b"evil.example"),
                    (b"x-ok", b"1"),
                ],
                &body,
            ),
        )
        .unwrap();
        let head_end = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&req[..head_end]).unwrap();
        assert_eq!(
            head,
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nx-ok: 1\r\nContent-Length: 6\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(&req[head_end..], &body);
    }

    const MAX: usize = 1 << 20;

    /// 応答を `step` バイトずつ渡し、最後に閉じる。揃ったか、閉じた時の結果
    fn read_in_steps(
        raw: &[u8],
        step: usize,
        is_head: bool,
        max: usize,
        clean: bool,
    ) -> Result<HttpCallResponse, String> {
        let mut r = ResponseReader::new(is_head, max);
        for part in raw.chunks(step) {
            if r.feed(part)? {
                return Ok(r.response);
            }
        }
        r.end(clean).map(|()| r.response)
    }

    /// 1 バイトずつ・7 バイトずつ・全部まとめての、どの届き方でも同じになることを確かめて返す
    fn read_all(raw: &[u8], is_head: bool, max: usize) -> Result<HttpCallResponse, String> {
        let parts =
            |r: &Result<HttpCallResponse, String>| r.as_ref().map(parts).map_err(String::clone);
        let whole = read_in_steps(raw, raw.len().max(1), is_head, max, true);
        for step in [1, 7] {
            let r = read_in_steps(raw, step, is_head, max, true);
            assert_eq!(parts(&r), parts(&whole), "in steps of {step}");
        }
        whole
    }

    type Fields = Vec<(Vec<u8>, Vec<u8>)>;

    fn parts(r: &HttpCallResponse) -> (u16, Fields, Vec<u8>, Fields) {
        (
            r.status_code,
            r.headers.clone(),
            r.body.clone(),
            r.trailers.clone(),
        )
    }

    fn fields(rows: &[(&str, &str)]) -> Fields {
        rows.iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn b950_reader_frames_the_body_by_length_chunks_or_close() {
        // 長さ: 名前の大文字・小文字はそのまま、`:status` が先頭。後ろのバイトは捨てる
        let r = read_all(
            b"HTTP/1.1 200 OK\r\nContent-Type:  application/json \r\nContent-Length: 12\r\n\r\n{\"ok\": true}\r\n",
            false,
            MAX,
        )
        .unwrap();
        assert_eq!(
            parts(&r),
            (
                200,
                fields(&[
                    (":status", "200"),
                    ("Content-Type", "application/json"),
                    ("Content-Length", "12")
                ]),
                b"{\"ok\": true}".to_vec(),
                vec![]
            )
        );
        // chunked（拡張・トレーラ付き）
        let r = read_all(
            b"HTTP/1.1 201 Created\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3;a=b\r\nabc\r\n2\r\n\r\n\r\n0\r\nX-Sum:  7\r\nbad name: 1\r\nx-two: b\r\n\r\nrest",
            false,
            MAX,
        )
        .unwrap();
        assert_eq!((r.status_code, r.body.as_slice()), (201, &b"abc\r\n"[..]));
        assert_eq!(r.trailers, fields(&[("X-Sum", "7"), ("x-two", "b")]));
        // 閉じるまで（長さも chunked も無い・最後が chunked でない）
        for head in ["", "Transfer-Encoding: identity\r\n"] {
            let raw = format!("HTTP/1.0 200 OK\r\n{head}\r\nuntil close");
            let r = read_all(raw.as_bytes(), false, MAX).unwrap();
            assert_eq!(r.body, b"until close", "{head:?}");
            // TLS が close_notify 無しに切れたら、切り詰めかもしれない
            let e = read_in_steps(raw.as_bytes(), 5, false, MAX, false).unwrap_err();
            assert!(e.contains("middle of the response body"), "{e}");
        }
    }

    #[test]
    fn b950_reader_skips_interim_responses_and_bodiless_ones() {
        let r = read_all(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            false,
            MAX,
        )
        .unwrap();
        assert_eq!((r.status_code, r.body.as_slice()), (200, &b"ok"[..]));
        assert_eq!(
            r.headers,
            fields(&[(":status", "200"), ("Content-Length", "2")])
        );
        let e = read_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n", false, MAX).unwrap_err();
        assert!(e.contains("101"), "{e}");
        // HEAD・204・304 は、長さを名乗っても本文を待たない（閉じる前に揃う）
        for (status, is_head) in [(200, true), (204, false), (304, false)] {
            let mut r = ResponseReader::new(is_head, MAX);
            let raw = format!("HTTP/1.1 {status} X\r\nContent-Length: 5\r\n\r\n");
            assert_eq!(r.feed(raw.as_bytes()), Ok(true), "{status}");
            assert_eq!((r.response.status_code, r.response.body.len()), (status, 0));
        }
    }

    #[test]
    fn b950_reader_limits_the_body_and_the_headers() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let length = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabcde";
        let close = b"HTTP/1.1 200 OK\r\n\r\nabcde";
        for raw in [&chunked[..], length, close] {
            assert_eq!(read_all(raw, false, 5).unwrap().body, b"abcde");
            let e = read_all(raw, false, 4).unwrap_err();
            assert_eq!(e, "response body exceeds the 4 byte limit");
        }
        // 名乗った長さが上限を超えていれば、本文を待たない
        let mut r = ResponseReader::new(false, 4);
        assert!(r
            .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
            .is_err());
        // 64 個を超える見出しは読める（今まで読めていた）。大きさの上限は、終わらない見出しも・終わった見出しも断る
        let many: String = (0..500).map(|i| format!("x-{i}: {i}\r\n")).collect();
        let raw = format!("HTTP/1.1 200 OK\r\n{many}Content-Length: 1\r\n\r\nz");
        let r = read_in_steps(raw.as_bytes(), 4096, false, MAX, true).unwrap();
        assert_eq!((r.headers.len(), r.body.as_slice()), (502, &b"z"[..]));
        let big = "v".repeat(crate::pool::MAX_RESPONSE_HEADER_SIZE);
        for end in ["", "\r\n\r\n"] {
            let raw = format!("HTTP/1.1 200 OK\r\nx-big: {big}{end}");
            let e = read_in_steps(raw.as_bytes(), raw.len(), false, MAX, true).unwrap_err();
            assert_eq!(e, "response header section is too large", "{end:?}");
        }
    }

    #[test]
    fn b950_reader_rejects_broken_responses() {
        for (raw, reason) in [
            (&b""[..], "Empty response"),
            (
                b"HTTP/1.1 200 OK\r\nX: 1\r\n",
                "middle of the response headers",
            ),
            (b"nonsense\r\n\r\n", "Invalid response"),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc",
                "middle of the response body",
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
                "middle of the response body",
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabc\r\n",
                "invalid chunked encoding",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
                "invalid Content-Length",
            ),
        ] {
            let e = read_all(raw, false, MAX).unwrap_err();
            assert!(
                e.contains(reason),
                "{:?}: {e}",
                String::from_utf8_lossy(raw)
            );
        }
        // 見出しの細かい誤りは、今までどおり断らない（読めない行は飛ばす）
        let r = read_all(
            b"HTTP/1.1  200 OK\r\nbad name: 1\r\nX-Ok : 1\r\nContent-Length: 2\r\n\r\nok",
            false,
            MAX,
        )
        .unwrap();
        assert_eq!(
            r.headers,
            fields(&[(":status", "200"), ("X-Ok", "1"), ("Content-Length", "2")])
        );
    }

    /// 見出しの解析の回数は、届く細かさに依らない（状態行・空行の時だけ）。先頭の余分な空行も読める
    #[test]
    fn b950_a_trickled_head_is_not_parsed_on_every_read() {
        let many: String = (0..200).map(|i| format!("x-{i}: {i}\r\n")).collect();
        for lead in ["", "\r\n\r\n", "\n"] {
            let raw = format!("{lead}HTTP/1.1 200 OK\r\n{many}\r\n");
            let mut head = HeadBuf::default();
            let (mut stops, mut parsed) = (0, None);
            for b in raw.as_bytes() {
                head.data.push(*b);
                let before = (head.scanned, head.checked);
                let blank = HeadBuf {
                    data: head.data.clone(),
                    ..head
                }
                .next_blank_line();
                stops += usize::from(blank || (!before.1 && *b == b'\n'));
                assert!(parsed.is_none(), "the head ended early");
                parsed = head.parse().unwrap();
            }
            let parsed = parsed.expect("the head is complete");
            assert_eq!((parsed.len, parsed.headers.len()), (raw.len(), 201));
            assert!(stops <= 4, "{lead:?}: {stops}");
        }
    }

    #[test]
    fn b950_zero_means_no_limit_up_to_the_abi() {
        assert_eq!(body_limit(0), i32::MAX as usize);
        assert_eq!(body_limit(usize::MAX), i32::MAX as usize);
        assert_eq!(body_limit(10), 10);
    }

    fn pending(timeout_ms: u32) -> GlobalPendingCall {
        GlobalPendingCall {
            module_name: "test".to_string(),
            token: 1,
            call: PendingHttpCall {
                token: 1,
                upstream: "backend".to_string(),
                timeout_ms,
                headers: vec![(b":path".to_vec(), b"/call".to_vec())],
                body: vec![],
                trailers: vec![],
            },
        }
    }

    fn limits(total_ms: u64, body: usize) -> Limits {
        Limits {
            total: Duration::from_millis(total_ms),
            body,
        }
    }

    fn target(url: &str) -> ProxyTarget {
        ProxyTarget::parse(url).unwrap()
    }

    /// 1 本の接続を受け、要求の見出しを読んでから `serve` へ渡す上流
    fn upstream(
        serve: impl FnOnce(std::net::TcpStream, String) + Send + 'static,
    ) -> std::net::SocketAddr {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            serve(s, String::from_utf8_lossy(&req).into_owned());
        });
        addr
    }

    fn write_ok(s: &mut std::net::TcpStream) {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    }

    /// 見出しの後、本文を 50ms に 1 バイトずつ、全部で 200 バイト（約 10 秒）送る上流
    // 理由付き allow: 試験の上流のスレッド（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn trickling_upstream() -> std::net::SocketAddr {
        upstream(|mut s, _| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\n");
            for _ in 0..200 {
                if s.write_all(b".").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    }

    /// 非同期のランタイムを起こせるか（io_uring がサンドボックスで拒まれる環境では飛ばす）
    fn runtime_available() -> bool {
        #[cfg(all(veil_rt_uring, target_os = "linux"))]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return false;
        }
        true
    }

    /// ワーカーのランタイムの上で 1 回呼ぶ
    fn on_worker(
        target: ProxyTarget,
        tls: TlsProfile,
        limits: Limits,
    ) -> Result<HttpCallResponse, String> {
        crate::runtime::block_on(
            async move { call_on_worker(&pending(0), &target, tls, limits).await },
        )
    }

    /// 送りは `write` の誤り、受けは `reply` の後の正しい終わりになる接続
    struct FailedWrite {
        write: std::io::ErrorKind,
        reply: &'static [u8],
    }

    impl Read for FailedWrite {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reply.read(buf)
        }
    }

    impl Write for FailedWrite {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.write.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl AsyncReadRent for FailedWrite {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> (std::io::Result<usize>, T) {
            let n = self.reply.len().min(buf.bytes_total());
            // SAFETY: `n` は `buf` の総容量以下で、`reply` は別の（静的な）領域。書いた `n` バイトまでを初期化済みにする
            unsafe {
                std::ptr::copy_nonoverlapping(self.reply.as_ptr(), buf.write_ptr(), n);
                buf.set_init(n);
            }
            self.reply = &self.reply[n..];
            (Ok(n), buf)
        }
    }

    impl crate::runtime::io::AsyncWriteRent for FailedWrite {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> (std::io::Result<usize>, T) {
            (Err(self.write.into()), buf)
        }

        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 送りが失敗した後の、接続の終わりで終わる応答は、`BrokenPipe` のときだけ渡す（ほかの誤りは、受けの側では切り詰めと
    /// 見分けられない）。長さで揃った応答は、送りの失敗に依らず渡す
    #[test]
    fn b950_a_failed_write_does_not_pass_a_body_ended_by_the_connection() {
        use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
        let close = b"HTTP/1.1 200 OK\r\n\r\npart";
        let length = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npart";
        for (write, reply, passes) in [
            (ConnectionReset, &close[..], false),
            (BrokenPipe, close, true),
            (ConnectionReset, length, true),
        ] {
            let request = b"POST / HTTP/1.1\r\n\r\n";
            for worker in [false, true] {
                let mut stream = FailedWrite { write, reply };
                let r = if worker {
                    futures::executor::block_on(round_trip(stream, request.to_vec(), MAX))
                } else {
                    round_trip_blocking(&mut stream, request, MAX)
                };
                match r {
                    Ok(r) if passes => assert_eq!(r.body, b"part"),
                    Err(e) if !passes => assert!(e.starts_with("Write failed: "), "{e}"),
                    r => panic!("{write:?}, worker: {worker}: {:?}", r.map(|r| r.body)),
                }
            }
        }
    }

    /// 握手で止まる相手・送りを読まない相手（大きい要求の本文）でも、全体の期限で終わる
    #[test]
    fn b950_the_overall_deadline_covers_the_handshake_and_the_request() {
        let _ = crate::tls_provider::provider::default_provider().install_default();
        for (url, body) in [("https", 0), ("http", 32 << 20)] {
            let mut runs = vec![false];
            if runtime_available() {
                runs.push(true);
            }
            for worker in runs {
                // 受けずに待ち受けるだけの相手（接続はカーネルが受ける）
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let t = target(&format!("{url}://{}/", l.local_addr().unwrap()));
                let mut p = pending(0);
                p.call.body = vec![b'x'; body];
                let l300 = limits(300, MAX);
                let r = if worker {
                    crate::runtime::block_on(async move {
                        call_on_worker(&p, &t, TlsProfile::Verify, l300).await
                    })
                } else {
                    call_blocking(&p, &t, TlsProfile::Verify, l300)
                };
                assert_eq!(
                    r.map(|r| r.status_code),
                    Err("timed out after 300 ms".to_string()),
                    "{url}, worker: {worker}"
                );
            }
        }
    }

    /// 期限は呼び出しの全体に掛かる: 1 回の読みは必ず期限の内に終わる相手でも、期限で失敗する（読み 1 回ごとの期限だと、
    /// 約 10 秒後に 200 で終わる）
    #[test]
    fn b950_a_trickling_upstream_ends_at_the_overall_deadline() {
        if !runtime_available() {
            return;
        }
        let t = target(&format!("http://{}/", trickling_upstream()));
        let r = on_worker(t, TlsProfile::Verify, limits(300, MAX));
        assert_eq!(
            r.map(|r| r.status_code),
            Err("timed out after 300 ms".to_string())
        );
    }

    /// 同じことを、ブロッキングの経路（tick のスレッド）で
    #[test]
    fn b950_a_blocking_call_to_a_trickling_upstream_ends_at_the_overall_deadline() {
        let t = target(&format!("http://{}/", trickling_upstream()));
        let r = call_blocking(&pending(0), &t, TlsProfile::Verify, limits(300, MAX));
        assert_eq!(
            r.map(|r| r.status_code),
            Err("timed out after 300 ms".to_string())
        );
    }

    /// 溜める量の上限で止まり、接続を閉じる（終わらない本文を送る相手は、書けなくなって終わる）
    #[test]
    fn b950_an_endless_response_stops_at_the_body_limit() {
        fn endless() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<()>) {
            let (tx, closed) = std::sync::mpsc::channel();
            let addr = upstream(move |mut s, _| {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                while s.write_all(&[b'x'; 16 * 1024]).is_ok() {}
                let _ = tx.send(());
            });
            (addr, closed)
        }
        let mut runs = vec![false];
        if runtime_available() {
            runs.push(true);
        }
        for worker in runs {
            let (addr, closed) = endless();
            let t = target(&format!("http://{addr}/"));
            let l = limits(30_000, 100_000);
            let r = if worker {
                on_worker(t, TlsProfile::Verify, l)
            } else {
                call_blocking(&pending(0), &t, TlsProfile::Verify, l)
            };
            assert_eq!(
                r.map(|r| r.body.len()),
                Err("response body exceeds the 100000 byte limit".to_string()),
                "worker: {worker}"
            );
            closed
                .recv_timeout(Duration::from_secs(30))
                .expect("the connection was not closed");
        }
    }

    /// 失敗はゲストへの 504 と理由になる（期限・量の上限・接続の拒否で同じ形）
    #[test]
    fn b950_a_failed_call_is_a_504_with_the_reason() {
        // 開いているかもしれないポートを避け、待ち受けない番号へつなぐ
        let t = target("http://127.0.0.1:1/");
        let mut responses = vec![execute_http_call_safe(
            &pending(20_000),
            &t,
            TlsProfile::Verify,
        )];
        if runtime_available() {
            responses.push(crate::runtime::block_on(execute_http_call_on_worker(
                pending(20_000),
                t,
                TlsProfile::Verify,
            )));
        }
        for r in responses {
            assert_eq!(r.status_code, 504);
            assert_eq!(r.headers, fields(&[("x-wasm-error", "http_call_failed")]));
            let body = String::from_utf8(r.body).unwrap();
            assert!(
                body.starts_with("HTTP call failed: Connection failed: "),
                "{body}"
            );
        }
    }

    /// 呼び出しを待つ間、同じワーカーの別のタスクが進む（相手は、そのタスクの合図を受けてから答える）
    #[test]
    fn b950_other_tasks_run_while_a_call_waits() {
        if !runtime_available() {
            return;
        }
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let (asked, request_seen) = std::sync::mpsc::channel::<String>();
        let addr = upstream(move |mut s, req| {
            let _ = asked.send(req);
            if gate.recv_timeout(Duration::from_secs(30)).is_ok() {
                write_ok(&mut s);
            }
        });
        let r = crate::runtime::block_on(async move {
            crate::runtime::spawn(async move {
                // 要求が相手に届いてから（呼び出しが応答を待っている間に）合図する
                while request_seen.try_recv().is_err() {
                    crate::runtime::sleep(Duration::from_millis(1)).await;
                }
                let _ = go.send(());
            });
            let t = target(&format!("http://{addr}/"));
            call_on_worker(&pending(0), &t, TlsProfile::Verify, limits(60_000, MAX)).await
        });
        assert_eq!(r.map(|r| r.body), Ok(b"ok".to_vec()));
    }

    /// 名前解決のスレッド群が全部塞がっていても、IP の相手への呼び出しは通る（スレッド群を使わない）
    #[test]
    fn b950_calls_do_not_use_the_name_resolution_threads() {
        use std::sync::{Arc, Mutex};
        if !runtime_available() {
            return;
        }
        let addr = upstream(|mut s, _| write_ok(&mut s));
        let _own = crate::runtime::offload::own_pools::OwnPools::install();
        let r = crate::runtime::block_on(async move {
            let (open, gate) = std::sync::mpsc::channel::<()>();
            let gate = Arc::new(Mutex::new(gate));
            for _ in 0..64 {
                let gate = Arc::clone(&gate);
                crate::runtime::spawn(crate::runtime::offload::offload_network(move || {
                    let _ = gate.lock().unwrap_or_else(|e| e.into_inner()).recv();
                }));
            }
            crate::runtime::yield_now().await;
            let t = target(&format!("http://{addr}/"));
            let r = call_on_worker(&pending(0), &t, TlsProfile::Verify, limits(30_000, MAX)).await;
            drop(open);
            r
        });
        assert_eq!(r.map(|r| r.body), Ok(b"ok".to_vec()));
    }

    /// 待っているフューチャが落ちたら、接続を閉じる（相手が切断を見る）
    #[test]
    fn b950_dropping_the_call_closes_the_connection() {
        if !runtime_available() {
            return;
        }
        let (asked, request_seen) = std::sync::mpsc::channel::<()>();
        let (tx, closed) = std::sync::mpsc::channel::<bool>();
        let addr = upstream(move |mut s, _| {
            let _ = asked.send(());
            // 答えずに待つ。切断なら EOF か RST、期限（30 秒）なら `WouldBlock`・`TimedOut`
            let end = s.read(&mut [0u8; 16]);
            let gone = match end {
                Ok(n) => n == 0,
                Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            };
            let _ = tx.send(gone);
        });
        let gone = crate::runtime::block_on(async move {
            let t = target(&format!("http://{addr}/"));
            let p = pending(0);
            {
                let call = std::pin::pin!(call_on_worker(
                    &p,
                    &t,
                    TlsProfile::Verify,
                    limits(60_000, MAX)
                ));
                let seen = std::pin::pin!(async {
                    while request_seen.try_recv().is_err() {
                        crate::runtime::sleep(Duration::from_millis(1)).await;
                    }
                });
                match futures::future::select(call, seen).await {
                    futures::future::Either::Left((r, _)) => {
                        panic!("the call ended early: {:?}", r.map(|r| r.status_code))
                    }
                    futures::future::Either::Right(_) => {}
                }
            }
            // ランタイムを動かしたまま待つ
            let until = Instant::now() + Duration::from_secs(40);
            loop {
                match closed.try_recv() {
                    Ok(gone) => return gone,
                    Err(_) if Instant::now() < until => {
                        crate::runtime::sleep(Duration::from_millis(1)).await
                    }
                    Err(_) => return false,
                }
            }
        });
        assert!(gone, "the upstream did not see the connection close");
    }

    /// ホスト名の上流へもつながる（プロキシと同じ名前解決を通す）。`Host` は設定のホスト名
    #[test]
    fn b950_calls_reach_a_host_name_upstream() {
        if !runtime_available() {
            return;
        }
        let (asked, request_seen) = std::sync::mpsc::channel::<String>();
        let addr = upstream(move |mut s, req| {
            let _ = asked.send(req);
            write_ok(&mut s);
        });
        let t = target(&format!("http://localhost:{}/", addr.port()));
        assert!(t.socket_addr.is_none());
        let r = on_worker(t, TlsProfile::Verify, limits(30_000, MAX));
        assert_eq!(r.map(|r| r.body), Ok(b"ok".to_vec()));
        let req = request_seen.recv().unwrap();
        assert!(
            req.starts_with("GET /call HTTP/1.1\r\nHost: localhost\r\n"),
            "{req}"
        );
    }

    /// 自己署名の TLS の上流（`localhost`）へ 1 回呼ぶ。`own_ca` はその証明書を上流の `tls_ca` にする
    fn tls_call(
        worker: bool,
        own_ca: bool,
        reply: &'static [u8],
        close_notify: bool,
    ) -> Result<HttpCallResponse, String> {
        // 試験のビルドは暗号プロバイダの feature が 2 つ有効なので、既定を選んでおく
        let _ = crate::tls_provider::provider::default_provider().install_default();
        let (addr, cert) = crate::test_tls_upstream::upstream(1, reply, close_notify);
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let der = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(&cert)
        };
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(
            &ca,
            format!("-----BEGIN CERTIFICATE-----\n{der}\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        let tls = if own_ca {
            let settings: crate::upstream_tls::UpstreamTlsSettings =
                toml::from_str(&format!("tls_ca = {:?}", ca.to_str().unwrap())).unwrap();
            TlsProfile::Custom(crate::upstream_tls::intern(&settings, false).unwrap())
        } else {
            TlsProfile::Verify
        };
        let t = target(&format!("https://{addr}/")).with_sni_name(Some("localhost".to_string()));
        if worker {
            on_worker(t, tls, limits(30_000, MAX))
        } else {
            call_blocking(&pending(0), &t, tls, limits(30_000, MAX))
        }
    }

    /// TLS の上流は、その上流の設定（`tls_ca`・`sni_name`）で検証する。既定の信頼アンカーでは断る
    #[test]
    fn b950_tls_calls_use_the_tls_settings_of_the_upstream() {
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let mut runs = vec![false];
        if runtime_available() {
            runs.push(true);
        }
        for worker in runs {
            assert_eq!(
                tls_call(worker, true, REPLY, true).map(|r| r.body),
                Ok(b"ok".to_vec()),
                "worker: {worker}"
            );
            let e = tls_call(worker, false, REPLY, true)
                .map(|r| r.status_code)
                .unwrap_err();
            assert!(e.contains("certificate"), "worker: {worker}: {e}");
        }
    }

    /// 長さの無い応答は、TLS の close_notify を受けて終わったときだけ渡す（無ければ切り詰めかもしれない）
    #[test]
    fn b950_a_tls_response_without_a_length_needs_close_notify() {
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nuntil close";
        let mut runs = vec![false];
        if runtime_available() {
            runs.push(true);
        }
        for worker in runs {
            assert_eq!(
                tls_call(worker, true, REPLY, true).map(|r| r.body),
                Ok(b"until close".to_vec()),
                "worker: {worker}"
            );
            assert_eq!(
                tls_call(worker, true, REPLY, false).map(|r| r.body),
                Err("connection closed in the middle of the response body".to_string()),
                "worker: {worker}"
            );
        }
    }
}
