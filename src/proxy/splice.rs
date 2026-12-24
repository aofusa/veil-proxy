//! kTLS + splice(2) の HTTP プロキシ
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// kTLS + splice(2) によるHTTPプロキシ（高速版）
// ====================
//
// kTLS が有効な場合、splice(2) を使用してカーネル空間で直接
// データを転送します。HTTPバックエンド（平文）への接続で効果的です。
// 平文（TLS 終端なし）のクライアント接続も同じ経路を使います（rustls の接続は使わない）。
//
// 注意: Chunked 転送の場合は終端検出のためユーザー空間での
// 処理が必要なため、splice は使用しません。
// ====================

/// kTLS + splice によるボディ転送（Content-Length固定長のみ）
///
/// `src → pipe → dst` の 2 段 splice を **io_uring（IORING_OP_SPLICE）の非同期 Future**
/// で発行し、カーネル内ゼロコピー転送を行う（F-39）。同期 `libc::splice` は使用しない。
/// データ/空きが無い場合は `WouldBlock` が返るため、`readable()` / `writable()`
/// （POLL_ADD）で待機してから再試行する（L4 の `forward_direction_splice` と同方式）。
///
/// pipe に取り込んだ n バイトは dst のバックプレッシャに追従して**必ず全量ドレイン**
/// してから次のチャンクへ進む（pipe 内残データと `remaining` のずれによるデータ損失を防ぐ）。
///
/// `direct` は splice(2) を io_uring に出さずにその場で非ブロッキングで呼ぶ（平文のクライアント接続）。io_uring の
/// `IORING_OP_SPLICE` はソケットが相手でも常にカーネルのワーカースレッドへ回され（その場で発行しない）、54KB の応答で
/// 要求あたりの命令数が 1.5 倍になった。両端とも非ブロッキング（ソケットは `SOCK_NONBLOCK`、パイプは `O_NONBLOCK`、
/// `SPLICE_F_NONBLOCK`）なので待たずに `EAGAIN` で戻る（reactor の `runtime::splice` と同じ）。
///
/// 戻り値は（動かしたバイト数, どこで終わったか）。終わりは要求の本文の向き（src = クライアント、dst = 上流）の名前で、
/// `ClientClosed` は src の EOF・誤り、`ClientStalled` は src の読み取りの待ちが `src_idle` を越えた、`Upstream` は dst へ
/// 書けなかった（dst の書き込みの待ちは `WRITE_TIMEOUT`）（B-627。要求の本文の中継が、クライアントの側の終わりを上流の失敗と
/// 見分ける。応答の向きの呼び出し側は使わない。B-911: 要求の本文は [`splice_upload_body`] が運ぶ）。`src_idle` は要求の本文ではルートの本文の期限（[`body_idle_timeout`]。
/// 届かなくなってから。B-707）、応答の本文では `READ_TIMEOUT`
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(super) async fn splice_body_transfer(
    src_stream: &TcpStream,
    dst_stream: &TcpStream,
    pipe: &SplicePipe,
    mut remaining: usize,
    direct: bool,
    src_idle: Duration,
) -> (u64, BodyEnd) {
    use crate::runtime::splice::{splice as iouring_splice, splice_more as iouring_splice_more};
    use std::os::unix::io::AsRawFd;

    let src_fd = src_stream.as_raw_fd();
    let dst_fd = dst_stream.as_raw_fd();
    let mut total = 0u64;
    let mut since_yield = 0usize;

    // 設定に基づいてチャンクサイズを決定
    let chunk_size_config = {
        let config = CURRENT_CONFIG.load();
        match config.performance.chunk_size_mode {
            ChunkSizeMode::Dynamic => calculate_optimal_chunk_size(remaining as u64),
            ChunkSizeMode::Manual => config.performance.manual_chunk_size,
        }
    };

    while remaining > 0 {
        let chunk_size = remaining.min(chunk_size_config);

        // Step 1: src → pipe（io_uring 非同期 splice）
        let step = if direct {
            splice_now(src_fd, pipe.write_fd(), chunk_size, false)
        } else {
            iouring_splice(src_fd, pipe.write_fd(), chunk_size).await
        };
        let n = match step {
            Ok(0) => return (total, BodyEnd::ClientClosed), // src EOF
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // src にデータが無い → 読み取り可能になるまで待機（POLL_ADD）
                // B-17: 無応答の相手で永久待機しないよう打ち切る（要求の本文はルートの本文の期限。B-707）
                match timeout(src_idle, src_stream.readable()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return (total, BodyEnd::ClientClosed),
                    Err(_) => return (total, BodyEnd::ClientStalled),
                }
                continue;
            }
            Err(e) => {
                warn!("splice body transfer error (src→pipe): {}", e);
                return (total, BodyEnd::ClientClosed);
            }
        };

        // Step 2: pipe → dst（n バイトを全量ドレイン。dst のバックプレッシャに追従）
        //
        // B-25: SPLICE_F_MORE（splice_more）は「このチャンクの後に確実にデータが続く」
        // 中間チャンクのみに付与する。最終チャンクに付与すると、dst が kTLS ソケットの
        // 場合に 16KiB 未満の最終部分 TLS レコードがカーネル内で保留されたまま
        // フラッシュされず、クライアントが応答完了を永遠に待つハングになる。
        // B-295: 「残りがある」だけでは付けない。残りがあってもすぐ届くとは限らず、上流を待つ間 kTLS が 16KB 未満の
        // レコードを保留する。今回チャンクいっぱい読めた（続きが既に届いている見込みが高い）ときだけ付ける
        let more_follows = remaining > n && n == chunk_size;
        let mut moved = 0usize;
        while moved < n {
            let splice_step = if direct {
                splice_now(pipe.read_fd(), dst_fd, n - moved, more_follows)
            } else if more_follows {
                iouring_splice_more(pipe.read_fd(), dst_fd, n - moved).await
            } else {
                iouring_splice(pipe.read_fd(), dst_fd, n - moved).await
            };
            match splice_step {
                Ok(0) => return (total, BodyEnd::Upstream), // dst クローズ
                Ok(m) => moved += m,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // dst 送信バッファ満杯 → 書き込み可能になるまで待機（POLL_ADD）
                    // B-17: 受信停止したクライアントで永久待機しないよう WRITE_TIMEOUT で打ち切る
                    match timeout(WRITE_TIMEOUT, dst_stream.writable()).await {
                        Ok(Ok(())) => {}
                        _ => return (total, BodyEnd::Upstream),
                    }
                }
                Err(e) => {
                    warn!("splice body transfer error (pipe→dst): {}", e);
                    return (total, BodyEnd::Upstream);
                }
            }
        }

        total += n as u64;
        remaining = remaining.saturating_sub(n);
        // B-295: その場の splice（`direct`）は待たずに進み続けるので、速い両端の間で大きな本文を流す間も同じワーカーの
        // 他の接続を止めないよう、一定量ごとに譲る（io_uring の splice は完了待ちで自然に譲る）
        if direct && remaining > 0 {
            since_yield += n;
            if since_yield >= SPLICE_YIELD_BYTES {
                since_yield = 0;
                crate::runtime::yield_now().await;
            }
        }
    }

    (total, BodyEnd::Done)
}

/// 要求の本文（`Content-Length`）を、その場の splice(2) でクライアントから上流へ送る（[`splice_body_transfer`] の `direct` と
/// 同じ形）。両端の待ちの間、上流の早い応答と切断も見て、来たら `Upstream` で終える（B-911）。応答の本文と共有しないのは、
/// 見る費用を応答の経路に載せないため
#[cfg(all(veil_ktls, target_os = "linux"))]
async fn splice_upload_body(
    client: &TcpStream,
    upstream: &TcpStream,
    pipe: &SplicePipe,
    mut remaining: usize,
    client_idle: Duration,
    watch: &mut ReplyWatch,
) -> BodyEnd {
    let client_fd = client.as_raw_fd();
    let upstream_fd = upstream.as_raw_fd();
    let mut since_yield = 0usize;
    let chunk_size_config = {
        let config = CURRENT_CONFIG.load();
        match config.performance.chunk_size_mode {
            ChunkSizeMode::Dynamic => calculate_optimal_chunk_size(remaining as u64),
            ChunkSizeMode::Manual => config.performance.manual_chunk_size,
        }
    };
    while remaining > 0 {
        let chunk_size = remaining.min(chunk_size_config);
        let n = match splice_now(client_fd, pipe.write_fd(), chunk_size, false) {
            Ok(0) => return BodyEnd::ClientClosed,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let wait = watch.beside_socket_wait(upstream_fd, client.readable());
                match timeout(client_idle, wait).await {
                    Ok(Some(Ok(()))) => {}
                    Ok(Some(Err(_))) => return BodyEnd::ClientClosed,
                    Ok(None) => return BodyEnd::Upstream,
                    Err(_) => return BodyEnd::ClientStalled,
                }
                continue;
            }
            Err(e) => {
                warn!("splice body transfer error (src→pipe): {}", e);
                return BodyEnd::ClientClosed;
            }
        };
        // 続きが既に届いている見込みが高いときだけ `SPLICE_F_MORE`（B-25・B-295）
        let more_follows = remaining > n && n == chunk_size;
        let mut moved = 0usize;
        while moved < n {
            match splice_now(pipe.read_fd(), upstream_fd, n - moved, more_follows) {
                Ok(0) => return BodyEnd::Upstream,
                Ok(m) => moved += m,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // mutation: do not look at the upstream while the write is jammed
                    let wait = async { Some(upstream.writable().await) };
                    match timeout(WRITE_TIMEOUT, wait).await {
                        Ok(Some(Ok(()))) => {}
                        _ => return BodyEnd::Upstream,
                    }
                }
                Err(e) => {
                    warn!("splice body transfer error (pipe→dst): {}", e);
                    return BodyEnd::Upstream;
                }
            }
        }
        remaining -= n;
        // その場の splice は待たずに進み続けるので、一定量ごとに譲る（B-295）
        if remaining > 0 {
            since_yield += n;
            if since_yield >= SPLICE_YIELD_BYTES {
                since_yield = 0;
                crate::runtime::yield_now().await;
            }
        }
    }
    BodyEnd::Done
}

/// 見出しの読み取りに入らなかった要求の本文を上流へ送り、上りの見張りを終える。`None` なら応答の中継へ進む。
///
/// 本文の無い要求が通らないコードなので、呼び出し側は [`poll_outlined`] で待つ（B-945）
#[cfg(all(veil_ktls, target_os = "linux"))]
async fn relay_remaining_body(
    client: &TcpStream,
    upstream: &TcpStream,
    pipe: &SplicePipe,
    remaining: usize,
    is_head: bool,
    security: &SecurityConfig,
) -> Option<Relay> {
    // Content-Length の場合: splice でゼロコピー転送
    // kTLS クライアント → バックエンド TCP。本文の期限（`client_body_timeout_secs`）はクライアントの読み取りの待ちごと
    // （届かなくなってから。ユーザー空間の中継と同じ。B-627・B-707: 以前は固定の `READ_TIMEOUT` で、ルートの値が効かな
    // かった）。上流への書き込みの待ちは `WRITE_TIMEOUT`（502）。途中で終わってパイプに残ったデータは、パイプを返すときの
    // 残りの検査で捨てる（`SplicePipe` の `Drop`）
    // B-911: 待つ間は、上流の早い応答と切断も見る（HEAD を除く。早い応答の中継が本文の有無を知らない）
    let mut watch = ReplyWatch::new(!is_head);
    let end = splice_upload_body(
        client,
        upstream,
        pipe,
        remaining,
        body_idle_timeout(security.client_body_timeout_secs),
        &mut watch,
    )
    .await;
    match end {
        BodyEnd::Done => {
            if watch.finish(upstream.as_raw_fd()).await {
                None
            } else {
                Some(Relay::Unanswered(504))
            }
        }
        // B-627: 上流へ書けなかった（上流の側の失敗。502）
        BodyEnd::Upstream => Some(Relay::Dead),
        // B-627: クライアントが閉じた（書かない）・止まった（408）。以前は 502 で、上流の失敗に数えた
        end => Some(Relay::Client(end.client_status())),
    }
}

/// 大きいフューチャの poll を、呼び出し側の poll の関数へ展開させない（B-945）。
///
/// `async fn` に付けた `#[inline(never)]` はフューチャを作る関数にだけ効き、poll には効かないので、poll を包む。冷たい枝の
/// フューチャでも、展開されると呼び出し側の poll が大きくなり、fat LTO の展開の形が受け付けた要求の道ごと変わる
#[cfg(all(veil_ktls, target_os = "linux"))]
#[inline(never)]
fn poll_outlined<F: std::future::Future>(
    fut: std::pin::Pin<&mut F>,
    cx: &mut std::task::Context<'_>,
) -> std::task::Poll<F::Output> {
    fut.poll(cx)
}

/// その場の splice で譲るまでに動かす量（B-295。平文の sendfile の 1 回の上限と同じ）
#[cfg(all(veil_ktls, target_os = "linux"))]
const SPLICE_YIELD_BYTES: usize = 1024 * 1024;

/// 生の書き込みを `WRITE_TIMEOUT` 付きで行う（B-295: 読まない相手で接続とタスクを永久に残さない）
#[cfg(all(veil_ktls, target_os = "linux"))]
async fn timed_raw_write(stream: &TcpStream, data: &[u8]) -> io::Result<()> {
    match timeout(WRITE_TIMEOUT, async_raw_write_all(stream, data)).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out")),
    }
}

/// 平文の接続へ応答 head を `MSG_MORE` で書く（受け取らないクライアントで永久に待たない）
#[cfg(all(veil_ktls, target_os = "linux"))]
async fn send_head_more(client_tcp: &TcpStream, head: &[u8]) -> io::Result<()> {
    match timeout(WRITE_TIMEOUT, async_raw_send_more_all(client_tcp, head)).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "response head write timed out",
        )),
    }
}

/// 非ブロッキングの splice(2) をその場で 1 回呼ぶ（`splice_body_transfer` の `direct` と `splice_upload_body`）。本文の輪の
/// 中で毎回通るので必ず展開する（呼び出しが 4 か所に増えて、展開されなくなった。B-945）
#[cfg(all(veil_ktls, target_os = "linux"))]
#[inline(always)]
fn splice_now(fd_in: RawFd, fd_out: RawFd, len: usize, more: bool) -> io::Result<usize> {
    let mut flags = libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK;
    if more {
        flags |= libc::SPLICE_F_MORE;
    }
    loop {
        // SAFETY: 両 fd は呼び出しの間有効。オフセットは使わない（null）。
        let r = unsafe {
            libc::splice(
                fd_in,
                std::ptr::null_mut(),
                fd_out,
                std::ptr::null_mut(),
                len,
                flags,
            )
        };
        if r >= 0 {
            return Ok(r as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

// ====================
// kTLS + splice(2) によるHTTPプロキシ転送
// ====================
//
// kTLS が有効な場合、以下のフローでゼロコピー転送を実現：
//
// [リクエスト] クライアント(kTLS) → splice → バックエンド(TCP)
//   1. ヘッダー: raw_read で読み取り → パース → raw_write で送信
//   2. ボディ(Content-Length): splice(2) でゼロコピー転送
//   3. ボディ(Chunked): 通常の転送（終端検出が必要）
//
// [レスポンス] バックエンド(TCP) → splice → クライアント(kTLS)
//   1. ヘッダー: raw_read で読み取り → パース → raw_write で送信
//   2. ボディ(Content-Length): splice(2) でゼロコピー転送
//   3. ボディ(Chunked): 通常の転送（終端検出が必要）
// ====================

/// kTLS + splice を使用したHTTPプロキシリクエスト処理
///
/// Content-Length が指定されている場合はボディ転送に splice を使用。
/// Chunked 転送の場合は通常の転送を使用。
/// splice ベースの kTLS プロキシ転送を試みる（F-126 クロスプラットフォーム分岐点）。
///
/// splice(2) は Linux 専用のため、Linux では [`proxy_http_request_splice`] を呼ぶ。
/// FreeBSD 等の非 Linux では `None` を返し、呼び出し側のバッファ転送
/// （`proxy_http_request_with_compression`）へフォールバックさせる。FreeBSD kTLS は
/// カーネル暗号化自体は有効だが、プロキシのデータ転送は通常の write 経路を用いる。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(super) async fn try_splice_proxy(
    client_stream: &KtlsServerStream,
    backend_stream: &TcpStream,
    request: &[u8],
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    close: bool,
    security: &SecurityConfig,
) -> Option<Relay> {
    proxy_http_request_splice(
        client_stream,
        backend_stream,
        request,
        content_length,
        is_chunked,
        initial_body,
        close,
        security,
    )
    .await
}

/// splice 非対応プラットフォーム（FreeBSD 等）向けのフォールバック: 常に `None` を返し
/// 呼び出し側のバッファ転送経路へ委ねる（F-126）。
#[cfg(all(veil_ktls, not(target_os = "linux")))]
pub(super) async fn try_splice_proxy(
    _client_stream: &KtlsServerStream,
    _backend_stream: &TcpStream,
    _request: &[u8],
    _content_length: usize,
    _is_chunked: bool,
    _initial_body: &[u8],
    _close: bool,
    _security: &SecurityConfig,
) -> Option<Relay> {
    None
}

#[cfg(all(veil_ktls, target_os = "linux"))]
pub(super) async fn proxy_http_request_splice(
    client_stream: &KtlsServerStream,
    backend_stream: &TcpStream,
    request: &[u8],
    content_length: usize,
    is_chunked: bool,
    initial_body: &[u8],
    close: bool,
    security: &SecurityConfig,
) -> Option<Relay> {
    // 設定に基づいてパイプを取得または作成
    let per_stream_pipe_enabled = {
        let config = CURRENT_CONFIG.load();
        config.performance.per_stream_pipe_enabled
    };

    // パイプ取得: ストリーム毎の新規パイプ or スレッドローカルプールから checkout（B-16）
    //
    // どちらの経路も所有権ベースのため、await を跨いで RefCell の借用が残らない。
    // プール checkout は Drop 時に残データ検査つきで返却される（src/pool.rs）。
    let per_stream_pipe: Option<SplicePipe> = if per_stream_pipe_enabled {
        // ストリーム毎に新規パイプを作成（高並行性環境向け）
        match SplicePipe::new() {
            Ok(p) => Some(p),
            Err(e) => {
                warn!(
                    "Failed to create per-stream splice pipe: {}, falling back to pooled pipe",
                    e
                );
                None
            }
        }
    } else {
        None
    };
    let pooled_pipe = if per_stream_pipe.is_none() {
        get_splice_pipe()
    } else {
        None
    };
    let pipe: &SplicePipe = match (per_stream_pipe.as_ref(), pooled_pipe.as_deref()) {
        (Some(p), _) => p,
        (None, Some(p)) => p,
        (None, None) => {
            warn!("splice pipe not available, falling back to normal transfer");
            return None;
        }
    };

    // 送受信とも kTLS か平文でなければフォールバック（rustls の暗号文を splice しない。送信だけの kTLS では
    // 要求の本文を splice すると暗号文を上流へ流すので受信も見る）
    if !(client_stream.is_ktls_recv_enabled() || client_stream.is_plain()) {
        return None;
    }
    // 平文の接続が読み取り済みの未消費データを抱えていたら、ソケットから splice すると本文の順序が崩れる
    // （何も送る前に通常の経路へ戻す）
    if content_length > initial_body.len() && {
        use crate::runtime::io::BufferedReadState;
        client_stream.has_buffered_read_data()
    } {
        return None;
    }

    let client_tcp = client_stream.get_ref();

    // B-245: HEAD への応答は本文を持たない（書く前に判定する）
    let is_head = request_is_head(request);

    // Chunked 転送はフォールバック（終端検出が必要）。上流へ何か書く前に判定する（B-293）
    let remaining_body = content_length.saturating_sub(initial_body.len());
    if remaining_body > 0 && is_chunked {
        return None;
    }

    // B-293: ここから先は上流へ書き始める。途中で失敗しても `None`（＝呼び出し側が通常の経路で同じ上流の接続へ
    // 要求を書き直す）を返さない。書き直すと上流から見て 1 つ目の要求の本文の途中に 2 つ目の head が入り、本文の残りを
    // 別の要求として解釈させられる（要求の密輸）。失敗は `Relay` で返し、両方の接続を閉じる（上流はプールへ戻さない）
    // （クライアントへはまだ何も書いていない）。要求を書けなかったのは上流の接続が切れていた（`Dead`。F-177 の再送は
    // 新しい接続で行う。B-629）

    // 1. リクエストヘッダーをバックエンドに送信（raw_write）
    if let Err(e) = timed_raw_write(backend_stream, request).await {
        warn!("Failed to send request header: {}", e);
        return Some(Relay::Dead);
    }

    // 2. 初期ボディがあれば送信
    if !initial_body.is_empty() {
        if let Err(e) = timed_raw_write(backend_stream, initial_body).await {
            warn!("Failed to send initial body: {}", e);
            return Some(Relay::Dead);
        }
    }

    // 3. 残りのリクエストボディを転送
    if remaining_body > 0 {
        // 本文の無い要求の道に載せないよう、poll ごと外へ出す（B-945）
        let mut upload = std::pin::pin!(relay_remaining_body(
            client_tcp,
            backend_stream,
            pipe,
            remaining_body,
            is_head,
            security,
        ));
        let ended = std::future::poll_fn(|cx| poll_outlined(upload.as_mut(), cx)).await;
        if ended.is_some() {
            return ended;
        }
    }

    // 4. レスポンスを受信して転送（splice 使用）
    let result = splice_transfer_response_ktls(
        backend_stream,
        client_stream,
        pipe,
        is_head,
        close,
        security,
    )
    .await;

    Some(result)
}

/// splice の経路の応答の見出しを読む途中の EOF・読み取りの誤り（B-629）。`first_byte` は見出しの読み取りバッファの先頭
/// （0 で埋めて始める）: 0 のままならまだ 1 バイトも読んでいない＝上流の接続が応答の前に切れていた（`Relay::Dead`。プールの
/// 接続なら F-177 の再送の候補）、読んだ後なら再送しない 502。戻り値は「まだ 1 バイトも読んでいない」で、`Relay` は呼び出し側が
/// 定数で作る（[`compress::head_relay`](super::compress::head_relay)）。
///
/// W17a の 7 段目: 6 段目までは `Relay` を返していた。呼ばれない枝でも、関数から返る `Relay`（中身の分からない 16 バイト）が
/// `splice_transfer_response_ktls` の戻り値と合流するため、受け付けた要求の `Relay::Answered` がレジスタでなくスタックに
/// 組み立てられ、上の段（`proxy_http_request_splice`・`proxy_http_pooled`）でも何度も写された（`h1_proxy_3b` で要求あたり
/// 約 37 命令）。`#[cold]` の呼び出しは残す（見出しの読み取りの EOF・誤りの枝をまれな枝と見せる。`#[inline(always)]` で
/// `Relay` を返す形〈7 段目の最初の候補〉では、受け付けた要求の道の小さな関数〈`Vec::extend_from_slice`・
/// `ParsedResponse::body`・スレッドごとのバッファの出し入れ〉が畳み込まれなくなった）
#[cfg(all(veil_ktls, target_os = "linux"))]
#[cold]
#[inline(never)]
fn splice_head_read_ended(first_byte: u8) -> bool {
    first_byte == 0
}

#[cfg(all(veil_ktls, target_os = "linux"))]
thread_local! {
    /// kTLS の splice 経路で作り直した応答 head を書くバッファ（B-275。要求ごとに確保しない）
    static SPLICE_HEAD_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}
/// これより大きく育ったバッファは戻さない（大きいヘッダの応答 1 回でスレッドに常駐させない）
#[cfg(all(veil_ktls, target_os = "linux"))]
const SPLICE_HEAD_BUF_KEEP: usize = 64 * 1024;

/// kTLS + splice によるレスポンス転送
///
/// バックエンド(TCP) からヘッダーを読み取り、パースしてクライアント(kTLS)に送信。
/// ボディは Content-Length の場合は splice、Chunked の場合は通常転送。
/// 戻り値は [`Relay`]（クライアントへ応答を書いたか。B-602）
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(super) async fn splice_transfer_response_ktls(
    backend_stream: &TcpStream,
    client_stream: &KtlsServerStream,
    pipe: &SplicePipe,
    is_head: bool,
    // 応答の後にクライアントの接続を閉じる（応答ヘッダに `Connection: close` を付ける。B-360）
    close: bool,
    security: &SecurityConfig,
) -> Relay {
    let client_tcp = client_stream.get_ref();

    let mut total = 0u64;
    let mut accumulated = Vec::with_capacity(4096);

    // ヘッダー読み取り用バッファ。0 で埋めて始めるので、先頭が 0 のままなら応答をまだ 1 バイトも読んでいない（応答の最初の
    // バイトは `H`。0 で始まる応答は `response_head_invalid` で先に 502 になる）。見出しの前の EOF・誤りを、再送してよい
    // 切れた接続か（`Dead`）に分けるのに使う（B-629。受け付けた要求に命令を足さない）
    let mut header_buf = [0u8; 8192];

    // 1. ヘッダーを読み取り（raw_read + パース）
    loop {
        // バックエンドからヘッダーを読み取り
        // B-17: ヘッダー読取は専用の短いタイムアウトで打ち切り、504 へ即変換する
        let n = match timeout(
            BACKEND_HEADER_TIMEOUT,
            async_raw_read(backend_stream, &mut header_buf),
        )
        .await
        {
            Ok(Ok(0)) => {
                // B-17: ヘッダー完了前の EOF は 502 として即時応答する（まだ 1 バイトも読んでいなければ上流の接続が
                // 切れていた: F-177 の再送の候補。B-629）
                return head_relay(splice_head_read_ended(header_buf[0]));
            }
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                warn!("Failed to read response header: {}", e);
                return head_relay(splice_head_read_ended(header_buf[0]));
            }
            Err(_) => {
                warn!("Backend response header read timeout (splice)");
                return Relay::Unanswered(504);
            }
        };

        accumulated.extend_from_slice(&header_buf[..n]);

        // B-11: バックエンド由来の 1xx 中間応答を読み捨てる。
        drain_interim_responses(&mut accumulated);

        // ヘッダーが完全に受信されたかチェック
        if let Some(parsed) = parse_http_response(&accumulated) {
            // B-246: Content-Length の食い違い・Transfer-Encoding との併記は本文の区切りが決まらないので 502
            if parsed.framing_invalid {
                warn!(
                    "Backend response has conflicting Content-Length / Transfer-Encoding (splice)"
                );
                return Relay::Unanswered(502);
            }
            let status_code = parsed.status_code;
            // B-896: 頼んでいない 101 は、何も書く前に 502（上流の接続は戻さない）
            if status_code < 200 {
                return super::compress::unrequested_interim(status_code, "splice");
            }
            let backend_wants_keep_alive = !parsed.is_connection_close;

            let header_len = parsed.header_len;
            // B-245: HEAD・1xx・204・304 は本文を持たない。B-246: TE は CL より優先
            let kind = parsed.body(is_head);
            let start = response_body_start(kind, &accumulated[header_len..]);

            // ヘッダー + 初期ボディをクライアントに送信（raw_write）。本文の終端より後ろは送らない
            let head_len = header_len + start.send;
            // 平文の接続で splice の本文が続くなら、head を MSG_MORE で本文の最初のセグメントとまとめる
            // （kTLS には付けない。B-25）
            let more = client_stream.is_plain()
                && matches!(kind, ResponseBody::Length(cl) if cl > start.send);
            // 応答ヘッダの方針・Alt-Svc・Server・HTTP/1.1 以外のステータス行があれば、他の経路と同じ
            // `render_response_head` で直してから送る（以前は上流の head をそのまま送っていた。B-275）。
            // どれも無ければ今までどおり上流の head をそのまま送る（確保しない）。閉じる応答は
            // `Connection: close` を付けるので作り直す（B-360）
            let rewrite = close
                || security.has_response_header_ops()
                || get_alt_svc_guard().is_some()
                || get_server_header_guard().is_some()
                || !accumulated.starts_with(b"HTTP/1.1 ");
            let sent = if rewrite {
                // 作り直した head はスレッドごとのバッファへ書く（要求ごとに確保しない）。await をまたぐので
                // 借用せずに取り出して使い、終わったら戻す（同じスレッドの別の接続は空のバッファを使うだけ）
                let mut out = SPLICE_HEAD_BUF.with(|c| c.take());
                out.clear();
                super::compress::render_response_head_into(
                    &accumulated[..header_len],
                    status_code,
                    security,
                    &mut out,
                );
                if close {
                    super::compress::set_h1_close(&mut out);
                }
                out.extend_from_slice(&accumulated[header_len..head_len]);
                let r = if more {
                    send_head_more(client_tcp, &out).await
                } else {
                    timed_raw_write(client_tcp, &out).await
                };
                let n = out.len();
                if out.capacity() <= SPLICE_HEAD_BUF_KEEP {
                    SPLICE_HEAD_BUF.with(|c| c.set(out));
                }
                r.map(|_| n)
            } else if more {
                send_head_more(client_tcp, &accumulated[..head_len])
                    .await
                    .map(|_| head_len)
            } else {
                timed_raw_write(client_tcp, &accumulated[..head_len])
                    .await
                    .map(|_| head_len)
            };
            match sent {
                Ok(n) => total += n as u64,
                Err(e) => {
                    warn!("Failed to send response header: {}", e);
                    // 書きかけかもしれないので、ほかの応答を続けて書かずに閉じる
                    return Relay::Answered(status_code, total, false, true);
                }
            }

            let mut complete = start.done;
            let extra = start.extra;

            match kind {
                ResponseBody::None => {}
                ResponseBody::Length(content_length) => {
                    // Content-Length 転送: splice でゼロコピー
                    let remaining = content_length.saturating_sub(start.send);
                    if remaining > 0 {
                        // 本文の輪は、見出しを中継する poll の関数へ展開させない（B-945）
                        let mut body = std::pin::pin!(splice_body_transfer(
                            backend_stream,
                            client_tcp,
                            pipe,
                            remaining,
                            // kTLS も平文と同じくその場で splice する（io_uring の splice はカーネルのワーカースレッドへ
                            // 回る。F-292 の交互 A/B で決めた）
                            true,
                            READ_TIMEOUT,
                        ));
                        let (transferred, _) =
                            std::future::poll_fn(|cx| poll_outlined(body.as_mut(), cx)).await;
                        total += transferred;
                        // B-17: CL 未達のままの終了はクライアントを待たせないようクローズ
                        complete = transferred >= remaining as u64;
                    }
                }
                ResponseBody::Chunked => {
                    // Chunked 転送: 通常の方法で転送（終端検出が必要）
                    let mut chunked_decoder = start.into_decoder();
                    while !complete {
                        // B-17: 無応答の上流で永久待機しないよう READ_TIMEOUT で打ち切る
                        let n = match timeout(
                            READ_TIMEOUT,
                            async_raw_read(backend_stream, &mut header_buf),
                        )
                        .await
                        {
                            Ok(Ok(n)) if n > 0 => n,
                            // 終端チャンク前の EOF・エラー・タイムアウトは途中で止まった応答
                            _ => break,
                        };
                        let (feed_result, consumed) =
                            chunked_decoder.feed_counted(&header_buf[..n]);
                        if matches!(
                            feed_result,
                            ChunkedFeedResult::Invalid | ChunkedFeedResult::SizeLimitExceeded
                        ) {
                            break;
                        }
                        if timed_raw_write(client_tcp, &header_buf[..consumed])
                            .await
                            .is_err()
                        {
                            break;
                        }
                        total += consumed as u64;
                        if feed_result == ChunkedFeedResult::Complete {
                            complete = true;
                            if consumed < n {
                                // 終端の後ろにバイトがある上流接続は再利用しない
                                return Relay::Answered(status_code, total, false, false);
                            }
                        }
                    }
                }
                ResponseBody::UntilClose => {
                    // 接続クローズまで読み取り（Keep-Alive 不可）。上流が閉じた（EOF）ときだけ本文の終わり
                    let mut ended = false;
                    loop {
                        // B-17: 無応答の上流で永久待機しないよう READ_TIMEOUT で打ち切る
                        let n = match timeout(
                            READ_TIMEOUT,
                            async_raw_read(backend_stream, &mut header_buf),
                        )
                        .await
                        {
                            Ok(Ok(n)) if n > 0 => n,
                            Ok(Ok(_)) => {
                                ended = true;
                                break;
                            }
                            _ => break,
                        };
                        if (timed_raw_write(client_tcp, &header_buf[..n]).await).is_err() {
                            break;
                        }
                        total += n as u64;
                    }
                    // F-284: 読み取りの誤り・タイムアウトで止まった本文は close_notify を送らずに閉じる
                    if !ended {
                        client_stream.skip_close_notify();
                    }
                    // 接続クローズが終端のためクライアント側もクローズが必要
                    return Relay::Answered(status_code, total, false, true);
                }
            }

            // F-284: 区切りどおりに終わらなかった本文の後は close_notify を送らずに閉じる
            if !complete {
                client_stream.skip_close_notify();
            }
            // B-244: 本文を区切りどおりに読み切った接続だけを戻す
            return Relay::Answered(
                status_code,
                total,
                backend_wants_keep_alive && complete && !extra,
                !complete,
            );
        }

        // B-17: レスポンスヘッダーの上限超過は 502 で即時応答する
        // B-234: ヘッダが 65 個以上・不正な応答は、上限か読み取りのタイムアウトまで待たずに 502
        if accumulated.len() > MAX_RESPONSE_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&accumulated)
        {
            warn!(
                "Backend response header too large (> {} bytes, splice) or invalid",
                MAX_RESPONSE_HEADER_SIZE
            );
            return Relay::Unanswered(502);
        }
    }
}
