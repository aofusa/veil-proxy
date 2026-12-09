//! HTTPS の上流のプロキシ（接続プール）
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// HTTPS プロキシ（コネクションプール対応）
// ====================

/// バックエンドへの新規 HTTPS（TCP+TLS）接続を確立する。
///
/// 成功時は確立済みの `ClientTls` を返す。失敗時は `(ステータスコード, クライアントへ
/// 返すエラーメッセージ)` を返す（接続エラー=502 / タイムアウト=504）。クライアントへの
/// 書き込みは呼び出し側が行う。
pub(crate) async fn connect_https_backend_fresh(
    target: &ProxyTarget,
    connect_timeout: Duration,
    tls_profile: crate::upstream_tls::TlsProfile,
) -> Result<ClientTls, (u16, &'static [u8])> {
    let addr = target.conn_addr(); // F-41/F-170: スタック上に構築（ヒープ確保なし、UDS 対応。TCP は従来と不変）
    let addr = addr.as_str();
    let backend_tcp = match timeout(connect_timeout, connect_target(target, addr)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Error,
            );
            crate::logging::log_throttled!(error, "Proxy connect error to {}: {}", addr, e);
            return Err((502, ERR_MSG_BAD_GATEWAY));
        }
        Err(_) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Timeout,
            );
            crate::logging::log_throttled!(error, "Proxy connect timeout to {}", addr);
            return Err((504, ERR_MSG_GATEWAY_TIMEOUT));
        }
    };

    // TLS接続（タイムアウト付き）
    // SNI名を使用（sni_nameが設定されていればそれを使用、なければhostを使用）
    // 上流の TLS の種類（検証しない・上流の mTLS。F-217）に合ったコネクタで張る
    let sni = target.sni();
    let tls_result = {
        let connector = crate::config::tls_connector(tls_profile);
        timeout(connect_timeout, connector.connect(backend_tcp, sni)).await
    };

    match tls_result {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Tls,
            );
            crate::logging::log_throttled!(
                error,
                "TLS connect error to {} (SNI: {}): {}",
                target.host,
                sni,
                e
            );
            Err((502, ERR_MSG_BAD_GATEWAY))
        }
        Err(_) => {
            crate::metrics::record_upstream_connect_error(
                crate::metrics::UpstreamConnectError::Tls,
            );
            crate::logging::log_throttled!(
                error,
                "TLS connect timeout to {} (SNI: {})",
                target.host,
                sni
            );
            Err((504, ERR_MSG_GATEWAY_TIMEOUT))
        }
    }
}

pub(super) async fn proxy_https_pooled(
    mut client_stream: ServerTls,
    target: &ProxyTarget,
    security: &SecurityConfig,
    compression: &CompressionConfig,
    buffering_config: &buffering::BufferingConfig,
    client_encoding: crate::config::ClientAccept,
    pool_key: &str,
    request: Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    client_wants_close: bool,
    tls_profile: crate::upstream_tls::TlsProfile,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    // キャッシュの外れの要求の応答を取り込む（平文の上流と同じ。F-257）
    mut cache_ctx: Option<&mut CacheSaveContext>,
) -> Option<(ServerTls, u16, u64, bool)> {
    // セキュリティ設定からタイムアウトを取得
    let connect_timeout = Duration::from_secs(security.backend_connect_timeout_secs);
    // セキュリティ設定からchunked最大サイズを取得
    let max_chunked = security.max_chunked_body_size as u64;
    // バッファリングが有効かどうか判定
    // F-97: gRPC は Full バッファをバイパス
    let is_grpc_req = request_bytes_indicate_grpc(&request);
    let buffering_enabled = !is_grpc_req && buffering_config.is_enabled();

    // プールから取り出した keep-alive 接続は、バックエンド側の idle タイムアウト等で
    // 既に閉じられていることがある。その場合バックエンドからの最初の read が即座に EOF を
    // 返し、クライアントへ何も送信されないまま 502 相当で終わってしまう（負荷時に顕在化する
    // 「応答が空になる」フレーキーの原因）。クライアントへ未送信であれば、新規接続で透過的に
    // 一度だけリトライする。
    //
    // リトライが安全なのは「リクエストボディがクライアントストリームから未読でない」場合に
    // 限る（ボディ全体が initial_body 内にあり、chunked でない）。ボディをストリーム転送する
    // リクエストは再送できないためリトライしない。
    // F-177: 冪等なメソッドに限る（POST 等は上流が処理済みの可能性があるので再送しない）。
    let replayable =
        !is_chunked && content_length <= initial_body.len() && request_line_is_idempotent(&request);
    // request / wasm_modules はリトライ時に再利用するため、リトライ可能な場合のみ複製を保持する。
    // （非リトライ要求では複製せず move するためホットパスに余分な割り当てを足さない）
    let mut request_holder = Some(request);

    let mut attempt = 0u32;
    loop {
        attempt += 1;
        // 接続取得: 初回はプール優先。リトライ時は必ず新規接続。
        let pooled = if attempt == 1 {
            HTTPS_POOL.with(|p| p.borrow_mut().get(pool_key))
        } else {
            None
        };
        let (mut backend_stream, from_pool) = match pooled {
            Some(stream) => (stream, true),
            None => match connect_https_backend_fresh(target, connect_timeout, tls_profile).await {
                Ok(stream) => (stream, false),
                Err((code, _msg)) => {
                    return super::forward::write_gateway_error(
                        client_stream,
                        code,
                        cache_ctx.as_deref(),
                        security,
                        request_body_unread(content_length, is_chunked, initial_body),
                    )
                    .await;
                }
            },
        };

        // リトライ可能要求の 1 回目は複製を渡し（次の試行のため原本を保持）、それ以外は move する。
        // 複製は要求バッファのプールから取る（要求ごとのヒープ確保にしない）。
        let req = match request_holder.as_deref() {
            Some(original) if replayable && attempt == 1 => {
                let mut copy = request_buf_get(original.len());
                copy.extend_from_slice(original);
                copy
            }
            _ => request_holder.take().unwrap_or_default(),
        };
        // wasm_modules は通常空（割り当てなし）のため毎試行クローンしても実質コストは無い。
        let wasm_mods = wasm_modules.clone();
        // F-285: Wasm の応答本文のフェーズを受けるモジュールがあれば本文を全部溜める（buffering = "full" の経路）
        #[cfg(feature = "wasm")]
        let wasm_body = super::compress::wasm_wants_response_body(&wasm_mods);
        #[cfg(not(feature = "wasm"))]
        let wasm_body = false;

        // `buffering` の適用を数える（圧縮の経路を通っても本文は溜める。B-273）
        // adaptive は応答の長さを見て溜めると決めたときに数える（proxy_request_buffered。B-296）
        if buffering_enabled
            && attempt == 1
            && buffering_config.mode == crate::buffering::BufferingMode::Full
        {
            record_buffering_used(&target.host);
        }
        let result = if wasm_body
            || (buffering_enabled && (!compression.enabled || !client_encoding.accepts_any()))
        {
            proxy_request_buffered(
                &mut client_stream,
                &mut backend_stream,
                req,
                content_length,
                is_chunked,
                initial_body,
                max_chunked,
                buffering_config,
                // Wasm で書き換える前の本文をキャッシュへ置かない（当たりは Wasm を通らない。平文の上流と同じ。F-257）
                if wasm_body {
                    None
                } else {
                    cache_ctx.as_deref_mut()
                },
                security,
                #[cfg(feature = "wasm")]
                &wasm_mods,
                #[cfg(feature = "wasm")]
                wasm_body.then_some((compression, client_encoding)),
                &target.host,
                client_wants_close,
            )
            .await
        } else {
            // リクエスト送信とレスポンス受信（圧縮対応）
            proxy_https_request_with_compression(
                &mut client_stream,
                &mut backend_stream,
                req,
                content_length,
                is_chunked,
                initial_body,
                max_chunked,
                compression,
                client_encoding,
                security,
                wasm_mods,
                client_wants_close,
                cache_ctx.as_deref_mut(),
            )
            .await
        };

        match result {
            Some((status_code, total, backend_wants_keep_alive, client_must_close)) => {
                // プールから取り出した接続が応答前に死んでいた（total==0 かつ status は初期値 502 = レスポンス未受信）。
                // クライアントへ未送信のため、新規接続で一度だけ透過リトライ。死んだ接続はプールに戻さない。
                if from_pool && total == 0 && status_code == 502 && replayable && attempt < 2 {
                    crate::metrics::record_retry(target.conn_addr().as_str(), "stale_connection");
                    continue;
                }
                // B-17: クライアントへ 1 バイトも送らないままバックエンド異常で終わった場合、
                // エラーページ（502/504）を即時送出してクローズする
                if total == 0 && status_code >= 500 {
                    return super::forward::write_gateway_error(
                        client_stream,
                        status_code,
                        cache_ctx.as_deref(),
                        security,
                        request_body_unread(content_length, is_chunked, initial_body),
                    )
                    .await;
                }
                // バックエンドがKeep-Aliveを許可している場合、プールに返却
                if backend_wants_keep_alive {
                    let max_idle = security.max_idle_connections_per_host;
                    let idle_timeout = security.idle_connection_timeout_secs;
                    HTTPS_POOL.with(|p| {
                        p.borrow_mut()
                            .put(pool_key, backend_stream, max_idle, idle_timeout)
                    });
                }
                // 408 (body timeout) sends Connection: close — must actually close
                // B-17: 上流異常でボディが完結しなかった場合もクローズする
                let should_close = client_wants_close || status_code == 408 || client_must_close;
                return Some((client_stream, status_code, total, should_close));
            }
            None => {
                // プール接続でのエラーかつクライアントへ未送信なら新規接続でリトライ
                if from_pool && replayable && attempt < 2 {
                    crate::metrics::record_retry(target.conn_addr().as_str(), "stale_connection");
                    continue;
                }
                // エラー発生時は接続を破棄（本文を上流へ送る途中で失敗した要求を含む）
                return super::forward::write_gateway_error(
                    client_stream,
                    502,
                    cache_ctx.as_deref(),
                    security,
                    request_body_unread(content_length, is_chunked, initial_body),
                )
                .await;
            }
        }
    }
}

/// HTTPSリクエストを送信してレスポンスを受信（圧縮対応版）
/// 戻り値: Option<(status_code, response_size, backend_wants_keep_alive)>
pub(super) async fn proxy_https_request_with_compression(
    client_stream: &mut ServerTls,
    backend_stream: &mut ClientTls,
    request: Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    max_chunked_body_size: u64,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    // 応答の後にクライアントの接続を閉じる（応答ヘッダに `Connection: close` を付ける。B-360）
    close: bool,
    cache_ctx: Option<&mut CacheSaveContext>,
) -> Option<(u16, u64, bool, bool)> {
    // HEAD の応答は本文を持たない（B-245）
    let is_head = request_is_head(&request);
    // 1. リクエストヘッダー送信
    let write_result = timeout(WRITE_TIMEOUT, backend_stream.write_all(request)).await;
    if !matches!(write_result, Ok((Ok(_), _))) {
        return None;
    }

    // 2. リクエストボディ送信（chunked は上限を見てから `transfer_chunked_body` が送る。B-555）
    if !is_chunked && !initial_body.is_empty() {
        let body_buf = initial_body.to_vec();
        let write_result = timeout(WRITE_TIMEOUT, backend_stream.write_all(body_buf)).await;
        if !matches!(write_result, Ok((Ok(_), _))) {
            return None;
        }
    }

    // 3. 残りのリクエストボディを転送
    if is_chunked {
        match transfer_chunked_body(
            client_stream,
            backend_stream,
            initial_body,
            max_chunked_body_size,
        )
        .await
        {
            ChunkedTransferResult::Complete => {}
            ChunkedTransferResult::Failed => return None,
            // 不正なチャンク形式（要求の密輸の防止で打ち切る）
            ChunkedTransferResult::Invalid => return None,
            // B-555: 上限を超えた本文は 413（以前は 502）
            ChunkedTransferResult::SizeLimitExceeded => {
                return Some(reply_chunked_too_large(client_stream).await);
            }
        }
    } else {
        let remaining = content_length.saturating_sub(initial_body.len());
        if remaining > 0 {
            let body_timeout = Duration::from_secs(security.client_body_timeout_secs);
            let timed_out = futures::select_biased! {
                _ = futures::FutureExt::fuse(crate::runtime::time::sleep(body_timeout)) => {
                    true
                }
                transferred = futures::FutureExt::fuse(transfer_exact_bytes(client_stream, backend_stream, remaining)) => {
                    if transferred < remaining as u64 { return None; }
                    false
                }
            };
            if timed_out {
                let _ = client_stream
                    .write_all(ERR_MSG_REQUEST_TIMEOUT.to_vec())
                    .await;
                return Some((408, 0, false, true));
            }
        }
    }

    // 4. レスポンスを受信して転送（圧縮対応）
    let (total, status_code, backend_wants_keep_alive, client_must_close) =
        transfer_https_response_with_compression(
            backend_stream,
            client_stream,
            compression,
            client_encoding,
            security,
            wasm_modules,
            is_head,
            close,
            cache_ctx,
        )
        .await;

    Some((
        status_code,
        total,
        backend_wants_keep_alive,
        client_must_close,
    ))
}

/// HTTPSレスポンス転送（圧縮対応版）
#[cfg_attr(not(feature = "wasm"), allow(unused_variables))]
pub(super) async fn transfer_https_response_with_compression(
    backend_stream: &mut ClientTls,
    client_stream: &mut ServerTls,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    is_head: bool,
    close: bool,
    // キャッシュの外れの要求の応答を取り込む（圧縮しない応答だけ。平文の上流と同じ。F-257）
    mut cache_ctx: Option<&mut CacheSaveContext>,
) -> (u64, u16, bool, bool) {
    // 応答のヘッダの蓄積。最初の読み込みのバッファをそのまま使う（`compress` の平文の経路と同じ）
    let mut accumulated: Vec<u8> = Vec::new();
    let mut total = 0u64;
    let mut status_code = 502u16;
    // 初期値false: エラー時はKeep-Aliveを無効化
    let mut backend_wants_keep_alive = false;

    // ヘッダー読み取り用バッファ
    loop {
        // B-17: ヘッダー読取は専用の短いタイムアウトで打ち切り、504 へ即変換する
        let read_buf = buf_get();
        let read_result = timeout(BACKEND_HEADER_TIMEOUT, backend_stream.read(read_buf)).await;

        let (res, mut returned_buf) = match read_result {
            Ok(result) => result,
            Err(_) => {
                warn!("Backend response timeout while reading headers");
                return (total, 504, false, true);
            }
        };

        let n = match res {
            Ok(0) => {
                buf_put(returned_buf);
                warn!("Backend closed connection without sending response (read returned 0 bytes)");
                return (total, status_code, backend_wants_keep_alive, true);
            }
            Ok(n) => n,
            Err(e) => {
                buf_put(returned_buf);
                // kTLS使用時はEIO (os error 5) が発生することがある
                // これはバックエンドがTLS close_notifyを送信せずに接続を閉じた場合に発生
                if is_connection_closed_error(&e) {
                    debug!(
                        "Backend closed connection (kTLS EIO or connection reset): {}",
                        e
                    );
                } else {
                    warn!("Backend read error: {}", e);
                }
                return (total, status_code, backend_wants_keep_alive, true);
            }
        };

        returned_buf.set_valid_len(n);
        if accumulated.is_empty() {
            // 最初の読み込みは読み取りバッファをそのまま蓄積にする（写しを作らない）
            recycle_read_vec(std::mem::replace(
                &mut accumulated,
                returned_buf.into_truncated(),
            ));
        } else {
            accumulated.extend_from_slice(returned_buf.as_valid_slice());
            buf_put(returned_buf);
        }

        // B-11: バックエンド由来の 1xx 中間応答（100 Continue / 103 Early Hints 等）を
        // 読み捨てる（最終応答と誤認して転送するとクライアントが最終応答を待ち続ける）。
        drain_interim_responses(&mut accumulated);

        // ヘッダーが完全に受信されたかチェック
        if let Some(parsed) = parse_http_response(&accumulated) {
            // B-246: 本文の長さを決められない応答は中継しない（応答の分割になる）
            if parsed.framing_invalid {
                warn!("Backend response has conflicting Content-Length / Transfer-Encoding");
                return (0, 502, false, true);
            }
            status_code = parsed.status_code;
            // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（B-492）
            if let Some(hit) =
                super::cache_lookup::gateway_error_stale(status_code, cache_ctx.as_deref())
            {
                if let Some(r) = super::cache_lookup::write_h1_stale(
                    client_stream,
                    hit,
                    status_code,
                    security,
                    close,
                )
                .await
                {
                    recycle_read_vec(accumulated);
                    return r;
                }
            }
            let body_kind = parsed.body(is_head);
            backend_wants_keep_alive = !parsed.is_connection_close;

            let header_len = parsed.header_len;
            let body_start = &accumulated[header_len..];

            // Content-Type と Content-Encoding を取得
            let content_type = extract_header_value(&accumulated[..header_len], b"content-type");
            let existing_encoding =
                extract_header_value(&accumulated[..header_len], b"content-encoding");

            // 圧縮すべきか判定
            // 本文の無い応答（HEAD・204・304）は圧縮しない（本文を待たない。B-245）
            let should_compress = if body_kind == ResponseBody::None {
                None
            } else {
                compression.should_compress(
                    client_encoding,
                    content_type,
                    parsed.content_length,
                    existing_encoding,
                )
            };

            if let Some(encoding) = should_compress {
                // 圧縮有効: ヘッダーを書き換えて圧縮転送
                let compressed = transfer_compressed_response(
                    client_stream,
                    backend_stream,
                    &accumulated[..header_len],
                    body_start,
                    body_kind,
                    encoding,
                    compression,
                    backend_wants_keep_alive,
                    close,
                    security,
                    status_code,
                    #[cfg(feature = "wasm")]
                    &wasm_modules,
                )
                .await;
                recycle_read_vec(accumulated);
                return match compressed {
                    Some((total, reusable)) => (total, status_code, reusable, false),
                    // 本文が途中で止まった・クライアントへ書けない（B-244）
                    None => (0, 502, false, true),
                };
            } else {
                // 圧縮無効: そのまま転送（応答ヘッダの方針・Alt-Svc・Wasm・CORS を `compress` の平文の経路と共有）
                let modified_headers = match finish_h1_upstream_head(
                    &accumulated[..header_len],
                    status_code,
                    close,
                    security,
                    #[cfg(feature = "wasm")]
                    &wasm_modules,
                )
                .await
                {
                    Ok(h) => h,
                    // 応答ヘッダの段のローカルレスポンス（B-300）。上流の本文は読まないので上流の接続は戻さない
                    Err(resp) => {
                        return match super::sendfile::write_h1_wasm_local(
                            client_stream,
                            &resp,
                            false,
                            close,
                        )
                        .await
                        {
                            Some((st, n)) => (total + n, st, false, false),
                            None => (total, status_code, false, true),
                        };
                    }
                };
                // F-59: ヘッダー + 初期ボディを平文接続では 1 回の SENDMSG で送出
                // B-244: 最初の読み込みのうち本文の終端までだけを送る（後ろは次の応答であり得る）
                let start = response_body_start(body_kind, body_start);
                if let Some(ref mut ctx) = cache_ctx {
                    capture_h1_upstream_head(
                        ctx,
                        &accumulated[..header_len],
                        status_code,
                        &accumulated[header_len..header_len + start.send],
                    );
                }
                accumulated.truncate(header_len + start.send);
                let mut body_data = crate::runtime::buf::SlicedIoBuf::new(accumulated);
                body_data.advance(header_len);
                let write_result = timeout(
                    WRITE_TIMEOUT,
                    client_stream.write_all_vectored(modified_headers, body_data),
                )
                .await;
                match write_result {
                    Ok((Ok(()), _, body_data)) => recycle_read_vec(body_data.into_inner()),
                    Ok((Err(_), _, body_data)) => {
                        recycle_read_vec(body_data.into_inner());
                        return (total, status_code, false, true);
                    }
                    Err(_) => return (total, status_code, false, true),
                }
                total += header_len as u64;
                total += start.send as u64;

                // 残りのボディを転送。区切りどおりに終わったときだけ上流接続を戻し、キャッシュに保存する（B-244）
                let outcome = transfer_response_body_rest(
                    backend_stream,
                    client_stream,
                    body_kind,
                    start,
                    cache_ctx,
                )
                .await;
                total += outcome.total;
                if !outcome.complete {
                    // B-17: 区切りに満たないまま上流が止まった・終わった。クライアントは残りを待ち続けるので閉じて知らせる
                    warn!("Backend response body incomplete ({:?})", body_kind);
                }
                return (
                    total,
                    status_code,
                    backend_wants_keep_alive && outcome.reusable(body_kind),
                    outcome.client_must_close(body_kind),
                );
            }
        }

        // B-17: レスポンスヘッダーの上限超過は 502 で即時応答する
        // B-234: ヘッダが 65 個以上・不正な応答は、上限か読み取りのタイムアウトまで待たずに 502
        if accumulated.len() > MAX_RESPONSE_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&accumulated)
        {
            warn!(
                "Backend response header too large (> {} bytes) or invalid",
                MAX_RESPONSE_HEADER_SIZE
            );
            return (0, 502, false, true);
        }
    }
}
