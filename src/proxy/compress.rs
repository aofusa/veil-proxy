//! 圧縮対応の送受信と応答の転送
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// HTTPリクエスト送信とレスポンス受信（圧縮対応版）
// ====================
//
// 圧縮設定が有効な場合、バックエンドからのレスポンスを動的に圧縮して
// クライアントに転送します。
//
// 圧縮判定:
// 1. compression.enabled が true
// 2. クライアントが Accept-Encoding で圧縮をサポート
// 3. Content-Type が圧縮対象
// 4. Content-Length が min_size 以上
// 5. バックエンドのレスポンスが未圧縮
// ====================

/// HTTPリクエストを送信してレスポンスを受信（圧縮対応版）
/// 戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）
pub(super) async fn proxy_http_request_with_compression(
    client_stream: &mut ServerTls,
    backend_stream: &mut TcpStream,
    request: Vec<u8>,
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    max_chunked_body_size: u64,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    cache_ctx: Option<&mut CacheSaveContext>,
    security: &SecurityConfig,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    // 下流の接続（閉じるなら応答ヘッダに `Connection: close` を付ける。B-360・B-598）
    conn: ClientConn,
    // 本文の終わりより後ろまで読んだ分（次の要求）を足す先（B-626）
    pipelined: &mut BytesMut,
) -> Relay {
    // HEAD の応答は本文を持たない（Content-Length があっても読まない。B-245）
    let is_head = request_is_head(&request);
    // 1. リクエストヘッダー送信（タイムアウト付き）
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
        // Chunked転送の場合（DoS対策: ルートごとのmax_chunked_body_sizeで制限）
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
        // Content-Length転送の場合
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

    // 4. レスポンスを受信して転送（圧縮対応、キャッシュ保存対応）
    transfer_response_with_compression(
        backend_stream,
        client_stream,
        compression,
        client_encoding,
        cache_ctx,
        security,
        wasm_modules,
        is_head,
        conn,
    )
    .await
}

// ====================
// レスポンス転送（圧縮対応版）
// ====================

/// レスポンスヘッダーを解析し、必要に応じて圧縮してクライアントに転送
/// キャッシュコンテキストが指定されている場合、レスポンスボディをキャプチャしてキャッシュに保存
///
/// 戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）。`Answered` の `client_must_close` は B-17: 上流異常
/// （CL 未達 EOF 等）でクライアント接続を即時クローズすべき場合に true。
#[cfg_attr(not(feature = "wasm"), allow(unused_variables))]
pub(super) async fn transfer_response_with_compression(
    backend_stream: &mut TcpStream,
    client_stream: &mut ServerTls,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    mut cache_ctx: Option<&mut CacheSaveContext>,
    security: &SecurityConfig,
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    is_head: bool,
    conn: ClientConn,
) -> Relay {
    let close = conn.close();
    // 応答のヘッダの蓄積。最初の読み込みのバッファ（プールの 64KB）をそのまま使う（下の読み込みの箇所）
    let mut accumulated: Vec<u8> = Vec::new();
    let mut total = 0u64;

    // kqueue・epoll: 要求を送った直後の 1 回目は応答がまだ届いていないのが普通なので、
    // 先読み（EAGAIN）+ 確認用 poll(2) を打たずにイベントを待ってから読む
    // （`runtime::reactor::tcp::TcpStream::readable_lazy` 参照）。
    #[cfg(any(veil_poller_kqueue, veil_poller_epoll))]
    let mut first_read = true;

    // ヘッダー読み取り用バッファ
    loop {
        // B-17: ヘッダー読取は専用の短いタイムアウトで打ち切り、504 へ即変換する
        let read_buf = buf_get();
        #[cfg(any(veil_poller_kqueue, veil_poller_epoll))]
        let wait_first = std::mem::replace(&mut first_read, false);
        let read_result = timeout(BACKEND_HEADER_TIMEOUT, async {
            #[cfg(any(veil_poller_kqueue, veil_poller_epoll))]
            if wait_first {
                if let Err(e) = backend_stream.readable_lazy().await {
                    return (Err(e), read_buf);
                }
            }
            backend_stream.read(read_buf).await
        })
        .await;

        let (res, mut returned_buf) = match read_result {
            Ok(result) => result,
            Err(_) => {
                warn!("Backend response header read timeout");
                return Relay::Unanswered(504);
            }
        };

        let n = match res {
            Ok(n) if n > 0 => n,
            // B-17: ヘッダー完了前の EOF・読み取りの誤りは 502 として即時応答する
            _ => {
                buf_put(returned_buf);
                return head_relay(head_read_ended(accumulated.capacity()));
            }
        };

        returned_buf.set_valid_len(n);
        if accumulated.is_empty() {
            // 最初の読み込み（1xx を読み捨てて空になった後も）は、読み取りバッファをそのまま蓄積にする。ヘッダと
            // 最初の本文が 1 回で届けば、写しを作らずに解析してクライアントへ送れる（以前は 64KB の Vec を確保して
            // 写し、最初の本文をさらに `to_vec` で写していた。54KB の応答で 1 要求あたり 108KB の写し）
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
                    return unrequested_interim(status_code, "compress");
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
                // 注意: 圧縮時はキャッシュ保存をスキップ（圧縮後のデータをキャッシュするには追加実装が必要）
                // リクエストごとに通る経路なので info ではなく debug（既定レベルで出さない）。
                ftlog::debug!(
                    "[Compression] Initializing compressed transfer with {:?}",
                    encoding
                );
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
                // 圧縮無効: そのまま転送（キャッシュ保存対応）
                // B-244: 最初の読み込みのうち本文の終端までだけを送る（後ろは次の応答であり得る）
                let start = response_body_start(body_kind, body_start);

                // キャッシュコンテキストがある場合、ヘッダーと最初の本文を取り込む
                if let Some(ref mut ctx) = cache_ctx {
                    capture_h1_upstream_head(
                        ctx,
                        &accumulated[..header_len],
                        status_code,
                        &body_start[..start.send],
                    );
                }

                // ヘッダーを修正（remove_response_headers・add_response_headers・Alt-Svc・Wasm・CORS）。1 本のバッファへ
                // 直接書く（以前は Wasm のあるルートでヘッダの行ごとに `format!` と `Vec` を作って連結していた）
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

                // B-598: HTTP/1.0 へは chunked の区切りを解いて流し、接続を閉じる
                if conn.http10() && body_kind == ResponseBody::Chunked {
                    let outcome = Box::pin(transfer_dechunked_body(
                        backend_stream,
                        client_stream,
                        modified_headers,
                        &body_start[..start.send],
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

                // 修正したヘッダー + 初期ボディを送信
                // F-59: 平文接続では 1 回の SENDMSG（scatter-gather）で送出
                // 本文は読み込みのバッファの中をそのまま渡す（本文の終端より後ろは切り落とす。B-244）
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

                // 残りのボディを転送（キャッシュキャプチャ対応）。区切りどおりに終わったときだけ
                // 上流接続を戻し、キャッシュに保存する（B-244。B-162 の小さい応答もここで保存する）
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

/// 上流の HTTP/1.1 の応答の見出しと、最初の読み込みに入っていた本文をキャッシュの保存へ取り込む（平文・HTTPS の上流で
/// 共有する。F-257）。キャッシュの外れの要求だけが通る
pub(super) fn capture_h1_upstream_head(
    ctx: &mut CacheSaveContext,
    head: &[u8],
    status_code: u16,
    first_body: &[u8],
) {
    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers_storage);
    if response.parse(head).is_ok() {
        ctx.set_header_pairs(
            response
                .headers
                .iter()
                .map(|h| (h.name.as_bytes(), h.value)),
            status_code,
        );
    }
    ctx.append_body(first_body);
}

/// 応答の見出しを読む途中の EOF・読み取りの誤り（ユーザー空間の中継。B-629）。まだ 1 バイトも読んでいない（蓄積の `Vec` が
/// 最初の読み取りのバッファに置き換わっていない＝容量 0。1xx を読み捨てて空になった蓄積は容量を持つ）なら、上流の接続が
/// 応答の前に切れていた（`Relay::Dead`。プールの接続なら F-177 の再送の候補）、読んだ後なら再送しない 502。戻り値は「まだ
/// 1 バイトも読んでいない」で、`Relay` は呼び出し側が定数で作る（[`head_relay`]。W17a の 7 段目: `Relay` を返すと、受け付けた
/// 要求の `Relay::Answered` までスタックに組み立てられる。splice の経路の `splice_head_read_ended` と同じ。`#[cold]` の
/// 呼び出しは残す）
#[cold]
#[inline(never)]
pub(super) fn head_read_ended(accumulated_capacity: usize) -> bool {
    accumulated_capacity == 0
}

/// 応答の見出しの前の EOF・読み取りの誤りの `Relay`（`nothing_read` は [`head_read_ended`] の戻り値。B-629）。定数の `Relay`
/// にする（W17a の 7 段目。splice の経路も使う）
#[inline(always)]
pub(super) fn head_relay(nothing_read: bool) -> Relay {
    if nothing_read {
        Relay::Dead
    } else {
        Relay::Unanswered(502)
    }
}

/// 読み捨て（[`drain_interim_responses`]）の後に残った 200 未満の状態（101）は、アップグレードを頼んでいない中継では
/// 上流の誤り。502 にして上流の接続はプールへ返さない（101 の後ろのバイトが次の要求の応答になる。B-896）。
/// `relay` はどの中継の経路かを表す語
#[cold]
#[inline(never)]
pub(super) fn unrequested_interim(status_code: u16, relay: &'static str) -> Relay {
    warn!(
        "Backend sent status {status_code} to a request that asked for no upgrade ({relay} relay)"
    );
    Relay::Unanswered(502)
}

/// 応答のヘッダの蓄積に使った読み取りバッファをプールへ返す（まだ何も読んでいない空の `Vec` は捨てる）。
#[inline]
pub(super) fn recycle_read_vec(buf: Vec<u8>) {
    if buf.capacity() >= BUF_SIZE {
        buf_put_vec(buf);
    }
}

/// F-285: 応答本文の Wasm フェーズを受けるモジュールがあるか（無いルートは本文を溜めない）。
#[cfg(feature = "wasm")]
pub(crate) fn wasm_wants_response_body(
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> bool {
    if wasm_modules.is_empty() {
        return false;
    }
    CURRENT_CONFIG
        .load()
        .wasm_filter_engine
        .as_ref()
        .is_some_and(|e| e.wants_response_body(wasm_modules))
}

/// F-285: 溜めた応答本文へ Wasm の `on_http_response_body` を `end_of_stream = true` で 1 回かける
/// （HTTP/3 の F-132 と同じ）。`Err` はモジュールのローカル応答（`send_local_response`）。
#[cfg(feature = "wasm")]
pub(crate) async fn wasm_filter_response_body(
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    body: Bytes,
) -> Result<Bytes, crate::wasm::LocalResponse> {
    // エンジンは要求の並びが持つもの（設定の Guard を Wasm の呼び出しの間持たない。B-501）
    let Some(engine) = wasm_modules.engine() else {
        return Ok(body);
    };
    match crate::wasm::http_executor::apply_wasm_response_body(engine, wasm_modules, body, true)
        .await
    {
        crate::wasm::http_executor::WasmBodyOutcome::Continue(b) => Ok(b),
        crate::wasm::http_executor::WasmBodyOutcome::LocalResponse(r) => Err(r),
    }
}

/// HTTP/1.1 の応答ヘッダ（空行まで）の本文の区切りを `Content-Length: len` に置き換える（`Transfer-Encoding`・
/// 元の `Content-Length` を除く。本文を書き換えた・chunked を溜めて解いたとき。F-285）
#[cfg(feature = "wasm")]
pub(super) fn set_h1_content_length(head: &mut Vec<u8>, len: usize) {
    if !head.ends_with(b"\r\n\r\n") {
        return;
    }
    remove_h1_lines(head, &[b"content-length", b"transfer-encoding"]);
    head.truncate(head.len() - 2);
    head.extend_from_slice(b"Content-Length: ");
    let mut n = itoa::Buffer::new();
    head.extend_from_slice(n.format(len).as_bytes());
    head.extend_from_slice(b"\r\n\r\n");
}

/// HTTP/1.1 の応答ヘッダ（空行まで）から、名前が `names`（小文字）のどれかの行を除く（ステータス行と空行は残す）
#[cfg(feature = "wasm")]
fn remove_h1_lines(head: &mut Vec<u8>, names: &[&[u8]]) {
    let mut out = Vec::with_capacity(head.len() + 24);
    for (i, line) in head.split_inclusive(|&b| b == b'\n').enumerate() {
        let name = line
            .split(|&b| b == b':')
            .next()
            .unwrap_or(b"")
            .trim_ascii();
        if i == 0 || !names.iter().any(|n| name.eq_ignore_ascii_case(n)) {
            out.extend_from_slice(line);
        }
    }
    *head = out;
}

/// 応答ヘッダの段を通した HTTP/1.1 の head（空行まで）と溜めた本文に、Wasm の応答本文の段と圧縮をかける（F-285）。
/// 戻り値は `Content-Length` を付け直した head と、送る本文
#[cfg(feature = "wasm")]
pub(super) async fn wasm_filter_h1_body(
    mut head: Vec<u8>,
    body: Bytes,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Result<(Vec<u8>, Bytes), crate::wasm::LocalResponse> {
    let body = wasm_filter_response_body(wasm_modules, body).await?;
    let (ct, ce) = super::buffered::h1_head_content_type_encoding(&head);
    let body = match compression.should_compress(
        client_encoding,
        ct.as_deref(),
        Some(body.len()),
        ce.as_deref(),
        // ステータスの行（`HTTP/1.1 206 ...`）の 3 桁。veil が組んだ先頭
        head.get(9..12)
            .and_then(|s| std::str::from_utf8(s).ok()?.parse().ok())
            .unwrap_or(200),
        h1_head_fields(&head),
    ) {
        Some(enc) => match crate::static_response::compress_body(&body, enc, compression) {
            Some(out) => {
                // 圧縮するのは `Content-Encoding` が無い・`identity` のときだけ（後者の行は落とす）
                if ce.is_some() {
                    remove_h1_lines(&mut head, &[b"content-encoding"]);
                }
                weaken_h1_etags(&mut head);
                add_h1_content_encoding(&mut head, enc);
                Bytes::from(out)
            }
            // 圧縮器が失敗したら、圧縮せずに送る（`Vary` は付ける。B-1235）
            None => {
                add_h1_vary(&mut head);
                body
            }
        },
        None => body,
    };
    set_h1_content_length(&mut head, body.len());
    Ok((head, body))
}

/// HTTP/1.1 の応答ヘッダの強い ETag の値の前に `W/` を足す（圧縮した応答。B-1268）
#[cfg(feature = "wasm")]
fn weaken_h1_etags(head: &mut Vec<u8>) {
    let mut at = 0;
    while let Some(len) = head[at..].iter().position(|&b| b == b'\n') {
        let mut next = at + len + 1;
        let line = &head[at..at + len];
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            if line[..colon].eq_ignore_ascii_case(b"etag") {
                let value = at + next_non_ows(line, colon + 1);
                if !head[value..].starts_with(b"W/") {
                    head.splice(value..value, *b"W/");
                    next += 2;
                }
            }
        }
        at = next;
    }
}

/// `line` の `from` 以降で、最初の空白・タブでない位置
#[cfg(feature = "wasm")]
fn next_non_ows(line: &[u8], from: usize) -> usize {
    from + line[from..]
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count()
}

/// HTTP/1.1 の応答ヘッダ（空行まで）へ `Vary: Accept-Encoding` を足す
#[cfg(feature = "wasm")]
fn add_h1_vary(head: &mut Vec<u8>) {
    if !head.ends_with(b"\r\n\r\n") {
        return;
    }
    head.truncate(head.len() - 2);
    head.extend_from_slice(b"Vary: Accept-Encoding\r\n\r\n");
}

/// HTTP/1.1 の応答ヘッダへ `Content-Encoding` と `Vary: Accept-Encoding` を足す（F-285 の溜めた本文の圧縮）
#[cfg(feature = "wasm")]
pub(super) fn add_h1_content_encoding(head: &mut Vec<u8>, enc: AcceptedEncoding) {
    let name: &[u8] = match enc {
        AcceptedEncoding::Zstd => b"zstd",
        AcceptedEncoding::Brotli => b"br",
        AcceptedEncoding::Gzip => b"gzip",
        AcceptedEncoding::Deflate => b"deflate",
        AcceptedEncoding::Identity => return,
    };
    if !head.ends_with(b"\r\n\r\n") {
        return;
    }
    head.truncate(head.len() - 2);
    head.extend_from_slice(b"Content-Encoding: ");
    head.extend_from_slice(name);
    head.extend_from_slice(b"\r\nVary: Accept-Encoding\r\n\r\n");
}

/// 空行まで含む HTTP/1.1 の応答ヘッダに Wasm の `on_http_response_headers` をかける（モジュールが無ければそのまま）。
/// `BODY_PHASE` は `h1_wasm_response_head` と同じ（B-758）
#[cfg(feature = "wasm")]
async fn wasm_on_full_head<const BODY_PHASE: bool>(
    head: Vec<u8>,
    status: u16,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Result<Vec<u8>, super::sendfile::HeadLocal> {
    if wasm_modules.is_empty() || !head.ends_with(b"\r\n\r\n") {
        return Ok(head);
    }
    let mut lines = head;
    lines.truncate(lines.len() - 2);
    let mut out =
        super::sendfile::h1_wasm_response_head::<true, BODY_PHASE>(lines, status, wasm_modules)
            .await?;
    out.extend_from_slice(b"\r\n");
    // B-746: フィルタが `connection: close` を書いた応答（呼び出し元の要求のループが応答の後に閉じる）
    if wasm_modules.close_requested() {
        set_h1_close(&mut out);
    }
    Ok(out)
}

/// 上流の応答のヘッダ（ステータス行から空行まで）をクライアントへ返す形にし（`render_response_head`）、Wasm の
/// `on_http_response_headers`（B-268）と CORS（F-273）をかける。`buffering = "full"` の経路が使う（B-267）。
/// `BODY_PHASE` は、呼び出し側がこの後に Wasm の応答本文の段を必ず呼ぶか（B-758。`wasm` の無いビルドでは使わない）
pub(super) async fn finish_h1_upstream_head<const BODY_PHASE: bool>(
    raw: &[u8],
    status: u16,
    conn: ClientConn,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Result<Vec<u8>, super::sendfile::HeadLocal> {
    let head = render_response_head(raw, status, security);
    #[cfg(feature = "wasm")]
    let head = wasm_on_full_head::<BODY_PHASE>(head, status, wasm_modules).await?;
    let mut head = head;
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。CORS の無いルートは分岐だけ）
    crate::route_cors::apply_h1(&mut head, security);
    #[cfg(feature = "wasm")]
    let conn = closing_if_requested(conn, wasm_modules);
    // HTTP/1.1 の要求で続ける接続は、比較 1 つで抜ける
    if conn != ClientConn::default() {
        set_h1_connection(&mut head, conn);
    }
    Ok(head)
}

/// 応答の後にクライアントの接続を閉じるとき、HTTP/1.1 の応答ヘッダ（空行まで）の `Connection`・`Keep-Alive` の行を
/// `Connection: close` の 1 行に置き換える（その場で書き換え、確保しない。容量が足りなければ 1 回伸ばす）。
///
/// B-360: 上流の head をそのまま返すと、上流の `Connection: keep-alive`（または何も無い）がクライアントに届き、
/// クライアントは閉じられる接続で次の要求を送って失敗する（接続の集約で動かす接続・`Connection: close` の要求）。
/// RFC 9112 §9.6: 閉じる側は最後の応答に `close` を付ける。
pub(super) fn set_h1_close(head: &mut Vec<u8>) {
    rewrite_h1_connection(head, false, b"Connection: close\r\n\r\n");
}

/// 下流の接続の扱いを、HTTP/1.1 の応答ヘッダ（空行まで）に書く。HTTP/1.1 の要求で続ける接続は何もしない。
///
/// B-598: HTTP/1.0 の要求への応答には `Transfer-Encoding`（と `Trailer`）を付けない（RFC 9112 §6.1）。本文の区切りは
/// 呼び出し側が解く。
pub(super) fn set_h1_connection(head: &mut Vec<u8>, conn: ClientConn) {
    if conn.http10() {
        // RFC 9112 付録 C.2.2: HTTP/1.0 で続ける接続は、応答にも `keep-alive` を書く（上流の行には依らない）
        let end: &[u8] = if conn.close() {
            b"Connection: close\r\n\r\n"
        } else {
            b"Connection: keep-alive\r\n\r\n"
        };
        rewrite_h1_connection(head, true, end);
    } else if conn.close() {
        set_h1_close(head);
    }
}

/// `Connection`・`Keep-Alive`（`drop_coding` なら `Transfer-Encoding`・`Trailer` も）の行を除き、終わりの空行を `end` に
/// 置き換える
fn rewrite_h1_connection(head: &mut Vec<u8>, drop_coding: bool, end_lines: &[u8]) {
    if !head.ends_with(b"\r\n\r\n") {
        return;
    }
    // ステータス行の次から、終端の空行の手前までの行を見る
    let Some(first_nl) = head.iter().position(|&b| b == b'\n') else {
        return;
    };
    let mut pos = first_nl + 1;
    while pos + 2 < head.len() {
        let Some(rel) = head[pos..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let end = pos + rel + 1;
        let name = head[pos..end]
            .split(|&b| b == b':')
            .next()
            .unwrap_or(b"")
            .trim_ascii();
        if name.eq_ignore_ascii_case(b"connection")
            || name.eq_ignore_ascii_case(b"keep-alive")
            || (drop_coding
                && (name.eq_ignore_ascii_case(b"transfer-encoding")
                    || name.eq_ignore_ascii_case(b"trailer")))
        {
            head.drain(pos..end);
        } else {
            pos = end;
        }
    }
    head.truncate(head.len() - 2);
    head.extend_from_slice(end_lines);
}

/// B-598: HTTP/1.0 の応答の見出しには、Wasm のフィルタが閉じるよう求めた事も書く（HTTP/1.1 は段の中で書いてある）
#[cfg(feature = "wasm")]
fn closing_if_requested(
    conn: ClientConn,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> ClientConn {
    if conn.http10() {
        conn.or_close(wasm_modules.close_requested())
    } else {
        conn
    }
}

/// 上流の応答のヘッダ（ステータス行から空行まで）を、クライアントへ返す形にする（WASM のフィルタが無いとき）。
///
/// ステータス行は `HTTP/1.1 <code> <reason>` に直し、`remove_response_headers` を除き、`add_response_headers` と
/// Alt-Svc を足す。確保は返すバッファ 1 本だけ。解析できなければ受け取ったまま返す（従来どおり）。
pub(super) fn render_response_head(raw: &[u8], status: u16, security: &SecurityConfig) -> Vec<u8> {
    let mut out = Vec::new();
    render_response_head_into(raw, status, security, &mut out);
    out
}

/// [`render_response_head`] と同じだが、`out` の末尾へ書く（呼び出し側が使い回すバッファで確保を避ける）。
pub(super) fn render_response_head_into(
    raw: &[u8],
    status: u16,
    security: &SecurityConfig,
    out: &mut Vec<u8>,
) {
    let mut storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut storage);
    if response.parse(raw).is_err() {
        out.extend_from_slice(raw);
        return;
    }
    let added: usize = security
        .add_response_headers
        .iter()
        .map(|(k, v)| k.len() + v.len() + 4)
        .sum();
    let alt_svc = get_alt_svc_guard().filter(|_| {
        security.remove_response_headers.is_empty() || !security.removes_response_header(b"alt-svc")
    });
    out.reserve(
        raw.len() + added + alt_svc.as_ref().map(|g| g.value().len() + 11).unwrap_or(0) + 16,
    );
    out.extend_from_slice(b"HTTP/1.1 ");
    let mut code = itoa::Buffer::new();
    out.extend_from_slice(code.format(status).as_bytes());
    out.push(b' ');
    out.extend_from_slice(status_code_to_reason(status).as_bytes());
    out.extend_from_slice(b"\r\n");
    // `[server] server_header_enabled` なら自分の `Server` にする（B-271。`remove_response_headers` の `Server` は自分のものも消す）
    let own_server = crate::pool::append_own_server_line(out, security);
    for header in response.headers.iter() {
        if security
            .remove_response_headers
            .iter()
            .any(|h| header.name.as_bytes().eq_ignore_ascii_case(h.as_bytes()))
            || (own_server && header.name.eq_ignore_ascii_case("server"))
        {
            continue;
        }
        out.extend_from_slice(header.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(header.value);
        out.extend_from_slice(b"\r\n");
    }
    for (name, value) in &security.add_response_headers {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    // F-94: HTTP/3 広告（Alt-Svc）
    if let Some(g) = alt_svc {
        out.extend_from_slice(b"Alt-Svc: ");
        out.extend_from_slice(g.value());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

/// 圧縮してレスポンスを転送
/// 戻り値は [`Relay`]。本文を区切りどおりに読み切れなければ何も送らず `Unanswered(502)`（呼び出し側が 502 にする。
/// 途中までを圧縮して完結した応答に見せない。B-244）。クライアントへ書けなかったときは `Answered` で閉じる（書きかけの
/// 応答の後に 502 を続けて書かない。B-602）
#[cfg(feature = "compression")]
pub(super) async fn transfer_compressed_response<R: AsyncReader + AsyncReadRent + Unpin>(
    client_stream: &mut ServerTls,
    backend_stream: &mut R,
    original_headers: &[u8],
    initial_body: &[u8],
    body_kind: ResponseBody,
    encoding: AcceptedEncoding,
    compression: &CompressionConfig,
    backend_wants_keep_alive: bool,
    conn: ClientConn,
    security: &SecurityConfig,
    status_code: u16,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Relay {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut total = 0u64;

    // 1. まず全てのボディデータを収集（ストリーミングは将来の改善）。chunked は復号する
    // （以前は chunked の枠ごと圧縮していた）
    let Some((body_data, extra)) =
        collect_response_body(backend_stream, body_kind, initial_body).await
    else {
        warn!("Backend response body incomplete before compression");
        return Relay::Unanswered(502);
    };
    let backend_wants_keep_alive =
        backend_wants_keep_alive && !extra && !matches!(body_kind, ResponseBody::UntilClose);

    // 2. ボディを圧縮
    let compressed_body = match encoding {
        AcceptedEncoding::Zstd => match zstd_compress_reused(&body_data, compression.zstd_level) {
            Some(compressed) => compressed,
            None => {
                return transfer_uncompressed_fallback(
                    client_stream,
                    original_headers,
                    &body_data,
                    conn,
                    security,
                    status_code,
                    backend_wants_keep_alive,
                )
                .await;
            }
        },
        AcceptedEncoding::Gzip => {
            let level = Compression::new(compression.gzip_level);
            let mut encoder = GzEncoder::new(Vec::new(), level);
            if encoder.write_all(&body_data).is_err() {
                // 圧縮失敗: 非圧縮で送信
                return transfer_uncompressed_fallback(
                    client_stream,
                    original_headers,
                    &body_data,
                    conn,
                    security,
                    status_code,
                    backend_wants_keep_alive,
                )
                .await;
            }
            match encoder.finish() {
                Ok(data) => data,
                Err(_) => {
                    return transfer_uncompressed_fallback(
                        client_stream,
                        original_headers,
                        &body_data,
                        conn,
                        security,
                        status_code,
                        backend_wants_keep_alive,
                    )
                    .await;
                }
            }
        }
        AcceptedEncoding::Brotli => {
            let Some(compressed) = crate::static_response::brotli_compress_all(
                &body_data,
                compression.brotli_level as i32,
            ) else {
                return transfer_uncompressed_fallback(
                    client_stream,
                    original_headers,
                    &body_data,
                    conn,
                    security,
                    status_code,
                    backend_wants_keep_alive,
                )
                .await;
            };
            compressed
        }
        AcceptedEncoding::Deflate => {
            // B-1269: `deflate` の content coding は zlib の形（RFC 9110 §8.4.1.2）
            let level = Compression::new(compression.gzip_level);
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), level);
            if encoder.write_all(&body_data).is_err() {
                return transfer_uncompressed_fallback(
                    client_stream,
                    original_headers,
                    &body_data,
                    conn,
                    security,
                    status_code,
                    backend_wants_keep_alive,
                )
                .await;
            }
            match encoder.finish() {
                Ok(data) => data,
                Err(_) => {
                    return transfer_uncompressed_fallback(
                        client_stream,
                        original_headers,
                        &body_data,
                        conn,
                        security,
                        status_code,
                        backend_wants_keep_alive,
                    )
                    .await;
                }
            }
        }
        AcceptedEncoding::Identity => {
            // 圧縮なし（ここには来ないはず）
            body_data
        }
    };

    // 3. 新しいヘッダーを構築
    let new_headers = build_compressed_headers(
        original_headers,
        Some(encoding),
        compressed_body.len(),
        security,
    );
    // Wasm の `on_http_response_headers` は圧縮した後のヘッダに（B-268。区切りの行は元のまま残る）
    #[cfg(feature = "wasm")]
    let new_headers = match wasm_on_full_head::<false>(new_headers, status_code, wasm_modules).await
    {
        Ok(h) => h,
        // 応答ヘッダの段のローカルレスポンス（B-300。上流の本文は読み切っている）
        Err(resp) => {
            return match super::sendfile::write_h1_wasm_local(client_stream, &resp, false, conn)
                .await
            {
                // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                Some((_, n, asked)) => {
                    Relay::Answered(status_code, n, backend_wants_keep_alive, asked)
                }
                // 書けなかった（書きかけかもしれないので閉じる）
                None => Relay::Answered(status_code, 0, false, true),
            };
        }
    };
    let mut new_headers = new_headers;
    #[cfg(feature = "wasm")]
    let conn = closing_if_requested(conn, wasm_modules);
    set_h1_connection(&mut new_headers, conn);

    // 4. ヘッダー送信（所有権を移動、clone 不要）
    let new_headers_len = new_headers.len();
    let write_result = timeout(WRITE_TIMEOUT, client_stream.write_all(new_headers)).await;
    if !matches!(write_result, Ok((Ok(_), _))) {
        // クライアントへ書けない（書きかけかもしれない）: クライアント接続を閉じる
        return Relay::Answered(status_code, total, false, true);
    }
    total += new_headers_len as u64;

    // 5. 圧縮済みボディ送信（所有権を移動、clone 不要）
    let compressed_len = compressed_body.len();
    let write_result = timeout(WRITE_TIMEOUT, client_stream.write_all(compressed_body)).await;
    if !matches!(write_result, Ok((Ok(_), _))) {
        // クライアントへ書けない: クライアント接続を閉じる
        return Relay::Answered(status_code, total, false, true);
    }
    total += compressed_len as u64;

    Relay::Answered(status_code, total, backend_wants_keep_alive, false)
}

/// compression feature 無効時のスタブ（`should_compress` が常に `None` なので呼ばれない）
#[cfg(not(feature = "compression"))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn transfer_compressed_response<R: AsyncReader + AsyncReadRent + Unpin>(
    _client_stream: &mut ServerTls,
    _backend_stream: &mut R,
    _original_headers: &[u8],
    _initial_body: &[u8],
    _body_kind: ResponseBody,
    _encoding: AcceptedEncoding,
    _compression: &CompressionConfig,
    _backend_wants_keep_alive: bool,
    _conn: ClientConn,
    _security: &SecurityConfig,
    _status_code: u16,
    #[cfg(feature = "wasm")] _wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Relay {
    Relay::Unanswered(502)
}

/// 圧縮失敗時のフォールバック（非圧縮で送信）。クライアントへ書けなければ閉じる（`client_must_close`）。
/// 本文は集めた（chunked は復号した）ものなので、長さのヘッダを付け直す。
#[cfg(feature = "compression")]
pub(super) async fn transfer_uncompressed_fallback(
    client_stream: &mut ServerTls,
    original_headers: &[u8],
    body_data: &[u8],
    conn: ClientConn,
    security: &SecurityConfig,
    status_code: u16,
    backend_wants_keep_alive: bool,
) -> Relay {
    let mut head = build_compressed_headers(original_headers, None, body_data.len(), security);
    set_h1_connection(&mut head, conn);
    let total = (head.len() + body_data.len()) as u64;
    let write_result = timeout(
        WRITE_TIMEOUT,
        client_stream.write_all_vectored(head, body_data.to_vec()),
    )
    .await;
    if !matches!(write_result, Ok((Ok(()), _, _))) {
        return Relay::Answered(status_code, 0, false, true);
    }
    Relay::Answered(status_code, total, backend_wants_keep_alive, false)
}

/// 圧縮用にヘッダーを書き換え
// compression feature 有効時のみ呼び出される
#[cfg(feature = "compression")]
pub(super) fn build_compressed_headers(
    original_headers: &[u8],
    encoding: Option<AcceptedEncoding>,
    compressed_length: usize,
    security: &SecurityConfig,
) -> Vec<u8> {
    let mut headers_storage = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers_storage);

    if response.parse(original_headers).is_err() {
        return original_headers.to_vec();
    }

    let status_code = response.code.unwrap_or(200);
    let reason = status_code_to_reason(status_code);

    let mut new_headers = Vec::with_capacity(original_headers.len() + 64);

    // ステータス行
    new_headers.extend_from_slice(b"HTTP/1.1 ");
    let mut code_buf = itoa::Buffer::new();
    new_headers.extend_from_slice(code_buf.format(status_code).as_bytes());
    new_headers.extend_from_slice(b" ");
    new_headers.extend_from_slice(reason.as_bytes());
    new_headers.extend_from_slice(b"\r\n");
    // `[server] server_header_enabled` なら自分の `Server` にする（B-271。`remove_response_headers` の `Server` は自分のものも消す）
    let own_server = crate::pool::append_own_server_line(&mut new_headers, security);

    // 元のヘッダーをコピー（Content-Length, Content-Encoding, Transfer-Encoding を除く）
    // 削除対象のヘッダーも除外
    // アロケーションなしで大文字小文字無視ヘッダー比較
    for header in response.headers.iter() {
        let n = header.name.as_bytes();
        if n.eq_ignore_ascii_case(b"content-length")
            || n.eq_ignore_ascii_case(b"content-encoding")
            || n.eq_ignore_ascii_case(b"transfer-encoding")
            || (own_server && n.eq_ignore_ascii_case(b"server"))
            || security
                .remove_response_headers
                .iter()
                .any(|h| n.eq_ignore_ascii_case(h.as_bytes()))
        {
            continue;
        }
        new_headers.extend_from_slice(header.name.as_bytes());
        new_headers.extend_from_slice(b": ");
        // B-1268: 圧縮した表現の ETag は弱くする（`api::compress` と同じ形。圧縮に失敗して素のまま送る時は変えない）
        if encoding.is_some() && n.eq_ignore_ascii_case(b"etag") && !header.value.starts_with(b"W/")
        {
            new_headers.extend_from_slice(b"W/");
        }
        new_headers.extend_from_slice(header.value);
        new_headers.extend_from_slice(b"\r\n");
    }

    // Content-Encoding を追加（`None` は圧縮に失敗して素のまま送る本文。長さだけ付け直す）
    if let Some(encoding) = encoding {
        new_headers.extend_from_slice(b"Content-Encoding: ");
        new_headers.extend_from_slice(encoding.as_header_value());
        new_headers.extend_from_slice(b"\r\n");
    }

    // Content-Length を追加（圧縮後のサイズ）
    new_headers.extend_from_slice(b"Content-Length: ");
    let mut len_buf = itoa::Buffer::new();
    new_headers.extend_from_slice(len_buf.format(compressed_length).as_bytes());
    new_headers.extend_from_slice(b"\r\n");

    // Vary ヘッダーを追加（キャッシュ制御）
    if encoding.is_some() {
        new_headers.extend_from_slice(b"Vary: Accept-Encoding\r\n");
    }

    // 追加するヘッダーを追加
    for (header_name, header_value) in &security.add_response_headers {
        new_headers.extend_from_slice(header_name.as_bytes());
        new_headers.extend_from_slice(b": ");
        new_headers.extend_from_slice(header_value.as_bytes());
        new_headers.extend_from_slice(b"\r\n");
    }
    // F-94: HTTP/3 広告（Alt-Svc）
    crate::pool::append_own_alt_svc_line(&mut new_headers, security);

    // ヘッダー終端
    new_headers.extend_from_slice(b"\r\n");
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273）
    crate::route_cors::apply_h1(&mut new_headers, security);

    new_headers
}

#[cfg(test)]
mod response_head_tests {
    use super::*;

    /// ヘッダの削除・追加とステータス行の書き直し（v0.8.0 の 1 本のバッファへの書き出し）
    #[test]
    fn render_response_head_applies_policy() {
        let sec = SecurityConfig {
            remove_response_headers: vec!["X-Powered-By".to_string()],
            add_response_headers: [("X-Frame-Options".to_string(), "DENY".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let raw =
            b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\nx-powered-by: php\r\nX-Bin: \xff\xfe\r\n\r\n";
        let out = render_response_head(raw, 200, &sec);
        let want: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nX-Bin: \xff\xfe\r\nX-Frame-Options: DENY\r\n\r\n";
        if get_alt_svc_guard().is_none() {
            assert_eq!(out, want);
        }
        // 解析できないものはそのまま
        assert_eq!(
            render_response_head(b"garbage", 200, &sec),
            b"garbage".to_vec()
        );
    }

    /// B-1268: 圧縮した応答の見出しの ETag は弱くする（値の前の空白を問わない）。素のまま送る時は変えない
    #[cfg(feature = "compression")]
    #[test]
    fn b1268_compressed_head_weakens_strong_etags_only() {
        let sec = SecurityConfig::default();
        let raw = b"HTTP/1.1 200 OK\r\nETag:  \"abc\"\r\nX-Tag: \"abc\"\r\n\r\n";
        let text =
            |encoding| String::from_utf8(build_compressed_headers(raw, encoding, 3, &sec)).unwrap();
        let compressed = text(Some(AcceptedEncoding::Gzip));
        assert!(compressed.contains("ETag: W/\"abc\"\r\n"), "{compressed}");
        assert!(compressed.contains("X-Tag: \"abc\"\r\n"), "{compressed}");
        let identity = text(None);
        assert!(identity.contains("ETag: \"abc\"\r\n"), "{identity}");
        #[cfg(feature = "wasm")]
        {
            let mut head = b"HTTP/1.1 200 OK\r\netag:  \"a\"\r\nETag: W/\"b\"\r\n\r\n".to_vec();
            weaken_h1_etags(&mut head);
            assert_eq!(
                head,
                b"HTTP/1.1 200 OK\r\netag:  W/\"a\"\r\nETag: W/\"b\"\r\n\r\n"
            );
        }
    }

    /// B-1235: 溜めた本文の圧縮（Wasm の段の後）で圧縮器が失敗したら、`Content-Encoding` を付けずに元の本文を送る（`Vary` は付ける）
    #[cfg(all(feature = "wasm", feature = "compression"))]
    #[test]
    fn b1235_a_buffered_response_is_sent_as_it_is_when_the_compressor_fails() {
        use crate::static_response::compress_hooks;
        let body = Bytes::from(b"body{color:red}".repeat(300));
        let compression = CompressionConfig {
            enabled: true,
            ..Default::default()
        };
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Encoding: identity\r\n\r\n";
        let _failing = compress_hooks::Failing::start();
        let before = compress_hooks::calls();
        let (head, sent) = futures::executor::block_on(wasm_filter_h1_body(
            head.to_vec(),
            body.clone(),
            &compression,
            crate::config::ClientAccept::parse(b"gzip"),
            &crate::wasm_plugin_config::WasmModules::default(),
        ))
        .expect("no module");
        assert_eq!(compress_hooks::calls() - before, 1);
        assert!(sent == body);
        let head = String::from_utf8(head).unwrap();
        assert!(!head.contains("gzip"), "{head}");
        assert!(head.contains("Vary: Accept-Encoding\r\n"), "{head}");
        assert!(
            head.contains(&format!("Content-Length: {}\r\n", body.len())),
            "{head}"
        );
    }

    /// B-360: 閉じる応答は上流の `Connection`・`Keep-Alive` を `Connection: close` 1 行に置き換える
    #[test]
    fn set_h1_close_replaces_connection_headers() {
        let mut head = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 3\r\n\
keep-alive: timeout=5\r\nCONNECTION: Keep-Alive, foo\r\nX-Connection-Id: 7\r\n\r\n"
            .to_vec();
        set_h1_close(&mut head);
        assert_eq!(
            head,
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nX-Connection-Id: 7\r\nConnection: close\r\n\r\n"
                .to_vec()
        );
        // 何も無ければ足すだけ。2 回かけても 1 行
        let mut head = b"HTTP/1.1 204 No Content\r\n\r\n".to_vec();
        set_h1_close(&mut head);
        set_h1_close(&mut head);
        assert_eq!(
            head,
            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
        );
        // 空行で終わらないものは触らない
        let mut head = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n".to_vec();
        set_h1_close(&mut head);
        assert_eq!(
            head,
            b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n".to_vec()
        );
    }

    /// B-758: 長さの付け直しは元の区切りの行だけを除き、ステータス行・ほかの行・空行は残す
    #[cfg(feature = "wasm")]
    #[test]
    fn b758_set_h1_content_length_replaces_the_framing_lines() {
        let mut head =
            b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\nX-A: 1\r\nTransfer-Encoding: chunked\r\n\
            Content-Encoding: identity\r\n\r\n"
                .to_vec();
        remove_h1_lines(&mut head, &[b"content-encoding"]);
        set_h1_content_length(&mut head, 5);
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "HTTP/1.1 200 OK\r\nX-A: 1\r\nContent-Length: 5\r\n\r\n"
        );
    }

    /// B-758: `Content-Encoding` は全部の行を見る。`identity` でない行が 1 つでもあれば圧縮せず行をそのまま残し、圧縮する
    /// ときは `identity`・空の行を除いて 1 行にする
    #[cfg(all(feature = "wasm", feature = "compression"))]
    #[test]
    fn b758_wasm_filter_h1_body_reads_every_content_encoding_line() {
        let compression = CompressionConfig {
            enabled: true,
            min_size: 1,
            ..Default::default()
        };
        let cases: [(&str, &[&str]); 6] = [
            (
                "Content-Encoding: identity\r\nContent-Encoding: br\r\n",
                &["identity", "br"],
            ),
            (
                "Content-Encoding: br\r\nContent-Encoding: identity\r\n",
                &["br", "identity"],
            ),
            ("Content-Encoding: identity\r\n", &["gzip"]),
            (
                "Content-Encoding: identity\r\nContent-Encoding: identity\r\n",
                &["gzip"],
            ),
            (
                "Content-Encoding: \r\nContent-Encoding: IDENTITY\r\n",
                &["gzip"],
            ),
            ("", &["gzip"]),
        ];
        for (lines, want) in cases {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n{lines}\r\n");
            // モジュールが無ければ Wasm の段は本文をそのまま返すので、io_uring の無い環境でも回せる実行器で足りる
            let out = futures::executor::block_on(wasm_filter_h1_body(
                head.into_bytes(),
                Bytes::from_static(b"plain body"),
                &compression,
                crate::config::ClientAccept::parse(b"gzip"),
                &crate::wasm_plugin_config::WasmModules::default(),
            ));
            let (head, body) = out.ok().unwrap();
            let head = String::from_utf8(head).unwrap();
            let got: Vec<&str> = head
                .split("\r\n")
                .filter_map(|l| l.strip_prefix("Content-Encoding:"))
                .map(str::trim)
                .collect();
            assert_eq!(got, want, "{lines:?}");
            assert_eq!(
                body.as_ref() == b"plain body",
                want != ["gzip"],
                "{lines:?}"
            );
        }
    }

    /// B-598: HTTP/1.0 の応答ヘッダは `Transfer-Encoding`・`Trailer`・上流の `Connection` を持たず、閉じるか続けるかを書く。
    /// HTTP/1.1 で続ける接続の応答ヘッダは変えない
    #[test]
    fn b598_http10_head_drops_chunk_framing_and_states_the_connection() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X-T\r\n\
                    Keep-Alive: timeout=5\r\nConnection: keep-alive\r\nX: y\r\n\r\n";
        for (close, want) in [(false, "keep-alive"), (true, "close")] {
            let mut head = raw.to_vec();
            set_h1_connection(&mut head, ClientConn::new(close, true));
            assert_eq!(
                String::from_utf8(head).unwrap(),
                format!("HTTP/1.1 200 OK\r\nX: y\r\nConnection: {want}\r\n\r\n")
            );
        }
        let mut head = raw.to_vec();
        set_h1_connection(&mut head, ClientConn::new(false, false));
        assert_eq!(head, raw);
    }

    /// B-360: `buffering = "full"` 等の経路の応答ヘッダも閉じるときだけ `Connection: close` になる
    #[test]
    fn finish_h1_upstream_head_marks_close() {
        let sec = SecurityConfig::default();
        let raw = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 1\r\n\r\n";
        let run = |close| {
            let close = ClientConn::new(close, false);
            // Wasm のモジュールが無ければ await しないので、io_uring の無い環境でも回せる実行器で足りる
            futures::executor::block_on(async {
                finish_h1_upstream_head::<false>(
                    raw,
                    200,
                    close,
                    &sec,
                    #[cfg(feature = "wasm")]
                    &crate::wasm_plugin_config::WasmModules::default(),
                )
                .await
            })
        };
        let open = run(false).ok().unwrap();
        assert!(open.windows(22).any(|w| w == b"Connection: keep-alive"));
        let closed = run(true).ok().unwrap();
        assert!(closed.ends_with(b"Connection: close\r\n\r\n"));
        assert!(!closed
            .windows(10)
            .any(|w| w.eq_ignore_ascii_case(b"keep-alive")));
    }
}
