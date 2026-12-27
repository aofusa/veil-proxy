//! HTTP/2 の要求方向のストリーミング（F-32）
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// F-32: HTTP/2 リクエスト方向ストリーミング
// ====================

/// 流す経路の上流への書き込みの期限（B-886）。進みの無い時間が [`WRITE_TIMEOUT`] を超えたら打ち切る。
///
/// タイマーは書き込みごとに張らず、要求に 1 つだけ持つ（書き込みが初めて待ったときに張る）。満了したときに、いまの
/// 書き込みが待ち始めてからの時間を見て、残りで張り直す（`src/l4/tls_relay.rs` の `relay` と同じ）。その場で終わる
/// 書き込みは時計もタイマーも触らない。待った書き込みは、poll ごとに粗い時計を読んで比べるだけで、満了の時刻より前は
/// タイマーを poll しない（`Sleep::poll` は poll のたびに Waker を複製して登録し直す）。タイマーに登録した Waker は
/// 張り直しまで使い続けるので、1 つの `UploadStall` は Waker が変わらない 1 つのタスクからだけ使う。
///
/// 期限を数え直すのは [`bound`](Self::bound) に渡した Future が終わったときだけで、その中の途中の進みでは数え直さない。
/// 見出しの `write_all` 全体と、ユーザー空間の TLS の `write` 1 回（最大 約 64 KiB）は、30 秒で終わらなければ打ち切る
#[cfg(feature = "http2")]
#[derive(Default)]
pub(super) struct UploadStall {
    /// 張ってあるタイマーと、その満了の時刻
    sleep: Option<(crate::runtime::time::Sleep, std::time::Instant)>,
}

#[cfg(feature = "http2")]
impl UploadStall {
    /// 1 回の書き込みを待つ。期限を超えて終わらなければ `None`（書き込みの Future は drop されて取り消される。接続は
    /// 使い回さない）。`async fn` にしない: 引数の Future が、受け取った場所と `pin!` の場所の 2 か所に置かれて、呼び出し側の
    /// Future が太る。`Unpin` でない書き込みは、呼び出し側で `pin!` して渡す
    pub(super) fn bound<'a, F: std::future::Future + Unpin + 'a>(
        &'a mut self,
        mut write: F,
    ) -> impl std::future::Future<Output = Option<F::Output>> + 'a {
        let mut pending_since = None;
        std::future::poll_fn(move |cx| {
            let waited = pending_since.map(|since| (since, crate::runtime::time::coarse_now()));
            // 期限を過ぎた書き込みは、試す前に打ち切る。reactor の書き込みは poll のたびに send(2) を試すので、期限の
            // タイマーで起きたときに試すと、カーネルが端数を受け付けて次の書き込みで期限を数え直す（2 期間になる）
            if let Some((since, now)) = waited {
                if now.saturating_duration_since(since) >= WRITE_TIMEOUT {
                    return std::task::Poll::Ready(None);
                }
            }
            if let std::task::Poll::Ready(r) = std::pin::Pin::new(&mut write).poll(cx) {
                return std::task::Poll::Ready(Some(r));
            }
            let (since, now) = waited.unwrap_or_else(|| {
                let now = crate::runtime::time::coarse_now();
                pending_since = Some(now);
                (now, now)
            });
            self.poll_expired(cx, since, now).map(|()| None)
        })
    }

    fn poll_expired(
        &mut self,
        cx: &mut std::task::Context<'_>,
        since: std::time::Instant,
        now: std::time::Instant,
    ) -> std::task::Poll<()> {
        use std::future::Future;
        // 満了の時刻より前は、登録済みのタイマーが同じタスクを起こす
        if matches!(self.sleep, Some((_, until)) if now < until) {
            return std::task::Poll::Pending;
        }
        loop {
            let (sleep, _) = self.sleep.get_or_insert_with(|| {
                (
                    crate::runtime::time::sleep(WRITE_TIMEOUT),
                    now + WRITE_TIMEOUT,
                )
            });
            if std::pin::Pin::new(sleep).poll(cx).is_pending() {
                return std::task::Poll::Pending;
            }
            let idle = now.saturating_duration_since(since);
            match WRITE_TIMEOUT.checked_sub(idle) {
                Some(rest) if !rest.is_zero() => {
                    self.sleep = Some((crate::runtime::time::Sleep::tick(rest), now + rest))
                }
                _ => {
                    // 使い切った `Sleep` は残さない（poll し直すと起こされないまま `Pending` になる）
                    self.sleep = None;
                    return std::task::Poll::Ready(());
                }
            }
        }
    }
}

/// [`next_upload_chunk`] の結果
#[cfg(feature = "http2")]
pub(super) enum UploadStep {
    Chunk(Bytes),
    /// 本文が終わった（か、途中で切れた）
    End,
    /// 上流の早い応答か切断が来た
    EarlyReply,
}

/// 要求の本文の次の塊を待つ。塊が先に在れば上流は見ず、待つ間だけ上流の早い応答と切断も見る（B-911）
#[cfg(feature = "http2")]
pub(super) async fn next_upload_chunk<B: UpstreamSocket>(
    req_rx: &crate::stream_channel::Receiver<Bytes>,
    backend: &mut B,
    watch: &mut ReplyWatch,
) -> UploadStep {
    use std::task::Poll;
    std::future::poll_fn(|cx| match req_rx.poll_recv(cx) {
        Poll::Ready(Some(chunk)) => Poll::Ready(UploadStep::Chunk(chunk)),
        Poll::Ready(None) => Poll::Ready(UploadStep::End),
        Poll::Pending => watch
            .poll_waiting(backend, cx)
            .map(|()| UploadStep::EarlyReply),
    })
    .await
}

/// 所有バッファ（`Bytes`）をバックエンドへ全量書き込む（部分書き込みを正しく処理）。
///
/// 共通の `write_all`（io.rs）は単一 `write` 前提で部分書き込み時に誤動作するため、
/// ストリーミング経路では本ヘルパーで `write` をループ呼びする。`Bytes` は `advance` で
/// ゼロコピーに前進できるため、再アロケーション・再コピーは発生しない。
///
/// 進みの無い時間が期限を超えたら `TimedOut`（[`UploadStall`]。部分書き込みのたびに数え直す。B-886）。
#[cfg(feature = "http2")]
pub(super) async fn backend_write_all_bytes<B>(
    backend: &mut B,
    mut buf: Bytes,
    stall: &mut UploadStall,
    watch: &mut ReplyWatch,
) -> io::Result<()>
where
    B: UpstreamSocket,
{
    use bytes::Buf;
    while !buf.is_empty() {
        let len = buf.len();
        let (res, returned) = match stall.bound(watch.write(backend, buf)).await {
            Some(Some(r)) => r,
            // B-911: 書けない間に、上流の早い応答か切断が来た
            Some(None) => return Err(io::ErrorKind::ConnectionAborted.into()),
            None => return Err(io::ErrorKind::TimedOut.into()),
        };
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "backend write returned 0",
                ));
            }
            Ok(n) if n >= len => return Ok(()),
            Ok(n) => {
                let mut b = returned;
                b.advance(n);
                buf = b;
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                buf = returned;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 溜めた要求（見出しと本文）がこの大きさ以下なら、期限も見張りも付けずに書く（B-928）。送信の列が空いていれば、
/// 送信の列と上流の受信バッファに収まるので、上流が本文を読まなくても書き終わる。ふつうの要求にはタイマーの登録を足さない
// 例外は 2 つ（B-1169 で塞ぐ）: プールの接続で前の要求の本文が送信の列に残っている時と、送信バッファの小さい上流
// （FreeBSD・macOS の Unix ドメインソケット。未実測）
#[cfg(feature = "http2")]
pub(super) const UNGUARDED_REQUEST_MAX: usize = 16 * 1024;

/// 溜めた要求を上流へ書いた結果
#[cfg(feature = "http2")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BufferedWrite {
    /// 書き切った
    Sent,
    /// 書けなかったか、上流の早い応答・切断を見て止めた
    Broken,
    /// 進みの無い時間が期限を超えた
    TimedOut,
}

/// 溜めた大きい要求を上流へ書く（B-885・B-928）。書き込みの期限（進みの無い時間が [`WRITE_TIMEOUT`]。部分書き込みの
/// たびに数え直す。B-886 と同じ）と、書いている間の上流の早い応答・切断の見張り（B-911。`watch_early` が偽なら見ない）を
/// 付ける。
///
/// 戻り値のバッファは、書き込みを取り消したとき（`TimedOut`・見張りが止めた `Broken`）は空（取り消した書き込みが持って
/// いる）。要求を送り直す呼び出し側は、`watch_early` を偽にして、`Broken` のときだけ送り直す
#[cfg(feature = "http2")]
pub(super) async fn write_buffered_request<B>(
    backend: &mut B,
    request: Vec<u8>,
    watch_early: bool,
) -> (BufferedWrite, Vec<u8>)
where
    B: UpstreamSocket,
{
    let total = request.len();
    let mut written = 0;
    let mut buf = crate::runtime::buf::SlicedIoBuf::new(request);
    let mut stall = UploadStall::default();
    let mut watch = ReplyWatch::new(watch_early);
    while written < total {
        let (res, returned) = match stall.bound(watch.write(backend, buf)).await {
            Some(Some(r)) => r,
            Some(None) => return (BufferedWrite::Broken, Vec::new()),
            None => return (BufferedWrite::TimedOut, Vec::new()),
        };
        buf = returned;
        match res {
            Ok(n) if n > 0 => {
                written += n;
                buf.advance(n);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
            _ => return (BufferedWrite::Broken, buf.into_inner()),
        }
    }
    // kqueue は、張った可読の登録が残すヒントを捨てる（この接続はプールへ戻す。`ReplyWatch::finish` はほかの核では
    // 待つので呼ばない）
    #[cfg(veil_poller_kqueue)]
    {
        let fd = backend.socket_fd();
        let _ = watch.finish(fd).await;
    }
    (BufferedWrite::Sent, buf.into_inner())
}

/// 1 つの DATA フレーム分のボディを chunked エンコードしてバックエンドへ送る。
///
/// チャンクサイズ行と終端 CRLF のみ小バッファを確保し、**ペイロード本体は受信フレームの
/// 所有バッファ（`Bytes`）をそのまま書き込む（ゼロコピー）**。`writev` 未実装のため 3 回の
/// `write` に分かれるが、ストリーミングバックエンドは Nagle 有効（nodelay 未設定）で
/// カーネルが結合するため実パケット数は抑えられる。
#[cfg(feature = "http2")]
pub(super) async fn send_backend_chunk<B>(
    backend: &mut B,
    data: Bytes,
    stall: &mut UploadStall,
    watch: &mut ReplyWatch,
) -> io::Result<()>
where
    B: UpstreamSocket,
{
    if data.is_empty() {
        return Ok(());
    }
    let mut header = Vec::with_capacity(18);
    push_chunk_size_line(&mut header, data.len());
    backend_write_all_bytes(backend, Bytes::from(header), stall, watch).await?;
    backend_write_all_bytes(backend, data, stall, watch).await?;
    backend_write_all_bytes(backend, Bytes::from_static(b"\r\n"), stall, watch).await?;
    Ok(())
}

/// HTTP/2 応答ヘッダーへ WASM レスポンスフィルタを適用（B-30）。`BODY_PHASE` は、この後に応答本文の段を必ず呼ぶか
/// （B-758。`h1_wasm_response_head` と同じ）
#[cfg(all(feature = "http2", feature = "wasm"))]
pub(super) async fn apply_h2_wasm_response_headers<const UPSTREAM: bool, const BODY_PHASE: bool>(
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    status: u16,
    header_store: Vec<(Bytes, Bytes)>,
) -> Result<Vec<(Bytes, Bytes)>, crate::wasm::LocalResponse> {
    if wasm_modules.is_empty() {
        return Ok(header_store);
    }
    // エンジンは要求の並びが持つもの（設定の Guard を Wasm の呼び出しの間持たない。B-501）
    let Some(wasm_engine) = wasm_modules.engine() else {
        return Ok(header_store);
    };
    // B-564: 応答の出どころ（`response.code_details`。`UPSTREAM` は呼び出し元が型で決める。Wasm の無いルートは上で返る）
    wasm_modules.set_response_origin(UPSTREAM);

    // WASM エンジン API（`src/wasm/engine.rs`）は `Vec<(Vec<u8>, Vec<u8>)>` 前提
    // （エンジン内部の型は本タスクの対象ファイル範囲外のため変更しない）。
    // wasm_modules が空でない稀なケースのみこの境界変換コストを払う。
    let vec_headers: Vec<(Vec<u8>, Vec<u8>)> = header_store
        .into_iter()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();

    let wasm_result = wasm_engine
        .on_response_headers_with_modules_async(wasm_modules, status, vec_headers, !BODY_PHASE)
        .await;

    match wasm_result {
        crate::wasm::FilterResult::Continue {
            headers: modified_headers,
            ..
        } => Ok(modified_headers
            .into_iter()
            .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
            .collect()),
        // 応答ヘッダの段のローカルレスポンス（B-300。呼び出し元が元の応答の代わりに送る）
        crate::wasm::FilterResult::LocalResponse(resp) => Err(resp),
    }
}

/// gRPC トレイラー（`grpc-status`/`grpc-message` 等）へ WASM レスポンスフィルタを適用（F-133）。
///
/// `wasm_modules` が空なら早期 return（追加コストなし）。トレイラー送出時点で
/// HEADERS/DATA は既に送出済みのため、`LocalResponse`/`Pause` は適用不能として
/// 警告ログのみ出し、トレイラーはそのまま（あるいは `Continue` の変更のみ反映して）通す。
#[cfg(all(feature = "http2", feature = "grpc", feature = "wasm"))]
pub(super) async fn apply_h2_wasm_response_trailers(
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    trailers: Vec<(Bytes, Bytes)>,
) -> Vec<(Bytes, Bytes)> {
    if wasm_modules.is_empty() {
        return trailers;
    }
    let Some(wasm_engine) = wasm_modules.engine() else {
        return trailers;
    };

    // WASM エンジン API は `Vec<(Vec<u8>, Vec<u8>)>` 前提（境界変換、上記と同様）。
    let vec_trailers: Vec<(Vec<u8>, Vec<u8>)> = trailers
        .iter()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();

    match wasm_engine
        .on_response_trailers_with_modules(wasm_modules, vec_trailers, wasm_modules.sessions())
        .await
    {
        crate::wasm::FilterResult::Continue { headers, .. } => headers
            .into_iter()
            .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
            .collect(),
        crate::wasm::FilterResult::LocalResponse(_) => {
            // gRPC トレイラー送出時点で HEADERS/DATA は送出済みのためローカルレスポンスは
            // 適用できない（既存の送出済みレスポンスを差し替えられない）。元のトレイラーを
            // そのまま通す（grpc-status 欠落によるクライアントハングを避ける）。
            crate::logging::log_throttled!(
                warn,
                "WASM module requested a local response on gRPC response trailers, \
                 but the response head is already sent; keeping the original trailers"
            );
            trailers
        }
    }
}

/// HTTP/2 静的応答（`type = "File"`・`mode = "memory"`）のステータス・ヘッダ・本文（B-32・B-266・F-286・F-287）。
/// 共通の `static_response::build_bytes_response` に `server`・`alt-svc` を足す。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_h2_static_response(
    sreq: &crate::static_response::StaticRequest<'_>,
    data: Bytes,
    mime_type: &str,
    validators: &crate::static_response::Validators,
    security: &SecurityConfig,
    compression: &CompressionConfig,
    static_ctx: Option<crate::static_response::StaticCtx<'_>>,
    memory: Option<&crate::static_response::MemoryContent>,
    force_vary: bool,
) -> (u16, Vec<(Bytes, Bytes)>, Bytes) {
    let (status, mut header_store, body) = crate::static_response::build_bytes_response(
        sreq,
        data,
        mime_type,
        validators,
        security,
        compression,
        static_ctx,
        memory,
        force_vary,
    );
    push_h2_static_server_headers(&mut header_store, security);
    (status, header_store, body)
}

/// 静的応答の `server`・`alt-svc`
#[cfg(feature = "http2")]
#[inline(always)]
pub(super) fn push_h2_static_server_headers(
    header_store: &mut Vec<(Bytes, Bytes)>,
    security: &SecurityConfig,
) {
    if let Some(ref g) = get_server_header_guard() {
        if !security.removes_response_header(b"server") {
            header_store.push((Bytes::from_static(b"server"), g.value_bytes()));
        }
    }
    // F-94: HTTP/3 広告（Alt-Svc）
    if let Some(g) = get_alt_svc_guard() {
        if !security.removes_response_header(b"alt-svc") {
            header_store.push((Bytes::from_static(b"alt-svc"), g.value_bytes()));
        }
    }
}

/// HTTP/2 用レスポンスボディ圧縮（`static_response::compress_body` と同じ。`None` は圧縮器の失敗）
#[cfg(all(feature = "http2", feature = "compression"))]
#[inline]
pub(super) fn compress_body_h2(
    body: &[u8],
    encoding: AcceptedEncoding,
    compression: &CompressionConfig,
) -> Option<Vec<u8>> {
    crate::static_response::compress_body(body, encoding, compression)
}

/// compression feature 無効時のスタブ
#[cfg(all(feature = "http2", not(feature = "compression")))]
#[inline]
pub(super) fn compress_body_h2(
    _body: &[u8],
    _encoding: AcceptedEncoding,
    _compression: &CompressionConfig,
) -> Option<Vec<u8>> {
    None
}

#[cfg(all(test, feature = "http2"))]
mod streaming_tests {
    use super::*;

    /// chunked チャンクサイズ行のエンコードが正しいこと（F-32 リクエストストリーミング）。
    #[test]
    fn test_push_chunk_size_line() {
        fn line(n: usize) -> Vec<u8> {
            let mut b = Vec::new();
            push_chunk_size_line(&mut b, n);
            b
        }
        assert_eq!(line(0), b"0\r\n");
        assert_eq!(line(1), b"1\r\n");
        assert_eq!(line(15), b"f\r\n");
        assert_eq!(line(16), b"10\r\n");
        assert_eq!(line(255), b"ff\r\n");
        assert_eq!(line(256), b"100\r\n");
        assert_eq!(line(65535), b"ffff\r\n");
        assert_eq!(line(16384), b"4000\r\n");
        // 既存バッファへの追記であること（前の内容を保持）
        let mut b = b"prefix".to_vec();
        push_chunk_size_line(&mut b, 16384);
        assert_eq!(b, b"prefix4000\r\n");
    }

    /// チャンクサイズ行が標準ライブラリの 16 進表現と一致すること（網羅確認）。
    #[test]
    fn test_push_chunk_size_line_matches_hex() {
        for n in [
            0usize, 1, 7, 9, 10, 16, 100, 1000, 4096, 16384, 65535, 65536, 1_048_576, 200_000,
        ] {
            let mut b = Vec::new();
            push_chunk_size_line(&mut b, n);
            let expected = format!("{:x}\r\n", n).into_bytes();
            assert_eq!(b, expected, "mismatch for n={}", n);
        }
    }
}
