//! HTTP/2 の上流（h2c・ALPN で h2 を選んだ HTTPS）の応答のうち、溜めて 1 回で送る量
//! （`http2::upstream_mux::RELAY_THRESHOLD`）を超えたものと、長さが無く続きを待つ事になったものを、背圧つきで
//! クライアントへ流す（B-1353・B-1354）。
//!
//! 本文の揃った要求（普通の GET・unary の形の gRPC）は `request_h2c_buffered`・`request_https_buffered` が応答を集める。
//! 最後まで集めてから送ると、応答を読まない 1 接続がストリームの数だけ応答を丸ごと持たせられ、SSE・gRPC の server
//! streaming は終わるまで届かない。そのため、上限を超えた時点か、長さの無い応答の次の断片を待つ事になった時点で、集めた分と
//! 開いたストリームがここへ来る。クライアントが受け取らなければ、書き込みが止まり、上流のストリームから読まないので、
//! 上流のウィンドウが返らずに上流が止まる。
//!
//! 全部が届いている小さい応答はここへ来ない。ただし応答のチャネルは 8 項目なので、見出し + DATA 7 個を超える長さの無い
//! 応答は、全部が届いていてもここへ移る事がある（中身は同じ）。呼び出し側は `Box::pin` で呼ぶ（その要求のフューチャに
//! 大きさを載せない）。

use super::*;
use crate::http2::upstream_mux::{H2cResponse, OpenResponse, Unfinished, UpResp};
use crate::runtime::buf::{WriteBatch, BATCH_IOV};

/// 本文の無い応答（HEAD の要求・204・304）。終わりを待たずに返さない（B-1354）: 返すと、見出しを書いて上流のストリームを
/// 落とすので、END_STREAM が遅れるだけの上流へ要求ごとに RST_STREAM を送る
#[inline]
pub(super) fn has_no_body(status: u16, is_head: bool) -> bool {
    is_head || matches!(status, 204 | 304)
}

/// 本文の全体が揃うまで送れない応答か（溜める上限まで集める）: `buffering = "full"`、Wasm の応答本文の段、圧縮の対象。
/// HEAD の要求・204・304 はクライアントへ本文を送らないので、どれでもない（本文を付ける不正な上流の応答を溜めない）
pub(super) fn needs_whole_body(
    resp: &H2cResponse,
    is_head: bool,
    buffering_full: bool,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> bool {
    if is_head || matches!(resp.status, 204 | 304) {
        return false;
    }
    if buffering_full {
        return true;
    }
    let header = |name: &[u8]| {
        resp.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_ref())
    };
    let content_type = header(b"content-type");
    // gRPC の応答は Wasm の本文の段・圧縮のどちらも通らない
    if content_type.is_some_and(|ct| ct.starts_with(b"application/grpc")) {
        return false;
    }
    #[cfg(feature = "wasm")]
    if super::compress::wasm_wants_response_body(wasm_modules)
        && !wasm_modules.request_is_head()
        && !matches!(resp.status, 100..=199 | 204 | 304)
    {
        return true;
    }
    let content_length = header(b"content-length")
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(|v| v.trim().parse().ok());
    compression
        .should_compress(
            client_encoding,
            content_type,
            content_length,
            header(b"content-encoding"),
            resp.status,
            resp.headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
        )
        .is_some()
}

/// 流す応答をキャッシュへ取り込み始める（見出しだけ。本文は送る時に足す）。Wasm の本文の段を受けるモジュールの
/// あるルートの応答は保存しない（当たりは Wasm を通らない。溜めて送る経路と同じ）
fn capture_head<'a>(
    cache: Option<&'a mut CacheSaveContext>,
    resp: &H2cResponse,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Option<&'a mut CacheSaveContext> {
    let ctx = cache?;
    #[cfg(feature = "wasm")]
    if super::compress::wasm_wants_response_body(wasm_modules) {
        return None;
    }
    ctx.set_header_pairs(
        resp.headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
        resp.status,
    );
    Some(ctx)
}

/// 上流 HTTP/2 への要求が、まとめた応答を返さなかったとき: 開いたままの応答は流す（本文の全体が要るなら集めてから
/// 送る）、失敗は 502・504（stale-if-error の保存した応答があればそれ）。戻り値 `(status, 送った本文の長さ)`。
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_finish_unfinished(
    path: &[u8],
    target: &ProxyTarget,
    started: Instant,
    unfinished: Unfinished,
    is_head: bool,
    buffering_full: bool,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    let rest = match unfinished {
        Unfinished::Over(open)
            if !needs_whole_body(
                &open.resp,
                is_head,
                buffering_full,
                compression,
                client_encoding,
                #[cfg(feature = "wasm")]
                wasm_modules,
            ) =>
        {
            return h2_relay_open_response(
                path,
                target,
                started,
                open,
                security,
                #[cfg(feature = "wasm")]
                wasm_modules,
                resp_tx,
                notify,
                cache,
            )
            .await;
        }
        unfinished => unfinished.collect_rest(READ_TIMEOUT).await,
    };
    match rest {
        Ok(resp) => {
            h2_emit_upstream_response(
                path,
                target,
                started,
                resp,
                Some((compression, client_encoding)),
                security,
                #[cfg(feature = "wasm")]
                wasm_modules,
                resp_tx,
                notify,
                cache,
            )
            .await
        }
        Err(status) => {
            h2_emit_gateway_error(resp_tx, notify, status, cache.as_deref(), security).await
        }
    }
}

/// 流す応答を HTTP/2 のクライアントへ送る。戻り値 `(status, 送った本文の長さ)`。
///
/// 見出しを送った後の失敗（上流のリセット・読み取りの期限）は RST_STREAM で切り、再送しない。
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_relay_open_response(
    path: &[u8],
    target: &ProxyTarget,
    started: Instant,
    open: Box<OpenResponse>,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    // gRPC のメトリクスにだけ使う
    #[cfg(not(feature = "grpc"))]
    let _ = (path, target, started);
    let OpenResponse { resp, next, stream } = *open;
    let status = resp.status;
    // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（B-492）
    if cache_lookup::is_gateway_error(status) {
        if let Some(r) = h2_emit_stale(resp_tx, notify, cache.as_deref(), security).await {
            return r;
        }
    }
    let mut cache = capture_head(
        cache,
        &resp,
        #[cfg(feature = "wasm")]
        wasm_modules,
    );
    let mut headers = resp.headers;
    h2_append_base_headers(&mut headers, true);
    let headers = match h2_finish_upstream_headers::<false>(
        headers,
        status,
        security,
        #[cfg(feature = "wasm")]
        wasm_modules,
    )
    .await
    {
        Ok(h) => h,
        #[cfg(feature = "wasm")]
        Err(local) => return h2_emit_head_local(resp_tx, notify, local).await,
        #[cfg(not(feature = "wasm"))]
        Err(local) => match local {},
    };
    let head = H2RespMsg::Head {
        status,
        headers,
        end_stream: false,
    };
    if h2_send(resp_tx, notify, head).await.is_err() {
        return (status, 0);
    }

    let mut sent = 0u64;
    let mut collected = [resp.body, next].into_iter();
    loop {
        let chunk = match collected.next() {
            Some(b) => b,
            None => match timeout(READ_TIMEOUT, stream.resp_rx.recv()).await {
                Ok(Some(UpResp::Data(b))) => b,
                Ok(Some(UpResp::Trailers(trailers))) => {
                    // トレーラーのある応答は保存しない（溜めて送る経路と同じ）
                    cache = None;
                    #[cfg(feature = "grpc")]
                    {
                        #[cfg(feature = "wasm")]
                        let trailers =
                            apply_h2_wasm_response_trailers(wasm_modules, trailers).await;
                        if let Some(code) = trailers
                            .iter()
                            .find(|(n, _)| n.as_ref() == b"grpc-status")
                            .and_then(|(_, v)| std::str::from_utf8(v).ok())
                        {
                            crate::metrics::record_grpc_completion(
                                std::str::from_utf8(path).unwrap_or(""),
                                code.trim(),
                                &target.host,
                                started,
                            );
                        }
                        let _ = h2_send(resp_tx, notify, H2RespMsg::Trailers(trailers)).await;
                    }
                    #[cfg(not(feature = "grpc"))]
                    drop(trailers);
                    continue;
                }
                Ok(Some(UpResp::Head { .. })) => continue,
                Ok(None) => break,
                // 切り詰めた本文を正常な終わりに見せない
                Ok(Some(UpResp::Reset { .. })) | Err(_) => {
                    let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(0x2)).await;
                    return (status, sent);
                }
            },
        };
        if chunk.is_empty() {
            continue;
        }
        let len = chunk.len() as u64;
        let chunk = cache_lookup::capture(cache.as_deref_mut(), chunk);
        if h2_send(resp_tx, notify, H2RespMsg::Body(chunk))
            .await
            .is_err()
        {
            return (status, sent);
        }
        // 渡せた分だけを数える（アクセスログの送った量）
        sent += len;
    }
    if let Some(ctx) = cache {
        ctx.save_to_cache().await;
    }
    // 送信端の drop でメインループが END_STREAM を送る
    (status, sent)
}

/// HTTP/1.1 の下流への 1 回の書きにまとめる上流の断片の数と量の上限（B-1363）。まとめるのは、もう上流の応答のチャネルに
/// 在る分だけ（待たない）。量が上限に達したら次の断片は取らない。
///
/// 不変条件（読まないクライアントのために 1 ストリームが持つ量。B-1353）: この中継が手元に持つ上流の断片が、1 個（16 KiB）
/// から最大 [`RELAY_BATCH_CHUNKS`] 個（チャネルから取る分は 8 × 16 KiB = 128 KiB まで）になる（最大 +112 KiB）。ほかは
/// 変わらない（上流の保留の列はストリームの受信ウィンドウ 256 KiB まで・応答のチャネル 8 個 = 128 KiB・下流の TLS の送信の列
/// 64 KiB）。HTTP/1.1 の接続は 1 本で 1 ストリーム
const RELAY_BATCH_CHUNKS: usize = 8;
const RELAY_BATCH_BYTES: usize = 128 * 1024;
// 前置き（大きさの行）と後置き（改行）を足しても、1 回の書きの iovec に収まる
const _: () = assert!(RELAY_BATCH_CHUNKS + 2 <= BATCH_IOV);

/// 流す応答を HTTP/1.1 のクライアントへ送る（[`proxy_h2c`]）。戻り値は `proxy_h2c` と同じ形。
///
/// 長さは上流の `content-length`、無ければ chunked（トレーラーは chunked のトレーラー部へ）。見出しは最初の本文と 1 回で
/// 書く。もう届いている上流の断片は、[`RELAY_BATCH_CHUNKS`] 個・[`RELAY_BATCH_BYTES`] までまとめて 1 回で書く（chunked なら
/// まとめた分が 1 つの塊）。何も書く前の上流の失敗は 502（保存した応答があればそれ）、見出しを書いた後の失敗は、接続を
/// 閉じて切り詰めを示す。
#[allow(clippy::too_many_arguments)]
pub(super) async fn h1_relay_open_response(
    mut client_stream: ServerTls,
    open: Box<OpenResponse>,
    is_head: bool,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    client_conn: ClientConn,
    mut cache: Option<&mut CacheSaveContext>,
) -> Option<(ServerTls, u16, u64, bool)> {
    let mut client_wants_close = client_conn.close();
    let OpenResponse { resp, next, stream } = *open;
    let status = resp.status;
    // stale-if-error: 上流の 502・504 は返さずに保存した応答を返す（B-492）
    if let Some(hit) = cache_lookup::gateway_error_stale(status, cache.as_deref()) {
        if let Some((len, st, _, must_close)) = cache_lookup::write_h1_stale(
            &mut client_stream,
            hit,
            status,
            security,
            client_wants_close,
        )
        .await
        {
            return Some((client_stream, st, len, client_wants_close || must_close));
        }
    }
    let no_body = is_head || matches!(status, 204 | 304);
    // B-414: 長さは、すべての行が同じ 10 進の数のときだけ使う。もう届いた本文より短い長さも不正な応答
    let declared = match h2_upstream_content_length(&resp.headers) {
        Ok(None) => None,
        Ok(Some(n)) if no_body || n >= resp.body.len() + next.len() => Some(n as u64),
        _ => {
            return write_gateway_error(client_stream, 502, cache.as_deref(), security, false).await
        }
    };
    let mut chunked = !no_body && declared.is_none();
    // B-598: HTTP/1.0 へは chunked にせず、接続の終わりで本文の終わりを示す
    if chunked && client_conn.http10() {
        chunked = false;
        client_wants_close = true;
    }
    let mut framing = Vec::with_capacity(40);
    if chunked {
        framing.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    } else if let (false, Some(n)) = (no_body, declared) {
        framing.extend_from_slice(b"Content-Length: ");
        framing.extend_from_slice(itoa::Buffer::new().format(n).as_bytes());
        framing.extend_from_slice(b"\r\n");
    }
    let head = render_h2_upstream_head::<false>(
        status,
        &resp.headers,
        &[],
        &framing,
        security,
        #[cfg(feature = "wasm")]
        wasm_modules,
        client_wants_close,
    )
    .await;
    // 次の本文の前に書く分（見出し、chunked の塊の大きさの行）
    let lead = match head {
        Ok(h) => h,
        // 応答ヘッダの段のローカルレスポンス（B-300。上流の本文は読まずに捨てるので接続は続けられる）
        Err(local) => {
            let written = super::sendfile::write_h1_wasm_local(
                &mut client_stream,
                &local,
                is_head,
                client_conn,
            )
            .await;
            return match written {
                // B-598: 閉じるかは、見出しの `Connection` と同じ `client_conn` で決める（`client_wants_close` は、送らない事に
                // なった上流の長さの無い本文のために真になっている事がある）
                Some((st, n, asked)) => Some((client_stream, st, n, client_conn.close() || asked)),
                None => Some((client_stream, status, 0, true)),
            };
        }
    };
    let head_len = lead.len() as u64;
    if no_body {
        return match timeout(WRITE_TIMEOUT, client_stream.write_all(lead)).await {
            Ok((Ok(_), _)) => Some((client_stream, status, head_len, client_wants_close)),
            // B-699: クライアントへ書けなかった（上流のステータスで記録して閉じる）
            _ => Some((client_stream, status, 0, true)),
        };
    }
    let mut capture = capture_head(
        cache.as_deref_mut(),
        &resp,
        #[cfg(feature = "wasm")]
        wasm_modules,
    );

    let mut sent = 0u64;
    let mut trailers = None;
    let mut collected = [resp.body, next].into_iter();
    // B-1363: 前置き（見出し・chunked の塊の大きさの行）・本文・塊の終わりの改行を 1 回のベクタの書きで送る。塊は、その書きで
    // 閉じる（次の塊を待つ間、受け手の手元が塊の途中で止まらない）。入れ物は応答 1 本で使い回す
    let mut batch = WriteBatch {
        head: lead,
        body: Vec::with_capacity(RELAY_BATCH_CHUNKS),
        tail: if chunked { b"\r\n" } else { b"" },
    };
    // まとめている途中で当たった DATA でない項目（1 個だけ持ち越し、まとめた分を書いた後で扱う。順序を変えない）
    let mut held = None;
    let complete = loop {
        let chunk = match collected.next() {
            Some(b) => b,
            None => {
                let msg = match held.take().or_else(|| stream.resp_rx.try_recv()) {
                    Some(m) => Ok(m),
                    None => {
                        // B-1354: 上流を待つ前に、まだ書いていない見出しを送る（見出しだけを送って待つ上流）
                        if sent == 0 && !batch.head.is_empty() {
                            let head = std::mem::take(&mut batch.head);
                            match timeout(WRITE_TIMEOUT, client_stream.write_all(head)).await {
                                Ok((Ok(_), mut head)) => {
                                    head.clear();
                                    batch.head = head;
                                }
                                _ => {
                                    // B-598: 接続の終わりで区切る応答の切り詰めを、正常な終わりに見せない
                                    client_stream.skip_close_notify();
                                    return Some((client_stream, status, 0, true));
                                }
                            }
                        }
                        timeout(READ_TIMEOUT, stream.resp_rx.recv()).await
                    }
                };
                match msg {
                    Ok(Some(UpResp::Data(b))) => b,
                    Ok(Some(UpResp::Trailers(t))) => {
                        trailers = Some(t);
                        continue;
                    }
                    Ok(Some(UpResp::Head { .. })) => continue,
                    Ok(None) => break declared.is_none_or(|n| sent == n),
                    Ok(Some(UpResp::Reset { .. })) | Err(_) => break false,
                }
            }
        };
        if chunk.is_empty() {
            continue;
        }
        // B-414: 宣言した長さを超えて書かない（余りがクライアントの次の応答として読まれ得る）
        if declared.is_some_and(|n| sent + chunk.len() as u64 > n) {
            break false;
        }
        let mut total = chunk.len();
        batch
            .body
            .push(cache_lookup::capture(capture.as_deref_mut(), chunk));
        // B-1363: もう届いている断片を、上限までまとめる（待たない）
        let mut overrun = false;
        while batch.body.len() < RELAY_BATCH_CHUNKS && total < RELAY_BATCH_BYTES {
            let more = match collected.next() {
                Some(b) => b,
                None => match stream.resp_rx.try_recv() {
                    Some(Some(UpResp::Data(b))) => b,
                    Some(other) => {
                        held = Some(other);
                        break;
                    }
                    None => break,
                },
            };
            if more.is_empty() {
                continue;
            }
            // B-414: まとめた合計でも、宣言した長さを超えて書かない（超える断片の手前までを書いて、切り詰めの終わりにする）
            if declared.is_some_and(|n| sent + (total + more.len()) as u64 > n) {
                overrun = true;
                break;
            }
            total += more.len();
            batch
                .body
                .push(cache_lookup::capture(capture.as_deref_mut(), more));
        }
        if chunked {
            push_chunk_size_line(&mut batch.head, total);
        }
        let written = timeout(WRITE_TIMEOUT, client_stream.write_all_batch(batch)).await;
        batch = match written {
            Ok((Ok(()), batch)) => batch,
            // B-699: 同上。B-598: HTTP/1.0 の本文は接続の終わりで区切るので、close_notify を送ると、書き込みの期限で切れた
            // 本文が完結して見える（HTTP/1.1 は長さ・終わりの塊で分かるので、送らなくても変わらない）
            _ => {
                client_stream.skip_close_notify();
                return Some((client_stream, status, head_len + sent, true));
            }
        };
        // 書けた分だけを数える（アクセスログの送った量）
        sent += total as u64;
        batch.head.clear();
        batch.body.clear();
        if overrun {
            break false;
        }
    };
    if !complete {
        // B-1354: 1 バイトも書いていない（見出しも手元に在る）なら、空の応答で閉じずに 502（保存した応答があればそれ）。
        // 応答ヘッダの段で待つ Wasm のルートは、待つ間に届いた上流のリセットをここで見る
        if sent == 0 && !batch.head.is_empty() {
            return write_gateway_error(client_stream, 502, cache.as_deref(), security, false)
                .await;
        }
        // 切り詰めた本文を正常な終わりに見せない（close_notify も送らない。F-284）
        client_stream.skip_close_notify();
        return Some((client_stream, status, head_len + sent, true));
    }
    if chunked {
        let forwarded = trailers.as_deref().unwrap_or_default();
        // HTTP/1.1 の下流には Wasm のトレーラーの段が無く、応答ヘッダの段はもう済んでいる。フィルタが見ていない欄を
        // 外へ出さないように、モジュールのあるルートはトレーラーを送らない
        #[cfg(feature = "wasm")]
        let forwarded = if wasm_modules.is_empty() {
            forwarded
        } else {
            &[][..]
        };
        // 本文を 1 つも書いていなければ、前置きの見出しも一緒に出る
        let mut last = batch.head;
        push_h1_last_chunk(&mut last, forwarded, security);
        if !matches!(
            timeout(WRITE_TIMEOUT, client_stream.write_all(last)).await,
            Ok((Ok(_), _))
        ) {
            // B-699: 同上
            return Some((client_stream, status, head_len + sent, true));
        }
    } else if !batch.head.is_empty() {
        // B-598: 枠を付けない応答（HTTP/1.0）が、本文が空のまま正常に終わった。待つ前にも本文と一緒にも見出しを書いていないので、
        // ここで書く（書かずに閉じると、クライアントは 1 バイトも受け取らない）
        if !matches!(
            timeout(WRITE_TIMEOUT, client_stream.write_all(batch.head)).await,
            Ok((Ok(_), _))
        ) {
            client_stream.skip_close_notify();
            return Some((client_stream, status, 0, true));
        }
    }
    if trailers.is_none() {
        if let Some(ctx) = capture {
            ctx.save_to_cache().await;
        }
    }
    Some((client_stream, status, head_len + sent, client_wants_close))
}
