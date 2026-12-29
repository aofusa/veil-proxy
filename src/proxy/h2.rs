//! HTTP/2 のハンドラー（接続のアクター・ストリームの駆動・応答の送出）
//!
//! F-233 で `src/proxy.rs` から移した（中身は変えていない）。
//!
//! 3,000 行を超えるのは、1 つの接続のアクター（ストリームの表・駆動・要求ごとのタスク・上流の各経路）が
//! 互いの非公開の状態を使う 1 つのまとまりだから。これ以上分けるのは F-234（L7 の共通化）で段を外へ出してから。

use super::*;

#[cfg(feature = "http2")]
mod pull;
#[cfg(all(test, feature = "http2"))]
mod static_tests;

// ====================
// HTTP/2 ハンドラー
// ====================
//
// HTTP/2 (RFC 7540) 接続を処理します。
// ALPN ネゴシエーションで h2 が選択された場合に呼び出されます。
// HTTP/1.1 と同等のセキュリティ機能とルーティングをサポート。
/// HTTP/2 リクエストを処理
///
/// HTTP/2 コネクションのメインループを実行し、各ストリームのリクエストを処理します。
/// HTTP/1.1 と同等のセキュリティチェック、ルーティング、プロキシ機能をサポート。
#[cfg(feature = "http2")]
pub(super) async fn handle_http2_connection<S>(tls_stream: S, client_ip: &str, peer: SocketAddr)
where
    S: crate::runtime::io::AsyncReadRent
        + crate::runtime::io::AsyncWriteRentExt
        + AsRawFd
        + crate::runtime::io::BufferedReadState
        + Unpin,
{
    use http2::Http2Connection;

    // HTTP/2 設定をCURRENT_CONFIGから取得（ホットリロード対応）。設定の Guard は接続の間持たない（arc_swap の
    // スレッドの速いスロットは 8 個で、埋まると以後の読み取りが全部、全ワーカー共有の参照カウントへの書き込みになる。B-501）
    let settings = CURRENT_CONFIG.load().http2_config.to_http2_settings();

    // HTTP/2 コネクションを作成
    let mut conn = Http2Connection::new(tls_stream, settings);

    // ハンドシェイク（プリフェース確認 + SETTINGS 交換）
    if let Err(e) = conn.handshake().await {
        warn!("[HTTP/2] Handshake error: {}", e);
        return;
    }

    debug!("[HTTP/2] Connection established from {}", client_ip);

    // アクティブ接続メトリクスの自動管理（Dropで自動デクリメント）
    let mut connection_metric = ActiveConnectionMetric::new(true);

    // カスタムリクエストハンドラーを使用してメインループ実行
    let result = handle_http2_requests(
        &mut conn,
        client_ip,
        peer,
        &mut connection_metric,
        None,
        true,
    )
    .await;

    match result {
        // B-487: 読まないクライアントで書き込みが止まって閉じた（相手の都合で起きるので debug!。B-235）
        Err(http2::Http2Error::Io(ref e)) if e.kind() == std::io::ErrorKind::TimedOut => {
            debug!("[HTTP/2] Closing connection from {}: {}", client_ip, e);
        }
        Err(e) => warn!("[HTTP/2] Connection error: {}", e),
        Ok(()) => {}
    }

    debug!("[HTTP/2] Connection closed from {}", client_ip);
}

/// HTTP/2 メインループ（F-116: ストリーム多重化アクターモデル）
///
/// コネクション（`Http2Connection`）は本メインループが専有駆動し、リクエストごとの
/// ルーティング・セキュリティ・WASM・バックエンド往復は per-stream タスク
/// （[`h2_request_task`]）へ切り出す。タスクは conn に一切触れず、レスポンスは
/// [`H2RespMsg`] チャネルで、リクエストボディは [`Bytes`] チャネルでメインループと通信する。
/// これにより遅いバックエンドのストリームが他ストリームの応答送出をブロックしない。
#[cfg(feature = "http2")]
pub(super) async fn handle_http2_requests<S>(
    conn: &mut http2::Http2Connection<S>,
    client_ip: &str,
    // 受け付けた接続の相手（B-562。以前は IP の文字列からポート 80・0 で作り直していた）
    peer: SocketAddr,
    connection_metric: &mut ActiveConnectionMetric,
    // F-200: 平文リスナー（`listen_cleartext`）で `enable_secure_redirect = true` のとき、
    // すべての要求を https へ 301 で返す（TLS の接続は常に None）。値はリダイレクト先のポート（F-260）。
    redirect_https: Option<u16>,
    // B-204: TLS（ALPN の h2）の接続か。平文の h2c は false
    tls: bool,
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent
        + crate::runtime::io::AsyncWriteRentExt
        + AsRawFd
        + crate::runtime::io::BufferedReadState
        + Unpin,
{
    // TLS かどうかを見るのはハンドラ（`Request::is_tls`）だけ
    #[cfg(not(feature = "handler"))]
    let _ = tls;
    let svc = ProxyH2Service {
        spawner: h2_task_spawner(),
        #[cfg(feature = "handler")]
        tls,
    };
    let client = H2ClientConn::new(client_ip, peer, conn.raw_fd());
    handle_http2_requests_with(
        conn,
        client.client(),
        connection_metric,
        redirect_https,
        &svc,
    )
    .await
}

/// HTTP/2 の per-stream 処理を差し替える口（F-222: メッシュのデータプレーンが自分のルーティングと上流で
/// 使う）。veil の通常のプロキシは [`ProxyH2Service`]（従来の処理そのもの。単相化で同じコードになる）。
#[cfg(feature = "http2")]
pub(crate) trait H2Service {
    /// 本文がまだ届いている途中の要求を、本文をチャネルで流す（ストリーミング）にするか。
    /// `streaming` が `Some(上限)` ならストリーミング（0 は上限なし）、`None` は本文を溜めてから処理する。
    fn streaming_plan<S>(
        &self,
        conn: &http2::Http2Connection<S>,
        stream_id: u32,
        client_ip: &str,
        client_socket_addr: SocketAddr,
    ) -> H2StreamPlan
    where
        S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin;

    /// 要求 1 つを処理するタスクを起動する。
    fn spawn(
        &self,
        ctx: H2RequestCtx,
        req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
        resp_tx: crate::stream_channel::Sender<H2RespMsg>,
        notify: crate::stream_channel::Notify,
    );

    /// 接続が TLS か（B-204。ハンドラの `Request::is_tls` になる。既定は false）。
    #[cfg(feature = "handler")]
    #[inline]
    fn tls(&self) -> bool {
        false
    }

    /// HEADERS の直後に本文の全量が読み込みバッファに見えている要求を、本文のチャネルを作らずに溜める経路で
    /// 処理してよいか（F-298）。`streaming_plan` が常にストリーミングを選ぶサービスは既定の false のまま。
    #[inline]
    fn buffers_complete_body(&self) -> bool {
        false
    }

    /// 新しいストリームを処理してよいか（[`Self::spawn`] の直前に 1 回聞く）。偽なら、処理せずに REFUSED_STREAM で断り、
    /// GOAWAY で接続を終え始める。一度偽を返したサービスは、その接続でずっと偽を返す。
    // B-1251: 接続の途中で設定が HTTP でなくなるのはメッシュだけ
    #[cfg(feature = "mesh")]
    #[inline]
    fn admit(&self) -> bool {
        true
    }

    /// [`Self::admit`] が偽を返した後か（真なら、処理中のストリームが無くなったところで接続を閉じる）
    #[cfg(feature = "mesh")]
    #[inline]
    fn closing(&self) -> bool {
        false
    }
}

/// 通常のプロキシの per-stream 処理（ルーティング・セキュリティ・WASM・バックエンド）。
#[cfg(feature = "http2")]
pub(super) struct ProxyH2Service {
    spawner: H2TaskSpawner,
    #[cfg(feature = "handler")]
    tls: bool,
}

#[cfg(feature = "http2")]
impl H2Service for ProxyH2Service {
    #[inline]
    fn streaming_plan<S>(
        &self,
        conn: &http2::Http2Connection<S>,
        stream_id: u32,
        client_ip: &str,
        client_socket_addr: SocketAddr,
    ) -> H2StreamPlan
    where
        S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
    {
        h2_route_streaming_plan(conn, stream_id, client_ip, client_socket_addr)
    }

    #[inline]
    fn spawn(
        &self,
        ctx: H2RequestCtx,
        req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
        resp_tx: crate::stream_channel::Sender<H2RespMsg>,
        notify: crate::stream_channel::Notify,
    ) {
        (self.spawner)(ctx, req_rx, resp_tx, notify)
    }

    #[cfg(feature = "handler")]
    #[inline]
    fn tls(&self) -> bool {
        self.tls
    }

    #[inline]
    fn buffers_complete_body(&self) -> bool {
        true
    }
}

/// [`handle_http2_requests`] の本体（per-stream 処理を `svc` で差し替えられる）。
#[cfg(feature = "http2")]
pub(crate) async fn handle_http2_requests_with<S, V>(
    conn: &mut http2::Http2Connection<S>,
    // 下流の接続のクライアント（呼び出し元が接続ごとに 1 回 [`H2ClientConn`] で作り、接続を終えるときに後始末する）
    client: &std::rc::Rc<H2Client>,
    connection_metric: &mut ActiveConnectionMetric,
    redirect_https: Option<u16>,
    svc: &V,
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent
        + crate::runtime::io::AsyncWriteRentExt
        + AsRawFd
        + crate::runtime::io::BufferedReadState
        + Unpin,
    V: H2Service,
{
    use http2::frame::Frame;
    use http2::Http2Error;

    let notify = crate::stream_channel::Notify::new();
    let mut streams: http2::stream::StreamIdMap<H2ActiveStream> = Default::default();
    // `drive_h2_streams` のストリーム ID 走査用バッファ（F-157）。コネクションごとに
    // 1 本持ち回して毎イテレーションのヒープ確保を避ける。
    let mut drive_scratch = H2DriveScratch::default();
    // B-274・B-276: 要求の受信（本文・ヘッダの続き）が止まったストリームを打ち切る見回り。受信中の
    // ストリームがあって待つときだけ 1 秒のタイマーを 1 本張って使い回す（I/O・要求ごとにタイマーを張らない）。
    let mut recv_sweep = std::pin::pin!(None::<crate::runtime::time::Sleep>);
    let mut stalled: Vec<u32> = Vec::new();
    // 平文の出なかった読み取りの数（下の 4。ユーザー空間の TLS だけが数える。B-769）
    let mut quiet_reads = 0u8;
    // 周回をまたいで持つ可読の待ち（本文を引き取るストリームがある間だけ。[`pull::select_keeping_readable`]）
    let mut kept_readable: Option<crate::runtime::tcp::ReadableFd> = None;

    'lap: loop {
        // 1. 各ストリームのレスポンスを送出（HPACK エンコードは送信順にここでのみ行う）。
        drive_h2_streams(conn, &mut streams, &mut drive_scratch).await?;
        // 2. 1 イテレーション 1 回のフラッシュ（複数ストリームの write_buf 合流を 1 回で送出）。
        conn.flush_write_buf().await?;

        // 3. 読み込みバッファに溜まった完全フレームを I/O なしで連続処理。
        let mut processed_any = false;
        loop {
            let frame = match conn.try_read_frame_buffered() {
                Ok(Some(f)) => {
                    processed_any = true;
                    f
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = conn
                        .send_goaway(e.error_code(), e.to_string().as_bytes())
                        .await;
                    return Err(e);
                }
            };

            // リクエスト方向ストリーミング中のストリームへの DATA はタスクの req チャネルへ流す。
            if let Frame::Data {
                stream_id,
                end_stream,
                data,
            } = frame
            {
                let is_streaming = streams
                    .get(&stream_id)
                    .map(|s| s.req_streaming && !s.req_eof)
                    .unwrap_or(false);
                if is_streaming {
                    let data_len = data.len();
                    // フロー制御・状態遷移・content-length 検証（recv ウィンドウの補充は
                    // しない。補充は drive が req チャネルへ転送できた消費連動で行う）。
                    let received =
                        match conn.recv_data_for_streaming(stream_id, end_stream, data_len) {
                            Ok(total) => total,
                            Err(e) => {
                                if e.should_goaway() {
                                    let _ = conn
                                        .send_goaway(e.error_code(), e.to_string().as_bytes())
                                        .await;
                                    return Err(e);
                                } else if let Some(id) = e.rst_stream_id() {
                                    let _ = conn.send_rst_stream(id, e.error_code()).await;
                                }
                                h2_remove_stream(conn, &mut streams, stream_id);
                                // 直後の process_frame が write_all（write_buf 空の不変条件）を使うため、
                                // 積んだ WINDOW_UPDATE を先に送出する。
                                conn.flush_write_buf().await?;
                                continue;
                            }
                        };
                    if let Some(st) = streams.get_mut(&stream_id) {
                        st.req_held += data_len;
                        if received > st.max_request_body {
                            // ボディ上限超過（`content-length` の無い要求。宣言した長さが上限を超える要求は下見が
                            // 本文を待たずに 413 で断り、宣言より長く送る要求は接続が宣言を超えたところで
                            // RST_STREAM(PROTOCOL_ERROR) にする。B-556）。応答をまだ始めていなければ 413 を返してから
                            // RST_STREAM(NO_ERROR) で残りの送信を止めてもらう（RFC 9113 §8.1。HTTP/3 と同じ。以前は応答を
                            // 返さずに RST_STREAM(ENHANCE_YOUR_CALM) で切っていた。B-554）。応答を始めていれば（上流が先に
                            // 応えた全二重の中継）その応答は終えられないので、従来どおり RST_STREAM(ENHANCE_YOUR_CALM)。
                            // どちらもストリームを除いてタスクを止める（チャネル drop。上流には終端を送らない。B-277）
                            // B-586: 413 を返したら、要求のタスクが記録できるようにチャネルに記す（タスクは終わるときに
                            // この印を見て、自分の状態でなく 413 を記録する）。応答を始めていたストリームには記さない
                            // （クライアントが受けたのはタスクの応答のステータス）
                            conn.flush_write_buf().await?;
                            let code = if !st.head_sent
                                && h2_send_too_large(conn, stream_id, &st.resp_rx).await?
                            {
                                http2::Http2ErrorCode::NoError
                            } else {
                                http2::Http2ErrorCode::EnhanceYourCalm
                            };
                            let _ = conn.send_rst_stream(stream_id, code).await;
                            h2_remove_stream(conn, &mut streams, stream_id);
                            // 直後の process_frame が write_all（write_buf 空の不変条件）を使うため、
                            // 積んだ WINDOW_UPDATE を先に送出する。
                            conn.flush_write_buf().await?;
                            continue;
                        }
                        if st.req_tx.is_none() {
                            // B-130: 受け手（ハンドラ・上流への中継）が本文を読み終える前に閉じた。残りの本文は
                            // 捨てて、そのぶんの受信ウィンドウをすぐ返す（溜めると補充されずに接続全体の
                            // ウィンドウが尽き、同じ接続の他の要求が止まる）。
                            if data_len > 0 {
                                st.req_held -= data_len;
                                conn.replenish_recv_window(stream_id, data_len, st.req_held);
                                // 直後の process_frame は write_buf が空である前提（write_all）なので先に送る
                                conn.flush_write_buf().await?;
                            }
                        } else if data_len > 0 {
                            h2_push_pending(&mut st.req_pending, data);
                        }
                        if end_stream {
                            st.req_eof = true;
                        }
                    }
                    continue;
                }

                // 通常（バッファ）経路の DATA は process_frame が request_body へ蓄積する。
                match conn
                    .process_frame(Frame::Data {
                        stream_id,
                        end_stream,
                        data,
                    })
                    .await
                {
                    Ok(Some(req)) => {
                        h2_spawn_for_request(
                            conn,
                            req.stream_id,
                            req.body_pending,
                            &mut streams,
                            &notify,
                            svc,
                            client,
                            connection_metric,
                            redirect_https,
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if e.should_goaway() {
                            let _ = conn
                                .send_goaway(e.error_code(), e.to_string().as_bytes())
                                .await;
                            return Err(e);
                        } else if let Some(id) = e.rst_stream_id() {
                            let _ = conn.send_rst_stream(id, e.error_code()).await;
                            h2_remove_stream(conn, &mut streams, id);
                            conn.flush_write_buf().await?;
                        }
                    }
                }
                continue;
            }

            // RST_STREAM 受信ストリームは streams から除去（チャネル drop でタスク停止）。
            let rst_target = if let Frame::RstStream { stream_id, .. } = &frame {
                Some(*stream_id)
            } else {
                None
            };

            match conn.process_frame(frame).await {
                Ok(Some(req)) => {
                    if let Some(st) = streams.get_mut(&req.stream_id) {
                        // 既にタスク起動済みのストリーム: リクエスト方向ストリーミング中に
                        // トレイラー（END_STREAM 付き HEADERS / CONTINUATION 完了）で終端した
                        // 場合、process_frame は body_pending=false の ProcessedRequest を返す。
                        // 新規タスクは起動せず、req チャネルの EOF（sender drop）へ変換する
                        // （さもないとバックエンドが終端チャンクを受け取れずハングする）。
                        if st.req_streaming && !req.body_pending {
                            st.req_eof = true;
                        }
                    } else {
                        h2_spawn_for_request(
                            conn,
                            req.stream_id,
                            req.body_pending,
                            &mut streams,
                            &notify,
                            svc,
                            client,
                            connection_metric,
                            redirect_https,
                        );
                    }
                }
                Ok(None) => {
                    if let Some(id) = rst_target {
                        h2_remove_stream(conn, &mut streams, id);
                        // 直後の process_frame が write_all（write_buf 空の不変条件）を
                        // 使うため、積んだ WINDOW_UPDATE を先に送出する。
                        conn.flush_write_buf().await?;
                    }
                }
                Err(e) => {
                    if e.should_goaway() {
                        let _ = conn
                            .send_goaway(e.error_code(), e.to_string().as_bytes())
                            .await;
                        return Err(e);
                    } else if let Some(id) = e.rst_stream_id() {
                        let _ = conn.send_rst_stream(id, e.error_code()).await;
                        h2_remove_stream(conn, &mut streams, id);
                        // 直後の process_frame が write_all（write_buf 空の不変条件）を
                        // 使うため、積んだ WINDOW_UPDATE を先に送出する。
                        conn.flush_write_buf().await?;
                    }
                }
            }
        }

        // 送り出した分・届いた WINDOW_UPDATE の分で、大きい静的配信に次の 1 単位を読ませる（F-408）。次の周の送出より先に、
        // 使うウィンドウを取り分ける
        if !drive_scratch.pulls.is_empty() {
            if let Err(e) = pull::grant(conn, &streams, &mut drive_scratch, &notify) {
                return Err(conn.fail(e).await);
            }
        }

        conn.cleanup_closed();

        // 4. 入力取得 / 待機。
        //
        // (a) TLS 復号済み平文がストリーム内部に滞留している場合は POLLIN では通知されないため、
        //     待機せず `fill_read_buf_ready` で能動的に読み出して再ループする（さもないと既読データが
        //     残ったまま POLLIN を待ってデッドロック / CPU スピンする）。
        // (b) 本周でフレームを処理した場合（WINDOW_UPDATE で送信ウィンドウが回復した等）は待機せず
        //     drive へ戻り、回復したウィンドウで pending_body を直ちに送出する。
        // (c) それ以外（idle / `read_buf` 内の分割フレーム待ち）は `select2` で待機する。分割フレーム
        //     の続きは POLLIN で発火し、タスク出力は notify で発火する（Notify は取りこぼさない）。
        'wait: loop {
            // B-1251: 新しいストリームを断っていて、処理中のものが無くなった
            #[cfg(feature = "mesh")]
            if streams.is_empty() && conn.has_no_streams() && svc.closing() {
                conn.retire().await;
                break 'lap;
            }
            let need_fill = if conn.has_stream_buffered_read_data() {
                true
            } else if processed_any {
                // 進捗ありだが追加入力はまだ。drive へ戻る（fill しない）。
                continue 'lap;
            } else if streams.is_empty() && !conn.has_partial_frame() && conn.has_no_streams() {
                // 処理中のストリームも分割フレームの続きも無い＝次の要求を待っているだけ（本文を溜めている
                // 途中のストリームがあればここに来ない。B-274）。
                // アイドルタイムアウト（B-119: 以前は無期限に待っていた）と graceful shutdown
                // （F-187: `expire_idle_timeouts` で即座に満了）で GOAWAY を送って閉じる。
                match timeout_idle(
                    IDLE_TIMEOUT,
                    true,
                    h2_select_readable_or_notify(conn.raw_fd(), &notify),
                )
                .await
                {
                    Ok(readable) => readable,
                    Err(_) => {
                        conn.close_with_goaway(http2::Http2ErrorCode::NoError, b"")
                            .await;
                        break 'lap;
                    }
                }
            } else {
                // 処理中のストリームがある: 可読 or notify を待つ。可読なら fill する。
                // 見回りは受信中のストリームか、応答をフロー制御で送れないストリーム（B-487）があるときだけ
                // （応答を返しているだけならタイマーを張らない）
                if recv_sweep.is_none()
                    && (drive_scratch.send_blocked || conn.has_receiving_streams())
                {
                    recv_sweep.set(Some(crate::runtime::time::Sleep::tick(
                        H2_RECV_SWEEP_INTERVAL,
                    )));
                }
                let sweep = recv_sweep.as_mut().as_pin_mut();
                let wake = if drive_scratch.pulls.is_empty() {
                    h2_select_readable_notify_or_sweep(conn.raw_fd(), &notify, sweep).await
                } else {
                    #[cfg(veil_rt_uring)]
                    if conn.reads_may_complete_inline() {
                        pull::yield_for_completions(&mut drive_scratch).await;
                    }
                    let kept = &mut kept_readable;
                    pull::select_keeping_readable(conn.raw_fd(), &notify, sweep, kept).await
                };
                match wake {
                    H2Wake::Readable => true,
                    H2Wake::Notify => false,
                    H2Wake::Sweep => {
                        recv_sweep.set(None);
                        h2_reset_stalled_streams(
                            conn,
                            &mut streams,
                            &mut stalled,
                            &mut drive_scratch,
                        )
                        .await?;
                        continue 'lap;
                    }
                }
            };

            if need_fill {
                kept_readable = None;
                // B-769: 平文の出ない TLS のレコードだけなら、次の平文を待たずに `WouldBlock` で戻る（応答を送れるように）
                match conn.fill_read_buf_ready().await {
                    Ok(_) => {}
                    Err(Http2Error::ConnectionClosed) => break 'lap,
                    Err(Http2Error::Io(ref e)) if e.kind() == io::ErrorKind::WouldBlock => {
                        // 平文が出ていないのでストリームの状態は変わっていない: 1〜3 を通らずに待ちへ戻る
                        if conn.reads_may_complete_inline() {
                            quiet_reads = quiet_reads.wrapping_add(1);
                            if !quiet_reads.is_multiple_of(http2::QUIET_READS_PER_LAP) {
                                continue 'wait;
                            }
                        }
                    }
                    Err(Http2Error::Io(ref e)) if is_connection_closed_error(e) => {
                        debug!(
                            "[HTTP/2] Connection closed by client (expected): {} (client: {})",
                            e,
                            client.ip()
                        );
                        break 'lap;
                    }
                    Err(e) => {
                        let _ = conn
                            .send_goaway(e.error_code(), e.to_string().as_bytes())
                            .await;
                        return Err(e);
                    }
                }
            }
            break;
        }
    }

    Ok(())
}

/// per-stream タスクからメインループへ送るレスポンス断片（F-116）。
///
/// ボディ終端は **送信端（[`crate::stream_channel::Sender`]）の drop** で表す
/// （メインループは EOF を検出して END_STREAM を送出する）。HPACK エンコードは
/// 接続状態を進めるため、[`H2RespMsg::Head`]/[`H2RespMsg::Trailers`] のエンコードは
/// **メインループが送信順に**行う（タスクは名前/値ペアのまま渡す）。
#[cfg(feature = "http2")]
pub(crate) enum H2RespMsg {
    /// レスポンス head（ステータス + ヘッダ）。最初に 1 回だけ送られる。
    ///
    /// F-166/F-165(B-2/A4): ヘッダは `Vec<(Bytes, Bytes)>`。`Bytes` は
    /// `AsRef<[u8]>` を実装し `send_headers_buffered_end` は既にジェネリクス化済みのため
    /// 送信側は無改修。定数ヘッダ（server/alt-svc）は `Bytes::from_static`/参照カウント
    /// clone で構築でき、`h2_proxy_h2c` はバックエンド応答の `Bytes` をムーブするだけで
    /// 済み、従来の `(k.clone(), v.clone())` ディープコピーが消える。
    Head {
        status: u16,
        headers: Vec<(Bytes, Bytes)>,
        end_stream: bool,
    },
    /// レスポンスボディ断片（ゼロコピー）。
    Body(Bytes),
    /// 本文は接続のループが引き取る（head の後に 1 回。大きいファイルの静的配信。F-408）。この後の本文は [`H2RespMsg::Unit`]
    Pull(std::rc::Rc<pull::PullGate>),
    /// 許し 1 回の分の本文（`Pull` の後。許しと同じ長さ）
    Unit(Bytes),
    /// gRPC トレイラー等（END_STREAM 付き HEADERS）。gRPC 経路でのみ生成・送出する。
    #[cfg(feature = "grpc")]
    Trailers(Vec<(Bytes, Bytes)>),
    /// ハンドラのストリーミング応答のトレーラ（全フィールドをそのまま送る。F-197）。
    #[cfg(feature = "handler")]
    HandlerTrailers(Vec<(Bytes, Bytes)>),
    /// head 送出後のバックエンドエラー等でストリームをリセットする（RST_STREAM エラーコード）。
    Reset(u32),
    /// 処理せずに断る（まだなら GOAWAY を送ってから、RST_STREAM(REFUSED_STREAM)。[`H2Service::admit`]）
    #[cfg(feature = "mesh")]
    Refuse,
    /// 応答をフロー制御で送れない状態が続いたらリセットするまでの秒数を変える（head の前に送る。既定は
    /// `WRITE_TIMEOUT`。`buffering = "full"` の応答は `client_write_timeout_secs`。HTTP/1.1 と同じ。B-487）
    SendTimeout(u32),
}

/// per-stream リクエストタスクへ conn 非依存で引き渡すリクエスト情報（F-116）。
#[cfg(feature = "http2")]
pub(crate) struct H2RequestCtx {
    /// デコーダのアリーナ由来 `Bytes`（参照カウント clone のみ、R2/F-165）。
    pub(crate) method: Bytes,
    pub(crate) path: Bytes,
    /// `:authority`（無ければ host ヘッダー、いずれも無ければ空）。
    pub(crate) authority: Bytes,
    /// `:protocol`（拡張 CONNECT のときだけ `Some`。F-288）
    pub(crate) protocol: Option<Bytes>,
    /// 疑似ヘッダー `:method`/`:path`/`:authority` を除いたヘッダー（`:scheme` 等の残余含む）。
    pub(crate) headers: Vec<crate::http2::hpack::HeaderField>,
    /// 要求ヘッダの大きさ（復号した後の名前と値の合計。擬似ヘッダを含む）と、擬似ヘッダを除く数（B-482）
    pub(crate) header_size: usize,
    pub(crate) header_count: usize,
    /// 完了済みリクエストボディ（バッファ経路。ストリーミング経路では空）。
    pub(crate) body: Bytes,
    /// リクエストトレイラー（gRPC 等。通常のリクエストでは空、F-133）。wasm feature
    /// 無効時は誰も読まないためフィールド自体を無くす（dead_code 回避）。
    #[cfg(feature = "wasm")]
    trailers: Vec<crate::http2::hpack::HeaderField>,
    /// 下流の接続のクライアント。接続あたり 1 回だけ確保して `Rc::clone`（参照カウント +1）で使い回す（F-162・B-562）。
    pub(crate) client: std::rc::Rc<H2Client>,
    /// 平文リスナーの `enable_secure_redirect`（F-200）。`Some(port)` なら要求を https の `port` へ 301 で返す（F-260）。
    pub(crate) redirect_https: Option<u16>,
    /// TLS（ALPN の h2）の接続か。平文の h2c・メッシュは false（B-204。ハンドラの `Request::is_tls`）。
    #[cfg(feature = "handler")]
    pub(crate) tls: bool,
    pub(crate) start: Instant,
    /// 本文を待たずに中継を始める要求（ストリーミング）の、下見（`H2Service::streaming_plan`）が選んで検査した
    /// ルート。本番はこのルートで中継し、経路を解決し直さない（B-550）。溜める要求・トンネル・メッシュは `None`
    pub(crate) route: Option<crate::l7::RouteMatch>,
    /// 下見の `[route.security]` の検査で断った要求（`Some` は断った理由）。要求のタスクは本文を待たずにその応答を
    /// 返す（溜める経路へ回して検査し直すと、レート制限を 1 要求で 2 回数えていた。B-552）。`route` は `None`
    pub(crate) denied: Option<SecurityCheckResult>,
}

/// メインループ側のストリーム状態（F-116）。
#[cfg(feature = "http2")]
pub(super) struct H2ActiveStream {
    /// レスポンス断片の受信端。
    resp_rx: crate::stream_channel::Receiver<H2RespMsg>,
    /// リクエストボディ断片の送信端（ストリーミング経路のみ。EOF で None）。
    req_tx: Option<crate::stream_channel::Sender<Bytes>>,
    /// req チャネルへ未投入のボディ（満杯時の溢れ）。
    req_pending: std::collections::VecDeque<Bytes>,
    /// リクエスト方向ストリーミング対象か。
    req_streaming: bool,
    /// クライアント END_STREAM 受信済み。
    req_eof: bool,
    /// `req_pending` に溜まっているバイト数（受信のクレジットをまだ返していない分。B-1038）。
    req_held: usize,
    /// リクエストボディ上限（`u64::MAX` = 無制限）。
    max_request_body: u64,
    /// HEADERS 送出済み。
    head_sent: bool,
    /// END_STREAM 送出済み（レスポンス完了）。
    end_sent: bool,
    /// フロー制御ウィンドウ待ちの未送信ボディ残 `(buf, 送信済みオフセット)`。
    pending_body: Option<(Bytes, usize)>,
    /// `pending_body` を送り切ったら END_STREAM を付けて終える（応答の最後の断片だった）。
    end_with_pending: bool,
    /// 最後の断片かを見るために先読みしたメッセージ（次の周回で最初に処理する）。
    peeked: Option<H2RespMsg>,
    /// HEAD の要求（HEADERS に END_STREAM を付け、本文は送らない。どの経路の応答でも。B-266）。
    head_req: bool,
    /// 応答をフロー制御で送れない状態（`pending_body`）の見張り（B-487）。
    send_watch: crate::l7::SendStallWatch,
    /// 本文を接続のループが引き取るストリームの口（大きいファイルの静的配信だけ。F-408）
    pull: Option<std::rc::Rc<pull::PullGate>>,
}

/// per-stream リクエストタスクのスポーナ型（F-46: 型付きタスクプールで Box 確保を回避）。
#[cfg(feature = "http2")]
pub(super) type H2TaskSpawner = std::rc::Rc<
    dyn Fn(
        H2RequestCtx,
        Option<crate::stream_channel::Receiver<Bytes>>,
        crate::stream_channel::Sender<H2RespMsg>,
        crate::stream_channel::Notify,
    ),
>;

/// HTTP/2 ワーカースレッド用の per-stream タスクスポーナを作成する。
///
/// F-158（A-1'）: `pool.spawn()` ではなく `pool.spawn_inline_with()` を使う。タスク本体
/// （`h2_request_task`）が実際に pend する await を 1 つも持たない場合（静的キャッシュヒット等）、
/// その場でタスク自身の実 Waker で 1 回 poll し、`Poll::Ready` まで進めばエグゼキュータへ
/// 一切登録しない。これにより「spawn → メインループへ戻る → 1 周回後にエグゼキュータがタスクを
/// 実行する」という強制往復が 1 リクエストにつき 1 回消える。`Poll::Pending` の場合は `spawn()` と
/// 全く同じ状態でエグゼキュータに残るため、戻り値（完了したか）はここでは無視してよい。
///
/// 効くのは往復の費用だけではない。フレームの束を読んでから全ストリームを spawn して後で実行すると、
/// future の状態（数 KB）を全部書き終えてからもう一度読むので、多重度が高いとキャッシュから落ちる。
/// その場で poll すれば書いた直後に走る。交互 A/B の実測:
///
/// - FreeBSD 14.3 aarch64（kqueue）: 3B レスポンスで中央値 **+27.3%**、54KB は +0.8%（F-158）。
/// - Linux x86_64（io_uring）: gRPC c256 m100 で 2 倍、h2 GET で 2.3 倍。命令数は変わらずサイクルが
///   半分以下になる（F-300）。
///
/// io_uring では F-158 の時点では −4.6% だったので reactor 専用にしていたが、それは SQE を操作ごとに
/// 提出していた頃の値で、提出を park へまとめた F-300 で前提が変わった。
#[cfg(feature = "http2")]
pub(super) fn h2_task_spawner() -> H2TaskSpawner {
    let pool = crate::runtime::TaskPool::new();
    std::rc::Rc::new(move |ctx, req_rx, resp_tx, notify| {
        // future をプールのスロットの中で作る（値で受け渡すと要求ごとに数 KB の memcpy。B-240）
        let _ = pool.spawn_inline_with(|| h2_request_task(ctx, req_rx, resp_tx, notify));
    })
}

/// `write_buf` がこのサイズを超えたら drive 中に明示フラッシュする（F-116）。
#[cfg(feature = "http2")]
pub(super) const WRITE_BUF_FLUSH_THRESHOLD: usize = 128 * 1024;
/// レスポンスチャネル容量（HTTP/3 と同水準）。
#[cfg(feature = "http2")]
pub(super) const H2_RESP_CHANNEL_CAP: usize = 4;
/// リクエストボディチャネル容量。
#[cfg(feature = "http2")]
pub(super) const H2_REQ_CHANNEL_CAP: usize = 4;

/// [`h2_push_pending`]: 保留中の断片がこの数に達するまでは、小さい DATA もまとめずにそのまま積む。
#[cfg(feature = "http2")]
const REQ_PENDING_COMPACT: usize = 64;
/// [`h2_push_pending`]: これより小さい DATA だけをまとめる。
#[cfg(feature = "http2")]
const REQ_PENDING_SMALL: usize = 1024;
/// [`h2_push_pending`]: まとめた断片の大きさの上限。
#[cfg(feature = "http2")]
const REQ_PENDING_MERGED: usize = 4 * 1024;

/// 受けた DATA を `req_pending` へ積む（受信フレームの所有バッファをそのまま `Bytes` にする。ゼロコピー）。
///
/// 受け手が遅くて断片が [`REQ_PENDING_COMPACT`] 個溜まっていれば、小さい DATA は直前の断片の後ろへ写す。ウィンドウは
/// 本文のバイト数しか抑えないので、1 バイトの DATA を大量に送られると、1 バイトごとに `Bytes` とその確保を溜めていた
/// （B-1038。上流の応答の側は B-790）。隣り合う断片は合わせて [`REQ_PENDING_SMALL`] 以上になるので、列は
/// [`REQ_PENDING_COMPACT`] + 2 × ウィンドウ / [`REQ_PENDING_SMALL`] 個まで。
#[cfg(feature = "http2")]
#[inline]
fn h2_push_pending(pending: &mut std::collections::VecDeque<Bytes>, data: Vec<u8>) {
    if pending.len() >= REQ_PENDING_COMPACT && data.len() < REQ_PENDING_SMALL {
        if let Some(tail) = pending.back_mut() {
            if tail.len() + data.len() <= REQ_PENDING_MERGED {
                let mut merged = std::mem::take(tail)
                    .try_into_mut()
                    .unwrap_or_else(|shared| BytesMut::from(&shared[..]));
                merged.extend_from_slice(&data);
                *tail = merged.freeze();
                return;
            }
        }
    }
    pending.push_back(Bytes::from(data));
}

/// ストリームを表から外し（チャネルが落ちてタスクが止まる）、溜まっていた要求の本文の分の受信のクレジットを接続へ返す
/// （返さないと接続のウィンドウが減ったまま戻らず、いずれ同じ接続の全ストリームが止まる。B-1038）。
///
/// WINDOW_UPDATE は `write_buf` へ積むだけなので、続けて `process_frame` などを呼ぶ前に `flush_write_buf` を呼ぶ。
#[cfg(feature = "http2")]
fn h2_remove_stream<S>(
    conn: &mut http2::Http2Connection<S>,
    streams: &mut http2::stream::StreamIdMap<H2ActiveStream>,
    stream_id: u32,
) where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    if let Some(st) = streams.remove(&stream_id) {
        if st.req_streaming {
            conn.replenish_recv_window(stream_id, st.req_held, 0);
        }
    }
}

/// HEADERS 完了時（`ProcessedRequest`）にストリームタスクを起動する（F-116）。
///
/// `body_pending=false` は END_STREAM 済み（バッファ経路）。`body_pending=true` は
/// ボディ継続で、ストリーミング適格ならリクエストボディチャネル付きで起動する。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) fn h2_spawn_for_request<S, V>(
    conn: &mut http2::Http2Connection<S>,
    stream_id: u32,
    body_pending: bool,
    streams: &mut http2::stream::StreamIdMap<H2ActiveStream>,
    notify: &crate::stream_channel::Notify,
    svc: &V,
    client: &std::rc::Rc<H2Client>,
    connection_metric: &mut ActiveConnectionMetric,
    redirect_https: Option<u16>,
) where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
    V: H2Service,
{
    // 既にタスク起動済みのストリーム（body_pending の二重通知）はスキップ。
    if streams.contains_key(&stream_id) {
        return;
    }

    // ストリーミング適格判定 + リクエストボディ上限をルーティング 1 回で取得する
    // （適格判定と上限取得で find_backend_unified を二重実行しない）。ストリーミングにするなら、そのとき選んで
    // 検査したルートを要求のタスクへ渡す（本番は解決し直さない。B-550）。
    // リダイレクトだけを返す接続（F-200）は本文を読む必要が無いのでストリーミングにしない。
    let tunnel = body_pending && conn.get_stream(stream_id).is_some_and(|s| s.tunnel);
    // F-298: 本文が続く 1 つの DATA で全量届いている（unary の gRPC 等）。流す相手を作らずに、END_STREAM で
    // 溜める経路として起動する（ルートの解決・チャネル 2 本・本文の中継のタスク切り替えが要求ごとに消える）
    if body_pending
        && !tunnel
        && svc.buffers_complete_body()
        && conn.next_buffered_frame_ends_stream(stream_id)
    {
        return;
    }
    let (plan, route, denied) = if body_pending && redirect_https.is_none() && !tunnel {
        let plan = svc.streaming_plan(conn, stream_id, client.ip(), client.peer);
        if plan.body_timeout_secs > 0 {
            conn.set_stream_recv_timeout(stream_id, plan.body_timeout_secs);
        }
        (plan.streaming, plan.route, plan.denied)
    } else {
        (None, None, None)
    };
    // F-288: 拡張 CONNECT のトンネルは本文（トンネルのバイト列）を常にチャネルで流す。上限・受信の打ち切りは
    // 掛けない（トンネルのアイドルは中継のタスクが `websocket_idle_timeout_secs` で切る）
    let plan = if tunnel { Some(0) } else { plan };
    let streaming = plan.is_some();
    if body_pending && !streaming {
        // 非適格: 何もしない。DATA は process_frame が request_body へ蓄積し、
        // END_STREAM 受信時に body_pending=false の ProcessedRequest で本関数が再度呼ばれる。
        return;
    }
    let parts = match conn.take_request_parts(stream_id) {
        Some(p) => p,
        None => return,
    };

    // authority（host フォールバック）を解決。
    let authority = parts.authority.clone().unwrap_or_else(|| {
        parts
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"host"))
            .map(|h| h.value.clone())
            .unwrap_or_default()
    });

    // メトリクスのラベルが要るのは接続の最初の要求だけ（ストリームごとに UTF-8 を検査しない。h1 と同じ。F-323）
    if connection_metric.wants_host() {
        if let Ok(host_str) = std::str::from_utf8(&authority) {
            connection_metric.set_host(host_str);
        } else {
            connection_metric.set_host("unknown");
        }
    }

    let head_req = parts.method.as_ref() == b"HEAD";
    let ctx = H2RequestCtx {
        method: parts.method,
        path: parts.path,
        authority,
        protocol: parts.protocol,
        headers: parts.headers,
        header_size: parts.header_size,
        header_count: parts.header_count,
        body: parts.body.freeze(),
        #[cfg(feature = "wasm")]
        trailers: parts.trailers,
        client: std::rc::Rc::clone(client),
        redirect_https,
        #[cfg(feature = "handler")]
        tls: svc.tls(),
        // アクセスログ・メトリクスが無効なら時刻を読まない（ストリームごとの固定費）。
        start: crate::logging::request_start_instant(),
        route,
        denied,
    };

    let (resp_tx, resp_rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
    let (req_tx, req_rx, max_request_body) = if let Some(limit) = plan {
        let (tx, rx) = crate::stream_channel::channel::<Bytes>(H2_REQ_CHANNEL_CAP);
        (Some(tx), Some(rx), if limit > 0 { limit } else { u64::MAX })
    } else {
        (None, None, 0)
    };

    // A-1': spawner はタスクをその場で 1 回 poll するため、この呼び出し自体が
    // `h2_request_task` を完了まで（ペンドせずに済む限り）その場で実行する可能性がある。
    // つまりタスクが Head/Body を `resp_tx` へ送出し終えるのが、`streams.insert` より
    // **前**になり得る。これは安全: `resp_rx`（受信端）はこの関数のローカル変数として
    // 保持したままであり、他のタスク/コネクションが同時に読み出すことは無い
    // （thread-per-core・単一スレッドのため、この関数呼び出し自体が他コードと
    // 競合しない）。`streams.insert` はこの直後に行われ、以降 `drive_h2_streams` が
    // `resp_rx.try_recv()` でチャネルに既に積まれたメッセージを回収する。チャネルは
    // 容量 `H2_RESP_CHANNEL_CAP`（4）の有界チャネルであり、それを超える送出は
    // タスク側が Pending で止まる（= 通常の spawn 経路にフォールバックする）ため、
    // 送出順序を先取りしても取りこぼしは発生しない。
    //
    // B-1251: 断るストリームも表には入れる（届いている本文を捨ててウィンドウを返し、`drive_h2_streams` が断りを送る）
    #[cfg(feature = "mesh")]
    let admitted = svc.admit() || {
        conn.refuse_from(stream_id);
        let _ = resp_tx.try_send(H2RespMsg::Refuse);
        false
    };
    #[cfg(not(feature = "mesh"))]
    let admitted = true;
    if admitted {
        svc.spawn(ctx, req_rx, resp_tx, notify.clone());
    }

    streams.insert(
        stream_id,
        H2ActiveStream {
            resp_rx,
            req_tx,
            req_pending: std::collections::VecDeque::new(),
            req_streaming: streaming,
            req_eof: false,
            req_held: 0,
            max_request_body,
            head_sent: false,
            end_sent: false,
            pending_body: None,
            end_with_pending: false,
            peeked: None,
            head_req,
            // B-487: WebSocket のトンネルも見張る（HTTP/1.1 の中継の書き込みの時間切れと同じ）
            send_watch: crate::l7::SendStallWatch::new(),
            pull: None,
        },
    );
}

/// 2 つの Future（ソケット可読 / notify）を自前 `poll_fn` で race する（futures 依存を増やさない）。
///
/// 戻り値 `true` = 可読、`false` = notify。両 Future ともキャンセル安全
/// （`wait_readable_fd` は POLL_ADD、`notify.wait` はフラグ待ち）。
#[cfg(feature = "http2")]
pub(super) async fn h2_select_readable_or_notify(
    fd: RawFd,
    notify: &crate::stream_channel::Notify,
) -> bool {
    use std::future::poll_fn;
    use std::future::Future;
    use std::task::Poll;

    let readable = crate::runtime::tcp::wait_readable_fd(fd);
    let wait = notify.wait();
    let mut readable = std::pin::pin!(readable);
    let mut wait = std::pin::pin!(wait);
    poll_fn(move |cx| {
        if readable.as_mut().poll(cx).is_ready() {
            return Poll::Ready(true);
        }
        if wait.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
        }
        Poll::Pending
    })
    .await
}

/// 要求の受信が止まったストリームを見回る間隔（B-274・B-276。打ち切りの秒数はこの粒度）。
#[cfg(feature = "http2")]
const H2_RECV_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// [`h2_select_readable_notify_or_sweep`] の起床理由。
#[cfg(feature = "http2")]
pub(super) enum H2Wake {
    Readable,
    Notify,
    Sweep,
}

/// [`h2_select_readable_or_notify`] に、受信の見回りのタイマー（`sweep`）を足したもの。
#[cfg(feature = "http2")]
pub(super) async fn h2_select_readable_notify_or_sweep(
    fd: RawFd,
    notify: &crate::stream_channel::Notify,
    mut sweep: Option<std::pin::Pin<&mut crate::runtime::time::Sleep>>,
) -> H2Wake {
    use std::future::poll_fn;
    use std::future::Future;
    use std::task::Poll;

    let readable = crate::runtime::tcp::wait_readable_fd(fd);
    let wait = notify.wait();
    let mut readable = std::pin::pin!(readable);
    let mut wait = std::pin::pin!(wait);
    poll_fn(move |cx| {
        if readable.as_mut().poll(cx).is_ready() {
            return Poll::Ready(H2Wake::Readable);
        }
        if wait.as_mut().poll(cx).is_ready() {
            return Poll::Ready(H2Wake::Notify);
        }
        if let Some(s) = sweep.as_mut() {
            if s.as_mut().poll(cx).is_ready() {
                return Poll::Ready(H2Wake::Sweep);
            }
        }
        Poll::Pending
    })
    .await
}

/// 要求の受信が止まったストリームと、応答をフロー制御で送れない状態が続いたストリームを
/// RST_STREAM(CANCEL) で打ち切る（B-274・B-276・B-487）。接続の見回り（1 秒ごと）から呼ぶ。
///
/// 受信: 応答を送り始めたストリーム（gRPC の双方向等。要求の続きを待つのはアプリケーションの都合）と、
/// こちらが本文を上流へ渡し切れずに受信を止めている（バックプレッシャ）ストリームは打ち切らない。
/// 打ち切ったストリーミングの要求は送信端を `finish` せずに捨てるので、上流へは途中で切れた本文として
/// 伝わる（B-277）。
///
/// 送信（`send_blocked` が立っているときだけ見る）: クライアントが WINDOW_UPDATE を送らず、`pending_body`（本文を引き取る
/// ストリームは、出せない許し）が
/// [`crate::l7::SendStallWatch`] の秒数を超えて進まないストリーム。自分のウィンドウは残っていて接続のウィンドウを
/// 待つストリームは、接続がほかのストリームで進んでいるか、大きい静的配信が接続のウィンドウを取り分けていれば（クライアントは
/// 開けている）止まっていない。取り分けたままほかの応答を待たせている静的配信は、同じ秒数を超えて進まなければ（遅い
/// ディスク）打ち切り、取り分けを返させる。ストリームの表から外すと応答の受信端が閉じ、タスクは上流の接続を放す。
/// `send_blocked` は見回りのたびに数え直す。
#[cfg(feature = "http2")]
async fn h2_reset_stalled_streams<S>(
    conn: &mut http2::Http2Connection<S>,
    streams: &mut http2::stream::StreamIdMap<H2ActiveStream>,
    stalled: &mut Vec<u32>,
    scratch: &mut H2DriveScratch,
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    stalled.clear();
    conn.collect_stalled_receiving_streams(stalled);
    if !stalled.is_empty() {
        h2_reset_recv_stalled(conn, streams, stalled).await?;
    }
    if !scratch.send_blocked {
        return Ok(());
    }
    let conn_progress = scratch.conn_sent != scratch.conn_sent_mark;
    scratch.conn_sent_mark = scratch.conn_sent;
    stalled.clear();
    let mut still_blocked = false;
    let conn_window = pull::window_with_held(conn, &scratch.pulls);
    let held = conn_window > i64::from(conn.conn_send_window());
    // 取り分けのせいで、接続のウィンドウを待つ応答がある
    let held_off = held
        && conn.conn_send_window() <= 0
        && streams
            .iter()
            .any(|(&id, st)| st.pending_body.is_some() && conn.stream_send_window(id) > 0);
    for (&id, st) in streams.iter_mut() {
        let holds = held_off && st.pull.as_ref().is_some_and(|g| g.holds_window());
        if !holds
            && st.pending_body.is_none()
            && !pull::window_blocked(conn, conn_window, id, &st.pull)
        {
            st.send_watch.clear();
            continue;
        }
        still_blocked = true;
        let waits_conn = !holds && conn.stream_send_window(id) > 0;
        if st
            .send_watch
            .stalled_tick(waits_conn && (conn_progress || held))
        {
            stalled.push(id);
        }
    }
    scratch.send_blocked = still_blocked;
    if stalled.is_empty() {
        return Ok(());
    }
    // send_rst_stream は write_all（write_buf が空の前提）
    conn.flush_write_buf().await?;
    for &id in stalled.iter() {
        debug!(
            "[HTTP/2] Response stalled by flow control on stream {}; resetting",
            id
        );
        conn.send_rst_stream(id, http2::Http2ErrorCode::Cancel)
            .await?;
        h2_remove_stream(conn, streams, id);
        conn.flush_write_buf().await?;
    }
    Ok(())
}

/// [`h2_reset_stalled_streams`] の受信の分（`stalled` は要求の受信が止まったストリーム）。
#[cfg(feature = "http2")]
async fn h2_reset_recv_stalled<S>(
    conn: &mut http2::Http2Connection<S>,
    streams: &mut http2::stream::StreamIdMap<H2ActiveStream>,
    stalled: &[u32],
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    // send_rst_stream は write_all（write_buf が空の前提）
    conn.flush_write_buf().await?;
    for &id in stalled.iter() {
        if let Some(st) = streams.get(&id) {
            let stopped = st.req_tx.as_ref().is_some_and(|tx| tx.receiver_stopped());
            if st.head_sent || stopped || (st.req_streaming && !st.req_pending.is_empty()) {
                conn.touch_stream(id);
                continue;
            }
        }
        // ほかのストリームに溜まっている本文で接続の受信ウィンドウが尽きていて、送りたくても送れない
        if conn.body_waits_for_connection_window(id) {
            conn.touch_stream(id);
            continue;
        }
        debug!("[HTTP/2] Request body stalled on stream {}; resetting", id);
        conn.send_rst_stream(id, http2::Http2ErrorCode::Cancel)
            .await?;
        h2_remove_stream(conn, streams, id);
        conn.flush_write_buf().await?;
    }
    Ok(())
}

/// `drive_h2_streams` の走査用バッファ（コネクションごと）。
#[cfg(feature = "http2")]
#[derive(Default)]
pub(super) struct H2DriveScratch {
    ids: Vec<u32>,
    done: Vec<u32>,
    /// 応答をフロー制御で送れないストリームがある（送信の止まりの見回りを張る。B-487）
    send_blocked: bool,
    /// 接続で送った DATA のバイト数と、前回の送信の止まりの見回りで見た値（B-487）
    conn_sent: u64,
    conn_sent_mark: u64,
    /// 本文を引き取るストリーム（待った順。[`pull::grant`]）
    pulls: pull::Pulls,
    /// 前に譲った時の `conn_sent`（[`pull::yield_for_completions`]）
    #[cfg(veil_rt_uring)]
    pull_yield_mark: u64,
}

/// 本文が `max_request_body_size` を超えた要求へ、メインループから 413 を返す（応答をまだ始めていないストリームだけ。
/// B-554）。応答は下見の断り（`h2_emit_error`）と同じ（ステータス・本文・`server`）。本文を END_STREAM まで積めたら
/// `true`（呼び出し側が RST_STREAM(NO_ERROR) を続ける）。送信のウィンドウが尽きていて積み切れなければ `false`
/// （呼び出し側がリセットで打ち切る）。上限を超えた要求だけが通る（確保は見出しの符号化の分だけ）。
///
/// 送り出したら、ステータスと積めた本文の長さを `resp_rx`（要求のタスクとのチャネル）に記す。タスクが終わるときに
/// アクセスログ・メトリクスへ記録する（B-586）
#[cfg(feature = "http2")]
async fn h2_send_too_large<S>(
    conn: &mut http2::Http2Connection<S>,
    stream_id: u32,
    resp_rx: &crate::stream_channel::Receiver<H2RespMsg>,
) -> Result<bool, http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    let check = SecurityCheckResult::RequestTooLarge;
    let msg = check.message();
    // Guard は `.await` をまたいで持たない（値の写しだけ取る。`match` の終わりで落ちる）
    let server: [(Bytes, Bytes); 1];
    let headers: &[(Bytes, Bytes)] = match get_server_header_guard() {
        Some(g) => {
            server = [(Bytes::from_static(b"server"), g.value_bytes())];
            &server
        }
        None => &[],
    };
    conn.send_headers_buffered_end(stream_id, check.status_code(), headers, false)
        .await?;
    let queued = conn.queue_data_frames(stream_id, msg, true)?;
    conn.flush_write_buf().await?;
    // 本文を積み切れずにリセットで打ち切るときも、クライアントが受けたステータスは 413
    resp_rx.set_answered(check.status_code(), queued);
    Ok(queued == msg.len())
}

/// 全ストリームのレスポンスを 1 回駆動する（F-116）。
///
/// 各ストリームで pending_body 再送 → resp_rx を try_recv して
/// HEADERS/DATA/Trailers/Reset を送出。ウィンドウ枯渇時は pending_body へ保留。
/// チャネル EOF（sender drop）+ 未完了なら空 END_STREAM DATA でクリーンに閉じる。
#[cfg(feature = "http2")]
pub(super) async fn drive_h2_streams<S>(
    conn: &mut http2::Http2Connection<S>,
    streams: &mut http2::stream::StreamIdMap<H2ActiveStream>,
    scratch: &mut H2DriveScratch,
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    use crate::stream_channel::{TryRecv, TrySendError};

    // ストリーム ID の走査用バッファ（F-157）。毎イテレーションの
    // `collect::<Vec<u32>>()` によるヒープ確保を消すため、呼び出し元
    // （`handle_http2_requests`）が持つ**コネクションごと**のバッファを借りて再利用する。
    //
    // スレッドローカルにしてはならない: このループは `.await` をまたぐため、
    // 同一スレッド上の別コネクションの `drive_h2_streams` が割り込んで
    // 同じバッファを `clear()` し、走査中の ID 列を壊す。
    let H2DriveScratch {
        ids: stream_ids,
        done,
        send_blocked,
        conn_sent,
        pulls,
        ..
    } = scratch;
    done.clear();
    stream_ids.clear();
    stream_ids.extend(streams.keys().copied());

    for &sid in stream_ids.iter() {
        // ストリームの表は、このループの後（`done` の処理）でだけ取り除く。ループの間は同じ
        // エントリを指し続けるので、1 回だけ引いて使い回す（`conn` とは別の借用）。
        let Some(st) = streams.get_mut(&sid) else {
            continue;
        };
        // --- リクエストボディを req チャネルへ流す（バックプレッシャ考慮） ---
        {
            let mut released = 0usize;
            let mut stopped = false;
            while st.req_tx.is_some() {
                let item = match st.req_pending.pop_front() {
                    Some(it) => it,
                    None => break,
                };
                let len = item.len();
                match st.req_tx.as_ref().unwrap().try_send(item) {
                    Ok(()) => released += len,
                    Err(TrySendError::Full(it)) => {
                        st.req_pending.push_front(it);
                        break;
                    }
                    Err(TrySendError::Closed) => {
                        // B-130: 受け手が閉じた。溜めていた本文を捨て、そのぶんのウィンドウを返す
                        st.req_pending.clear();
                        released = st.req_held;
                        // B-1047: 上流が先に応えて、中継が読むのをやめた。溜まりの分は接続へだけ返す（ストリームへも返すと、
                        // 捨てるだけの本文を応答の終わりまで送らせ、上限を超えれば応答を切る）。送信端は残し、この後に届く
                        // 分もここで捨てる
                        stopped = st.req_tx.as_ref().unwrap().receiver_stopped();
                        if stopped {
                            break;
                        }
                        st.req_tx = None;
                    }
                }
            }
            if st.req_tx.is_some() && st.req_pending.is_empty() && st.req_eof {
                // クライアント END_STREAM 済み・全量投入済み → 送信端を閉じて EOF 伝播（`finish` で正常な終わり。
                // それ以外で閉じた（リセット・切断）ものは途中で切れた終わりになる。B-187）
                if let Some(tx) = st.req_tx.take() {
                    tx.finish();
                }
            }
            // recv ウィンドウの消費連動補充（F-116 バックプレッシャ）: req チャネルへ転送
            // できた分だけクライアントへ新規クレジットを渡す。`req_pending` に残っている分まで返すと、
            // 受け手が遅い場合に `req_pending` が本文の大きさまで伸びる（B-1038）。
            if released > 0 {
                st.req_held -= released;
                if stopped {
                    conn.replenish_conn_recv_window(released);
                } else {
                    conn.replenish_recv_window(sid, released, st.req_held);
                }
            }
        }

        // --- pending_body（ウィンドウ待ち残）を先に再送 ---
        {
            if let Some((buf, off)) = st.pending_body.take() {
                // 本体の持ち主ごと渡す（FreeBSD の平文 h2c は共有メモリの本体を sendfile(2) で送る）
                let end = st.end_with_pending;
                let queued = conn.queue_data_frames_bytes(sid, &buf.slice(off..), end)?;
                st.send_watch.sent += queued as u64;
                *conn_sent += queued as u64;
                let new_off = off + queued;
                if conn.pending_write_len() > WRITE_BUF_FLUSH_THRESHOLD {
                    conn.flush_write_buf().await?;
                }
                if new_off < buf.len() {
                    // まだウィンドウ不足 → 再保留してこのストリームは以降スキップ。
                    st.pending_body = Some((buf, new_off));
                    *send_blocked = true;
                    continue;
                }
                if let Some(gate) = &st.pull {
                    gate.unit_queued(buf);
                }
                if end {
                    // 最後の断片を送り切った（END_STREAM はその DATA フレームに付けた）
                    st.end_sent = true;
                    done.push(sid);
                    continue;
                }
            }
        }

        // --- resp_rx を送出可能な限りドレイン ---
        loop {
            let recv = match st.peeked.take() {
                Some(m) => TryRecv::Item(m),
                None => st.resp_rx.try_recv(),
            };
            let msg = match recv {
                TryRecv::Item(m) => m,
                TryRecv::Empty => break,
                TryRecv::Closed => {
                    if st.head_sent && !st.end_sent {
                        // EOF: head 送出済みで END_STREAM 未送なら空 DATA で閉じる。
                        conn.queue_data_frames(sid, &[], true)?;
                        st.end_sent = true;
                    } else if !st.head_sent {
                        // タスクが Head を送らずに終了（想定外の異常終了）: クライアントを
                        // 宙吊りにしないよう RST_STREAM で明示的に打ち切る。
                        conn.flush_write_buf().await?;
                        let _ = conn
                            .send_rst_stream(sid, http2::Http2ErrorCode::InternalError)
                            .await;
                    }
                    done.push(sid);
                    break;
                }
            };

            match msg {
                H2RespMsg::Head {
                    status,
                    headers,
                    end_stream,
                } => {
                    // F-157/A-3: `send_headers_buffered_end` は `AsRef<[u8]>` の名前/値ペア列を
                    // 直接受け付けるようジェネリクス化済みのため、`headers: Vec<(Vec<u8>, Vec<u8>)>`
                    // を `&[u8]` へ変換する中間 `Vec<(&[u8], &[u8])>` の `collect()`
                    // （1 レスポンスにつき 1 回のヒープ確保）が不要になった。
                    // HEAD は本文を送らない（RFC 9110 §9.3.2）。応答の作り手（静的配信・エラー・固定応答・
                    // プロキシ等）に関わらずここで HEADERS に END_STREAM を付けて終える（B-266）。
                    // 1xx（情報応答）の後には本当の応答が続くので終えない。
                    let end_stream = end_stream || (st.head_req && status >= 200);
                    conn.send_headers_buffered_end(sid, status, &headers, end_stream)
                        .await?;
                    st.head_sent = true;
                    st.send_watch.sent += 1;
                    if end_stream {
                        st.end_sent = true;
                        if st.head_req {
                            // 残りの断片（本文）は読まずに捨てる（送り手はチャネルが閉じて止まる）
                            done.push(sid);
                            break;
                        }
                    }
                }
                H2RespMsg::Body(bytes) => {
                    // 次のメッセージを先読みし、送り手が閉じていればこの断片が最後: END_STREAM を
                    // 最後の DATA フレームに付ける（空の DATA フレームを別に送らない。1 応答につき
                    // フレーム 1 つと、TCP のセグメント・相手の起床が 1 回減る）。
                    let last = match st.resp_rx.try_recv() {
                        TryRecv::Closed => true,
                        TryRecv::Item(m) => {
                            st.peeked = Some(m);
                            false
                        }
                        TryRecv::Empty => false,
                    };
                    let last = last && st.head_sent && !st.end_sent;
                    let queued = conn.queue_data_frames_bytes(sid, &bytes, last)?;
                    st.send_watch.sent += queued as u64;
                    *conn_sent += queued as u64;
                    if conn.pending_write_len() > WRITE_BUF_FLUSH_THRESHOLD {
                        conn.flush_write_buf().await?;
                    }
                    if queued < bytes.len() {
                        st.pending_body = Some((bytes, queued));
                        st.end_with_pending = last;
                        *send_blocked = true;
                        break;
                    }
                    if last {
                        st.end_sent = true;
                        done.push(sid);
                        break;
                    }
                }
                H2RespMsg::Unit(bytes) => {
                    // `Body` と同じ送出。取り分けておいたウィンドウを使い、最後の 1 つかは残りで分かる
                    conn.reserve_unit(bytes.len()).await?;
                    let last = match &st.pull {
                        Some(gate) => match gate.release_window(conn) {
                            Ok(last) => last,
                            Err(e) => return Err(conn.fail(e).await),
                        },
                        None => false,
                    };
                    let queued = conn.queue_data_frames_bytes(sid, &bytes, last)?;
                    st.send_watch.sent += queued as u64;
                    *conn_sent += queued as u64;
                    if conn.pending_write_len() > WRITE_BUF_FLUSH_THRESHOLD {
                        conn.flush_write_buf().await?;
                    }
                    if queued < bytes.len() {
                        // 許しの後に SETTINGS でストリームのウィンドウが縮んだ
                        st.pending_body = Some((bytes, queued));
                        st.end_with_pending = last;
                        *send_blocked = true;
                        break;
                    }
                    if let Some(gate) = &st.pull {
                        gate.unit_queued(bytes);
                    }
                    if last {
                        st.end_sent = true;
                        done.push(sid);
                        break;
                    }
                }
                #[cfg(feature = "grpc")]
                H2RespMsg::Trailers(_trailers) => {
                    {
                        let mut grpc_status = 0u32;
                        let mut grpc_message: Option<String> = None;
                        for (name, value) in &_trailers {
                            if name.as_ref() == b"grpc-status" as &[u8] {
                                if let Ok(s) = std::str::from_utf8(value) {
                                    grpc_status = s.trim().parse().unwrap_or(0);
                                }
                            } else if name.as_ref() == b"grpc-message" as &[u8] {
                                grpc_message =
                                    std::str::from_utf8(value).ok().map(|s| s.to_string());
                            }
                        }
                        let _ = conn.queue_grpc_trailers(sid, grpc_status, grpc_message.as_deref());
                    }
                    st.head_sent = true;
                    st.end_sent = true;
                }
                #[cfg(feature = "handler")]
                H2RespMsg::HandlerTrailers(trailers) => {
                    let _ = conn.queue_trailers(sid, &trailers);
                    st.head_sent = true;
                    st.end_sent = true;
                }
                H2RespMsg::Pull(gate) => {
                    pulls.push_back((sid, std::rc::Rc::clone(&gate)));
                    st.pull = Some(gate);
                }
                H2RespMsg::SendTimeout(secs) => st.send_watch.set_secs(u64::from(secs)),
                H2RespMsg::Reset(code) => {
                    conn.flush_write_buf().await?;
                    let _ = conn
                        .send_rst_stream(sid, http2::Http2ErrorCode::from_u32(code))
                        .await;
                    st.end_sent = true;
                    done.push(sid);
                    break;
                }
                // GOAWAY が先: RST_STREAM を見たクライアントが、終わる接続でやり直さない
                #[cfg(feature = "mesh")]
                H2RespMsg::Refuse => {
                    conn.flush_write_buf().await?;
                    conn.send_goaway(http2::Http2ErrorCode::NoError, b"")
                        .await?;
                    conn.send_rst_stream(sid, http2::Http2ErrorCode::RefusedStream)
                        .await?;
                    done.push(sid);
                    break;
                }
            }
        }
    }

    for &sid in done.iter() {
        if let Some(st) = streams.remove(&sid) {
            if st.req_streaming {
                // 応答を送り終えたのに要求本文がまだ届いている（上限超過で早期に応答した等）:
                // RST_STREAM(NO_ERROR) で送信を止めてもらう（RFC 9113 §8.1）。
                if !st.req_eof && st.end_sent {
                    conn.flush_write_buf().await?;
                    let _ = conn
                        .send_rst_stream(sid, http2::Http2ErrorCode::NoError)
                        .await;
                }
                // タスクが早期終了したストリーミングストリームは req_pending が未転送のまま
                // 残り得る。そのクレジットが conn レベルに滞留しないよう補充する。
                conn.replenish_recv_window(sid, st.req_held, 0);
            }
        }
    }
    Ok(())
}

/// [`H2Service::streaming_plan`] の結果。
#[cfg(feature = "http2")]
pub(crate) struct H2StreamPlan {
    /// `Some(上限)` なら本文をチャネルで流す（0 は上限なし）。`None` は溜めてから処理する。
    pub(crate) streaming: Option<u64>,
    /// 本文の受信が止まったら打ち切るまでの秒数（ルートの `client_body_timeout_secs`。0 = 接続の既定。B-274）。
    pub(crate) body_timeout_secs: u64,
    /// ストリーミングにすると決めて検査したルート（[`H2RequestCtx::route`] へ渡し、本番はこのルートで中継する。
    /// 溜める要求と、ルートを引かずにストリーミングにするサービス〈メッシュ〉は `None`。B-550）
    pub(crate) route: Option<crate::l7::RouteMatch>,
    /// 下見の `[route.security]` の検査で断った理由（[`H2RequestCtx::denied`] へ渡す。`streaming` は `Some(0)` で、
    /// 要求のタスクが本文を待たずに断りの応答を返し、届く本文は捨てる。B-552）
    pub(crate) denied: Option<SecurityCheckResult>,
}

#[cfg(feature = "http2")]
impl H2StreamPlan {
    /// 溜めてから処理し、受信の打ち切りは接続の既定（`[http2] stream_idle_timeout_secs`）。
    pub(crate) const BUFFERED: Self = Self {
        streaming: None,
        body_timeout_secs: 0,
        route: None,
        denied: None,
    };
}

/// リクエスト方向ストリーミングの適格判定（F-32 の条件を厳密に踏襲）。
///
/// 条件: Proxy バックエンド + WASM モジュール非適用 + バッファリング非 Full（gRPC は除く）+
/// gRPC なら全サーバが HTTP/2 の上流 + セキュリティ許可。上流は選ばない（B-481）。conn は借用のみ（変更しない）。
/// 適格なら `streaming` が `Some(max_request_body)`（0 = 無制限）で、`route` が検査したルート。
/// 検査はほかの条件を全部見た後に 1 回だけ行い（溜める経路へ回す要求は検査しない。溜める経路が検査する）、断った要求は
/// `denied` に理由を入れて `streaming` を `Some(0)` にする（要求のタスクが本文を待たずに応える。B-552）。
/// `content-length` のある Proxy の要求は、宣言した長さで本文の上限も検査する（超えれば 413。B-554）。
///
/// B-550: 本番（`h2_serve_streaming`）は経路を解決し直さず、ここで検査したルートで中継する。以前は本番が解決し直して
/// いて、両者の入力の違い（下見だけ疑似ヘッダを経路の解決に渡していた）で別のルートを選ぶと、本番のルートの
/// `[route.security]` を誰も見ていなかった。経路の解決に渡すヘッダは他の経路と同じ（疑似ヘッダを除く）
#[cfg(feature = "http2")]
pub(super) fn h2_route_streaming_plan<S>(
    conn: &http2::Http2Connection<S>,
    stream_id: u32,
    client_ip: &str,
    client_socket_addr: SocketAddr,
) -> H2StreamPlan
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    let Some(stream) = conn.get_stream(stream_id) else {
        return H2StreamPlan::BUFFERED;
    };
    // B-482: 要求ヘッダの大きさ・数（`take_request_parts` と同じ数え方）
    let (header_size, header_count) =
        stream
            .request_headers
            .iter()
            .fold((0usize, 0usize), |(size, count), h| {
                (
                    size + h.name.len() + h.value.len(),
                    count + usize::from(!h.name.starts_with(b":")),
                )
            });
    // veil 全体の上限を超えた要求は、本文を待たずに要求のタスクが 431・414 で断る（溜める経路にしない）
    if crate::l7::request_header_limit_status(
        header_size,
        header_count,
        stream.path().map_or(0, |p| p.len()),
    )
    .is_some()
    {
        return H2StreamPlan {
            streaming: Some(0),
            body_timeout_secs: 0,
            route: None,
            denied: None,
        };
    }
    // F-337: method・path・authority・ヘッダはストリームから借りる（`conn` は借用のままなので関数の間ずっと借りられる。
    // 以前は要求ごとに `to_vec` 3 つと、ヘッダの `Bytes` の組の `Vec`・参照の組の `Vec` を作っていた）
    let method: &[u8] = stream.method().unwrap_or(b"GET");
    let path: &[u8] = stream.path().unwrap_or(b"/");
    let authority: &[u8] = stream
        .authority()
        .or_else(|| {
            stream
                .request_headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(b"host"))
                .map(|h| &h.value[..])
        })
        .unwrap_or(b"");

    let query_start = path.iter().position(|&b| b == b'?');
    let raw_query: &[u8] = query_start.map(|i| &path[i + 1..]).unwrap_or(b"");
    let path_wo_query = query_start.map(|i| &path[..i]).unwrap_or(path);

    // 設定は 1 回だけ読む（経路の解決にも渡す）
    let config = CURRENT_CONFIG.load();
    // メトリクスのエンドポイント（`h2_dispatch` が経路の解決より先に応える。本文の続く GET でも同じ）は溜める経路へ回す
    // （下見のルートの検査で断ると、溜める経路が返すメトリクスと違う応答になる。B-552）
    let prom = &config.prometheus_config;
    if prom.enabled && method == b"GET" && path == prom.path.as_bytes() {
        return H2StreamPlan::BUFFERED;
    }
    // B-483: 管理 API の要求（本文付きの `POST /__admin/reload` 等）は溜める経路へ回し、`h2_dispatch` が応える
    // （ストリーミングの経路は管理 API を見ずに上流へ送る）
    #[cfg(feature = "admin")]
    if crate::proxy::is_admin_request(&config.admin_config, method, path) {
        return H2StreamPlan::BUFFERED;
    }
    // B-550: 疑似ヘッダは経路の解決に渡さない（`h2_dispatch`・HTTP/1.1・HTTP/3 と同じ）
    let backend_result =
        crate::l7::with_route_headers(h2_regular_headers(&stream.request_headers), |headers_raw| {
            crate::l7::resolve_route_in(
                &config,
                authority,
                path_wo_query,
                method,
                headers_raw,
                raw_query,
                &client_socket_addr,
                false,
            )
        });
    drop(config);

    let Some(route) = backend_result else {
        return H2StreamPlan::BUFFERED;
    };
    let backend = &route.backend;
    // B-274: 本文の受信が止まったら打ち切る秒数（ルートの設定。ストリーミングかどうかによらない）
    let body_timeout_secs = backend.security().client_body_timeout_secs;
    // ストリーミングにするなら本文の上限（0 は上限なし）と、ストリーミングにすると決めたルートの検査の結果。
    // `None` は溜める経路（検査は溜める経路が 1 回だけ行う）。
    // B-552: 検査の結果に依らない判断（Wasm・キャッシュ・`buffering`・gRPC の上流）は全部、検査より前に済ませる。
    // 検査はレート制限を数えるので、検査した要求を溜める経路へ回すと、そこでもう一度数えて 1 要求で 2 回になっていた。
    // 検査を通ればストリーミング、断ればその理由を要求のタスクへ渡して本文を待たずに応える
    let planned: Option<(u64, SecurityCheckResult)> = 'plan: {
        // ストリーミング受信のハンドラ（F-197）: 本文の上限は掛けない（gRPC はメッセージ単位で検査する）。
        #[cfg(feature = "handler")]
        if let Backend::Handler(entry, sec, modules, _) = backend {
            // B-317: ストリーミングの経路は `[route.security]`（IP・メソッド・レート制限）と Proxy-Wasm の要求の
            // フェーズを通らない。HEADERS に END_STREAM を付けないだけ（gRPC の普通の呼び出し）で、バッファ経路・
            // HTTP/1.1・HTTP/3 では拒否されるハンドラのルートへ届いていた（F5・F6）。Wasm のあるルートは
            // バッファ経路へ回し、そこで検査・Wasm を通す（Proxy の分岐と同じ）
            if !entry.streaming_request || modules.as_ref().is_some_and(|m| !m.is_empty()) {
                break 'plan None;
            }
            break 'plan Some((
                0,
                check_security(sec, client_ip, method, header_size, 0, true),
            ));
        }
        let (upstream_group, security, buffering) = match backend {
            Backend::Proxy(ug, sec, _comp, buf, cache, modules) => {
                if modules
                    .as_ref()
                    .is_some_and(|m: &Arc<crate::wasm_plugin_config::ModuleList>| !m.is_empty())
                {
                    break 'plan None;
                }
                // キャッシュのあるルートのキャッシュ対象の要求は、キャッシュを引くバッファ経路へ回す（HEADERS に
                // END_STREAM を付けない GET もキャッシュを使う。F-257）
                if cache.enabled && cache.is_cacheable_method(method) {
                    break 'plan None;
                }
                // F-321・F-337: ルートの値は借りる（`route` は関数の終わりまで生きている。共有の `Arc` を複製しない）
                (ug, sec, buf)
            }
            _ => break 'plan None,
        };

        let is_grpc = stream.request_headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case(b"content-type")
                && h.value
                    .get(..16)
                    .map(|p| p.eq_ignore_ascii_case(b"application/grpc"))
                    .unwrap_or(false)
        });
        // gRPC は buffering = full をバイパスする（F-97）。
        if buffering.mode == crate::buffering::BufferingMode::Full && !is_grpc {
            break 'plan None;
        }
        // F-171: h2c 上流は多重化接続（F-174）のストリームで全二重に中継する。gRPC を HTTP/1.1
        // 上流へ送る構成は従来どおりバッファ経路（トレーラーを HTTP/1.1 で受けられない）。
        // B-481: 下見では上流を選ばない（選ぶとラウンドロビン・重み付けのカウンタが進み、`h2_serve_streaming` の選択と
        // 合わせて 1 要求で 2 つ進んでいた。2 台なら全部が同じ上流へ行く）。gRPC は、どのサーバが選ばれても HTTP/2 で
        // 中継するグループだけストリーミングにする（上流が 1 台も無いときは本番の選択が 502 を返す）
        if is_grpc && !upstream_group.all_servers_h2() {
            break 'plan None;
        }
        // B-554: 本文の長さを宣言した（`content-length` のある）要求は、その長さで本文の上限も検査する（HTTP/1.1・
        // HTTP/3 と同じ。超える要求は本文を待たずに 413 で断り、上流へつながない。以前は長さを見ずに中継を始め、上限を
        // 超えたところで RST_STREAM で切っていた）。値は接続が HEADERS を受けたときに読んだもの（本文の終わりでこの長さと
        // 照らし合わせる `Stream::content_length`。不正な値の要求は接続が断る。B-556）で、ここでヘッダを見直さない。
        // 宣言の無い要求は受け取った長さを転送の途中で数える（メインループ）
        let (declared, is_chunked) = match stream.content_length {
            Some(len) => (usize::try_from(len).unwrap_or(usize::MAX), false),
            None => (0, true),
        };
        Some((
            security.max_request_body_size as u64,
            check_security(
                security,
                client_ip,
                method,
                header_size,
                declared,
                is_chunked,
            ),
        ))
    };
    match planned {
        None => H2StreamPlan {
            streaming: None,
            body_timeout_secs,
            route: None,
            denied: None,
        },
        // B-550: ストリーミングにするときは検査したルートを本番へ渡す（`RouteMatch` を写すだけ。ワーカーの表の値は `Rc`。
        // 本番が経路を解決し直す分〈設定の読み取り・ルートのキャッシュ・条件の照合〉が要求ごとに 1 回減る）
        Some((max_body, SecurityCheckResult::Allowed)) => H2StreamPlan {
            streaming: Some(max_body),
            body_timeout_secs,
            route: Some(route),
            denied: None,
        },
        // B-552: 断った要求は本文を待たずに要求のタスクが応える（本文の上限は掛けない。届く本文は捨てる）
        Some((_, check)) => H2StreamPlan {
            streaming: Some(0),
            body_timeout_secs,
            route: None,
            denied: Some(check),
        },
    }
}

/// 下流の HTTP/2 接続のクライアント（F-162・B-562）。接続ごとに 1 回だけ確保し、ストリームの要求には `Rc::clone` で渡す。
///
/// 以前は IP の文字列（`Rc<str>`）と、その文字列から作り直した `SocketAddr`（ポートは 80 か 0）を要求ごとに別に渡していた。
#[cfg(feature = "http2")]
pub(crate) struct H2Client {
    /// クライアントの IP アドレスの文字列（ルーティング・ログ・セキュリティの検査に渡すもの）
    pub(crate) ip: crate::http_utils::IpStr,
    /// 受け付けた接続の相手のアドレス（ポートも本物。Proxy-Wasm の `source.address`・`source.port`）
    pub(crate) peer: SocketAddr,
    /// 接続のソケット（Proxy-Wasm の `destination.*` の `getsockname`。接続を終えた後は `None`）
    #[cfg(feature = "wasm")]
    fd: std::cell::Cell<Option<crate::runtime::handle::RawFd>>,
    /// 接続の両端（Proxy-Wasm の `source.*`・`destination.*`。B-562）。それを読めるモジュールのルートの要求が最初に来たときに
    /// 作る（[`Self::wasm_conn`]）
    #[cfg(feature = "wasm")]
    wasm_conn: std::cell::RefCell<Option<std::sync::Arc<crate::wasm::ConnAddrs>>>,
}

#[cfg(feature = "http2")]
impl H2Client {
    /// `client_ip` は呼び出し元が作った IP の文字列（IP の表記でなければ `peer` の IP）。`fd` は接続のソケット
    pub(crate) fn new(
        client_ip: &str,
        peer: SocketAddr,
        fd: crate::runtime::handle::RawFd,
    ) -> Self {
        #[cfg(not(feature = "wasm"))]
        let _ = fd;
        Self {
            ip: crate::http_utils::IpStr::from_ip_text(client_ip)
                .unwrap_or_else(|| crate::http_utils::IpStr::new(peer.ip())),
            peer,
            #[cfg(feature = "wasm")]
            fd: std::cell::Cell::new(Some(fd)),
            #[cfg(feature = "wasm")]
            wasm_conn: std::cell::RefCell::new(None),
        }
    }

    /// クライアントの IP アドレスの文字列
    #[inline]
    pub(crate) fn ip(&self) -> &str {
        self.ip.as_str_no_bounds_check()
    }

    /// 接続の両端（B-562）。接続の最初の要求で作り、`local` が要るのにまだ読んでいなければ（前の要求のルートのモジュールが
    /// `destination.*` を読めなかった）`getsockname` して作り直す（接続ごとに最大 1 回。接続を終えた後は自分の側が無い）。
    /// IPv4 射影のアドレスは IPv4 に、Unix ドメインソケットの接続はソケットの名前にする
    /// （[`crate::wasm::ConnAddrs::accepted`]）
    #[cfg(feature = "wasm")]
    #[inline(never)]
    pub(crate) fn wasm_conn(&self, local: bool) -> std::sync::Arc<crate::wasm::ConnAddrs> {
        let mut conn = self.wasm_conn.borrow_mut();
        match &*conn {
            Some(c) if c.local_read || !local => c.clone(),
            _ => {
                let c = std::sync::Arc::new(crate::wasm::ConnAddrs::accepted(
                    self.peer,
                    self.fd.get(),
                    local,
                ));
                *conn = Some(c.clone());
                c
            }
        }
    }
}

/// 1 つの接続の [`H2Client`]（F-162・B-562）。接続のループ（[`handle_http2_requests_with`]）を呼ぶ側が接続ごとに 1 回だけ作って
/// ループに参照で渡し、ループはストリームの要求に `Rc::clone` で渡す。これを捨てるとき（ループが返った・接続の future が
/// 捨てられた）に接続のソケットを手放させる（要求のタスクは接続より長く生き得るので、閉じた後に同じ番号で開いた別の
/// ソケットを読まない）。
///
/// 作るのと後始末をループの外に置く: ループの関数の中で作り、後始末をスコープの守り（`Drop`）で持つと、Wasm の無いルートでも
/// 接続のループのレジスタの割り当てとブロックの並びが変わり、`--profile dist` で要求あたり約 26 命令増えた（B-562）
#[cfg(feature = "http2")]
pub(crate) struct H2ClientConn(std::rc::Rc<H2Client>);

#[cfg(feature = "http2")]
impl H2ClientConn {
    /// `client_ip` は呼び出し元が作った IP の文字列（IP の表記でなければ `peer` の IP）。`fd` は接続のソケット
    pub(crate) fn new(
        client_ip: &str,
        peer: SocketAddr,
        fd: crate::runtime::handle::RawFd,
    ) -> Self {
        Self(std::rc::Rc::new(H2Client::new(client_ip, peer, fd)))
    }

    /// 接続のループに渡すクライアント
    #[inline]
    pub(crate) fn client(&self) -> &std::rc::Rc<H2Client> {
        &self.0
    }
}

#[cfg(feature = "http2")]
impl Drop for H2ClientConn {
    fn drop(&mut self) {
        #[cfg(feature = "wasm")]
        self.0.fd.set(None);
    }
}

/// per-stream リクエストタスク本体（F-116）。conn には一切触れない。
///
/// `#[inline]` は future を作る関数（引数を状態へ移すだけ）に効く。タスクのプールのスロットへ書く関数
/// （`write_empty_slot`）の中へ展開させて、future 全体を一時領域から写さずにスロットの中で作る（F-323）。
#[cfg(feature = "http2")]
#[inline]
pub(super) async fn h2_request_task(
    ctx: H2RequestCtx,
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    resp_tx: crate::stream_channel::Sender<H2RespMsg>,
    notify: crate::stream_channel::Notify,
) {
    let user_agent: Bytes = ctx
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(b"user-agent"))
        .map(|h| h.value.clone())
        .unwrap_or_default();

    let (status, resp_size, req_size) = if let Some(status) =
        crate::l7::request_header_limit_status(ctx.header_size, ctx.header_count, ctx.path.len())
    {
        // B-482: veil 全体の要求ヘッダの上限（HTTP/1.1・HTTP/3 と同じ。トンネル・ストリーミングの要求も含む。
        // 以前の HTTP/2 は 8 KB を見ず、デコーダの 16 KB を超えると接続ごと切っていた）
        let msg = crate::l7::request_header_limit_message(status);
        let (status, resp_size) = h2_emit_error(&resp_tx, &notify, status, msg).await;
        (status, resp_size, 0)
    } else if let Some(check) = ctx.denied {
        // B-552: 下見の `[route.security]` の検査で断った要求。溜める経路（`h2_dispatch`）と同じ応答を、本文を待たずに
        // 返す（検査し直さない。レート制限を 2 回数えない）。届く本文はメインループが捨てる
        let (status, resp_size) =
            h2_emit_error(&resp_tx, &notify, check.status_code(), check.message()).await;
        (status, resp_size, 0)
    } else if ctx.protocol.is_some() {
        // F-288: 拡張 CONNECT（WebSocket over HTTP/2）。通常の要求はこの分岐 1 つだけ
        h2_serve_tunnel(&ctx, req_rx, resp_tx, notify.clone()).await
    } else if let Some(rx) = req_rx {
        let done = h2_serve_streaming(&ctx, &rx, &resp_tx, &notify).await;
        // メインループが本文の上限で 413 を返していたら、クライアントが受けたのはそれ（B-586。以前は記録しなかった）。
        // タスクは本文を切られてふつう状態 0 で終わるが、上流の応答と行き違うと自分のステータスを返すことがある
        // （その応答はメインループが送らずに捨てている）ので、タスクの状態によらず先に見る。応答の大きさは
        // メインループが送る本文に積めた長さ
        match resp_tx.answered() {
            Some((status, resp_size)) => (status, resp_size, done.2),
            None => done,
        }
    } else {
        h2_serve_buffered(&ctx, &resp_tx, &notify).await
    };

    if status != 0 {
        log_access(
            &ctx.method,
            &ctx.authority,
            &ctx.path,
            &user_agent,
            req_size,
            status,
            resp_size,
            ctx.start,
            ctx.client.ip(),
            "",
        );
    }
    // resp_tx / req_rx はここで drop → メインループへ EOF 伝播。
    notify.notify();
}

/// Wasm のルートの要求の属性のうち、接続の両端（B-562）と大きさ（B-563）を、ルートのモジュールのどれかが読める群の分だけ
/// 作って置く（`h2_dispatch` の呼び出し元が、群の無いルートでは前と同じ値だけを置く。この関数はインライン化しない:
/// 呼び出し元の要求ごとの経路に、群のあるルートの組み立てを載せない）
#[cfg(all(feature = "http2", feature = "wasm"))]
#[inline(never)]
fn h2_set_wasm_request_info(
    modules_to_apply: &crate::wasm_plugin_config::WasmModules,
    ctx: &H2RequestCtx,
    attrs: u8,
) {
    use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
    use crate::wasm::{request_str, RequestStr};
    let info = crate::wasm::RequestInfo {
        authority: request_str(RequestStr::Authority, &ctx.authority, ""),
        scheme: h2_wasm_scheme(&ctx.headers),
        protocol: "HTTP/2",
        // `request.time`（F-338。アクセスログと同じ要求の開始時刻）
        start: ctx.start,
        // B-562: 受け付けた接続の相手と、接続の自分の側（接続ごとに 1 つ作ったものの参照）
        conn: if attrs & (SOURCE | DESTINATION) != 0 {
            Some(ctx.client.wasm_conn(attrs & DESTINATION != 0))
        } else {
            None
        },
        attrs,
    };
    if attrs & SIZES != 0 {
        // B-563: 復号した要求ヘッダの名前と値の長さの和（擬似ヘッダを含む。検査のために前から数えている）、`content-length`
        // （無い・読めなければ 0）と、受け終えた本文（要求ヘッダの段には見せず、本文の段・その後の段で見せる）
        let content_length = ctx
            .headers
            .iter()
            .find(|h| h.name.as_ref() == b"content-length")
            .and_then(|h| std::str::from_utf8(&h.value).ok()?.parse::<u64>().ok())
            .unwrap_or(0);
        modules_to_apply.set_request_info_and_sizes(
            info,
            crate::wasm::RequestSizes {
                header: u32::try_from(ctx.header_size).unwrap_or(u32::MAX),
                content_length,
                body: ctx.body.len() as u64,
                received: 0,
            },
        );
    } else {
        modules_to_apply.set_request_info(info);
    }
}

/// Proxy-Wasm のゲストに見せる要求の `:scheme`（B-408。`request.scheme` も同じ）。
/// 要求の `:scheme` が `http` なら `http`、それ以外（無い場合を含む）は `https`。
#[cfg(all(feature = "http2", feature = "wasm"))]
fn h2_wasm_scheme(headers: &[crate::http2::hpack::HeaderField]) -> &'static str {
    match headers.iter().find(|h| h.name.as_ref() == b":scheme") {
        Some(h) if h.value.as_ref() == b"http" => "http",
        _ => "https",
    }
}

/// 拡張 CONNECT（WebSocket over HTTP/2。F-288）の要求を [`ws_tunnel::serve`] へ渡す。
#[cfg(feature = "http2")]
async fn h2_serve_tunnel(
    ctx: &H2RequestCtx,
    req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
    resp_tx: crate::stream_channel::Sender<H2RespMsg>,
    notify: crate::stream_channel::Notify,
) -> (u16, u64, u64) {
    let mut req = ws_tunnel::TunnelRequest {
        path: ctx.path.clone(),
        authority: ctx.authority.clone(),
        protocol: ctx.protocol.clone().unwrap_or_default(),
        header_size: ctx.header_size,
        #[cfg(feature = "wasm")]
        scheme: h2_wasm_scheme(&ctx.headers),
        headers: ctx
            .headers
            .iter()
            .filter(|h| !h.name.starts_with(b":"))
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect(),
        // HTTP/2 は接続の `H2Client` のものを読む（[`ws_tunnel::TunnelRequest::client_ip`]）
        #[cfg(feature = "http3")]
        h3_client_ip: None,
        client_addr: ctx.client.peer,
        redirect_https: ctx.redirect_https,
        #[cfg(feature = "handler")]
        tls: ctx.tls,
        #[cfg(feature = "http3")]
        start: ctx.start,
    };
    ws_tunnel::serve(
        &mut req,
        req_rx,
        ws_tunnel::TunnelOut::H2 {
            tx: resp_tx,
            notify,
            client: std::rc::Rc::clone(&ctx.client),
        },
    )
    .await
}

/// レスポンスチャネルへ送り、メインループへ通知する。receiver 切断時は `Err(())`。
#[cfg(feature = "http2")]
#[inline]
pub(super) async fn h2_send(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    msg: H2RespMsg,
) -> Result<(), ()> {
    let r = resp_tx.send(msg).await.map_err(|_| ());
    notify.notify();
    r
}

/// Wasm の本文の段の後の本文が元の本文と同じか（変えなかった本文は同じ `Bytes` のまま戻るので、まず位置と長さで
/// 見る。`Bytes` の比較は全バイトを比べる。F-329）
#[cfg(feature = "wasm")]
fn same_body(a: &Bytes, b: &Bytes) -> bool {
    (a.as_ptr() == b.as_ptr() && a.len() == b.len()) || a == b
}

/// サーバー/Alt-Svc 等の共通レスポンスヘッダを所有ベクタで構築する。
///
/// F-166: 名前は静的定数（`Bytes::from_static`）、値は Guard から参照カウント
/// `clone()`（`value_bytes()`）で取得する。**リクエストごとの `Vec<u8>` 確保はゼロ**
/// （外側の `Vec` 自体は呼び出しごとに 1 回のみ確保。中身の名前/値はヒープ確保なし）。
#[cfg(feature = "http2")]
pub(super) fn h2_base_headers(add_alt_svc: bool) -> Vec<(Bytes, Bytes)> {
    // 呼び出し側はこの戻り値へさらに content-type / location / 上流ヘッダ等を push する。
    // 容量を 2 に切り詰めると **リクエストごとに 1 回 realloc** が発生する
    // （`alloc-stats` の reallocs/req が 2.31 → 3.34 に増えた形で実測された）。
    // 従来どおり 4 を確保しておく。
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(4);
    h2_push_base_headers(&mut headers, add_alt_svc);
    headers
}

/// [`h2_base_headers`] と同じヘッダを `headers` の後ろへ足す（呼び出し側が容量を決める）
#[cfg(feature = "http2")]
#[inline]
pub(super) fn h2_push_base_headers(headers: &mut Vec<(Bytes, Bytes)>, add_alt_svc: bool) {
    if let Some(ref g) = get_server_header_guard() {
        headers.push((Bytes::from_static(b"server"), g.value_bytes()));
    }
    if add_alt_svc {
        if let Some(g) = get_alt_svc_guard() {
            headers.push((Bytes::from_static(b"alt-svc"), g.value_bytes()));
        }
    }
}

/// 上流の応答ヘッダの後ろへ [`h2_base_headers`] と同じヘッダを足す。自分の `server` を付けるときは上流の `server` を
/// 落とす（HTTP/1.1・HTTP/3 と同じ。以前は両方を送っていた。B-493）
#[cfg(feature = "http2")]
pub(super) fn h2_append_base_headers(headers: &mut Vec<(Bytes, Bytes)>, add_alt_svc: bool) {
    let start = headers.len();
    h2_push_base_headers(headers, add_alt_svc);
    if headers[start..]
        .iter()
        .any(|(n, _)| n.as_ref() == b"server")
    {
        let mut i = 0usize;
        headers.retain(|(n, _)| {
            let keep = i >= start || !n.eq_ignore_ascii_case(b"server");
            i += 1;
            keep
        });
    }
}

/// [`h2_base_headers`] の後ろへ上流の応答ヘッダを足すとき、上流の `server` を落とすか（自分の `server` を付けた。B-493）
#[cfg(feature = "http2")]
#[inline]
fn h2_has_own_server(base: &[(Bytes, Bytes)]) -> bool {
    base.iter().any(|(n, _)| n.as_ref() == b"server")
}

/// 固定応答（`type = "Respond"` 等）の HTTP/2 の応答ヘッダ（`server`・HTTP/3 の広告 + ルートのヘッダ。
/// ルートの応答ヘッダの方針はロード時にかけてある。B-267・B-271）
#[cfg(feature = "http2")]
fn h2_fixed_headers(r: &crate::route_traffic::FixedResponse) -> Vec<(Bytes, Bytes)> {
    let mut headers = h2_base_headers(!r.drop_alt_svc);
    if r.drop_server {
        headers.retain(|(n, _)| n.as_ref() != b"server");
    }
    headers.extend(r.headers.iter().cloned());
    headers
}

/// 上流の応答のヘッダの仕上げ: `remove_response_headers`・`add_response_headers`（B-267）→ Wasm の
/// `on_http_response_headers`（B-268）→ CORS（F-273）。HTTP/1.1 の `render_response_head` と同じ順。
/// 方針・モジュール・CORS の無いルートは分岐だけ。`BODY_PHASE` は、呼び出し側がこの後に Wasm の応答本文の段を必ず呼ぶか
/// （B-758。`wasm` の無いビルドでは使わない）。
#[cfg(feature = "http2")]
pub(super) async fn h2_finish_upstream_headers<const BODY_PHASE: bool>(
    mut headers: Vec<(Bytes, Bytes)>,
    status: u16,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
) -> Result<Vec<(Bytes, Bytes)>, super::sendfile::HeadLocal> {
    security.apply_response_headers(&mut headers);
    #[cfg(feature = "wasm")]
    let mut headers =
        apply_h2_wasm_response_headers::<true, BODY_PHASE>(wasm_modules, status, headers).await?;
    #[cfg(not(feature = "wasm"))]
    let _ = status;
    crate::route_cors::apply_bytes(&mut headers, security);
    Ok(headers)
}

/// 溜めた上流の応答を、応答ヘッダの仕上げ（Wasm の応答ヘッダの段を含む）・Wasm の応答本文の段・圧縮の順に通す（F-285）。
/// `headers` は上流のヘッダに自分のヘッダを足したもの（`content-length` は上流のままフィルタに見せ、本文の段の後で
/// 付け直す。HTTP/1.1・HTTP/3 と同じ）。`Err` はどちらかの段のローカル応答を送った結果 `(status, body_len)`。
///
/// B-758: 応答ヘッダの段には `end_of_stream = false` を渡し、必ず応答本文の段を続ける（本文を待つ Pause が効く。以前は
/// 本文の段をヘッダの段より先に呼んでいた）
#[cfg(all(feature = "http2", feature = "wasm"))]
#[allow(clippy::too_many_arguments)]
async fn h2_wasm_filter_response(
    headers: Vec<(Bytes, Bytes)>,
    status: u16,
    body: Bytes,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> Result<(Vec<(Bytes, Bytes)>, Bytes), (u16, u64)> {
    let mut headers =
        match h2_finish_upstream_headers::<true>(headers, status, security, wasm_modules).await {
            Ok(h) => h,
            Err(local) => return Err(h2_emit_head_local(resp_tx, notify, local).await),
        };
    let mut body = match super::compress::wasm_filter_response_body(wasm_modules, body).await {
        Ok(b) => b,
        Err(local) => return Err(h2_emit_wasm_local_response(resp_tx, notify, local).await),
    };
    let find = |name: &[u8]| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_ref())
    };
    // `Content-Encoding` は全部の行を見る（圧縮するときは下で全部の行を除くので。B-758）
    let encoding = crate::config::effective_content_encoding(
        headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(b"content-encoding"))
            .map(|(_, v)| v.as_ref()),
    );
    let should_compress = compression.should_compress(
        client_encoding,
        find(b"content-type"),
        Some(body.len()),
        encoding,
        status,
        headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
    );
    headers.retain(|(n, _)| {
        !(n.eq_ignore_ascii_case(b"content-length")
            || (should_compress.is_some() && n.eq_ignore_ascii_case(b"content-encoding")))
    });
    if let Some(enc) = should_compress {
        // 圧縮器が失敗したら、圧縮せずに送る（`Vary` は付ける。B-1235）
        if let Some(out) = compress_body_h2(&body, enc, compression) {
            body = Bytes::from(out);
            weaken_etags(&mut headers);
            headers.push((
                Bytes::from_static(b"content-encoding"),
                Bytes::from_static(enc.as_header_value()),
            ));
        }
        headers.push((
            Bytes::from_static(b"vary"),
            Bytes::from_static(b"Accept-Encoding"),
        ));
    }
    let mut len = itoa::Buffer::new();
    headers.push((
        Bytes::from_static(b"content-length"),
        Bytes::copy_from_slice(len.format(body.len()).as_bytes()),
    ));
    Ok((headers, body))
}

/// 応答ヘッダの段のローカルレスポンスを元の応答の代わりに送る（B-300）。戻り値 `(status, body_len)`。
/// `wasm` の無いビルドは `HeadLocal` が値の無い型なので、呼び出し側が `match local {}` で受ける（B-895）。
#[cfg(all(feature = "http2", feature = "wasm"))]
pub(super) async fn h2_emit_head_local(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    local: super::sendfile::HeadLocal,
) -> (u16, u64) {
    h2_emit_wasm_local_response(resp_tx, notify, local).await
}

/// 完結した（頭+本体一括の）レスポンスをメッセージ化して送る。戻り値 `(status, body_len)`。
///
/// 204・304 は本文を持たない（RFC 9110 §15.3.5・§15.4.5）: HEADERS に END_STREAM を付けて本文は捨て、`body_len` は 0
/// （B-737。HEAD の本文は drive のループが捨てる〈B-266〉）
// B-737: 以前は本文が空かどうかだけを見て、本文を付けた 204・304（プラグインのローカル応答・`Respond` の設定）に DATA を送った
#[cfg(feature = "http2")]
pub(super) async fn h2_emit_full(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    status: u16,
    headers: Vec<(Bytes, Bytes)>,
    body: Bytes,
) -> (u16, u64) {
    let empty = body.is_empty() || status == 204 || status == 304;
    let len = if empty { 0 } else { body.len() as u64 };
    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status,
            headers,
            end_stream: empty,
        },
    )
    .await
    .is_err()
    {
        return (status, len);
    }
    if !empty {
        let _ = h2_send(resp_tx, notify, H2RespMsg::Body(body)).await;
    }
    (status, len)
}

/// Wasm のモジュールのローカル応答（`send_local_response`）を返す（F-285 の応答本文のフェーズ）。
/// 204・304 の本文は [`h2_emit_full`] が捨て（B-737）、HEAD の本文は drive のループが捨てる（B-266）。
#[cfg(feature = "wasm")]
async fn h2_emit_wasm_local_response(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    local: crate::wasm::LocalResponse,
) -> (u16, u64) {
    let mut headers: Vec<(Bytes, Bytes)> = local
        .headers
        .into_iter()
        .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
        .collect();
    for (n, v) in h2_base_headers(false) {
        headers.push((n, v));
    }
    h2_emit_full(
        resp_tx,
        notify,
        local.status_code,
        headers,
        Bytes::from(local.body),
    )
    .await
}

/// 要求本文の残りを読み捨てる。戻り値は読み捨てたバイト数。
///
/// 消費するたびに `notify` でメインループを起こす。起こさないと `req_pending` の残りがチャネルへ
/// 補充されず、recv ウィンドウも補充されないので、ウィンドウを超える本文を送るクライアントが
/// 止まったまま終わらない（reactor では他に起床の契機が無く必ず固まる。B-123）。
#[cfg(feature = "http2")]
pub(super) async fn h2_drain_req(
    req_rx: &crate::stream_channel::Receiver<Bytes>,
    notify: &crate::stream_channel::Notify,
) -> u64 {
    let mut n = 0u64;
    while let Some(c) = req_rx.recv().await {
        n += c.len() as u64;
        notify.notify();
    }
    n
}

/// エラー応答（Server ヘッダ付き）をメッセージ化して送る。戻り値 `(status, body_len)`。
#[cfg(feature = "http2")]
pub(super) async fn h2_emit_error(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    status: u16,
    msg: &[u8],
) -> (u16, u64) {
    h2_emit_full(
        resp_tx,
        notify,
        status,
        h2_base_headers(false),
        Bytes::copy_from_slice(msg),
    )
    .await
}

/// 上流から応答を得られなかった要求（veil が返す 502・504）。stale-if-error のルートで期限切れの保存した応答が
/// あれば、エラーの代わりにそれを返す（B-492）。戻り値 `(status, body_len)`
#[cfg(feature = "http2")]
pub(super) async fn h2_emit_gateway_error(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    status: u16,
    cache: Option<&CacheSaveContext>,
    security: &SecurityConfig,
) -> (u16, u64) {
    if let Some(r) = h2_emit_stale(resp_tx, notify, cache, security).await {
        return r;
    }
    let msg: &[u8] = if status == 504 {
        b"Gateway Timeout"
    } else {
        b"Bad Gateway"
    };
    h2_emit_error(resp_tx, notify, status, msg).await
}

/// stale-if-error の保存した応答を返す（返したら `Some`。B-492）。返す処理は箱に入れる（エラーの経路から呼ぶので、
/// 箱に入れないと普通の要求のフューチャの状態にもその大きさが載る）
#[cfg(feature = "http2")]
pub(super) async fn h2_emit_stale(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    cache: Option<&CacheSaveContext>,
    security: &SecurityConfig,
) -> Option<(u16, u64)> {
    let hit = cache_lookup::stale_fallback(cache)?;
    Box::pin(h2_serve_hit(resp_tx, notify, hit, security))
        .await
        .ok()
}

/// キャッシュの当たりを返す。本文をディスクから読めなかったら当たりを返す（呼び出し側がエントリを消して上流から
/// 取り直す）。
///
/// 当たりは値で受ける別の `async fn` で返す（呼び出し側で `&hit` を借りたまま本文の読み取りと送出の 2 回 `await`
/// すると、当たりの 80 バイトがフューチャの共通部に上がり、キャッシュの無い要求のフューチャまで大きくなる）
#[cfg(feature = "http2")]
async fn h2_serve_hit(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    hit: cache_lookup::CacheHit,
    security: &SecurityConfig,
) -> Result<(u16, u64), cache_lookup::CacheHit> {
    match cache_lookup::hit_body(&hit).await {
        Some(body) => Ok(h2_emit_cache_hit(resp_tx, notify, &hit, security, body).await),
        None => Err(hit),
    }
}

/// バッファ経路（END_STREAM 済み）の 1 リクエストを処理してレスポンスを送出する（F-116）。
///
/// 戻り値 `(status, resp_size, req_size)`。`status == 0` はクライアント切断（ログ不要）。
#[cfg(feature = "http2")]
pub(super) async fn h2_serve_buffered(
    ctx: &H2RequestCtx,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64, u64) {
    let req_size = ctx.body.len() as u64;
    let (status, resp_size) = h2_dispatch(ctx, resp_tx, notify).await;
    (status, resp_size, req_size)
}

/// [`h2_dispatch`] の入口で設定を読んで決めること（設定の Guard を区画の中だけで使うために、結果を値で返す。B-501）
#[cfg(feature = "http2")]
enum H2Routed {
    /// メトリクスのエンドポイント（`allowed` は送信元の IP が許されているか）
    Metrics { allowed: bool },
    /// 管理 API の応答（B-29）
    #[cfg(feature = "admin")]
    Admin(u16, Vec<(Bytes, Bytes)>, Vec<u8>),
    /// 経路の解決の結果。Wasm のモジュールのあるルートは、エンジンのワーカーの写しも（要求の並びに持たせる。
    /// 以後のフェーズは設定を読み直さない）
    Route {
        route: Option<crate::l7::RouteMatch>,
        #[cfg(feature = "wasm")]
        wasm_engine: Option<std::rc::Rc<crate::wasm::WorkerEngine>>,
    },
}

/// [`h2_dispatch`] のメトリクス・管理 API・経路の解決（同期。`config` は要求の入口で 1 回だけ読んだもの）
#[cfg(feature = "http2")]
#[inline]
fn h2_route_request(
    config: &crate::config::RuntimeConfig,
    ctx: &H2RequestCtx,
    method: &[u8],
    path: &[u8],
    client_ip: &str,
) -> H2Routed {
    let prom = &config.prometheus_config;
    if prom.enabled && path == prom.path.as_bytes() && method == b"GET" {
        return H2Routed::Metrics {
            allowed: prom.is_ip_allowed(client_ip),
        };
    }
    // 非疑似ヘッダーのみ（管理 API の認証・経路の解決）。F-337: 要求ごとに `Vec` へ集めず、この同期関数のフレームの
    // 配列に並べる（`h2_dispatch` のフューチャの状態に入れない）
    crate::l7::with_route_headers(h2_regular_headers(&ctx.headers), |headers_raw| {
        #[cfg(feature = "admin")]
        if config.admin_config.enabled {
            if let Some((status, headers, body)) =
                h2_admin_response(config, method, path, client_ip, headers_raw)
            {
                return H2Routed::Admin(status, headers, body);
            }
        }

        let query_start = path.iter().position(|&b| b == b'?');
        let raw_query: &[u8] = query_start.map(|i| &path[i + 1..]).unwrap_or(b"");
        let path_wo_query = query_start.map(|i| &path[..i]).unwrap_or(path);
        let route = crate::l7::resolve_route_in(
            config,
            &ctx.authority,
            path_wo_query,
            method,
            headers_raw,
            raw_query,
            &ctx.client.peer,
            true,
        );
        #[cfg(feature = "wasm")]
        let wasm_engine = match &route {
            Some(r) if r.backend.modules_arc().is_some_and(|m| !m.is_empty()) => config
                .wasm_filter_engine
                .as_ref()
                .map(crate::wasm::worker_engine),
            _ => None,
        };
        H2Routed::Route {
            route,
            #[cfg(feature = "wasm")]
            wasm_engine,
        }
    })
}

/// 経路の解決に渡すヘッダ（疑似ヘッダを除く。名前・値の組。F-337）
#[cfg(feature = "http2")]
#[inline]
fn h2_regular_headers<'a>(
    headers: &'a [crate::http2::hpack::HeaderField],
) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
    headers
        .iter()
        .filter(|h| !h.name.starts_with(b":"))
        .map(|h| (&h.name[..], &h.value[..]))
}

/// バッファ経路のルーティング + ディスパッチ。戻り値 `(status, resp_size)`。
#[cfg(feature = "http2")]
pub(super) async fn h2_dispatch(
    ctx: &H2RequestCtx,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64) {
    let method = &ctx.method[..];
    let path = &ctx.path[..];
    let client_ip: &str = ctx.client.ip();

    // F-200: 平文リスナーの HTTPS リダイレクト。
    if let Some(port) = ctx.redirect_https {
        let host = std::str::from_utf8(&ctx.authority).unwrap_or("");
        let location =
            crate::config::https_redirect_url(host, std::str::from_utf8(path).unwrap_or("/"), port);
        let mut headers = h2_base_headers(false);
        headers.push((Bytes::from_static(b"location"), Bytes::from(location)));
        return h2_emit_full(resp_tx, notify, 301, headers, Bytes::new()).await;
    }

    // 設定は要求の入口で 1 回だけ読み、経路の解決の後で手放す（読むたびに費用がかかる）。Guard はこの関数の中で
    // 区切って `.await` をまたいで持たない（arc_swap のスレッドの速いスロットを埋める。B-501）
    let routed = {
        let config = CURRENT_CONFIG.load();
        h2_route_request(&config, ctx, method, path, client_ip)
    };
    #[cfg(feature = "wasm")]
    let wasm_engine;
    let backend_result = match routed {
        // メトリクスエンドポイント。
        H2Routed::Metrics { allowed } => {
            if !allowed {
                return h2_emit_error(resp_tx, notify, 403, b"Forbidden").await;
            }
            let body = encode_prometheus_metrics();
            let mut headers = h2_base_headers(false);
            headers.push((
                Bytes::from_static(b"content-type"),
                Bytes::from_static(b"text/plain; version=0.0.4; charset=utf-8"),
            ));
            return h2_emit_full(resp_tx, notify, 200, headers, Bytes::from(body)).await;
        }
        // 管理 API（B-29）。
        #[cfg(feature = "admin")]
        H2Routed::Admin(status, headers, body) => {
            return h2_emit_full(resp_tx, notify, status, headers, Bytes::from(body)).await;
        }
        H2Routed::Route {
            route,
            #[cfg(feature = "wasm")]
                wasm_engine: engine,
        } => {
            #[cfg(feature = "wasm")]
            {
                wasm_engine = engine;
            }
            route
        }
    };

    // F-321: ルートの値はワーカーの表から借りる（要求ごとに共有の `Arc` を複製しない）
    let route = match backend_result {
        Some(b) => b,
        None => {
            // 未登録のサービスへの gRPC は Trailers-Only の UNIMPLEMENTED（F-209）
            #[cfg(feature = "grpc-handler")]
            if let Some(h) = crate::api::grpc::unknown_route_response(
                ctx.headers.iter().map(|h| (&h.name[..], &h.value[..])),
                path,
            ) {
                let mut headers = h2_base_headers(false);
                headers.extend(h);
                return h2_emit_full(resp_tx, notify, 200, headers, Bytes::new()).await;
            }
            return h2_emit_error(resp_tx, notify, 404, b"Not Found").await;
        }
    };

    let (prefix, backend, route_compression) = (&route.prefix, &route.backend, &route.compression);
    // セキュリティチェック。
    let security = backend.security();
    let check_result = check_security(
        security,
        client_ip,
        method,
        ctx.header_size,
        ctx.body.len(),
        false,
    );
    if check_result != SecurityCheckResult::Allowed {
        let status = check_result.status_code();
        let msg = check_result.message();
        return h2_emit_error(resp_tx, notify, status, msg).await;
    }

    // WASM リクエストフィルタ。
    //
    // F-133: `on_request_headers` が返した変更後ヘッダを保持する（変更があった場合のみ Some）。
    // 従来 HTTP/2 経路は `Continue { .. } => {}` で**変更後ヘッダを捨てていた**ため、
    // WASM によるリクエストヘッダ変更が上流に一切反映されなかった（HTTP/3 経路は
    // `wasm_request_headers` として反映済み。HTTP/1.1 経路も反映済み）。
    #[cfg(feature = "wasm")]
    let mut wasm_request_headers_override: Option<Vec<crate::http2::hpack::HeaderField>> = None;
    // F-329: 要求ヘッダの段と一緒に要求本文の段も呼んだか（`Some` は本文の段の後の本文）
    #[cfg(feature = "wasm")]
    let mut wasm_request_body_done: Option<Bytes> = None;
    #[cfg(feature = "wasm")]
    let wasm_modules_to_apply: crate::wasm_plugin_config::WasmModules = 'modules: {
        // フィルタの無いルート・エンジンの無い設定（入口で決めた。B-501）
        let (Some(backend_modules), Some(engine)) = (backend.modules_arc(), wasm_engine) else {
            break 'modules crate::wasm::empty_wasm_modules();
        };
        {
            // F-331: 要求の文字列はスレッドで直前に作ったものと同じなら作り直さない
            use crate::wasm::{request_str, RequestStr};
            let modules_to_apply = crate::wasm_plugin_config::WasmModules::for_request(
                backend_modules.clone(),
                engine,
            );
            if let Some(wasm_engine) = modules_to_apply.engine() {
                // B-408: ゲストに見せる `:authority`・`:scheme`・プロトコル（疑似ヘッダはホストが context から作る）
                let ip_arc = request_str(RequestStr::ClientIp, client_ip.as_bytes(), "");
                // B-562・B-563: どのモジュールも接続・大きさの属性を読めないルート（既定の `allowed_properties`）は前と同じ
                // 値だけを置く（群の検査 1 回のほかは前と同じ）。読めるルートはインライン化しない関数で組み立てる
                let attrs = modules_to_apply.attrs();
                {
                    use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
                    if attrs & (SOURCE | DESTINATION | SIZES) == 0 {
                        modules_to_apply.set_request_info(crate::wasm::RequestInfo {
                            authority: request_str(RequestStr::Authority, &ctx.authority, ""),
                            scheme: h2_wasm_scheme(&ctx.headers),
                            protocol: "HTTP/2",
                            // `request.time`（F-338。アクセスログと同じ要求の開始時刻。Wasm のルートは本文を受け終えてから
                            // タスクを始めるので、本文を複数の周回で受けた要求は最初のバイトより後になる）
                            start: ctx.start,
                            conn: None,
                            attrs,
                        });
                    } else {
                        h2_set_wasm_request_info(&modules_to_apply, ctx, attrs);
                    }
                }
                // WASM ホスト API 境界は `Vec<u8>` 所有ペアを要求するため、ここでのみ
                // `Bytes` → `Vec<u8>` へコピーする（guest 側は独立コピーを要するため
                // 避けられない境界コスト。ホットパス本体〈R1/R2〉には影響しない）。
                // 残りの疑似ヘッダ（`:scheme`）は渡さない（B-408。ゲストにはホストが context から見せる）
                let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = ctx
                    .headers
                    .iter()
                    .filter(|h| !h.name.starts_with(b":"))
                    .map(|h| (h.name.to_vec(), h.value.to_vec()))
                    .collect();
                // F-329: Wasm のルートは本文を溜める経路（`ctx.body` に全量）。本文を受けるモジュールがあり、要求のトレーラが
                // 無ければ（トレーラの段は本文の段の後）、ヘッダと本文の段を一度に呼ぶ（1 モジュールのルートは 1 回のファイバーの出入り）
                let wasm_result = if !ctx.body.is_empty()
                    && ctx.trailers.is_empty()
                    && wasm_engine.wants_request_body(&modules_to_apply)
                {
                    wasm_engine
                        .on_request_with_body_async(
                            &modules_to_apply,
                            request_str(RequestStr::Path, path, "/"),
                            request_str(RequestStr::Method, method, "GET"),
                            headers_vec,
                            ip_arc,
                            ctx.body.clone(),
                        )
                        .await
                } else {
                    wasm_engine
                        .on_request_headers_with_modules_async(
                            &modules_to_apply,
                            request_str(RequestStr::Path, path, "/"),
                            request_str(RequestStr::Method, method, "GET"),
                            headers_vec,
                            ip_arc,
                            ctx.body.is_empty(),
                        )
                        .await
                };
                match wasm_result {
                    crate::wasm::FilterResult::LocalResponse(resp) => {
                        // resp.headers を所有権ムーブで変換（`.clone()` 不要、F-166）。
                        let mut headers: Vec<(Bytes, Bytes)> = resp
                            .headers
                            .into_iter()
                            .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
                            .collect();
                        for (n, v) in h2_base_headers(false) {
                            headers.push((n, v));
                        }
                        let (st, sz) = h2_emit_full(
                            resp_tx,
                            notify,
                            resp.status_code,
                            headers,
                            Bytes::from(resp.body),
                        )
                        .await;
                        crate::wasm::on_request_complete_async(&modules_to_apply, st).await;
                        return (st, sz);
                    }
                    crate::wasm::FilterResult::Continue { headers, body } => {
                        wasm_request_body_done = body;
                        // F-133: 変更後ヘッダを上流リクエストへ反映する（下の ctx 差し替え）。
                        wasm_request_headers_override = Some(
                            headers
                                .into_iter()
                                .map(|(name, value)| crate::http2::hpack::HeaderField {
                                    name: Bytes::from(name),
                                    value: Bytes::from(value),
                                })
                                .collect(),
                        );
                    }
                }
            }
            modules_to_apply
        }
    };

    // F-271: 要求本文のフェーズ。Wasm のルートはバッファ経路（`ctx.body` に本文全体がある）なので、本文のある
    // 要求で本文を読むモジュール（`allow_request_body_read`）があれば `on_request_body` を 1 回呼ぶ。
    #[cfg(feature = "wasm")]
    let mut wasm_request_body_override: Option<Bytes> = None;
    #[cfg(feature = "wasm")]
    if let Some(b) = wasm_request_body_done {
        // F-329: 本文の段はヘッダの段と一緒に呼んだ
        if !same_body(&b, &ctx.body) {
            wasm_request_body_override = Some(b);
        }
    } else if !ctx.body.is_empty() && !wasm_modules_to_apply.is_empty() {
        if let Some(wasm_engine) = wasm_modules_to_apply.engine() {
            if wasm_engine.wants_request_body(&wasm_modules_to_apply) {
                use crate::wasm::{request_str, RequestStr};
                let method_arc = request_str(RequestStr::Method, method, "GET");
                let path_arc = request_str(RequestStr::Path, path, "/");
                let ip_arc = request_str(RequestStr::ClientIp, client_ip.as_bytes(), "");
                let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = wasm_request_headers_override
                    .as_ref()
                    .unwrap_or(&ctx.headers)
                    .iter()
                    .filter(|h| !h.name.starts_with(b":"))
                    .map(|h| (h.name.to_vec(), h.value.to_vec()))
                    .collect();
                let meta = crate::wasm::RequestMeta {
                    method: &method_arc,
                    path: &path_arc,
                    headers: &headers_vec,
                    client_ip: &ip_arc,
                };
                match crate::wasm::http_executor::apply_wasm_request_body(
                    wasm_engine,
                    &wasm_modules_to_apply,
                    ctx.body.clone(),
                    true,
                    Some(&meta),
                )
                .await
                {
                    crate::wasm::http_executor::WasmBodyOutcome::Continue(b) => {
                        if !same_body(&b, &ctx.body) {
                            wasm_request_body_override = Some(b);
                        }
                    }
                    crate::wasm::http_executor::WasmBodyOutcome::LocalResponse(resp) => {
                        let mut headers: Vec<(Bytes, Bytes)> = resp
                            .headers
                            .into_iter()
                            .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
                            .collect();
                        for (n, v) in h2_base_headers(false) {
                            headers.push((n, v));
                        }
                        let (st, sz) = h2_emit_full(
                            resp_tx,
                            notify,
                            resp.status_code,
                            headers,
                            Bytes::from(resp.body),
                        )
                        .await;
                        crate::wasm::on_request_complete_async(&wasm_modules_to_apply, st).await;
                        return (st, sz);
                    }
                }
            }
        }
    }

    // 要求のトレーラの WASM フィルタ（F-133）。Proxy-Wasm の順（ヘッダ → 本文 → トレーラ）で本文の段の後に呼ぶ
    // （HTTP/3 と同じ。F-313）。トレイラー無しの一般的なリクエストは `ctx.trailers` が空のため、この分岐だけで
    // 即座に抜ける（コスト増なし）。
    #[cfg(feature = "wasm")]
    if !ctx.trailers.is_empty() && !wasm_modules_to_apply.is_empty() {
        if let Some(wasm_engine) = wasm_modules_to_apply.engine() {
            let trailers_vec: Vec<(Vec<u8>, Vec<u8>)> = ctx
                .trailers
                .iter()
                .map(|h| (h.name.to_vec(), h.value.to_vec()))
                .collect();
            let wasm_result = wasm_engine
                .on_request_trailers_with_modules(
                    &wasm_modules_to_apply,
                    trailers_vec,
                    wasm_modules_to_apply.sessions(),
                )
                .await;
            match wasm_result {
                crate::wasm::FilterResult::LocalResponse(resp) => {
                    // resp.headers を所有権ムーブで変換（`.clone()` 不要、F-166）。
                    let mut headers: Vec<(Bytes, Bytes)> = resp
                        .headers
                        .into_iter()
                        .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
                        .collect();
                    for (n, v) in h2_base_headers(false) {
                        headers.push((n, v));
                    }
                    let (st, sz) = h2_emit_full(
                        resp_tx,
                        notify,
                        resp.status_code,
                        headers,
                        Bytes::from(resp.body),
                    )
                    .await;
                    // ローカルレスポンスでも on_log を呼ぶ（B-300）
                    crate::wasm::on_request_complete_async(&wasm_modules_to_apply, st).await;
                    return (st, sz);
                }
                // F-133 調査結果: リクエストトレイラー自体が上流バックエンドへ転送される
                // 経路が存在しない（`h2_proxy_h2c` は `h2c_client.send_request` に
                // method/path/authority/headers/body しか渡せず、リクエストトレイラーの
                // 送信 API が無い。H1/HTTPS バックエンド経路も同様）。したがって
                // WASM がここで返した変更後トレイラーには反映先が無く、意図的に破棄する
                // （元の `ctx.trailers` を使っても上流へは送られないため、変更後を
                // 使っても使わなくても観測可能な挙動差は無い）。将来リクエストトレイラー
                // 転送を実装する際は、ここで変更後トレイラーを保持して反映すること。
                crate::wasm::FilterResult::Continue { .. } => {}
            }
        }
    }

    // F-133: WASM がリクエストヘッダを変更した場合のみ、ヘッダを差し替えた `H2RequestCtx` を
    // ローカルに構築して `ctx` をシャドウイングする（ホットパス絶対規則: WASM 未適用時は
    // `None` 分岐のみでコスト増なし。`body` は `Bytes` の clone のため参照カウント増加のみ）。
    #[cfg(feature = "wasm")]
    let modified_ctx;
    #[cfg(feature = "wasm")]
    let ctx = if wasm_request_headers_override.is_some() || wasm_request_body_override.is_some() {
        let mut headers = wasm_request_headers_override.unwrap_or_else(|| ctx.headers.clone());
        // F-271: 本文を差し替えたら content-length も合わせる
        if let Some(b) = &wasm_request_body_override {
            headers.retain(|h| !h.name.eq_ignore_ascii_case(b"content-length"));
            headers.push(crate::http2::hpack::HeaderField {
                name: Bytes::from_static(b"content-length"),
                value: Bytes::from(b.len().to_string()),
            });
        }
        modified_ctx = H2RequestCtx {
            method: ctx.method.clone(),
            path: ctx.path.clone(),
            authority: ctx.authority.clone(),
            protocol: ctx.protocol.clone(),
            headers,
            header_size: ctx.header_size,
            header_count: ctx.header_count,
            body: wasm_request_body_override.unwrap_or_else(|| ctx.body.clone()),
            trailers: ctx.trailers.clone(),
            client: ctx.client.clone(),
            redirect_https: ctx.redirect_https,
            #[cfg(feature = "handler")]
            tls: ctx.tls,
            start: ctx.start,
            // 溜める経路（ルートは `h2_dispatch` が引いた `route`）
            route: None,
            denied: None,
        };
        &modified_ctx
    } else {
        ctx
    };

    // Accept-Encoding。
    let client_encoding = ctx
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(b"accept-encoding"))
        .map(|h| crate::config::ClientAccept::parse(&h.value))
        .unwrap_or(crate::config::ClientAccept::NONE);

    let result = match backend {
        Backend::Proxy(upstream_group, security, compression, buffering, cache, _) => {
            // `buffering = "full"` の経路（gRPC は使わない。F-97）を数える（HTTP/1.1 と同じ。B-273）
            let buffering_full = buffering.mode == crate::buffering::BufferingMode::Full
                && !ctx
                    .headers
                    .iter()
                    .any(|h| header_pair_is_grpc(&h.name, &h.value));
            // B-487: 溜めた応答を送れない状態は `client_write_timeout_secs` まで待つ（HTTP/1.1 と同じ）。head の前に
            // 送る（メインループは head と一緒に受け取るので通知しない）
            if buffering_full {
                let secs = buffering.client_write_timeout_secs.min(u64::from(u32::MAX)) as u32;
                let _ = resp_tx.send(H2RespMsg::SendTimeout(secs)).await;
            }
            h2_proxy(
                ctx,
                upstream_group,
                buffering_full,
                compression,
                client_encoding,
                prefix,
                security,
                cache,
                #[cfg(feature = "wasm")]
                &wasm_modules_to_apply,
                resp_tx,
                notify,
            )
            .await
        }
        Backend::MemoryFile(data, mime_type, security, _) => {
            let path_str = std::str::from_utf8(path).unwrap_or("/");
            let prefix_str = std::str::from_utf8(prefix).unwrap_or("");
            let remainder = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
                &path_str[prefix_str.len()..]
            } else {
                ""
            };
            if !remainder.trim_matches('/').is_empty() {
                h2_emit_error(resp_tx, notify, 404, b"Not Found").await
            } else {
                let sreq = crate::static_response::StaticRequest::from_headers(
                    &ctx.method,
                    ctx.headers
                        .iter()
                        .map(|h| (h.name.as_ref(), h.value.as_ref())),
                );
                let (status, built_headers, response_body) = build_h2_static_response(
                    &sreq,
                    data.body.clone(),
                    mime_type.as_ref(),
                    &data.validators,
                    security,
                    route_compression,
                    None,
                    Some(data),
                    false,
                );
                // B-504: 応答ヘッダの段のローカル応答も、関数の最後のログの段を通す（以前はここで返して
                // `proxy_on_log` を呼ばなかった）
                #[cfg(feature = "wasm")]
                {
                    match apply_h2_wasm_response_headers::<false, false>(
                        &wasm_modules_to_apply,
                        status,
                        built_headers,
                    )
                    .await
                    {
                        Ok(h) => h2_emit_full(resp_tx, notify, status, h, response_body).await,
                        Err(local) => h2_emit_head_local(resp_tx, notify, local).await,
                    }
                }
                #[cfg(not(feature = "wasm"))]
                {
                    h2_emit_full(resp_tx, notify, status, built_headers, response_body).await
                }
            }
        }
        Backend::SendFile(
            _,
            is_dir,
            index_file,
            security,
            _cache,
            open_file_cache_config,
            root,
            static_file_cache_config,
            _,
            precompressed,
        ) => {
            h2_sendfile(
                ctx,
                root,
                *is_dir,
                index_file.as_deref(),
                prefix,
                security,
                route_compression,
                open_file_cache_config.as_deref(),
                static_file_cache_config.as_deref(),
                *precompressed,
                #[cfg(feature = "wasm")]
                &wasm_modules_to_apply,
                resp_tx,
                notify,
            )
            .await
        }
        Backend::Respond(r) => {
            // 固定応答（F-219）。HTTP/3 の広告も付ける（HTTP/1.1 の固定応答と同じ。B-271）
            h2_emit_full(
                resp_tx,
                notify,
                r.status,
                h2_fixed_headers(r),
                r.body.clone(),
            )
            .await
        }
        Backend::Redirect(redirect_url, status_code, preserve_path, _, security) => {
            h2_redirect(
                ctx,
                redirect_url,
                *status_code,
                *preserve_path,
                prefix,
                security,
                resp_tx,
                notify,
            )
            .await
        }
        #[cfg(feature = "handler")]
        Backend::Handler(entry, security, _, comp) => {
            let (status, size, _) =
                h2_api_handler(ctx, entry, comp.as_deref(), security, None, resp_tx, notify).await;
            (status, size)
        }
    };

    #[cfg(feature = "wasm")]
    crate::wasm::on_request_complete_async(&wasm_modules_to_apply, result.0).await;

    result
}

/// HTTP/2 のネイティブハンドラ（API ライブラリ、F-188）。戻り値 `(status, resp_size, req_size)`。
///
/// `req_rx` があればストリーミング受信のルート（F-197）: 届いた本文断片をハンドラの
/// `Request::take_body_stream()` へ流しながら、応答（ストリーミング応答なら断片とトレーラ）を送る。
/// 本文の中継と応答の送出は同じタスクの中で `select` し、双方向ストリーム（gRPC の bidi）を成り立たせる。
#[cfg(all(feature = "http2", feature = "handler"))]
pub(super) async fn h2_api_handler(
    ctx: &H2RequestCtx,
    entry: &crate::api::handler::HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    security: &SecurityConfig,
    req_rx: Option<&crate::stream_channel::Receiver<Bytes>>,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64, u64) {
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(ctx.headers.len() + 1);
    let mut has_host = false;
    for h in ctx.headers.iter().filter(|h| !h.name.starts_with(b":")) {
        has_host |= h.name.eq_ignore_ascii_case(b"host");
        headers.push((h.name.clone(), h.value.clone()));
    }
    if !has_host && !ctx.authority.is_empty() {
        headers.push((Bytes::from_static(b"host"), ctx.authority.clone()));
    }
    let mut req = crate::api::dispatch::build_request(
        ctx.method.clone(),
        ctx.path.clone(),
        headers,
        ctx.body.clone(),
        ctx.client.ip(),
        crate::api::request::HttpVersion::Http2,
    );
    req.tls = ctx.tls;
    let Some(rx) = req_rx else {
        let (status, size) = h2_api_respond(entry, comp, security, req, resp_tx, notify).await;
        return (status, size, ctx.body.len() as u64);
    };

    let (mut body_tx, slot) = crate::api::stream::request_body_channel(H2_REQ_CHANNEL_CAP);
    req.body_stream = Some(slot);
    let req_size = std::cell::Cell::new(0u64);
    let req_size_ref = &req_size;
    // `body_tx` は move で持たせる（中継が終わったら drop して受信ストリームを終える）
    let pump = async move {
        let req_size = req_size_ref;
        while let Some(chunk) = rx.recv().await {
            req_size.set(req_size.get() + chunk.len() as u64);
            if body_tx.send(chunk).await.is_err() {
                // ハンドラが受信ストリームを捨てた: 残りは読み捨てる（クライアントを止めない）。
                req_size.set(req_size.get() + h2_drain_req(rx, notify).await);
                return;
            }
            // 消費したらメインループを起こして残りの補充と WINDOW_UPDATE をさせる（B-123）
            notify.notify();
        }
        // B-187: END_STREAM の前に切れた（RST_STREAM・接続の切断）本文は、正常な終わりに見せない
        if rx.is_cut_off() {
            body_tx.abort();
        }
        // body_tx の drop で受信ストリームが終わる
    };
    let work = h2_api_respond(entry, comp, security, req, resp_tx, notify);
    let (status, size) =
        match futures::future::select(std::pin::pin!(work), std::pin::pin!(pump)).await {
            futures::future::Either::Left((r, _pump)) => r,
            futures::future::Either::Right(((), work)) => work.await,
        };
    (status, size, req_size.get())
}

/// ハンドラを呼んで応答を送る（全量・ストリーミングの両方）。戻り値 `(status, resp_size)`。
#[cfg(all(feature = "http2", feature = "handler"))]
pub(super) async fn h2_api_respond(
    entry: &crate::api::handler::HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    security: &SecurityConfig,
    req: crate::api::request::Request,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64) {
    let mut resp = crate::api::dispatch::call(entry, req, comp).await;
    crate::api::dispatch::h2_h3_headers(&mut resp);
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。CORS の無いルートは分岐だけ）
    crate::route_cors::apply_bytes(&mut resp.headers, security);
    let status = resp.status_code();
    let crate::api::response::Response {
        headers: resp_headers,
        body,
        stream,
        ..
    } = resp;
    let mut out = h2_base_headers(false);
    out.extend(resp_headers);
    let Some(mut stream) = stream else {
        return h2_emit_full(resp_tx, notify, status, out, body).await;
    };
    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status,
            headers: out,
            end_stream: false,
        },
    )
    .await
    .is_err()
    {
        return (status, 0);
    }
    use crate::api::stream::BodyChunk;
    use futures::StreamExt;
    let mut sent = 0u64;
    let mut carry: Option<BodyChunk> = None;
    loop {
        let chunk = match carry.take() {
            Some(c) => c,
            None => match stream.next().await {
                Some(c) => c,
                None => break,
            },
        };
        let msg = match chunk {
            BodyChunk::Data(b) if b.is_empty() => continue,
            BodyChunk::Data(b) => {
                let b = crate::api::stream::coalesce(
                    b,
                    &mut stream,
                    crate::api::stream::COALESCE_MAX,
                    &mut carry,
                );
                sent += b.len() as u64;
                H2RespMsg::Body(b)
            }
            BodyChunk::Trailers(mut t) => {
                crate::api::dispatch::lowercase_names(&mut t);
                let _ = h2_send(resp_tx, notify, H2RespMsg::HandlerTrailers(t)).await;
                return (status, sent);
            }
            BodyChunk::Abort(reason) => {
                ftlog::debug!("[api] streaming response aborted: {}", reason);
                let _ = h2_send(
                    resp_tx,
                    notify,
                    H2RespMsg::Reset(http2::Http2ErrorCode::InternalError as u32),
                )
                .await;
                return (status, sent);
            }
        };
        if h2_send(resp_tx, notify, msg).await.is_err() {
            // クライアントがストリームを閉じた: ストリームを drop してハンドラ側へ伝える
            return (status, sent);
        }
    }
    // 送信端の drop で END_STREAM
    (status, sent)
}

/// バッファ経路の Proxy 処理（H1/HTTPS/H2C バックエンド）。戻り値 `(status, resp_size)`。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_proxy(
    ctx: &H2RequestCtx,
    upstream_group: &Arc<UpstreamGroup>,
    buffering_full: bool,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    prefix: &[u8],
    security: &SecurityConfig,
    cache: &Arc<cache::CacheConfig>,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64) {
    let method = &ctx.method[..];
    let req_path = &ctx.path[..];
    // クライアントの IP は局所変数に置かず `ctx` から読む（当たりを返す `await` と上流の `await` の両方をまたぐ
    // 局所変数はフューチャの共通部に上がり、どの待ちでも置き場を取る）

    // キャッシュ（HTTP/1.1・HTTP/3 と共有。F-257）。当たりは上流を選ぶ前に返す（返す要求で負荷分散の順番を
    // 進めない。B-481 と同じ）
    let mut cache_ctx: Option<Box<CacheSaveContext>> = match cache_lookup::lookup(
        cache,
        method,
        &ctx.authority,
        req_path,
        h2_header_pairs(&ctx.headers),
    ) {
        cache_lookup::CacheLookup::Bypass => None,
        cache_lookup::CacheLookup::Miss(c) => Some(c),
        cache_lookup::CacheLookup::Hit(hit) => {
            if hit.stale {
                spawn_background_revalidation(
                    &hit.key,
                    cache,
                    upstream_group,
                    security,
                    method,
                    req_path,
                    prefix,
                    h2_header_pairs(&ctx.headers),
                    ctx.client.ip(),
                );
            }
            match h2_serve_hit(resp_tx, notify, hit, security).await {
                Ok(r) => return r,
                // ディスクから読めなかった: エントリを消して上流から取り直す
                Err(hit) => Some(cache_lookup::refill(
                    cache,
                    hit,
                    &ctx.authority,
                    h2_header_pairs(&ctx.headers),
                )),
            }
        }
    };

    // F-97: Consistent Hash の header/cookie キーに対応（ストリーミング経路と同じ選び方。B-1129: 値を写さない）
    let server = match upstream_group.select_with_header_fn(ctx.client.ip(), |name| {
        ctx.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_ref())
    }) {
        Some(s) => s,
        None => {
            return h2_emit_gateway_error(resp_tx, notify, 502, cache_ctx.as_deref(), security)
                .await
        }
    };
    server.acquire();
    // HalfOpen のサーキットブレーカーのプローブを使う（結果を記録するか、記録しないなら返す。B-651）
    server.admit();
    if buffering_full {
        crate::metrics::record_buffering_used(&server.target.host);
    }
    // F-06・B-272: サーキットブレーカー・外れ値の排除へ結果を記録する（HTTP/1.1 と同じ）
    let finish = |result: (u16, u64)| {
        server.release();
        // 0 はクライアントの切断（上流の成否ではない。HalfOpen のプローブは返す。B-651）
        if result.0 != 0 {
            upstream_group.record_result(server, result.0 < 500);
        } else {
            upstream_group.record_unfinished(server);
        }
        result
    };
    let target = &server.target;

    let path_str = std::str::from_utf8(req_path).unwrap_or("/");
    let preserve_grpc_path = ctx
        .headers
        .iter()
        .any(|h| header_pair_is_grpc(&h.name, &h.value));
    let final_path_owned =
        compute_upstream_path(path_str, prefix, &target.path_prefix, preserve_grpc_path);
    let final_path = final_path_owned.as_str();

    // H2C バックエンドは HPACK 応答のため専用処理。
    if target.use_h2c || upstream_group.use_h2c() {
        let addr = target.conn_addr(); // F-170: UDS 対応（TCP は従来と不変）
        let addr = addr.as_str();
        let result = h2_proxy_h2c(
            ctx,
            addr,
            target,
            method,
            final_path.as_bytes(),
            security,
            buffering_full,
            compression,
            client_encoding,
            #[cfg(feature = "wasm")]
            wasm_modules,
            resp_tx,
            notify,
            cache_ctx.as_deref_mut(),
        )
        .await;
        return finish(result);
    }

    // F-175: HTTPS 上流は ALPN で HTTP/2 を試す（多重化接続）。上流が HTTP/1.1 を選べば
    // ネゴシエーションに使った接続を TLS プールへ入れて、下の HTTP/1.1 経路で使う。
    if target.h2_over_tls() {
        let tls_profile = upstream_group.tls_profile();
        let addr = target.conn_addr();
        let key = crate::http_utils::PoolKeyStr::tls_addr(addr.as_str(), target.sni(), tls_profile);
        let is_grpc = ctx
            .headers
            .iter()
            .any(|h| header_pair_is_grpc(&h.name, &h.value));
        let added = expanded_added_headers(
            security,
            ctx.client.ip(),
            &ctx.authority,
            std::str::from_utf8(req_path).unwrap_or("/"),
            ViaProto::Http2,
        );
        let headers_iter = ctx
            .headers
            .iter()
            .filter(|h| is_grpc || !h.name.eq_ignore_ascii_case(b"te"))
            .filter(|h| forward_allowed(security, &h.name) && added.keeps(&h.name))
            .map(|h| (h.name.as_ref(), h.value.as_ref()))
            .chain(added.iter());
        let body = (!ctx.body.is_empty()).then(|| ctx.body.clone());
        const LIMIT: usize = http2::upstream_mux::RELAY_THRESHOLD;
        // B-1354: 続きを待つ前に返してよいのは、本文が有り、その全体が要らない応答だけ
        let streamable = |resp: &http2::upstream_mux::H2cResponse| {
            !has_no_body(resp.status, method == b"HEAD")
                && !needs_whole_body(
                    resp,
                    method == b"HEAD",
                    buffering_full,
                    compression,
                    client_encoding,
                    #[cfg(feature = "wasm")]
                    wasm_modules,
                )
        };
        match http2::upstream_mux::request_https_buffered::<LIMIT, _, _>(
            target,
            key.as_str(),
            tls_profile,
            Duration::from_secs(security.backend_connect_timeout_secs),
            Duration::from_secs(security.idle_connection_timeout_secs),
            READ_TIMEOUT,
            method,
            final_path.as_bytes(),
            target.host.as_bytes(),
            headers_iter,
            body,
            crate::http_utils::is_idempotent_method(method),
            streamable,
        )
        .await
        {
            Ok(http2::upstream_mux::HttpsBuffered::H2(resp)) => {
                let result = h2_emit_upstream_response(
                    final_path.as_bytes(),
                    target,
                    ctx.start,
                    resp,
                    Some((compression, client_encoding)),
                    security,
                    #[cfg(feature = "wasm")]
                    wasm_modules,
                    resp_tx,
                    notify,
                    cache_ctx.as_deref_mut(),
                )
                .await;
                return finish(result);
            }
            Ok(http2::upstream_mux::HttpsBuffered::Http1(conn)) => {
                if let Some(conn) = conn {
                    HTTPS_POOL.with(|p| {
                        p.borrow_mut().put(
                            key.as_str(),
                            *conn,
                            security.max_idle_connections_per_host,
                            security.idle_connection_timeout_secs,
                        )
                    });
                }
            }
            Err(unfinished) => {
                let result = Box::pin(h2_finish_unfinished(
                    final_path.as_bytes(),
                    target,
                    ctx.start,
                    unfinished,
                    method == b"HEAD",
                    buffering_full,
                    compression,
                    client_encoding,
                    security,
                    #[cfg(feature = "wasm")]
                    wasm_modules,
                    resp_tx,
                    notify,
                    cache_ctx.as_deref_mut(),
                ))
                .await;
                return finish(result);
            }
        }
    }

    // H1/HTTPS バックエンドへの HTTP/1.1 リクエストを構築。
    let mut request = request_buf_get(1024);
    request.extend_from_slice(method);
    request.extend_from_slice(b" ");
    request.extend_from_slice(final_path.as_bytes());
    request.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    request.extend_from_slice(target.host.as_bytes());
    if !target.is_default_port() {
        request.extend_from_slice(b":");
        let mut port_buf = itoa::Buffer::new();
        request.extend_from_slice(port_buf.format(target.port).as_bytes());
    }
    request.extend_from_slice(b"\r\n");
    let added = expanded_added_headers(
        security,
        ctx.client.ip(),
        &ctx.authority,
        std::str::from_utf8(req_path).unwrap_or("/"),
        ViaProto::Http2,
    );
    write_h1_forward_headers(
        &mut request,
        ctx.headers
            .iter()
            .map(|h| (h.name.as_ref(), h.value.as_ref())),
        security,
        &added,
    );
    if !ctx.body.is_empty() {
        request.extend_from_slice(b"Content-Length: ");
        let mut len_buf = itoa::Buffer::new();
        request.extend_from_slice(len_buf.format(ctx.body.len()).as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    request.extend_from_slice(&ctx.body);

    let addr = target.conn_addr(); // F-170: UDS 対応（TCP は従来と不変）
    let addr = addr.as_str();

    let result = if target.use_tls {
        h2_proxy_https(
            ctx,
            addr,
            target.sni(),
            request,
            compression,
            client_encoding,
            security,
            upstream_group.tls_profile(),
            #[cfg(feature = "wasm")]
            wasm_modules,
            resp_tx,
            notify,
            buffering_full,
            cache_ctx.as_deref_mut(),
        )
        .await
    } else {
        h2_proxy_http(
            ctx,
            addr,
            request,
            compression,
            client_encoding,
            security,
            #[cfg(feature = "wasm")]
            wasm_modules,
            resp_tx,
            notify,
            buffering_full,
            cache_ctx.as_deref_mut(),
        )
        .await
    };
    finish(result)
}

/// HTTP/2 の要求ヘッダを (名前, 値) の組で読む（キャッシュの判定へ渡す。F-257）
#[cfg(feature = "http2")]
#[inline]
pub(crate) fn h2_header_pairs(
    headers: &[crate::http2::hpack::HeaderField],
) -> impl Iterator<Item = (&[u8], &[u8])> + Clone {
    headers.iter().map(|h| (h.name.as_ref(), h.value.as_ref()))
}

/// キャッシュの当たりを返す（F-257）。上流から中継する応答と同じく、自分の `server`・HTTP/3 の広告・応答ヘッダの
/// 方針・CORS を当てる（Proxy-Wasm の応答の段は通らない。HTTP/1.1 と同じ）。本文は写さずに渡す
#[cfg(feature = "http2")]
async fn h2_emit_cache_hit(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    hit: &cache_lookup::CacheHit,
    security: &SecurityConfig,
    body: Bytes,
) -> (u16, u64) {
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(
        hit.entry.headers.len() + security.add_response_header_bytes().len() + 4,
    );
    h2_push_base_headers(&mut headers, true);
    // `remove_response_headers` の `Server`・`Alt-Svc` は自分のものも消す（中継の応答と同じ）
    if !security.remove_response_headers.is_empty() {
        headers.retain(|(n, _)| !security.removes_response_header(n));
    }
    let own_server = headers.iter().any(|(n, _)| n.as_ref() == b"server");
    cache_lookup::push_hit_headers(&mut headers, hit, Some(security), own_server);
    crate::route_cors::apply_bytes(&mut headers, security);
    h2_emit_full(
        resp_tx,
        notify,
        cache_lookup::hit_status(hit),
        headers,
        body,
    )
    .await
}

/// バックエンド接続の EADDRNOTAVAIL 一時的失敗を指数バックオフでリトライして吸収する（B-44 第2段）。
///
/// F-116 のストリーム多重化により、スレッドあたり同時 ~250 ストリームが独立にバックエンド
/// 接続を新規 connect するようになった。プール上限引き上げ（B-44 第1段）後も、
/// コールドスタート/構成切り替え直後の**接続ストーム**（同時 ~1000 ストリームの一斉新規
/// connect）では `EADDRNOTAVAIL` が数秒間バースト的に発生し 502 化する。切り分けの結果、
/// 素の `connect(2)`（Python 実測）では同一条件で再現せず、TIME_WAIT も枯渇水準に達して
/// いない（カーネルのポート枯渇ではない）ため、veil の io_uring CONNECT 経路特有の事象
/// （バックエンド nginx の SYN/accept キュー飽和時の失敗が `EADDRNOTAVAIL` として表面化）
/// と推定している。nginx の `proxy_next_upstream` 相当の一時的失敗リトライとして、
/// `EADDRNOTAVAIL` の場合のみ 10ms → 40ms → 160ms の指数バックオフを挟み最大 4 試行
/// （リトライ 3 回）する（それ以外の connect エラーは従来どおり即時返却）。
///
/// このリトライは **接続失敗時のみ実行されるコールドパス**（ホットパスは初回 connect の
/// 成功経路）であり、追加アロケーションなし・待機は既存の io_uring タイマー
/// （`crate::runtime::timer::sleep`）による非同期待機のため、ホットパス絶対規則
/// （同期待機禁止・不要なアロケーション禁止）に反しない。
///
/// 戻り値: 接続成功で `Ok(TcpStream)`（成功時に `set_nodelay(true)` 済み）。
/// `timeout` 到達時は呼び出し側で 504 に区別できるよう `io::ErrorKind::TimedOut` を返す。
/// それ以外の connect エラー（最終リトライ失敗を含む）はそのまま返す（呼び出し側で 502）。
#[cfg(feature = "http2")]
pub(super) async fn connect_backend_with_retry(addr: &str) -> io::Result<TcpStream> {
    const BACKOFF_MS: [u64; 3] = [10, 40, 160];
    let mut attempt = 0usize;
    loop {
        match timeout(CONNECT_TIMEOUT, TcpStream::connect_str(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            // `ErrorKind::AddrNotAvailable` は Unix の `EADDRNOTAVAIL` / Windows の
            // `WSAEADDRNOTAVAIL` の両方へ標準ライブラリがマップするため、raw errno 比較
            // より移植性が高い（libc クレートは Windows 向けに errno 定数を定義しない）。
            Ok(Err(e)) if e.kind() == io::ErrorKind::AddrNotAvailable && attempt < 3 => {
                crate::runtime::timer::sleep(Duration::from_millis(BACKOFF_MS[attempt])).await;
                attempt += 1;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(io::Error::from(io::ErrorKind::TimedOut)),
        }
    }
}

/// ホストごとの新規 connect 並行数の上限（スレッドごと、B-44 第3段）。
#[cfg(feature = "http2")]
pub(super) const MAX_CONCURRENT_CONNECTS_PER_HOST: usize = 64;

/// ホストごとの新規 connect 並行数ゲート（B-44 第3段）。
///
/// 第2段のリトライ（10/40/160ms、最大 4 試行）で 5xx は約 1/3 に減ったが根絶できなかった。
/// h2load の反復切り替え時に in-flight だった ~900 接続がタスクキャンセルで破棄され、
/// 次反復の冒頭で数百規模の connect ストームが再発する。失敗 → 502 → クライアントが即座に
/// 次リクエストを発行、の自己持続でストームが数秒継続し、バックオフ合計 210ms では
/// 吸収できない。そこで **バックエンドへの新規 connect の同時実行数をホストごとに制限**する
/// 構造的修正を行う（Envoy の upstream circuit breaker `max_connections`/pending queue 相当）。
/// 新規 connect は 64/スレッドの波で進み、完了したリクエストの接続が返却され次第、
/// 待機ストリームは再利用側で満たされるため、EADDRNOTAVAIL の発生源
/// （数百規模の一斉 connect）自体が消える。
///
/// ゲートは **プールミス時のみ** 作動するコールドパスであり、プールヒット
/// （ホットパス）はゲートに一切触れない（ホットパス絶対規則に反しない）。
/// thread-per-core 構成のためスレッドローカルでロック不要。
#[cfg(feature = "http2")]
pub(super) struct ConnectGate {
    /// このスレッド上で進行中の新規 connect 数。
    in_flight: std::cell::Cell<usize>,
    /// スロット解放・プール返却を待つ待機者（待機者ごとの `Notify` を積む）。
    ///
    /// 設計原案はゲート共有の単一 `Notify` だったが、`Notify` は waker を 1 つしか
    /// 保持しないため、複数待機者では後着の poll が先着の waker を上書きし、
    /// 起こされない待機者が永久に停止する（lost wakeup）。待機者ごとに `Notify` を
    /// 積み、解放時に全員へブロードキャストする方式とする（キャンセル済み待機者の
    /// エントリが残っていても他の待機者を巻き込まない）。
    waiters: std::cell::RefCell<std::collections::VecDeque<crate::stream_channel::Notify>>,
}

#[cfg(feature = "http2")]
impl ConnectGate {
    fn new() -> Self {
        Self {
            in_flight: std::cell::Cell::new(0),
            waiters: std::cell::RefCell::new(std::collections::VecDeque::new()),
        }
    }

    /// 待機者全員を起こす（ブロードキャスト）。待機者はループ先頭でプール再取得を
    /// 試みるため、新規 connect ではなく返却された接続の再利用が優先される。
    fn notify_waiters(&self) {
        // wake() によるタスク再スケジュールが RefCell の再入借用と衝突しないよう、
        // キューを取り出してから借用を解放して通知する。
        let drained = std::mem::take(&mut *self.waiters.borrow_mut());
        for waiter in drained {
            waiter.notify();
        }
    }
}

/// [`ConnectGate`] の in_flight スロットを保持する RAII ガード（B-44 第3段）。
///
/// connect の成功・失敗・タイムアウト・タスクキャンセル（Future drop）のいずれの経路でも
/// Drop で必ずスロットを解放し、待機者を起こす（解放漏れなし）。
#[cfg(feature = "http2")]
pub(super) struct ConnectPermit {
    gate: std::rc::Rc<ConnectGate>,
}

#[cfg(feature = "http2")]
impl ConnectPermit {
    /// 空きスロットがあれば確保して permit を返す。満杯なら `None`。
    fn try_acquire(gate: &std::rc::Rc<ConnectGate>) -> Option<Self> {
        if gate.in_flight.get() < MAX_CONCURRENT_CONNECTS_PER_HOST {
            gate.in_flight.set(gate.in_flight.get() + 1);
            Some(Self { gate: gate.clone() })
        } else {
            None
        }
    }
}

#[cfg(feature = "http2")]
impl Drop for ConnectPermit {
    fn drop(&mut self) {
        self.gate.in_flight.set(self.gate.in_flight.get() - 1);
        self.gate.notify_waiters();
    }
}

#[cfg(feature = "http2")]
thread_local! {
    /// 接続先ホスト（addr）→ 新規 connect ゲート（B-44 第3段）。
    /// エントリは初回のプールミス時に生成される（コールドパス）。
    static CONNECT_GATES: std::cell::RefCell<
        std::collections::HashMap<String, std::rc::Rc<ConnectGate>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// ホストのゲートを取得する（なければ生成、コールドパス）。
/// `Rc` クローンはゲート取得時のみで、プールヒット経路はここに到達しない。
#[cfg(feature = "http2")]
pub(super) fn connect_gate(host: &str) -> std::rc::Rc<ConnectGate> {
    CONNECT_GATES.with(|g| {
        let mut map = g.borrow_mut();
        if let Some(gate) = map.get(host) {
            gate.clone()
        } else {
            let gate = std::rc::Rc::new(ConnectGate::new());
            map.insert(host.to_string(), gate.clone());
            gate
        }
    })
}

/// プール返却直後にゲート待機者を起こし、再利用の機会を与える（B-44 第3段）。
///
/// ゲート未生成（そのホストで新規 connect の競合が起きていない）または待機者ゼロなら
/// ハッシュ参照のみの no-op。`CONNECT_GATES` の借用は `Rc` クローンの同期区間で解放し、
/// 起こされたタスク側の再入借用と衝突しない。
#[cfg(feature = "http2")]
pub(super) fn notify_connect_gate_waiters(host: &str) {
    let gate = CONNECT_GATES.with(|g| g.borrow().get(host).cloned());
    if let Some(gate) = gate {
        gate.notify_waiters();
    }
}

/// ゲート付きバックエンド接続取得の結果（B-44 第3段）。
#[cfg(feature = "http2")]
pub(super) enum GateAcquire<P> {
    /// ゲート通過待ちの間にプールへ返却された接続を再利用した。
    Pooled(P),
    /// ゲートを通過して新規に確立した接続。
    Fresh(TcpStream),
}

/// プールミス時のバックエンド接続取得（新規 connect 並行数ゲート付き、B-44 第3段）。
///
/// ループ先頭で毎回プール（`pool_get`）を再試行し、ゲート通過待ちの間に返却された
/// 接続があれば新規 connect よりも優先して再利用する（これがストームを構造的に消す本質）。
/// プールミスかつ in_flight < [`MAX_CONCURRENT_CONNECTS_PER_HOST`] ならスロットを確保して
/// [`connect_backend_with_retry`]（第2段のリトライは安全網として維持）へ進み、満杯なら
/// スロット解放またはプール返却の通知を待って再ループする。
///
/// `RefCell` の借用はいずれも同期区間のみで、`.await` を跨いで保持しない。
/// 待機者の `Notify` 確保（`Rc` 1 個）は初回待機時のみで、以降の再待機では再利用する。
#[cfg(feature = "http2")]
pub(super) async fn acquire_backend_conn<P>(
    addr: &str,
    mut pool_get: impl FnMut() -> Option<P>,
) -> io::Result<GateAcquire<P>> {
    let gate = connect_gate(addr);
    let mut waiter: Option<crate::stream_channel::Notify> = None;
    loop {
        // ゲート通過待ちの間に返却された接続の再利用を最優先する
        if let Some(stream) = pool_get() {
            return Ok(GateAcquire::Pooled(stream));
        }
        if let Some(_permit) = ConnectPermit::try_acquire(&gate) {
            // 成功・失敗・キャンセルのすべての経路で permit の Drop がスロットを解放する
            return connect_backend_with_retry(addr)
                .await
                .map(GateAcquire::Fresh);
        }
        // 満杯: スロット解放かプール返却を待つ
        let w = waiter.get_or_insert_with(crate::stream_channel::Notify::new);
        gate.waiters.borrow_mut().push_back(w.clone());
        w.wait().await;
    }
}

/// H1 バックエンド（平文）へのプロキシ（プール再利用付き、B-28）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_proxy_http(
    _ctx: &H2RequestCtx,
    addr: &str,
    request: Vec<u8>,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    buffer_full: bool,
    // キャッシュの外れの要求の応答を取り込む（F-257）
    mut cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    // F-177: プールの接続が応答の前に切れていたら、冪等な要求に限り新しい接続で 1 回だけ再送する。
    // 要求バッファは write_all が返すものを使い回す（コピーしない）。
    let idempotent = request_line_is_idempotent(&request);
    // B-245: HEAD への応答は本文を持たない
    let is_head = request_is_head(&request);
    let mut request = request;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let first = attempt == 1;
        let pool_get = || {
            if first {
                HTTP_POOL.with(|p| p.borrow_mut().get(addr))
            } else {
                None
            }
        };
        let (mut backend, from_pool) = match pool_get() {
            Some(stream) => (stream, true),
            None => {
                // プールミス: 新規 connect 並行数ゲート経由で取得（B-44 第3段）
                match acquire_backend_conn(addr, pool_get).await {
                    Ok(GateAcquire::Pooled(stream)) => (stream, true),
                    Ok(GateAcquire::Fresh(stream)) => (stream, false),
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        crate::metrics::record_upstream_connect_error(
                            crate::metrics::UpstreamConnectError::Timeout,
                        );
                        request_buf_put(request);
                        return h2_emit_gateway_error(
                            resp_tx,
                            notify,
                            504,
                            cache.as_deref(),
                            security,
                        )
                        .await;
                    }
                    Err(e) => {
                        crate::metrics::record_upstream_connect_error(
                            crate::metrics::UpstreamConnectError::Error,
                        );
                        crate::logging::log_throttled!(
                            warn,
                            "[HTTP/2] Backend connect error: {}",
                            e
                        );
                        request_buf_put(request);
                        return h2_emit_gateway_error(
                            resp_tx,
                            notify,
                            502,
                            cache.as_deref(),
                            security,
                        )
                        .await;
                    }
                }
            }
        };
        let retry = from_pool && idempotent && first;

        // B-928: 大きい要求は、期限と早い応答の見張りを付けて書く。送り直しうる要求は、取り消した書き込みがバッファを
        // 持っていくので見張らない
        let (write, returned_request) = if request.len() <= UNGUARDED_REQUEST_MAX {
            let (res, returned) = backend.write_all(request).await;
            let write = if res.is_ok() {
                BufferedWrite::Sent
            } else {
                BufferedWrite::Broken
            };
            (write, returned)
        } else {
            write_buffered_request(&mut backend, request, !retry).await
        };
        request = returned_request;
        if write == BufferedWrite::Broken && retry {
            // 見張りつきで書いた要求は、打ち切りで空になる。送り直すのは、見張らずに書いた要求だけ
            debug_assert!(!request.is_empty());
            crate::metrics::record_retry(addr, "stale_connection");
            continue;
        }
        // B-885: 書き切れなくても、上流が先に書いた応答（413・401 など）があれば中継する。無ければ 502（期限で打ち切った
        // 書き込みは 504）。早い応答はキャッシュへ置かず、接続はプールへ戻さない
        let sent_all = write == BufferedWrite::Sent;
        if !sent_all {
            if let Some(ctx) = cache.as_deref_mut() {
                ctx.capture_aborted = true;
            }
        }
        let retry_on_empty = retry && sent_all;

        let (status, sent, reusable) = h2_relay_backend_response(
            &mut backend,
            compression,
            client_encoding,
            security,
            #[cfg(feature = "wasm")]
            wasm_modules,
            resp_tx,
            notify,
            retry_on_empty,
            is_head,
            buffer_full,
            cache.as_deref_mut(),
            if sent_all {
                READ_TIMEOUT
            } else {
                crate::pool::EARLY_REPLY_WAIT
            },
        )
        .await;
        if status == 0 && retry_on_empty {
            crate::metrics::record_retry(addr, "stale_connection");
            continue;
        }
        request_buf_put(request);
        if reusable && sent_all {
            HTTP_POOL.with(|p| {
                p.borrow_mut().put(
                    addr,
                    backend,
                    security.max_idle_connections_per_host,
                    security.idle_connection_timeout_secs,
                )
            });
            // 返却した接続をゲート待機者に再利用させる（B-44 第3段）
            notify_connect_gate_waiters(addr);
        }
        return (status, sent);
    }
}

/// HTTPS バックエンドへのプロキシ（TLS プール再利用付き、B-28）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_proxy_https(
    _ctx: &H2RequestCtx,
    addr: &str,
    sni: &str,
    request: Vec<u8>,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    tls_profile: crate::upstream_tls::TlsProfile,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    buffer_full: bool,
    // キャッシュの外れの要求の応答を取り込む（F-257）
    mut cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    let pool_key = crate::http_utils::PoolKeyStr::tls_addr(addr, sni, tls_profile);
    // F-177: プールの接続が応答の前に切れていたら、冪等な要求に限り新しい接続で 1 回だけ再送する。
    let idempotent = request_line_is_idempotent(&request);
    // B-245: HEAD への応答は本文を持たない
    let is_head = request_is_head(&request);
    let mut request = request;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let first = attempt == 1;
        let pool_get = || {
            if first {
                HTTPS_POOL.with(|p| p.borrow_mut().get(pool_key.as_str()))
            } else {
                None
            }
        };
        let (mut backend, from_pool) = match pool_get() {
            Some(stream) => (stream, true),
            None => {
                // プールミス: 新規 connect 並行数ゲート経由で取得（B-44 第3段）
                let acquired = match acquire_backend_conn(addr, pool_get).await {
                    Ok(acquired) => acquired,
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        crate::metrics::record_upstream_connect_error(
                            crate::metrics::UpstreamConnectError::Timeout,
                        );
                        request_buf_put(request);
                        return h2_emit_gateway_error(
                            resp_tx,
                            notify,
                            504,
                            cache.as_deref(),
                            security,
                        )
                        .await;
                    }
                    Err(e) => {
                        crate::metrics::record_upstream_connect_error(
                            crate::metrics::UpstreamConnectError::Error,
                        );
                        crate::logging::log_throttled!(
                            warn,
                            "[HTTP/2] Backend connect error: {}",
                            e
                        );
                        request_buf_put(request);
                        return h2_emit_gateway_error(
                            resp_tx,
                            notify,
                            502,
                            cache.as_deref(),
                            security,
                        )
                        .await;
                    }
                };
                match acquired {
                    GateAcquire::Pooled(stream) => (stream, true),
                    GateAcquire::Fresh(backend_tcp) => {
                        let tls_result = {
                            let connector = crate::config::tls_connector(tls_profile);
                            timeout(CONNECT_TIMEOUT, connector.connect(backend_tcp, sni)).await
                        };
                        match tls_result {
                            Ok(Ok(stream)) => (stream, false),
                            Ok(Err(e)) => {
                                warn!("[HTTP/2] TLS handshake error: {}", e);
                                request_buf_put(request);
                                return h2_emit_gateway_error(
                                    resp_tx,
                                    notify,
                                    502,
                                    cache.as_deref(),
                                    security,
                                )
                                .await;
                            }
                            Err(_) => {
                                request_buf_put(request);
                                return h2_emit_gateway_error(
                                    resp_tx,
                                    notify,
                                    504,
                                    cache.as_deref(),
                                    security,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        };
        let retry = from_pool && idempotent && first;

        // B-928: 大きい要求は、期限と早い応答の見張りを付けて書く。送り直しうる要求は、取り消した書き込みがバッファを
        // 持っていくので見張らない
        let (write, returned_request) = if request.len() <= UNGUARDED_REQUEST_MAX {
            let (res, returned) = backend.write_all(request).await;
            let write = if res.is_ok() {
                BufferedWrite::Sent
            } else {
                BufferedWrite::Broken
            };
            (write, returned)
        } else {
            write_buffered_request(&mut backend, request, !retry).await
        };
        request = returned_request;
        if write == BufferedWrite::Broken && retry {
            // 見張りつきで書いた要求は、打ち切りで空になる。送り直すのは、見張らずに書いた要求だけ
            debug_assert!(!request.is_empty());
            crate::metrics::record_retry(addr, "stale_connection");
            continue;
        }
        // B-885: 書き切れなくても、上流が先に書いた応答（413・401 など）があれば中継する。無ければ 502（期限で打ち切った
        // 書き込みは 504）。早い応答はキャッシュへ置かず、接続はプールへ戻さない
        let sent_all = write == BufferedWrite::Sent;
        if !sent_all {
            if let Some(ctx) = cache.as_deref_mut() {
                ctx.capture_aborted = true;
            }
        }
        let retry_on_empty = retry && sent_all;

        let (status, sent, reusable) = h2_relay_backend_response(
            &mut backend,
            compression,
            client_encoding,
            security,
            #[cfg(feature = "wasm")]
            wasm_modules,
            resp_tx,
            notify,
            retry_on_empty,
            is_head,
            buffer_full,
            cache.as_deref_mut(),
            if sent_all {
                READ_TIMEOUT
            } else {
                crate::pool::EARLY_REPLY_WAIT
            },
        )
        .await;
        if status == 0 && retry_on_empty {
            crate::metrics::record_retry(addr, "stale_connection");
            continue;
        }
        request_buf_put(request);
        if reusable && sent_all {
            HTTPS_POOL.with(|p| {
                p.borrow_mut().put(
                    pool_key.as_str(),
                    backend,
                    security.max_idle_connections_per_host,
                    security.idle_connection_timeout_secs,
                )
            });
            // 返却した接続をゲート待機者に再利用させる（ゲートは addr 単位、B-44 第3段）
            notify_connect_gate_waiters(addr);
        }
        return (status, sent);
    }
}

/// H2C バックエンドへのプロキシ（F-106 プール再利用 + gRPC トレイラー）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_proxy_h2c(
    _ctx: &H2RequestCtx,
    addr: &str,
    target: &ProxyTarget,
    method: &[u8],
    path: &[u8],
    security: &SecurityConfig,
    buffering_full: bool,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    // キャッシュの外れの要求の応答を取り込む（F-257）
    cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    let ctx = _ctx;
    let is_grpc_upstream = ctx
        .headers
        .iter()
        .any(|h| header_pair_is_grpc(&h.name, &h.value));
    // F-166/F-165(A2): フィルタ済みイテレータを直接渡す（中間 `Vec` の `collect()` を回避）。
    // ホップバイホップ・`te`（gRPC 以外）の除外は上流クライアント側（F-174）でも行う。
    let added = expanded_added_headers(
        security,
        ctx.client.ip(),
        &ctx.authority,
        std::str::from_utf8(&ctx.path).unwrap_or("/"),
        ViaProto::Http2,
    );
    let headers_iter = ctx
        .headers
        .iter()
        .filter(|h| is_grpc_upstream || !h.name.eq_ignore_ascii_case(b"te"))
        .filter(|h| forward_allowed(security, &h.name) && added.keeps(&h.name))
        .map(|h| (h.name.as_ref(), h.value.as_ref()))
        .chain(added.iter());

    // F-174: 多重化した上流 HTTP/2 接続（ワーカーごとのプール）でストリームを開く。
    let key = crate::http_utils::PoolKeyStr::plain_addr(addr);
    let body = (!ctx.body.is_empty()).then(|| ctx.body.clone());
    const LIMIT: usize = http2::upstream_mux::RELAY_THRESHOLD;
    // B-1354: 続きを待つ前に返してよいのは、本文が有り、その全体が要らない応答だけ
    let streamable = |resp: &http2::upstream_mux::H2cResponse| {
        !has_no_body(resp.status, method == b"HEAD")
            && !needs_whole_body(
                resp,
                method == b"HEAD",
                buffering_full,
                compression,
                client_encoding,
                #[cfg(feature = "wasm")]
                wasm_modules,
            )
    };
    let h2c_resp = match http2::upstream_mux::request_h2c_buffered::<LIMIT, _, _>(
        target,
        key.as_str(),
        Duration::from_secs(security.backend_connect_timeout_secs),
        Duration::from_secs(security.idle_connection_timeout_secs),
        READ_TIMEOUT,
        method,
        path,
        target.host.as_bytes(),
        headers_iter,
        body,
        crate::http_utils::is_idempotent_method(method),
        streamable,
    )
    .await
    {
        Ok(resp) => resp,
        Err(unfinished) => {
            return Box::pin(h2_finish_unfinished(
                path,
                target,
                ctx.start,
                unfinished,
                method == b"HEAD",
                buffering_full,
                compression,
                client_encoding,
                security,
                #[cfg(feature = "wasm")]
                wasm_modules,
                resp_tx,
                notify,
                cache,
            ))
            .await;
        }
    };
    // B-270: h2c の上流の応答も HTTP/1.1・TLS の h2 の上流と同じく圧縮する
    h2_emit_upstream_response(
        path,
        target,
        ctx.start,
        h2c_resp,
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

/// 上流 HTTP/2 からバッファ型で受けた応答を下流（HTTP/2）へ送る（h2c / TLS 上の h2 共通）。
///
/// `compress` が `Some` なら、gRPC 以外の応答に圧縮ネゴシエーションを適用する（F-175: HTTPS
/// 上流が HTTP/2 になっても HTTP/1.1 経路と同じく圧縮する）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_emit_upstream_response(
    path: &[u8],
    target: &ProxyTarget,
    started: Instant,
    h2c_resp: http2::upstream_mux::H2cResponse,
    compress: Option<(&CompressionConfig, crate::config::ClientAccept)>,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    // キャッシュの外れの要求: Wasm・圧縮の前の上流の応答を取り込み、送った後に保存する（F-257。トレーラの
    // ある応答は保存しない）
    mut cache: Option<&mut CacheSaveContext>,
) -> (u16, u64) {
    // path / target / started は gRPC メトリクスにだけ使う。
    #[cfg(not(feature = "grpc"))]
    let _ = (path, target, started);
    let mut h2c_resp = h2c_resp;
    // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（B-492）
    if cache_lookup::is_gateway_error(h2c_resp.status) {
        if let Some(r) = h2_emit_stale(resp_tx, notify, cache.as_deref(), security).await {
            return r;
        }
    }
    // F-166(B-2)/F-165(A3/A4): バックエンド応答の `Bytes` ヘッダをそのままムーブする
    // （従来の `(k.clone(), v.clone())` ディープコピーを排除）。
    let mut header_store: Vec<(Bytes, Bytes)> = std::mem::take(&mut h2c_resp.headers);
    // トレーラのある応答・Wasm で書き換える本文は保存しない（当たりは Wasm を通らない。HTTP/1.1 と同じ）
    #[cfg(feature = "wasm")]
    if super::compress::wasm_wants_response_body(wasm_modules) {
        cache = None;
    }
    if !h2c_resp.trailers.is_empty() {
        cache = None;
    }
    if let Some(ctx) = cache.as_deref_mut() {
        ctx.set_header_pairs(
            header_store.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
            h2c_resp.status,
        );
        ctx.append_body(&h2c_resp.body);
    }
    #[cfg_attr(not(feature = "wasm"), allow(unused_labels))] // `break` は Wasm の分岐だけ
    let header_store = 'head: {
        // F-285: Wasm の応答本文のフェーズ（受けるモジュールのあるルートだけ。圧縮の前。HEAD・gRPC は対象外）。
        // B-758: 本文の段を呼ぶ応答はここで分ける（下の経路のヘッダの段の `end_of_stream` は真）
        #[cfg(feature = "wasm")]
        if !matches!(h2c_resp.status, 100..=199 | 204 | 304)
            && super::compress::wasm_wants_response_body(wasm_modules)
            && !wasm_modules.request_is_head()
            && !header_store.iter().any(|(n, v)| {
                n.eq_ignore_ascii_case(b"content-type") && v.starts_with(b"application/grpc")
            })
        {
            h2_append_base_headers(&mut header_store, true);
            // 圧縮しない呼び出し（`compress` が `None`）は、圧縮の無い設定で通す
            let (compression, client_encoding) = compress.unwrap_or((
                crate::static_response::no_compression(),
                crate::config::ClientAccept::default(),
            ));
            // Wasm の本文の段の無い要求のフューチャに載せない（B-240 と同じ）
            match Box::pin(h2_wasm_filter_response(
                header_store,
                h2c_resp.status,
                std::mem::take(&mut h2c_resp.body),
                compression,
                client_encoding,
                security,
                wasm_modules,
                resp_tx,
                notify,
            ))
            .await
            {
                Ok((headers, body)) => {
                    h2c_resp.body = body;
                    break 'head headers;
                }
                Err(sent) => return sent,
            }
        }
        if let Some((compression, client_encoding)) = compress {
            let header = |name: &[u8]| {
                header_store
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
            };
            let content_type = header(b"content-type");
            let is_grpc = content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with(b"application/grpc"));
            let should = if is_grpc || h2c_resp.body.is_empty() {
                None
            } else {
                compression.should_compress(
                    client_encoding,
                    content_type.as_deref(),
                    Some(h2c_resp.body.len()),
                    header(b"content-encoding").as_deref(),
                    h2c_resp.status,
                    header_store.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
                )
            };
            if let Some(enc) = should {
                // 圧縮して返す応答は保存しない（HTTP/1.1 と同じ。F-257）
                cache = None;
                // 圧縮器が失敗したら、圧縮せずに送る（`Vary` は付ける。B-1235）
                if let Some(out) = compress_body_h2(&h2c_resp.body, enc, compression) {
                    h2c_resp.body = Bytes::from(out);
                    header_store.retain(|(n, _)| {
                        !n.eq_ignore_ascii_case(b"content-length")
                            && !n.eq_ignore_ascii_case(b"content-encoding")
                    });
                    weaken_etags(&mut header_store);
                    header_store.push((
                        Bytes::from_static(b"content-encoding"),
                        Bytes::from_static(enc.as_header_value()),
                    ));
                }
                header_store.push((
                    Bytes::from_static(b"vary"),
                    Bytes::from_static(b"Accept-Encoding"),
                ));
            }
        }
        h2_append_base_headers(&mut header_store, true);
        match h2_finish_upstream_headers::<false>(
            header_store,
            h2c_resp.status,
            security,
            #[cfg(feature = "wasm")]
            wasm_modules,
        )
        .await
        {
            Ok(h) => h,
            #[cfg(feature = "wasm")]
            Err(local) => return h2_emit_head_local(resp_tx, notify, local).await,
            // `wasm` の無いビルドの `HeadLocal` は値の無い型（B-895）
            #[cfg(not(feature = "wasm"))]
            Err(local) => match local {},
        }
    };

    let has_body = !h2c_resp.body.is_empty();
    let has_trailers = !h2c_resp.trailers.is_empty();
    let status = h2c_resp.status;
    let body_len = h2c_resp.body.len() as u64;

    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status,
            headers: header_store,
            end_stream: !has_body && !has_trailers,
        },
    )
    .await
    .is_err()
    {
        return (status, 0);
    }

    if has_body
        && h2_send(resp_tx, notify, H2RespMsg::Body(h2c_resp.body))
            .await
            .is_err()
    {
        return (status, body_len);
    }

    if let Some(ctx) = cache {
        ctx.save_to_cache().await;
    }

    if has_trailers {
        #[cfg(feature = "grpc")]
        {
            // gRPC トレイラー WASM フィルタ（F-133）: `grpc-status`/`grpc-message` の
            // 書き換えを許可する。`wasm_modules` が空なら早期 return（コスト増なし）。
            #[cfg(feature = "wasm")]
            let trailers = apply_h2_wasm_response_trailers(wasm_modules, h2c_resp.trailers).await;
            #[cfg(not(feature = "wasm"))]
            let trailers = h2c_resp.trailers;
            let mut grpc_status = 0u32;
            for (name, value) in &trailers {
                if name.as_ref() == b"grpc-status" as &[u8] {
                    if let Ok(s) = std::str::from_utf8(value) {
                        grpc_status = s.trim().parse().unwrap_or(0);
                    }
                }
            }
            // F-09: gRPC リクエストメトリクスを記録。
            let grpc_method = std::str::from_utf8(path).unwrap_or("");
            let mut status_buf = itoa::Buffer::new();
            let status_str = status_buf.format(grpc_status);
            crate::metrics::record_grpc_completion(grpc_method, status_str, &target.host, started);
            let _ = h2_send(resp_tx, notify, H2RespMsg::Trailers(trailers)).await;
        }
        #[cfg(not(feature = "grpc"))]
        {
            // gRPC feature 無効時はトレイラーをスキップ。
            let _ = &h2c_resp.trailers;
        }
    }

    (status, body_len)
}

/// 読み捨てる 1xx の合計の上限。1 つの見出しの上限（`MAX_HEADER_SIZE`）だけでは、1xx を送り続ける上流を止められない
#[cfg(feature = "http2")]
const MAX_INTERIM_TOTAL: usize = 64 * 1024;

/// B-884: `heap` の先頭の 1xx（101 を除く）を捨て、最終の応答の見出しが揃うまで読む。`Ok` の `Vec` の先頭は最終の応答。
/// `Ok` の状態は 200 以上だけ。101 は、アップグレードを頼んでいない要求への応答で、HTTP/2 の下流へは返せないので 502
/// （RFC 9113 §8.6。WebSocket の拡張 CONNECT はこの関数を通らない）。
/// `Err` は下流へ返すステータス（上流が閉じた・不正な見出し・上限超え・101 は 502、読みの時間切れは 504）。
/// 応答の 1xx が届いた後なので、呼び出し側は新しい接続で再送しない
#[cfg(feature = "http2")]
#[cold]
async fn h2_skip_interim_responses<B>(
    backend: &mut B,
    mut heap: Vec<u8>,
) -> Result<(Vec<u8>, crate::http_utils::ParsedResponse), u16>
where
    B: crate::runtime::io::AsyncReadRent + Unpin,
{
    let mut dropped = 0usize;
    loop {
        let before = heap.len();
        crate::http_utils::drain_interim_responses(&mut heap);
        dropped += before - heap.len();
        if let Some(parsed) = parse_http_response(&heap) {
            // 101 以外の 1xx は上で捨て切っている。残った 200 未満（101）は中継しない
            if parsed.status_code < 200 {
                return Err(502);
            }
            return Ok((heap, parsed));
        }
        if dropped > MAX_INTERIM_TOTAL
            || heap.len() > MAX_HEADER_SIZE
            || crate::http_utils::response_head_invalid(&heap)
        {
            return Err(502);
        }
        let (res, mut buf) = timeout(READ_TIMEOUT, backend.read(buf_get()))
            .await
            .map_err(|_| 504u16)?;
        match res {
            Ok(n) if n > 0 => {
                buf.set_valid_len(n);
                heap.extend_from_slice(buf.as_valid_slice());
                buf_put(buf);
            }
            _ => {
                buf_put(buf);
                return Err(502);
            }
        }
    }
}

/// バックエンド HTTP/1.1 レスポンスを受信して [`H2RespMsg`] としてメインループへ流す（F-116）。
///
/// 戻り値 `(status, sent, reusable)`。`reusable` はバックエンド接続をプールへ返せるか
/// （CL 全量消費 + 非 `Connection: close`。chunked/EOF/エラーは false）。
///
/// F-177: `retry_on_empty` が `true` のとき、応答の 1 バイト目より前に EOF / エラーになったら
/// 下流へエラーを送らずに `(0, 0, false)` を返す（呼び出し側が新しい接続で 1 回だけ再送する）。
#[cfg(feature = "http2")]
pub(super) async fn h2_relay_backend_response<B>(
    backend: &mut B,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    retry_on_empty: bool,
    is_head: bool,
    buffer_full: bool,
    // キャッシュの外れの要求の応答を取り込む（区切りどおりに終わった本文だけ保存する。F-257）
    mut cache: Option<&mut CacheSaveContext>,
    // 応答の最初の読み取りを待つ上限（ふつうは `READ_TIMEOUT`。B-886）
    head_wait: Duration,
) -> (u16, u64, bool)
where
    B: crate::runtime::io::AsyncReadRent + Unpin,
{
    // プールバッファを最後まで保持し、確実に返却する RAII ラッパー。
    // ヘッダーが 1 回目の read で完結した場合（大半のケース）は、このバッファを
    // そのままヘッダー/ボディの参照元として使い続け、`Vec` への確保・コピーを避ける。
    struct PooledBuf(Option<SafeReadBuffer>);
    impl PooledBuf {
        #[inline(always)]
        fn as_slice(&self) -> &[u8] {
            self.0
                .as_ref()
                .expect("PooledBuf holds a buffer until drop")
                .as_valid_slice()
        }

        /// バッファを消費し、有効データのみへ truncate した `Vec<u8>` を取り出す。
        ///
        /// プールへは返却しない（呼び出し側が `Bytes::from` で所有権を引き取り、
        /// ボディをゼロコピーで配る＝F-165 R4）。内部で `Option` を `take()` する
        /// ため、その後 `self` が drop されても `Drop::drop` は何もしない
        /// （`buf_put` は呼ばれない）。
        #[inline(always)]
        fn into_vec(mut self) -> Vec<u8> {
            self.0
                .take()
                .expect("PooledBuf holds a buffer until into_vec")
                .into_truncated()
        }
    }
    impl Drop for PooledBuf {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                buf_put(b);
            }
        }
    }

    // レスポンスデータの所有元。ヘッダーが複数回の read にまたがる稀なケースのみ
    // `Heap` に蓄積する（従来どおりの挙動）。
    enum RespData {
        Pooled(PooledBuf),
        Heap(Vec<u8>),
    }
    impl RespData {
        #[inline(always)]
        fn as_slice(&self) -> &[u8] {
            match self {
                RespData::Pooled(b) => b.as_slice(),
                RespData::Heap(v) => v.as_slice(),
            }
        }

        /// `self` を消費し、`body_start` 以降をボディとして `Bytes` で取り出す
        /// （F-165 R4）。`Bytes::from(Vec<u8>)` はヒープ確保をそのまま引き継ぐ
        /// ゼロコピー変換で、続く `.slice()` も参照カウント共有のみで memcpy
        /// しない。`RespData::Pooled` の場合、内部バッファはプール
        /// （`BUF_POOL`）へは返却されず、最後の `Bytes` 参照が落ちたときに
        /// 解放される（ヘッダー分のコピー削減と引き換えに、この 1 バッファ分は
        /// プールへ戻らない）。
        #[inline(always)]
        fn into_body_bytes(self, body_start: usize) -> Bytes {
            let full: Bytes = match self {
                RespData::Pooled(b) => Bytes::from(b.into_vec()),
                RespData::Heap(v) => Bytes::from(v),
            };
            full.slice(body_start..)
        }
    }

    // 1 回目の read はプールバッファへ直接行い、コピーせずその場でパースを試みる。
    // このパース結果をそのまま持ち回り、後段で同じヘッダーを二重に
    // parse_http_response し直さない（ヘッダーが 1 回で揃う大半のケースでの
    // 解析回数を「据え置き」、コピー削減分を無駄にしない）。
    let (data, parsed) = {
        let buf = buf_get();
        let (res, mut returned_buf) = match timeout(head_wait, backend.read(buf)).await {
            Ok(r) => r,
            Err(_) => {
                let (s, sz) =
                    h2_emit_gateway_error(resp_tx, notify, 504, cache.as_deref(), security).await;
                return (s, sz, false);
            }
        };
        let n = match res {
            Ok(n) if n > 0 => n,
            _ => {
                buf_put(returned_buf);
                if retry_on_empty {
                    return (0, 0, false);
                }
                let (s, sz) =
                    h2_emit_gateway_error(resp_tx, notify, 502, cache.as_deref(), security).await;
                return (s, sz, false);
            }
        };
        returned_buf.set_valid_len(n);

        match parse_http_response(returned_buf.as_valid_slice()) {
            Some(parsed) => (RespData::Pooled(PooledBuf(Some(returned_buf))), parsed),
            None => {
                // ヘッダーがこの read だけでは完結しなかった（稀）:
                // 従来どおり Vec へ蓄積し、揃うまで追加の read を繰り返す。
                let mut heap = Vec::with_capacity(BUF_SIZE);
                heap.extend_from_slice(returned_buf.as_valid_slice());
                buf_put(returned_buf);

                let parsed = loop {
                    if let Some(parsed) = parse_http_response(&heap) {
                        break parsed;
                    }
                    // B-234: ヘッダが 65 個以上・不正な応答は待たずに 502
                    if heap.len() > MAX_HEADER_SIZE
                        || crate::http_utils::response_head_invalid(&heap)
                    {
                        let (s, sz) =
                            h2_emit_gateway_error(resp_tx, notify, 502, cache.as_deref(), security)
                                .await;
                        return (s, sz, false);
                    }

                    let buf = buf_get();
                    let read_result = timeout(READ_TIMEOUT, backend.read(buf)).await;
                    let (res, mut returned_buf) = match read_result {
                        Ok(r) => r,
                        Err(_) => {
                            let (s, sz) = h2_emit_gateway_error(
                                resp_tx,
                                notify,
                                504,
                                cache.as_deref(),
                                security,
                            )
                            .await;
                            return (s, sz, false);
                        }
                    };
                    let n = match res {
                        Ok(0) => {
                            buf_put(returned_buf);
                            let (s, sz) = h2_emit_gateway_error(
                                resp_tx,
                                notify,
                                502,
                                cache.as_deref(),
                                security,
                            )
                            .await;
                            return (s, sz, false);
                        }
                        Ok(n) => n,
                        Err(_) => {
                            buf_put(returned_buf);
                            let (s, sz) = h2_emit_gateway_error(
                                resp_tx,
                                notify,
                                502,
                                cache.as_deref(),
                                security,
                            )
                            .await;
                            return (s, sz, false);
                        }
                    };
                    returned_buf.set_valid_len(n);
                    heap.extend_from_slice(returned_buf.as_valid_slice());
                    buf_put(returned_buf);
                };

                (RespData::Heap(heap), parsed)
            }
        }
    };

    // B-884: 200 未満は最終の応答にしない（1xx は読み捨て、101 は 502。最終の応答はこの比べ 1 つで通る）
    let (data, parsed) = if parsed.status_code < 200 {
        let head = data.as_slice().to_vec();
        // 元のプールのバッファは、本文の中継の間まで握らずにここで返す
        drop(data);
        match h2_skip_interim_responses(backend, head).await {
            Ok((heap, parsed)) => (RespData::Heap(heap), parsed),
            Err(error_status) => {
                let (s, sz) = h2_emit_gateway_error(
                    resp_tx,
                    notify,
                    error_status,
                    cache.as_deref(),
                    security,
                )
                .await;
                return (s, sz, false);
            }
        }
    } else {
        (data, parsed)
    };

    // B-246: Content-Length の食い違い・Transfer-Encoding との併記は本文の区切りが決まらないので 502
    if parsed.framing_invalid {
        warn!("[HTTP/2] Backend response has conflicting Content-Length / Transfer-Encoding");
        let (s, sz) = h2_emit_gateway_error(resp_tx, notify, 502, cache.as_deref(), security).await;
        return (s, sz, false);
    }
    // stale-if-error: 上流の 502・504 は中継せずに保存した応答を返す（上流の本文は読まない。B-492）
    if cache_lookup::is_gateway_error(parsed.status_code) {
        if let Some(r) = h2_emit_stale(resp_tx, notify, cache.as_deref(), security).await {
            return (r.0, r.1, false);
        }
    }
    // B-245: HEAD・1xx・204・304 は本文を持たない。B-246: TE は CL より優先
    let kind = parsed.body(is_head);
    // F-285: Wasm の応答本文のフェーズを受けるモジュールがあれば、本文を全部溜める下の経路を通す
    #[cfg(feature = "wasm")]
    let wasm_body =
        kind != ResponseBody::None && super::compress::wasm_wants_response_body(wasm_modules);
    #[cfg(not(feature = "wasm"))]
    let wasm_body = false;
    // Wasm で書き換える本文は保存しない（当たりは Wasm を通らないので、書き換える前の本文を返すことになる。
    // HTTP/1.1 と同じ。F-257）
    if wasm_body {
        cache = None;
    }
    // `buffering = "full"`: 本文を全部溜めてから送る（下の溜める経路。逐次送る分岐を通さない）。
    // 区切りどおりに終わらない本文は応答ヘッダの前に分かるので 502（HTTP/1.1・HTTP/3 と同じ）
    let collect_all = wasm_body || (buffer_full && kind != ResponseBody::None);

    {
        let status = parsed.status_code;
        let body_start = parsed.header_len;
        let response_buf = data.as_slice();
        let body = &response_buf[body_start..];

        let mut headers_storage = [httparse::EMPTY_HEADER; 64];
        let mut resp = httparse::Response::new(&mut headers_storage);
        let _ = resp.parse(response_buf);
        let content_type = resp
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-type"))
            .map(|h| h.value);
        let existing_encoding = resp
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-encoding"))
            .map(|h| h.value);

        let stream_compress_hint = if kind == ResponseBody::None {
            None
        } else {
            compression.should_compress(
                client_encoding,
                content_type,
                parsed.content_length,
                existing_encoding,
                status,
                resp.headers.iter().map(|h| (h.name.as_bytes(), h.value)),
            )
        };

        // 非圧縮 + CL 既知（本文の無い応答は 0）→ 逐次ストリーミング。
        if stream_compress_hint.is_none() && !collect_all {
            // B-281: 長さ不明（上流が閉じるまで）の応答も溜めずに逐次送る（SSE 等が届かない・
            // 本文の大きさだけメモリを使うのを防ぐ）。`usize::MAX` は「閉じるまで」の印。
            let until_close = kind == ResponseBody::UntilClose;
            let content_len = match kind {
                ResponseBody::None => Some(0),
                ResponseBody::Length(cl) => Some(cl),
                ResponseBody::UntilClose => Some(usize::MAX),
                _ => None,
            };
            if let Some(content_len) = content_len {
                // 終端の後ろにバイトがある上流接続は再利用しない
                let extra = body.len() > content_len;
                let mut headers = h2_base_headers(true);
                let own_server = h2_has_own_server(&headers);
                for header in resp.headers.iter() {
                    if header.name.is_empty() {
                        continue;
                    }
                    if header.name.eq_ignore_ascii_case("connection")
                        || header.name.eq_ignore_ascii_case("keep-alive")
                        || header.name.eq_ignore_ascii_case("transfer-encoding")
                        || header.name.eq_ignore_ascii_case("upgrade")
                        || (own_server && header.name.eq_ignore_ascii_case("server"))
                    {
                        continue;
                    }
                    headers.push((
                        Bytes::copy_from_slice(header.name.as_bytes()),
                        Bytes::copy_from_slice(header.value),
                    ));
                }
                // ヘッダー抽出（上のループ）が済んだ時点で `data`（= `response_buf`/
                // `body` の借用元）はもう参照されないため、ここで `Bytes` へ消費
                // 変換してゼロコピーでボディを渡す（F-165 R4）。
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
                    // 上流の本文は読まないので上流の接続は戻さない（B-300）
                    #[cfg(feature = "wasm")]
                    Err(local) => {
                        let (s, sz) = h2_emit_head_local(resp_tx, notify, local).await;
                        return (s, sz, false);
                    }
                    #[cfg(not(feature = "wasm"))]
                    Err(local) => match local {},
                };
                // 閉じるまでの本文は保存しない（HTTP/1.1 と同じ）
                let mut cache = if until_close { None } else { cache };
                if let Some(ctx) = cache.as_deref_mut() {
                    h2_capture_h1_head(ctx, resp.headers, status);
                }
                let initial_body = data.into_body_bytes(body_start);
                let (sent, ok) = h2_stream_body_cl(
                    resp_tx,
                    notify,
                    status,
                    headers,
                    backend,
                    initial_body,
                    content_len,
                    until_close,
                    cache,
                )
                .await;
                let reusable = ok
                    && !until_close
                    && sent == content_len as u64
                    && !extra
                    && !parsed.is_connection_close;
                return (status, sent, reusable);
            }
        }

        // 非圧縮 + chunked → ゼロコピー逐次デコード転送。
        if stream_compress_hint.is_none() && !collect_all && kind == ResponseBody::Chunked {
            let mut headers = h2_base_headers(true);
            let own_server = h2_has_own_server(&headers);
            for header in resp.headers.iter() {
                if header.name.is_empty() {
                    continue;
                }
                if header.name.eq_ignore_ascii_case("connection")
                    || header.name.eq_ignore_ascii_case("keep-alive")
                    || header.name.eq_ignore_ascii_case("transfer-encoding")
                    || header.name.eq_ignore_ascii_case("upgrade")
                    || header.name.eq_ignore_ascii_case("content-length")
                    || (own_server && header.name.eq_ignore_ascii_case("server"))
                {
                    continue;
                }
                headers.push((
                    Bytes::copy_from_slice(header.name.as_bytes()),
                    Bytes::copy_from_slice(header.value),
                ));
            }
            // 同上（F-165 R4）: ヘッダー抽出後に `data` を `Bytes` へ消費変換する。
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
                Err(local) => {
                    let (s, sz) = h2_emit_head_local(resp_tx, notify, local).await;
                    return (s, sz, false);
                }
                #[cfg(not(feature = "wasm"))]
                Err(local) => match local {},
            };
            if let Some(ctx) = cache.as_deref_mut() {
                h2_capture_h1_head(ctx, resp.headers, status);
            }
            let initial_body = data.into_body_bytes(body_start);
            let sent = h2_stream_body_chunked(
                resp_tx,
                notify,
                status,
                headers,
                backend,
                initial_body,
                cache,
            )
            .await;
            return (status, sent, false);
        }

        // 圧縮あり / 長さ不明 → 全読み込み後に（必要なら圧縮して）送信。
        // B-244: 区切りどおりに終わらなかった本文は完結した応答に見せず 502（HEADERS は未送出）。
        // 以前は長さ不明の応答で最初の読み込みしか送らず、途中で止まった本文も送っていた
        let Some((final_body, extra)) = collect_response_body(backend, kind, body).await else {
            let (s, sz) =
                h2_emit_gateway_error(resp_tx, notify, 502, cache.as_deref(), security).await;
            return (s, sz, false);
        };
        let backend_reusable = !extra
            && !parsed.is_connection_close
            && matches!(kind, ResponseBody::Length(_) | ResponseBody::Chunked);
        // キャッシュ: Wasm・圧縮の前の本文を取り込む（閉じるまでの本文は保存しない。HTTP/1.1 と同じ）
        if !matches!(kind, ResponseBody::Length(_) | ResponseBody::Chunked) {
            cache = None;
        }
        if let Some(ctx) = cache.as_deref_mut() {
            h2_capture_h1_head(ctx, resp.headers, status);
        }
        let final_body = cache_lookup::capture(cache.as_deref_mut(), final_body);
        // F-285: 溜めた本文へ Wasm の応答本文のフェーズをかける（圧縮の前）。B-758: 本文の段を呼ぶ応答はここで分ける
        // （下の経路のヘッダの段の `end_of_stream` は真）
        #[cfg(feature = "wasm")]
        if wasm_body {
            let mut headers = h2_base_headers(true);
            let own_server = h2_has_own_server(&headers);
            for header in resp.headers.iter() {
                if header.name.is_empty()
                    || header.name.eq_ignore_ascii_case("connection")
                    || header.name.eq_ignore_ascii_case("keep-alive")
                    || header.name.eq_ignore_ascii_case("transfer-encoding")
                    || header.name.eq_ignore_ascii_case("upgrade")
                    || (own_server && header.name.eq_ignore_ascii_case("server"))
                {
                    continue;
                }
                headers.push((
                    Bytes::copy_from_slice(header.name.as_bytes()),
                    Bytes::copy_from_slice(header.value),
                ));
            }
            // Wasm の本文の段の無い要求のフューチャに載せない（B-240 と同じ）
            let (s, sz) = match Box::pin(h2_wasm_filter_response(
                headers,
                status,
                Bytes::from(final_body),
                compression,
                client_encoding,
                security,
                wasm_modules,
                resp_tx,
                notify,
            ))
            .await
            {
                Ok((headers, body)) => h2_emit_full(resp_tx, notify, status, headers, body).await,
                Err(sent) => sent,
            };
            return (s, sz, backend_reusable);
        }

        let should_compress = compression.should_compress(
            client_encoding,
            content_type,
            Some(final_body.len()),
            existing_encoding,
            status,
            resp.headers.iter().map(|h| (h.name.as_bytes(), h.value)),
        );
        // 圧縮して返す応答は保存しない（HTTP/1.1 と同じ。F-257）
        if should_compress.is_some() {
            cache = None;
        }

        // 圧縮器が失敗したら `None` で、圧縮せずに送る（`Vary` は付ける。B-1235）
        let compressed =
            should_compress.and_then(|enc| compress_body_h2(&final_body, enc, compression));
        let mut headers = h2_base_headers(true);
        let own_server = h2_has_own_server(&headers);
        if let Some(enc) = should_compress {
            let encoding_name: &'static [u8] = match enc {
                AcceptedEncoding::Zstd => b"zstd",
                AcceptedEncoding::Brotli => b"br",
                AcceptedEncoding::Gzip => b"gzip",
                AcceptedEncoding::Deflate => b"deflate",
                AcceptedEncoding::Identity => b"",
            };
            if !encoding_name.is_empty() {
                if compressed.is_some() {
                    headers.push((
                        Bytes::from_static(b"content-encoding"),
                        Bytes::from_static(encoding_name),
                    ));
                }
                headers.push((
                    Bytes::from_static(b"vary"),
                    Bytes::from_static(b"Accept-Encoding"),
                ));
            }
        }
        for header in resp.headers.iter() {
            if header.name.is_empty() {
                continue;
            }
            if header.name.eq_ignore_ascii_case("connection")
                || header.name.eq_ignore_ascii_case("keep-alive")
                || header.name.eq_ignore_ascii_case("transfer-encoding")
                || header.name.eq_ignore_ascii_case("upgrade")
                || (own_server && header.name.eq_ignore_ascii_case("server"))
            {
                continue;
            }
            if compressed.is_some()
                && (header.name.eq_ignore_ascii_case("content-length")
                    || header.name.eq_ignore_ascii_case("content-encoding"))
            {
                continue;
            }
            // 応答ヘッダはパース元バッファ（プールへ返却される）を参照しているため、
            // `Bytes::copy_from_slice` による 1 回のコピーが必要（従来の `to_vec()` と同等）。
            headers.push((
                Bytes::copy_from_slice(header.name.as_bytes()),
                Bytes::copy_from_slice(header.value),
            ));
        }
        if compressed.is_some() {
            weaken_etags(&mut headers);
        }

        let response_body = compressed.unwrap_or(final_body);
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
            // 本文は読み切っている
            #[cfg(feature = "wasm")]
            Err(local) => {
                let (s, sz) = h2_emit_head_local(resp_tx, notify, local).await;
                return (s, sz, backend_reusable && !parsed.is_connection_close);
            }
            #[cfg(not(feature = "wasm"))]
            Err(local) => match local {},
        };
        let (status2, sent) =
            h2_emit_full(resp_tx, notify, status, headers, Bytes::from(response_body)).await;
        if let Some(ctx) = cache {
            ctx.save_to_cache().await;
        }
        (
            status2,
            sent,
            backend_reusable && !parsed.is_connection_close,
        )
    }
}

/// 上流の HTTP/1.1 の応答の見出しをキャッシュの保存へ取り込む（F-257）。HTTP/2 へ中継する本文は chunked の枠を
/// 解いたものなので `Transfer-Encoding` は除く（`Content-Length` は保存のときに本文の長さで付け直す）
#[cfg(feature = "http2")]
fn h2_capture_h1_head(ctx: &mut CacheSaveContext, headers: &[httparse::Header<'_>], status: u16) {
    ctx.set_header_pairs(
        headers
            .iter()
            .filter(|h| !h.name.is_empty() && !h.name.eq_ignore_ascii_case("transfer-encoding"))
            .map(|h| (h.name.as_bytes(), h.value)),
        status,
    );
}

/// 非圧縮・CL 既知ボディを [`H2RespMsg::Body`] として逐次転送する。戻り値 `(sent, ok)`。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_stream_body_cl<B>(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    status: u16,
    headers: Vec<(Bytes, Bytes)>,
    backend: &mut B,
    initial_body: Bytes,
    content_length: usize,
    until_close: bool,
    // キャッシュの外れの要求: 送った本文を取り込み、全部を送れたら保存する（F-257）
    mut cache: Option<&mut CacheSaveContext>,
) -> (u64, bool)
where
    B: crate::runtime::io::AsyncReadRent + Unpin,
{
    let empty = content_length == 0;
    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status,
            headers,
            end_stream: empty,
        },
    )
    .await
    .is_err()
    {
        return (0, false);
    }
    if empty {
        return (0, true);
    }

    let mut remaining = content_length;
    let init_len = initial_body.len().min(remaining);
    if init_len > 0 {
        // ゼロコピー: `initial_body` は `RespData::into_body_bytes` が
        // `Bytes::from(Vec<u8>)` で引き継いだ所有データなので、`.slice()`
        // （参照カウント共有）で送るだけで memcpy しない（F-165 R4）。
        if let Some(ctx) = cache.as_deref_mut() {
            ctx.append_body(&initial_body[..init_len]);
        }
        if h2_send(
            resp_tx,
            notify,
            H2RespMsg::Body(initial_body.slice(0..init_len)),
        )
        .await
        .is_err()
        {
            return ((content_length - remaining) as u64, false);
        }
        remaining -= init_len;
    }

    while remaining > 0 {
        let buf = body_buf_get();
        let (res, mut returned_buf) = match timeout(READ_TIMEOUT, backend.read(buf)).await {
            Ok(r) => r,
            Err(_) => {
                // タイムアウト: HEADERS 送出済みのため RST_STREAM で打ち切る（旧 send_rst_stream 相当）。
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return ((content_length - remaining) as u64, false);
            }
        };
        let n = match res {
            Ok(0) if until_close => {
                // 閉じるまでの本文: 区切りどおりに閉じたら完了。TLS で close_notify の無い切断は
                // 切り詰めなので完結に見せずリセットする（F-282）
                body_buf_put(returned_buf);
                let sent = (content_length - remaining) as u64;
                if backend.eof_was_clean() {
                    return (sent, true);
                }
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return (sent, false);
            }
            Ok(0) => {
                // content-length 未達でバックエンド切断: 切り詰めを完結した応答に見せないよう
                // END_STREAM ではなくリセットで打ち切る（HTTP/3 と同じ。B-282）
                body_buf_put(returned_buf);
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return ((content_length - remaining) as u64, false);
            }
            Ok(n) => n,
            Err(_) => {
                body_buf_put(returned_buf);
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return ((content_length - remaining) as u64, false);
            }
        };
        let take = n.min(remaining);
        // 読み込んだ n バイトを丸ごとゼロコピーで切り出す（split_to().freeze()）。
        // content-length を超えて読めた場合（take < n、稀）のみさらに
        // `.slice()` で先頭 take バイトへ絞る（これも参照カウント複製のみ）。
        let frozen = returned_buf.split_to(n).freeze();
        let chunk = if take == n {
            frozen
        } else {
            frozen.slice(0..take)
        };
        let chunk = cache_lookup::capture(cache.as_deref_mut(), chunk);
        let send_ok = h2_send(resp_tx, notify, H2RespMsg::Body(chunk))
            .await
            .is_ok();
        // `chunk` は上の送出で消費済み。`returned_buf`（残り部分）は同じ確保を
        // 参照カウントで共有しているだけの別オブジェクトなので、送出後に
        // ここで初めてプールへ返却を試みる（body_buf_put が一意所有かどうかを
        // 判定し、まだ他所から参照されていればプールへは戻さず drop する）。
        body_buf_put(returned_buf);
        if !send_ok {
            return ((content_length - remaining) as u64, false);
        }
        remaining -= take;
    }
    if let Some(ctx) = cache {
        ctx.save_to_cache().await;
    }
    (content_length as u64, true)
}

/// 非圧縮・chunked ボディを `next_data_span` でデコードしつつ逐次転送する。戻り値 `sent`。
#[cfg(feature = "http2")]
pub(super) async fn h2_stream_body_chunked<B>(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    status: u16,
    headers: Vec<(Bytes, Bytes)>,
    backend: &mut B,
    initial_body: Bytes,
    // キャッシュの外れの要求: 枠を解いた本文を取り込み、終端のチャンクまで送れたら保存する（F-257）
    mut cache: Option<&mut CacheSaveContext>,
) -> u64
where
    B: crate::runtime::io::AsyncReadRent + Unpin,
{
    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status,
            headers,
            end_stream: false,
        },
    )
    .await
    .is_err()
    {
        return 0;
    }

    let mut decoder = crate::http_utils::ChunkedDecoder::new_unlimited();
    let mut sent: u64 = 0;

    match h2_drain_chunked_to_msg(
        resp_tx,
        notify,
        &mut decoder,
        &initial_body,
        &mut sent,
        cache.as_deref_mut(),
    )
    .await
    {
        H2ChunkDrain::Complete => {
            if let Some(ctx) = cache {
                ctx.save_to_cache().await;
            }
            return sent;
        }
        H2ChunkDrain::Stopped => return sent,
        H2ChunkDrain::NeedMore => {}
    }

    loop {
        let buf = body_buf_get();
        let (res, mut returned_buf) = match timeout(READ_TIMEOUT, backend.read(buf)).await {
            Ok(r) => r,
            Err(_) => {
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return sent;
            }
        };
        let n = match res {
            Ok(0) => {
                // 終端チャンク前に切断: 切り詰めなのでリセットで打ち切る（B-282）
                body_buf_put(returned_buf);
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return sent;
            }
            Ok(n) => n,
            Err(_) => {
                body_buf_put(returned_buf);
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(2)).await;
                return sent;
            }
        };
        // 読み込んだ n バイトをゼロコピーで切り出す（split_to().freeze()）。
        let frozen = returned_buf.split_to(n).freeze();
        let drain = h2_drain_chunked_to_msg(
            resp_tx,
            notify,
            &mut decoder,
            &frozen,
            &mut sent,
            cache.as_deref_mut(),
        )
        .await;
        drop(frozen);
        // 送出（内部で複数チャンクへ分割されうる）が終わった後にプールへの
        // 返却を試みる（h2_stream_body_cl と同じ理由。body_buf_put 参照）。
        body_buf_put(returned_buf);
        match drain {
            H2ChunkDrain::Complete => {
                if let Some(ctx) = cache {
                    ctx.save_to_cache().await;
                }
                return sent;
            }
            H2ChunkDrain::Stopped => return sent,
            H2ChunkDrain::NeedMore => {}
        }
    }
}

/// chunked デコード 1 バッファ分の結果。
#[cfg(feature = "http2")]
pub(super) enum H2ChunkDrain {
    NeedMore,
    /// 終端のチャンクまで読んだ
    Complete,
    /// 送れなかった・枠の上限を超えた（本文は途中まで）
    Stopped,
}

/// 1 入力バッファ分の chunked をデコードして [`H2RespMsg::Body`] として送出する。
#[cfg(feature = "http2")]
pub(super) async fn h2_drain_chunked_to_msg(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    decoder: &mut crate::http_utils::ChunkedDecoder,
    data: &Bytes,
    sent: &mut u64,
    mut cache: Option<&mut CacheSaveContext>,
) -> H2ChunkDrain {
    let mut pos = 0;
    while pos < data.len() {
        let span = decoder.next_data_span(&data[pos..]);
        if span.data_len > 0 {
            let start = pos + span.data_start;
            // ゼロコピー: `data` は呼び出し側が所有する `Bytes`（プール由来の
            // `BytesMut::split_to().freeze()` または初回ヘッダー読み込みバッファ）
            // への参照カウント共有スライス（F-165 R4、以前は毎回 `Bytes::copy_from_slice`）。
            let chunk = cache_lookup::capture(
                cache.as_deref_mut(),
                data.slice(start..start + span.data_len),
            );
            if h2_send(resp_tx, notify, H2RespMsg::Body(chunk))
                .await
                .is_err()
            {
                return H2ChunkDrain::Stopped;
            }
            *sent += span.data_len as u64;
        }
        pos += span.consumed;
        if span.limit_exceeded {
            return H2ChunkDrain::Stopped;
        }
        if span.complete {
            return H2ChunkDrain::Complete;
        }
        if span.consumed == 0 {
            break;
        }
    }
    H2ChunkDrain::NeedMore
}

/// SendFile バックエンドのファイル配信をメッセージ化する（F-116）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_sendfile(
    ctx: &H2RequestCtx,
    // ルートのハンドル（B-621。要求はこのハンドルの下だけを開く）
    root: &cache::RootBinding,
    is_dir: bool,
    index_file: Option<&str>,
    prefix: &[u8],
    security: &SecurityConfig,
    compression: &CompressionConfig,
    open_file_cache_config: Option<&cache::OpenFileCacheConfig>,
    static_file_cache_config: Option<&cache::StaticContentCacheRouteConfig>,
    precompressed: crate::config::Precompressed,
    #[cfg(feature = "wasm")] wasm_modules: &crate::wasm_plugin_config::WasmModules,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64) {
    let path_str_raw = std::str::from_utf8(&ctx.path).unwrap_or("/");
    let path_str = if let Some(qpos) = path_str_raw.find('?') {
        &path_str_raw[..qpos]
    } else {
        path_str_raw
    };
    let prefix_str = std::str::from_utf8(prefix).unwrap_or("");
    let remainder: &str = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
        &path_str[prefix_str.len()..]
    } else {
        path_str
    };

    // B-419: 空のセグメント（`//`）のあるパスは配信しない（ルートの選択は `//` を潰さない）
    if crate::http_utils::path_has_empty_segment(path_str) {
        return h2_emit_error(resp_tx, notify, 404, b"Not Found").await;
    }

    // B-396: Windows のドライブ等でルートを置き換えるサブパスも断る
    if remainder.contains("..")
        || !crate::http_utils::is_plain_relative_subpath(remainder.trim_start_matches('/'))
    {
        return h2_emit_error(resp_tx, notify, 403, b"Forbidden").await;
    }

    // ルートのハンドル（ワーカーの表から借りる。差し替わっていれば最新。まだ開いていなければ offload で開く。開けなければ 404）
    let root = match root.current() {
        Some(r) => r,
        None => match root.open_closed().await {
            Some(r) => r,
            None => return h2_emit_error(resp_tx, notify, 404, b"Not Found").await,
        },
    };
    let rel: &str = if is_dir {
        remainder.trim_start_matches('/')
    } else {
        match root.file_name() {
            Some(name) if remainder.trim_matches('/').is_empty() => name,
            _ => return h2_emit_error(resp_tx, notify, 404, b"Not Found").await,
        }
    };

    let content_cfg = cache::effective_static_content_cache_config(static_file_cache_config);

    // B-65（続き）: まず `open_static_file` を 1 回呼ぶ（両キャッシュヒット時は offload ゼロ。メタデータと本体を
    // 1 回の offload で得る）。B-621: 開くのはこのルートのハンドルの下だけ（それ自体が封じ込め。事後の検査は無い）
    // B-584: ルートの監視の世代はファイルを開く前に読み、圧縮結果のキャッシュへ入れる結果に付ける（事前圧縮の兄弟を
    // 使うかの確かめにも使う）
    let read = cache::ReadStamp::of_route(open_file_cache_config, &content_cfg);
    // F-361: キャッシュの鍵のハッシュは要求ごとに 1 回求め、同じ要求のキャッシュで使い回す
    let at = cache::At::new(&root, rel).hashed();
    let sreq = crate::static_response::StaticRequest::from_headers(
        &ctx.method,
        ctx.headers
            .iter()
            .map(|h| (h.name.as_ref(), h.value.as_ref())),
    );
    // B-936: 本体が要らないかもしれない要求（HEAD・条件つき・範囲）では、64 KiB 超のファイルを開くだけにする。B-948: 事前圧縮の
    // 兄弟があるかもしれない要求では、その大きさのファイルの兄弟を同じ仕事の中で探す
    let force_vary = !precompressed.is_empty();
    let need = |rel: &str| sreq.body_need(precompressed, compression, rel);
    let first_result =
        cache::open_static_file(at, open_file_cache_config, &content_cfg, need).await;

    // F-169: 圧縮結果キャッシュのキーに使う「実際に配信する名前」（ディレクトリで index ファイルへフォールバックした
    // 場合は index 側の名前）。B-584: どのファイルか（装置と inode）も持つ（圧縮結果のキャッシュの同一性に入れる）。
    // F-361: エントリ（MIME・検証子）は要求が持つ参照から借りる（ワーカーの索引の参照なら複製はこのスレッドの参照カウントだけ）
    // F-408: 本体のキャッシュに入らない大きいファイル（`Open`）は、別の（箱に入れた）フューチャが塊で読んで送る
    // （閉包にすると、使わない要求のフューチャにも捕まえた参照が載るのでマクロで作る）
    macro_rules! static_route {
        () => {
            H2StaticRoute {
                security,
                compression,
                open_file_cache_config,
                content_cfg: &content_cfg,
                precompressed,
                read,
                #[cfg(feature = "wasm")]
                wasm_modules,
                resp_tx,
                notify,
            }
        };
    }
    let idx_rel: String;
    // 最後の値は、事前圧縮の兄弟を（これから）探すか
    let (info, data, served_at, look) = match first_result {
        Some(cache::StaticFileOutcome::File(info, data)) => (info, data, at, force_vary),
        Some(cache::StaticFileOutcome::Alone(info, data)) => (info, data, at, false),
        Some(cache::StaticFileOutcome::Open(info)) => {
            return h2_open_file_task(static_route!(), sreq, at, info, None).await;
        }
        Some(cache::StaticFileOutcome::Sibling(info, found)) => {
            return h2_open_file_task(static_route!(), sreq, at, info, Some(found)).await;
        }
        Some(cache::StaticFileOutcome::Directory(_)) => {
            // ディレクトリの場合は同じハンドルの下のインデックスファイルでもう一度呼ぶ。B-621 の 3 回目（R3-C）: 1 つのファイルの
            // ルートは通常のファイルだけを配る（名前がディレクトリ等なら索引へ回らず 404。この冷たい腕の中だけで分け、
            // ファイルの経路の分岐と待ちの段は変えない）
            let filename = index_file.unwrap_or("index.html");
            let index_rel: &str = if rel.is_empty() {
                filename
            } else {
                idx_rel = format!("{}/{}", rel.trim_end_matches('/'), filename);
                &idx_rel
            };
            let idx_at = cache::At::new(&root, index_rel).hashed();
            let idx = if is_dir {
                cache::open_static_file(idx_at, open_file_cache_config, &content_cfg, need).await
            } else {
                None
            };
            match idx {
                Some(cache::StaticFileOutcome::File(info, data)) => {
                    (info, data, idx_at, force_vary)
                }
                Some(cache::StaticFileOutcome::Alone(info, data)) => (info, data, idx_at, false),
                Some(cache::StaticFileOutcome::Open(info)) => {
                    return h2_open_file_task(static_route!(), sreq, idx_at, info, None).await;
                }
                Some(cache::StaticFileOutcome::Sibling(info, found)) => {
                    return h2_open_file_task(static_route!(), sreq, idx_at, info, Some(found))
                        .await;
                }
                // index が無い・さらにディレクトリ（安全側に倒して 403）。1 つのファイルのルートは 404
                Some(cache::StaticFileOutcome::Directory(_)) | None => {
                    let (status, msg): (u16, &'static [u8]) = if is_dir {
                        (403, b"Forbidden")
                    } else {
                        (404, b"Not Found")
                    };
                    return h2_emit_error(resp_tx, notify, status, msg).await;
                }
            }
        }
        None => {
            // ファイルが開けない場合はキャッシュを無効化（HTTP/1.1 と同様）。
            cache::invalidate_file_cache(at);
            cache::invalidate_content_cache(at);
            return h2_emit_error(resp_tx, notify, 404, b"Not Found").await;
        }
    };
    let file_id = info.version().id;
    let mime_type: &str = &info.mime_type;

    // F-294: 事前圧縮した兄弟（`app.js.br` 等）があればそれを返す（圧縮はしない。Vary は常に付ける）
    let sibling = if look {
        cache::precompressed::select_to_stream(
            served_at,
            data.len() as u64,
            &info.validators,
            file_id,
            read,
            mime_type,
            &sreq,
            precompressed,
            compression,
            open_file_cache_config,
            &content_cfg,
        )
        .await
    } else {
        None
    };
    let (status, built_headers, response_body) = match sibling {
        // 兄弟は圧縮しない（圧縮結果のキャッシュを使わない）
        Some(cache::precompressed::SiblingContent::Whole(sib_data, sib)) => {
            build_h2_static_response(
                &sreq,
                sib_data,
                mime_type,
                sib.validators(),
                security,
                crate::static_response::no_compression(),
                None,
                None,
                true,
            )
        }
        Some(cache::precompressed::SiblingContent::Open(sib_info, sib)) => {
            return h2_open_sibling_task(static_route!(), sreq, mime_type, sib_info, sib).await;
        }
        None => build_h2_static_response(
            &sreq,
            data,
            mime_type,
            &info.validators,
            security,
            compression,
            Some(crate::static_response::StaticCtx {
                at: served_at,
                cfg: &content_cfg,
                id: file_id,
                read,
            }),
            None,
            force_vary,
        ),
    };
    #[cfg(feature = "wasm")]
    let header_store =
        match apply_h2_wasm_response_headers::<false, false>(wasm_modules, status, built_headers)
            .await
        {
            Ok(h) => h,
            Err(local) => return h2_emit_head_local(resp_tx, notify, local).await,
        };
    #[cfg(not(feature = "wasm"))]
    let header_store = built_headers;
    h2_emit_full(resp_tx, notify, status, header_store, response_body).await
}

/// 大きいファイルを塊で送る経路（F-408）へ渡す、静的配信のルート
#[cfg(feature = "http2")]
struct H2StaticRoute<'a> {
    security: &'a SecurityConfig,
    compression: &'a CompressionConfig,
    open_file_cache_config: Option<&'a cache::OpenFileCacheConfig>,
    content_cfg: &'a cache::StaticContentCacheConfig,
    precompressed: crate::config::Precompressed,
    /// 元のファイルを開く前に読んだ監視の世代（B-584）
    read: cache::ReadStamp,
    #[cfg(feature = "wasm")]
    wasm_modules: &'a crate::wasm_plugin_config::WasmModules,
    resp_tx: &'a crate::stream_channel::Sender<H2RespMsg>,
    notify: &'a crate::stream_channel::Notify,
}

#[cfg(feature = "http2")]
impl H2StaticRoute<'_> {
    /// 応答ヘッダを Wasm の応答ヘッダの段に通す（`Err` はローカル応答を送った結果）
    async fn finish_headers(
        &self,
        status: u16,
        headers: Vec<(Bytes, Bytes)>,
    ) -> Result<Vec<(Bytes, Bytes)>, (u16, u64)> {
        #[cfg(feature = "wasm")]
        {
            match apply_h2_wasm_response_headers::<false, false>(self.wasm_modules, status, headers)
                .await
            {
                Ok(h) => Ok(h),
                Err(local) => Err(h2_emit_head_local(self.resp_tx, self.notify, local).await),
            }
        }
        #[cfg(not(feature = "wasm"))]
        {
            let _ = status;
            Ok(headers)
        }
    }

    /// 本体まで揃った応答を送る
    async fn emit_whole(
        &self,
        (status, headers, body): (u16, Vec<(Bytes, Bytes)>, Bytes),
    ) -> (u16, u64) {
        match self.finish_headers(status, headers).await {
            Ok(h) => h2_emit_full(self.resp_tx, self.notify, status, h, body).await,
            Err(sent) => sent,
        }
    }
}

/// [`h2_send_open_file`] を箱に入れる。
///
/// 呼び出し側に展開させない: 箱へ移す前のフューチャの置き場所が、塊で送らない要求の poll のスタックにも載る（B-932）
#[cfg(feature = "http2")]
#[inline(never)]
fn h2_open_file_task<'a>(
    route: H2StaticRoute<'a>,
    sreq: crate::static_response::StaticRequest<'a>,
    served_at: cache::At<'a>,
    info: cache::CachedFileInfo,
    found: Option<Box<cache::precompressed::FoundSibling>>,
) -> std::pin::Pin<Box<impl std::future::Future<Output = (u16, u64)> + 'a>> {
    Box::pin(h2_send_open_file(route, sreq, served_at, info, found))
}

/// [`h2_send_open_sibling`] を箱に入れる（[`h2_open_file_task`] と同じ理由で展開させない）
#[cfg(feature = "http2")]
#[inline(never)]
fn h2_open_sibling_task<'a>(
    route: H2StaticRoute<'a>,
    sreq: crate::static_response::StaticRequest<'a>,
    mime: &'a str,
    info: cache::CachedFileInfo,
    sib: cache::precompressed::SiblingHead,
) -> std::pin::Pin<Box<impl std::future::Future<Output = (u16, u64)> + 'a>> {
    Box::pin(h2_send_open_sibling(route, sreq, mime, info, sib))
}

/// 本体のキャッシュに入らない大きいファイル（開いただけの `info`）を送る（F-408）。事前圧縮の兄弟があればそれを返す（`found` は、
/// `info` を開いた時に見つけた兄弟。無ければここで探す。B-948）
#[cfg(feature = "http2")]
async fn h2_send_open_file(
    route: H2StaticRoute<'_>,
    sreq: crate::static_response::StaticRequest<'_>,
    served_at: cache::At<'_>,
    info: cache::CachedFileInfo,
    found: Option<Box<cache::precompressed::FoundSibling>>,
) -> (u16, u64) {
    use cache::precompressed::SiblingContent;
    let file_id = info.version().id;
    let mime: &str = &info.mime_type;
    let force_vary = !route.precompressed.is_empty();
    if force_vary {
        let sibling = match found {
            Some(found) => cache::precompressed::accept_found(
                &info,
                route.read,
                sreq.accept_encoding,
                route.precompressed,
                route.compression,
                *found,
            ),
            None => {
                cache::precompressed::select_to_stream(
                    served_at,
                    info.file_size,
                    &info.validators,
                    file_id,
                    route.read,
                    mime,
                    &sreq,
                    route.precompressed,
                    route.compression,
                    route.open_file_cache_config,
                    route.content_cfg,
                )
                .await
            }
        };
        match sibling {
            Some(SiblingContent::Whole(data, sib)) => {
                let resp = build_h2_static_response(
                    &sreq,
                    data,
                    mime,
                    sib.validators(),
                    route.security,
                    // 兄弟は圧縮しない（圧縮結果のキャッシュを使わない）
                    crate::static_response::no_compression(),
                    None,
                    None,
                    true,
                );
                return route.emit_whole(resp).await;
            }
            Some(SiblingContent::Open(sib_info, sib)) => {
                return h2_send_open_sibling(route, sreq, mime, sib_info, sib).await;
            }
            None => {}
        }
    }
    let static_ctx = crate::static_response::StaticCtx {
        at: served_at,
        cfg: route.content_cfg,
        id: file_id,
        read: route.read,
    };
    h2_send_file_chunks(
        &route,
        &sreq,
        &info,
        mime,
        &info.validators,
        route.compression,
        Some(static_ctx),
        force_vary,
    )
    .await
}

/// 大きい事前圧縮の兄弟（開いただけの `info`）を塊で送る（値で受けるので、箱の外のフューチャに兄弟が載らない）
#[cfg(feature = "http2")]
async fn h2_send_open_sibling(
    route: H2StaticRoute<'_>,
    sreq: crate::static_response::StaticRequest<'_>,
    mime: &str,
    info: cache::CachedFileInfo,
    sib: cache::precompressed::SiblingHead,
) -> (u16, u64) {
    h2_send_file_chunks(
        &route,
        &sreq,
        &info,
        mime,
        sib.validators(),
        crate::static_response::no_compression(),
        None,
        true,
    )
    .await
}

/// `info` の fd のファイルを、塊で読んでは送る（F-408）。応答の種類・見出しは丸ごと読む経路と同じ `static_response` で
/// 決め、本文（全体か 1 つの範囲）だけを塊にする。HEAD・304・416 は本体を読まない。1 単位（256 KiB）までの全体は、ワーカーの枠が
/// 取れれば丸ごと読んで送る（B-936。塊の経路より速い。B-932）。
///
/// 塊は接続のループが送れる分だけ引き取る（[`pull`]）。送れない間は fd と小さい状態だけを持つ
// B-893: 以前は丸ごと読んで本文を送り終えるまで持った（1 要求でファイルの大きさのメモリ・枠を握る手）
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
async fn h2_send_file_chunks(
    route: &H2StaticRoute<'_>,
    sreq: &crate::static_response::StaticRequest<'_>,
    info: &cache::CachedFileInfo,
    mime: &str,
    validators: &crate::static_response::Validators,
    compression: &CompressionConfig,
    static_ctx: Option<crate::static_response::StaticCtx<'_>>,
    force_vary: bool,
) -> (u16, u64) {
    use crate::static_response::Plan;
    let (resp_tx, notify) = (route.resp_tx, route.notify);
    let size = info.file_size;
    let Some(file) = info.shared_file() else {
        // `StaticFileOutcome::Open` は必ず fd を持つ
        return h2_emit_error(resp_tx, notify, 500, b"Internal Server Error").await;
    };
    let mut plan = crate::static_response::plan(sreq, size, mime, Some(validators), compression);
    let whole = match plan {
        // その場の圧縮（`MAX_STATIC_COMPRESS_SIZE` まで）。送る間に持つのは圧縮した本文だけ
        Plan::Full { encoding: Some(_) } => {
            let resp = crate::static_response::compress_open_file(
                file,
                size,
                mime,
                validators,
                &plan,
                compression,
                route.security,
                static_ctx,
            )
            .await;
            match resp {
                Ok(Some((status, mut headers, body))) => {
                    push_h2_static_server_headers(&mut headers, route.security);
                    return route.emit_whole((status, headers, body)).await;
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }
        Plan::Full { encoding: None } if !sreq.head => cache::read_midsize_file(file, size).await,
        _ => Ok(None),
    };
    match whole {
        // 圧縮した結果を持つ場所か、圧縮のために読む枠が尽きていれば、圧縮せずに塊で送る（B-903・B-1206。`Vary` は付けたまま）
        Ok(None) => {
            if let Plan::Full { encoding } = &mut plan {
                *encoding = None;
            }
        }
        Ok(Some(data)) => {
            let resp = build_h2_static_response(
                sreq,
                data,
                mime,
                validators,
                route.security,
                compression,
                static_ctx,
                None,
                force_vary,
            );
            return route.emit_whole(resp).await;
        }
        Err(_) => {
            return h2_emit_error(resp_tx, notify, 500, b"Internal Server Error").await;
        }
    }
    let (start, len) = match plan {
        Plan::Full { .. } => (0, size),
        Plan::Partial { start, end } => (start, end - start + 1),
        Plan::NotModified { .. } | Plan::Unsatisfiable => (0, 0),
    };
    let status = plan.status();
    let vary = force_vary || crate::static_response::compression_applies(compression, mime, size);
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(12);
    crate::static_response::push_bytes_headers(
        &mut headers,
        &plan,
        size,
        len,
        mime,
        Some(validators),
        vary,
        route.security,
    );
    push_h2_static_server_headers(&mut headers, route.security);
    let headers = match route.finish_headers(status, headers).await {
        Ok(h) => h,
        Err(sent) => return sent,
    };
    let end_stream = sreq.head || len == 0;
    let head = H2RespMsg::Head {
        status,
        headers,
        end_stream,
    };
    // 記録する長さは丸ごと読む経路と同じ（HEAD も送ったはずの本文の長さ。304・416 は 0）
    if h2_send(resp_tx, notify, head).await.is_err() || end_stream {
        return (status, len);
    }
    let sent = pull::send_file(resp_tx, notify, file, start, len).await;
    (status, sent)
}

/// リダイレクトレスポンスをメッセージ化する（F-116）。
#[cfg(feature = "http2")]
pub(super) async fn h2_redirect(
    ctx: &H2RequestCtx,
    redirect_url: &str,
    status_code: u16,
    preserve_path: bool,
    prefix: &[u8],
    security: &SecurityConfig,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64) {
    let path_str = std::str::from_utf8(&ctx.path).unwrap_or("/");
    let prefix_str = std::str::from_utf8(prefix).unwrap_or("");
    // B-322: `$path` は常に `/` で始める（ルートが `/` のとき `/@evil.com` から `@evil.com` になり、
    // `https://new.example.com$path` が別のホストを指した。F56）
    let final_url =
        crate::http_utils::build_redirect_url(redirect_url, path_str, prefix_str, preserve_path);

    let mut headers = h2_base_headers(false);
    headers.push((
        Bytes::from_static(b"location"),
        Bytes::from(final_url.into_bytes()),
    ));
    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273）
    crate::route_cors::apply_bytes(&mut headers, security);
    if h2_send(
        resp_tx,
        notify,
        H2RespMsg::Head {
            status: status_code,
            headers,
            end_stream: true,
        },
    )
    .await
    .is_err()
    {
        return (status_code, 0);
    }
    (status_code, 0)
}

/// [`h2_relay_h2_streaming`] の結果。
#[cfg(feature = "http2")]
pub(super) enum H2Relay {
    /// 中継した（`(status, resp_size, req_size)`）。
    Done((u16, u64, u64)),
    /// HTTPS 上流が ALPN で HTTP/1.1 を選んだ（F-175）。ネゴシエーションに使った接続があれば渡す。
    Http1(Option<Box<ClientTls>>),
}

/// F-171 / F-175: HTTP/2 で受けた要求を上流 HTTP/2（h2c、または TLS 上の h2）の多重化接続の
/// ストリーム（F-174）へ全二重に中継する。
///
/// 下流の DATA は届いた順に上流ストリームへ、上流の HEADERS / DATA / トレーラーは届いた順に
/// 下流へ流す（双方向ストリーミング gRPC が成立する）。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_relay_h2_streaming(
    ctx: &H2RequestCtx,
    req_rx: &crate::stream_channel::Receiver<Bytes>,
    target: &ProxyTarget,
    tls_profile: crate::upstream_tls::TlsProfile,
    prefix: &[u8],
    security: &SecurityConfig,
    compression: &CompressionConfig,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> H2Relay {
    use crate::http2::upstream_mux::{HttpsOpen, UpResp};
    let method = &ctx.method[..];
    // B-270: 圧縮する応答だけ本文を溜めて圧縮する（HTTP/3 の `h2_relay_compressed` と同じ）。gRPC・HEAD は中継のまま
    let client_encoding = if compression.enabled && method != b"HEAD" {
        ctx.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"accept-encoding"))
            .map(|h| crate::config::ClientAccept::parse(&h.value))
            .unwrap_or(crate::config::ClientAccept::NONE)
    } else {
        crate::config::ClientAccept::NONE
    };
    let is_grpc = ctx
        .headers
        .iter()
        .any(|h| header_pair_is_grpc(&h.name, &h.value));
    let path_str = std::str::from_utf8(&ctx.path).unwrap_or("/");
    let final_path = compute_upstream_path(path_str, prefix, &target.path_prefix, is_grpc);
    let addr = target.conn_addr();
    let added = expanded_added_headers(
        security,
        ctx.client.ip(),
        &ctx.authority,
        path_str,
        ViaProto::Http2,
    );
    let headers_iter = ctx
        .headers
        .iter()
        .filter(|h| is_grpc || !h.name.eq_ignore_ascii_case(b"te"))
        .filter(|h| forward_allowed(security, &h.name) && added.keeps(&h.name))
        .map(|h| (h.name.as_ref(), h.value.as_ref()))
        .chain(added.iter());
    let connect_timeout = Duration::from_secs(security.backend_connect_timeout_secs);
    let idle_timeout = Duration::from_secs(security.idle_connection_timeout_secs);
    let opened = if target.use_tls {
        let key = crate::http_utils::PoolKeyStr::tls_addr(addr.as_str(), target.sni(), tls_profile);
        match http2::upstream_mux::open_https(
            target,
            key.as_str(),
            tls_profile,
            connect_timeout,
            idle_timeout,
            method,
            final_path.as_bytes(),
            target.host.as_bytes(),
            headers_iter,
            false,
        )
        .await
        {
            Ok(HttpsOpen::H2(s)) => Ok(s),
            Ok(HttpsOpen::Http1(conn)) => return H2Relay::Http1(conn),
            Err(status) => Err(status),
        }
    } else {
        let key = crate::http_utils::PoolKeyStr::plain_addr(addr.as_str());
        http2::upstream_mux::open_h2c(
            target,
            key.as_str(),
            connect_timeout,
            idle_timeout,
            method,
            final_path.as_bytes(),
            target.host.as_bytes(),
            headers_iter,
            false,
        )
        .await
    };
    let mut stream = match opened {
        Ok(s) => s,
        Err(status) => {
            h2_drain_req(req_rx, notify).await;
            let msg: &[u8] = if status == 504 {
                b"Gateway Timeout"
            } else {
                b"Bad Gateway"
            };
            let (s, sz) = h2_emit_error(resp_tx, notify, status, msg).await;
            return H2Relay::Done((s, sz, 0));
        }
    };

    let req_size = std::cell::Cell::new(0u64);
    let req_tx = stream.req_tx.take();
    let initial = ctx.body.clone();
    let upload = async {
        let tx = req_tx?;
        if !initial.is_empty() {
            req_size.set(initial.len() as u64);
            if tx.send(initial).await.is_err() {
                return None;
            }
        }
        while let Some(chunk) = req_rx.recv().await {
            req_size.set(req_size.get() + chunk.len() as u64);
            if tx.send(chunk).await.is_err() {
                // 上流がストリームを閉じた（早期応答・リセット）。下流の残りは捨てる。
                h2_drain_req(req_rx, notify).await;
                return None;
            }
            notify.notify();
        }
        // B-277: END_STREAM の前に切れた本文。送信端を返して生かしておき（drop すると END_STREAM になり
        // 切り詰めた本文が完結して見える）、上流のストリームごと捨てて RST_STREAM(CANCEL) にする。
        if req_rx.is_cut_off() {
            return Some(tx);
        }
        // tx の drop で END_STREAM。
        None
    };

    let resp_rx = &stream.resp_rx;
    // 応答の見出しのステータスと、メインループへ渡した本文のバイト数（0 = 見出しをまだ送っていない）。下の `select` の
    // 本文が切れた枝も読むので、`download` の局所変数ではなくここに置く（B-589。見出しを送った後にクライアントが
    // ストリームをリセットすると、以前は状態 0 で返して記録しなかった）
    let status = std::cell::Cell::new(0u16);
    let sent = std::cell::Cell::new(0u64);
    let download = async {
        // 圧縮のために溜めている応答（head を送る前。`status` は 0 のまま）
        let mut pending: Option<(u16, Vec<(Bytes, Bytes)>, AcceptedEncoding, BytesMut)> = None;
        loop {
            let msg = match timeout(READ_TIMEOUT, resp_rx.recv()).await {
                Ok(m) => m,
                Err(_) => {
                    warn!("[HTTP/2] h2c upstream response timeout");
                    if status.get() == 0 {
                        return h2_emit_error(resp_tx, notify, 504, b"Gateway Timeout").await;
                    }
                    let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(0x2)).await;
                    return (status.get(), sent.get());
                }
            };
            match msg {
                None => {
                    if let Some((s, mut headers, enc, body)) = pending.take() {
                        // 圧縮器が失敗したら、`Content-Encoding` を付けずに送る（`Vary` は付いている。B-1235）
                        let body = match compress_body_h2(&body, enc, compression) {
                            Some(out) => {
                                weaken_etags(&mut headers);
                                headers.push((
                                    Bytes::from_static(b"content-encoding"),
                                    Bytes::from_static(enc.as_header_value()),
                                ));
                                Bytes::from(out)
                            }
                            None => body.freeze(),
                        };
                        return h2_emit_full(resp_tx, notify, s, headers, body).await;
                    }
                    if status.get() == 0 {
                        return h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
                    }
                    // 送信端の drop でメインループが END_STREAM を送る。
                    return (status.get(), sent.get());
                }
                Some(UpResp::Head {
                    status: s,
                    mut headers,
                }) => {
                    let header = |name: &[u8]| {
                        headers
                            .iter()
                            .find(|(n, _)| n.eq_ignore_ascii_case(name))
                            .map(|(_, v)| v.clone())
                    };
                    let encoding = if !client_encoding.accepts_any()
                        || is_grpc
                        || s == 204
                        || s == 304
                        || resp_rx.is_finished()
                    {
                        None
                    } else {
                        let content_type = header(b"content-type");
                        let content_length = header(b"content-length")
                            .and_then(|v| std::str::from_utf8(&v).ok()?.trim().parse().ok());
                        compression.should_compress(
                            client_encoding,
                            content_type.as_deref(),
                            content_length,
                            header(b"content-encoding").as_deref(),
                            s,
                            headers.iter().map(|(n, v)| (n.as_ref(), v.as_ref())),
                        )
                    };
                    h2_append_base_headers(&mut headers, true);
                    // `remove_response_headers`・`add_response_headers`（B-267）
                    security.apply_response_headers(&mut headers);
                    // `[route.traffic.cors]` の実際の応答のヘッダ（F-273）
                    crate::route_cors::apply_bytes(&mut headers, security);
                    if let Some(enc) = encoding {
                        headers.retain(|(n, _)| {
                            !n.eq_ignore_ascii_case(b"content-length")
                                && !n.eq_ignore_ascii_case(b"content-encoding")
                        });
                        headers.push((
                            Bytes::from_static(b"vary"),
                            Bytes::from_static(b"Accept-Encoding"),
                        ));
                        pending = Some((s, headers, enc, BytesMut::new()));
                        continue;
                    }
                    // 上流が HEADERS で終わった（gRPC の trailers-only 応答など）なら、下流にも
                    // END_STREAM 付きの HEADERS 1 枚で返す（空 DATA で閉じ直さない）。
                    let end_stream = resp_rx.is_finished();
                    let head = H2RespMsg::Head {
                        status: s,
                        headers,
                        end_stream,
                    };
                    // 見出しを渡せなかった（メインループがストリームを閉じた）ときも、以前どおりそのステータスを返す
                    if h2_send(resp_tx, notify, head).await.is_err() {
                        return (s, sent.get());
                    }
                    status.set(s);
                    if end_stream {
                        return (s, sent.get());
                    }
                }
                Some(UpResp::Data(b)) => {
                    if let Some((_, _, _, buf)) = pending.as_mut() {
                        // B-281: 溜める上限を超えたら打ち切る（HEADERS は未送出なので 502）
                        if buf.len() + b.len() > crate::pool::MAX_COLLECTED_RESPONSE_BODY {
                            return h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
                        }
                        buf.extend_from_slice(&b);
                        continue;
                    }
                    if status.get() == 0 {
                        return h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
                    }
                    sent.set(sent.get() + b.len() as u64);
                    if h2_send(resp_tx, notify, H2RespMsg::Body(b)).await.is_err() {
                        return (status.get(), sent.get());
                    }
                }
                Some(UpResp::Trailers(trailers)) => {
                    // 圧縮のために溜めている応答（gRPC 以外）の trailers は捨てる（HTTP/1.1 へ直すときと同じ）
                    if pending.is_some() {
                        drop(trailers);
                        continue;
                    }
                    #[cfg(feature = "grpc")]
                    {
                        if let Some(code) = trailers
                            .iter()
                            .find(|(n, _)| n.as_ref() == b"grpc-status")
                            .and_then(|(_, v)| std::str::from_utf8(v).ok())
                        {
                            crate::metrics::record_grpc_completion(
                                &final_path,
                                code.trim(),
                                &target.host,
                                ctx.start,
                            );
                        }
                        let _ = h2_send(resp_tx, notify, H2RespMsg::Trailers(trailers)).await;
                    }
                    #[cfg(not(feature = "grpc"))]
                    drop(trailers);
                }
                Some(UpResp::Reset { .. }) => {
                    if status.get() == 0 {
                        return h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
                    }
                    // 応答途中の上流エラー: 切り詰めた本文を正常終了に見せない。
                    let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(0x2)).await;
                    return (status.get(), sent.get());
                }
            }
        }
    };

    let mut upload = std::pin::pin!(futures::FutureExt::fuse(upload));
    let mut download = std::pin::pin!(futures::FutureExt::fuse(download));
    loop {
        futures::select_biased! {
            (s, sz) = download => return H2Relay::Done((s, sz, req_size.get())),
            held = upload => {
                if let Some(tx) = held {
                    // 送信端と上流のストリームを同時に捨てる（アクターは応答の受け手が無いのを見て CANCEL を送る）。
                    // 応答の見出しを送っていれば、そのステータスとそこまでの本文で記録する（B-589。見出しの前なら 0 のまま）
                    drop(tx);
                    return H2Relay::Done((status.get(), sent.get(), req_size.get()));
                }
            }
        }
    }
}

/// リクエスト方向ストリーミング経路（F-32 統合）。戻り値 `(status, resp_size, req_size)`。
///
/// メインループから `req_rx` 経由で流れてくるボディを chunked でバックエンドへゼロコピー
/// 転送しつつ、レスポンスを [`H2RespMsg`] としてメインループへ流す。`status == 0` は
/// クライアント切断（ログ不要）。
#[cfg(feature = "http2")]
pub(super) async fn h2_serve_streaming(
    ctx: &H2RequestCtx,
    req_rx: &crate::stream_channel::Receiver<Bytes>,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64, u64) {
    let method = &ctx.method[..];
    let path = &ctx.path[..];
    let client_ip: &str = ctx.client.ip();

    // B-550: 下見（`h2_route_streaming_plan`）が選んで検査したルートで中継する（経路を解決し直さない。以前は解決し
    // 直していて、別のルートを選ぶと、そのルートの `[route.security]` を通らずに上流へ送っていた）。下見がストリーミング
    // にするのは Proxy とストリーミング受信のハンドラのルートだけで、ほかの場合はここへ来ない
    let Some(route) = ctx.route.as_ref() else {
        h2_drain_req(req_rx, notify).await;
        let (s, sz) = h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
        return (s, sz, 0);
    };
    let (prefix, upstream_group, compression, security) = match &route.backend {
        Backend::Proxy(ug, sec, comp, _buf, _cache, _mods) => (&route.prefix, ug, comp, sec),
        // ストリーミング受信のハンドラ（F-197）
        #[cfg(feature = "handler")]
        Backend::Handler(entry, sec, _, comp) if entry.streaming_request => {
            return h2_api_handler(
                ctx,
                entry,
                comp.as_deref(),
                sec,
                Some(req_rx),
                resp_tx,
                notify,
            )
            .await;
        }
        _ => {
            h2_drain_req(req_rx, notify).await;
            let (s, sz) = h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
            return (s, sz, 0);
        }
    };

    // F-97: Consistent Hash の header/cookie キーに対応（バッファ経路と同じ選び方）。
    let server = match upstream_group.select_with_header_fn(client_ip, |name| {
        ctx.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_ref())
    }) {
        Some(s) => s,
        None => {
            h2_drain_req(req_rx, notify).await;
            let (s, sz) = h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
            return (s, sz, 0);
        }
    };

    // F-171 / F-175: 上流 HTTP/2（h2c、または ALPN で h2 を選んだ HTTPS 上流）は全二重で中継する。
    // HTTPS 上流が HTTP/1.1 を選んだら、ネゴシエーションに使った接続を下の HTTP/1.1 経路で使う。
    let mut preconnected: Option<Box<ClientTls>> = None;
    // F-06・B-272: サーキットブレーカー・外れ値の排除へ結果を記録する（0 はクライアントの切断で数えない。HalfOpen のプローブは
    // 返す。B-651）。プローブは HTTP/2 の上流から HTTP/1.1 の経路へ移っても 1 回だけ使う
    server.admit();
    let record = |status: u16| {
        if status != 0 {
            upstream_group.record_result(server, status < 500);
        } else {
            upstream_group.record_unfinished(server);
        }
    };
    if server.target.use_h2c || upstream_group.use_h2c() || server.target.h2_over_tls() {
        server.acquire();
        let relayed = h2_relay_h2_streaming(
            ctx,
            req_rx,
            &server.target,
            upstream_group.tls_profile(),
            prefix,
            security,
            compression,
            resp_tx,
            notify,
        )
        .await;
        server.release();
        match relayed {
            H2Relay::Done(r) => {
                record(r.0);
                return r;
            }
            H2Relay::Http1(conn) => preconnected = conn,
        }
    }

    let client_encoding = ctx
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(b"accept-encoding"))
        .map(|h| crate::config::ClientAccept::parse(&h.value))
        .unwrap_or(crate::config::ClientAccept::NONE);

    server.acquire();
    let target = &server.target;
    let use_tls = target.use_tls;
    let sni = target.sni().to_string();
    let tls_profile = upstream_group.tls_profile();
    let addr = target.conn_addr(); // F-170: UDS 対応（TCP は従来と不変）
    let addr = addr.as_str();

    // chunked リクエストヘッダ構築。
    let path_str = std::str::from_utf8(path).unwrap_or("/");
    let preserve_grpc_path = ctx
        .headers
        .iter()
        .any(|h| header_pair_is_grpc(&h.name, &h.value));
    let final_path_owned =
        compute_upstream_path(path_str, prefix, &target.path_prefix, preserve_grpc_path);
    let final_path = final_path_owned.as_str();

    let mut request = request_buf_get(1024);
    request.extend_from_slice(method);
    request.extend_from_slice(b" ");
    request.extend_from_slice(final_path.as_bytes());
    request.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    request.extend_from_slice(target.host.as_bytes());
    if !target.is_default_port() {
        request.extend_from_slice(b":");
        let mut port_buf = itoa::Buffer::new();
        request.extend_from_slice(port_buf.format(target.port).as_bytes());
    }
    request.extend_from_slice(b"\r\n");
    let added = expanded_added_headers(
        security,
        ctx.client.ip(),
        &ctx.authority,
        path_str,
        ViaProto::Http2,
    );
    write_h1_forward_headers(
        &mut request,
        ctx.headers
            .iter()
            .map(|h| (h.name.as_ref(), h.value.as_ref())),
        security,
        &added,
    );
    request.extend_from_slice(b"Transfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n");

    // F-175: ALPN で HTTP/1.1 を選んだ HTTPS 上流の接続（ネゴシエーション済み）をそのまま使う。
    if let Some(mut backend) = preconnected {
        let r = h2_run_streaming_upload(
            &mut *backend,
            request,
            req_rx,
            compression,
            client_encoding,
            security,
            resp_tx,
            notify,
        )
        .await;
        server.release();
        record(r.0);
        return r;
    }

    // バックエンド接続（事前解決済み SocketAddr があればブロッキング DNS を迂回）。
    let backend_tcp = match timeout(CONNECT_TIMEOUT, connect_target(target, addr)).await {
        Ok(Ok(s)) => s,
        _ => {
            server.release();
            record(502);
            request_buf_put(request);
            h2_drain_req(req_rx, notify).await;
            let (s, sz) = h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
            return (s, sz, 0);
        }
    };

    let (status, resp_size, req_size) = if use_tls {
        let tls_result = {
            let connector = crate::config::tls_connector(tls_profile);
            timeout(CONNECT_TIMEOUT, connector.connect(backend_tcp, &sni)).await
        };
        match tls_result {
            Ok(Ok(mut backend)) => {
                h2_run_streaming_upload(
                    &mut backend,
                    request,
                    req_rx,
                    compression,
                    client_encoding,
                    security,
                    resp_tx,
                    notify,
                )
                .await
            }
            _ => {
                request_buf_put(request);
                h2_drain_req(req_rx, notify).await;
                let (s, sz) = h2_emit_error(resp_tx, notify, 502, b"Bad Gateway").await;
                (s, sz, 0)
            }
        }
    } else {
        let mut backend = backend_tcp;
        h2_run_streaming_upload(
            &mut backend,
            request,
            req_rx,
            compression,
            client_encoding,
            security,
            resp_tx,
            notify,
        )
        .await
    };
    let _ = &security;
    server.release();
    record(status);
    (status, resp_size, req_size)
}

/// chunked リクエストヘッド送出 → req チャネルのボディ逐次転送 → レスポンスリレー。
#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn h2_run_streaming_upload<B>(
    backend: &mut B,
    request: Vec<u8>,
    req_rx: &crate::stream_channel::Receiver<Bytes>,
    compression: &CompressionConfig,
    client_encoding: crate::config::ClientAccept,
    security: &SecurityConfig,
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
) -> (u16, u64, u64)
where
    B: crate::runtime::io::AsyncReadRent
        + crate::runtime::io::AsyncWriteRentExt
        + UpstreamSocket
        + Unpin,
{
    // B-245: HEAD への応答は本文を持たない（書く前に判定する）
    let is_head = request_is_head(&request);
    // 上流への書き込みの期限（B-886。進みの無い時間。要求に 1 つ）
    let mut stall = UploadStall::default();

    // ヘッダ送出。
    // 書けなければ 502。上流が読まずに打ち切ったときは、本文の打ち切りと同じく 504（上流の失敗に数える。B-886）
    // 期限は `write_all` 全体に掛かる（部分書き込みで数え直さない）。見出しで打ち切ったときは、本文の打ち切りと違い、
    // 上流の早い応答は読まずに 504 を返す
    let failed = match stall
        .bound(std::pin::pin!(backend.write_all(request)))
        .await
    {
        Some((res, returned_request)) => {
            request_buf_put(returned_request);
            res.is_err().then_some(502)
        }
        None => Some(504),
    };
    if let Some(status) = failed {
        h2_drain_req(req_rx, notify).await;
        let (s, sz) = h2_emit_gateway_error(resp_tx, notify, status, None, security).await;
        return (s, sz, 0);
    }

    // リクエストボディを chunked で逐次転送。チャネルを消費したら notify で
    // メインループを起こし、req_pending の残りをチャネルへ補充させる（HTTP/3 と同方針。
    // これが無いとチャネル満杯 + メインループ待機で残ボディが流れずデッドロックする）。
    let mut req_size: u64 = 0;
    // B-851: 本文を送れなかった（上流が早い応答を返して閉じた）ら、502 を返さずにこのブロックを抜けて応答を読む。読めなければ
    // 応答の中継が同じ 502 を返す。残りの本文は読まない（応答の後、接続の側が RST_STREAM(NO_ERROR) で送信を止める）。
    // B-886: 上流が読まなくなって打ち切ったときは、上流がまだ開いているので、応答の最初の読み取りは届いている早い応答の
    // ぶん（`EARLY_REPLY_WAIT`）だけ待つ（無ければ 504。上流の失敗に数える）
    // B-911: 次の塊と書き込みの空きを待つ間は、上流の早い応答と切断も見て、来たらすぐ抜ける。`watch` は応答の中継の間も持つ
    // （io_uring の可読の待ちは、応答が届けば終わる。先に落とすと取り消しの SQE とシステムコールが要る）
    let mut head_wait = READ_TIMEOUT;
    let mut watch = ReplyWatch::new(true);
    let mut stopped = true;
    'upload: {
        loop {
            let chunk = match next_upload_chunk(req_rx, backend, &mut watch).await {
                UploadStep::Chunk(chunk) => chunk,
                UploadStep::End => break,
                UploadStep::EarlyReply => {
                    head_wait = crate::pool::EARLY_REPLY_WAIT;
                    break 'upload;
                }
            };
            req_size = req_size.saturating_add(chunk.len() as u64);
            if let Err(e) = send_backend_chunk(backend, chunk, &mut stall, &mut watch).await {
                if e.kind() == io::ErrorKind::TimedOut {
                    head_wait = crate::pool::EARLY_REPLY_WAIT;
                }
                break 'upload;
            }
            notify.notify();
        }
        // B-277: END_STREAM の前に切れた（RST_STREAM・本文の受信の打ち切り・切断）本文に終端チャンクを送ると、
        // 切り詰めた本文が完結して見える（B-187 のハンドラと同じ）。終端を送らずに上流の接続ごと捨てる。
        if req_rx.is_cut_off() {
            return (0, 0, req_size);
        }
        // 終端チャンク。書けなくても応答は読む（B-851）。
        let last = Bytes::from_static(b"0\r\n\r\n");
        if let Err(e) = backend_write_all_bytes(backend, last, &mut stall, &mut watch).await {
            if e.kind() == io::ErrorKind::TimedOut {
                head_wait = crate::pool::EARLY_REPLY_WAIT;
            }
        }
        stopped = false;
    }
    watch.end_upload();
    if stopped {
        // B-1047: 残りの本文は読まない。応答が続いている間、溜まりが接続のウィンドウを占めないように捨てさせる
        req_rx.stop_reading();
        notify.notify();
    }

    // ストリーミングの経路は Wasm モジュールの無いルートだけ（`h2_route_streaming_plan`）
    let (status, sent, _reusable) = h2_relay_backend_response(
        backend,
        compression,
        client_encoding,
        security,
        #[cfg(feature = "wasm")]
        &super::h1::no_wasm_modules(),
        resp_tx,
        notify,
        false,
        is_head,
        false,
        // 本文を流す要求（GET・HEAD ではない）はキャッシュを使わない
        None,
        head_wait,
    )
    .await;
    (status, sent, req_size)
}

/// HTTP/2 管理 API（B-29）。conn 非依存で `(status, headers, body)` を返す（判定と本文は HTTP/3 と共有。B-483）。
#[cfg(all(feature = "http2", feature = "admin"))]
pub(super) fn h2_admin_response(
    config: &crate::config::RuntimeConfig,
    method: &[u8],
    path: &[u8],
    client_ip: &str,
    headers_raw: &[(&[u8], &[u8])],
) -> Option<(u16, Vec<(Bytes, Bytes)>, Vec<u8>)> {
    let auth = headers_raw.iter().find_map(|(name, value)| {
        if name.eq_ignore_ascii_case(b"authorization") {
            std::str::from_utf8(value).ok()
        } else {
            None
        }
    });
    let (status, json, body) = admin_response(config, method, path, client_ip, auth)?;
    let mut headers = h2_base_headers(false);
    if json {
        headers.push((
            Bytes::from_static(b"content-type"),
            Bytes::from_static(b"application/json"),
        ));
    }
    Some((status, headers, body))
}

// ===== F-116: 再利用ヘルパー（従来実装を維持） =====

#[cfg(all(test, feature = "http2"))]
mod connect_gate_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    // io_uring/epoll を許可しない環境（Docker ビルドサンドボックス・古いカーネル等）では
    // ランタイムドライバの生成が失敗し `block_on` が panic するため、ランタイムを要する
    // テストはスキップする（`src/l4/proxy.rs` の tests と同じパターン）。
    #[cfg(veil_rt_uring)]
    fn io_uring_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    /// reactor（epoll）ビルドでは `epoll_create1` の成否をランタイム可用性の代替指標とする。
    #[cfg(veil_poller_epoll)]
    fn io_uring_available() -> bool {
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            true
        } else {
            false
        }
    }

    /// reactor（kqueue）ビルドでは `kqueue()` の成否をランタイム可用性の代替指標とする。
    #[cfg(veil_poller_kqueue)]
    fn io_uring_available() -> bool {
        let fd = unsafe { libc::kqueue() };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            true
        } else {
            false
        }
    }

    /// reactor（WSAPoll）ビルド: WSAPoll はカーネル資源を事前確保しないため常に利用可能。
    #[cfg(veil_poller_wsapoll)]
    fn io_uring_available() -> bool {
        true
    }

    /// ConnectPermit の Drop が in_flight を確実に減算し、待機者へ通知すること（B-44 第3段）。
    #[test]
    fn test_connect_permit_drop_releases_and_notifies() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_connect_permit_drop_releases_and_notifies"
            );
            return;
        }

        let gate = Rc::new(ConnectGate::new());
        let waiter = crate::stream_channel::Notify::new();
        gate.waiters.borrow_mut().push_back(waiter.clone());

        let permit = ConnectPermit::try_acquire(&gate).expect("must acquire on empty gate");
        assert_eq!(gate.in_flight.get(), 1);

        drop(permit);
        assert_eq!(gate.in_flight.get(), 0, "Drop must decrement in_flight");
        assert!(
            gate.waiters.borrow().is_empty(),
            "Drop must drain and notify waiters"
        );
        // 通知フラグが立っている = wait() が即 Ready になる
        crate::runtime::block_on(async move {
            waiter.wait().await;
        });
    }

    /// 同時 65 個目の取得は wait に入り、スロット解放（permit Drop）後に進むこと（B-44 第3段）。
    #[test]
    fn test_gate_blocks_at_capacity_and_resumes_after_release() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_gate_blocks_at_capacity_and_resumes_after_release"
            );
            return;
        }

        crate::runtime::block_on(async {
            let gate = Rc::new(ConnectGate::new());
            // 64 スロットをすべて占有する
            let mut permits: Vec<ConnectPermit> = (0..MAX_CONCURRENT_CONNECTS_PER_HOST)
                .map(|_| ConnectPermit::try_acquire(&gate).expect("slot must be available"))
                .collect();
            assert_eq!(gate.in_flight.get(), MAX_CONCURRENT_CONNECTS_PER_HOST);
            assert!(
                ConnectPermit::try_acquire(&gate).is_none(),
                "65th acquisition must be rejected while the gate is full"
            );

            // 65 個目の取得タスク: acquire_backend_conn と同じ待機ループを実行する
            let progressed = Rc::new(Cell::new(false));
            let gate_task = gate.clone();
            let progressed_task = progressed.clone();
            crate::runtime::executor::spawn(async move {
                let mut waiter: Option<crate::stream_channel::Notify> = None;
                loop {
                    if let Some(_permit) = ConnectPermit::try_acquire(&gate_task) {
                        progressed_task.set(true);
                        return;
                    }
                    let w = waiter.get_or_insert_with(crate::stream_channel::Notify::new);
                    gate_task.waiters.borrow_mut().push_back(w.clone());
                    w.wait().await;
                }
            });

            // スポーンしたタスクに実行機会を与える（単一スレッドなので決定的）
            crate::runtime::timer::sleep(Duration::from_millis(10)).await;
            assert!(
                !progressed.get(),
                "the 65th acquirer must wait while the gate is full"
            );

            // 1 スロット解放 → permit の Drop が待機者を起こす
            permits.pop();
            crate::runtime::timer::sleep(Duration::from_millis(10)).await;
            assert!(
                progressed.get(),
                "the 65th acquirer must resume after a slot is released"
            );
        });
    }
}

/// B-769: クライアントが平文の出ない TLS のレコード（KeyUpdate）だけを送った接続でも、要求のタスクが後から返した応答を送る
#[cfg(all(test, unix, feature = "http2"))]
mod b769_tests {
    use super::*;
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder, FrameHeader};
    use crate::http2::hpack::HpackEncoder;
    use crate::http2::settings::defaults;
    use crate::pool::idle_tls_test_util as util;
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::rc::Rc;

    type Pending = Rc<
        RefCell<
            Vec<(
                crate::stream_channel::Sender<H2RespMsg>,
                crate::stream_channel::Notify,
            )>,
        >,
    >;

    /// 要求を受けても応答せず、応答の送信端を試験へ渡すサービス
    struct Held(Pending);

    impl H2Service for Held {
        fn streaming_plan<S>(
            &self,
            _conn: &http2::Http2Connection<S>,
            _stream_id: u32,
            _client_ip: &str,
            _client_socket_addr: SocketAddr,
        ) -> H2StreamPlan
        where
            S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
        {
            H2StreamPlan::BUFFERED
        }

        fn spawn(
            &self,
            _ctx: H2RequestCtx,
            _req_rx: Option<crate::stream_channel::Receiver<Bytes>>,
            resp_tx: crate::stream_channel::Sender<H2RespMsg>,
            notify: crate::stream_channel::Notify,
        ) {
            self.0.borrow_mut().push((resp_tx, notify));
        }
    }

    fn read_frame(s: &mut impl Read, dec: &mut FrameDecoder) -> Frame {
        let mut h = [0u8; FrameHeader::SIZE];
        s.read_exact(&mut h).unwrap();
        let header = dec.decode_header(&h).unwrap();
        let mut payload = vec![0u8; header.length as usize];
        s.read_exact(&mut payload).unwrap();
        dec.decode(&header, &payload).unwrap()
    }

    /// 要求 → （veil が要求を受けた）→ クライアントの KeyUpdate だけ → （veil が読み終えた）→ 応答、を同じ接続で 2 回。
    /// 以前は読み取りの中で次の平文を待ち、応答を書かなかった
    #[test]
    // 理由付き allow: テスト用の同期クライアントのスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b769_response_is_written_after_a_client_key_update() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const ROUNDS: u32 = 2;
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let (answered_tx, answered_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let mut tls = rustls::StreamOwned::new(client, sock);
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            let mut dec = FrameDecoder::new(1 << 20);
            let mut hpack = HpackEncoder::new(4096);
            let mut out = defaults::CONNECTION_PREFACE.to_vec();
            out.extend_from_slice(&enc.encode_settings(&[], false));
            for round in 0..ROUNDS {
                let id = 1 + 2 * round;
                let block = hpack
                    .encode(&[
                        (b":method", b"GET", false),
                        (b":scheme", b"https", false),
                        (b":authority", b"localhost", false),
                        (b":path", b"/", false),
                    ])
                    .unwrap();
                enc.encode_headers_into(&mut out, id, &block, true, true, None);
                tls.write_all(&out).unwrap();
                tls.flush().unwrap();
                out.clear();
                // veil が要求を受けてから、KeyUpdate だけを送る
                go_rx.recv().unwrap();
                tls.conn.refresh_traffic_keys().unwrap();
                tls.flush().unwrap();
                sent_tx.send(()).unwrap();
                loop {
                    if let Frame::Headers { stream_id, .. } = read_frame(&mut tls, &mut dec) {
                        assert_eq!(stream_id, id);
                        break;
                    }
                }
                answered_tx.send(()).unwrap();
            }
            tls
        });
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        crate::runtime::block_on(async move {
            let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
            let fd = ours.as_raw_fd();
            let pending = Pending::default();
            let svc = Held(pending.clone());
            crate::runtime::spawn(async move {
                let mut conn = http2::Http2Connection::new(
                    ServerTls::for_test(ours, server),
                    http2::Http2Settings::default(),
                );
                conn.handshake().await.expect("handshake");
                let mut metric = ActiveConnectionMetric::new(false);
                let client = H2ClientConn::new("127.0.0.1", addr, conn.raw_fd());
                let _ =
                    handle_http2_requests_with(&mut conn, client.client(), &mut metric, None, &svc)
                        .await;
            });
            for round in 0..ROUNDS {
                let deadline = Instant::now() + util::LIMIT;
                while pending.borrow().is_empty() && Instant::now() < deadline {
                    crate::runtime::time::sleep(Duration::from_millis(1)).await;
                }
                let Some((tx, notify)) = pending.borrow_mut().pop() else {
                    out_tx.send((round, false, false, false)).unwrap();
                    break;
                };
                go_tx.send(()).unwrap();
                let sent = util::recv_signal(&sent_rx).await.is_some();
                let read = util::wait_until_read(fd).await;
                let head = H2RespMsg::Head {
                    status: 204,
                    headers: Vec::new(),
                    end_stream: true,
                };
                assert!(tx.try_send(head).is_ok());
                notify.notify();
                let answered = util::recv_signal(&answered_rx).await.is_some();
                out_tx.send((round, sent, read, answered)).unwrap();
                if !answered {
                    break;
                }
            }
        });
        // B-118: 残ったタスクを片付けてから判定する
        crate::runtime::shutdown_thread();
        let got: Vec<_> = out_rx.iter().collect();
        let want: Vec<_> = (0..ROUNDS).map(|r| (r, true, true, true)).collect();
        assert_eq!(
            got, want,
            "(round, key update sent, key update read, response received)"
        );
        peer.join().unwrap();
    }
}

/// B-1038: 要求の本文の受信のクレジットは、受け手へ渡した分だけ返す
#[cfg(all(test, unix, feature = "http2"))]
mod b1038_tests {
    use super::*;
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder, FrameHeader};
    use crate::http2::hpack::HpackEncoder;
    use crate::http2::settings::defaults;
    use crate::pool::idle_tls_test_util as util;
    use crate::stream_channel::{Notify, Receiver, Sender};
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;

    const STREAM_WINDOW: usize = 256 * 1024;
    const BODY: usize = 8 * STREAM_WINDOW;

    /// 本文の `at` バイト目
    fn byte(at: usize) -> u8 {
        (at % 251) as u8
    }

    struct Upload {
        body: Receiver<Bytes>,
        resp: Sender<H2RespMsg>,
        notify: Notify,
    }

    type Uploads = Rc<RefCell<VecDeque<Upload>>>;

    /// 本文を流す経路で受け、読むのを試験に任せるサービス。`limit` は本文の上限（0 は上限なし）
    struct Held {
        uploads: Uploads,
        limit: u64,
    }

    impl H2Service for Held {
        fn streaming_plan<S>(
            &self,
            _conn: &http2::Http2Connection<S>,
            _stream_id: u32,
            _client_ip: &str,
            _client_socket_addr: SocketAddr,
        ) -> H2StreamPlan
        where
            S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
        {
            H2StreamPlan {
                streaming: Some(self.limit),
                ..H2StreamPlan::BUFFERED
            }
        }

        fn spawn(
            &self,
            _ctx: H2RequestCtx,
            req_rx: Option<Receiver<Bytes>>,
            resp: Sender<H2RespMsg>,
            notify: Notify,
        ) {
            self.uploads.borrow_mut().push_back(Upload {
                body: req_rx.expect("a streamed body"),
                resp,
                notify,
            });
        }
    }

    /// ウィンドウを守って、送れるだけ送るクライアント
    struct Client {
        sock: UnixStream,
        enc: FrameEncoder,
        dec: FrameDecoder,
        hpack: HpackEncoder,
        conn_credit: usize,
        credit: HashMap<u32, usize>,
        sent: HashMap<u32, usize>,
        updates: HashMap<u32, usize>,
        answered: Vec<u32>,
        /// 届いた RST_STREAM（`None` なら、届いたら落とす）
        resets: Option<HashMap<u32, u32>>,
        pongs: usize,
    }

    impl Client {
        fn new(sock: UnixStream) -> Self {
            sock.set_read_timeout(Some(util::LIMIT)).unwrap();
            sock.set_write_timeout(Some(util::LIMIT)).unwrap();
            let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
            let mut c = Client {
                sock,
                dec: FrameDecoder::new(1 << 20),
                hpack: HpackEncoder::new(4096),
                conn_credit: defaults::CONNECTION_WINDOW_SIZE as usize,
                credit: HashMap::new(),
                sent: HashMap::new(),
                updates: HashMap::new(),
                answered: Vec::new(),
                resets: None,
                pongs: 0,
                enc,
            };
            let mut hello = defaults::CONNECTION_PREFACE.to_vec();
            hello.extend_from_slice(&c.enc.encode_settings(&[], false));
            c.sock.write_all(&hello).unwrap();
            c.settle();
            // 接続を始める時に、設定の値まで広げる分は数えない
            c.updates.clear();
            c
        }

        fn read_frame(&mut self) {
            let mut h = [0u8; FrameHeader::SIZE];
            self.sock.read_exact(&mut h).unwrap();
            let header = self.dec.decode_header(&h).unwrap();
            let mut payload = vec![0u8; header.length as usize];
            self.sock.read_exact(&mut payload).unwrap();
            match self.dec.decode(&header, &payload).unwrap() {
                Frame::WindowUpdate {
                    stream_id,
                    increment,
                } => {
                    *self.updates.entry(stream_id).or_default() += 1;
                    if stream_id == 0 {
                        self.conn_credit += increment as usize;
                    } else {
                        *self.credit.get_mut(&stream_id).unwrap() += increment as usize;
                    }
                }
                Frame::Ping { ack: true, .. } => self.pongs += 1,
                Frame::Headers { stream_id, .. } => self.answered.push(stream_id),
                Frame::RstStream {
                    stream_id,
                    error_code,
                } if self.resets.is_some() => {
                    let resets = self.resets.as_mut().unwrap();
                    resets.insert(stream_id, error_code);
                }
                f @ (Frame::RstStream { .. } | Frame::GoAway { .. }) => panic!("{f:?}"),
                _ => {}
            }
        }

        /// ここまで送った分を veil が処理して、返せるクレジットを返し終えるまで待つ（PING の返事は受けた周回の中で書き、
        /// 溜まりを渡してクレジットを返すのは次の周回の初め）
        fn settle(&mut self) {
            for _ in 0..3 {
                let ping = self.enc.encode_ping(&[0; 8], false);
                self.sock.write_all(&ping).unwrap();
                let want = self.pongs + 1;
                while self.pongs < want {
                    self.read_frame();
                }
            }
        }

        fn open(&mut self, id: u32) {
            self.open_with_length(id, None);
        }

        fn open_with_length(&mut self, id: u32, length: Option<usize>) {
            let length = length.map(|n| n.to_string());
            let mut headers: Vec<(&[u8], &[u8], bool)> = vec![
                (b":method", b"POST", false),
                (b":scheme", b"http", false),
                (b":authority", b"localhost", false),
                (b":path", b"/", false),
            ];
            if let Some(n) = &length {
                headers.push((b"content-length", n.as_bytes(), false));
            }
            let block = self.hpack.encode(&headers).unwrap();
            let mut out = Vec::new();
            self.enc
                .encode_headers_into(&mut out, id, &block, false, true, None);
            self.sock.write_all(&out).unwrap();
            self.credit.insert(id, STREAM_WINDOW);
            self.sent.insert(id, 0);
        }

        /// DATA を 1 つ送る。ウィンドウが足りなければ落とす
        fn send_chunk(&mut self, id: u32, n: usize, end: bool) {
            let credit = self.conn_credit.min(self.credit[&id]);
            assert!(n <= credit, "stream {id}: only {credit} bytes of credit");
            let at = self.sent[&id];
            let data: Vec<u8> = (at..at + n).map(byte).collect();
            let frame = self.enc.encode_data(id, &data, end);
            self.sock.write_all(&frame).unwrap();
            self.conn_credit -= n;
            *self.credit.get_mut(&id).unwrap() -= n;
            self.sent.insert(id, at + n);
        }

        /// ウィンドウの分だけ送る。送ったバイト数
        fn send_window(&mut self, id: u32) -> usize {
            let start = self.sent[&id];
            loop {
                let at = self.sent[&id];
                let n = (BODY - at)
                    .min(self.conn_credit)
                    .min(self.credit[&id])
                    .min(16 * 1024);
                if n == 0 {
                    return at - start;
                }
                self.send_chunk(id, n, at + n == BODY);
            }
        }

        /// クレジットが戻らなくなるまで送る。このストリームで送れたバイト数
        fn send_until_blocked(&mut self, id: u32) -> usize {
            loop {
                // 受け手が読んだ分のクレジットが届いているかもしれないので、先に読む
                self.settle();
                if self.send_window(id) == 0 {
                    return self.sent[&id];
                }
            }
        }

        /// 本文を最後まで送って応答を待つ
        fn finish(&mut self, id: u32) {
            while !self.answered.contains(&id) {
                self.send_window(id);
                self.read_frame();
            }
        }
    }

    /// 接続のウィンドウが `conn_window` の接続を動かし、`client` を別のスレッドで走らせる
    fn run<T: Send + 'static, F: std::future::Future<Output = ()> + 'static>(
        conn_window: usize,
        client: impl FnOnce(Client) -> T + Send + 'static,
        server: impl FnOnce(Uploads) -> F,
    ) -> T {
        run_with_limit(conn_window, 0, client, server)
    }

    /// [`run`] と同じ。`limit` は要求の本文の上限（0 は上限なし）
    // 理由付き allow: テスト用の同期クライアントのスレッド（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn run_with_limit<T: Send + 'static, F: std::future::Future<Output = ()> + 'static>(
        conn_window: usize,
        limit: u64,
        client: impl FnOnce(Client) -> T + Send + 'static,
        server: impl FnOnce(Uploads) -> F,
    ) -> T {
        let (ours, sock) = util::plain_pair();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let r = client(Client::new(sock));
            let _ = done_tx.send(());
            r
        });
        let uploads = Uploads::default();
        let svc = Held {
            uploads: uploads.clone(),
            limit,
        };
        let server = server(uploads);
        crate::runtime::block_on(async move {
            let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
            crate::runtime::spawn(async move {
                let settings = http2::Http2Settings {
                    initial_window_size: STREAM_WINDOW as u32,
                    connection_window_size: conn_window as u32,
                    ..Default::default()
                };
                let mut conn = http2::Http2Connection::new(ours, settings);
                conn.handshake().await.expect("handshake");
                let mut metric = ActiveConnectionMetric::new(false);
                let client = H2ClientConn::new("127.0.0.1", addr, conn.raw_fd());
                let _ =
                    handle_http2_requests_with(&mut conn, client.client(), &mut metric, None, &svc)
                        .await;
            });
            server.await;
            // 最後の応答を書き終えるまで接続のタスクを動かす
            util::recv_signal(&done_rx).await;
        });
        // B-118: 残ったタスクを片付けてから判定する
        crate::runtime::shutdown_thread();
        peer.join().unwrap()
    }

    async fn next_upload(uploads: &Uploads) -> Option<Upload> {
        let deadline = Instant::now() + util::LIMIT;
        while Instant::now() < deadline {
            if let Some(u) = uploads.borrow_mut().pop_front() {
                return Some(u);
            }
            crate::runtime::time::sleep(Duration::from_millis(1)).await;
        }
        None
    }

    /// 本文の `at` バイト目から最後まで読み、204 を返す。読めた本文が送った物と同じか
    async fn receive(u: Upload, mut at: usize) -> bool {
        let mut same = true;
        loop {
            match crate::runtime::time::timeout(util::LIMIT, u.body.recv()).await {
                Ok(Some(chunk)) => {
                    u.notify.notify();
                    same &= chunk.iter().enumerate().all(|(i, &b)| b == byte(at + i));
                    at += chunk.len();
                }
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        let head = H2RespMsg::Head {
            status: 204,
            headers: Vec::new(),
            end_stream: true,
        };
        let sent = u.resp.try_send(head).is_ok();
        u.notify.notify();
        sent && same && at == BODY && !u.body.is_cut_off()
    }

    /// 少しずつしか読まない受け手のストリームで、veil が持つ本文は、ストリームのウィンドウとチャネルの分まで（受け手が塊を
    /// 1 つ読むたびに、溜まっている分のクレジットまで返すと、本文の大きさまで伸びる）。受け手が止まっている間も、同じ接続の
    /// ほかのストリームは最後まで進み、受け手が読み始めれば残りも流れる
    #[test]
    fn b1038_slow_receiver_holds_at_most_one_window() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const STEPS: usize = 12;
        const CHUNK: usize = 16 * 1024;
        let (sent_tx, sent_rx) = std::sync::mpsc::channel::<usize>();
        let (read_tx, read_rx) = std::sync::mpsc::channel::<()>();
        // (veil が持つ本文の最大, 速い方の本文, 遅い方の本文)
        let seen = Rc::new(RefCell::new((0, false, false)));
        let got = seen.clone();
        let updates = run(
            2 * STREAM_WINDOW,
            move |mut c| {
                c.open(1);
                for _ in 0..STEPS {
                    let sent = c.send_until_blocked(1);
                    sent_tx.send(sent).unwrap();
                    read_rx.recv_timeout(util::LIMIT).unwrap();
                }
                c.open(3);
                c.finish(3);
                sent_tx.send(0).unwrap();
                c.finish(1);
                c.updates
            },
            move |uploads| async move {
                let Some(slow) = next_upload(&uploads).await else {
                    return;
                };
                let mut at = 0;
                for _ in 0..STEPS {
                    let Some(sent) = util::recv_signal(&sent_rx).await else {
                        return;
                    };
                    let most = got.borrow().0.max(sent - at);
                    got.borrow_mut().0 = most;
                    // 塊を 1 つだけ読む
                    let read = crate::runtime::time::timeout(util::LIMIT, slow.body.recv()).await;
                    let Ok(Some(chunk)) = read else {
                        return;
                    };
                    at += chunk.len();
                    slow.notify.notify();
                    read_tx.send(()).unwrap();
                }
                let Some(fast) = next_upload(&uploads).await else {
                    return;
                };
                let fast = receive(fast, 0).await;
                got.borrow_mut().1 = fast;
                if util::recv_signal(&sent_rx).await.is_none() {
                    return;
                }
                let slow = receive(slow, at).await;
                got.borrow_mut().2 = slow;
            },
        );
        let (held, fast, slow) = *seen.borrow();
        eprintln!("B1038 held at most {held} bytes; WINDOW_UPDATE frames {updates:?}");
        assert!(
            (STREAM_WINDOW..=STREAM_WINDOW + H2_REQ_CHANNEL_CAP * CHUNK).contains(&held),
            "{held} bytes of the body are held"
        );
        assert_eq!((fast, slow), (true, true), "(fast, slow) bodies");
        // 1 つの WINDOW_UPDATE は、ストリームのウィンドウの半分より多くを返す
        let most = BODY / (STREAM_WINDOW / 2);
        for (id, bodies) in [(1, 1), (3, 1), (0, 2)] {
            let n = updates.get(&id).copied().unwrap_or(0);
            assert!(n <= bodies * most, "stream {id}: {n} WINDOW_UPDATE frames");
        }
    }

    /// 溜まりを残したままリセットされたストリームの分は、接続のウィンドウへ戻る（何回繰り返しても、次のストリームは
    /// ウィンドウの分を送れる）
    #[test]
    fn b1038_reset_streams_return_their_backlog() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const ROUNDS: u32 = 8;
        let accepted = run(
            2 * STREAM_WINDOW,
            move |mut c| {
                let mut accepted = Vec::new();
                for round in 0..ROUNDS {
                    let id = 2 * round + 1;
                    c.open(id);
                    accepted.push(c.send_until_blocked(id));
                    let rst = c.enc.encode_rst_stream(id, 8);
                    c.sock.write_all(&rst).unwrap();
                    c.settle();
                }
                accepted
            },
            |_| async {},
        );
        assert_eq!(accepted, [STREAM_WINDOW; ROUNDS as usize]);
    }

    /// 接続のウィンドウがストリームのウィンドウと同じか、それより小さくても（警告は出すが、使える）、溜まりが掃ければ、待っていた
    /// ほかのストリームも含めて最後まで進む
    #[test]
    fn b1038_small_connection_windows_move_again_once_the_backlog_drains() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        for conn_window in [STREAM_WINDOW, defaults::CONNECTION_WINDOW_SIZE as usize] {
            let (stuck_tx, stuck_rx) = std::sync::mpsc::channel::<()>();
            let seen = Rc::new(RefCell::new((false, false)));
            let got = seen.clone();
            let behind = run(
                conn_window,
                move |mut c| {
                    c.open(1);
                    c.send_until_blocked(1);
                    c.open(3);
                    let behind = c.send_until_blocked(3);
                    stuck_tx.send(()).unwrap();
                    c.finish(1);
                    c.finish(3);
                    behind
                },
                move |uploads| async move {
                    let Some(first) = next_upload(&uploads).await else {
                        return;
                    };
                    let Some(second) = next_upload(&uploads).await else {
                        return;
                    };
                    if util::recv_signal(&stuck_rx).await.is_none() {
                        return;
                    }
                    let first = receive(first, 0).await;
                    got.borrow_mut().0 = first;
                    let second = receive(second, 0).await;
                    got.borrow_mut().1 = second;
                },
            );
            assert_eq!(behind, 0, "{conn_window}: the first body holds the window");
            assert_eq!(*seen.borrow(), (true, true), "{conn_window}: bodies");
        }
    }

    /// 溜まりを残したままストリームが終わる道（RST_STREAM を受けた道のほか）
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Cut {
        /// 本文の上限を超えた（413）
        TooLarge,
        /// 宣言より長い本文（ストリームの誤り）
        LengthMismatch,
        /// END_STREAM の後の DATA（流す経路を終えたストリームなので、溜める経路の誤りになる）
        DataAfterEnd,
        /// 本文を読まずに応答を終えた
        EarlyResponse,
        /// 応答をクライアントが読まず、見回りが打ち切った
        SendStall,
    }

    /// `rounds` 本のストリームを、溜まりを残したまま `cut` の道で終わらせる。溜まりの分が接続のウィンドウへ戻っていれば、どの
    /// 1 本も同じ量を送れて、最後の 1 本はストリームのウィンドウの全部を送れる
    fn backlog_returns_after(cut: Cut, conn_window: usize, rounds: u32) {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const CHUNK: usize = 16 * 1024;
        const CHUNKS: usize = 13;
        /// 最後の塊で超える上限・宣言
        const LIMIT: usize = (CHUNKS - 1) * CHUNK;
        let limit = if cut == Cut::TooLarge { LIMIT } else { 0 };
        let (sent_tx, sent_rx) = std::sync::mpsc::channel::<()>();
        let (codes, last) = run_with_limit(
            conn_window,
            limit as u64,
            move |mut c| {
                c.resets = Some(HashMap::new());
                let mut codes = Vec::new();
                for round in 0..rounds {
                    let id = 2 * round + 1;
                    c.open_with_length(id, (cut == Cut::LengthMismatch).then_some(LIMIT));
                    for n in 1..=CHUNKS {
                        c.send_chunk(id, CHUNK, cut == Cut::DataAfterEnd && n == CHUNKS);
                    }
                    if cut == Cut::DataAfterEnd {
                        c.settle();
                        c.send_chunk(id, CHUNK, false);
                    }
                    if matches!(cut, Cut::EarlyResponse | Cut::SendStall) {
                        c.settle();
                        sent_tx.send(()).unwrap();
                    }
                    while !c.resets.as_ref().unwrap().contains_key(&id) {
                        c.read_frame();
                    }
                    codes.push(c.resets.as_ref().unwrap()[&id]);
                    c.settle();
                }
                let id = 2 * rounds + 1;
                c.open(id);
                // 上限のある回は、上限まで
                let last = if limit > 0 {
                    for _ in 1..CHUNKS {
                        c.send_chunk(id, CHUNK, false);
                    }
                    STREAM_WINDOW
                } else {
                    c.send_until_blocked(id)
                };
                if matches!(cut, Cut::EarlyResponse | Cut::SendStall) {
                    sent_tx.send(()).unwrap();
                }
                (codes, last)
            },
            move |uploads| async move {
                if !matches!(cut, Cut::EarlyResponse | Cut::SendStall) {
                    return;
                }
                let mut kept = Vec::new();
                for _ in 0..rounds {
                    let Some(u) = next_upload(&uploads).await else {
                        return;
                    };
                    if util::recv_signal(&sent_rx).await.is_none() {
                        return;
                    }
                    let Upload { body, resp, notify } = u;
                    let head = |end_stream| H2RespMsg::Head {
                        status: 200,
                        headers: Vec::new(),
                        end_stream,
                    };
                    let resp = if cut == Cut::EarlyResponse {
                        assert!(resp.try_send(head(true)).is_ok());
                        None
                    } else {
                        // クライアントは応答のウィンドウ（65,535）を広げない
                        let more = Bytes::from(vec![0u8; 128 * 1024]);
                        assert!(resp.try_send(H2RespMsg::SendTimeout(1)).is_ok());
                        assert!(resp.try_send(head(false)).is_ok());
                        assert!(resp.try_send(H2RespMsg::Body(more)).is_ok());
                        Some(resp)
                    };
                    notify.notify();
                    // 本文の受信端は開けたままにする（閉じると、溜まりはそこで捨てて返る）
                    kept.push((body, resp));
                }
                // 最後のストリームと前のストリームの本文の受信端は、クライアントが測り終えた合図まで持つ（測っている間に
                // 落ちると、溜まりの分が戻って、ストリームのウィンドウより多く送れる）
                let last = next_upload(&uploads).await;
                util::recv_signal(&sent_rx).await;
                drop((last, kept));
            },
        );
        let code = match cut {
            Cut::TooLarge | Cut::EarlyResponse => http2::Http2ErrorCode::NoError,
            Cut::LengthMismatch => http2::Http2ErrorCode::ProtocolError,
            Cut::DataAfterEnd => http2::Http2ErrorCode::StreamClosed,
            Cut::SendStall => http2::Http2ErrorCode::Cancel,
        };
        assert_eq!(codes, vec![code as u32; rounds as usize], "{cut:?}");
        assert_eq!(last, STREAM_WINDOW, "{cut:?}");
    }

    #[test]
    fn b1038_backlog_returns_after_a_body_over_the_limit() {
        backlog_returns_after(Cut::TooLarge, 2 * STREAM_WINDOW, 8);
    }

    #[test]
    fn b1038_backlog_returns_after_a_stream_error() {
        backlog_returns_after(Cut::LengthMismatch, 2 * STREAM_WINDOW, 8);
    }

    #[test]
    fn b1038_backlog_returns_after_data_past_the_end() {
        backlog_returns_after(Cut::DataAfterEnd, 2 * STREAM_WINDOW, 8);
    }

    #[test]
    fn b1038_backlog_returns_after_an_early_response() {
        backlog_returns_after(Cut::EarlyResponse, 2 * STREAM_WINDOW, 8);
    }

    /// B-1047: 上流が本文の途中で断り、応答が続いている間、読まれない本文は接続のウィンドウを占めない（ほかの要求の
    /// 本文は最後まで進む）。読まない本文の続きは送らせない
    #[test]
    // 理由付き allow: テスト用の上流の側の同期の書き込み（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b1047_an_early_response_releases_the_connection_window() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let received = Rc::new(RefCell::new(false));
        let got = received.clone();
        let sent = run(
            STREAM_WINDOW,
            |mut c| {
                // 試験の終わりに、終わらない応答のストリームがリセットされてもよい
                c.resets = Some(HashMap::new());
                c.open(1);
                while !c.answered.contains(&1) {
                    c.send_window(1);
                    c.read_frame();
                }
                let sent = c.send_until_blocked(1);
                c.open(3);
                c.finish(3);
                sent
            },
            |uploads| async move {
                let Some(early) = next_upload(&uploads).await else {
                    return;
                };
                // 本文を読まずに断り、応答を終えない上流（2xx なら、中継は本文を送り続ける）
                let (mut backend, mut upstream) = util::plain_pair();
                upstream
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 1000\r\n\r\nearly")
                    .unwrap();
                crate::runtime::spawn(async move {
                    h2_run_streaming_upload(
                        &mut backend,
                        b"POST / HTTP/1.1\r\nHost: u\r\nTransfer-Encoding: chunked\r\n\r\n"
                            .to_vec(),
                        &early.body,
                        &CompressionConfig::default(),
                        crate::config::ClientAccept::NONE,
                        &SecurityConfig::default(),
                        &early.resp,
                        &early.notify,
                    )
                    .await;
                });
                if let Some(other) = next_upload(&uploads).await {
                    let same = receive(other, 0).await;
                    *got.borrow_mut() = same;
                }
                drop(upstream);
            },
        );
        assert!(*received.borrow(), "the other body did not arrive");
        assert!(sent < BODY, "the unread body was accepted to the end");
    }

    /// 打ち切りまで 3 秒ほどかかるので 1 本だけ（接続のウィンドウを 1 本分にして、1 本の返し忘れで足りなくする）
    #[test]
    fn b1038_backlog_returns_after_a_stalled_response() {
        backlog_returns_after(Cut::SendStall, STREAM_WINDOW, 1);
    }

    /// 小さい DATA を大量に溜めても、断片の数はウィンドウで決まる数で止まり、中身は変わらない
    #[test]
    fn b1038_small_fragments_are_merged_in_the_backlog() {
        for size in [1usize, 7, 1023] {
            let mut pending = VecDeque::new();
            let mut total = 0;
            while total < STREAM_WINDOW {
                h2_push_pending(&mut pending, (total..total + size).map(byte).collect());
                total += size;
            }
            assert!(
                pending.len() <= REQ_PENDING_COMPACT + 2 * total / REQ_PENDING_SMALL,
                "{} fragments of {size} bytes",
                pending.len()
            );
            let all = pending.iter().flat_map(|b| b.iter().copied());
            assert!(all.eq((0..total).map(byte)), "{size}");
        }
        // 大きい DATA は写さない
        let mut pending = VecDeque::new();
        for _ in 0..2 * REQ_PENDING_COMPACT {
            h2_push_pending(&mut pending, vec![0; REQ_PENDING_SMALL]);
        }
        assert_eq!(pending.len(), 2 * REQ_PENDING_COMPACT);
    }
}
