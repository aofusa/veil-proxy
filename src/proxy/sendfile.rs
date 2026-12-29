//! 静的ファイルの配信（sendfile）
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// SendFile処理
// ====================
//
// kTLS + sendfile によるゼロコピー送信をサポートします。
//
// ## 通常の送信フロー（kTLS無効時）
//
// ファイル → ユーザー空間バッファ → TLS暗号化 → ネットワーク
// （2回のコピーが発生）
//
// ## ゼロコピー送信フロー（kTLS有効時）
//
// ファイル → カーネル空間でTLS暗号化 → NIC
// （ユーザー空間へのコピーなし）
//
// ### パフォーマンス効果
//
// - コンテキストスイッチの削減
// - メモリアクセスの削減（L3キャッシュミスの減少）
// - CPU使用率の低下（特に大きなファイル送信時）
//
// ### セキュリティ
//
// - ファイルの内容は変更されず、そのまま送信される
// - TLS暗号化はカーネル内で行われるため安全
// ====================

#[cfg_attr(not(feature = "wasm"), allow(unused_variables))]
pub(super) async fn handle_sendfile(
    mut tls_stream: ServerTls,
    // ルートのハンドル（B-621。要求はこのハンドルの下だけを開く。パスでルートを選ばない）
    root: &cache::RootBinding,
    is_dir: bool,
    index_filename: Option<&str>,
    req_path: &[u8],
    prefix: &[u8],
    client_conn: ClientConn,
    security: &SecurityConfig,
    // HEAD・Range・条件付き要求・Accept-Encoding（B-266・F-286・F-287）
    sreq: &crate::static_response::StaticRequest<'_>,
    // ルートの `[route.compression]`（B-269: HTTP/2・HTTP/3 と同じく静的配信も圧縮する）
    compression: &CompressionConfig,
    open_file_cache_config: Option<&cache::OpenFileCacheConfig>, // OpenFileCache設定（ルーティングごと）
    wasm_modules: crate::wasm_plugin_config::WasmModules,
    static_file_cache_config: Option<&cache::StaticContentCacheRouteConfig>, // F-150: HTTP/1.1 ユーザー空間 TLS 経路向け静的コンテンツキャッシュ設定
    precompressed: crate::config::Precompressed, // F-294: 事前圧縮した兄弟ファイル
) -> Option<(ServerTls, u16, u64, bool)> {
    let client_wants_close = client_conn.close();
    // --- パス解決ロジック（Nginx風） ---
    //
    // 1. ファイル指定（is_dir=false）: 完全一致のみ
    //    例: prefix="/robots.txt", path="./www/robots.txt"
    //    - リクエスト "/robots.txt" → OK（ファイルを返す）
    //    - リクエスト "/robots.txt/extra" → 404（ファイルの下には入れない）
    //
    // 2. ディレクトリ指定（is_dir=true）: プレフィックス除去後のパスをルートのハンドルの下で開く
    //    例: prefix="/static/", path="./www/assets/"
    //    - リクエスト "/static/css/style.css" → ハンドルの下の "css/style.css"
    //    - リクエスト "/static/" → ハンドルの下の "{index_filename}" (デフォルト: index.html)
    //
    // B-621: 開くのは常にルートのハンドルの下（`cache::root`）。パスを組み立てて開き直さない・パスでルートを選ばない

    // Cow<str>を使用してパス処理のアロケーションを最小化
    let path_str_raw = std::str::from_utf8(req_path).unwrap_or("/");
    // クエリ文字列を除去してファイルパス解決に使用するパスのみを取り出す
    let path_str = if let Some(qpos) = path_str_raw.find('?') {
        &path_str_raw[..qpos]
    } else {
        path_str_raw
    };
    let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

    // プレフィックスを除去して「残りパス」を取得（借用のみ、アロケーションなし）
    let remainder: &str = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
        &path_str[prefix_str.len()..]
    } else {
        path_str
    };

    // B-419: 空のセグメント（`//`）のあるパスは配信しない（ルートの選択は `//` を潰さないので、潰して解決すると狭い
    // ルートの制限を外れた要求に同じファイルを返す）
    if crate::http_utils::path_has_empty_segment(path_str) {
        let err_buf = ERR_MSG_NOT_FOUND.to_vec();
        let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
        return Some((tls_stream, 404, 0, true));
    }

    // パストラバーサル防止（簡易チェック）。B-396: Windows のドライブ等でルートを置き換えるサブパスも断る
    if remainder.contains("..")
        || !crate::http_utils::is_plain_relative_subpath(remainder.trim_start_matches('/'))
    {
        let err_buf = ERR_MSG_FORBIDDEN.to_vec();
        let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
        return Some((tls_stream, 403, 0, true));
    }

    // ルートのハンドル（ワーカーの表から借りる。表を作った後に差し替わっていれば最新。まだ開いていなければ offload で開く。
    // 開けないルートは 404）
    let root = match root.current() {
        Some(r) => r,
        None => match root.open_closed().await {
            Some(r) => r,
            None => {
                let err_buf = ERR_MSG_NOT_FOUND.to_vec();
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                return Some((tls_stream, 404, 0, true));
            }
        },
    };
    let rel: &str = if is_dir {
        // ケースA: ディレクトリへのルーティング（Alias動作）
        // req: /static/css/style.css → remainder: css/style.css
        remainder.trim_start_matches('/')
    } else {
        // ケースB: ファイルへの直接ルーティング（完全一致）
        // req: /robots.txt → remainder: "" (OK)
        // req: /robots.txt/extra → remainder: "/extra" (NG → 404)
        let clean_remainder = remainder.trim_matches('/');
        match root.file_name() {
            Some(name) if clean_remainder.is_empty() => name,
            _ => {
                // ファイル指定なのにさらにパスが続いている場合は404
                let err_buf = ERR_MSG_NOT_FOUND.to_vec();
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                return Some((tls_stream, 404, 0, true));
            }
        }
    };

    // B-584: ルートの監視の世代はファイルを開く前に読み、圧縮結果のキャッシュへ入れる結果に付ける（本体を読んだ後に
    // 差し替わったら使わせない）。事前圧縮の兄弟を使うかの確かめにも使う（監視しないルートは何も読まない）
    let read = cache::ReadStamp::of_route_config(open_file_cache_config, static_file_cache_config);

    // OpenFileCacheを使用してファイル情報を取得（キャッシュ優先。ルートのハンドルの下で開く）。F-361: キャッシュの鍵の
    // ハッシュは要求ごとに 1 回求め、同じ要求のキャッシュ（open_file_cache・本体・圧縮結果・事前圧縮の兄弟）で使い回す
    let at = cache::At::new(&root, rel).hashed();
    let file_info = match cache::get_file_info_with_config(at, open_file_cache_config).await {
        Some(info) => info,
        None => {
            let err_buf = ERR_MSG_NOT_FOUND.to_vec();
            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
            return Some((tls_stream, 404, 0, true));
        }
    };

    // ディレクトリの場合はインデックスファイルを試す（同じハンドルの下の `<rel>/<index>`）。
    // open_file_cache が開いた fd を共有するので open/close を省く（nginx の open_file_cache と同じ）。F-361: エントリは
    // 要求が持つ参照（ワーカーの索引の参照なら複製はこのスレッドの参照カウントだけ）から借りる
    let idx_rel: String;
    let (base_at, base_info) = if !file_info.is_file {
        let filename = index_filename.unwrap_or("index.html");
        let index_rel: &str = if rel.is_empty() {
            filename
        } else {
            idx_rel = format!("{}/{}", rel.trim_end_matches('/'), filename);
            &idx_rel
        };

        // インデックスファイルの情報をキャッシュから取得。B-621 の 3 回目（R3-C）: 1 つのファイルのルートは通常の
        // ファイルだけを配る（名前がディレクトリ・ディレクトリへのリンク・FIFO 等なら索引へ回らず 404）。応答の待ちは
        // 下の 403 と同じ所で書く（ファイルの経路のフューチャに待ちの段を足さない）
        let idx = if is_dir {
            let idx_at = cache::At::new(&root, index_rel).hashed();
            cache::get_file_info_with_config(idx_at, open_file_cache_config)
                .await
                .map(|info| (idx_at, info))
        } else {
            None
        };
        match idx {
            Some((idx_at, idx_info)) if idx_info.is_file => (idx_at, idx_info),
            _ => {
                // インデックスファイルが存在しない場合は403 Forbidden（1 つのファイルのルートは 404）
                let (err, status) = if is_dir {
                    (ERR_MSG_FORBIDDEN, 403)
                } else {
                    (ERR_MSG_NOT_FOUND, 404)
                };
                let err_buf = err.to_vec();
                let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                return Some((tls_stream, status, 0, true));
            }
        }
    } else {
        (at, file_info)
    };

    // F-294: 事前圧縮した兄弟（`app.js.br` 等）があればそれを返す（圧縮はしない。表現が変わるので Vary は常に付ける）。
    // 兄弟は同じルートのハンドルの下で開く
    let mut compression = compression;
    let force_vary = !precompressed.is_empty();
    let sibling = if force_vary {
        cache::precompressed::select(
            base_at,
            base_info.file_size,
            &base_info.validators,
            base_info.version().id,
            read,
            &base_info.mime_type,
            sreq.accept_encoding,
            precompressed,
            compression,
            open_file_cache_config,
        )
        .await
    } else {
        None
    };
    if sibling.is_some() {
        compression = crate::static_response::no_compression();
    }
    // 送るファイル（兄弟か元のファイル）。`Content-Type` は元のファイルの型。`version` はどのファイルの版か（B-349。
    // B-546: 大きさ・更新時刻に加えてどのファイルか）
    let mime_type: &str = &base_info.mime_type;
    let (served, validators, final_at): (
        &cache::CachedFileInfo,
        &crate::static_response::Validators,
        cache::At<'_>,
    ) = match &sibling {
        Some(sib) => (&sib.info, sib.validators(), sib.at(base_at)),
        None => (&base_info, &base_info.validators, base_at),
    };
    let file_size = served.file_size;
    let version = served.version();

    // 開いている fd を使う（open_file_cache が開いた fd を借りるだけで syscall 無し。通常のファイルの情報は常に fd を
    // 持つ。持たなければ名前で開き直さずに 404）
    let file = match served.io_file() {
        Some(f) => f,
        None => {
            cache::invalidate_file_cache(final_at);
            let err_buf = ERR_MSG_NOT_FOUND.to_vec();
            let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
            return Some((tls_stream, 404, 0, true));
        }
    };

    // 返す応答を決める（HTTP/2・HTTP/3 と同じ関数。B-266・B-269・F-286・F-287）
    let mut plan =
        crate::static_response::plan(sreq, file_size, mime_type, Some(validators), compression);
    let response_status = plan.status();
    let vary = force_vary
        || crate::static_response::compression_applies(compression, mime_type, file_size);

    // 圧縮して返すときは本体を読んで圧縮する（静的コンテンツキャッシュ・圧縮結果のキャッシュが有効なら再利用）
    let compressed: Option<bytes::Bytes> = match plan {
        // HEAD は本文を送らないので、長さのためだけにファイルを読んで圧縮しない（Content-Length を付けない。B-304）
        crate::static_response::Plan::Full {
            encoding: Some(enc),
        } if !sreq.head => {
            let content_cfg =
                cache::effective_static_content_cache_config(static_file_cache_config);
            let of = cache::compressed::Wanted {
                at: final_at,
                encoding: enc,
                level: cache::compressed::compression_level(enc, compression),
                ident: cache::compressed::file_ident(file_size, validators.mtime_secs, version.id),
                read,
                cfg: &content_cfg,
            };
            match compress_file(&file, version, &of, compression).await {
                Ok(Some(body)) => Some(body),
                // 圧縮した結果を持つ場所か、圧縮のために同時に読んでよい量が尽きている: 圧縮せずに送る（`Vary` は付けたまま。
                // B-903・B-1198）
                Ok(None) => {
                    plan = crate::static_response::Plan::Full { encoding: None };
                    None
                }
                Err(()) => {
                    let err_buf = ERR_MSG_NOT_FOUND.to_vec();
                    let _ = timeout(WRITE_TIMEOUT, tls_stream.write_all(err_buf)).await;
                    return Some((tls_stream, 404, 0, true));
                }
            }
        }
        _ => None,
    };

    // 本文の範囲（送る位置と長さ。304・416 は本文なし）
    let (transfer_offset, transfer_length) = match plan {
        crate::static_response::Plan::Partial { start, end } => (start as i64, end - start + 1),
        crate::static_response::Plan::Full { .. } => (
            0i64,
            compressed.as_ref().map_or(file_size, |c| c.len() as u64),
        ),
        _ => (0i64, 0u64),
    };

    let head_of_compressed = sreq.head
        && matches!(
            plan,
            crate::static_response::Plan::Full { encoding: Some(_) }
        );
    let header_buf = build_h1_static_head(
        &plan,
        file_size,
        (!head_of_compressed).then_some(transfer_length),
        mime_type,
        Some(validators),
        vary,
        security,
    );

    // WASMレスポンスヘッダーフィルタを適用（後段で Connection ヘッダーを追記するため mut）
    // B-746: フィルタが `connection: close` を書いたら、応答の後に閉じる
    #[cfg(feature = "wasm")]
    let (mut header_buf, client_wants_close) = if wasm_modules.is_empty() {
        (header_buf, client_wants_close)
    } else {
        match h1_wasm_response_head::<false, false>(header_buf, response_status, &wasm_modules)
            .await
        {
            Ok(h) => (h, client_wants_close || wasm_modules.close_requested()),
            Err(resp) => {
                return write_h1_wasm_local(&mut tls_stream, &resp, sreq.head, client_conn)
                    .await
                    // B-736: モジュールが閉じるよう求めた応答は、応答の後に閉じる
                    .map(|(st, n, asked)| (tls_stream, st, n, client_wants_close || asked));
            }
        }
    };
    #[cfg(not(feature = "wasm"))]
    let mut header_buf = header_buf;

    // Connection ヘッダーを追加
    if client_wants_close {
        header_buf.extend_from_slice(b"Connection: close\r\n\r\n");
    } else {
        header_buf.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    }

    // HEAD・304・416 はヘッダだけ（B-266）
    if sreq.head || transfer_length == 0 {
        return match timeout(WRITE_TIMEOUT, tls_stream.write_all(header_buf)).await {
            Ok((Ok(_), _)) => Some((tls_stream, response_status, 0, client_wants_close)),
            _ => None,
        };
    }

    // 圧縮した本体はヘッダと一緒に 1 回で送る
    if let Some(body) = compressed {
        let len = body.len() as u64;
        return match timeout(
            WRITE_TIMEOUT,
            tls_stream.write_all_vectored(header_buf, body),
        )
        .await
        {
            Ok((Ok(_), _, _)) => Some((tls_stream, response_status, len, client_wants_close)),
            _ => None,
        };
    }

    // F-155: FreeBSD の平文（TLS 終端なし）接続に限り、レスポンスヘッダーと
    // ファイル本体を sf_hdtr 付き sendfile(2) 1 回で送る（write(2) + sendfile(2) の
    // 2 syscall を 1 syscall に統合する）。is_plain() は
    // handle_sendfile_userspace 側の既存 FreeBSD 分岐と同一条件（kTLS 有効時は
    // ServerTls::mode が KtlsTxOnly/KtlsFull になり is_plain() は false を返すため
    // 別途 kTLS 判定を足す必要はない。ktls_rustls.rs / simple_tls.rs の
    // is_plain() 実装を確認済み）。rustls ユーザー空間 TLS では絶対に通らない。
    #[cfg(target_os = "freebsd")]
    {
        if tls_stream.is_plain() && transfer_length > 0 {
            use crate::runtime::sendfile::sendfile_all_with_header;
            let out_fd = tls_stream.as_raw_fd();
            let in_fd = file.as_raw_fd();

            // F-155 Phase 6: sendfile(2) 呼び出しの間、TCP_NOPUSH でカーネルに
            // セグメントの早期送出を抑制させ、MSS 一杯までまとめて送出させる。
            // ガードが drop されると TCP_NOPUSH が解除され、残っているデータが
            // 即座にフラッシュされる（NoPushGuard の doc 参照）。取得（setsockopt）
            // 自体に失敗しても致命的ではないため None のまま続行する。
            //
            // ただしヘッダー + 本文が小さい応答（1 回の sendfile でまとめて送り切れる
            // サイズ）では早期送出の抑制に意味が無く、setsockopt 2 回（ON/OFF）が丸ごと
            // 無駄になる（FreeBSD の DTrace 実測で 2 syscall/req、プロファイル上位）。
            // v0.8.0 で 16KB → 128KB: ヘッダ + 本文を sf_hdtr 付きの sendfile(2) 1 回で出すので、1 回で送り切れる
            // 大きさ（54KB 等）では早期送出の抑制が要らない（FreeBSD aarch64 の h1_file_plain 54KB で +1〜1.5%）。
            const NOPUSH_MIN_BYTES: u64 = 128 * 1024;
            let nopush = if transfer_length + header_buf.len() as u64 > NOPUSH_MIN_BYTES {
                tls_stream.get_ref().nopush_guard()
            } else {
                None
            };

            let result = sendfile_all_with_header(
                out_fd,
                in_fd,
                transfer_offset,
                transfer_length as usize,
                &header_buf,
            )
            .await;

            // ガードを明示的に drop して TCP_NOPUSH を解除し、最後のセグメントを
            // 即座にフラッシュさせる（送信完了後に解除する必要があるため await の
            // 後でこのタイミングまで保持する）。
            drop(nopush);

            return match result {
                Ok(()) => Some((
                    tls_stream,
                    response_status,
                    transfer_length,
                    client_wants_close,
                )),
                Err(e) => {
                    error!("sendfile(2) with sf_hdtr error (FreeBSD plain): {}", e);
                    // ヘッダーが実際にどこまで送れたか（部分送信）は sf_hdtr 経路
                    // からは呼び出し側に分からないため、既存の FreeBSD sendfile
                    // エラー処理と同様に送信バイト数は 0 として報告し、接続は
                    // クローズ扱いにする。
                    Some((tls_stream, response_status, 0, true))
                }
            };
        }
    }

    // kTLS（Linux）は平文と同じ sendfile(2) の経路（F-292）。カーネルが暗号化する。ヘッダは MSG_MORE を付けずに送る
    // （本文の最後の送信まで 16KB 未満のレコードが保留されるのを避ける。B-25）。sendfile(2) に対応しないファイルは
    // 本文だけ下の読み書きで送る（kTLS のソケットへの平文の書き込みも暗号化される）
    #[cfg(all(veil_ktls, target_os = "linux"))]
    let mut header_buf = Some(header_buf);
    #[cfg(all(veil_ktls, target_os = "linux"))]
    if tls_stream.is_ktls_send_enabled() {
        match sendfile_body(
            &tls_stream,
            header_buf.take(),
            false,
            &file,
            transfer_offset,
            transfer_length,
        )
        .await
        {
            BodySend::Sent(n) => {
                // 長さに届かなければ Content-Length と食い違うので接続を閉じる
                let close = client_wants_close || n < transfer_length;
                return Some((tls_stream, response_status, n, close));
            }
            BodySend::HeaderFailed => return None,
            BodySend::Unsupported => {}
        }
    }
    #[cfg(all(veil_ktls, target_os = "linux"))]
    let header_buf = header_buf.unwrap_or_default();

    // kTLS（FreeBSD）は sendfile によるゼロコピー送信を使用（ヘッダーを先に送る）
    #[cfg(all(veil_ktls, not(target_os = "linux")))]
    {
        if tls_stream.is_ktls_send_enabled() {
            let write_result = timeout(WRITE_TIMEOUT, tls_stream.write_all(header_buf)).await;
            if !matches!(write_result, Ok((Ok(_), _))) {
                return None;
            }
            return handle_sendfile_zerocopy(
                tls_stream,
                &file,
                transfer_offset,
                transfer_length,
                client_wants_close,
                response_status,
            )
            .await;
        }
    }

    // kTLS が無効な場合は従来の read/write を使用（F-150: 静的コンテンツキャッシュ対象）。
    // ヘッダーは本文と一緒に送る（静的コンテンツキャッシュ命中時は 1 回の書き込み）。
    handle_sendfile_userspace(
        tls_stream,
        header_buf,
        &file,
        final_at,
        file_size,
        version,
        static_file_cache_config,
        transfer_offset,
        transfer_length,
        client_wants_close,
        response_status,
    )
    .await
}

/// kTLS + sendfile によるゼロコピーファイル送信
///
/// kTLS が有効な場合に使用されます。
/// ファイルの内容をカーネル空間で直接 TLS 暗号化して送信します。
#[cfg(all(veil_ktls, not(target_os = "linux")))]
pub(super) async fn handle_sendfile_zerocopy(
    tls_stream: ServerTls,
    file: &crate::runtime::io::File,
    transfer_offset: i64,
    transfer_length: u64,
    client_wants_close: bool,
    response_status: u16,
) -> Option<(ServerTls, u16, u64, bool)> {
    use std::os::unix::io::AsRawFd;

    let file_fd = file.as_raw_fd();
    let mut offset: i64 = transfer_offset;
    let target_end = transfer_offset + transfer_length as i64;
    let mut total_sent = 0u64;

    // sendfile を使用してファイルをゼロコピー送信
    // 設定に基づいてチャンクサイズを決定
    let chunk_size_config = {
        let config = CURRENT_CONFIG.load();
        match config.performance.chunk_size_mode {
            ChunkSizeMode::Dynamic => calculate_optimal_chunk_size(transfer_length),
            ChunkSizeMode::Manual => config.performance.manual_chunk_size,
        }
    };

    while offset < target_end {
        let remaining = (target_end - offset) as u64;
        let chunk_size = (remaining as usize).min(chunk_size_config);

        // sendfile 実行
        match tls_stream.sendfile(file_fd, &mut offset, chunk_size) {
            Ok(0) => {
                // EOF
                break;
            }
            Ok(n) => {
                total_sent += n as u64;
            }
            Err(e) => {
                // EAGAIN/EWOULDBLOCK の場合は再試行（非同期ソケットの場合）
                if e.kind() == io::ErrorKind::WouldBlock {
                    // writable を待ってから再試行
                    if (tls_stream.get_ref().writable().await).is_err() {
                        break;
                    }
                    continue;
                }
                error!("sendfile error: {}", e);
                break;
            }
        }
    }

    Some((tls_stream, response_status, total_sent, client_wants_close))
}

/// 従来の read/write によるファイル送信（ユーザー空間経由）
///
/// kTLS が無効な場合、または rustls 使用時に使用されます。
// clippy::too_many_arguments 許容理由: F-150 で静的コンテンツキャッシュのルックアップに
// 必要な値（ルートのハンドルと名前・ファイルサイズ・決定済み MIME・ルート単位のキャッシュ設定）を
// 受け取るため引数が増えた。いずれも呼び出し元 `handle_sendfile` が既に算出済みの値であり、
// ここで構造体へまとめ直すとリクエストごとのアロケーション/ムーブが増えるため渡し切りにする。
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_sendfile_userspace(
    mut tls_stream: ServerTls,
    header_buf: Vec<u8>,
    file: &crate::runtime::io::File,
    at: cache::At<'_>,
    file_size: u64,
    version: cache::FileVersion,
    static_file_cache_config: Option<&cache::StaticContentCacheRouteConfig>,
    transfer_offset: i64,
    transfer_length: u64,
    client_wants_close: bool,
    response_status: u16,
) -> Option<(ServerTls, u16, u64, bool)> {
    // F-141: FreeBSD の平文（TLS 終端なし）接続に限り sendfile(2) によるゼロコピー
    // 送信を使う。TlsMode::Rustls（ユーザー空間 TLS）ではファイルの生バイトを暗号化
    // なしにソケットへ流すことになり平文漏洩になるため、is_plain() で厳密に判定する
    // （kTLS 有効時は既に handle_sendfile_zerocopy 側で処理済みでここには来ない）。
    //
    // F-155 で到達条件が変わった: 唯一の呼び出し元 handle_sendfile は、ヘッダー送信
    // より前に本分岐と全く同じ条件（is_plain() && transfer_length > 0）で
    // sf_hdtr 付き sendfile_all_with_header の高速経路へ既に分岐して return する
    // ため、通常のリクエスト処理では本分岐へは到達しない（tls_stream の TLS
    // モードは handle_sendfile 呼び出し中に変化しないため、2 箇所の条件は常に
    // 一致する）。それでも本分岐は削除せず残す: handle_sendfile_userspace は
    // 単体でも意味の通る「平文なら sendfile を使う」関数であり、将来 handle_sendfile
    // 以外の呼び出し元が増えた場合（例: 高速経路の条件を先に通さない別経路）や、
    // handle_sendfile 側の高速経路を将来外した場合に備えた安全網として機能する。
    #[cfg(target_os = "freebsd")]
    {
        if tls_stream.is_plain() && transfer_length > 0 {
            use crate::runtime::sendfile::sendfile_all_with_header;
            let out_fd = tls_stream.as_raw_fd();
            let in_fd = file.as_raw_fd();
            return match sendfile_all_with_header(
                out_fd,
                in_fd,
                transfer_offset,
                transfer_length as usize,
                &header_buf,
            )
            .await
            {
                Ok(()) => Some((
                    tls_stream,
                    response_status,
                    transfer_length,
                    client_wants_close,
                )),
                Err(e) => {
                    error!("sendfile(2) error (FreeBSD plain): {}", e);
                    // 部分送信済みバイト数は sendfile_all からは分からないため、ここでは
                    // 0 として報告する（アクセスログの送信バイト数は目安であり、接続は
                    // どのみち後続処理でクローズ扱いになるため実害はない）。
                    Some((tls_stream, response_status, 0, true))
                }
            };
        }
    }

    // F-150: kTLS 無効（ユーザー空間 rustls）経路の静的配信に静的コンテンツキャッシュを
    // 適用する。ここに到達した時点で、上の FreeBSD 平文 sendfile 分岐にも kTLS
    // ゼロコピー分岐（handle_sendfile_zerocopy、呼び出し元 handle_sendfile 参照）にも
    // 乗っていない＝暗号化コピーを伴うユーザー空間 TLS 経路か Linux の平文の経路であることが確定しており、
    // F-146 が「HTTP/1.1 は sendfile(2)/kTLS のゼロコピー経路だから対象外」としていた
    // 前提はここでは成立しない（詳細は F-150 チケット参照）。既定は enabled=false のため
    // 既定挙動は完全に不変。
    let content_cfg = cache::effective_static_content_cache_config(static_file_cache_config);
    if content_cfg.enabled && file_size <= content_cfg.max_file_size_bytes {
        // キャッシュはファイル全体を保持する（Range リクエストであっても部分内容だけを
        // 挿入すると、後続の別範囲・全体リクエストが正しく解決できなくなるため）。
        // 分け合えない（満杯など）なら読まずに、下の sendfile・バッファ 1 本ずつの道で送る（B-1198）
        let cached = load_file_bytes(file, at, version, &content_cfg).await;

        if let WholeFile::Data(data) = cached {
            let start = transfer_offset as usize;
            let end = start.saturating_add(transfer_length as usize);
            if end <= data.len() {
                // Bytes::slice は参照カウントのみ・コピーなし（Range リクエストの
                // 部分送出にもそのまま使える）。
                let slice = data.slice(start..end);
                // ヘッダーと本文を 1 回で送る（rustls は両方を送信キューへ積んでから
                // writev 1 回、平文は sendmsg 1 回。以前はヘッダーを先に別途書いていたため
                // 1 リクエストあたり書き込みが 2 回だった）。
                let write_result = timeout(
                    WRITE_TIMEOUT,
                    tls_stream.write_all_vectored(header_buf, slice),
                )
                .await;
                return match write_result {
                    Ok((Ok(_), _, _)) => Some((
                        tls_stream,
                        response_status,
                        transfer_length,
                        client_wants_close,
                    )),
                    _ => None,
                };
            }
            // data の長さがリクエスト範囲を満たさない（キャッシュ後にファイルが縮小した
            // 等の稀なレース）場合は安全側で下の通常経路へフォールスルーする。
        }
    }

    // 平文（TLS 終端なし）の Linux は本文を sendfile(2) でページキャッシュから直接送る（ユーザー空間へ
    // pread して send し直さない）。ヘッダは MSG_MORE で本文の最初のセグメントとまとめる。静的コンテンツキャッシュに
    // 載る本文は上のキャッシュから送る（検証子と同じ版の中身を返す。監視しないルートは有効期限まで古い中身のまま、
    // という他のプロトコルと同じ振る舞い。F-272）。rustls には通さない（ファイルの内容が暗号化されずに流れる）
    #[cfg(all(veil_ktls, target_os = "linux"))]
    let mut header_buf = Some(header_buf);
    #[cfg(all(veil_ktls, target_os = "linux"))]
    if tls_stream.is_plain() && transfer_length > 0 {
        match sendfile_body(
            &tls_stream,
            header_buf.take(),
            true,
            file,
            transfer_offset,
            transfer_length,
        )
        .await
        {
            BodySend::Sent(n) => {
                // 長さに届かなければ Content-Length と食い違うので接続を閉じる
                let close = client_wants_close || n < transfer_length;
                return Some((tls_stream, response_status, n, close));
            }
            BodySend::HeaderFailed => return None,
            // ファイルが sendfile(2) に対応しない: ヘッダは送ったので本文だけ下の読み書きで送る
            BodySend::Unsupported => {}
        }
    }
    #[cfg(all(veil_ktls, target_os = "linux"))]
    let header_buf = header_buf.unwrap_or_default();

    // ヘッダは本文の最初の塊と一緒に送る（rustls は両方を送信キューへ積んで writev 1 回、平文は sendmsg 1 回。以前は
    // ヘッダを先に別に書いていたので、1 応答に書き込みが 1 回・TLS のレコードが 1 つ多かった。F-304）。平文で sendfile(2)
    // に対応しないファイルはヘッダを送り済み（空）
    let mut header = (!header_buf.is_empty()).then_some(header_buf);

    let mut total_sent = 0u64;
    let mut offset = transfer_offset as u64;
    let target_end = transfer_offset as u64 + transfer_length;

    while offset < target_end {
        let read_buf = buf_get();
        let (res, mut returned_buf) = file.read_at(read_buf, offset).await;

        let n = match res {
            Ok(0) => {
                buf_put(returned_buf);
                break;
            }
            Ok(n) => {
                // Range リクエストの場合、読み取りサイズを制限
                let remaining = (target_end - offset) as usize;
                n.min(remaining)
            }
            Err(e) => {
                buf_put(returned_buf);
                error!("File read error: {}", e);
                break;
            }
        };

        // SafeReadBuffer の有効長を設定して書き込み用Vecに変換
        returned_buf.set_valid_len(n);
        let write_buf = returned_buf.into_truncated();

        let with_header = header.is_some();
        let write_result = match header.take() {
            Some(h) => timeout(WRITE_TIMEOUT, tls_stream.write_all_vectored(h, write_buf))
                .await
                .map(|(res, _, returned)| (res, returned)),
            None => timeout(WRITE_TIMEOUT, tls_stream.write_all(write_buf))
                .await
                .map(|(res, returned)| (res.map(|_| ()), returned)),
        };
        match write_result {
            Ok((Ok(()), returned)) => {
                buf_put_vec(returned);
                total_sent += n as u64;
                offset += n as u64;
            }
            // ヘッダを送れなかった（接続は使えない）
            Ok((Err(_), returned)) if with_header => {
                buf_put_vec(returned);
                return None;
            }
            Err(_) if with_header => return None,
            Ok((Err(_), returned)) => {
                buf_put_vec(returned);
                break;
            }
            Err(_) => break,
        }
    }

    // 本文を 1 バイトも読めなかった（読み取りの失敗・ファイルが縮んだ）: ヘッダだけ送って閉じる（従来と同じ）
    if let Some(h) = header {
        if !matches!(
            timeout(WRITE_TIMEOUT, tls_stream.write_all(h)).await,
            Ok((Ok(_), _))
        ) {
            return None;
        }
    }

    // 長さに届かずに終わったら Content-Length と食い違うので接続を閉じる（次の応答とずれる）
    let close = client_wants_close || total_sent < transfer_length;
    Some((tls_stream, response_status, total_sent, close))
}

/// 平文の sendfile(2) 1 回で送る上限。送り切るたびにワーカーへ譲る（54KB 等の小さい応答は 1 回で終わる）
#[cfg(all(veil_ktls, target_os = "linux"))]
const SENDFILE_PLAIN_CHUNK: usize = 1024 * 1024;

/// 平文・kTLS の sendfile(2) の結果
#[cfg(all(veil_ktls, target_os = "linux"))]
enum BodySend {
    /// ヘッダを送り、本文をこのバイト数だけ送った（途中で切れたら長さに届かない）
    Sent(u64),
    /// ヘッダを送れなかった（接続は使えない）
    HeaderFailed,
    /// ヘッダは送ったが、ファイルが sendfile(2) に対応しない（本文は 1 バイトも送っていない）
    Unsupported,
}

/// 平文・kTLS の接続へヘッダ（`header_more` なら `MSG_MORE`。kTLS には付けない）と本文（`sendfile(2)`）を送る（Linux）。
/// kTLS はカーネルが送るときに暗号化する（F-292。以前の kTLS の経路は譲らず・書き込み待ちに時間の上限が無く・短い本文でも
/// 接続を閉じなかった）。
///
/// 受理したソケットは非ブロッキング（`SOCK_NONBLOCK`）なので、送信バッファが一杯なら `EAGAIN` で戻り、書き込み可能を
/// 待って続きから送る（`sendfile(2)` が `offset` を進める）。ファイルの読み込みはページキャッシュから行う（kTLS の
/// `handle_sendfile_zerocopy` と同じ）。`sendfile(2)` に `MSG_NOSIGNAL` は付けられないが、相手が閉じたときの SIGPIPE は
/// プロセスで無視している（Rust の実行時が `main` の前に `SIG_IGN` にする）ので `EPIPE` として返る。
#[cfg(all(veil_ktls, target_os = "linux"))]
async fn sendfile_body(
    tls_stream: &ServerTls,
    header: Option<Vec<u8>>,
    header_more: bool,
    file: &crate::runtime::io::File,
    transfer_offset: i64,
    transfer_length: u64,
) -> BodySend {
    use std::os::unix::io::AsRawFd;

    let sock = tls_stream.get_ref();
    if let Some(h) = header {
        if !matches!(
            timeout(WRITE_TIMEOUT, async_raw_send_all(sock, &h, header_more)).await,
            Ok(Ok(()))
        ) {
            return BodySend::HeaderFailed;
        }
    }

    let out_fd = sock.as_raw_fd();
    let in_fd = file.as_raw_fd();
    let mut offset = transfer_offset;
    let end = transfer_offset + transfer_length as i64;
    let mut sent = 0u64;
    while offset < end {
        let count = ((end - offset) as usize).min(SENDFILE_PLAIN_CHUNK);
        // SAFETY: 両 fd は呼び出しの間有効で、offset は有効なスタック変数（カーネルが進める）。
        let r = unsafe { libc::sendfile(out_fd, in_fd, &mut offset, count) };
        if r > 0 {
            sent += r as u64;
            // 速く受け取る相手へ大きいファイルを送る間も同じワーカーの他の接続を止めない（1 回の上限まで送れたら譲る）
            if r as usize == SENDFILE_PLAIN_CHUNK && offset < end {
                crate::runtime::yield_now().await;
            }
            continue;
        }
        if r == 0 {
            // ファイルが縮んだ（長さに届かないまま終わる）
            break;
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::WouldBlock => {
                // B-17 と同じ: 受け取らないクライアントで永久に待たない
                if !matches!(timeout(WRITE_TIMEOUT, sock.writable()).await, Ok(Ok(()))) {
                    break;
                }
            }
            io::ErrorKind::Interrupted => {}
            _ if sent == 0
                && matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                debug!("sendfile(2) is not supported for this file: {}", e);
                return BodySend::Unsupported;
            }
            _ => {
                debug!("sendfile(2) error: {}", e);
                break;
            }
        }
    }
    BodySend::Sent(sent)
}

/// [`load_file_bytes`] の結果
pub(super) enum WholeFile {
    Data(bytes::Bytes),
    /// 丸ごと読まない（呼び出し側が、ファイルから少しずつ送る）
    Stream,
    /// 読めなかった
    Failed,
}

/// ファイル全体を `Bytes` で得る（静的コンテンツキャッシュに当たればそれを、入るなら開いている fd から 1 回の `read_exact_at` で
/// 読んで入れ、応答と分け合う）。
///
/// `version` は応答のヘッダを作った open_file_cache のエントリの版で、`file` はそのエントリの fd（B-349）。キャッシュの
/// 本体は同じ版のときだけ使い、読んだ本体はその版として入れる（違う版の本体を古い大きさで切って返さない）。
///
/// 既に開いている fd を使う（名前で開き直さない。B-621: 開き直すと別のディレクトリのファイルを読み得る。open/close も増えない）。
/// キャッシュのキーはルートのハンドルとその下の名前（`at`）。
///
/// キャッシュと分け合えない（無効・大きすぎる・満杯）時は、読まずに `Stream`（呼び出し側は塊・`sendfile` で送る）
// F-408・B-1198: 以前は `max_file_size_bytes` までを、入らない時も数えずに丸ごと読んだ（満杯のキャッシュでは、接続ごとに
// ファイルの大きさのメモリを、相手が読み終えるまで持った）。当たる要求に費用を足さないよう、外れた後に見る
pub(super) async fn load_file_bytes(
    file: &crate::runtime::io::File,
    at: cache::At<'_>,
    version: cache::FileVersion,
    content_cfg: &cache::StaticContentCacheConfig,
) -> WholeFile {
    let file_size = version.len;
    if content_cfg.enabled && file_size <= content_cfg.max_file_size_bytes {
        if let Some(data) = cache::get_cached_content_cache(at, content_cfg, version).await {
            return WholeFile::Data(data);
        }
    }
    read_file_bytes::<false>(file, at, version, content_cfg, || true).await
}

/// キャッシュに当たらなかったファイルの全体を読む（[`load_file_bytes`]・[`compress_file`]）。キャッシュと分け合えない時は、`NEEDED` が
/// 真（その場の圧縮）なら読む量の枠を取って読み、尽きていれば `Stream`。`NEEDED` で分け合えない時は、読む前に `read_unshared`
/// を呼び、偽なら読まずに `Stream`
async fn read_file_bytes<const NEEDED: bool>(
    file: &crate::runtime::io::File,
    at: cache::At<'_>,
    version: cache::FileVersion,
    content_cfg: &cache::StaticContentCacheConfig,
    read_unshared: impl FnOnce() -> bool,
) -> WholeFile {
    let file_size = version.len;
    let admission = match cache::admit(at, content_cfg, version, NEEDED) {
        Ok(admission) => admission,
        // 有効期間に 1 回だけの道。塊を読む状態を、要求ごとのフューチャに載せない
        Err(old) => {
            let Some(same) = Box::pin(same_as_file(file, old.body())).await else {
                return WholeFile::Failed;
            };
            old.settle(same, at, content_cfg, version, NEEDED)
        }
    };
    let hold = match admission {
        #[cfg(feature = "cache")]
        cache::Admission::Stored(data) => return WholeFile::Data(data),
        cache::Admission::Read(hold) => hold,
        cache::Admission::Stream => return WholeFile::Stream,
    };
    if NEEDED && hold.is_unshared() && !read_unshared() {
        return WholeFile::Stream;
    }
    // `Vec::with_capacity` はゼロ初期化を伴わず、`read_exact_at` が生ポインタへ直接書き込む（`IoBufMut` 実装参照）。
    let read_buf: Vec<u8> = Vec::with_capacity(file_size as usize);
    let (res, returned_buf) = file.read_exact_at(read_buf, 0).await;
    match res {
        // Vec<u8> -> Bytes はヒープ確保をそのまま引き継ぐだけで memcpy を伴わない
        Ok(n) if n as u64 == file_size => {
            WholeFile::Data(hold.finish(at, returned_buf.into(), content_cfg, version))
        }
        _ => WholeFile::Failed,
    }
}

/// `file`（版は `version`）の全体を `of` の形に圧縮した本文。`Ok(None)` は、結果を持つ場所か、読む量の枠が尽きているか、圧縮器が
/// 失敗した（圧縮せずに送る）。`Err` は読めなかった
async fn compress_file(
    file: &crate::runtime::io::File,
    version: cache::FileVersion,
    of: &cache::compressed::Wanted<'_>,
    compression: &CompressionConfig,
) -> Result<Option<bytes::Bytes>, ()> {
    use cache::compressed::Found;
    let compress =
        |data: &[u8]| crate::static_response::compress_body(data, of.encoding, compression);
    let cacheable = of.cfg.enabled && version.len <= of.cfg.max_file_size_bytes;
    if cacheable {
        if let Some(data) = cache::get_cached_content_cache(of.at, of.cfg, version).await {
            return Ok(of.get_or(|| compress(&data)));
        }
    }
    // B-903: 本体のキャッシュに入ることのない大きさなら、読む前に結果を引いて場所を取る。入る大きさは本体が先（期限の切れた本体を
    // 読み直して比べ、違えば圧縮結果も捨てる。B-1220）
    let mut place = if cacheable {
        None
    } else {
        match of.find() {
            #[cfg(feature = "cache")]
            Found::Stored(body) => return Ok(Some(body)),
            Found::Make(place) => Some(place),
            Found::Full => return Ok(None),
        }
    };
    // 入る大きさでも本体のキャッシュが満杯なら、丸ごと読む前に結果を引く（在れば読まない。場所も無ければ読まない）
    // B-903: 以前は読んでから引き、在る時も場所の無い時も、読んだ本体を捨てた
    #[cfg_attr(not(feature = "cache"), allow(unused_mut))]
    let mut stored = None;
    let read = read_file_bytes::<true>(file, of.at, version, of.cfg, || {
        if !cacheable {
            return true;
        }
        match of.find() {
            #[cfg(feature = "cache")]
            Found::Stored(body) => {
                stored = Some(body);
                false
            }
            Found::Make(made) => {
                place = Some(made);
                true
            }
            Found::Full => false,
        }
    })
    .await;
    let data = match read {
        WholeFile::Data(data) => data,
        WholeFile::Stream => return Ok(stored),
        WholeFile::Failed => return Err(()),
    };
    Ok(match place {
        Some(place) => place.fill_after_read(of, || compress(&data)),
        None => of.get_or(|| compress(&data)),
    })
}

/// `file` の先頭が `body` と同じ中身かを、バッファ 1 本ずつ読んで比べる（B-1220。短ければ違うとみなす）。`None` は読めない
async fn same_as_file(file: &crate::runtime::io::File, body: &[u8]) -> Option<bool> {
    let mut rest = body;
    while !rest.is_empty() {
        let offset = (body.len() - rest.len()) as u64;
        let (res, mut buf) = file.read_at(buf_get(), offset).await;
        buf.set_valid_len(res.as_ref().map_or(0, |n| *n).min(rest.len()));
        let got = buf.as_valid_slice();
        let (n, same) = (got.len(), !got.is_empty() && rest.starts_with(got));
        buf_put(buf);
        if res.is_err() {
            return None;
        }
        if !same {
            return Some(false);
        }
        rest = &rest[n..];
    }
    Some(true)
}

/// 名前を `Content-Type` の形（先頭と `-` の後を大文字）で HTTP/1.1 のヘッダ行として足す
fn push_h1_header(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    // `emit_headers` の付ける名前は決まっているので表記をそのまま写す（1 バイトずつ大文字にしない）
    let title: &[u8] = match name {
        b"content-type" => b"Content-Type",
        b"accept-ranges" => b"Accept-Ranges",
        b"content-range" => b"Content-Range",
        b"etag" => b"ETag",
        b"last-modified" => b"Last-Modified",
        b"content-encoding" => b"Content-Encoding",
        b"vary" => b"Vary",
        _ => b"",
    };
    if title.is_empty() {
        let mut upper = true;
        for &b in name {
            out.push(if upper { b.to_ascii_uppercase() } else { b });
            upper = b == b'-';
        }
    } else {
        out.extend_from_slice(title);
    }
    out.extend_from_slice(b": ");
    out.extend_from_slice(value);
    out.extend_from_slice(b"\r\n");
}

/// 静的配信（`type = "File"`・`mode = "memory"`）の HTTP/1.1 の応答ヘッダを、ステータス行から `Connection` の直前まで
/// 組み立てる（`static_response::emit_headers` を HTTP/2・HTTP/3 と共有。B-266・B-269・F-286・F-287）。
///
/// `content_length` は送る本文の長さ（HEAD でも GET と同じ値。304 では付けない）。
pub(super) fn build_h1_static_head(
    plan: &crate::static_response::Plan,
    size: u64,
    content_length: Option<u64>,
    mime: &str,
    validators: Option<&crate::static_response::Validators>,
    vary: bool,
    security: &SecurityConfig,
) -> Vec<u8> {
    use crate::static_response::Plan;
    let mut h = Vec::with_capacity(HEADER_BUF_CAPACITY);
    h.extend_from_slice(match plan {
        Plan::Full { .. } => b"HTTP/1.1 200 OK\r\n".as_slice(),
        Plan::Partial { .. } => b"HTTP/1.1 206 Partial Content\r\n",
        Plan::NotModified { .. } => b"HTTP/1.1 304 Not Modified\r\n",
        Plan::Unsatisfiable => b"HTTP/1.1 416 Range Not Satisfiable\r\n",
    });
    let removes = !security.remove_response_headers.is_empty();
    crate::static_response::emit_headers(plan, size, mime, validators, vary, |n, v| {
        if !removes || !security.removes_response_header(n) {
            push_h1_header(&mut h, n, v.as_slice());
        }
    });
    // `[server] server_header_enabled`（B-271。HTTP/2・HTTP/3 と同じ）
    if !removes || !security.removes_response_header(b"server") {
        crate::pool::append_server_header_line(&mut h);
    }
    // 長さが分からない（HEAD の圧縮表現で、圧縮していない）ときは付けない（B-304）
    if let (false, Some(len)) = (matches!(plan, Plan::NotModified { .. }), content_length) {
        h.extend_from_slice(b"Content-Length: ");
        let mut num = itoa::Buffer::new();
        h.extend_from_slice(num.format(len).as_bytes());
        h.extend_from_slice(b"\r\n");
    }
    // 追加レスポンスヘッダー（セキュリティヘッダーなど）
    for (header_name, header_value) in &security.add_response_headers {
        h.extend_from_slice(header_name.as_bytes());
        h.extend_from_slice(b": ");
        h.extend_from_slice(header_value.as_bytes());
        h.extend_from_slice(b"\r\n");
    }
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273）
    crate::route_cors::append_h1_lines(&mut h, security);
    // F-94: HTTP/3 広告（Alt-Svc）
    crate::pool::append_own_alt_svc_line(&mut h, security);
    h
}

/// HTTP/1.1 の応答ヘッダ（ステータス行からヘッダの行まで。空行は含めない）に Wasm の `on_http_response_headers` を
/// かける。モジュールが無ければそのまま返す。
///
/// ステータス行と本文の区切り（`Content-Length`・`Transfer-Encoding`・`Connection`）は元のまま残し、モジュールには
/// 変えさせない（送る本文と食い違うと接続が壊れる。以前の静的配信は 206・304 でも 200 に作り直し、`Content-Length` を
/// 二重に付けていた。B-268）。フィルタが `connection: close` を書いた閉じる求めは `wasm_modules.close_requested()` で分かる
/// （B-746。`Connection: close` は呼び出し元が書く）。
///
/// モジュールがローカルレスポンスを返した（`send_local_response`、または `failure_policy` で拒否した）ら `Err` で返す。
/// 呼び出し元は元の応答の代わりにそれを送る（B-300。以前は捨てて元の応答を送っていた）。
///
/// `BODY_PHASE` は、この後に応答本文の段を必ず呼ぶか（B-758。呼ぶときだけ `end_of_stream` を偽で渡す。偽を渡して本文の段を
/// 呼ばないと、本文を待つ Pause を返したフィルタを黙って通す）。値で渡さず型で決めるので、Wasm の無いルートに引数は増えない。
#[cfg(feature = "wasm")]
pub(super) async fn h1_wasm_response_head<const UPSTREAM: bool, const BODY_PHASE: bool>(
    head: Vec<u8>,
    status: u16,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Result<Vec<u8>, crate::wasm::LocalResponse> {
    if wasm_modules.is_empty() {
        return Ok(head);
    }
    // エンジンは要求の並びが持つもの（設定の Guard を Wasm の呼び出しの間持たない。B-501）
    let Some(wasm_engine) = wasm_modules.engine() else {
        return Ok(head);
    };
    // B-564: 応答の出どころ（`response.code_details`。`UPSTREAM` は呼び出し元が型で決める。Wasm の無いルートは上で返る）
    wasm_modules.set_response_origin(UPSTREAM);
    let status_end = match head.windows(2).position(|w| w == b"\r\n") {
        Some(i) => i + 2,
        None => return Ok(head),
    };
    let is_framing = |name: &[u8]| {
        name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"connection")
    };
    let mut current: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(16);
    for line in head[status_end..].split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        current.push((
            line[..colon].to_vec(),
            line[colon + 1..].trim_ascii().to_vec(),
        ));
    }
    let result = wasm_engine
        .on_response_headers_with_modules_async(wasm_modules, status, current, !BODY_PHASE)
        .await;
    let modified = match result {
        crate::wasm::FilterResult::Continue { headers, .. } => headers,
        crate::wasm::FilterResult::LocalResponse(resp) => return Err(resp),
    };
    let mut out = Vec::with_capacity(head.len() + 64);
    out.extend_from_slice(&head[..status_end]);
    // B-318: Wasm が書き換えたヘッダは CR・LF を含むものを書かない（応答の分割。F40）
    for (name, value) in modified
        .iter()
        .filter(|(n, v)| !is_framing(n) && crate::http_utils::is_writable_h1_field(n, v))
    {
        out.extend_from_slice(name);
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    // 元の区切りの行をそのまま戻す
    for line in head[status_end..].split_inclusive(|&b| b == b'\n') {
        let name_end = line.iter().position(|&b| b == b':').unwrap_or(0);
        if name_end > 0 && is_framing(&line[..name_end]) {
            out.extend_from_slice(line);
        }
    }
    Ok(out)
}

/// 応答ヘッダの段のローカルレスポンス（B-300）。`wasm` feature が無ければ作られない
#[cfg(feature = "wasm")]
pub(super) type HeadLocal = crate::wasm::LocalResponse;
#[cfg(not(feature = "wasm"))]
pub(super) type HeadLocal = std::convert::Infallible;

/// 応答ヘッダの段のローカルレスポンスを、元の応答の代わりに送る（B-300）。元の応答の本文は送らないので、
/// 接続は続けられる（`client_wants_close` に従う）。`close` は応答の後に閉じるとき（`Connection: close` を付ける。
/// B-499）。戻り値は `(ステータス, 書いた長さ, モジュールが閉じるよう求めたか)`、書けなければ `None`。3 つ目が真なら
/// 呼び出し側は応答の後に閉じる（B-736。[`HeadLocal`] の中身は `wasm` の無いビルドに無いので、ここで取り出して返す）。
pub(super) async fn write_h1_wasm_local<S: crate::runtime::io::AsyncWriteRentExt>(
    stream: &mut S,
    resp: &HeadLocal,
    head_method: bool,
    conn: ClientConn,
) -> Option<(u16, u64, bool)> {
    #[cfg(feature = "wasm")]
    {
        let bytes = super::h1::wasm_local_response_h1(resp, head_method, conn);
        let len = bytes.len() as u64;
        match timeout(WRITE_TIMEOUT, stream.write_all(bytes)).await {
            Ok((Ok(_), _)) => Some((resp.status_code, len, resp.close)),
            _ => None,
        }
    }
    #[cfg(not(feature = "wasm"))]
    {
        let _ = (stream, head_method, conn);
        match *resp {}
    }
}

#[cfg(all(
    test,
    feature = "compression",
    feature = "cache",
    feature = "http3",
    unix
))]
mod tests {
    use super::*;
    use crate::cache::compressed::{file_ident, Wanted};
    use crate::config::AcceptedEncoding;
    use crate::static_response::compress_hooks;
    use futures::executor::block_on;

    /// `len` バイトだと言って開いたファイル（中身は `written` バイト。短ければ、読むと失敗する）
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn open(dir: &std::path::Path, written: usize) -> crate::runtime::io::File {
        let path = dir.join("app.js");
        std::fs::write(&path, vec![b'd'; written]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        crate::runtime::io::File::from_shared(std::sync::Arc::new(file))
    }

    fn cfg(max_file_size_bytes: u64, max_total_bytes: u64) -> cache::StaticContentCacheConfig {
        cache::StaticContentCacheConfig {
            enabled: true,
            valid_duration_secs: 60,
            max_entries: usize::MAX,
            max_file_size_bytes,
            max_total_bytes,
            ..Default::default()
        }
    }

    const LEN: u64 = 300 * 1024;

    fn version() -> cache::FileVersion {
        cache::FileVersion {
            len: LEN,
            modified: None,
            id: Default::default(),
        }
    }

    fn wanted<'a>(at: cache::At<'a>, cfg: &'a cache::StaticContentCacheConfig) -> Wanted<'a> {
        Wanted {
            at,
            encoding: AcceptedEncoding::Gzip,
            level: 6,
            ident: file_ident(LEN, None, Default::default()),
            read: Default::default(),
            cfg,
        }
    }

    /// B-903: HTTP/1.1 も、読みを待った同時の外れは圧縮を 1 回だけする
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b903_h1_misses_that_waited_for_the_read_compress_once() {
        use std::future::Future;
        use std::task::{Context, Poll};
        let dir = tempfile::tempdir().unwrap();
        let file = open(dir.path(), LEN as usize);
        let root = cache::StaticRoot::open_dir_for_test(dir.path());
        // 本体のキャッシュには入らない大きさ
        let cfg = cfg(1024, 1 << 40);
        let of = wanted(cache::At::new(&root, "app.js"), &cfg);
        let compression = CompressionConfig::default();
        let _pausing = crate::runtime::io::chunk_reads::Pausing::start();
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let before = compress_hooks::calls();
        let mut one = std::pin::pin!(compress_file(&file, version(), &of, &compression));
        let mut two = std::pin::pin!(compress_file(&file, version(), &of, &compression));
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending(), "both have missed");
        let Poll::Ready(Ok(Some(one))) = one.as_mut().poll(&mut cx) else {
            panic!("the first response");
        };
        let Poll::Ready(Ok(Some(two))) = two.as_mut().poll(&mut cx) else {
            panic!("the second response");
        };
        assert_eq!(compress_hooks::calls() - before, 1);
        assert_eq!(one.as_ptr(), two.as_ptr());
    }

    /// B-903: 本体のキャッシュが満杯の時は、丸ごと読む前に結果を引く。在れば読まずに返し、無くて場所も無ければ読まない
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b903_h1_full_content_cache_looks_up_the_result_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        // 読めば短すぎて失敗する
        let file = open(dir.path(), 10);
        let root = cache::StaticRoot::open_dir_for_test(dir.path());
        let roomy = cfg(1 << 30, 1 << 40);
        let at = cache::At::new(&root, "app.js");
        let made = wanted(at, &roomy).get_or(|| b"made".to_vec()).unwrap();

        let full = cfg(1 << 30, 0);
        let compression = CompressionConfig::default();
        let ask = |name: &str| {
            let of = wanted(cache::At::new(&root, name), &full);
            block_on(compress_file(&file, version(), &of, &compression))
        };
        assert_eq!(ask("app.js"), Ok(Some(made)));
        assert_eq!(ask("other.js"), Ok(None));
    }

    /// B-1235: 圧縮器が失敗したら圧縮せずに送り（`Ok(None)`）、失敗した結果を覚えない
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b1235_h1_a_failed_compression_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(dir.path(), LEN as usize);
        let root = cache::StaticRoot::open_dir_for_test(dir.path());
        let cfg = cfg(1024, 1 << 40);
        let of = wanted(cache::At::new(&root, "app.js"), &cfg);
        let compression = CompressionConfig::default();
        let ask = || block_on(compress_file(&file, version(), &of, &compression));
        {
            let _failing = compress_hooks::Failing::start();
            assert_eq!(ask(), Ok(None));
        }
        let before = compress_hooks::calls();
        assert!(ask().unwrap().is_some());
        assert_eq!(compress_hooks::calls() - before, 1, "nothing was kept");
    }
}
