// F-188
//! Common code through which the HTTP/1.1, HTTP/2 and HTTP/3 paths call `Backend::Handler`.

use super::handler::HandlerEntry;
use super::request::{split_target, HttpVersion, Request};
use super::response::Response;
use bytes::Bytes;
use futures::FutureExt;
use std::net::IpAddr;

fn parse_client_ip(client_ip: &str) -> IpAddr {
    client_ip
        .parse::<IpAddr>()
        .unwrap_or(IpAddr::from([0, 0, 0, 0]))
}

/// Builds a request (`target` is the `:path` or request line, including the query).
pub(crate) fn build_request(
    method: Bytes,
    target: Bytes,
    headers: Vec<(Bytes, Bytes)>,
    body: Bytes,
    client_ip: &str,
    version: HttpVersion,
) -> Request {
    build_request_from(
        method,
        target,
        headers,
        body,
        parse_client_ip(client_ip),
        version,
    )
}

/// Like [`build_request`], for a caller that already has the parsed client address.
pub(crate) fn build_request_from(
    method: Bytes,
    target: Bytes,
    headers: Vec<(Bytes, Bytes)>,
    body: Bytes,
    client_ip: IpAddr,
    version: HttpVersion,
) -> Request {
    let (path, query) = split_target(&target);
    Request {
        method,
        path,
        query,
        headers,
        body,
        params: Vec::new(),
        client_ip,
        version,
        // HTTP/3 は常に TLS。HTTP/1.1・HTTP/2 は呼び出し側が接続を見て立てる（B-204）
        tls: version == HttpVersion::Http3,
        body_stream: None,
        protocol: None,
        extensions: Default::default(),
    }
}

// F-202: 今は tokio 互換レイヤーの包んだ Waker だけ。
/// State kept per connection and reused across requests.
#[derive(Default)]
pub(crate) struct CallCache {
    #[cfg(feature = "tokio-compat")]
    waker: crate::tokio::waker::SafeWakerCache,
    // F-261: HTTP/1.1 の経路が要求ごとに立てる（`Connection: upgrade`・`Upgrade` があり、HTTP/1.1 で本文が無い）。
    // HTTP/2・HTTP/3 は既定の false のまま（アップグレードは 400）。
    pub(crate) upgrade_allowed: bool,
    // F-261: 101 を書いた後に接続を渡す関数（HTTP/1.1 の接続のループが受け取る）。
    pub(crate) pending_upgrade: Option<super::upgrade::UpgradeFn>,
    // 文字列から読んだクライアントのアドレス（接続の間変わらないので最初の要求で 1 回だけ読む）
    client_ip: Option<IpAddr>,
}

impl CallCache {
    /// The connection's client address (`client_ip` must be the same string for the whole connection).
    pub(crate) fn client_ip(&mut self, client_ip: &str) -> IpAddr {
        *self
            .client_ip
            .get_or_insert_with(|| parse_client_ip(client_ip))
    }

    #[cfg(feature = "tokio-compat")]
    pub(crate) fn waker_cache(&mut self) -> &mut crate::tokio::waker::SafeWakerCache {
        &mut self.waker
    }
}

/// Calls the handler. A body over the limit gives 413 and a handler panic gives 500; for HEAD the body is dropped
/// and `content-length` carries the original length.
/// `comp` is the route's compression (`Backend::Handler`; `None` when off).
pub(crate) async fn call(
    entry: &HandlerEntry,
    req: Request,
    comp: Option<&crate::config::CompressionConfig>,
) -> Response {
    call_with(entry, req, &mut CallCache::default(), comp).await
}

/// Like [`call`], but uses the per-connection [`CallCache`] (reduces per-request allocation on HTTP/1.1 keep-alive).
pub(crate) async fn call_with(
    entry: &HandlerEntry,
    req: Request,
    cache: &mut CallCache,
    comp: Option<&crate::config::CompressionConfig>,
) -> Response {
    if req.body.len() > super::app::max_body_size() {
        return Response::error(413, "Payload Too Large");
    }
    let head = &req.method[..] == b"HEAD";
    // F-270: 圧縮するルートだけ、要求が handler へ移る前に Accept-Encoding を取っておく（参照カウントのみ）
    let accept = match comp {
        Some(_) => super::compress::accept_encoding(&req.headers),
        None => None,
    };
    // tokio 互換レイヤー（F-198）: ハンドラの中で使う同期プリミティブ・チャネルが別スレッドから
    // 起こしても、所有スレッドで再開するように Waker を包む
    #[cfg(feature = "tokio-compat")]
    let fut = crate::tokio::waker::WithSafeWakerIn::new(entry.call(req), &mut cache.waker);
    #[cfg(not(feature = "tokio-compat"))]
    let fut = {
        let _ = cache;
        entry.call(req)
    };
    let mut resp = match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(r) => r,
        Err(_) => {
            ftlog::error!("[api] handler '{}' panicked", entry.name);
            Response::error(500, "Internal Server Error")
        }
    };
    // F-261: アップグレードの応答のときだけ検査する（通常の応答は `Option` の確認 1 回）
    if resp.upgrade.is_some() {
        super::upgrade::check_response(&mut resp, cache.upgrade_allowed && !head);
    } else if resp.stream.is_none() {
        // B-464: 溜めた本文の応答のフレーミングは本文から決める。ハンドラが付けた Transfer-Encoding は落とし、HEAD 以外は
        // Content-Length も落として本文の長さで付け直す（HTTP/1.1 の head を書くとき）。上流の応答のヘッダをそのまま返す
        // ハンドラ・tower のサービスは `transfer-encoding: chunked` を残したまま復号した本文を返し、HTTP/1.1 では本文が
        // chunk の見出し・終わりとして読まれた（本文の中の応答が次の要求への応答になった）。確保は無い
        resp.headers.retain(|(n, _)| {
            !(n.eq_ignore_ascii_case(b"transfer-encoding")
                || (!head && n.eq_ignore_ascii_case(b"content-length")))
        });
    }
    // F-267: ストリーミング応答の after_send は本文のストリームと一緒に持ち回す（ストリームを送り終えて捨てたときに呼ぶ）
    if resp.stream.is_some() && resp.after_send.is_some() {
        let a = resp.after_send.take();
        let s = resp.stream.take().expect("checked");
        resp.stream = Some(Box::pin(AfterSendStream {
            inner: s,
            _after: a,
        }));
    }
    let mut head_encoded = false;
    if let (Some(c), Some(a)) = (comp, accept.as_deref()) {
        if head {
            // HEAD は本文を圧縮せず、GET と同じヘッダだけ付ける（圧縮した長さは分からないので content-length も付けない）
            head_encoded = super::compress::apply_head(&mut resp, Some(a), c);
        } else {
            super::compress::apply(&mut resp, Some(a), c);
        }
    }
    if head {
        // HEAD はストリームを送らない（drop でハンドラ側の生成を止める）。長さは不明なので付けない。
        if resp.stream.take().is_some() {
            // HTTP/1.1 の HEAD でも GET と同じく chunked と示す（HTTP/2・HTTP/3 では取り除かれる）
            resp.headers.push((
                Bytes::from_static(b"transfer-encoding"),
                Bytes::from_static(b"chunked"),
            ));
            return resp;
        }
        let len = resp.body.len();
        resp.body = Bytes::new();
        if !head_encoded
            && !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length"))
        {
            let mut buf = itoa::Buffer::new();
            resp.headers.push((
                Bytes::from_static(b"content-length"),
                Bytes::copy_from_slice(buf.format(len).as_bytes()),
            ));
        }
    }
    resp
}

// F-267
/// A body stream that runs the response's after-send callbacks when it is dropped.
struct AfterSendStream {
    inner: super::stream::BodyStream,
    _after: Option<Box<super::response::AfterSend>>,
}

impl futures::Stream for AfterSendStream {
    type Item = super::stream::BodyChunk;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        futures::Stream::poll_next(self.inner.as_mut(), cx)
    }
}

// F-288: HTTP/2・HTTP/3 の拡張 CONNECT（WebSocket over HTTP/2・HTTP/3）をハンドラへ渡す。ハンドラが `:protocol` と
// 同じプロトコルへのアップグレードを返したら 200 を送り、ストリームの上でアップグレードの関数を動かす。
// それ以外の応答はそのまま返す。戻り値 `(status, 応答の本文のバイト数, 要求のバイト数)`。
/// Serves an extended CONNECT request (RFC 8441 / RFC 9220) on a handler route.
pub(crate) async fn serve_extended_connect(
    req: &crate::proxy::ws_tunnel::TunnelRequest,
    entry: &HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    out: crate::proxy::ws_tunnel::TunnelOut,
) -> (u16, u64, u64) {
    use super::stream::BodyChunk;
    use futures::StreamExt;
    let mut headers = req.headers.clone();
    if !req.authority.is_empty() && !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(b"host")) {
        headers.push((Bytes::from_static(b"host"), req.authority.clone()));
    }
    let version = if out.is_h3() {
        HttpVersion::Http3
    } else {
        HttpVersion::Http2
    };
    let mut r = build_request(
        Bytes::from_static(b"CONNECT"),
        req.path.clone(),
        headers,
        Bytes::new(),
        req.client_ip(&out),
        version,
    );
    r.tls = req.tls;
    r.protocol = Some(req.protocol.clone());
    let mut cache = CallCache {
        upgrade_allowed: true,
        ..Default::default()
    };
    let mut resp = call_with(entry, r, &mut cache, comp).await;
    h2_h3_headers(&mut resp);
    if let Some(up) = resp.upgrade.take() {
        if up.protocol.eq_ignore_ascii_case(&req.protocol) {
            // 拡張 CONNECT の成功は 200（101 ではない）。ハンドシェイクの鍵の応答は HTTP/1.1 だけのもの
            let headers: Vec<(Bytes, Bytes)> = resp
                .headers
                .drain(..)
                .filter(|(n, _)| {
                    !n.eq_ignore_ascii_case(b"sec-websocket-accept")
                        && !n.eq_ignore_ascii_case(b"content-length")
                })
                .collect();
            if out.head(200, headers, true, false).await.is_err() {
                return (0, 0, 0);
            }
            // アップグレードの関数に渡す文字列（前と同じく 1 回だけ作る。HTTP/2 は `out` の接続のものを読むので先に写す）
            let client_ip = req.client_ip(&out).to_string();
            super::upgrade::run_on_stream(up.on_upgrade, req_rx, out, client_ip).await;
            return (200, 0, 0);
        }
        // 開発時の誤り: 要求と違うプロトコルへのアップグレード
        ftlog::warn!(
            "[api] a handler answered an extended CONNECT for '{}' with an upgrade to '{}'",
            String::from_utf8_lossy(&req.protocol),
            String::from_utf8_lossy(&up.protocol)
        );
        resp = Response::error(500, "Internal Server Error");
        h2_h3_headers(&mut resp);
    }
    // アップグレードしなかった（認可の失敗・400 等）: 応答をそのまま返す
    let status = resp.status_code();
    let stream = resp.take_stream();
    let body = std::mem::take(&mut resp.body);
    let headers = std::mem::take(&mut resp.headers);
    let end = stream.is_none() && body.is_empty();
    if out.head(status, headers, true, end).await.is_err() {
        return (status, 0, 0);
    }
    let mut sent = body.len() as u64;
    if !body.is_empty() && out.body(body).await.is_err() {
        return (status, sent, 0);
    }
    if let Some(mut stream) = stream {
        while let Some(chunk) = stream.next().await {
            match chunk {
                BodyChunk::Data(b) => {
                    sent += b.len() as u64;
                    if out.body(b).await.is_err() {
                        break;
                    }
                }
                BodyChunk::Trailers(_) => break,
                BodyChunk::Abort(_) => {
                    out.reset().await;
                    break;
                }
            }
        }
    }
    (status, sent, 0)
}

/// Lowercases header names for HTTP/2 and HTTP/3 and removes connection-specific headers (RFC 9113 section 8.2.2).
pub(crate) fn h2_h3_headers(resp: &mut Response) {
    resp.headers.retain(|(n, _)| {
        !(n.eq_ignore_ascii_case(b"connection")
            || n.eq_ignore_ascii_case(b"keep-alive")
            || n.eq_ignore_ascii_case(b"transfer-encoding")
            || n.eq_ignore_ascii_case(b"upgrade")
            || n.eq_ignore_ascii_case(b"proxy-connection"))
    });
    lowercase_names(&mut resp.headers);
}

/// Lowercases field names (HTTP/2 and HTTP/3 headers and trailers). Nothing is allocated if they are already lowercase.
pub(crate) fn lowercase_names(fields: &mut [(Bytes, Bytes)]) {
    for (n, _) in fields.iter_mut() {
        if n.iter().any(|b| b.is_ascii_uppercase()) {
            *n = Bytes::from(n.to_ascii_lowercase());
        }
    }
}

// F-197: ストリーミング応答は chunked。
/// Builds the HTTP/1.1 response head (status line through the blank line). `Content-Length` is set from the body
/// length (`call` removes a handler's own value except for HEAD, where it carries the length of the dropped body). A
/// streaming response uses `Transfer-Encoding: chunked`.
pub(crate) fn http1_head(resp: &Response, keep_alive: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + resp.headers.len() * 32);
    write_http1_head(&mut out, resp, keep_alive);
    out
}

// F-202
/// Writes [`http1_head`] to the end of `out` (the caller supplies a pooled buffer).
/// Whether the response is chunked is decided by `resp.stream`, so call this before taking the stream out.
pub(crate) fn write_http1_head(out: &mut Vec<u8>, resp: &Response, keep_alive: bool) {
    // ヘッダの `transfer-encoding: chunked` は、`call` が HEAD でストリームを落としたときの印（本文は空）だけ。
    // 本文のある応答を chunked と書くと、本文がフレーミングとして読まれる（B-464）
    let chunked = resp.stream.is_some()
        || (resp.body.is_empty()
            && resp.headers.iter().any(|(n, v)| {
                n.eq_ignore_ascii_case(b"transfer-encoding") && v.eq_ignore_ascii_case(b"chunked")
            }));
    out.extend_from_slice(b"HTTP/1.1 ");
    let mut buf = itoa::Buffer::new();
    out.extend_from_slice(buf.format(resp.status).as_bytes());
    out.push(b' ');
    out.extend_from_slice(reason_phrase(resp.status).as_bytes());
    out.extend_from_slice(b"\r\n");
    let mut has_len = false;
    for (n, v) in &resp.headers {
        // B-318: CR・LF を含むヘッダは書かない（ハンドラはデコード済みのクエリ・パスを返し得る）
        if n.eq_ignore_ascii_case(b"connection")
            || n.eq_ignore_ascii_case(b"transfer-encoding")
            || !crate::http_utils::is_writable_h1_field(n, v)
        {
            continue;
        }
        if n.eq_ignore_ascii_case(b"content-length") {
            if chunked {
                continue;
            }
            has_len = true;
        }
        out.extend_from_slice(n);
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    if chunked && !(resp.status == 204 || resp.status == 304 || resp.status < 200) {
        out.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    } else if !has_len && !(resp.status == 204 || resp.status == 304 || resp.status < 200) {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(buf.format(resp.body.len()).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if keep_alive {
        out.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    } else {
        out.extend_from_slice(b"Connection: close\r\n\r\n");
    }
}

/// Reason phrases (adds the ones commonly used by APIs to the main table).
fn reason_phrase(status: u16) -> &'static str {
    match status {
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        303 => "See Other",
        406 => "Not Acceptable",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        415 => "Unsupported Media Type",
        418 => "I'm a teapot",
        422 => "Unprocessable Content",
        423 => "Locked",
        428 => "Precondition Required",
        501 => "Not Implemented",
        _ => crate::http_utils::status_reason_phrase(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http1_head_serialization() {
        let r = Response::text("hi").with_header("X-A", "1");
        let h = String::from_utf8(http1_head(&r, true)).unwrap();
        assert!(h.starts_with("HTTP/1.1 200 OK\r\n"), "{}", h);
        assert!(h.contains("content-type: text/plain; charset=utf-8\r\n"));
        assert!(h.contains("X-A: 1\r\n"));
        assert!(h.contains("Content-Length: 2\r\n"));
        assert!(h.ends_with("Connection: keep-alive\r\n\r\n"));
        let h = String::from_utf8(http1_head(&Response::no_content(), false)).unwrap();
        assert!(!h.contains("Content-Length"), "{}", h);
    }

    #[test]
    fn http1_head_streaming_is_chunked() {
        let r = Response::stream(200, futures::stream::empty()).with_header("content-length", "5");
        let h = String::from_utf8(http1_head(&r, true)).unwrap();
        assert!(h.contains("Transfer-Encoding: chunked\r\n"), "{}", h);
        assert!(!h.to_ascii_lowercase().contains("content-length"), "{}", h);
    }

    #[test]
    fn head_drops_stream() {
        let entry = crate::api::handler::HandlerEntry::new(
            "s",
            "/",
            &["GET", "HEAD"],
            std::sync::Arc::new(|_req: Request| -> crate::api::handler::HandlerFuture {
                Box::pin(async {
                    Response::stream(
                        200,
                        futures::stream::iter(vec![crate::api::stream::BodyChunk::Data(
                            Bytes::from_static(b"x"),
                        )]),
                    )
                })
            }),
            Default::default(),
        )
        .unwrap();
        let req = build_request(
            Bytes::from_static(b"HEAD"),
            Bytes::from_static(b"/"),
            Vec::new(),
            Bytes::new(),
            "127.0.0.1",
            HttpVersion::Http11,
        );
        let resp = futures::executor::block_on(call(&entry, req, None));
        assert!(!resp.is_streaming());
        let h = String::from_utf8(http1_head(&resp, true)).unwrap();
        assert!(h.contains("Transfer-Encoding: chunked\r\n"), "{}", h);
    }

    // B-464: 溜めた本文の応答にハンドラが付けた Transfer-Encoding・食い違う Content-Length は使わない
    #[test]
    fn buffered_body_framing_ignores_handler_te_and_length() {
        let entry = crate::api::handler::HandlerEntry::new(
            "te",
            "/",
            &["GET", "HEAD"],
            std::sync::Arc::new(|_req: Request| -> crate::api::handler::HandlerFuture {
                Box::pin(async {
                    Response::text("0\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nevil")
                        .with_header("transfer-encoding", "chunked")
                        .with_header("content-length", "3")
                })
            }),
            Default::default(),
        )
        .unwrap();
        let req = |m: &'static [u8]| {
            build_request(
                Bytes::from_static(m),
                Bytes::from_static(b"/"),
                Vec::new(),
                Bytes::new(),
                "127.0.0.1",
                HttpVersion::Http11,
            )
        };
        let resp = futures::executor::block_on(call(&entry, req(b"GET"), None));
        let h = String::from_utf8(http1_head(&resp, true)).unwrap();
        assert!(
            !h.to_ascii_lowercase().contains("transfer-encoding"),
            "{}",
            h
        );
        assert!(
            h.contains(&format!("Content-Length: {}\r\n", resp.body.len())),
            "{}",
            h
        );
        assert_eq!(
            h.to_ascii_lowercase().matches("content-length").count(),
            1,
            "{}",
            h
        );
        // HEAD はハンドラの長さ（落とした本文の長さを示すもの）を残し、chunked にはしない
        let resp = futures::executor::block_on(call(&entry, req(b"HEAD"), None));
        let h = String::from_utf8(http1_head(&resp, true)).unwrap();
        assert!(
            !h.to_ascii_lowercase().contains("transfer-encoding"),
            "{}",
            h
        );
        assert!(h.contains("content-length: 3\r\n"), "{}", h);
        // 本文のある応答はヘッダが chunked と言っても chunked と書かない
        let r = Response::text("abc").with_header("transfer-encoding", "chunked");
        let h = String::from_utf8(http1_head(&r, true)).unwrap();
        assert!(!h.contains("Transfer-Encoding"), "{}", h);
        assert!(h.contains("Content-Length: 3\r\n"), "{}", h);
    }

    #[test]
    fn h2_header_normalization() {
        let mut r = Response::text("x")
            .with_header("X-Upper", "1")
            .with_header("Connection", "close");
        h2_h3_headers(&mut r);
        assert!(r
            .headers
            .iter()
            .all(|(n, _)| n.iter().all(|b| !b.is_ascii_uppercase())));
        assert!(r.header("connection").is_none());
    }
}
