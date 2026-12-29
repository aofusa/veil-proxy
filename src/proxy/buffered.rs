//! バッファリングの結果型と、バッファリング対応の送受信
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::h1::drain_loop;
use super::*;

// ====================
// バッファリング結果型
// ====================

/// バッファリングされたボディ結果
pub(super) enum BufferedBodyResult {
    /// メモリ内にバッファリング
    Memory(Vec<u8>),
    /// ディスクにスピルオーバー（`file` を落とすとファイルを消す。どの経路で捨てても残らない）
    Disk {
        file: buffering::disk_buffer::SpillFile,
        size: u64,
    },
    /// バッファサイズ制限超過 (507 Insufficient Storage)
    LimitExceeded,
    /// バッファリング失敗（ストリーミングにフォールバック）
    Failed,
    /// `mode = "adaptive"` で溜めない応答（応答の Content-Length が閾値を超える・chunked・長さ不明。B-296）。
    /// `initial` はヘッダと同じ読み込みに入っていた本文
    Stream {
        kind: crate::http_utils::ResponseBody,
        initial: Vec<u8>,
    },
}

impl BufferedBodyResult {}

// ====================
// HTTPリクエスト送信とレスポンス受信（バッファリング対応版）
// ====================
//
// バッファリングが有効な場合、バックエンドからのレスポンス全体を
// メモリにバッファリングしてからクライアントに転送します。
// これにより、バックエンド接続を早期に解放し、低速クライアントによる
// バックエンドスレッド占有を防止します。
// ====================

/// バッファリング転送でHTTPリクエストを処理
///
/// バックエンドからレスポンス全体を受信してバッファに格納し、
/// バックエンド接続を解放してからクライアントへ送信します。
///
/// 戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）
pub(super) async fn proxy_request_buffered<R>(
    client_stream: &mut ServerTls,
    backend_stream: &mut R,
    request: Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    max_chunked_body_size: u64,
    buffering_config: &buffering::BufferingConfig,
    cache_ctx: Option<&mut CacheSaveContext>,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    // F-285: Some なら溜めた本文へ Wasm の応答本文のフェーズをかけ、その後で（設定があれば）圧縮する
    #[cfg(feature = "wasm")] wasm_body: Option<(&CompressionConfig, crate::config::ClientAccept)>,
    // `buffering` の適用を数えるホスト（`mode = "adaptive"` は溜めると決めたときだけ数える。B-296）
    metrics_host: &str,
    // 応答の後にクライアントの接続を閉じる（応答ヘッダに `Connection: close` を付ける。B-360）
    conn: ClientConn,
    // 本文の終わりより後ろまで読んだ分（次の要求）を足す先（B-626）
    pipelined: &mut BytesMut,
) -> Relay
where
    R: AsyncReader
        + AsyncWriter
        + UpstreamSocket
        + Unpin
        + crate::runtime::io::AsyncReadRent
        + crate::runtime::io::AsyncWriteRentExt,
{
    // B-245: HEAD への応答は本文を持たない（書く前に判定する）
    let is_head = request_is_head(&request);
    let close = conn.close();

    // 1. リクエストヘッダー送信
    let write_result = timeout(WRITE_TIMEOUT, backend_stream.write_all(request)).await;
    if !matches!(write_result, Ok((Ok(_), _))) {
        // 要求を書けなかった: 上流の接続が切れていた（F-177 の再送の候補。B-629）
        return Relay::Dead;
    }

    // 2. リクエストボディ送信（chunked は上限を見てから `transfer_chunked_body` が送る。B-555）
    if !is_chunked && !initial_body.is_empty() {
        let body_buf = initial_body.to_vec();
        let write_result = timeout(WRITE_TIMEOUT, backend_stream.write_all(body_buf)).await;
        if !matches!(write_result, Ok((Ok(_), _))) {
            // 要求を書けなかった（B-629）
            return Relay::Dead;
        }
    }

    // 3. 残りのリクエストボディを転送
    // B-911: 送る間も上流の早い応答と切断を見る。HEAD は、早い応答の中継（`answer_early_or_unrelayed`）が本文の有無を知らないので
    // 見ない。Wasm の応答本文の段のあるルートも、早い応答の中継が段を呼べないので見ない
    #[cfg(feature = "wasm")]
    let watch_reply = || !is_head && wasm_body.is_none();
    #[cfg(not(feature = "wasm"))]
    let watch_reply = || !is_head;
    if is_chunked {
        let mut upstream = WatchedUpstream::new(backend_stream, watch_reply());
        match transfer_chunked_body(
            client_stream,
            &mut upstream,
            initial_body,
            max_chunked_body_size,
            pipelined,
            // B-697: ルートの本文の期限（クライアントの読み取りの待ちごと。408）
            body_idle_timeout(security.client_body_timeout_secs),
        )
        .await
        {
            ChunkedTransferResult::Complete => {
                if !upstream.finish().await {
                    return Relay::Unanswered(504);
                }
            }
            // B-627: 上流へ書けなかった（上流の側の失敗。502。chunked の要求は再送しない）
            ChunkedTransferResult::Ended(BodyEnd::Upstream) => return Relay::Dead,
            // B-627: クライアントの側で終わった（チャンクの形の誤りは 400・止まった本文は 408・上限を超えた本文は 413〈B-555〉・
            // 閉じたクライアントには書かない。以前は 413 のほかは 502 で、上流の失敗に数えた）
            other => return Relay::Client(other.client_status()),
        }
    } else {
        let remaining = content_length.saturating_sub(initial_body.len());
        if remaining > 0 {
            // B-707: 本文の期限はクライアントの読み取りの待ちごと（届かなくなってから。408）。上流への書き込みの待ちは
            // `WRITE_TIMEOUT`（502）。以前は中継の全体を本文の期限で包み（B-632）、届き続けている長いアップロードを 408 で
            // 切り、読まなくなった上流もクライアントの 408 にしていた
            let mut upstream = WatchedUpstream::new(backend_stream, watch_reply());
            let end = transfer_exact_bytes(
                client_stream,
                &mut upstream,
                remaining,
                pipelined,
                body_idle_timeout(security.client_body_timeout_secs),
            )
            .await;
            match end {
                BodyEnd::Done => {
                    if !upstream.finish().await {
                        return Relay::Unanswered(504);
                    }
                }
                // B-627: 上流へ書けなかった（上流の側の失敗。502）
                BodyEnd::Upstream => return Relay::Dead,
                // B-627: クライアントが閉じた（書かない）・止まった（408）。以前は期限切れのほかは 502 で、上流の失敗に数えた
                end => return Relay::Client(end.client_status()),
            }
        }
    }

    // 4. レスポンスを受信してバッファリング（adaptive は応答の長さを見て溜めるか決める。Wasm の応答本文の
    // フェーズは溜めた本文にかけるので常に溜める）
    #[cfg(feature = "wasm")]
    let allow_stream = wasm_body.is_none();
    #[cfg(not(feature = "wasm"))]
    let allow_stream = true;
    let mut cache_ctx = cache_ctx;
    let buffered = receive_and_buffer_response(
        backend_stream,
        buffering_config,
        cache_ctx.as_deref_mut(),
        is_head,
        allow_stream,
    )
    .await;
    if buffering_config.mode == crate::buffering::BufferingMode::Adaptive
        && matches!(&buffered, Ok((_, _, b, ..)) if !matches!(b, BufferedBodyResult::Stream { .. }))
    {
        record_buffering_used(metrics_host);
    }

    match buffered {
        Ok((
            status_code,
            headers_data,
            body_result,
            backend_wants_keep_alive,
            until_close,
            _chunked,
        )) => {
            // stale-if-error: 上流の 502・504 は返さずに保存した応答を返す（B-492）
            if let Some(hit) =
                super::cache_lookup::gateway_error_stale(status_code, cache_ctx.as_deref())
            {
                if let Some((len, st, _, must_close)) = super::cache_lookup::write_h1_stale(
                    client_stream,
                    hit,
                    status_code,
                    security,
                    close,
                )
                .await
                {
                    return Relay::Answered(st, len, false, must_close);
                }
            }
            // B-598: chunked のほかの転送符号は HTTP/1.0 のクライアントへ伝えられないので中継しない
            if conn.http10() {
                let kind = if _chunked {
                    ResponseBody::Chunked
                } else if until_close {
                    ResponseBody::UntilClose
                } else {
                    ResponseBody::None
                };
                if uncarriable_to_http10(kind, &headers_data) {
                    return Relay::Client(502);
                }
            }
            // F-285: Wasm の応答本文のフェーズ（メモリに溜まった本文だけ。ディスクへ溢れた本文はかけずに流す）。B-758: 本文の
            // 段を呼ぶ応答はここで分け、応答ヘッダの段から先を別の関数で送る（下の経路のヘッダの段の `end_of_stream` は真）
            #[cfg(feature = "wasm")]
            let mut body_result = body_result;
            #[cfg(feature = "wasm")]
            if let (Some((compression, client_encoding)), BufferedBodyResult::Memory(raw)) =
                (wasm_body, &mut body_result)
            {
                if !is_head && !matches!(status_code, 100..=199 | 204 | 304) {
                    let raw = std::mem::take(raw);
                    let body = if _chunked {
                        crate::http_utils::decode_chunked_body(&raw)
                    } else {
                        raw
                    };
                    // Wasm の本文の段の無い要求のフューチャに載せない（B-240 と同じ）
                    return Box::pin(send_wasm_filtered(
                        client_stream,
                        &headers_data,
                        status_code,
                        Bytes::from(body),
                        buffering_config,
                        compression,
                        client_encoding,
                        security,
                        wasm_modules,
                        conn,
                        backend_wants_keep_alive,
                        until_close,
                    ))
                    .await;
                }
            }
            // B-598: HTTP/1.0 へは chunked で送れない。溜めた本文は区切りを解いて長さを付け、流す本文は接続の終わりで示す
            let dechunk = conn.http10() && _chunked;
            #[cfg(not(feature = "wasm"))]
            let mut body_result = body_result;
            if dechunk {
                body_result = Box::pin(dechunk_buffered(body_result)).await;
            }
            // 上流が接続を閉じて終えた本文と流す chunked は veil も閉じるので、HTTP/1.0 には `close` を書く
            let head_conn = conn.or_close(
                conn.http10()
                    && (until_close
                        || (dechunk && matches!(body_result, BufferedBodyResult::Stream { .. }))),
            );
            // ステータス行を HTTP/1.1 に直し、応答ヘッダの方針・Alt-Svc・Wasm・CORS をかける（他の HTTP/1.1 の
            // 経路と同じ。以前は上流の head をそのまま返していた。B-267・B-268・B-271）
            let head = super::compress::finish_h1_upstream_head::<false>(
                &headers_data,
                status_code,
                head_conn,
                security,
                #[cfg(feature = "wasm")]
                wasm_modules,
            )
            .await;
            // B-17: ボディのバッファリングに失敗した場合、クライアントへは未送信のため
            // ヘッダーだけ送って（CL 分のボディを待たせて）ハングさせず、
            // 呼び出し元の 502 送出 + クローズに委ねる
            if matches!(body_result, BufferedBodyResult::Failed) {
                return Relay::Unanswered(502);
            }
            let mut headers_data = match head {
                Ok(h) => h,
                // 応答ヘッダの段のローカルレスポンス（B-300）。溜めた応答（メモリ・ディスク）は上流の本文を区切りまで
                // 読み切っているので上流の接続を戻せるが、溜めない応答（adaptive の `Stream`）は本文を読んでいない
                // （B-628: 以前は戻していて、本文の残りが次の要求の応答として読まれた）
                Err(resp) => {
                    let reusable = backend_wants_keep_alive
                        && !matches!(body_result, BufferedBodyResult::Stream { .. });
                    return match super::sendfile::write_h1_wasm_local(
                        client_stream,
                        &resp,
                        is_head,
                        conn,
                    )
                    .await
                    {
                        // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                        Some((st, n, asked)) => Relay::Answered(st, n, reusable, asked),
                        // 書けなかった（書きかけかもしれないので、ほかの応答を続けて書かずに閉じる）
                        None => Relay::Answered(status_code, 0, false, true),
                    };
                }
            };
            // B-296: 溜めない応答はヘッダと最初の本文を送り、残りを区切りどおりに流す
            if let BufferedBodyResult::Stream { kind, initial } = body_result {
                let start = super::transfer::response_body_start(kind, &initial);
                if let Some(ctx) = cache_ctx.as_deref_mut() {
                    ctx.append_body(&initial[..start.send]);
                }
                if dechunk {
                    let out = Box::pin(super::transfer::transfer_dechunked_body(
                        backend_stream,
                        client_stream,
                        headers_data,
                        &initial[..start.send],
                        start.extra,
                        cache_ctx,
                    ))
                    .await;
                    return Relay::Answered(
                        status_code,
                        out.total,
                        backend_wants_keep_alive && out.reusable(kind),
                        true,
                    );
                }
                let mut first = headers_data;
                let head_len = first.len() as u64;
                first.extend_from_slice(&initial[..start.send]);
                match timeout(
                    Duration::from_secs(buffering_config.client_write_timeout_secs),
                    client_stream.write_all(first),
                )
                .await
                {
                    Ok((Ok(_), _)) => {}
                    // B-598: 接続の終わりで区切る応答の切り詰めを、正常な終わりに見せない（close_notify を送らない）
                    _ => {
                        client_stream.skip_close_notify();
                        return Relay::Answered(status_code, 0, false, true);
                    }
                }
                let sent_first = head_len + start.send as u64;
                let out = super::transfer::transfer_response_body_rest(
                    backend_stream,
                    client_stream,
                    kind,
                    start,
                    cache_ctx,
                )
                .await;
                return Relay::Answered(
                    status_code,
                    sent_first + out.total,
                    backend_wants_keep_alive && out.reusable(kind),
                    out.client_must_close(kind),
                );
            }
            // B-262: 接続の終わりで区切る本文は長さが分かったので Content-Length を付ける。veil はクライアントの
            // 接続を閉じるときに close_notify を送らないので、閉じるだけでは厳格な TLS クライアントは切り詰めと区別できない
            // B-598: 区切りを解いた本文も長さを付ける
            if until_close || conn.http10() {
                let len = match &body_result {
                    BufferedBodyResult::Memory(b) if until_close || dechunk => Some(b.len() as u64),
                    BufferedBodyResult::Disk { size, .. } if until_close || dechunk => Some(*size),
                    // B-598: 上限を超えた本文は送らない。`buffer_headers = false` でも、見出しを書く前に 507 を返す
                    // （接続の終わりで区切る応答の見出しだけを書いて閉じると、空の本文の完結した応答に見える）
                    BufferedBodyResult::LimitExceeded => {
                        return Box::pin(refuse_over_limit(client_stream, buffering_config)).await;
                    }
                    _ => None,
                };
                if let Some(len) = len {
                    add_content_length(&mut headers_data, len);
                    if dechunk {
                        // HTTP/1.1 の要求のフューチャに載せない（B-240 と同じ）
                        return Box::pin(send_dechunked_buffered(
                            client_stream,
                            headers_data,
                            body_result,
                            Duration::from_secs(buffering_config.client_write_timeout_secs),
                            status_code,
                            backend_wants_keep_alive,
                        ))
                        .await;
                    }
                }
            }
            // 5. バッファからクライアントへ送信
            let mut total = 0u64;

            // buffer_headers の設定に応じてヘッダーとボディを送信
            if buffering_config.buffer_headers {
                // buffer_headers = true: ヘッダーとボディを結合して送信（デフォルト動作）
                // これにより、クライアントへの書き込み回数を削減
                match body_result {
                    BufferedBodyResult::Memory(body_data) => {
                        // ヘッダーとボディを結合（headers_data を move してコピー回数を削減）
                        let mut combined = headers_data;
                        combined.extend_from_slice(&body_data);
                        let combined_len = combined.len();

                        let write_result = timeout(
                            Duration::from_secs(buffering_config.client_write_timeout_secs),
                            client_stream.write_all(combined),
                        )
                        .await;

                        if !matches!(write_result, Ok((Ok(_), _))) {
                            // 書けなかった（書きかけかもしれないので閉じる）。上流の本文はメモリへ読み切っているので、
                            // 上流の接続はプールへ戻せる（B-602 の前と同じ）
                            return Relay::Answered(status_code, 0, backend_wants_keep_alive, true);
                        }
                        total = combined_len as u64;
                    }
                    BufferedBodyResult::Disk { file, size } => {
                        // ヘッダーを先に送信（所有権を移動、clone 不要）
                        let headers_len = headers_data.len();
                        let write_result = timeout(
                            Duration::from_secs(buffering_config.client_write_timeout_secs),
                            client_stream.write_all(headers_data),
                        )
                        .await;

                        // ファイルは `file` を落とすと消える（どの戻り方でも）
                        if !matches!(write_result, Ok((Ok(_), _))) {
                            return Relay::Answered(status_code, 0, false, true);
                        }

                        total = headers_len as u64;

                        // ディスクから読み込んでクライアントに送信
                        match send_disk_buffer_to_client(
                            client_stream,
                            file.path(),
                            size,
                            buffering_config.client_write_timeout_secs,
                        )
                        .await
                        {
                            Some(sent) => {
                                total += sent;
                            }
                            None => {
                                return Relay::Answered(status_code, total, false, true);
                            }
                        }
                    }
                    BufferedBodyResult::Failed => {
                        // ヘッダーのみ送信（所有権を移動、clone 不要）
                        let headers_len = headers_data.len();
                        let write_result = timeout(
                            Duration::from_secs(buffering_config.client_write_timeout_secs),
                            client_stream.write_all(headers_data),
                        )
                        .await;
                        if matches!(write_result, Ok((Ok(_), _))) {
                            total = headers_len as u64;
                        }
                        return Relay::Answered(status_code, total, false, true);
                    }
                    // 溜めない応答は上で送り終えている（ここへは来ない）
                    BufferedBodyResult::Stream { .. } => {
                        return Relay::Answered(status_code, total, false, true)
                    }
                    BufferedBodyResult::LimitExceeded => {
                        // 507 Insufficient Storage を送信
                        let err_buf = ERR_MSG_INSUFFICIENT_STORAGE.to_vec();
                        let _ = timeout(
                            Duration::from_secs(buffering_config.client_write_timeout_secs),
                            client_stream.write_all(err_buf),
                        )
                        .await;
                        // 507 エラー時は接続を閉じる (should_close = true, backend keep-alive = false)。
                        // 書いた印を返す（呼び出し側は 502 を続けて書かない。B-602）
                        return Relay::Answered(507, 0, false, true);
                    }
                }
            } else {
                // buffer_headers = false: ヘッダーを先に送信し、ボディは別途送信
                // ヘッダー送信（所有権を移動、clone 不要）
                let headers_len = headers_data.len();
                let write_result = timeout(
                    Duration::from_secs(buffering_config.client_write_timeout_secs),
                    client_stream.write_all(headers_data),
                )
                .await;

                if !matches!(write_result, Ok((Ok(_), _))) {
                    // ディスクファイルは `body_result` を落とすと消える
                    return Relay::Answered(status_code, 0, false, true);
                }

                total = headers_len as u64;

                // ボディ送信（メモリまたはディスクから）
                match body_result {
                    BufferedBodyResult::Memory(body_data) => {
                        if !body_data.is_empty() {
                            let body_len = body_data.len();
                            let write_result = timeout(
                                Duration::from_secs(buffering_config.client_write_timeout_secs),
                                client_stream.write_all(body_data),
                            )
                            .await;

                            if !matches!(write_result, Ok((Ok(_), _))) {
                                return Relay::Answered(status_code, total, false, true);
                            }

                            total += body_len as u64;
                        }
                    }
                    BufferedBodyResult::Disk { file, size } => {
                        // ディスクから読み込んでクライアントに送信（ファイルは `file` を落とすと消える）
                        match send_disk_buffer_to_client(
                            client_stream,
                            file.path(),
                            size,
                            buffering_config.client_write_timeout_secs,
                        )
                        .await
                        {
                            Some(sent) => {
                                total += sent;
                            }
                            None => {
                                return Relay::Answered(status_code, total, false, true);
                            }
                        }
                    }
                    BufferedBodyResult::Failed => {
                        return Relay::Answered(status_code, total, false, true);
                    }
                    // 溜めない応答は上で送り終えている（ここへは来ない）
                    BufferedBodyResult::Stream { .. } => {
                        return Relay::Answered(status_code, total, false, true)
                    }
                    BufferedBodyResult::LimitExceeded => {
                        // すでにヘッダー送信済みのため、507を返すことはできないので接続を閉じる
                        // （上流の本文は読み残しがあるので上流接続も戻さない。B-244）
                        return Relay::Answered(status_code, total, false, true);
                    }
                }
            }

            // B-262: 接続の終わりで区切る本文は長さを付けずに送っているので、クライアントの接続を閉じて
            // 本文の終わりを伝える（閉じないとクライアントは本文の続きを待ち続ける）
            Relay::Answered(status_code, total, backend_wants_keep_alive, until_close)
        }
        Err(relay) => relay,
    }
}

/// メモリに溜めた応答を、Wasm の応答ヘッダの段・応答本文の段・圧縮の順に通して送る（F-285）。`head` は上流の見出し
/// （空行まで）、`body` は区切りを解いた本文。上流の本文は読み切ってあるので、どの終わり方でも上流の接続は `reusable` に従う。
///
/// B-758: 応答ヘッダの段には `end_of_stream = false` を渡し、必ず応答本文の段を続ける（本文を待つ Pause が効く）
#[cfg(feature = "wasm")]
#[allow(clippy::too_many_arguments)]
async fn send_wasm_filtered(
    client_stream: &mut ServerTls,
    head: &[u8],
    status_code: u16,
    body: Bytes,
    buffering_config: &buffering::BufferingConfig,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    conn: ClientConn,
    reusable: bool,
    // 上流が接続を閉じて本文を終えた（クライアントの接続も閉じる。B-262）
    until_close: bool,
) -> Relay {
    let write_timeout = Duration::from_secs(buffering_config.client_write_timeout_secs);
    let filtered = match super::compress::finish_h1_upstream_head::<true>(
        head,
        status_code,
        // B-598: 上流が接続を閉じて終えた本文は veil も閉じるので、HTTP/1.0 には `close` を書く
        conn.or_close(conn.http10() && until_close),
        security,
        wasm_modules,
    )
    .await
    {
        Ok(head) => {
            super::compress::wasm_filter_h1_body(
                head,
                body,
                compression,
                client_encoding,
                wasm_modules,
            )
            .await
        }
        Err(local) => Err(local),
    };
    let (mut head, body) = match filtered {
        Ok(r) => r,
        // どちらの段のローカル応答も、上流の応答の代わりに送る（B-300・F-285）
        Err(mut local) => {
            let (len, written) = super::h1::write_wasm_local_response_h1(
                client_stream,
                &mut local,
                false,
                conn,
                false,
                write_timeout,
            )
            .await;
            return if written {
                // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                Relay::Answered(local.status_code, len, reusable, local.close)
            } else {
                // 書けなかった（書きかけかもしれないので閉じる）
                Relay::Answered(status_code, 0, reusable, true)
            };
        }
    };
    let head_len = head.len() as u64;
    let body_len = body.len() as u64;
    let body = if buffering_config.buffer_headers {
        head.extend_from_slice(&body);
        Bytes::new()
    } else {
        body
    };
    if !matches!(
        timeout(write_timeout, client_stream.write_all(head)).await,
        Ok((Ok(_), _))
    ) {
        return Relay::Answered(status_code, 0, reusable, true);
    }
    if !body.is_empty()
        && !matches!(
            timeout(write_timeout, client_stream.write_all(body)).await,
            Ok((Ok(_), _))
        )
    {
        return Relay::Answered(status_code, head_len, reusable, true);
    }
    Relay::Answered(status_code, head_len + body_len, reusable, until_close)
}

/// HTTP/1.1 の応答ヘッダの `Content-Type`・`Content-Encoding` の値（F-285 の圧縮の判定）。`Content-Encoding` は全部の行を見る
/// （[`crate::config::effective_content_encoding`]）
#[cfg(feature = "wasm")]
pub(super) fn h1_head_content_type_encoding(head: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut storage = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut storage);
    if resp.parse(head).is_err() {
        return (None, None);
    }
    let find = |n: &str| {
        resp.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(n))
            .map(|h| h.value.to_vec())
    };
    let encoding = crate::config::effective_content_encoding(
        resp.headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("content-encoding"))
            .map(|h| h.value),
    );
    (find("content-type"), encoding.map(<[u8]>::to_vec))
}

/// 溜める上限を超えた応答の代わりに 507 を返して閉じる（B-598。HTTP/1.0 の要求・上流が接続を閉じて終える応答）。まだ何も
/// 書いていない。`buffer_headers = false` の応答は、以前は上流のステータスで見出しを書いて閉じ、上流の失敗に数えなかったので、
/// ここでも数えない（要求の版はクライアントが選ぶので、上限を超える応答を HTTP/1.0 で求め続けるだけで、ほかの要求には
/// 応えている上流のサーキットブレーカーが開き得る）
#[cold]
async fn refuse_over_limit(
    client_stream: &mut ServerTls,
    buffering_config: &buffering::BufferingConfig,
) -> Relay {
    let _ = timeout(
        Duration::from_secs(buffering_config.client_write_timeout_secs),
        client_stream.write_all(ERR_MSG_INSUFFICIENT_STORAGE.to_vec()),
    )
    .await;
    // 書いた印を返す（呼び出し側は 502 を続けて書かない。B-602）
    let status = if buffering_config.buffer_headers {
        507
    } else {
        507 | super::forward::CLIENT_ENDED
    };
    Relay::Answered(status, 0, false, true)
}

/// ディスクへ溢れた chunked の本文を HTTP/1.0 へ返すときに、1 回に読んで解く大きさ（B-598）。送る間に要求 1 本が持つ
/// 本文は、この大きさの入れ物 1 つだけ
const SPILL_PIECE: usize = 256 * 1024;
/// メモリに溜めた chunked の本文をその場で解くとき、譲るまでに進む量（B-598。1 バイトの塊が続く本文は 1 バイトずつ解く）
const DECHUNK_STEP: usize = 64 * 1024;

/// B-598: 溜めた chunked の本文を、区切りを解いた本文として送れる形にする。メモリの本文はその場で解く。ディスクへ溢れた
/// 本文は、断片ごとに読んで解いた後の長さ（`Content-Length`）だけを数える（送るときにもう 1 度読む。
/// [`send_dechunked_buffered`]）。本文を持たない結果はそのまま返す
async fn dechunk_buffered(body: BufferedBodyResult) -> BufferedBodyResult {
    match body {
        BufferedBodyResult::Memory(mut data) => {
            dechunk_in_place(&mut data).await;
            BufferedBodyResult::Memory(data)
        }
        BufferedBodyResult::Disk { file, .. } => match dechunked_spill_len(file.path()).await {
            Ok(size) => BufferedBodyResult::Disk { file, size },
            Err(e) => {
                error!("Failed to read disk buffer: {}", e);
                BufferedBodyResult::Failed
            }
        },
        other => other,
    }
}

/// chunked の区切りのままの `data` を、その場で本文のデータだけに詰める（[`push_chunk_data`] と同じ結果）。解いたデータは
/// 元の位置より手前で短いので、本文と同じ大きさの 2 つ目の確保は要らない。終端の後ろは捨てる。[`DECHUNK_STEP`] ごとに譲る
async fn dechunk_in_place(data: &mut Vec<u8>) {
    let mut decoder = ChunkedDecoder::new_unlimited();
    let (mut read, mut write) = (0, 0);
    loop {
        let end = data.len().min(read + DECHUNK_STEP);
        let step = compact_chunks(&mut decoder, &mut data[..end], read, &mut write);
        read += step.consumed;
        if step.complete || step.invalid || read >= data.len() {
            break;
        }
        crate::runtime::yield_now().await;
    }
    data.truncate(write);
}

/// `data[read..]`（chunked の区切りのまま）のデータだけを、`data[*write..]` へ詰める（`*write` は `read` 以下）
fn compact_chunks(
    decoder: &mut ChunkedDecoder,
    data: &mut [u8],
    read: usize,
    write: &mut usize,
) -> ChunkStep {
    let mut step = ChunkStep {
        consumed: 0,
        complete: false,
        invalid: false,
    };
    while read + step.consumed < data.len() && !step.complete && !step.invalid {
        let at = read + step.consumed;
        let span = decoder.next_data_span(&data[at..]);
        let start = at + span.data_start;
        data.copy_within(start..start + span.data_len, *write);
        *write += span.data_len;
        step.consumed += span.consumed;
        step.complete = span.complete;
        step.invalid = span.limit_exceeded;
    }
    step
}

/// ディスクへ溢れた chunked の本文を、[`SPILL_PIECE`] ずつ読んで解く（B-598）。読み取りも解くのも offload のスレッドで行い、
/// イベントループを塞がない。塊の途中の状態は、断片の間で `decoder` が持ち越す
struct SpillPieces {
    file: std::fs::File,
    decoder: ChunkedDecoder,
    /// 今の断片のデータ（区切りだけの断片は空）
    data: Vec<u8>,
    /// 終端まで読んだ
    done: bool,
}

impl SpillPieces {
    async fn open(path: &std::path::Path) -> io::Result<Self> {
        let path = path.to_path_buf();
        // B-598: 同期の open は offload の閉包の中（専用のスレッド）で行う
        let file = crate::runtime::offload::offload(move || std::fs::File::open(path)).await?;
        Ok(Self {
            file,
            decoder: ChunkedDecoder::new_unlimited(),
            data: Vec::with_capacity(SPILL_PIECE),
            done: false,
        })
    }

    /// 次の断片を読んで解く。終端の前にファイルが終わったら誤り
    async fn next(mut self) -> io::Result<Self> {
        crate::runtime::offload::offload(move || {
            use std::io::Read as _;
            self.data.clear();
            self.decoder = ChunkedDecoder::new_unlimited();
            let limit = SPILL_PIECE as u64;
            if (&self.file).take(limit).read_to_end(&mut self.data)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let mut len = 0;
            let step = compact_chunks(&mut self.decoder, &mut self.data, 0, &mut len);
            self.data.truncate(len);
            self.done = step.complete;
            Ok(self)
        })
        .await
    }
}

/// ディスクへ溢れた chunked の本文の、区切りを解いた長さ
async fn dechunked_spill_len(path: &std::path::Path) -> io::Result<u64> {
    let mut pieces = SpillPieces::open(path).await?;
    let mut len = 0;
    while !pieces.done {
        pieces = pieces.next().await?;
        len += pieces.data.len() as u64;
    }
    Ok(len)
}

/// [`dechunk_buffered`] の本文を HTTP/1.0 のクライアントへ送る。`head` の `Content-Length` は解いた後の長さ。見出しは本文と
/// 繋がずに（写さずに）1 回のベクタの書きで送る。ディスクの本文は断片ごとに読む・解く・書くを繰り返し、溢れた本文の全部を
/// メモリへ読まない。上流の本文は読み切ってあるので、どの終わり方でも上流の接続は `reusable` に従う
async fn send_dechunked_buffered(
    client_stream: &mut ServerTls,
    head: Vec<u8>,
    body: BufferedBodyResult,
    write_timeout: Duration,
    status_code: u16,
    reusable: bool,
) -> Relay {
    let head_len = head.len() as u64;
    let (file, size) = match body {
        BufferedBodyResult::Disk { file, size } => (file, size),
        BufferedBodyResult::Memory(data) => {
            let total = head_len + data.len() as u64;
            let written = timeout(write_timeout, client_stream.write_all_vectored(head, data));
            if matches!(written.await, Ok((Ok(()), _, _))) {
                return Relay::Answered(status_code, total, reusable, false);
            }
            client_stream.skip_close_notify();
            return Relay::Answered(status_code, 0, reusable, true);
        }
        // 本文を持たない結果では呼ばない（1 バイトも書いていない）
        _ => return Relay::Unanswered(502),
    };
    let mut pieces = match SpillPieces::open(file.path()).await {
        Ok(p) => p,
        Err(e) => {
            error!("Failed to read disk buffer: {}", e);
            return Relay::Unanswered(502);
        }
    };
    let mut head = Some(head);
    // 書いた本文の長さと、見出しを含む全部の長さ
    let (mut sent, mut total) = (0u64, 0u64);
    while !pieces.done {
        pieces = match pieces.next().await {
            // 数えた長さを超えて書かない（余りが次の応答として読まれ得る）
            Ok(p) if sent + p.data.len() as u64 <= size => p,
            Ok(_) => break,
            Err(e) => {
                error!("Failed to read disk buffer: {}", e);
                break;
            }
        };
        let len = pieces.data.len() as u64;
        let data = std::mem::take(&mut pieces.data);
        let written = match head.take() {
            Some(head) => {
                match timeout(write_timeout, client_stream.write_all_vectored(head, data)).await {
                    Ok((Ok(()), _, data)) => Some(data),
                    _ => None,
                }
            }
            None if data.is_empty() => Some(data),
            None => match timeout(write_timeout, client_stream.write_all(data)).await {
                Ok((Ok(_), data)) => Some(data),
                _ => None,
            },
        };
        match written {
            Some(data) => pieces.data = data,
            None => {
                client_stream.skip_close_notify();
                return Relay::Answered(status_code, total, reusable, true);
            }
        }
        sent += len;
        total = head_len + sent;
    }
    if head.is_some() {
        // 最初の断片を読めなかった（1 バイトも書いていない）
        return Relay::Unanswered(502);
    }
    if sent == size {
        return Relay::Answered(status_code, total, reusable, false);
    }
    // 途中で終わった本文を正常な終わりに見せない（close_notify も送らない）
    client_stream.skip_close_notify();
    Relay::Answered(status_code, total, reusable, true)
}

/// 応答ヘッダ（`\r\n\r\n` で終わる）の終わりに `Content-Length` を足す。`Transfer-Encoding` があるときは足さない
/// （併記は区切りの食い違いになる。そのときは接続を閉じて本文の終わりを伝える）
fn add_content_length(headers_data: &mut Vec<u8>, len: u64) {
    if !headers_data.ends_with(b"\r\n\r\n") {
        return;
    }
    let has_te = headers_data
        .split(|&b| b == b'\n')
        .any(|line| line.len() >= 18 && line[..18].eq_ignore_ascii_case(b"transfer-encoding:"));
    if has_te {
        return;
    }
    headers_data.truncate(headers_data.len() - 2);
    headers_data.extend_from_slice(b"Content-Length: ");
    let mut n = itoa::Buffer::new();
    headers_data.extend_from_slice(n.format(len).as_bytes());
    headers_data.extend_from_slice(b"\r\n\r\n");
}

/// バックエンドからレスポンスを受信してバッファリング
///
/// 戻り値: Ok((status_code, headers_data, body_result, backend_wants_keep_alive, until_close, chunked))、見出しを得られ
/// なければ呼び出し側が返す `Err(Relay)`（B-629: 見出しの期限切れは `Unanswered(504)`、最初のバイトの前の EOF・読み取りの
/// 誤りは `Dead`〈F-177 の再送の候補〉、ほかは再送しない `Unanswered(502)`。以前はどれも `None` で、再送する 502 にしていた）
///
/// `until_close` は上流が接続を閉じて本文を終えた応答か（長さの無いままクライアントへ送るので、送った後に閉じる）。
pub(super) async fn receive_and_buffer_response<R>(
    backend_stream: &mut R,
    buffering_config: &buffering::BufferingConfig,
    mut cache_ctx: Option<&mut CacheSaveContext>,
    is_head: bool,
    // `mode = "adaptive"` で閾値を超える・長さの分からない応答を溜めずに返してよいか（B-296）
    allow_stream: bool,
) -> Result<(u16, Vec<u8>, BufferedBodyResult, bool, bool, bool), Relay>
where
    R: AsyncReadRent + Unpin,
{
    // 見出しの蓄積は先に `BUF_SIZE` を確保する（1 回の読み取りで見出しが揃う応答は伸ばさない）。応答をまだ 1 バイトも
    // 読んでいないかは `read_any` で見る（B-629。1 xx の中間応答を読み捨てると蓄積は空に戻るので、蓄積の長さでは見ない。
    // W17a の 6 段目までは蓄積を `Vec::new()` で始めて容量 0 を印にしていたが、最初の読み取りで伸ばす確保になり、要求あたり
    // 88〜96 命令増えた）
    let mut accumulated = Vec::with_capacity(BUF_SIZE);
    let mut read_any = false;

    // ヘッダー読み取り
    loop {
        let read_buf = buf_get();
        // B-629: 見出しは流す経路と同じ `BACKEND_HEADER_TIMEOUT`（10 秒）で打ち切って 504 にする（以前は `READ_TIMEOUT`
        // の 30 秒で、再送する 502 にしていた）
        let read_result = timeout(BACKEND_HEADER_TIMEOUT, backend_stream.read(read_buf)).await;

        let (res, mut returned_buf) = match read_result {
            Ok(result) => result,
            Err(_) => {
                warn!("Backend response header read timeout (buffering)");
                return Err(Relay::Unanswered(504));
            }
        };

        let n = match res {
            Ok(n) if n > 0 => n,
            _ => {
                buf_put(returned_buf);
                // まだ 1 バイトも読んでいなければ上流の接続が応答の前に切れていた（`Dead`: F-177 の再送の候補）、読んだ後なら
                // 再送しない 502（B-629）
                return Err(if read_any {
                    Relay::Unanswered(502)
                } else {
                    Relay::Dead
                });
            }
        };

        read_any = true;
        returned_buf.set_valid_len(n);
        accumulated.extend_from_slice(returned_buf.as_valid_slice());
        buf_put(returned_buf);

        // B-11: バックエンド由来の 1xx 中間応答を読み捨てる。
        drain_interim_responses(&mut accumulated);

        // ヘッダーが完全に受信されたかチェック
        if let Some(parsed) = parse_http_response(&accumulated) {
            // B-246: Content-Length の食い違い・Transfer-Encoding との併記は本文の区切りが決まらない（502）
            if parsed.framing_invalid {
                warn!("Backend response has conflicting Content-Length / Transfer-Encoding");
                return Err(Relay::Unanswered(502));
            }
            let status_code = parsed.status_code;
            // B-896: 頼んでいない 101 は、本文を溜める・キャッシュへ置く前に 502（上流の接続は戻さない）
            if status_code < 200 {
                return Err(super::compress::unrequested_interim(
                    status_code,
                    "buffered",
                ));
            }

            let header_len = parsed.header_len;
            let body_start = accumulated[header_len..].to_vec();
            let headers_data = accumulated[..header_len].to_vec();

            // キャッシュコンテキストにヘッダーを設定
            if let Some(ref mut ctx) = cache_ctx {
                let mut headers_storage = [httparse::EMPTY_HEADER; 64];
                let mut response = httparse::Response::new(&mut headers_storage);
                if response.parse(&headers_data).is_ok() {
                    let headers: Vec<(Box<[u8]>, Box<[u8]>)> = response
                        .headers
                        .iter()
                        .map(|h| (h.name.as_bytes().into(), h.value.into()))
                        .collect();
                    ctx.set_headers(headers, status_code);
                }
            }

            // ボディをバッファリング
            // B-245: HEAD・1xx・204・304 は本文を持たない。B-246: TE は CL より優先
            let kind = parsed.body(is_head);
            let until_close = matches!(kind, ResponseBody::UntilClose);
            let chunked = matches!(kind, ResponseBody::Chunked);
            // B-296: adaptive は**応答の** Content-Length で決める（以前は要求の長さを見ていたので GET は常に溜めた）。
            // 閾値以下の長さ・本文の無い応答だけ溜め、超える・chunked・長さ不明は流す
            if allow_stream && buffering_config.mode == crate::buffering::BufferingMode::Adaptive {
                let small = match kind {
                    ResponseBody::None => true,
                    ResponseBody::Length(len) => len <= buffering_config.adaptive_threshold,
                    ResponseBody::Chunked | ResponseBody::UntilClose => false,
                };
                if !small {
                    return Ok((
                        status_code,
                        headers_data,
                        BufferedBodyResult::Stream {
                            kind,
                            initial: body_start,
                        },
                        !parsed.is_connection_close,
                        until_close,
                        chunked,
                    ));
                }
            }
            let (body_result, reusable) = buffer_response_body_with_spillover(
                backend_stream,
                kind,
                body_start,
                buffering_config,
                cache_ctx,
            )
            .await;
            // B-244: 本文を区切りどおりに読み切った接続だけを戻す
            let backend_wants_keep_alive = !parsed.is_connection_close && reusable;

            return Ok((
                status_code,
                headers_data,
                body_result,
                backend_wants_keep_alive,
                until_close,
                chunked,
            ));
        }

        // ヘッダーが大きすぎる場合は中止
        // B-234: ヘッダが 65 個以上・不正な応答は待たずに失敗
        if accumulated.len() > MAX_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&accumulated)
        {
            return Err(Relay::Unanswered(502));
        }
    }
}

/// ディスクバッファをクライアントに送信
pub(super) async fn send_disk_buffer_to_client(
    client_stream: &mut ServerTls,
    path: &std::path::Path,
    size: u64,
    timeout_secs: u64,
) -> Option<u64> {
    // whole-file 読み込みはイベントループをブロックするためオフロードする（F-29）。
    let path_owned = path.to_path_buf();
    // 理由付き allow: 同期 FS は offload 閉包内（専用ワーカースレッド）で実行され、イベントループを塞がない。
    #[allow(clippy::disallowed_methods)]
    let data = match crate::runtime::offload::offload(move || std::fs::read(path_owned)).await {
        Ok(d) => d,
        Err(e) => {
            error!("Failed to read disk buffer: {}", e);
            return None;
        }
    };

    // クライアントに送信
    let write_result = timeout(
        Duration::from_secs(timeout_secs),
        client_stream.write_all(data),
    )
    .await;

    match write_result {
        Ok((Ok(_), _)) => Some(size),
        _ => None,
    }
}

/// レスポンスボディをバッファリング（ディスクスピルオーバー対応）
///
/// 本文を区切り（`kind`）どおりに読み切ったときだけ `Memory`・`Disk` を返し、キャッシュに保存する。
/// 途中で止まった・区切りが不正な本文は `Failed`（クライアントへは未送信なので 502 にする）、
/// 上限を超えた本文は `LimitExceeded`（以前はディスク無しのとき切り詰めた本文を元の Content-Length で送っていた）。
/// 2 つ目の戻り値は上流接続を再利用してよいか（終端の後ろにバイトが無く、接続の終わりで区切る応答でない）。
pub(super) async fn buffer_response_body_with_spillover<R>(
    backend_stream: &mut R,
    kind: ResponseBody,
    initial_body: Vec<u8>,
    buffering_config: &buffering::BufferingConfig,
    cache_ctx: Option<&mut CacheSaveContext>,
) -> (BufferedBodyResult, bool)
where
    R: AsyncReadRent + Unpin,
{
    let mut body = initial_body;
    let start = response_body_start(kind, &body);
    body.truncate(start.send);
    let mut extra = start.extra;
    let mut complete = start.done;
    let mut decoder = start.into_decoder();
    let mut remaining = match kind {
        ResponseBody::Length(cl) => cl.saturating_sub(body.len()),
        _ => 0,
    };
    // ディスクがあればディスクの上限、無ければメモリの上限まで溜められる
    let limit = if buffering_config.disk_buffer_path.is_some() {
        buffering_config.max_disk_buffer
    } else {
        buffering_config.max_memory_buffer
    };

    debug!(
        "buffer_response_body_with_spillover: kind={:?}, initial_body_len={}, max_mem={}, max_disk={}",
        kind,
        body.len(),
        buffering_config.max_memory_buffer,
        buffering_config.max_disk_buffer
    );

    if let ResponseBody::Length(cl) = kind {
        if cl > limit {
            ftlog::warn!(
                "Response size {} exceeds buffer limit {}, aborting buffer",
                cl,
                limit
            );
            return (BufferedBodyResult::LimitExceeded, false);
        }
    }

    // 上流がユーザー空間の TLS で、veil の復号より速く送り続ける間も、読み取り 16 回ごとに譲る（B-612。`drain_loop!`。
    // 平文・kTLS の上流は譲らない元のループ）
    drain_loop!(backend_stream, !complete, {
        let read_buf = buf_get();
        let (res, mut returned_buf) =
            match timeout(READ_TIMEOUT, backend_stream.read(read_buf)).await {
                Ok(result) => result,
                // B-244: 上流が止まった本文は途中（以前は読めた分を完全な本文として送り、キャッシュしていた）
                Err(_) => return (BufferedBodyResult::Failed, false),
            };
        let n = match res {
            Ok(n) if n > 0 => n,
            res => {
                buf_put(returned_buf);
                // 接続の終わりで区切る応答だけは EOF が終端。TLS は close_notify を受けたときだけ（F-282）
                if res.is_ok()
                    && matches!(kind, ResponseBody::UntilClose)
                    && backend_stream.eof_was_clean()
                {
                    break;
                }
                return (BufferedBodyResult::Failed, false);
            }
        };
        returned_buf.set_valid_len(n);
        let chunk = returned_buf.as_valid_slice();
        let take = match kind {
            ResponseBody::Length(_) => {
                let take = n.min(remaining);
                remaining -= take;
                complete = remaining == 0;
                take
            }
            ResponseBody::Chunked => {
                let (fr, consumed) = decoder.feed_counted(chunk);
                match fr {
                    ChunkedFeedResult::Complete => complete = true,
                    ChunkedFeedResult::Continue => {}
                    ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded => {
                        buf_put(returned_buf);
                        return (BufferedBodyResult::Failed, false);
                    }
                }
                consumed
            }
            ResponseBody::UntilClose => n,
            ResponseBody::None => 0,
        };
        extra |= take < n;
        if body.len() + take > limit {
            buf_put(returned_buf);
            ftlog::warn!("Response exceeds buffer limit {}, aborting buffer", limit);
            return (BufferedBodyResult::LimitExceeded, false);
        }
        body.extend_from_slice(&chunk[..take]);
        buf_put(returned_buf);
    });

    let reusable = !extra && !matches!(kind, ResponseBody::UntilClose);

    // キャッシュに保存（区切りどおりに読み切った本文だけ。上流が閉じて終わる本文は、流す経路・HTTP/2・HTTP/3 と同じく
    // 保存しない。F-257）
    if let Some(ctx) = cache_ctx.filter(|_| !matches!(kind, ResponseBody::UntilClose)) {
        ctx.append_body(&body);
        ctx.save_to_cache().await;
    }

    if body.len() > buffering_config.max_memory_buffer {
        if let Some(ref disk_path) = buffering_config.disk_buffer_path {
            debug!(
                "Response size {} exceeds memory limit {}, spilling to disk",
                body.len(),
                buffering_config.max_memory_buffer
            );
            let key = buffering::disk_buffer::unique_key();
            let size = body.len() as u64;
            return match buffering::disk_buffer::write_to_disk(disk_path, key.as_bytes(), body)
                .await
            {
                Ok(file) => (BufferedBodyResult::Disk { file, size }, reusable),
                Err(e) => {
                    error!("Failed to write disk buffer: {}", e);
                    (BufferedBodyResult::Failed, false)
                }
            };
        }
    }

    (BufferedBodyResult::Memory(body), reusable)
}

#[cfg(test)]
mod tests {
    use super::add_content_length;
    use super::{
        compact_chunks, dechunk_in_place, dechunked_spill_len, push_chunk_data, ChunkedDecoder,
        SpillPieces, DECHUNK_STEP, SPILL_PIECE,
    };

    /// 1 バイトの塊だけで `len` バイト（区切り込みでその 6 倍）の chunked の本文
    fn one_byte_chunks(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 * len + 5);
        for i in 0..len {
            out.extend_from_slice(&[b'1', b'\r', b'\n', b'a' + (i % 23) as u8, b'\r', b'\n']);
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    /// B-598: その場で解く処理は、[`DECHUNK_STEP`] ごとに 1 回譲る（1 回の poll で本文の全部を解かない）
    #[test]
    fn b598_dechunk_in_place_yields_by_size() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let mut data = one_byte_chunks(DECHUNK_STEP);
        let steps = data.len() / DECHUNK_STEP;
        assert!(steps >= 6);
        let mut want = Vec::new();
        push_chunk_data(&mut ChunkedDecoder::new_unlimited(), &data, &mut want);
        crate::runtime::block_on(async move {
            let mut polls = 0;
            {
                let mut dechunk = std::pin::pin!(dechunk_in_place(&mut data));
                std::future::poll_fn(|cx| {
                    polls += 1;
                    std::future::Future::poll(dechunk.as_mut(), cx)
                })
                .await;
            }
            assert!(data == want, "the body differs");
            assert!(polls > steps, "{polls} polls for {steps} steps");
        });
    }

    /// B-598: ディスクへ溢れた本文は、[`SPILL_PIECE`] までの断片ごとに解く。1 つの断片が持つのはその大きさまでで、入れ物は
    /// 使い回し、塊・塊の大きさの行・トレーラーが断片の境をまたいでも、全部を一度に解いた結果と同じ。終端の無いファイルは誤り
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn b598_spilled_body_is_dechunked_piece_by_piece() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        // データの終わり・改行・次の塊の大きさの行の全部の位置に最初の断片の境が来るよう、最初の塊の長さを 1 ずつずらす
        let mut inputs = vec![one_byte_chunks(SPILL_PIECE / 4)];
        for shift in 0..32 {
            let mut input = Vec::new();
            for len in [SPILL_PIECE - 32 + shift, SPILL_PIECE + 5, 1] {
                input.extend_from_slice(format!("{len:x};ext=1\r\n").as_bytes());
                input.extend((0..len).map(|i| b'a' + (i % 23) as u8));
                input.extend_from_slice(b"\r\n");
            }
            input.extend_from_slice(b"0\r\nX-Trailer: v\r\n\r\n");
            inputs.push(input);
        }
        let dir = tempfile::tempdir().unwrap();
        crate::runtime::block_on(async move {
            for (i, input) in inputs.iter().enumerate() {
                let mut want = Vec::new();
                push_chunk_data(&mut ChunkedDecoder::new_unlimited(), input, &mut want);
                let path = dir.path().join(format!("{i}.buf"));
                std::fs::write(&path, input).unwrap();
                let len = dechunked_spill_len(&path).await.unwrap();
                assert_eq!(len, want.len() as u64, "{i}");
                let mut pieces = SpillPieces::open(&path).await.unwrap();
                let mut got = Vec::new();
                while !pieces.done {
                    pieces = pieces.next().await.unwrap();
                    assert!(pieces.data.capacity() <= SPILL_PIECE + 64, "{i}");
                    got.extend_from_slice(&pieces.data);
                }
                assert!(got == want, "{i}: the body differs");

                std::fs::write(&path, &input[..input.len() - 3]).unwrap();
                assert!(dechunked_spill_len(&path).await.is_err(), "{i}");
            }
        });
    }

    /// B-598: その場で区切りを解いた結果は、[`push_chunk_data`] で別の入れ物へ解いた結果と同じ（1 バイトずつの区切り・
    /// 拡張・トレーラー・終端の後ろ・途中で切れた入力・大きい本文）
    #[test]
    fn b598_dechunk_in_place_matches_push_chunk_data() {
        let small: &[u8] = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: v\r\n\r\nNEXT";
        let one_byte: Vec<u8> = b"abc"
            .iter()
            .flat_map(|&b| [b'1', b'\r', b'\n', b, b'\r', b'\n'])
            .chain(*b"0\r\n\r\n")
            .collect();
        let part: Vec<u8> = (0..7001u32).map(|i| b'a' + (i % 23) as u8).collect();
        let mut big = Vec::new();
        for _ in 0..40 {
            big.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            big.extend_from_slice(&part);
            big.extend_from_slice(b"\r\n");
        }
        big.extend_from_slice(b"0\r\n\r\n");
        let cut = &small[..small.len() - 20];
        for (input, len) in [
            (small, Some(11)),
            (&one_byte[..], Some(3)),
            (&big[..], Some(40 * 7001)),
            (cut, None),
            (b"5\r\nhello\r\nzz\r\nx", None),
            (b"", Some(0)),
        ] {
            let mut want = Vec::new();
            push_chunk_data(&mut ChunkedDecoder::new_unlimited(), input, &mut want);
            let mut got = input.to_vec();
            let mut write = 0;
            compact_chunks(
                &mut ChunkedDecoder::new_unlimited(),
                &mut got,
                0,
                &mut write,
            );
            got.truncate(write);
            assert_eq!(got, want);
            if let Some(len) = len {
                assert_eq!(got.len(), len);
            }
        }
    }

    /// B-262: 接続の終わりで区切る応答に長さを足す（Transfer-Encoding があるときは足さない）
    #[test]
    fn add_content_length_to_close_delimited_head() {
        let mut h =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n".to_vec();
        add_content_length(&mut h, 23);
        assert_eq!(
            h,
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: 23\r\n\r\n"
        );

        let te = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n".to_vec();
        let mut h = te.clone();
        add_content_length(&mut h, 5);
        assert_eq!(h, te);
    }

    /// 決まった応答を 1 回で返す上流
    struct OneShot(Option<&'static [u8]>);

    impl crate::runtime::io::AsyncReadRent for OneShot {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            let Some(c) = self.0.take() else {
                return (Ok(0), buf);
            };
            let n = c.len().min(buf.bytes_total());
            // SAFETY: write_ptr は bytes_total バイト書ける。n バイトだけ書いて初期化済みにする
            unsafe {
                std::ptr::copy_nonoverlapping(c.as_ptr(), buf.write_ptr(), n);
                buf.set_init(n);
            }
            (Ok(n), buf)
        }
    }

    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    fn runtime_available() -> bool {
        true
    }

    /// B-629: 応答の見出しの前に上流が閉じたとき、まだ 1 バイトも読んでいなければ `Dead`（F-177 の再送の候補）、見出しの
    /// 途中まで読んだ・1xx の中間応答だけを読んだ後なら再送しない `Unanswered(502)`（W17a の 7 段目: 蓄積の容量を印に
    /// しなくなったので、ここで見る）
    #[test]
    fn head_read_ended_tells_no_byte_from_some_bytes() {
        use super::{receive_and_buffer_response, Relay};
        use crate::buffering::BufferingConfig;
        if !runtime_available() {
            return;
        }
        let cfg = BufferingConfig::default();
        crate::runtime::block_on(async move {
            let cases: [(Option<&'static [u8]>, bool); 3] = [
                (None, true),
                (Some(&b"HTTP/1.1 200 OK\r\nContent-Le"[..]), false),
                (Some(&b"HTTP/1.1 100 Continue\r\n\r\n"[..]), false),
            ];
            for (resp, dead) in cases {
                let mut up = OneShot(resp);
                let got = receive_and_buffer_response(&mut up, &cfg, None, false, false).await;
                match got {
                    Err(Relay::Dead) => assert!(dead, "{resp:?}: Dead"),
                    Err(Relay::Unanswered(502)) => assert!(!dead, "{resp:?}: Unanswered(502)"),
                    Err(other) => panic!("{resp:?}: {other:?}"),
                    Ok(_) => panic!("{resp:?}: a response"),
                }
            }
        });
    }

    /// B-296: adaptive は応答の Content-Length で決める（閾値以下は溜め、超える・chunked は流す）。
    /// Wasm の応答本文のフェーズがあるとき（allow_stream = false）は常に溜める
    #[test]
    fn adaptive_decides_on_the_response_length() {
        use super::{receive_and_buffer_response, BufferedBodyResult};
        use crate::buffering::{BufferingConfig, BufferingMode};
        if !runtime_available() {
            return;
        }
        let cfg = BufferingConfig {
            mode: BufferingMode::Adaptive,
            adaptive_threshold: 8,
            ..Default::default()
        };
        crate::runtime::block_on(async move {
            let cases: [(&'static [u8], bool, bool); 4] = [
                (
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
                    true,
                    false,
                ),
                (
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world",
                    true,
                    true,
                ),
                (
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
                    true,
                    true,
                ),
                (
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world",
                    false,
                    false,
                ),
            ];
            for (resp, allow_stream, streamed) in cases {
                let mut up = OneShot(Some(resp));
                let (status, _, body, ..) =
                    receive_and_buffer_response(&mut up, &cfg, None, false, allow_stream)
                        .await
                        .expect("response");
                assert_eq!(status, 200);
                assert_eq!(
                    matches!(body, BufferedBodyResult::Stream { .. }),
                    streamed,
                    "{}",
                    String::from_utf8_lossy(resp)
                );
            }
        });
    }
}
