//! バッファ経路の要求タスク（メインループから切り離す。B-97）
//!
//! F-233 で `src/http3_server.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// B-97: バッファ経路の要求タスク（メインループから切り離す）
// ====================

/// B-97: バッファ経路（静的配信・メトリクス・gRPC・Wasm 適用・h2c 上流・`buffering = "full"` 等）の
/// 要求 1 件を処理するタスクの文脈。
///
/// 従来はメインループが `handle_request` を await しており、上流 I/O・offload・Wasm の実行中は
/// **そのワーカーの全 HTTP/3 接続の受信・ACK・送信が止まっていた**。ストリーミング経路
/// （F-32）と同じアクターモデルに揃え、タスクは quiche に一切触れず、応答を
/// [`crate::http3_stream::RespMsg`] としてチャネルへ流す。quiche への送出（フロー制御・
/// StreamBlocked の保留）はメインループの `drive_proxy_streams` が行う。
pub(super) struct H3BufferedTask {
    /// ログ用のストリーム ID。
    pub(super) stream_id: u64,
    pub(super) peer_addr: SocketAddr,
    pub(super) client_ip: crate::http_utils::IpStr,
    /// 応答の送信端。応答を送り切った時点で `None`（drop = fin）にし、アクセスログ・
    /// Wasm `on_log` の完了を待たずに fin を出せるようにする。
    pub(super) resp_tx: Option<crate::http3_stream::RespSender>,
    pub(super) notify: crate::http3_stream::ConnWaker,
    /// ルートの `[route.traffic.cors]` の実際の応答に足すヘッダ（F-273。ルートの解決の後に入れ、応答の head に足す）
    pub(super) cors: Option<std::sync::Arc<crate::route_cors::CorsActual>>,
    /// HEAD の要求（どの応答でも本文を送らない。B-266）
    pub(super) head_req: bool,
    /// ルートの `remove_response_headers` に `Server` がある（自分の `server` も付けない。ルートの解決の後に入れる）
    pub(super) removes_server: bool,
    /// 要求のトレーラ（Proxy-Wasm の `on_http_request_trailers` に渡す。上流へは送らない。F-313）
    #[cfg(feature = "wasm")]
    pub(super) req_trailers: Vec<h3::Header>,
    /// 送った応答のステータス（0 はまだ。Proxy-Wasm の `on_log` に渡す。F-336）
    #[cfg(feature = "wasm")]
    pub(super) sent_status: std::cell::Cell<u16>,
    /// `classify` が引いたルート（`None` はタスクが設定を読んで引く。F-324）。`classify` がこのルートで検査を
    /// 済ませていれば、その印と、`classify` が引いたキャッシュの結果も持つ（B-553）
    pub(super) routed: Option<ClassifiedRoute>,
}

/// `classify` が引いたルート（F-324）。バッファ経路の要求のタスクが設定を読み直さず、ルートも引き直さないように渡す。
///
/// `classify` は要求の `[route.security]` を 1 回だけ、中継するルートで検査する。検査の印（`checked`）はそのルートと
/// 一緒にしか渡さない。ルートを自分で引き直したタスクは、そのルートを必ず検査する（B-553。以前は印の代わりに
/// キャッシュの結果だけを渡していて、設定のリロードの後にタスクが引き直した別のルートを検査せずに中継し得た）。
///
/// 検査していないルートは、ワーカーのルートの表の値（トラフィック制御の無いルート。下見と本番で同じ値になる）と
/// 「ルートが無い」だけを渡す（トラフィック制御の選んだ値は、下見ではフォルトの中断を引いていない。タスクが引き直す）。
/// `classify` はメトリクス・管理 API の要求をルートを引く前にバッファ経路へ回すので、これがある要求はタスクでも
/// ルートの照合へ進む。フィールドはこのモジュールの外から書けない（作るのは下の 2 つの関数だけ）
pub(super) struct ClassifiedRoute {
    /// ルートの値。`None` は合うルートが無い（404）。タスクが取り出した後も `None`
    target: Option<crate::l7::RouteMatch>,
    /// `classify` がこのルート（`target`）で `[route.security]` を検査して通した。タスクは受け取った本文の長さだけ
    /// 見る（検査し直すとレート制限を 1 要求で 2 回数える。B-552）
    checked: bool,
    /// `classify` が引いたキャッシュの結果（当たり・バッファ経路へ回した外れ。引き直して当たり・外れを数え直さない。
    /// F-257）。`checked` のときだけ `Some` になり得る（検査したルートの結果だけを使う。B-553）
    cache: Option<crate::proxy::cache_lookup::CacheLookup>,
    /// Wasm のモジュールのあるルートのエンジンのワーカーの写し（[`h3_route_request`] と同じ）
    #[cfg(feature = "wasm")]
    wasm_engine: Option<std::rc::Rc<crate::wasm::WorkerEngine>>,
}

impl ClassifiedRoute {
    /// `classify` が検査していないルート（ワーカーの表の値か、合うルートが無い）。`config` は `classify` が要求の入口で
    /// 1 回だけ読んだ設定
    pub(super) fn unchecked(
        config: &crate::config::RuntimeConfig,
        target: Option<std::rc::Rc<crate::l7::RouteTarget>>,
    ) -> Self {
        #[cfg(not(feature = "wasm"))]
        let _ = config;
        Self {
            #[cfg(feature = "wasm")]
            wasm_engine: target
                .as_ref()
                .and_then(|t| h3_wasm_engine(config, &t.backend)),
            target: target.map(crate::l7::RouteMatch::Worker),
            checked: false,
            cache: None,
        }
    }

    /// `classify` が `[route.security]` を検査して通したルート（トラフィック制御の選んだ値も、複製せずに移して渡す）と、
    /// そのルートで引いたキャッシュの結果（`None` は引いていない）
    pub(super) fn checked(
        config: &crate::config::RuntimeConfig,
        target: crate::l7::RouteMatch,
        cache: Option<crate::proxy::cache_lookup::CacheLookup>,
    ) -> Self {
        #[cfg(not(feature = "wasm"))]
        let _ = config;
        Self {
            #[cfg(feature = "wasm")]
            wasm_engine: h3_wasm_engine(config, &target.backend),
            target: Some(target),
            checked: true,
            cache,
        }
    }
}

/// バッファ経路の要求タスク本体。
///
/// `async fn` にせず `async move` のブロックを返す（`async fn` は引数をフューチャの状態に 2 度置く（受け取った値と、
/// 本体の局所変数へ移した値）。`H3BufferedTask` は 250 バイト近くあり、要求ごとにタスクのプールのスロットの中で作る）
// clippy の `manual_async_fn` は `async fn` へ戻すよう勧めるが、戻すと上の 2 度置きでフューチャが大きくなる
#[allow(clippy::manual_async_fn)]
pub(super) fn buffered_request_task(
    mut task: H3BufferedTask,
    headers: Vec<h3::Header>,
    body: Bytes,
) -> impl std::future::Future<Output = ()> {
    async move {
        if let Err(e) = task.handle_request(&headers, &body).await {
            // 送信失敗（クライアントがストリームをリセット）など。応答を送れていなければ
            // メインループが送信端の close を見て 502 を返す。
            debug!(
                "[HTTP/3] buffered request on stream {} ended: {}",
                task.stream_id, e
            );
        }
        task.finish();
    }
}

/// 借用ヘッダ列を 1 回の確保に詰めて `RespHeaders` にする（ヘッダごとの確保をしない）。
///
/// `:status` は除き、`content_length` が `Some` なら `content-length` を末尾に足す。
/// 要求本文をストリーミングで受けるハンドラの起動パラメータ（F-209 #5）。
#[cfg(feature = "handler")]
pub(super) struct H3HandlerStream {
    pub(super) entry: std::sync::Arc<crate::api::handler::HandlerEntry>,
    // F-270: ルートの応答の圧縮
    pub(super) comp: Option<std::sync::Arc<crate::config::CompressionConfig>>,
    pub(super) req: crate::api::request::Request,
    pub(super) max_request_body: u64,
    /// `[route.traffic.cors]` の実際の応答に足すヘッダ（F-273。メインループが応答の head に足す）
    pub(super) cors: Option<std::sync::Arc<crate::route_cors::CorsActual>>,
    pub(super) log: H3AccessLog,
}

/// アクセスログに要る要求の情報（タスクがメインループの借用を持たないよう所有で持つ）。
#[cfg(feature = "handler")]
pub(super) struct H3AccessLog {
    pub(super) method: Bytes,
    pub(super) authority: Bytes,
    pub(super) path: Bytes,
    pub(super) user_agent: Bytes,
    pub(super) client_ip: crate::http_utils::IpStr,
}

/// 拡張 CONNECT（WebSocket over HTTP/3。F-288）のタスク。ルーティング・検査・上流のハンドシェイク・中継は
/// HTTP/2 と共有の [`crate::proxy::ws_tunnel::serve`] が行う（quiche には触れず、応答は `RespMsg` で返す）。
pub(super) async fn h3_tunnel_task(
    mut req: Box<crate::proxy::ws_tunnel::TunnelRequest>,
    req_rx: crate::http3_stream::Receiver<Bytes>,
    resp_tx: crate::http3_stream::RespSender,
    notify: crate::http3_stream::ConnWaker,
) {
    // 要求は箱に置いたまま `serve` に貸す（B-562: future に写さない）。アクセスログの要求先・時刻・IP は後で箱から読む
    // （`serve` が書き換えるのはハンドラのルートのヘッダだけ）。User-Agent はハンドラのルートで Proxy-Wasm が書き換える
    // 前の値を書くので先に取る（前と同じ）
    let user_agent = req
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(b"user-agent"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let out = crate::proxy::ws_tunnel::TunnelOut::H3 {
        tx: resp_tx,
        notify: notify.clone(),
    };
    let (status, sent, received) =
        crate::proxy::ws_tunnel::serve(&mut req, Some(req_rx), out).await;
    notify.notify();
    if status != 0 {
        log_access(
            b"CONNECT",
            &req.authority,
            &req.path,
            &user_agent,
            received,
            status,
            sent,
            req.start,
            req.h3_client_ip.as_ref().map_or("", |ip| ip.as_str()),
            "",
        );
    }
}

/// 要求本文をストリーミングで受けるハンドラのタスク（F-209 #5）。メインループが `req_rx` へ流す本文を
/// ハンドラの受信ストリームへ中継しながらハンドラを呼び、応答を `RespMsg` でメインループへ返す
/// （HTTP/2 の `h2_api_handler` と同じ形。両方向が同時に進むので gRPC の双方向が全二重になる）。
#[cfg(feature = "handler")]
pub(super) async fn h3_api_stream_task(
    h: Box<H3HandlerStream>,
    req_rx: crate::http3_stream::Receiver<Bytes>,
    resp_tx: crate::http3_stream::RespSender,
    notify: crate::http3_stream::ConnWaker,
) {
    let start = Instant::now();
    let H3HandlerStream {
        entry,
        comp,
        mut req,
        log,
        ..
    } = *h;
    let (mut body_tx, slot) = crate::api::stream::request_body_channel(REQ_CHAN_CAP);
    req.body_stream = Some(slot);
    let req_size = std::cell::Cell::new(0u64);
    let req_size_ref = &req_size;
    let rx = &req_rx;
    let notify_ref = &notify;
    // `body_tx` は move で持たせる（中継が終わったら drop して受信ストリームを終える）。
    // ハンドラとこの中継はどちらもチャネルの待ちだけで、起こされていない側を poll しても syscall は出ない。
    let pump = async move {
        while let Some(chunk) = rx.recv().await {
            req_size_ref.set(req_size_ref.get() + chunk.len() as u64);
            // 消費したらメインループを起こして残りの本文を受け取らせる（QUIC のフロー制御の補充）
            notify_ref.notify();
            if body_tx.send(chunk).await.is_err() {
                // ハンドラが受信ストリームを捨てた: 残りは読み捨てる（クライアントを止めない）
                while let Some(c) = rx.recv().await {
                    req_size_ref.set(req_size_ref.get() + c.len() as u64);
                    notify_ref.notify();
                }
                return;
            }
        }
        // B-187: fin の前に切れた（ストリームのリセット・接続の切断・上限超過）本文は、正常な終わりに見せない
        if rx.is_cut_off() {
            body_tx.abort();
        }
    };
    let work = h3_api_respond(&entry, comp.as_deref(), req, &resp_tx, &notify);
    let (status, sent) =
        match futures::future::select(std::pin::pin!(work), std::pin::pin!(pump)).await {
            futures::future::Either::Left((r, _pump)) => r,
            futures::future::Either::Right(((), work)) => work.await,
        };
    drop(resp_tx);
    notify.notify();
    log_access(
        &log.method,
        &log.authority,
        &log.path,
        &log.user_agent,
        req_size.get(),
        status,
        sent,
        start,
        log.client_ip.as_str(),
        "",
    );
}

/// ハンドラを呼んで応答を `RespMsg` で送る。戻り値 `(status, 送った本文のバイト数)`。
#[cfg(feature = "handler")]
pub(super) async fn h3_api_respond(
    entry: &crate::api::handler::HandlerEntry,
    comp: Option<&crate::config::CompressionConfig>,
    req: crate::api::request::Request,
    resp_tx: &crate::http3_stream::RespSender,
    notify: &crate::http3_stream::ConnWaker,
) -> (u16, u64) {
    use crate::api::stream::BodyChunk;
    use crate::http3_stream::RespMsg;
    use futures::StreamExt;
    let send = |msg: RespMsg| async move {
        let r = resp_tx.send(msg).await;
        notify.notify();
        r.is_ok()
    };
    let mut resp = crate::api::dispatch::call(entry, req, comp).await;
    crate::api::dispatch::h2_h3_headers(&mut resp);
    let status = resp.status_code();
    let stream = resp.take_stream();
    let headers: Vec<(&[u8], &[u8])> = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_ref(), v.as_ref()))
        .collect();
    let Some(mut stream) = stream else {
        let body = resp.body().clone();
        let len = body.len() as u64;
        let head = RespMsg::Head {
            status,
            headers: pack_resp_headers(&headers, Some(body.len())),
            own_server: true,
        };
        if send(head).await && !body.is_empty() {
            send(RespMsg::Body(body)).await;
        }
        return (status, len);
    };
    if !send(RespMsg::Head {
        status,
        headers: pack_resp_headers(&headers, None),
        own_server: true,
    })
    .await
    {
        return (status, 0);
    }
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
                RespMsg::Body(b)
            }
            BodyChunk::Trailers(mut t) => {
                crate::api::dispatch::lowercase_names(&mut t);
                send(RespMsg::Trailers(t)).await;
                return (status, sent);
            }
            BodyChunk::Abort(reason) => {
                ftlog::debug!("[api] streaming response aborted: {}", reason);
                // head 送出後のエラーはストリームのリセット
                send(RespMsg::Error { status: 500 }).await;
                return (status, sent);
            }
        };
        if !send(msg).await {
            // クライアントがストリームを閉じた: ストリームを drop してハンドラ側へ伝える
            return (status, sent);
        }
    }
    (status, sent)
}

/// Whether a `Vary` line already lists `Accept-Encoding` (or is `*`).
fn vary_covers_accept_encoding(headers: &[(Vec<u8>, Vec<u8>)]) -> bool {
    headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(b"vary"))
        .flat_map(|(_, v)| v.split(|&b| b == b','))
        .map(<[u8]>::trim_ascii)
        .any(|t| t == b"*" || t.eq_ignore_ascii_case(b"accept-encoding"))
}

pub(super) fn pack_resp_headers(
    headers: &[(&[u8], &[u8])],
    content_length: Option<usize>,
) -> crate::http3_stream::RespHeaders {
    let mut len_buf = itoa::Buffer::new();
    let cl: Option<&str> = content_length.map(|n| len_buf.format(n));
    let keep = |name: &[u8]| name != b":status";
    let mut total = cl.map_or(0, |v| b"content-length".len() + v.len());
    let mut count = usize::from(cl.is_some());
    for (n, v) in headers.iter().filter(|(n, _)| keep(n)) {
        total += n.len() + v.len();
        count += 1;
    }
    let mut buf = BytesMut::with_capacity(total);
    for (n, v) in headers.iter().filter(|(n, _)| keep(n)) {
        buf.extend_from_slice(n);
        buf.extend_from_slice(v);
    }
    if let Some(v) = cl {
        buf.extend_from_slice(b"content-length");
        buf.extend_from_slice(v.as_bytes());
    }
    let buf = buf.freeze();
    let mut out = Vec::with_capacity(count);
    let mut off = 0;
    for (n, v) in headers.iter().filter(|(n, _)| keep(n)) {
        let name = buf.slice(off..off + n.len());
        off += n.len();
        let value = buf.slice(off..off + v.len());
        off += v.len();
        out.push((name, value));
    }
    if let Some(v) = cl {
        let name = buf.slice(off..off + b"content-length".len());
        off += b"content-length".len();
        out.push((name, buf.slice(off..off + v.len())));
    }
    out
}

/// 静的配信が見る要求ヘッダ（疑似ヘッダを除く。借用のまま）
fn static_request_h3<'a>(
    method: &[u8],
    headers: &'a [h3::Header],
) -> crate::static_response::StaticRequest<'a> {
    crate::static_response::StaticRequest::from_headers(
        method,
        headers
            .iter()
            .filter(|h| !h.name().starts_with(b":"))
            .map(|h| (h.name(), h.value())),
    )
}

/// F-171: HTTP/3 の要求ヘッダ（疑似ヘッダを除く）を 1 回の確保に詰めて所有ペアにする
/// （上流 HTTP/2 への転送用。ホップバイホップは上流クライアントが落とす）。
#[cfg(feature = "http2")]
pub(super) fn pack_h3_request_headers(
    headers: &[h3::Header],
    security: &SecurityConfig,
    added: &crate::proxy::AddedHeaders,
) -> crate::http3_stream::RespHeaders {
    // F-236（F4）: [route.security] の要求ヘッダの方針（削除・追加）を HTTP/2 の上流にも当てる
    let refs: Vec<(&[u8], &[u8])> = headers
        .iter()
        .filter(|h| !h.name().starts_with(b":"))
        .filter(|h| crate::proxy::forward_allowed(security, h.name()) && added.keeps(h.name()))
        .map(|h| (h.name(), h.value()))
        .chain(added.iter())
        .collect();
    pack_resp_headers(&refs, None)
}

/// Wasm のルートの要求の属性のうち、接続の両端（B-562）と大きさ（B-563）を、ルートのモジュールのどれかが読める群の分だけ
/// 作って置く（呼び出し元が、群の無いルートでは前と同じ値だけを置く。この関数はインライン化しない: 呼び出し元の要求ごとの
/// 経路に、群のあるルートの組み立てを載せない）
#[cfg(feature = "wasm")]
#[inline(never)]
#[allow(clippy::too_many_arguments)] // 理由: 要求のタスクの局所変数をそのまま借りる（構造体に詰めると群の無いルートでも組み立てる）
fn h3_set_wasm_request_info(
    modules_to_apply: &crate::wasm_plugin_config::WasmModules,
    authority: &[u8],
    start: std::time::Instant,
    notify: &crate::http3_stream::ConnWaker,
    peer: SocketAddr,
    header_block: usize,
    content_length: usize,
    body_len: usize,
    attrs: u8,
) {
    use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
    use crate::wasm::{request_str, RequestStr};
    let info = crate::wasm::RequestInfo {
        authority: request_str(RequestStr::Authority, authority, ""),
        scheme: "https",
        protocol: "HTTP/3",
        // `request.time`（F-338。アクセスログと同じ要求の開始時刻）
        start,
        // B-562: 接続の相手と、ワーカーが受けているソケットのアドレス（接続ごとに 1 つ作ったものの参照）
        conn: if attrs & (SOURCE | DESTINATION) != 0 {
            Some(notify.wasm_conn(peer, super::worker_local_addr()))
        } else {
            None
        },
        attrs,
    };
    if attrs & SIZES != 0 {
        // B-563: 復号した要求ヘッダの名前と値の長さの和（擬似ヘッダを含む。検査のために前から数えている）、`content-length`
        // （無ければ 0）と、受け終えた本文（要求ヘッダの段には見せず、本文の段・その後の段で見せる）
        modules_to_apply.set_request_info_and_sizes(
            info,
            crate::wasm::RequestSizes {
                header: u32::try_from(header_block).unwrap_or(u32::MAX),
                content_length: content_length as u64,
                body: body_len as u64,
                received: 0,
            },
        );
    } else {
        modules_to_apply.set_request_info(info);
    }
}

impl H3BufferedTask {
    /// 応答断片を 1 つ送ってメインループを起こす。
    async fn send_msg(&self, mut msg: crate::http3_stream::RespMsg) -> io::Result<()> {
        let tx = self
            .resp_tx
            .as_ref()
            .ok_or_else(|| io::Error::other("HTTP/3 response already sent"))?;
        // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。CORS の無いルートは分岐だけ）
        if let (Some(c), crate::http3_stream::RespMsg::Head { headers, .. }) =
            (&self.cors, &mut msg)
        {
            c.apply_bytes(headers);
        }
        match &mut msg {
            crate::http3_stream::RespMsg::Head {
                own_server,
                #[cfg(feature = "wasm")]
                status,
                ..
            } => {
                *own_server &= !self.removes_server;
                #[cfg(feature = "wasm")]
                self.sent_status.set(*status);
            }
            // head の前のエラーはメインループがそのステータスで応答する（F-336）
            #[cfg(feature = "wasm")]
            crate::http3_stream::RespMsg::Error { status } if self.sent_status.get() == 0 => {
                self.sent_status.set(*status);
            }
            _ => {}
        }
        // HEAD は本文を送らない（RFC 9110 §9.3.2。応答の作り手に関わらずここで落とす。B-266）
        if self.head_req && matches!(msg, crate::http3_stream::RespMsg::Body(_)) {
            return Ok(());
        }
        let r = tx.send(msg).await;
        self.notify.notify();
        r.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "HTTP/3 stream closed"))
    }

    /// クライアントが去った（ストリームが表から外れた）
    fn client_gone(&self) -> bool {
        self.resp_tx.as_ref().is_none_or(|tx| tx.is_closed())
    }

    /// 送信端を閉じる（メインループは fin を送る。応答未送出なら 502）。
    fn finish(&mut self) {
        if self.resp_tx.take().is_some() {
            self.notify.notify();
        }
    }

    /// 応答（head + 本文）を送り、送信端を閉じる。
    async fn send_response(
        &mut self,
        status: u16,
        headers: &[(&[u8], &[u8])],
        body: Option<Bytes>,
    ) -> io::Result<()> {
        use crate::http3_stream::RespMsg;
        // B-737: 204・304 は本文を持たない（RFC 9110 §15.3.5・§15.4.5）。本文も `content-length` も送らない（以前は本文を
        // 付けた 204・304〈プラグインのローカル応答・`Respond` の設定〉に DATA と長さを送った。HEAD の本文は `send_msg` が捨てる）
        let body = body.filter(|_| status != 204 && status != 304);
        // B-46: 既に content-length がある（プロキシ応答）なら重複させない。
        let has_cl = headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(b"content-length"));
        let cl = if has_cl {
            None
        } else {
            body.as_ref().map(|b| b.len())
        };
        self.send_msg(RespMsg::Head {
            status,
            headers: pack_resp_headers(headers, cl),
            own_server: true,
        })
        .await?;
        if let Some(b) = body {
            if !b.is_empty() {
                self.send_msg(RespMsg::Body(b)).await?;
            }
        }
        self.finish();
        Ok(())
    }

    /// ハンドラのストリーミング応答を送り、送信端を閉じる（F-197）。戻り値は本文のバイト数。
    ///
    /// `Err` は見出しを渡せなかった（クライアントが応答の前に去った）ときだけ。見出しの後でストリームが閉じたら
    /// （クライアントのリセット）そこで終えて、そこまでに渡した本文のバイト数を返す（呼び出し側は送ったステータスで
    /// 記録する。B-589。以前は `?` で返して記録しなかった）
    #[cfg(feature = "handler")]
    async fn send_api_stream(
        &mut self,
        status: u16,
        headers: &[(&[u8], &[u8])],
        mut stream: crate::api::stream::BodyStream,
    ) -> io::Result<usize> {
        use crate::api::stream::BodyChunk;
        use crate::http3_stream::RespMsg;
        use futures::StreamExt;
        self.send_msg(RespMsg::Head {
            status,
            headers: pack_resp_headers(headers, None),
            own_server: true,
        })
        .await?;
        let mut sent = 0usize;
        let mut carry: Option<BodyChunk> = None;
        loop {
            let chunk = match carry.take() {
                Some(c) => c,
                None => match stream.next().await {
                    Some(c) => c,
                    None => break,
                },
            };
            match chunk {
                BodyChunk::Data(b) if b.is_empty() => {}
                BodyChunk::Data(b) => {
                    let b = crate::api::stream::coalesce(
                        b,
                        &mut stream,
                        crate::api::stream::COALESCE_MAX,
                        &mut carry,
                    );
                    sent += b.len();
                    if self.send_msg(RespMsg::Body(b)).await.is_err() {
                        break;
                    }
                }
                BodyChunk::Trailers(mut t) => {
                    crate::api::dispatch::lowercase_names(&mut t);
                    let _ = self.send_msg(RespMsg::Trailers(t)).await;
                    break;
                }
                BodyChunk::Abort(reason) => {
                    ftlog::debug!("[api] streaming response aborted: {}", reason);
                    // head 送出後のエラーはストリームのリセット
                    let _ = self.send_msg(RespMsg::Error { status: 500 }).await;
                    break;
                }
            }
        }
        self.finish();
        Ok(sent)
    }

    /// エラーレスポンス送信
    async fn send_error_response(&mut self, status: u16, body: &'static [u8]) -> io::Result<()> {
        self.send_response(
            status,
            &[(b"content-type", b"text/plain")],
            Some(Bytes::from_static(body)),
        )
        .await
    }

    /// gRPC レスポンスを送信（初期 HEADERS → 本文 → trailers）。
    ///
    /// trailers はメインループが `send_additional_headers(is_trailer_section=true, fin=true)` で
    /// 送る（B-41: `send_response` は初期応答専用で、2 回目に使うとストリームが閉じない）。
    #[cfg(feature = "grpc")]
    async fn send_grpc_response(
        &mut self,
        headers: &[(&[u8], &[u8])],
        body: Option<Bytes>,
        grpc_status: u32,
        grpc_message: Option<&str>,
    ) -> io::Result<()> {
        use crate::grpc::status::{GrpcStatus, GrpcStatusCode};
        use crate::http3_stream::RespMsg;

        // 初期ヘッダ（content-type）。grpc-status/message は trailers 専用。
        let mut initial: Vec<(&[u8], &[u8])> = Vec::with_capacity(headers.len() + 1);
        initial.push((b"content-type", b"application/grpc"));
        initial.extend(filter_h3_grpc_initial_headers(headers));
        self.send_msg(RespMsg::Head {
            status: 200,
            headers: pack_resp_headers(&initial, None),
            own_server: true,
        })
        .await?;
        if let Some(b) = body {
            if !b.is_empty() {
                self.send_msg(RespMsg::Body(b)).await?;
            }
        }

        let code = GrpcStatusCode::from_u8(grpc_status as u8).unwrap_or(GrpcStatusCode::Unknown);
        let status = if let Some(msg) = grpc_message {
            GrpcStatus::error(code, msg)
        } else {
            GrpcStatus::from_code(code)
        };
        let trailer_pairs = status.to_trailers();
        let trailer_refs: Vec<(&[u8], &[u8])> = trailer_pairs
            .iter()
            .map(|(n, v)| (n.as_slice(), v.as_slice()))
            .collect();
        self.send_msg(RespMsg::Trailers(pack_resp_headers(&trailer_refs, None)))
            .await?;
        self.finish();
        Ok(())
    }

    /// HTTP/3 リクエストを処理（完全版）
    ///
    /// HTTP/1.1と同等のルーティング・セキュリティ・プロキシ機能をサポート。
    /// `handle_request_impl` を呼び出し、**成功・失敗（`?` による早期 return）を問わず**
    /// 最後に一度だけ `on_log`（`finish_h3_wasm_lifecycle`）を呼ぶ。
    ///
    /// F-132: `handle_request_impl` 内には `self.send_response(...).await?` 等、`?` で早期 return
    /// する箇所が多数あり、そこに個別に `on_log` 呼び出しを仕込むと取りこぼしうる
    /// （WASM コンテキストのリークに直結する）。このラッパで囲むことで、
    /// 離脱点の数に関係なく **1 リクエストにつきちょうど 1 回** だけ呼ばれることを構造的に
    /// 保証する（`handle_request_impl` 側は `finish_h3_wasm_lifecycle` を呼ばない）。
    async fn handle_request(
        &mut self,
        headers: &[h3::Header],
        request_body: &Bytes,
    ) -> io::Result<()> {
        #[cfg(feature = "wasm")]
        let mut wasm_modules_to_apply: Option<crate::wasm_plugin_config::WasmModules> = None;

        let result = self
            .handle_request_impl(
                headers,
                request_body,
                #[cfg(feature = "wasm")]
                &mut wasm_modules_to_apply,
            )
            .await;

        #[cfg(feature = "wasm")]
        finish_h3_wasm_lifecycle(&wasm_modules_to_apply, self.sent_status.get()).await;

        result
    }

    async fn handle_request_impl(
        &mut self,
        headers: &[h3::Header],
        request_body: &Bytes,
        #[cfg(feature = "wasm")] wasm_modules_to_apply: &mut Option<
            crate::wasm_plugin_config::WasmModules,
        >,
    ) -> io::Result<()> {
        // ヘッダーを解析（`headers` を借用するだけで、リクエストごとに `Vec` へコピーしない）
        let mut method: Option<&[u8]> = None;
        let mut path: Option<&[u8]> = None;
        let mut authority: Option<&[u8]> = None;
        let mut content_length: usize = 0;
        let mut accept_encoding: Option<&[u8]> = None;
        let mut user_agent: &[u8] = &[];

        for header in headers {
            match header.name() {
                b":method" => method = Some(header.value()),
                b":path" => path = Some(header.value()),
                b":authority" => authority = Some(header.value()),
                b"content-length" => {
                    if let Ok(s) = std::str::from_utf8(header.value()) {
                        content_length = s.parse().unwrap_or(0);
                    }
                }
                name if name.eq_ignore_ascii_case(b"accept-encoding") => {
                    accept_encoding = Some(header.value());
                }
                name if name.eq_ignore_ascii_case(b"user-agent") => {
                    user_agent = header.value();
                }
                _ => {}
            }
        }

        // クライアントの Accept-Encoding を解析
        let client_encoding = accept_encoding
            .map(crate::config::ClientAccept::parse)
            .unwrap_or(crate::config::ClientAccept::NONE);

        let method: &[u8] = method.unwrap_or(b"GET");
        let path: &[u8] = path.unwrap_or(b"/");
        let authority: &[u8] = authority.unwrap_or_default();
        self.head_req = method == b"HEAD";

        // F-101: バッファ経路でもヘッダサイズ上限を enforce（classify を経由しないケース。B-482: フィールドの数も）
        let (header_block, header_count) = h3_request_header_section(headers);
        if let Some(status) =
            crate::l7::request_header_limit_status(header_block, header_count, path.len())
        {
            self.send_error_response(status, crate::l7::request_header_limit_message(status))
                .await?;
            return Ok(());
        }

        // 処理開始時刻（アクセスログ・メトリクスが無効なら時刻を読まない）
        let start_time = crate::logging::request_start_instant();

        debug!(
            "[HTTP/3] Request: {} {} (stream {})",
            String::from_utf8_lossy(method),
            String::from_utf8_lossy(path),
            self.stream_id
        );

        // F-97: :authority と Host が矛盾するリクエストを 400 で拒否
        let host_hdr = headers.iter().find_map(|h| {
            if h.name().eq_ignore_ascii_case(b"host") {
                Some(h.value())
            } else {
                None
            }
        });
        if crate::http_utils::authority_host_mismatch(authority, host_hdr) {
            self.send_error_response(400, b"Bad Request: :authority/Host mismatch")
                .await?;
            let user_agent_slice: &[u8] = if user_agent.is_empty() {
                &[]
            } else {
                user_agent
            };
            log_access(
                method,
                authority,
                path,
                user_agent_slice,
                content_length as u64,
                400,
                0,
                start_time,
                self.client_ip.as_str(),
                "",
            );
            return Ok(());
        }

        // gRPC リクエスト検出フラグ
        #[cfg(feature = "grpc")]
        let is_grpc = Http3Handler::is_grpc_request(headers);
        #[cfg(not(feature = "grpc"))]
        let _is_grpc = false;

        #[cfg(feature = "grpc")]
        if is_grpc {
            debug!(
                "[HTTP/3] gRPC request detected: {}",
                String::from_utf8_lossy(path)
            );
        }

        // 設定は要求の入口で 1 回だけ読み、メトリクス・管理 API・経路の解決をここで決めて手放す（Guard を `.await`
        // をまたいで持たない。arc_swap のスレッドの速いスロットは 8 個で、埋まると以後の読み取りが全部、全ワーカー
        // 共有の参照カウントへの書き込みになる。以前はこの Guard を要求の終わり〈上流への中継の間も〉まで持っていた。B-501）
        // `classify` が渡したルートは取り出すだけ（検査の印・キャッシュの結果は `self.routed` に残し、このルートにだけ使う。
        // B-553）
        let routed = match self.routed.as_mut() {
            // `classify` が引いたルート（F-324）
            Some(r) => H3Routed::Route {
                route: r.target.take(),
                #[cfg(feature = "wasm")]
                wasm_engine: r.wasm_engine.take(),
            },
            None => {
                let config = CURRENT_CONFIG.load();
                h3_route_request(
                    &config,
                    method,
                    path,
                    authority,
                    headers,
                    &self.client_ip,
                    &self.peer_addr,
                )
            }
        };
        #[cfg(feature = "wasm")]
        let wasm_engine;
        let backend_result = match routed {
            // メトリクスエンドポイント（設定可能なパス）
            H3Routed::Metrics { allowed } => {
                // IPアドレス制限チェック
                if !allowed {
                    self.send_error_response(403, b"Forbidden").await?;
                    let user_agent_slice: &[u8] = if user_agent.is_empty() {
                        &[]
                    } else {
                        user_agent
                    };
                    log_access(
                        method,
                        authority,
                        path,
                        user_agent_slice,
                        request_body.len() as u64,
                        403,
                        9,
                        start_time,
                        self.client_ip.as_str(),
                        "",
                    );
                    return Ok(());
                }

                let body = encode_prometheus_metrics();
                self.send_response(
                    200,
                    &[
                        (b":status", b"200"),
                        (b"content-type", b"text/plain; version=0.0.4; charset=utf-8"),
                    ],
                    Some(Bytes::copy_from_slice(&body)),
                )
                .await?;

                let user_agent_slice: &[u8] = if user_agent.is_empty() {
                    &[]
                } else {
                    user_agent
                };
                log_access(
                    method,
                    authority,
                    path,
                    user_agent_slice,
                    request_body.len() as u64,
                    200,
                    body.len() as u64,
                    start_time,
                    self.client_ip.as_str(),
                    "",
                );
                return Ok(());
            }
            // B-483: 管理 API（`/__admin/*`）とキャッシュの PURGE。HTTP/1.1・HTTP/2 と同じく経路の解決の前に受ける
            // （以前は普通のルートへ流れ、`Authorization` ごと上流へ送られ得た）
            #[cfg(feature = "admin")]
            H3Routed::Admin { status, json, body } => {
                let body_len = body.len() as u64;
                let hdrs: &[(&[u8], &[u8])] = if json {
                    &[(b"content-type", b"application/json")]
                } else {
                    &[]
                };
                self.send_response(status, hdrs, Some(Bytes::from(body)))
                    .await?;
                log_access(
                    method,
                    authority,
                    path,
                    user_agent,
                    request_body.len() as u64,
                    status,
                    body_len,
                    start_time,
                    self.client_ip.as_str(),
                    "",
                );
                return Ok(());
            }
            H3Routed::Route {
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

        // F-169: File/MemoryFile バックエンドの圧縮ネゴシエーションに使う
        // （従来は破棄していたため、HTTP/3 の静的配信では圧縮が一切効いていなかった）。
        // F-321: ルートの値はワーカーの表から借りる（要求ごとに共有の `Arc` を複製しない）
        let route = match backend_result {
            Some(b) => b,
            None => {
                debug!(
                    "[HTTP/3] No backend found for authority='{}', path='{}'",
                    String::from_utf8_lossy(authority),
                    String::from_utf8_lossy(path)
                );

                // gRPC リクエストの場合は gRPC エラーレスポンスを返す
                #[cfg(feature = "grpc")]
                if is_grpc {
                    // UNIMPLEMENTED (12) - サービス/メソッドが見つからない
                    self.send_grpc_response(&[], None, 12, Some("Service not found"))
                        .await?;
                    let user_agent_slice: &[u8] = if user_agent.is_empty() {
                        &[]
                    } else {
                        user_agent
                    };
                    log_access(
                        method,
                        authority,
                        path,
                        user_agent_slice,
                        request_body.len() as u64,
                        200,
                        0,
                        start_time,
                        self.client_ip.as_str(),
                        "",
                    );
                    return Ok(());
                }

                // 未登録のサービスへの gRPC は Trailers-Only の UNIMPLEMENTED（F-209）
                #[cfg(feature = "grpc-handler")]
                if let Some(h) = crate::api::grpc::unknown_route_response(
                    headers.iter().map(|h| (h.name(), h.value())),
                    path,
                ) {
                    let pairs: Vec<(&[u8], &[u8])> =
                        h.iter().map(|(n, v)| (n.as_ref(), v.as_ref())).collect();
                    self.send_response(200, &pairs, None).await?;
                    log_access(
                        method,
                        authority,
                        path,
                        user_agent,
                        request_body.len() as u64,
                        200,
                        0,
                        start_time,
                        self.client_ip.as_str(),
                        "",
                    );
                    return Ok(());
                }
                self.send_error_response(404, b"Not Found").await?;
                let user_agent_slice: &[u8] = if user_agent.is_empty() {
                    &[]
                } else {
                    user_agent
                };
                log_access(
                    method,
                    authority,
                    path,
                    user_agent_slice,
                    request_body.len() as u64,
                    404,
                    9,
                    start_time,
                    self.client_ip.as_str(),
                    "",
                );
                return Ok(());
            }
        };

        let (prefix, backend, route_compression) =
            (&route.prefix, &route.backend, &route.compression);
        // セキュリティチェック。本文は受信済みなので実際の長さでも上限を見る（HTTP/3 は content-length を
        // 省略できる。省略した要求が本文の上限を素通りしていた。B-132 の行列の試験で発見）
        let security = backend.security();
        // `classify` がこのルートで検査を済ませた要求は、受け取った本文の長さだけ見る（レート制限の枠を 2 回使わない。
        // F-257・B-552。HTTP/3 は content-length を省略できる。B-132）。ルートを自分で引いた要求は必ず検査する（B-553）
        let check_result = if self.routed.as_ref().is_some_and(|r| r.checked) {
            if request_body.len() > security.max_request_body_size {
                SecurityCheckResult::RequestTooLarge
            } else {
                SecurityCheckResult::Allowed
            }
        } else {
            check_security(
                security,
                self.client_ip.as_str(),
                method,
                header_block,
                content_length.max(request_body.len()),
                false,
            )
        };

        if check_result != SecurityCheckResult::Allowed {
            let status = check_result.status_code();
            let msg = check_result.message();
            self.send_error_response(status, msg).await?;
            let user_agent_slice: &[u8] = if user_agent.is_empty() {
                &[]
            } else {
                user_agent
            };
            log_access(
                method,
                authority,
                path,
                user_agent_slice,
                request_body.len() as u64,
                status,
                msg.len() as u64,
                start_time,
                self.client_ip.as_str(),
                "",
            );
            return Ok(());
        }
        // `[route.traffic.cors]` の実際の応答のヘッダ（F-273。以降の応答の head に `send_msg` が足す）
        self.cors = security.cors_actual.clone();
        self.removes_server = !security.remove_response_headers.is_empty()
            && security.removes_response_header(b"server");

        // WASM モジュール適用（B-38: リクエストヘッダ変更 + レスポンスヘッダ変更）
        // F-132: `wasm_modules_to_apply` は呼び出し元（`handle_request`）が保持する out
        // パラメータ。ここで `Some` にセットしておけば、この後どの `?` で早期 return しても
        // 呼び出し元側で必ず一度だけ `on_log` が呼ばれる。
        #[cfg(feature = "wasm")]
        let mut wasm_request_headers: Option<Vec<(Vec<u8>, Vec<u8>)>> = None;
        // F-132: WASM on_request_body で書き換えられた本文（適用時のみ Some）。
        #[cfg(feature = "wasm")]
        let mut wasm_request_body_override: Option<Bytes> = None;
        #[cfg(feature = "wasm")]
        if let (Some(backend_modules), Some(engine)) = (backend.modules_arc(), wasm_engine) {
            {
                // F-43: モジュールリストは Arc 共有（リクエストごとの deep copy 排除）。エンジンは入口で決めた
                // ワーカーの写し（設定を読み直さない。B-501）
                let modules_to_apply = crate::wasm_plugin_config::WasmModules::for_request(
                    backend_modules.clone(),
                    engine,
                );

                if let Some(wasm_engine) = modules_to_apply.engine() {
                    // B-408: ゲストに見せる `:authority`・`:scheme`・プロトコル
                    // F-331: 要求の文字列はスレッドで直前に作ったものと同じなら作り直さない
                    use crate::wasm::{request_str, RequestStr};
                    let ip_arc =
                        request_str(RequestStr::ClientIp, self.client_ip.as_str().as_bytes(), "");
                    // B-562・B-563: どのモジュールも接続・大きさの属性を読めないルート（既定の `allowed_properties`）は前と
                    // 同じ値だけを置く（群の検査 1 回のほかは前と同じ）。読めるルートはインライン化しない関数で組み立てる
                    let attrs = modules_to_apply.attrs();
                    {
                        use crate::wasm::attr_group::{DESTINATION, SIZES, SOURCE};
                        if attrs & (SOURCE | DESTINATION | SIZES) == 0 {
                            modules_to_apply.set_request_info(crate::wasm::RequestInfo {
                                authority: request_str(RequestStr::Authority, authority, ""),
                                scheme: "https",
                                protocol: "HTTP/3",
                                // `request.time`（F-338。アクセスログと同じ要求の開始時刻。Wasm のルートは本文を受け終えて
                                // からタスクを始めるので、本文を複数の周回で受けた要求は最初のバイトより後になる）
                                start: start_time,
                                conn: None,
                                attrs,
                            });
                        } else {
                            h3_set_wasm_request_info(
                                &modules_to_apply,
                                authority,
                                start_time,
                                &self.notify,
                                self.peer_addr,
                                header_block,
                                content_length,
                                request_body.len(),
                                attrs,
                            );
                        }
                    }
                    *wasm_modules_to_apply = Some(modules_to_apply.clone());

                    let headers_vec: Vec<(Vec<u8>, Vec<u8>)> = headers
                        .iter()
                        .filter(|h| !h.name().starts_with(b":"))
                        .map(|h| (h.name().to_vec(), h.value().to_vec()))
                        .collect();

                    let path_arc = request_str(RequestStr::Path, path, "/");
                    let method_arc = request_str(RequestStr::Method, method, "GET");
                    // F-329: 本文は全量がある（バッファの経路）。本文を受けるモジュールがあり、要求のトレーラが無ければ
                    // （トレーラの段は本文の段の後）、ヘッダと本文の段を一度に呼ぶ（1 モジュールのルートは 1 回の
                    // ファイバーの出入り）。呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
                    let wasm_result = if !request_body.is_empty()
                        && self.req_trailers.is_empty()
                        && wasm_engine.wants_request_body(&modules_to_apply)
                    {
                        Box::pin(wasm_engine.on_request_with_body(
                            &modules_to_apply,
                            &path_arc,
                            &method_arc,
                            headers_vec,
                            &ip_arc,
                            request_body.clone(),
                            modules_to_apply.sessions(),
                        ))
                        .await
                    } else {
                        Box::pin(wasm_engine.on_request_headers_with_modules(
                            &modules_to_apply,
                            &path_arc,
                            &method_arc,
                            headers_vec,
                            &ip_arc,
                            request_body.is_empty(),
                            modules_to_apply.sessions(),
                        ))
                        .await
                    };

                    match wasm_result {
                        crate::wasm::FilterResult::LocalResponse(resp) => {
                            // F-330: 本文は写さずに渡す
                            let body_len = resp.body.len();
                            self.send_response(
                                resp.status_code,
                                &resp
                                    .headers
                                    .iter()
                                    .map(|(k, v)| (k.as_slice(), v.as_slice()))
                                    .collect::<Vec<_>>(),
                                Some(Bytes::from(resp.body)),
                            )
                            .await?;
                            let user_agent_slice: &[u8] = if user_agent.is_empty() {
                                &[]
                            } else {
                                user_agent
                            };
                            log_access(
                                method,
                                authority,
                                path,
                                user_agent_slice,
                                request_body.len() as u64,
                                resp.status_code,
                                body_len as u64,
                                start_time,
                                self.client_ip.as_str(),
                                "",
                            );
                            // F-132: on_log は呼び出し元の `handle_request` ラッパが
                            // `?`/早期 return を問わず最後に一度だけ呼ぶ
                            // （`*wasm_modules_to_apply` は既にセット済み）。
                            return Ok(());
                        }
                        crate::wasm::FilterResult::Continue {
                            headers: modified,
                            body: body_done,
                        } => {
                            // B-38: 変更後ヘッダを上流リクエストへ反映
                            let modified = wasm_request_headers.insert(modified);

                            // F-132: リクエストボディフィルタ（HTTP/3 は WASM 適用時に
                            // 必ず Decision::Buffer に落ちるためボディ全体がメモリ上にある。
                            // end_of_stream=true の 1 回呼びで実装できる）。
                            if let Some(b) = body_done {
                                // F-329: 本文の段はヘッダの段と一緒に呼んだ
                                wasm_request_body_override = Some(b);
                            } else if !request_body.is_empty() {
                                // F-271: 本文の段からも要求のパス・ヘッダが見える
                                let meta = crate::wasm::RequestMeta {
                                    method: &method_arc,
                                    path: &path_arc,
                                    headers: modified,
                                    client_ip: &ip_arc,
                                };
                                match crate::wasm::http_executor::apply_wasm_request_body(
                                    wasm_engine,
                                    &modules_to_apply,
                                    request_body.clone(),
                                    true,
                                    Some(&meta),
                                )
                                .await
                                {
                                    crate::wasm::http_executor::WasmBodyOutcome::Continue(b) => {
                                        wasm_request_body_override = Some(b);
                                    }
                                    crate::wasm::http_executor::WasmBodyOutcome::LocalResponse(
                                        resp,
                                    ) => {
                                        // F-330: 本文は写さずに渡す
                                        let body_len = resp.body.len();
                                        self.send_response(
                                            resp.status_code,
                                            &resp
                                                .headers
                                                .iter()
                                                .map(|(k, v)| (k.as_slice(), v.as_slice()))
                                                .collect::<Vec<_>>(),
                                            Some(Bytes::from(resp.body)),
                                        )
                                        .await?;
                                        let user_agent_slice: &[u8] = if user_agent.is_empty() {
                                            &[]
                                        } else {
                                            user_agent
                                        };
                                        log_access(
                                            method,
                                            authority,
                                            path,
                                            user_agent_slice,
                                            request_body.len() as u64,
                                            resp.status_code,
                                            body_len as u64,
                                            start_time,
                                            self.client_ip.as_str(),
                                            "",
                                        );
                                        // F-132: on_log は呼び出し元の `handle_request`
                                        // ラッパが最後に一度だけ呼ぶ。
                                        return Ok(());
                                    }
                                }
                            }

                            // F-313: 要求のトレーラの段（本文の段の後。HTTP/2 と同じく見るだけで上流へは送らない。
                            // ローカル応答で要求を断れる）。トレーラの無い要求は分岐だけ
                            if !self.req_trailers.is_empty() {
                                let trailers_vec: Vec<(Vec<u8>, Vec<u8>)> = self
                                    .req_trailers
                                    .iter()
                                    .map(|h| (h.name().to_vec(), h.value().to_vec()))
                                    .collect();
                                if let crate::wasm::FilterResult::LocalResponse(resp) =
                                    Box::pin(wasm_engine.on_request_trailers_with_modules(
                                        &modules_to_apply,
                                        trailers_vec,
                                        modules_to_apply.sessions(),
                                    ))
                                    .await
                                {
                                    // F-330: 本文は写さずに渡す
                                    let body_len = resp.body.len();
                                    self.send_response(
                                        resp.status_code,
                                        &resp
                                            .headers
                                            .iter()
                                            .map(|(k, v)| (k.as_slice(), v.as_slice()))
                                            .collect::<Vec<_>>(),
                                        Some(Bytes::from(resp.body)),
                                    )
                                    .await?;
                                    let user_agent_slice: &[u8] = if user_agent.is_empty() {
                                        &[]
                                    } else {
                                        user_agent
                                    };
                                    log_access(
                                        method,
                                        authority,
                                        path,
                                        user_agent_slice,
                                        request_body.len() as u64,
                                        resp.status_code,
                                        body_len as u64,
                                        start_time,
                                        self.client_ip.as_str(),
                                        "",
                                    );
                                    // on_log は呼び出し元の `handle_request` ラッパが最後に一度だけ呼ぶ（F-132）
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
        }

        // バックエンド処理
        let (status, resp_size) = match backend {
            Backend::Proxy(upstream_group, security, path_compression, buffering, cache, _) => {
                debug!("[HTTP/3] Starting proxy request to upstream group");
                // `buffering = "full"` の経路（gRPC は使わない。F-97）を数える（HTTP/1.1 と同じ。B-273）
                #[cfg(feature = "grpc")]
                let is_grpc = super::Http3Handler::is_grpc_request(headers);
                #[cfg(not(feature = "grpc"))]
                let is_grpc = false;
                let buffering_full =
                    buffering.mode == crate::buffering::BufferingMode::Full && !is_grpc;

                // HTTP/3専用圧縮設定を解決
                // 優先順位: パス設定 > HTTP/3設定 > デフォルト（設定の Guard は上流への中継の間持たない。B-501）
                let effective_compression = resolve_http3_compression_config(
                    path_compression,
                    &CURRENT_CONFIG.load().http3_config,
                );

                // F-132: WASM on_request_body で書き換えられた本文があればそれを使う。
                #[cfg(feature = "wasm")]
                let effective_request_body: &Bytes =
                    wasm_request_body_override.as_ref().unwrap_or(request_body);
                #[cfg(not(feature = "wasm"))]
                let effective_request_body: &Bytes = request_body;

                let result = self
                    .handle_proxy(
                        upstream_group,
                        buffering_full,
                        security,
                        cache,
                        &effective_compression,
                        client_encoding,
                        method,
                        authority,
                        path,
                        prefix,
                        headers,
                        effective_request_body,
                        #[cfg(feature = "wasm")]
                        wasm_modules_to_apply.as_ref(),
                        #[cfg(feature = "wasm")]
                        wasm_request_headers.as_deref(),
                    )
                    .await
                    .unwrap_or((502, 11));
                debug!(
                    "[HTTP/3] Proxy request completed: status={}, size={}",
                    result.0, result.1
                );
                result
            }
            Backend::MemoryFile(data, mime_type, security, _) => {
                // パス完全一致チェック
                let path_str = std::str::from_utf8(path).unwrap_or("/");
                let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

                let remainder = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
                    &path_str[prefix_str.len()..]
                } else {
                    ""
                };

                let clean_remainder = remainder.trim_matches('/');
                if !clean_remainder.is_empty() {
                    self.send_error_response(404, b"Not Found").await?;
                    (404, 9)
                } else {
                    let file_compression = resolve_http3_compression_config(
                        route_compression,
                        // 設定の Guard はこの文の中だけ（B-501）
                        &CURRENT_CONFIG.load().http3_config,
                    );
                    let sreq = static_request_h3(method, headers);
                    self.send_static_response(
                        &sreq,
                        data.body.clone(),
                        mime_type,
                        &data.validators,
                        security,
                        &file_compression,
                        None,
                        Some(data),
                        false,
                        #[cfg(feature = "wasm")]
                        wasm_modules_to_apply.as_ref(),
                    )
                    .await?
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
                // F-169: HTTP/3 専用圧縮設定を解決（Proxy 経路の `handle_proxy` と同じ
                // 優先順位: パス設定 > HTTP/3 設定 > デフォルト）。従来 SendFile は
                // `route_compression` を破棄しており圧縮が一切効いていなかった。
                let file_compression = resolve_http3_compression_config(
                    route_compression,
                    // 設定の Guard はこの文の中だけ（B-501）
                    &CURRENT_CONFIG.load().http3_config,
                );
                self.handle_sendfile(SendFileRequest {
                    root,
                    is_dir: *is_dir,
                    index_file: index_file.as_deref(),
                    req_path: path,
                    prefix,
                    security,
                    compression: &file_compression,
                    sreq: static_request_h3(method, headers),
                    open_file_cache_config: open_file_cache_config.as_deref(),
                    static_file_cache_config: static_file_cache_config.as_deref(),
                    precompressed: *precompressed,
                    #[cfg(feature = "wasm")]
                    wasm_modules: wasm_modules_to_apply.as_ref(),
                })
                .await
                .unwrap_or((404, 9))
            }
            Backend::Respond(r) => {
                // 固定応答（F-219）。ヘッダはスタック上の配列へ参照を並べる（`server` は送出時に付く。B-271）
                let mut hs: [(&[u8], &[u8]); 12] = [(&[], &[]); 12];
                let n = r.headers.len().min(hs.len());
                for (slot, (k, v)) in hs.iter_mut().zip(r.headers.iter().take(n)) {
                    *slot = (k.as_ref(), v.as_ref());
                }
                match self
                    .send_response(r.status, &hs[..n], Some(r.body.clone()))
                    .await
                {
                    Ok(()) => (r.status, r.body.len()),
                    Err(_) => (500, 0),
                }
            }
            Backend::Redirect(redirect_url, status_code, preserve_path, _, _) => self
                .handle_redirect(redirect_url, *status_code, *preserve_path, path, prefix)
                .await
                .unwrap_or((500, 0)),
            #[cfg(feature = "handler")]
            Backend::Handler(entry, _, _, comp) => {
                // ネイティブハンドラ（API ライブラリ、F-188）
                let (hdrs, body) = handler_request_parts(
                    headers,
                    #[cfg(feature = "wasm")]
                    wasm_request_headers.as_deref(),
                    #[cfg(not(feature = "wasm"))]
                    None,
                    #[cfg(feature = "wasm")]
                    wasm_request_body_override.as_ref(),
                    #[cfg(not(feature = "wasm"))]
                    None,
                    request_body,
                    authority,
                );
                let req = crate::api::dispatch::build_request(
                    Bytes::copy_from_slice(method),
                    Bytes::copy_from_slice(path),
                    hdrs,
                    body,
                    self.client_ip.as_str(),
                    crate::api::request::HttpVersion::Http3,
                );
                let mut resp = crate::api::dispatch::call(entry, req, comp.as_deref()).await;
                crate::api::dispatch::h2_h3_headers(&mut resp);
                let status = resp.status_code();
                if let Some(stream) = resp.take_stream() {
                    // ストリーミング応答（F-197）: head → 断片 → トレーラ（または fin）
                    let resp_headers: Vec<(&[u8], &[u8])> = resp
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_ref(), v.as_ref()))
                        .collect();
                    let sent = self.send_api_stream(status, &resp_headers, stream).await?;
                    (status, sent)
                } else {
                    let resp_headers: Vec<(&[u8], &[u8])> = resp
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_ref(), v.as_ref()))
                        .collect();
                    let body = resp.body().clone();
                    let len = body.len();
                    self.send_response(status, &resp_headers, Some(body))
                        .await?;
                    (status, len)
                }
            }
        };

        let user_agent_slice: &[u8] = if user_agent.is_empty() {
            &[]
        } else {
            user_agent
        };
        log_access(
            method,
            authority,
            path,
            user_agent_slice,
            request_body.len() as u64,
            status,
            resp_size as u64,
            start_time,
            self.client_ip.as_str(),
            "",
        );
        // F-132: on_log は呼び出し元の `handle_request` ラッパが最後に一度だけ呼ぶ。
        Ok(())
    }

    /// プロキシ処理（HTTP/1.1 または H2C バックエンドへの変換）
    ///
    /// - 通常: HTTP/1.1 で上流へ転送
    /// - `use_h2c`: H2C (Prior Knowledge) で上流へ転送（B-39: gRPC over HTTP/3）
    /// - WASM: リクエスト/レスポンスヘッダ変更を適用（B-38）
    async fn handle_proxy(
        &mut self,
        upstream_group: &Arc<UpstreamGroup>,
        buffering_full: bool,
        // 上流接続プール（B-74 の H2C_POOL・B-104 の HTTP/1.1 プール）の max_idle/idle_timeout。
        security: &SecurityConfig,
        cache: &Arc<crate::cache::CacheConfig>,
        compression: &CompressionConfig,
        client_encoding: crate::config::ClientAccept,
        method: &[u8],
        // `handle_request` が読んだ `:authority`（無ければ空）
        authority: &[u8],
        req_path: &[u8],
        prefix: &[u8],
        headers: &[h3::Header],
        request_body: &Bytes,
        #[cfg(feature = "wasm")] wasm_modules: Option<&crate::wasm_plugin_config::WasmModules>,
        #[cfg(feature = "wasm")] wasm_request_headers: Option<&[(Vec<u8>, Vec<u8>)]>,
    ) -> io::Result<(u16, usize)> {
        use crate::proxy::cache_lookup::{self, CacheLookup};
        // キャッシュ（HTTP/1.1・HTTP/2 と共有。F-257）。`classify` が引いていればその結果を使う（数え直さない）。
        // 当たりは上流を選ぶ前に返す。引き当ての結果は名前を付けずに `match` する（名前を付けた局所変数は
        // `match` で中身を移した後も、関数の終わりで落とすためにフューチャの状態に 80 バイトの置き場が残る）
        // `classify` の結果は `classify` が検査して渡したルートのものだけ（`ClassifiedRoute::checked`。B-553）
        let mut cache_ctx = match self
            .routed
            .as_mut()
            .and_then(|r| r.cache.take())
            .unwrap_or_else(|| {
                cache_lookup::lookup(
                    cache,
                    method,
                    authority,
                    req_path,
                    super::h3_header_pairs(headers),
                )
            }) {
            CacheLookup::Bypass => None,
            CacheLookup::Miss(c) => Some(c),
            CacheLookup::Hit(hit) => {
                if hit.stale {
                    crate::server::spawn_background_revalidation(
                        &hit.key,
                        cache,
                        upstream_group,
                        security,
                        method,
                        req_path,
                        prefix,
                        super::h3_header_pairs(headers),
                        self.client_ip.as_str(),
                    );
                }
                match self.serve_hit(hit, security).await? {
                    Ok(r) => return Ok(r),
                    // ディスクから読めなかった: エントリを消して上流から取り直す
                    Err(hit) => Some(cache_lookup::refill(
                        cache,
                        hit,
                        authority,
                        super::h3_header_pairs(headers),
                    )),
                }
            }
        };

        // サーバー選択（F-97: Consistent Hash header/cookie キー対応）
        let server = match upstream_group.select_with_header_fn(self.client_ip.as_str(), |name| {
            headers
                .iter()
                .find(|h| h.name().eq_ignore_ascii_case(name))
                .map(|h| h.value())
        }) {
            Some(s) => s,
            None => {
                // stale-if-error: 上流が 1 台も無いときも保存した応答を返す（B-492）
                if let Some(r) = self.send_stale(cache_ctx.as_deref(), security).await? {
                    return Ok(r);
                }
                self.send_error_response(502, b"Bad Gateway").await?;
                return Ok((502, 11));
            }
        };

        // 上流の待ちの見張り（クライアントが去ったら往復をその場で打ち切る。B-901）
        let Some(watch) = self.resp_tx.as_ref().map(|tx| tx.side()) else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        server.acquire();
        // HalfOpen のサーキットブレーカーのプローブを使う（往復の後で必ず結果を記録する。クライアントが去って往復を打ち切った
        // ときは `record_unfinished` で返す。B-651・B-901）
        server.admit();
        if buffering_full {
            crate::metrics::record_buffering_used(&server.target.host);
        }
        // gRPC のストリームの時間（メトリクス）の開始
        #[cfg(feature = "grpc")]
        let grpc_started = crate::runtime::time::coarse_now();
        let target = &server.target;

        // リクエストパス構築
        let path_str = std::str::from_utf8(req_path).unwrap_or("/");
        let timeout_secs = crate::http3_stream::UPSTREAM_STALL_SECS;

        // 上流へ送るヘッダソース（WASM 変更後 or 生 H3 ヘッダ）
        #[cfg(feature = "wasm")]
        let header_pairs: Vec<(Vec<u8>, Vec<u8>)> = if let Some(ov) = wasm_request_headers {
            ov.iter()
                .filter(|(n, _)| {
                    !n.starts_with(b":")
                        && !n.eq_ignore_ascii_case(b"connection")
                        && !n.eq_ignore_ascii_case(b"keep-alive")
                        && !n.eq_ignore_ascii_case(b"transfer-encoding")
                })
                .cloned()
                .collect()
        } else {
            headers
                .iter()
                .filter(|h| {
                    !h.name().starts_with(b":")
                        && !h.name().eq_ignore_ascii_case(b"connection")
                        && !h.name().eq_ignore_ascii_case(b"keep-alive")
                        && !h.name().eq_ignore_ascii_case(b"transfer-encoding")
                })
                .map(|h| (h.name().to_vec(), h.value().to_vec()))
                .collect()
        };
        #[cfg(not(feature = "wasm"))]
        let header_pairs: Vec<(Vec<u8>, Vec<u8>)> = headers
            .iter()
            .filter(|h| {
                !h.name().starts_with(b":")
                    && !h.name().eq_ignore_ascii_case(b"connection")
                    && !h.name().eq_ignore_ascii_case(b"keep-alive")
                    && !h.name().eq_ignore_ascii_case(b"transfer-encoding")
            })
            .map(|h| (h.name().to_vec(), h.value().to_vec()))
            .collect();

        // F-236（F4）: [route.security] の要求ヘッダの方針（削除・追加）を、上流の種類（HTTP/1.1・h2c・
        // HTTPS の HTTP/2）に関わらず当てる（以前は HTTP/1.1 で受けた要求にだけ当てていた）
        let mut header_pairs = header_pairs;
        // B-232: 転送ヘッダの方針（信頼しない送信元の値を捨て、クライアントの IP を入れる）も当てる
        let added = crate::proxy::expanded_added_headers(
            security,
            self.client_ip.as_str(),
            authority,
            path_str,
            crate::pool::ViaProto::Http3,
        );
        header_pairs.retain(|(n, _)| crate::proxy::forward_allowed(security, n) && added.keeps(n));
        header_pairs.extend(added.iter().map(|(n, v)| (n.to_vec(), v.to_vec())));

        // gRPC はサービス/メソッドのフルパスを保持（B-39）
        #[cfg(feature = "grpc")]
        let is_grpc_req = header_pairs_indicate_grpc(&header_pairs);
        #[cfg(not(feature = "grpc"))]
        let is_grpc_req = false;

        let final_path_owned =
            compute_upstream_request_path(path_str, prefix, &target.path_prefix, is_grpc_req);
        let final_path = final_path_owned.as_str();

        // B-39: H2C 上流（gRPC 等）
        let use_h2c = target.use_h2c || upstream_group.use_h2c();
        let proxy_result = if use_h2c {
            #[cfg(feature = "http2")]
            {
                watch
                    .until_client_gone(proxy_to_h2c_backend_async(
                        target,
                        method,
                        final_path.as_bytes(),
                        &header_pairs,
                        request_body,
                        timeout_secs,
                        security,
                    ))
                    .await
                    .and_then(|r| r)
            }
            #[cfg(not(feature = "http2"))]
            {
                warn!("[HTTP/3] use_h2c requested but http2 feature disabled");
                Err(io::Error::other("H2C requires http2 feature"))
            }
        } else {
            // F-175: HTTPS 上流は ALPN で HTTP/2 を試す。上流が HTTP/1.1 を選んだら、
            // ネゴシエーションに使った接続をワーカーのプールへ入れて下の HTTP/1.1 経路で使う。
            #[cfg(feature = "http2")]
            let h2_result: Option<io::Result<BackendProxyResult>> = if target.h2_over_tls() {
                let key = crate::http_utils::PoolKeyStr::tls_addr(
                    target.conn_addr().as_str(),
                    target.sni(),
                    upstream_group.tls_profile(),
                );
                let body = (!request_body.is_empty()).then(|| request_body.clone());
                const LIMIT: usize = crate::pool::MAX_COLLECTED_RESPONSE_BODY;
                let sent = crate::http2::upstream_mux::request_https_buffered::<LIMIT, _, _>(
                    target,
                    key.as_str(),
                    upstream_group.tls_profile(),
                    Duration::from_secs(security.backend_connect_timeout_secs),
                    Duration::from_secs(security.idle_connection_timeout_secs),
                    Duration::from_secs(timeout_secs),
                    method,
                    final_path.as_bytes(),
                    target.host.as_bytes(),
                    header_pairs
                        .iter()
                        .map(|(k, v)| (k.as_slice(), v.as_slice())),
                    body,
                    crate::http_utils::is_idempotent_method(method),
                    // この経路は本文の全体を返すので、途中では返させない
                    |_| false,
                );
                match watch.until_client_gone(sent).await {
                    Err(e) => Some(Err(e)),
                    Ok(Ok(crate::http2::upstream_mux::HttpsBuffered::H2(r))) => {
                        Some(Ok(BackendProxyResult {
                            status_code: r.status,
                            body: Vec::from(r.body),
                            headers: r
                                .headers
                                .into_iter()
                                .map(|(k, v)| (Vec::from(k), Vec::from(v)))
                                .collect(),
                            trailers: r
                                .trailers
                                .into_iter()
                                .map(|(k, v)| (Vec::from(k), Vec::from(v)))
                                .collect(),
                        }))
                    }
                    Ok(Ok(crate::http2::upstream_mux::HttpsBuffered::Http1(conn))) => {
                        if let Some(conn) = conn {
                            crate::http3_stream::h3_pool_put_client_tls(
                                key.as_str(),
                                *conn,
                                security.max_idle_connections_per_host,
                                security.idle_connection_timeout_secs,
                            );
                        }
                        None
                    }
                    Ok(Err(unfinished)) => Some(Err(if unfinished.status() == 504 {
                        io::Error::new(io::ErrorKind::TimedOut, "upstream h2 timeout")
                    } else {
                        io::Error::other("upstream h2 request failed")
                    })),
                }
            } else {
                None
            };
            #[cfg(not(feature = "http2"))]
            let h2_result: Option<io::Result<BackendProxyResult>> = None;
            match h2_result {
                Some(r) => r,
                None => {
                    // HTTP/1.1 リクエスト構築
                    let mut request = Vec::with_capacity(1024 + request_body.len());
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

                    // F-236（F2）: 名前・値の検査、content-length・host の除去（本文から付け直す）
                    crate::proxy::write_h1_forward_headers(
                        &mut request,
                        header_pairs
                            .iter()
                            .map(|(n, v)| (n.as_slice(), v.as_slice())),
                        security,
                        &crate::proxy::AddedHeaders::NONE,
                    );

                    if !request_body.is_empty() {
                        request.extend_from_slice(b"Content-Length: ");
                        let mut len_buf = itoa::Buffer::new();
                        request.extend_from_slice(len_buf.format(request_body.len()).as_bytes());
                        request.extend_from_slice(b"\r\n");
                    }

                    // B-104: `Connection: close` は付けない（上流接続はワーカーのプールで再利用する）。
                    request.extend_from_slice(b"\r\n");
                    request.extend_from_slice(request_body);

                    let cfg = crate::http3_stream::BufferedExchange {
                        target,
                        timeout_secs,
                        tls_profile: upstream_group.tls_profile(),
                        pool_max_idle: security.max_idle_connections_per_host,
                        pool_idle_timeout_secs: security.idle_connection_timeout_secs,
                        // B-417: 大文字小文字を区別する（`head` を HEAD と見ると上流の本文を残してプールへ戻した）
                        no_response_body: method == b"HEAD",
                        idempotent: crate::http_utils::is_idempotent_method(method),
                    };
                    crate::http3_stream::exchange_buffered(&cfg, Bytes::from(request), watch)
                        .await
                        .map(|r| BackendProxyResult {
                            status_code: r.status,
                            body: r.body,
                            headers: r.headers,
                            trailers: Vec::new(),
                        })
                }
            }
        };

        server.release();
        if matches!(&proxy_result, Err(e) if e.kind() == io::ErrorKind::ConnectionAborted)
            && self.client_gone()
        {
            // クライアントが去ったので往復を打ち切った（上流の成否ではない。HalfOpen のプローブは返す。B-651・B-901）。
            // 応答の受け手が無いので、保存した応答・502 は送らない。相手が要求ごとに起こせるので `debug!`（B-642）
            upstream_group.record_unfinished(server);
            debug!("[HTTP/3] the client left; the backend request was cancelled");
            return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
        }
        // F-06・B-272: サーキットブレーカー・外れ値の排除へ結果を記録する（HTTP/1.1・HTTP/2 と同じ）
        upstream_group.record_result(
            server,
            matches!(&proxy_result, Ok(r) if r.status_code < 500),
        );

        match proxy_result {
            Ok(backend_result) => {
                let status_code = backend_result.status_code;
                // `backend_result` は借りずに先に中身を移す（借りると、移した後も後の `await` をまたいでフューチャに
                // 80 バイトの置き場が残る）
                #[cfg(feature = "wasm")]
                let mut body = backend_result.body;
                #[cfg(not(feature = "wasm"))]
                let body = backend_result.body;
                #[cfg(feature = "wasm")]
                let mut trailers = backend_result.trailers;
                #[cfg(not(feature = "wasm"))]
                let trailers = backend_result.trailers;
                let mut resp_header_store = backend_result.headers;
                // stale-if-error: 上流の 502・504 は返さずに保存した応答を返す（B-492）
                if crate::proxy::cache_lookup::is_gateway_error(status_code) {
                    if let Some(r) = self.send_stale(cache_ctx.as_deref(), security).await? {
                        return Ok(r);
                    }
                }
                // キャッシュの外れ: 圧縮の前の上流の応答を取り込む（トレーラのある応答・Wasm で書き換える本文は保存
                // しない。当たりは Wasm を通らない。HTTP/1.1 と同じ。F-257）。見出しの `Transfer-Encoding` は外してあり、
                // 本文は枠を解いてある
                if !trailers.is_empty() {
                    cache_ctx = None;
                }
                #[cfg(feature = "wasm")]
                if wasm_modules.is_some_and(crate::proxy::wasm_wants_response_body) {
                    cache_ctx = None;
                }
                if let Some(ctx) = cache_ctx.as_deref_mut() {
                    ctx.set_header_pairs(
                        resp_header_store
                            .iter()
                            .map(|(n, v)| (n.as_slice(), v.as_slice())),
                        status_code,
                    );
                    ctx.append_body(&body);
                }

                // `remove_response_headers`・`add_response_headers`（B-267。HTTP/1.1・HTTP/2 と同じく Wasm の前）
                if !security.remove_response_headers.is_empty() {
                    resp_header_store.retain(|(n, _)| !security.removes_response_header(n));
                }
                for (k, v) in security.add_response_header_bytes() {
                    resp_header_store.push((k.to_vec(), v.to_vec()));
                }
                // B-38・F-132: Wasm の応答ヘッダの段と、続けて応答本文の段（HTTP/3 は Wasm のルートでは必ず
                // Decision::Buffer に落ちるので、本文の全体がメモリ上にある。`end_of_stream = true` の 1 回呼び）。
                // B-758: 本文の段を呼ぶ応答だけ、ヘッダの段に `end_of_stream = false` を渡す。HEAD・1xx・204・304・gRPC では
                // HTTP/1.1・HTTP/2 と同じく本文の段を呼ばない（以前は HTTP/3 だけ空の本文で呼び、HEAD の content-length を
                // 0 に書き換えていた）
                #[cfg(feature = "wasm")]
                if let Some(modules) = wasm_modules {
                    if !modules.is_empty() {
                        #[cfg(feature = "grpc")]
                        let is_grpc = header_pairs_indicate_grpc(&resp_header_store);
                        #[cfg(not(feature = "grpc"))]
                        let is_grpc = false;
                        let has_body = !is_grpc
                            && !self.head_req
                            && !matches!(status_code, 100..=199 | 204 | 304);
                        // エンジンは要求の並びが持つもの（B-501）
                        let body_engine = modules
                            .engine()
                            .filter(|e| has_body && e.wants_response_body(modules));
                        let filtered = if let Some(wasm_engine) = body_engine {
                            match apply_h3_wasm_response_headers::<true, true>(
                                modules,
                                status_code,
                                resp_header_store,
                            )
                            .await
                            {
                                Ok(h) => match crate::wasm::http_executor::apply_wasm_response_body(
                                    wasm_engine,
                                    modules,
                                    Bytes::from(body),
                                    true,
                                )
                                .await
                                {
                                    crate::wasm::http_executor::WasmBodyOutcome::Continue(b) => {
                                        Ok((h, b.to_vec()))
                                    }
                                    crate::wasm::http_executor::WasmBodyOutcome::LocalResponse(
                                        resp,
                                    ) => Err(resp),
                                },
                                Err(resp) => Err(resp),
                            }
                        } else {
                            apply_h3_wasm_response_headers::<true, false>(
                                modules,
                                status_code,
                                resp_header_store,
                            )
                            .await
                            .map(|h| (h, body))
                        };
                        match filtered {
                            Ok((h, b)) => {
                                resp_header_store = h;
                                body = b;
                                // 書き換えたら content-length を更新する（B-46）
                                if has_body {
                                    crate::wasm::http_executor::set_content_length_header(
                                        &mut resp_header_store,
                                        body.len(),
                                    );
                                }
                            }
                            // どちらの段のローカル応答も、上流の応答の代わりに送る（B-300）
                            Err(resp) => {
                                let resp_headers: Vec<(&[u8], &[u8])> = resp
                                    .headers
                                    .iter()
                                    .map(|(k, v)| (k.as_slice(), v.as_slice()))
                                    .collect();
                                // F-330: 本文は写さずに渡す
                                let body_len = resp.body.len();
                                self.send_response(
                                    resp.status_code,
                                    &resp_headers,
                                    Some(Bytes::from(resp.body)),
                                )
                                .await?;
                                return Ok((resp.status_code, body_len));
                            }
                        }
                    }
                }

                // gRPC は圧縮ネゴシエーション/ボディフィルタ対象外（application/grpc、trailers は F-133）
                #[cfg(feature = "grpc")]
                let is_grpc_ct = resp_header_store
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(b"content-type"))
                    .map(|(_, v)| crate::grpc::headers::is_grpc_content_type(v))
                    .unwrap_or(false);
                #[cfg(not(feature = "grpc"))]
                let is_grpc_ct = false;

                // F-313: 応答のトレーラの段（HTTP/2 の上流の応答のトレーラと同じ。gRPC の `grpc-status`・`grpc-message` を
                // 書き換えられる）。トレーラの無い応答は分岐だけ
                #[cfg(feature = "wasm")]
                if !trailers.is_empty() {
                    if let Some(modules) = wasm_modules.filter(|m| !m.is_empty()) {
                        trailers = apply_h3_wasm_response_trailers(modules, trailers).await;
                    }
                }

                // 圧縮判定
                let mut content_type: Option<&[u8]> = None;
                let mut existing_encoding: Option<&[u8]> = None;
                for (name, value) in &resp_header_store {
                    if name.eq_ignore_ascii_case(b"content-type") {
                        content_type = Some(value.as_slice());
                    } else if name.eq_ignore_ascii_case(b"content-encoding") {
                        // 全部の行を見る（後の `identity` の行で前の符号化を上書きしない。B-758）
                        existing_encoding = crate::config::effective_content_encoding(
                            existing_encoding.into_iter().chain([value.as_slice()]),
                        );
                    }
                }

                let should_compress = if is_grpc_ct {
                    None
                } else {
                    compression.should_compress(
                        client_encoding,
                        content_type,
                        Some(body.len()),
                        existing_encoding,
                        status_code,
                        resp_header_store
                            .iter()
                            .map(|(n, v)| (n.as_slice(), v.as_slice())),
                    )
                };

                // 圧縮器が失敗したら `None` で、圧縮せずに送る（`Vary` は付ける。B-1235）
                let compressed =
                    should_compress.and_then(|enc| compress_body_h3(&body, enc, compression));

                // レスポンスヘッダ + H2C trailers をマージ（B-39）
                let mut owned_headers = merge_response_headers_and_trailers(
                    &resp_header_store,
                    &trailers,
                    compressed.is_some(),
                );
                // B-279: 圧縮した本文には Content-Encoding と Vary を付ける（以前は付けず、クライアントは圧縮された
                // 本文をそのまま受け取った。バッファ経路＝Wasm・`buffering = "full"` の上流の応答）
                if let Some(enc) = should_compress {
                    if compressed.is_some() {
                        crate::config::weaken_etags(&mut owned_headers);
                        owned_headers
                            .push((b"content-encoding".to_vec(), enc.as_header_value().to_vec()));
                    }
                    // B-1240: 上流の `Vary: Origin` などが在るだけでは足りない
                    if !vary_covers_accept_encoding(&owned_headers) {
                        owned_headers.push((b"vary".to_vec(), b"Accept-Encoding".to_vec()));
                    }
                }

                // 圧縮して返す応答は保存しない（ストリーミングの経路と同じ。F-257）
                if should_compress.is_some() {
                    cache_ctx = None;
                }
                let response_body = Bytes::from(compressed.unwrap_or(body));

                let resp_headers: Vec<(&[u8], &[u8])> = owned_headers
                    .iter()
                    .map(|(n, v)| (n.as_slice(), v.as_slice()))
                    .collect();

                // gRPC: trailers 用 API で終端（status は既に headers にマージ済み）
                #[cfg(feature = "grpc")]
                if is_grpc_ct && !trailers.is_empty() {
                    let grpc_status = trailers
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(b"grpc-status"))
                        .and_then(|(_, v)| std::str::from_utf8(v).ok())
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    let grpc_message = trailers
                        .iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(b"grpc-message"))
                        .and_then(|(_, v)| String::from_utf8(v.clone()).ok());
                    // F-09・B-273: gRPC の要求数（HTTP/2 の中継と同じくトレーラーの grpc-status で数える）
                    let mut code_buf = itoa::Buffer::new();
                    crate::metrics::record_grpc_completion(
                        std::str::from_utf8(req_path).unwrap_or(""),
                        code_buf.format(grpc_status),
                        &target.host,
                        grpc_started,
                    );
                    // ヘッダにマージ済み + ボディ送信。status 200 で trailers も送る。
                    self.send_grpc_response(
                        &resp_headers,
                        Some(response_body.clone()),
                        grpc_status,
                        grpc_message.as_deref(),
                    )
                    .await?;
                    return Ok((status_code, response_body.len()));
                }

                self.send_response(status_code, &resp_headers, Some(response_body.clone()))
                    .await?;
                if let Some(ctx) = cache_ctx.as_deref_mut() {
                    ctx.save_to_cache().await;
                }
                Ok((status_code, response_body.len()))
            }
            Err(e) => {
                warn!("[HTTP/3] Async backend proxy error: {}", e);
                // stale-if-error: 上流から応答を得られなかった要求に保存した応答を返す（B-492）
                if let Some(r) = self.send_stale(cache_ctx.as_deref(), security).await? {
                    return Ok(r);
                }
                // 上流の待ちが時間切れなら 504（HTTP/1.1・HTTP/2・HTTP/3 のストリーミングの経路と同じ。以前は常に 502）
                if e.kind() == io::ErrorKind::TimedOut {
                    self.send_error_response(504, b"Gateway Timeout").await?;
                    Ok((504, 15))
                } else {
                    self.send_error_response(502, b"Bad Gateway").await?;
                    Ok((502, 11))
                }
            }
        }
    }

    /// stale-if-error の保存した応答を返す（返したら `Some`。B-492）
    async fn send_stale(
        &mut self,
        cache_ctx: Option<&crate::metrics::CacheSaveContext>,
        security: &SecurityConfig,
    ) -> io::Result<Option<(u16, usize)>> {
        let Some(hit) = crate::proxy::cache_lookup::stale_fallback(cache_ctx) else {
            return Ok(None);
        };
        // 返す処理は箱に入れる（エラーの経路から呼ぶので、箱に入れないと普通の要求のフューチャの状態にもその大きさが載る）
        Ok(Box::pin(self.serve_hit(hit, security)).await?.ok())
    }

    /// キャッシュの当たりを返す。本文をディスクから読めなかったら当たりを返す（呼び出し側がエントリを消して上流から
    /// 取り直す）。
    ///
    /// 当たりは値で受ける別の `async fn` で返す（呼び出し側で `&hit` を借りたまま本文の読み取りと送出の 2 回 `await`
    /// すると、当たりの 80 バイトがフューチャの共通部に上がり、キャッシュの無い要求のフューチャまで大きくなる）
    async fn serve_hit(
        &mut self,
        hit: crate::proxy::cache_lookup::CacheHit,
        security: &SecurityConfig,
    ) -> io::Result<Result<(u16, usize), crate::proxy::cache_lookup::CacheHit>> {
        let Some(body) = crate::proxy::cache_lookup::hit_body(&hit).await else {
            return Ok(Err(hit));
        };
        self.send_cache_hit(&hit, security, body).await.map(Ok)
    }

    /// キャッシュの当たりを返す（F-257）。保存したヘッダにルートの応答ヘッダの方針を当てて `x-cache` を付ける
    /// （自分の `server`・CORS は `send_msg` が当てる。Proxy-Wasm の応答の段は通らない＝HTTP/1.1 と同じ）。本文は写さない
    async fn send_cache_hit(
        &mut self,
        hit: &crate::proxy::cache_lookup::CacheHit,
        security: &SecurityConfig,
        body: Bytes,
    ) -> io::Result<(u16, usize)> {
        use crate::http3_stream::RespMsg;
        let status = crate::proxy::cache_lookup::hit_status(hit);
        let mut headers: crate::http3_stream::RespHeaders = Vec::with_capacity(
            hit.entry.headers.len() + security.add_response_header_bytes().len() + 1,
        );
        // 保存した上流の `server` は、自分の `server` を付けるときにメインループが落とす（中継の応答と同じ）
        crate::proxy::cache_lookup::push_hit_headers(&mut headers, hit, Some(security), false);
        let len = body.len();
        self.send_msg(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await?;
        if !body.is_empty() {
            self.send_msg(RespMsg::Body(body)).await?;
        }
        self.finish();
        Ok((status, len))
    }

    /// ファイル配信
    async fn handle_sendfile(&mut self, req: SendFileRequest<'_>) -> io::Result<(u16, usize)> {
        let SendFileRequest {
            root,
            is_dir,
            index_file,
            req_path,
            prefix,
            security,
            compression,
            sreq,
            open_file_cache_config,
            static_file_cache_config,
            precompressed,
            #[cfg(feature = "wasm")]
            wasm_modules,
        } = req;
        let path_str = std::str::from_utf8(req_path).unwrap_or("/");
        let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

        // プレフィックス除去後のサブパス
        let sub_path = if !prefix_str.is_empty() && path_str.starts_with(prefix_str) {
            &path_str[prefix_str.len()..]
        } else {
            path_str
        };

        let clean_sub = sub_path.trim_start_matches('/');

        // B-419: 空のセグメント（`//`）のあるパスは配信しない（ルートの選択は `//` を潰さない）
        if crate::http_utils::path_has_empty_segment(path_str) {
            self.send_error_response(404, b"Not Found").await?;
            return Ok((404, 9));
        }

        // パストラバーサル防止。B-396: Windows のドライブ等でルートを置き換えるサブパスも断る
        if clean_sub.contains("..") || !crate::http_utils::is_plain_relative_subpath(clean_sub) {
            self.send_error_response(403, b"Forbidden").await?;
            return Ok((403, 9));
        }

        // ルートのハンドル（ワーカーの表から借りる。差し替わっていれば最新。まだ開いていなければ offload で開く。開けなければ
        // 404）。B-621: 開くのはこのハンドルの下だけ（パスを組み立てて開かない・パスでルートを選ばない）
        let root = match root.current() {
            Some(r) => r,
            None => match root.open_closed().await {
                Some(r) => r,
                None => {
                    self.send_error_response(404, b"Not Found").await?;
                    return Ok((404, 9));
                }
            },
        };
        let rel: &str = if is_dir {
            clean_sub
        } else {
            match root.file_name() {
                Some(name) if clean_sub.is_empty() => name,
                _ => {
                    self.send_error_response(404, b"Not Found").await?;
                    return Ok((404, 9));
                }
            }
        };

        // B-65（続き）: まず `open_static_file` を 1 回呼ぶ（両キャッシュヒット時は offload ゼロ。メタデータと
        // 本体を 1 回の offload で得る）。h1/h2 と同一方針。
        let content_cfg = cache::effective_static_content_cache_config(static_file_cache_config);
        // B-584: ルートの監視の世代はファイルを開く前に読み、圧縮結果のキャッシュへ入れる結果に付ける（事前圧縮の兄弟を
        // 使うかの確かめにも使う）
        let read = cache::ReadStamp::of_route(open_file_cache_config, &content_cfg);
        // F-361: キャッシュの鍵のハッシュは要求ごとに 1 回求め、同じ要求のキャッシュで使い回す
        let at = cache::At::new(&root, rel).hashed();
        // B-936: 本体が要らないかもしれない要求（HEAD・条件つき・範囲）では、64 KiB 超のファイルを開くだけにする。B-948: 事前
        // 圧縮の兄弟があるかもしれない要求では、その大きさのファイルの兄弟を同じ仕事の中で探す
        let force_vary = !precompressed.is_empty();
        let need = |rel: &str| sreq.body_need(precompressed, compression, rel);
        let first_result =
            cache::open_static_file(at, open_file_cache_config, &content_cfg, need).await;

        // F-169: `served_at`（実際に配信する名前。ディレクトリで index にフォールバックした場合は index 側）を圧縮結果
        // キャッシュのキーに使う（h2 側 `h2_sendfile` と同じ方針）。
        // B-584: どのファイルか（装置と inode）も持つ（圧縮結果のキャッシュの同一性に入れる）。F-361: エントリ（MIME・
        // 検証子）は要求が持つ参照から借りる
        let idx_rel: String;
        // F-408: 大きいファイルを塊で送る経路の入口（使うのは `Open` の腕だけ）
        macro_rules! static_route {
            () => {
                H3StaticRoute {
                    security,
                    compression,
                    open_file_cache_config,
                    content_cfg: &content_cfg,
                    precompressed,
                    read,
                    #[cfg(feature = "wasm")]
                    wasm_modules,
                }
            };
        }
        // 最後の値は、事前圧縮の兄弟を（これから）探すか
        let (data, info, served_at, look) = match first_result {
            Some(cache::StaticFileOutcome::File(info, data)) => (data, info, at, force_vary),
            Some(cache::StaticFileOutcome::Alone(info, data)) => (data, info, at, false),
            // F-408: フューチャは箱に置く（小さいファイルの要求のタスクを太らせない）
            Some(cache::StaticFileOutcome::Open(info)) => {
                return Box::pin(self.send_open_file(static_route!(), sreq, at, info, None)).await;
            }
            Some(cache::StaticFileOutcome::Sibling(info, found)) => {
                let route = static_route!();
                return Box::pin(self.send_open_file(route, sreq, at, info, Some(found))).await;
            }
            Some(cache::StaticFileOutcome::Directory(_)) => {
                // ディレクトリの場合は同じハンドルの下のインデックスファイルでもう一度呼ぶ（h1/h2 と同一ロジック）。B-621 の
                // 3 回目（R3-C）: 1 つのファイルのルートは通常のファイルだけを配る（名前がディレクトリ等なら索引へ回らず 404。
                // この冷たい腕の中だけで分け、ファイルの経路の分岐と待ちの段は変えない）
                let filename = index_file.unwrap_or("index.html");
                let index_rel: &str = if rel.is_empty() {
                    filename
                } else {
                    idx_rel = format!("{}/{}", rel.trim_end_matches('/'), filename);
                    &idx_rel
                };
                let idx_at = cache::At::new(&root, index_rel).hashed();
                let idx = if is_dir {
                    cache::open_static_file(idx_at, open_file_cache_config, &content_cfg, need)
                        .await
                } else {
                    None
                };
                match idx {
                    Some(cache::StaticFileOutcome::File(info, data)) => {
                        (data, info, idx_at, force_vary)
                    }
                    Some(cache::StaticFileOutcome::Alone(info, data)) => {
                        (data, info, idx_at, false)
                    }
                    Some(cache::StaticFileOutcome::Open(info)) => {
                        let route = static_route!();
                        return Box::pin(self.send_open_file(route, sreq, idx_at, info, None))
                            .await;
                    }
                    Some(cache::StaticFileOutcome::Sibling(info, found)) => {
                        let route = static_route!();
                        let found = Some(found);
                        return Box::pin(self.send_open_file(route, sreq, idx_at, info, found))
                            .await;
                    }
                    // index が無い・さらにディレクトリ（安全側に倒して 403）。1 つのファイルのルートは 404
                    Some(cache::StaticFileOutcome::Directory(_)) | None => {
                        let (status, msg): (u16, &'static [u8]) = if is_dir {
                            (403, b"Forbidden")
                        } else {
                            (404, b"Not Found")
                        };
                        self.send_error_response(status, msg).await?;
                        return Ok((status, 9));
                    }
                }
            }
            None => {
                // ファイルが開けない場合はキャッシュを無効化（HTTP/1.1・HTTP/2 と同様）。
                cache::invalidate_file_cache(at);
                cache::invalidate_content_cache(at);
                self.send_error_response(404, b"Not Found").await?;
                return Ok((404, 9));
            }
        };
        let file_id = info.version().id;
        let mime: &str = &info.mime_type;
        // F-294: 事前圧縮した兄弟（`app.js.br` 等）があればそれを返す（圧縮はしない。Vary は常に付ける）
        if look {
            match cache::precompressed::select_to_stream(
                served_at,
                data.len() as u64,
                &info.validators,
                file_id,
                read,
                mime,
                &sreq,
                precompressed,
                compression,
                open_file_cache_config,
                &content_cfg,
            )
            .await
            {
                Some(cache::precompressed::SiblingContent::Whole(sib_data, sib)) => {
                    return self
                        .send_static_response(
                            &sreq,
                            sib_data,
                            mime,
                            sib.validators(),
                            security,
                            crate::static_response::no_compression(),
                            // 兄弟は圧縮しない（圧縮結果のキャッシュを使わない）
                            None,
                            None,
                            true,
                            #[cfg(feature = "wasm")]
                            wasm_modules,
                        )
                        .await;
                }
                Some(cache::precompressed::SiblingContent::Open(sib_info, sib)) => {
                    let route = static_route!();
                    return Box::pin(self.send_open_sibling(route, sreq, mime, sib_info, sib))
                        .await;
                }
                None => {}
            }
        }
        self.send_static_response(
            &sreq,
            data,
            mime,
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
            #[cfg(feature = "wasm")]
            wasm_modules,
        )
        .await
    }

    /// 静的配信（File・memory）の応答を送る（HTTP/1.1・HTTP/2 と同じ `static_response` で決める。B-266・F-286・F-287）
    #[allow(clippy::too_many_arguments)]
    async fn send_static_response(
        &mut self,
        sreq: &crate::static_response::StaticRequest<'_>,
        data: Bytes,
        mime: &str,
        validators: &crate::static_response::Validators,
        security: &SecurityConfig,
        compression: &CompressionConfig,
        static_ctx: Option<crate::static_response::StaticCtx<'_>>,
        memory: Option<&crate::static_response::MemoryContent>,
        force_vary: bool,
        #[cfg(feature = "wasm")] wasm_modules: Option<&crate::wasm_plugin_config::WasmModules>,
    ) -> io::Result<(u16, usize)> {
        let resp = crate::static_response::build_bytes_response(
            sreq,
            data,
            mime,
            validators,
            security,
            compression,
            static_ctx,
            memory,
            force_vary,
        );
        self.send_whole_static(
            resp,
            #[cfg(feature = "wasm")]
            wasm_modules,
        )
        .await
    }

    /// 本文まで揃った静的配信の応答（ステータス・ヘッダ・本文）を送る
    #[cfg_attr(not(feature = "wasm"), allow(unused_mut))]
    async fn send_whole_static(
        &mut self,
        (status, mut headers, body): (u16, crate::http3_stream::RespHeaders, Bytes),
        #[cfg(feature = "wasm")] wasm_modules: Option<&crate::wasm_plugin_config::WasmModules>,
    ) -> io::Result<(u16, usize)> {
        use crate::http3_stream::RespMsg;
        // F-132: h1/h2 と同様、静的配信にも WASM on_response_headers を適用する。
        #[cfg(feature = "wasm")]
        if let Some(modules) = wasm_modules.filter(|m| !m.is_empty()) {
            headers = match self.static_wasm_headers(modules, status, headers).await? {
                Ok(h) => h,
                Err(sent) => return Ok(sent),
            };
        }
        self.send_msg(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await?;
        let len = if self.head_req { 0 } else { body.len() };
        if !body.is_empty() {
            self.send_msg(RespMsg::Body(body)).await?;
        }
        self.finish();
        Ok((status, len))
    }

    /// 静的配信の応答ヘッダを Wasm の応答ヘッダの段に通す（F-132: h1/h2 と同じ）。`Ok(Err(..))` はローカル応答を送った結果
    #[cfg(feature = "wasm")]
    async fn static_wasm_headers(
        &mut self,
        modules: &crate::wasm_plugin_config::WasmModules,
        status: u16,
        headers: crate::http3_stream::RespHeaders,
    ) -> io::Result<Result<crate::http3_stream::RespHeaders, (u16, usize)>> {
        let store: Vec<(Vec<u8>, Vec<u8>)> = headers
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();
        let store =
            match apply_h3_wasm_response_headers::<false, false>(modules, status, store).await {
                Ok(s) => s,
                // 応答ヘッダの段のローカルレスポンス（B-300）
                Err(resp) => {
                    let resp_headers: Vec<(&[u8], &[u8])> = resp
                        .headers
                        .iter()
                        .map(|(k, v)| (k.as_slice(), v.as_slice()))
                        .collect();
                    // F-330: 本文は写さずに渡す
                    let body_len = resp.body.len();
                    self.send_response(
                        resp.status_code,
                        &resp_headers,
                        Some(Bytes::from(resp.body)),
                    )
                    .await?;
                    return Ok(Err((resp.status_code, body_len)));
                }
            };
        Ok(Ok(store
            .into_iter()
            .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
            .collect()))
    }

    /// 開いた大きいファイル（F-408）の応答を送る。事前圧縮の兄弟があればそれを送る（`found` は、`info` を開いた時に見つけた兄弟。
    /// 無ければここで探す。B-948）
    async fn send_open_file(
        &mut self,
        route: H3StaticRoute<'_>,
        sreq: crate::static_response::StaticRequest<'_>,
        served_at: cache::At<'_>,
        info: cache::CachedFileInfo,
        found: Option<Box<cache::precompressed::FoundSibling>>,
    ) -> io::Result<(u16, usize)> {
        use cache::precompressed::SiblingContent;
        let id = info.version().id;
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
                        id,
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
                    return self
                        .send_static_response(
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
                            #[cfg(feature = "wasm")]
                            route.wasm_modules,
                        )
                        .await;
                }
                Some(SiblingContent::Open(sib_info, sib)) => {
                    return self
                        .send_open_sibling(route, sreq, mime, sib_info, sib)
                        .await;
                }
                None => {}
            }
        }
        let static_ctx = crate::static_response::StaticCtx {
            at: served_at,
            cfg: route.content_cfg,
            id,
            read: route.read,
        };
        self.send_file_body(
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

    /// 大きい事前圧縮の兄弟（開いただけの `info`）を送る
    async fn send_open_sibling(
        &mut self,
        route: H3StaticRoute<'_>,
        sreq: crate::static_response::StaticRequest<'_>,
        mime: &str,
        info: cache::CachedFileInfo,
        sib: cache::precompressed::SiblingHead,
    ) -> io::Result<(u16, usize)> {
        self.send_file_body(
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

    /// `info` の fd のファイルの応答を送る（F-408）。応答の種類・見出しは丸ごと読む経路と同じ `static_response` で決め、本文
    /// （全体か 1 つの範囲）は開いたファイルのまま接続の駆動へ渡す。HEAD・304・416 は本体を読まない。1 単位（256 KiB）までの全体は、
    /// ワーカーの枠が取れれば丸ごと読んで送る（B-936）
    #[allow(clippy::too_many_arguments)]
    async fn send_file_body(
        &mut self,
        route: &H3StaticRoute<'_>,
        sreq: &crate::static_response::StaticRequest<'_>,
        info: &cache::CachedFileInfo,
        mime: &str,
        validators: &crate::static_response::Validators,
        compression: &CompressionConfig,
        static_ctx: Option<crate::static_response::StaticCtx<'_>>,
        force_vary: bool,
    ) -> io::Result<(u16, usize)> {
        use crate::http3_stream::RespMsg;
        use crate::static_response::Plan;
        let size = info.file_size;
        let Some(file) = info.shared_file() else {
            // `StaticFileOutcome::Open` は必ず fd を持つ
            self.send_error_response(500, b"Internal Server Error")
                .await?;
            return Ok((500, 21));
        };
        let mut plan =
            crate::static_response::plan(sreq, size, mime, Some(validators), compression);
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
                    Ok(Some(resp)) => {
                        return self
                            .send_whole_static(
                                resp,
                                #[cfg(feature = "wasm")]
                                route.wasm_modules,
                            )
                            .await;
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                }
            }
            Plan::Full { encoding: None } if !sreq.head => {
                cache::read_midsize_file(file, size).await
            }
            _ => Ok(None),
        };
        match whole {
            // 圧縮した結果を持つ場所か、圧縮のために読む枠が尽きていれば、圧縮せずに塊で送る（B-903・B-1206。`Vary` は付けた
            // まま）
            Ok(None) => {
                if let Plan::Full { encoding } = &mut plan {
                    *encoding = None;
                }
            }
            Ok(Some(data)) => {
                return self
                    .send_static_response(
                        sreq,
                        data,
                        mime,
                        validators,
                        route.security,
                        compression,
                        static_ctx,
                        None,
                        force_vary,
                        #[cfg(feature = "wasm")]
                        route.wasm_modules,
                    )
                    .await;
            }
            Err(_) => {
                self.send_error_response(500, b"Internal Server Error")
                    .await?;
                return Ok((500, 21));
            }
        }
        let (start, len) = match plan {
            Plan::Full { .. } => (0, size),
            Plan::Partial { start, end } => (start, end - start + 1),
            Plan::NotModified { .. } | Plan::Unsatisfiable => (0, 0),
        };
        let status = plan.status();
        let vary =
            force_vary || crate::static_response::compression_applies(compression, mime, size);
        let mut headers: crate::http3_stream::RespHeaders = Vec::with_capacity(12);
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
        #[cfg(feature = "wasm")]
        if let Some(modules) = route.wasm_modules.filter(|m| !m.is_empty()) {
            headers = match self.static_wasm_headers(modules, status, headers).await? {
                Ok(h) => h,
                Err(sent) => return Ok(sent),
            };
        }
        self.send_msg(RespMsg::Head {
            status,
            headers,
            own_server: true,
        })
        .await?;
        let len = if self.head_req { 0 } else { len };
        if len > 0 {
            let file = Arc::clone(file);
            self.send_msg(RespMsg::File { file, start, len }).await?;
        }
        self.finish();
        // 記録する長さは丸ごと読む経路と同じ（送る予定の長さ）
        Ok((status, len as usize))
    }

    /// リダイレクト処理
    async fn handle_redirect(
        &mut self,
        redirect_url: &str,
        status_code: u16,
        preserve_path: bool,
        req_path: &[u8],
        prefix: &[u8],
    ) -> io::Result<(u16, usize)> {
        let path_str = std::str::from_utf8(req_path).unwrap_or("/");
        let prefix_str = std::str::from_utf8(prefix).unwrap_or("");

        // B-322: `$path` は常に `/` で始める（F56）
        let final_url = crate::http_utils::build_redirect_url(
            redirect_url,
            path_str,
            prefix_str,
            preserve_path,
        );

        self.send_response(status_code, &[(b"location", final_url.as_bytes())], None)
            .await?;

        Ok((status_code, 0))
    }
}

/// 開いた大きいファイル（F-408）を送る時に要る、静的配信のルートの設定
struct H3StaticRoute<'a> {
    security: &'a SecurityConfig,
    compression: &'a CompressionConfig,
    open_file_cache_config: Option<&'a cache::OpenFileCacheConfig>,
    content_cfg: &'a cache::StaticContentCacheConfig,
    precompressed: crate::config::Precompressed,
    /// 元のファイルを開く前に読んだ監視の世代（B-584）
    read: cache::ReadStamp,
    #[cfg(feature = "wasm")]
    wasm_modules: Option<&'a crate::wasm_plugin_config::WasmModules>,
}

/// ネイティブハンドラへ渡す要求のヘッダと本文。
///
/// B-389: Proxy-Wasm が書き換えた要求のヘッダ・本文があればそれを渡し、本文を差し替えたら content-length も
/// 合わせる（HTTP/1.1・HTTP/2 と同じ。F-271）。以前は元のヘッダ・本文を渡していたので、フィルタが上書き・削除した
/// 識別のヘッダ（`x-user-role` 等）をクライアントが HTTP/3 で偽れた。
#[cfg(feature = "handler")]
fn handler_request_parts(
    headers: &[h3::Header],
    wasm_headers: Option<&[(Vec<u8>, Vec<u8>)]>,
    wasm_body: Option<&Bytes>,
    request_body: &Bytes,
    authority: &[u8],
) -> (Vec<(Bytes, Bytes)>, Bytes) {
    let mut hdrs: Vec<(Bytes, Bytes)> = Vec::with_capacity(headers.len() + 2);
    let mut has_host = false;
    let mut push = |n: &[u8], v: &[u8]| {
        if n.starts_with(b":") {
            return;
        }
        has_host |= n.eq_ignore_ascii_case(b"host");
        hdrs.push((Bytes::copy_from_slice(n), Bytes::copy_from_slice(v)));
    };
    match wasm_headers {
        Some(ov) => ov.iter().for_each(|(n, v)| push(n, v)),
        None => headers.iter().for_each(|h| push(h.name(), h.value())),
    }
    let body = match wasm_body {
        Some(b) => {
            hdrs.retain(|(n, _)| !n.eq_ignore_ascii_case(b"content-length"));
            hdrs.push((
                Bytes::from_static(b"content-length"),
                Bytes::from(b.len().to_string()),
            ));
            b.clone()
        }
        None => request_body.clone(),
    };
    if !has_host && !authority.is_empty() {
        hdrs.push((
            Bytes::from_static(b"host"),
            Bytes::copy_from_slice(authority),
        ));
    }
    (hdrs, body)
}

#[cfg(all(test, feature = "handler"))]
mod tests {
    use super::*;

    // B-389: Proxy-Wasm が書き換えたヘッダ・本文がハンドラに届き、クライアントの偽の値は届かない
    #[test]
    fn handler_request_parts_use_wasm_changes() {
        let client = [
            h3::Header::new(b":method", b"POST"),
            h3::Header::new(b"x-user-role", b"admin"),
            h3::Header::new(b"content-length", b"5"),
        ];
        let body = Bytes::from_static(b"hello");
        let (h, b) = handler_request_parts(&client, None, None, &body, b"a.example");
        assert!(h
            .iter()
            .any(|(n, v)| &n[..] == b"x-user-role" && &v[..] == b"admin"));
        assert!(h
            .iter()
            .any(|(n, v)| &n[..] == b"host" && &v[..] == b"a.example"));
        assert!(!h.iter().any(|(n, _)| n.starts_with(b":")));
        assert_eq!(b, body);

        let wasm = vec![
            (b"x-user-role".to_vec(), b"user".to_vec()),
            (b"content-length".to_vec(), b"5".to_vec()),
            (b"host".to_vec(), b"b.example".to_vec()),
        ];
        let new_body = Bytes::from_static(b"redacted");
        let (h, b) =
            handler_request_parts(&client, Some(&wasm), Some(&new_body), &body, b"a.example");
        let roles: Vec<_> = h.iter().filter(|(n, _)| &n[..] == b"x-user-role").collect();
        assert_eq!(roles.len(), 1);
        assert_eq!(&roles[0].1[..], b"user");
        let lens: Vec<_> = h
            .iter()
            .filter(|(n, _)| &n[..] == b"content-length")
            .collect();
        assert_eq!(lens.len(), 1);
        assert_eq!(&lens[0].1[..], b"8");
        assert_eq!(h.iter().filter(|(n, _)| &n[..] == b"host").count(), 1);
        assert_eq!(b, new_body);
    }

    // B-589: ハンドラのストリーミング応答の見出しの後でクライアントがストリームを閉じても、送った本文のバイト数を返す
    // （呼び出し側が記録する）。見出しの前に閉じていたら `Err`（記録しない）
    #[test]
    fn api_stream_closed_after_head_returns_sent_bytes() {
        use crate::api::stream::{BodyChunk, BodyStream};
        use crate::http3_stream::{RespMsg, TryRecv};
        use std::future::Future;
        use std::task::{Context, Poll};
        let task = |tx| H3BufferedTask {
            stream_id: 0,
            peer_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
            client_ip: crate::http_utils::IpStr::new(std::net::IpAddr::from([127, 0, 0, 1])),
            resp_tx: Some(tx),
            notify: crate::http3_stream::ConnWaker::new(
                std::rc::Rc::new(quiche::ConnectionId::from_ref(&[9]).into_owned()),
                std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::new())),
                crate::http3_stream::H3Notify::new(),
            ),
            cors: None,
            head_req: false,
            removes_server: false,
            #[cfg(feature = "wasm")]
            req_trailers: Vec::new(),
            #[cfg(feature = "wasm")]
            sent_status: std::cell::Cell::new(0),
            routed: None,
        };
        let body = || -> BodyStream {
            Box::pin(futures::stream::iter(vec![
                BodyChunk::Data(Bytes::from_static(b"abc")),
                BodyChunk::Data(Bytes::from_static(b"defg")),
            ]))
        };
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        // 容量 1: 見出しで埋まり、本文の送信は待つ。見出しを受け取ってから受信端を捨てる（クライアントのリセット）
        let (tx, rx) = crate::http3_stream::resp_channel(1);
        let mut t = task(tx);
        let mut fut = std::pin::pin!(t.send_api_stream(200, &[], body()));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            rx.try_recv(),
            TryRecv::Item(RespMsg::Head { status: 200, .. })
        ));
        drop(rx);
        match fut.as_mut().poll(&mut cx) {
            // 渡せなかった断片（`abc` と `defg` を 1 つにまとめたもの）も数える（HTTP/2 と同じ）
            Poll::Ready(Ok(sent)) => assert_eq!(sent, 7),
            other => panic!("unexpected {other:?}"),
        }

        // 見出しの前に閉じていたら `Err`
        let (tx, rx) = crate::http3_stream::resp_channel(1);
        drop(rx);
        let mut t = task(tx);
        let mut fut = std::pin::pin!(t.send_api_stream(200, &[], body()));
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
    }
}

/// HTTP/3 の要求の入口で設定を読んで決めること（設定の Guard を区画の中だけで使うために、結果を値で返す。B-501）
enum H3Routed {
    /// メトリクスのエンドポイント（`allowed` は送信元の IP が許されているか）
    Metrics { allowed: bool },
    /// 管理 API・キャッシュの PURGE の応答（B-483）
    #[cfg(feature = "admin")]
    Admin {
        status: u16,
        json: bool,
        body: Vec<u8>,
    },
    /// 経路の解決の結果。Wasm のモジュールのあるルートは、エンジンのワーカーの写しも（要求の並びに持たせる。
    /// 以後のフェーズは設定を読み直さない）
    Route {
        route: Option<crate::l7::RouteMatch>,
        #[cfg(feature = "wasm")]
        wasm_engine: Option<std::rc::Rc<crate::wasm::WorkerEngine>>,
    },
}

/// Wasm のモジュールのあるルートのエンジンのワーカーの写し（要求の並びに持たせる。以後のフェーズは設定を読み直さない）
#[cfg(feature = "wasm")]
#[inline]
fn h3_wasm_engine(
    config: &crate::config::RuntimeConfig,
    backend: &Backend,
) -> Option<std::rc::Rc<crate::wasm::WorkerEngine>> {
    if backend.modules_arc().is_some_and(|m| !m.is_empty()) {
        config
            .wasm_filter_engine
            .as_ref()
            .map(crate::wasm::worker_engine)
    } else {
        None
    }
}

/// HTTP/3 の要求のメトリクス・管理 API・経路の解決（同期。`config` は要求の入口で 1 回だけ読んだもの）
#[inline]
fn h3_route_request(
    config: &crate::config::RuntimeConfig,
    method: &[u8],
    path: &[u8],
    authority: &[u8],
    headers: &[h3::Header],
    client_ip: &crate::http_utils::IpStr,
    peer_addr: &std::net::SocketAddr,
) -> H3Routed {
    let prom_config = &config.prometheus_config;
    if prom_config.enabled && path == prom_config.path.as_bytes() && method == b"GET" {
        return H3Routed::Metrics {
            allowed: prom_config.is_ip_allowed(client_ip.as_str()),
        };
    }
    #[cfg(feature = "admin")]
    if crate::proxy::is_admin_request(&config.admin_config, method, path) {
        let auth = headers
            .iter()
            .find(|h| h.name().eq_ignore_ascii_case(b"authorization"))
            .and_then(|h| std::str::from_utf8(h.value()).ok());
        if let Some((status, json, body)) =
            crate::proxy::admin_response(config, method, path, client_ip.as_str(), auth)
        {
            return H3Routed::Admin { status, json, body };
        }
    }

    // パス/クエリ分離（スキャンを1回に統一）
    let query_start_pos = path.iter().position(|&b| b == b'?');
    let raw_query: &[u8] = query_start_pos.map(|i| &path[i + 1..]).unwrap_or(b"");
    let path_without_query = query_start_pos.map(|i| &path[..i]).unwrap_or(path);

    // ヘッダーをゼロコピーのバイト列スライスとして参照する（疑似ヘッダーを除外）。F-337: 要求ごとに `Vec` へ集めず、
    // この同期関数のフレームの配列に並べる
    let route = crate::l7::with_route_headers(
        headers
            .iter()
            .filter(|h| !h.name().starts_with(b":"))
            .map(|h| (h.name(), h.value())),
        |headers_raw| {
            crate::l7::resolve_route_in(
                config,
                authority,
                path_without_query,
                method,
                headers_raw,
                raw_query,
                peer_addr,
                true,
            )
        },
    );
    #[cfg(feature = "wasm")]
    let wasm_engine = route
        .as_ref()
        .and_then(|r| h3_wasm_engine(config, &r.backend));
    H3Routed::Route {
        route,
        #[cfg(feature = "wasm")]
        wasm_engine,
    }
}

/// B-936: 静的配信が要求のタスクから渡すもの
#[cfg(test)]
mod static_tests {
    use super::*;
    use crate::http3_stream::{RespMsg, TryRecv};

    #[test]
    fn b1240_only_a_vary_that_lists_accept_encoding_is_enough() {
        let covered = |values: &[&str]| {
            let headers: Vec<_> = values
                .iter()
                .map(|v| (b"Vary".to_vec(), v.as_bytes().to_vec()))
                .collect();
            vary_covers_accept_encoding(&headers)
        };
        assert!(!covered(&[]));
        assert!(!covered(&["Origin"]));
        assert!(!covered(&["X-Accept-Encoding, Accept-Encodings"]));
        assert!(covered(&["Accept-Encoding"]));
        assert!(covered(&["Origin ,ACCEPT-ENCODING"]));
        assert!(covered(&["Origin", "accept-encoding"]));
        assert!(covered(&["*"]));
    }

    /// 応答の本文の渡し方
    #[derive(Debug, PartialEq)]
    enum Sent {
        Nothing,
        /// 丸ごと読んだ本文
        Whole(Vec<u8>),
        /// 開いたファイルの範囲（接続の駆動が塊で読む）
        File(u64, u64),
    }

    /// `/<name>` を求める（ランタイムの無い新しいスレッドで動かすので offload はその場で終わる）
    fn get(
        slot: &Arc<cache::RootSlot>,
        method: &str,
        name: &str,
        headers: &[(&str, &str)],
        precompressed: &[&str],
    ) -> (u16, crate::http3_stream::RespHeaders, Sent) {
        let (status, headers, sent, _) =
            get_with(slot, method, name, headers, precompressed, Setup::default());
        (status, headers, sent)
    }

    /// 求め方
    #[derive(Clone, Copy, Default)]
    struct Setup {
        /// 丸ごと読む枠を使い切っておく
        exhausted: bool,
        /// その場の圧縮（gzip）のあるルート
        gzip: bool,
        /// この大きさのファイルの全体の読みを失敗させる
        unreadable: Option<u64>,
        /// `RWF_NOWAIT` を使えないことにする（Linux。ほかの OS はいつもワーカーの上で読まない）
        #[cfg(feature = "cache")]
        no_nowait: bool,
        /// 応答を 1 つしか積めない相手（見出しの後、本文の送りが待つ）
        stalled: bool,
        /// その場の圧縮のための読みの枠（プロセス全体）を使い切っておく
        no_compress_budget: bool,
        /// 圧縮した結果の場所（プロセス全体）を使い切っておく
        no_result_room: bool,
    }

    /// 1 つの応答のためにしたこと（最初の要求で埋まるスレッドごとの覚えを除くため、同じスレッドの 2 回目を数える）
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    struct Cost {
        /// 事前圧縮の兄弟を開いた（開こうとした）回数
        sibling_opens: u32,
        /// ワーカーの上の待たない読みを呼んだ回数
        #[cfg(feature = "cache")]
        worker_reads: u32,
        /// offload の回数
        #[cfg(feature = "cache")]
        hops: u64,
        /// 確保の回数
        #[cfg(feature = "alloc-stats")]
        allocs: u64,
    }

    /// [`get`] の、求め方を選べて、費用も返す版
    fn get_with(
        slot: &Arc<cache::RootSlot>,
        method: &str,
        name: &str,
        headers: &[(&str, &str)],
        precompressed: &[&str],
        setup: Setup,
    ) -> (u16, crate::http3_stream::RespHeaders, Sent, Cost) {
        let run_once = || {
            let root = cache::RootBinding::new(Arc::clone(slot));
            let headers: Vec<h3::Header> = headers
                .iter()
                .map(|(n, v)| h3::Header::new(n.as_bytes(), v.as_bytes()))
                .collect();
            let content = cache::StaticContentCacheRouteConfig {
                enabled: Some(false),
                ..Default::default()
            };
            let cap = if setup.stalled { 1 } else { 4 };
            let (tx, rx) = crate::http3_stream::resp_channel(cap);
            let mut msgs = Vec::new();
            let mut task = H3BufferedTask {
                stream_id: 0,
                peer_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
                client_ip: crate::http_utils::IpStr::new(std::net::IpAddr::from([127, 0, 0, 1])),
                resp_tx: Some(tx),
                notify: crate::http3_stream::ConnWaker::new(
                    std::rc::Rc::new(quiche::ConnectionId::from_ref(&[9]).into_owned()),
                    std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::new())),
                    crate::http3_stream::H3Notify::new(),
                ),
                cors: None,
                head_req: method == "HEAD",
                removes_server: false,
                #[cfg(feature = "wasm")]
                req_trailers: Vec::new(),
                #[cfg(feature = "wasm")]
                sent_status: std::cell::Cell::new(0),
                routed: None,
            };
            let path = format!("/{name}");
            let security = SecurityConfig::default();
            let compression = CompressionConfig {
                enabled: setup.gzip,
                preferred_encodings: vec!["gzip".into()],
                ..Default::default()
            };
            let precompressed = crate::config::Precompressed::parse(precompressed).unwrap();
            #[cfg(feature = "cache")]
            crate::runtime::offload::reset_offload_call_count();
            let sibling_opens = cache::test_hooks::sibling_opens();
            #[cfg(feature = "cache")]
            let worker_reads = cache::test_hooks::worker_reads();
            #[cfg(feature = "alloc-stats")]
            let allocs = crate::alloc_stats::allocs_here();
            let mut run = std::pin::pin!(task.handle_sendfile(SendFileRequest {
                root: &root,
                is_dir: true,
                index_file: None,
                req_path: path.as_bytes(),
                prefix: b"/",
                security: &security,
                compression: &compression,
                sreq: static_request_h3(method.as_bytes(), &headers),
                open_file_cache_config: None,
                static_file_cache_config: Some(&content),
                precompressed,
                #[cfg(feature = "wasm")]
                wasm_modules: None,
            }));
            use std::future::Future;
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            let mut polled = run.as_mut().poll(&mut cx);
            let cost = Cost {
                sibling_opens: cache::test_hooks::sibling_opens() - sibling_opens,
                #[cfg(feature = "cache")]
                worker_reads: cache::test_hooks::worker_reads() - worker_reads,
                #[cfg(feature = "cache")]
                hops: crate::runtime::offload::offload_call_count(),
                #[cfg(feature = "alloc-stats")]
                allocs: crate::alloc_stats::allocs_here() - allocs,
            };
            // B-1209: タスクが生きているうちに見る（`stalled` なら、本文の送りを待っている間）
            if !setup.no_compress_budget {
                cache::assert_compress_budget_is_released();
            }
            assert_eq!(polled.is_pending(), setup.stalled, "the body waits");
            let sent = loop {
                while let TryRecv::Item(m) = rx.try_recv() {
                    msgs.push(m);
                }
                match polled {
                    std::task::Poll::Ready(sent) => break sent,
                    std::task::Poll::Pending => polled = run.as_mut().poll(&mut cx),
                }
            };
            assert!(sent.is_ok());
            let mut msgs = msgs.into_iter();
            let Some(RespMsg::Head {
                status, headers, ..
            }) = msgs.next()
            else {
                panic!("the response starts with a head");
            };
            let sent = match msgs.next() {
                Some(RespMsg::Body(b)) => Sent::Whole(b.to_vec()),
                Some(RespMsg::File { start, len, .. }) => Sent::File(start, len),
                Some(_) => panic!("unexpected message"),
                None => Sent::Nothing,
            };
            (status, headers, sent, cost)
        };
        let run = || {
            cache::test_hooks::fail_reads_of(setup.unreadable);
            #[cfg(feature = "cache")]
            if setup.no_nowait {
                crate::runtime::io::assume_nowait_unsupported();
            }
            let _held = setup.exhausted.then(cache::exhaust_worker_stream_budget);
            let _compress = setup
                .no_compress_budget
                .then(cache::exhaust_compress_budget);
            let _results = setup.no_result_room.then(cache::exhaust_result_room);
            run_once();
            run_once()
        };
        std::thread::scope(|s| s.spawn(run).join().expect("test thread panicked"))
    }

    /// 64 KiB 超〜256 KiB のファイルを開くだけにした後でも、全体を返す応答は丸ごと読んで送り、範囲は範囲だけを渡し、HEAD・304 は
    /// 本文を持たない（HTTP/2 と同じ）
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b936_h3_whole_midsize_answers_are_read_in_one_go() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
        let br = vec![b'b'; 90 * 1024];
        for (name, content) in [("alone.js", &data), ("app.js", &data), ("app.js.br", &br)] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);

        let (status, headers, sent) = get(&slot, "GET", "alone.js", &[], &[]);
        assert_eq!(status, 200);
        assert!(sent == Sent::Whole(data.clone()), "a plain GET");
        let etag = headers.iter().find(|(n, _)| &n[..] == b"etag").unwrap();
        let inm = [("if-none-match", std::str::from_utf8(&etag.1).unwrap())];

        let check =
            |what: &str, got: (u16, crate::http3_stream::RespHeaders, Sent), status, sent| {
                assert_eq!(got.0, status, "{what}");
                assert!(got.2 == sent, "{what}: the body was sent another way");
            };
        let br_ok = ("accept-encoding", "br");
        let r = get(&slot, "HEAD", "alone.js", &[], &[]);
        check("HEAD", r, 200, Sent::Nothing);
        let r = get(&slot, "GET", "alone.js", &inm, &[]);
        check("a matching condition", r, 304, Sent::Nothing);
        let r = get(&slot, "GET", "alone.js", &[("if-none-match", "\"x\"")], &[]);
        check("no match", r, 200, Sent::Whole(data.clone()));
        let r = get(&slot, "GET", "alone.js", &[("range", "bytes=5-70000")], &[]);
        check("a range", r, 206, Sent::File(5, 69_996));
        let r = get(&slot, "GET", "alone.js", &[br_ok], &["br"]);
        check("no sibling", r, 200, Sent::Whole(data.clone()));
        let r = get(&slot, "GET", "app.js", &[br_ok], &["br"]);
        check("a sibling", r, 200, Sent::Whole(br.clone()));
        let r = get(&slot, "HEAD", "app.js", &[br_ok], &["br"]);
        check("HEAD of a sibling", r, 200, Sent::Nothing);
        let r = get(
            &slot,
            "GET",
            "app.js",
            &[br_ok, ("range", "bytes=0-9")],
            &["br"],
        );
        check("a range of a sibling", r, 206, Sent::File(0, 10));
    }

    /// 兄弟を返す時に、事前圧縮の無いルートで元のファイルを返す時より多く確保してよい回数（HTTP/2 の試験と同じ）
    #[cfg(all(feature = "cache", feature = "alloc-stats"))]
    const SIBLING_ALLOCS: u64 = 7;

    /// B-948: 事前圧縮のルートの 64 KiB 超〜256 KiB のファイルは、兄弟を探すのも、返すもの（兄弟か元のファイル）を読むのも、開くのと
    /// 同じ 1 回の仕事の中で済む（HTTP/2 と同じ）。枠が尽きていれば、503 でなく開いたファイルを渡す
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b948_h3_siblings_are_looked_up_in_the_same_job() {
        let tmp = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
        let br = vec![b'b'; 90 * 1024];
        let small = vec![b's'; 3000];
        let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
        // Linux はワーカーの上で開ける長さを超える名前にして、いつも offload で開かせる（往復の回数が決まる）
        let deep = if cfg!(target_os = "linux") {
            format!("{}/", "d".repeat(200)).repeat(6)
        } else {
            "d/".to_string()
        };
        for dir in [String::new(), deep] {
            let www = tmp.path().join(&dir);
            std::fs::create_dir_all(&www).unwrap();
            for (name, content) in [
                ("alone.js", &data),
                ("app.js", &data),
                ("app.js.br", &br),
                ("lib.js", &data),
                ("lib.js.gz", &small),
            ] {
                std::fs::write(www.join(name), content).unwrap();
            }
            let all: &[&str] = &["br", "gzip", "zstd"];
            let ask = |name: &str, pre: &[&str], exhausted| {
                let headers = [("accept-encoding", "gzip, br")];
                let setup = Setup {
                    exhausted,
                    ..Default::default()
                };
                let name = format!("{dir}{name}");
                get_with(&slot, "GET", &name, &headers, pre, setup)
            };
            let (status, _, sent, base) = ask("alone.js", &[], false);
            assert!((status, sent) == (200, Sent::Whole(data.clone())));
            for (name, pre, body) in [
                ("alone.js", &["br"][..], &data),
                ("alone.js", all, &data),
                ("app.js", all, &br),
                ("lib.js", all, &small),
            ] {
                let (status, headers, sent, cost) = ask(name, pre, false);
                assert_eq!(status, 200, "{name} {pre:?}");
                let encoded = headers.iter().any(|(n, _)| &n[..] == b"content-encoding");
                assert_eq!(encoded, name != "alone.js", "{name} {pre:?}");
                assert!(headers.iter().any(|(n, _)| &n[..] == b"vary"), "{name}");
                assert!(sent == Sent::Whole(body.clone()), "{name} {pre:?}");
                #[cfg(feature = "cache")]
                if dir.is_empty() {
                    assert!(cost.hops <= 1, "{name} {pre:?}: {cost:?}");
                    #[cfg(feature = "alloc-stats")]
                    if name == "alone.js" && cost.hops == base.hops {
                        let cost = Cost {
                            sibling_opens: 0,
                            ..cost
                        };
                        assert_eq!(cost, base, "{pre:?}");
                    } else if cost.hops == base.hops {
                        // 名前は確保しない（元のファイルを返す時との差の上限。直す前は 2 多い）
                        let more = cost.allocs - base.allocs;
                        assert!(more <= SIBLING_ALLOCS, "{name}: {more} more: {cost:?}");
                    }
                } else {
                    assert_eq!((cost.hops, base.hops), (1, 1), "{name} {pre:?}");
                }
                let _ = (cost, base);
            }
            for (name, pre, want) in [
                ("alone.js", &[][..], Sent::File(0, 100 * 1024)),
                ("alone.js", all, Sent::File(0, 100 * 1024)),
                ("app.js", all, Sent::File(0, 90 * 1024)),
                ("lib.js", all, Sent::Whole(small.clone())),
            ] {
                let (status, _, sent, _) = ask(name, pre, true);
                assert_eq!(status, 200, "{name} {pre:?}");
                assert!(
                    sent == want,
                    "{name} {pre:?}: the body was sent another way"
                );
            }
        }
    }
    /// B-960: `RWF_NOWAIT` を使えないプロセスでは、兄弟を開くのは offload の中の 1 回だけ（HTTP/2 と同じ）
    #[cfg(feature = "cache")]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b960_h3_without_nowait_the_sibling_is_opened_once() {
        let tmp = tempfile::tempdir().unwrap();
        let data = vec![b'd'; 100 * 1024];
        let br = vec![b'b'; 90 * 1024];
        for (name, content) in [("alone.js", &data), ("app.js", &data), ("app.js.br", &br)] {
            std::fs::write(tmp.path().join(name), content).unwrap();
        }
        let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
        let setup = Setup {
            no_nowait: true,
            ..Default::default()
        };
        let br_ok = [("accept-encoding", "br")];
        // 旗が無ければ、受け付けるファイルシステムの Linux はワーカーの上で読む（下の 0 回の断言が空振りでないことの確かめ）
        let (.., warm) = get_with(&slot, "GET", "alone.js", &br_ok, &[], Setup::default());
        if let Some(reads) = cache::test_hooks::expected_worker_reads(&tmp.path().join("alone.js"))
        {
            assert_eq!(warm.worker_reads, reads, "{warm:?}");
        }
        let (status, _, sent, base) = get_with(&slot, "GET", "alone.js", &br_ok, &[], setup);
        assert!((status, sent) == (200, Sent::Whole(data.clone())));
        let (status, _, sent, cost) = get_with(&slot, "GET", "app.js", &br_ok, &["br"], setup);
        assert!((status, sent) == (200, Sent::Whole(br.clone())));
        assert_eq!(cost.sibling_opens, 1, "{cost:?}");
        // 兄弟の有無によらず、本体のバッファを確保する口は呼ばない
        assert_eq!((cost.worker_reads, base.worker_reads), (0, 0), "{cost:?}");
        assert_eq!((cost.hops, base.hops), (1, 1), "{cost:?}");
        #[cfg(feature = "alloc-stats")]
        {
            let more = cost.allocs - base.allocs;
            assert!(more <= SIBLING_ALLOCS, "{more} more: {cost:?}");
        }
        let _ = (cost, base);
    }

    /// B-948: その場の圧縮の方をクライアントが好む方式の兄弟は、開かない（同点の `gzip` の兄弟は探す。HTTP/2 と同じ）
    #[cfg(feature = "compression")]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b948_h3_siblings_the_client_likes_less_are_not_opened() {
        let tmp = tempfile::tempdir().unwrap();
        // Linux はいつも offload で開く名前にする（開く回数が決まる）
        let dir = if cfg!(target_os = "linux") {
            format!("{}/", "d".repeat(200)).repeat(6)
        } else {
            "d/".to_string()
        };
        let www = tmp.path().join(&dir);
        std::fs::create_dir_all(&www).unwrap();
        std::fs::write(www.join("app.js"), vec![b'd'; 100 * 1024]).unwrap();
        std::fs::write(www.join("app.js.br"), vec![b'b'; 90 * 1024]).unwrap();
        let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
        let setup = Setup {
            gzip: true,
            ..Default::default()
        };
        let ae = [("accept-encoding", "gzip, br;q=0.5")];
        let name = format!("{dir}app.js");
        for (pre, opens) in [(&["br"][..], 0), (&["br", "gzip", "zstd"][..], 1)] {
            let (status, headers, sent, cost) = get_with(&slot, "GET", &name, &ae, pre, setup);
            assert_eq!(status, 200);
            let encoding = headers.iter().find(|(n, _)| &n[..] == b"content-encoding");
            assert_eq!(&encoding.unwrap().1[..], b"gzip");
            assert!(matches!(sent, Sent::Whole(b) if b[..2] == [0x1f, 0x8b]));
            assert_eq!(cost.sibling_opens, opens, "{pre:?}: {cost:?}");
        }
    }

    /// F-408: その場で圧縮する応答は、ファイルを読む枠（プロセス全体）を圧縮し終えるまでしか持たない。まだ受け取られていない本文も、
    /// 送りを待っているタスク（B-1209）も枠を持たない = 読まないクライアントは握れない（確かめは `get_with` の中。ワーカーの枠を
    /// 使い切って、読みをその枠へ回す）
    #[cfg(feature = "compression")]
    #[test]
    #[serial_test::serial(compress_budget)]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn f408_h3_a_compressed_answer_does_not_hold_the_read_budget() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), vec![b'd'; 100 * 1024]).unwrap();
        let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
        let ae = [("accept-encoding", "gzip")];
        for stalled in [false, true] {
            let setup = Setup {
                exhausted: true,
                gzip: true,
                stalled,
                ..Default::default()
            };
            let (status, _, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
            assert_eq!(status, 200);
            assert!(matches!(sent, Sent::Whole(b) if b[..2] == [0x1f, 0x8b]));
        }
    }

    /// B-1206: その場の圧縮のための読みの枠が尽きていれば、503 でなく、圧縮せずに塊で送る（`Vary` は付く。HTTP/2 と同じ）
    #[cfg(feature = "compression")]
    #[test]
    #[serial_test::serial(compress_budget)]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b1206_h3_without_the_compress_budget_the_file_is_sent_uncompressed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), vec![b'd'; 300 * 1024]).unwrap();
        let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
        let ae = [("accept-encoding", "gzip")];
        for (no_compress_budget, encoded) in [(true, false), (false, true)] {
            let setup = Setup {
                gzip: true,
                no_compress_budget,
                ..Default::default()
            };
            let (status, headers, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
            assert_eq!(status, 200);
            let has = |name: &[u8]| headers.iter().any(|(n, _)| &n[..] == name);
            assert!(has(b"vary"));
            assert_eq!(has(b"content-encoding"), encoded);
            assert_eq!(sent == Sent::File(0, 300 * 1024), !encoded);
        }
    }

    /// B-903: 圧縮した結果を持つ場所が無ければ、読まずに・圧縮せずに送る（`Vary` は付く）。丸ごと読んで送る大きさ（256 KiB まで。
    /// ワーカーの枠も尽きている）も、塊で送る大きさも
    #[cfg(feature = "compression")]
    #[test]
    #[serial_test::serial(compress_budget)]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b903_h3_without_room_for_the_result_the_file_is_sent_uncompressed() {
        let dir = tempfile::tempdir().unwrap();
        let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
        let ae = [("accept-encoding", "gzip")];
        for (exhausted, len) in [(true, 100 * 1024usize), (false, 300 * 1024)] {
            std::fs::write(dir.path().join("app.js"), vec![b'd'; len]).unwrap();
            for no_result_room in [true, false] {
                let setup = Setup {
                    gzip: true,
                    exhausted,
                    no_result_room,
                    ..Default::default()
                };
                let (status, headers, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
                assert_eq!(status, 200);
                let value = |name: &[u8]| headers.iter().find(|(n, _)| &n[..] == name);
                assert!(value(b"vary").is_some());
                assert_eq!(value(b"content-encoding").is_none(), no_result_room);
                assert_eq!(sent == Sent::File(0, len as u64), no_result_room, "{len}");
                if no_result_room {
                    let sent = value(b"content-length").map(|(_, v)| &v[..]);
                    assert_eq!(sent, Some(len.to_string().as_bytes()));
                }
            }
        }
    }

    /// B-948: 兄弟を開けたのに読めなければ、元のファイルを返す。元のファイルが読めなければ、事前圧縮の無いルートと同じ 404
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b948_h3_an_unreadable_sibling_falls_back_to_the_original() {
        let tmp = tempfile::tempdir().unwrap();
        let data = vec![b'd'; 100 * 1024];
        let small = vec![b's'; 3000];
        for (name, content) in [
            ("alone.js", &data),
            ("lib.js", &data),
            ("lib.js.br", &small),
        ] {
            std::fs::write(tmp.path().join(name), content).unwrap();
        }
        let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
        let ask = |name: &str, pre: &[&str], len: u64| {
            let setup = Setup {
                unreadable: Some(len),
                ..Default::default()
            };
            get_with(&slot, "GET", name, &[("accept-encoding", "br")], pre, setup)
        };
        let (status, headers, sent, cost) = ask("lib.js", &["br"], 3000);
        assert!(cost.sibling_opens > 0);
        assert_eq!(status, 200);
        assert!(!headers.iter().any(|(n, _)| &n[..] == b"content-encoding"));
        assert!(headers.iter().any(|(n, _)| &n[..] == b"vary"));
        assert!(sent == Sent::Whole(data.clone()));
        for pre in [&[][..], &["br"][..]] {
            assert_eq!(ask("alone.js", pre, 100 * 1024).0, 404, "{pre:?}");
        }
    }

    /// B-948: ディレクトリの索引のファイルも、兄弟を同じ仕事の中で探す
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b948_h3_an_index_file_is_answered_with_its_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let data = vec![b'd'; 100 * 1024];
        let br = vec![b'b'; 90 * 1024];
        for dir in ["alone", "site"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
            std::fs::write(tmp.path().join(dir).join("index.html"), &data).unwrap();
        }
        std::fs::write(tmp.path().join("site/index.html.br"), &br).unwrap();
        let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
        let br_ok = [("accept-encoding", "br")];
        for (path, exhausted, encoded, want) in [
            ("site/", false, true, Sent::Whole(br.clone())),
            ("site/", true, true, Sent::File(0, 90 * 1024)),
            ("alone/", false, false, Sent::Whole(data.clone())),
            ("alone/", true, false, Sent::File(0, 100 * 1024)),
        ] {
            let setup = Setup {
                exhausted,
                ..Default::default()
            };
            let (status, headers, sent, cost) =
                get_with(&slot, "GET", path, &br_ok, &["br"], setup);
            assert_eq!(status, 200, "{path}");
            let has = |name: &[u8]| headers.iter().any(|(n, _)| &n[..] == name);
            assert_eq!(has(b"content-encoding"), encoded, "{path}");
            assert!(has(b"vary"), "{path}");
            assert!(sent == want, "{path}: the body was sent another way");
            // ディレクトリで 1 回、索引で 1 回まで
            #[cfg(feature = "cache")]
            assert!(exhausted || cost.hops <= 2, "{path}: {cost:?}");
            let _ = cost;
        }
    }
}
