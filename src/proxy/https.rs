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
    client_conn: ClientConn,
    tls_profile: crate::upstream_tls::TlsProfile,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    // キャッシュの外れの要求の応答を取り込む（平文の上流と同じ。F-257）
    mut cache_ctx: Option<&mut CacheSaveContext>,
    // 本文の終わりより後ろまで読んだ分（次の要求）を足す先（B-626）
    pipelined: &mut BytesMut,
) -> Option<(ServerTls, u16, u64, bool)> {
    let client_wants_close = client_conn.close();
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
                client_conn,
                pipelined,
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
                client_conn,
                cache_ctx.as_deref_mut(),
                pipelined,
            )
            .await
        };

        match result {
            Relay::Answered(status_code, total, backend_wants_keep_alive, client_must_close) => {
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
            // プールから取り出した接続が応答前に死んでいた（要求を書けなかった・応答の最初のバイトの前の EOF・エラー）。
            // 新規接続で一度だけ透過リトライ。死んだ接続はプールに戻さない。それ以外の応答を得られなかった中継
            // （見出しの期限切れ・答え始めた後の失敗など）は再送しない（B-629）
            Relay::Dead if from_pool && replayable && attempt < 2 => {
                crate::metrics::record_retry(target.conn_addr().as_str(), "stale_connection");
                continue;
            }
            // B-17: クライアントへ 1 バイトも送らないままバックエンド異常で終わった場合、
            // エラーページ（502/504）を即時送出してクローズする（本文を上流へ送る途中で失敗した要求を含む）。
            // B-602: 応答を書いたかは中継の戻り値で見る（大きさとステータスから推し量らない）。要求の本文がクライアントの側で
            // 終わった `Client` は上流の接続を戻さず stale-if-error も返さない（B-627）
            unanswered => {
                return Box::pin(answer_early_or_unrelayed_tls(
                    client_stream,
                    &mut backend_stream,
                    matches!(unanswered, Relay::Dead) && (content_length > 0 || is_chunked),
                    unanswered.unrelayed_code(),
                    compression,
                    client_encoding,
                    security,
                    &wasm_modules,
                    cache_ctx.as_deref(),
                    request_body_unread(content_length, is_chunked, initial_body),
                    client_conn,
                ))
                .await;
            }
        }
    }
}

/// B-851: `forward::answer_early_or_unrelayed` の TLS の上流の版（条件と扱いは同じ）。要求の書き込みは上流から読まないので、
/// 上流の応答はソケット（か復号済みの未読の平文）にある。
///
/// `EARLY_REPLY_WAIT`（1 秒）が上限になるのは最初の暗号文のバイトの待ちだけで、届いた後は通常の応答の中継の期限
/// （見出し 10 秒など）に従う。可読にしたのがセッションチケット（NewSessionTicket）や 1xx だけの時は、502 が最大で
/// 見出しの期限ぶん遅れる。
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn answer_early_or_unrelayed_tls(
    mut client_stream: ServerTls,
    backend_stream: &mut ClientTls,
    try_early: bool,
    code: u16,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    cache_ctx: Option<&CacheSaveContext>,
    body_unread: bool,
    client_conn: ClientConn,
) -> Option<(ServerTls, u16, u64, bool)> {
    use crate::runtime::io::BufferedReadState as _;
    #[cfg(feature = "wasm")]
    let try_early = try_early && !super::compress::wasm_wants_response_body(wasm_modules);
    if try_early
        && (backend_stream.has_buffered_read_data()
            || timeout(
                crate::pool::EARLY_REPLY_WAIT,
                backend_stream.get_ref().readable_confirmed(),
            )
            .await
            .is_ok())
    {
        if body_unread {
            client_stream.defer_body_drain();
        }
        if let Relay::Answered(status, total, ..) = transfer_https_response_with_compression(
            backend_stream,
            &mut client_stream,
            compression,
            client_encoding,
            security,
            wasm_modules.clone(),
            false,
            client_conn.or_close(true),
            None,
        )
        .await
        {
            return Some((client_stream, status, total, true));
        }
    }
    super::forward::answer_unrelayed(client_stream, code, cache_ctx, security, body_unread).await
}

/// HTTPSリクエストを送信してレスポンスを受信（圧縮対応版）
/// 戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）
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
    // 下流の接続（閉じるなら応答ヘッダに `Connection: close` を付ける。B-360・B-598）
    conn: ClientConn,
    cache_ctx: Option<&mut CacheSaveContext>,
    // 本文の終わりより後ろまで読んだ分（次の要求）を足す先（B-626）
    pipelined: &mut BytesMut,
) -> Relay {
    // HEAD の応答は本文を持たない（B-245）
    let is_head = request_is_head(&request);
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
    // 見ない
    if is_chunked {
        let mut upstream = WatchedUpstream::new(backend_stream, !is_head);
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
            let mut upstream = WatchedUpstream::new(backend_stream, !is_head);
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

    // 4. レスポンスを受信して転送（圧縮対応）
    transfer_https_response_with_compression(
        backend_stream,
        client_stream,
        compression,
        client_encoding,
        security,
        wasm_modules,
        is_head,
        conn,
        cache_ctx,
    )
    .await
}

/// HTTPSレスポンス転送（圧縮対応版）。戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）
#[cfg_attr(not(feature = "wasm"), allow(unused_variables))]
pub(super) async fn transfer_https_response_with_compression(
    backend_stream: &mut ClientTls,
    client_stream: &mut ServerTls,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    is_head: bool,
    conn: ClientConn,
    // キャッシュの外れの要求の応答を取り込む（圧縮しない応答だけ。平文の上流と同じ。F-257）
    mut cache_ctx: Option<&mut CacheSaveContext>,
) -> Relay {
    let close = conn.close();
    // 応答のヘッダの蓄積。最初の読み込みのバッファをそのまま使う（`compress` の平文の経路と同じ）
    let mut accumulated: Vec<u8> = Vec::new();
    let mut total = 0u64;

    // ヘッダー読み取り用バッファ
    loop {
        // B-17: ヘッダー読取は専用の短いタイムアウトで打ち切り、504 へ即変換する
        let read_buf = buf_get();
        let read_result = timeout(BACKEND_HEADER_TIMEOUT, backend_stream.read(read_buf)).await;

        let (res, mut returned_buf) = match read_result {
            Ok(result) => result,
            Err(_) => {
                warn!("Backend response timeout while reading headers");
                return Relay::Unanswered(504);
            }
        };

        let n = match res {
            Ok(0) => {
                buf_put(returned_buf);
                warn!("Backend closed connection without sending response (read returned 0 bytes)");
                // まだ 1 バイトも読んでいなければ上流の接続が切れていた（F-177 の再送の候補。B-629）
                return super::compress::head_relay(super::compress::head_read_ended(
                    accumulated.capacity(),
                ));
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
                return super::compress::head_relay(super::compress::head_read_ended(
                    accumulated.capacity(),
                ));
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
                return Relay::Unanswered(502);
            }
            let status_code = parsed.status_code;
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
                    return Relay::Answered(r.1, r.0, r.2, r.3);
                }
            }
            let body_kind = parsed.body(is_head);
            // B-598: chunked のほかの転送符号は HTTP/1.0 のクライアントへ伝えられないので中継しない
            if conn.http10() && uncarriable_to_http10(body_kind, &accumulated[..parsed.header_len])
            {
                return Relay::Unanswered(502);
            }
            let backend_wants_keep_alive = !parsed.is_connection_close;

            let header_len = parsed.header_len;
            let body_start = &accumulated[header_len..];

            // Content-Type と Content-Encoding を取得
            let content_type = extract_header_value(&accumulated[..header_len], b"content-type");
            let existing_encoding =
                extract_header_value(&accumulated[..header_len], b"content-encoding");

            // 圧縮すべきか判定
            // 本文の無い応答（HEAD・204・304）は圧縮しない（本文を待たない。B-245）
            let should_compress = if body_kind == ResponseBody::None {
                // B-896: 1xx は本文の無い状態なので、この分岐の内側で断る（最終の応答の経路に比べを足さない）
                if status_code < 200 {
                    return super::compress::unrequested_interim(status_code, "https");
                }
                None
            } else {
                compression.should_compress(
                    client_encoding,
                    content_type,
                    parsed.content_length,
                    existing_encoding,
                    status_code,
                    h1_head_fields(&accumulated[..header_len]),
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
                    conn,
                    security,
                    status_code,
                    #[cfg(feature = "wasm")]
                    &wasm_modules,
                )
                .await;
                recycle_read_vec(accumulated);
                return compressed;
            } else {
                // 圧縮無効: そのまま転送（応答ヘッダの方針・Alt-Svc・Wasm・CORS を `compress` の平文の経路と共有）
                let modified_headers = match finish_h1_upstream_head::<false>(
                    &accumulated[..header_len],
                    status_code,
                    // B-598: HTTP/1.0 へは、長さの分からない本文は接続の終わりで示す
                    conn.for_body(body_kind),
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
                            conn,
                        )
                        .await
                        {
                            // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                            Some((st, n, asked)) => Relay::Answered(st, total + n, false, asked),
                            // 書けなかった（書きかけかもしれないので、ほかの応答を続けて書かずに閉じる）
                            None => Relay::Answered(status_code, total, false, true),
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
                // B-598: HTTP/1.0 へは chunked の区切りを解いて流し、接続を閉じる
                if conn.http10() && body_kind == ResponseBody::Chunked {
                    let outcome = Box::pin(transfer_dechunked_body(
                        backend_stream,
                        client_stream,
                        modified_headers,
                        &accumulated[header_len..header_len + start.send],
                        start.extra,
                        cache_ctx,
                    ))
                    .await;
                    recycle_read_vec(accumulated);
                    return Relay::Answered(
                        status_code,
                        outcome.total,
                        backend_wants_keep_alive && outcome.reusable(body_kind),
                        true,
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
                    // B-598: 接続の終わりで区切る応答の切り詰めを、正常な終わりに見せない（close_notify を送らない）
                    Ok((Err(_), _, body_data)) => {
                        recycle_read_vec(body_data.into_inner());
                        client_stream.skip_close_notify();
                        return Relay::Answered(status_code, total, false, true);
                    }
                    Err(_) => {
                        client_stream.skip_close_notify();
                        return Relay::Answered(status_code, total, false, true);
                    }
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
                return Relay::Answered(
                    status_code,
                    total,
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
            return Relay::Unanswered(502);
        }
    }
}
