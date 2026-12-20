//! メッシュの HTTP/2（F-219）。下流のフレーム処理は `proxy.rs` の HTTP/2 の駆動部（F-116 の
//! アクターモデル）をそのまま使い、per-stream の処理だけをメッシュのもの（[`MeshH2Service`]）に差し替える。
//!
//! - 要求本文は常にストリーミング（gRPC の双方向ストリームを全二重で中継する）。
//! - 上流が HTTP/2 なら多重化接続のストリームで、HTTP/1.1 なら要求を HTTP/1.1 に直して送る。

use super::httpcore::ResponseFlag;
use super::l7::{self, ConnCtx, Decision, Forward, LocalReply, ReqView};
use super::upstream::{self, Alpn};
use crate::http2::upstream_mux::UpResp;
use crate::proxy::{H2RequestCtx, H2RespMsg, H2Service};
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
use crate::stream_channel::{Notify, Receiver, Sender};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use std::future::{poll_fn, Future};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

pub struct MeshH2Service {
    pub ctx: std::cell::RefCell<Arc<ConnCtx>>,
}

impl H2Service for MeshH2Service {
    fn streaming_plan<S>(
        &self,
        _conn: &crate::http2::Http2Connection<S>,
        _stream_id: u32,
        _client_ip: &str,
        _client_socket_addr: std::net::SocketAddr,
    ) -> crate::proxy::H2StreamPlan
    where
        S: AsyncReadRent + AsyncWriteRentExt + Unpin,
    {
        crate::proxy::H2StreamPlan {
            streaming: Some(0),
            body_timeout_secs: 0,
            // メッシュは要求のタスクが自分のルーティングで上流を決める
            route: None,
            denied: None,
        }
    }

    fn spawn(
        &self,
        ctx: H2RequestCtx,
        req_rx: Option<Receiver<Bytes>>,
        resp_tx: Sender<H2RespMsg>,
        notify: Notify,
    ) {
        // LDS の更新で設定が変わっていれば選び直す（HTTP でなくなったら古い設定のまま。接続は GOAWAY されない）
        let refreshed = self.ctx.borrow().refreshed();
        if let Some(r) = refreshed {
            *self.ctx.borrow_mut() = r;
        }
        let c = self.ctx.borrow().clone();
        // B-314: ストリームの処理の panic はそのストリームだけで止める
        crate::system::spawn_with_panic_catch(async move {
            task(c, ctx, req_rx, &resp_tx, &notify).await;
            drop(resp_tx);
            notify.notify();
        });
    }
}

/// 下流の HTTP/2 接続（h2c・TLS の h2）を処理する。
pub async fn serve<S>(io: S, initial: Vec<u8>, ctx: Arc<ConnCtx>)
where
    S: AsyncReadRent
        + AsyncWriteRentExt
        + crate::runtime::handle::AsRawFd
        + crate::runtime::io::BufferedReadState
        + Unpin
        + 'static,
{
    let settings = crate::config::CURRENT_CONFIG
        .load()
        .http2_config
        .to_http2_settings();
    let mut conn = crate::http2::Http2Connection::new_with_initial_buffer(io, settings, initial);
    if let Err(e) = conn.handshake().await {
        ftlog::debug!("[mesh] h2 handshake: {}", e);
        return;
    }
    let mut metric = crate::metrics::ActiveConnectionMetric::new(false);
    let svc = MeshH2Service {
        ctx: std::cell::RefCell::new(ctx.clone()),
    };
    let ip = ctx.peer.ip().to_string();
    let client = crate::proxy::H2ClientConn::new(&ip, ctx.peer, conn.raw_fd());
    if let Err(e) = crate::proxy::handle_http2_requests_with(
        &mut conn,
        client.client(),
        &mut metric,
        None,
        &svc,
    )
    .await
    {
        ftlog::debug!("[mesh] h2 connection: {}", e);
    }
}

async fn send(tx: &Sender<H2RespMsg>, notify: &Notify, msg: H2RespMsg) -> bool {
    let r = tx.send(msg).await.is_ok();
    notify.notify();
    r
}

/// CONNECT を終端して中身を内部リスナーへ渡す（ambient の waypoint の HBONE。F-224）。
async fn connect_terminate(
    c: &Arc<ConnCtx>,
    f: &Forward,
    authority: &[u8],
    req_rx: Option<Receiver<Bytes>>,
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
) {
    let reply = |status: u16| H2RespMsg::Head {
        status,
        headers: Vec::new(),
        end_stream: true,
    };
    let Some(dst) = super::hbone::parse_authority(authority) else {
        send(tx, notify, reply(400)).await;
        return;
    };
    // 終端先のクラスタのエンドポイントは内部リスナー（`main_internal`）
    let lst = f
        .cluster
        .endpoints
        .load()
        .endpoints
        .iter()
        .find_map(|e| e.internal.clone())
        .and_then(|name| {
            super::state::state()
                .listeners
                .load()
                .internal
                .get(&*name)
                .cloned()
        });
    let Some(lst) = lst else {
        ftlog::debug!(
            "[mesh] CONNECT {}: no internal listener behind {}",
            dst,
            f.cluster.name
        );
        send(tx, notify, reply(503)).await;
        return;
    };
    if !send(
        tx,
        notify,
        H2RespMsg::Head {
            status: 200,
            headers: Vec::new(),
            end_stream: false,
        },
    )
    .await
    {
        return;
    }
    let inherited = super::server::Inherited {
        principal: c.peer_principal.clone(),
        cert_hash: c.peer_cert_hash.clone(),
        dns: c.peer_dns.clone(),
    };
    super::hbone::terminate(lst, c.peer, dst, inherited, req_rx, notify.clone(), |b| {
        send(tx, notify, H2RespMsg::Body(b))
    })
    .await;
}

async fn local(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    lr: &LocalReply,
    is_grpc: bool,
    hcm: &super::model::HttpCm,
) {
    #[cfg(feature = "wasm")]
    if lr.complete_headers {
        return local_complete(tx, notify, lr, is_grpc, hcm).await;
    }
    let mut headers = lr.headers.clone();
    if hcm.linkerd {
        headers.push((
            Bytes::from_static(b"l5d-proxy-error"),
            Bytes::from_static(super::httpcore::reason(lr.status).as_bytes()),
        ));
    } else {
        headers.push((Bytes::from_static(b"server"), hcm.server_name.clone()));
    }
    if is_grpc && lr.grpc_status.is_some() {
        headers.push((
            Bytes::from_static(b"content-type"),
            Bytes::from_static(b"application/grpc"),
        ));
        let mut it = itoa::Buffer::new();
        headers.push((
            Bytes::from_static(b"grpc-status"),
            Bytes::copy_from_slice(it.format(lr.grpc_status.unwrap_or(2)).as_bytes()),
        ));
        if !lr.body.is_empty() {
            headers.push((Bytes::from_static(b"grpc-message"), lr.body.clone()));
        }
        // Trailers-Only（HEADERS に END_STREAM）
        send(
            tx,
            notify,
            H2RespMsg::Head {
                status: 200,
                headers,
                end_stream: true,
            },
        )
        .await;
        return;
    }
    if !lr.body.is_empty() {
        headers.push((
            Bytes::from_static(b"content-type"),
            Bytes::from_static(b"text/plain"),
        ));
    }
    let mut it = itoa::Buffer::new();
    headers.push((
        Bytes::from_static(b"content-length"),
        Bytes::copy_from_slice(it.format(lr.body.len()).as_bytes()),
    ));
    let empty = lr.body.is_empty();
    if send(
        tx,
        notify,
        H2RespMsg::Head {
            status: lr.status,
            headers,
            end_stream: empty,
        },
    )
    .await
        && !empty
    {
        send(tx, notify, H2RespMsg::Body(lr.body.clone())).await;
    }
}

/// Wasm のフィルタの応答ヘッダの段を通したローカル応答（`complete_headers`。B-646）を送る。ヘッダはフィルタが残したものを
/// そのまま使い（`content-length`・`content-type`・gRPC の `grpc-status` 等を足さない）、`server` は転送した応答と同じく
/// メッシュのものに置き換える（[`l7::downstream_response_headers`]。Linkerd は置き換えずに `l5d-proxy-error` を 1 つ付ける）。
/// `date` は転送した応答と同じく足さない
#[cfg(feature = "wasm")]
async fn local_complete(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    lr: &LocalReply,
    is_grpc: bool,
    hcm: &super::model::HttpCm,
) {
    let mut headers = lr.headers.clone();
    if hcm.linkerd {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case(b"l5d-proxy-error"));
        headers.push((
            Bytes::from_static(b"l5d-proxy-error"),
            Bytes::from_static(super::httpcore::reason(lr.status).as_bytes()),
        ));
    } else {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case(b"server"));
        headers.push((Bytes::from_static(b"server"), hcm.server_name.clone()));
    }
    // gRPC の形は Trailers-Only（HEADERS に END_STREAM。本文は送らない）
    let grpc = is_grpc && lr.grpc_status.is_some();
    let empty = grpc || lr.body.is_empty();
    if send(
        tx,
        notify,
        H2RespMsg::Head {
            status: if grpc { 200 } else { lr.status },
            headers,
            end_stream: empty,
        },
    )
    .await
        && !empty
    {
        send(tx, notify, H2RespMsg::Body(lr.body.clone())).await;
    }
}

/// 転送の段でメッシュが作るローカル応答。要求の段を通った Wasm のフィルタの応答ヘッダの段に通してから送り（B-646。
/// Envoy と同じくローカル応答もフィルタの並びを通る）、送ったステータスを返す（フィルタがローカル応答で替えたらその値）
async fn local_after_filters(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    f: &Forward,
    lr: LocalReply,
    is_grpc: bool,
    hcm: &super::model::HttpCm,
) -> u16 {
    let lr = f.local_reply(lr, is_grpc).await;
    local(tx, notify, &lr, is_grpc, hcm).await;
    lr.status
}

async fn task(
    c: Arc<ConnCtx>,
    mut rq: H2RequestCtx,
    req_rx: Option<Receiver<Bytes>>,
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
) {
    super::stats::DOWNSTREAM_RQ_TOTAL.fetch_add(1, Ordering::Relaxed);
    let start = Instant::now();
    let start_sys = if c.hcm.access_logs.is_empty() {
        std::time::UNIX_EPOCH
    } else {
        std::time::SystemTime::now()
    };
    let mut scheme = Bytes::from_static(b"http");
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(rq.headers.len() + 8);
    for h in &rq.headers {
        if h.name.as_ref() == b":scheme" {
            scheme = h.value.clone();
            continue;
        }
        if h.name.starts_with(b":") {
            continue;
        }
        headers.push((h.name.clone(), h.value.clone()));
    }
    let filtered = l7::request_filters(
        &c,
        &mut l7::ReqParts {
            method: &mut rq.method,
            path: &mut rq.path,
            authority: &mut rq.authority,
            headers: &mut headers,
            scheme: &scheme,
            eos: req_rx.is_none() && rq.body.is_empty(),
        },
    )
    .await;
    let view = ReqView {
        method: &rq.method,
        path: &rq.path,
        authority: &rq.authority,
        headers: &headers,
        scheme: &scheme,
    };
    let is_grpc = view.is_grpc();
    let req_len = headers
        .iter()
        .find(|(k, _)| k.as_ref() == b"content-length")
        .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok())
        .unwrap_or(rq.body.len() as u64);
    let decision = match filtered {
        // 要求の段を通った Wasm のフィルタは、ルートを選んだ後のローカル応答も応答ヘッダの段で見る（B-646）
        Ok((jwt, mut ran)) => match l7::decide(&c, &view, jwt, &mut ran) {
            Decision::Local(lr) => {
                Decision::Local(l7::local_reply_filters(&ran, lr, is_grpc).await)
            }
            d => d,
        },
        Err(lr) => Decision::Local(lr),
    };
    match decision {
        Decision::Local(lr) => {
            local(tx, notify, &lr, is_grpc, &c.hcm).await;
            let labels = c.labels(None, None, is_grpc);
            if c.stats {
                super::stats::record_request(
                    &labels,
                    lr.status,
                    lr.grpc_status,
                    lr.flag,
                    start.elapsed().as_secs_f64() * 1000.0,
                    req_len,
                    lr.body.len() as u64,
                );
            }
            l7::access_log(
                &c,
                &view,
                start_sys,
                "HTTP/2",
                lr.status,
                lr.flag,
                req_len,
                lr.body.len() as u64,
                start.elapsed().as_millis() as u64,
                None,
                None,
                "",
                None,
            );
        }
        Decision::Forward(f) if f.action.connect_terminate && rq.method.as_ref() == b"CONNECT" => {
            connect_terminate(&c, &f, &rq.authority, req_rx, tx, notify).await;
        }
        Decision::Forward(f) => {
            if let Some(d) = f.delay {
                crate::runtime::time::sleep(d).await;
            }
            let origin = view.header("origin");
            let o = forward(
                &c,
                &f,
                &rq,
                &headers,
                rq.body.clone(),
                req_rx,
                tx,
                notify,
                is_grpc,
                origin.as_ref(),
            )
            .await;
            let mut labels = c.labels(o.peer.clone(), o.svc.clone(), is_grpc);
            if c.direction != super::model::Direction::Inbound {
                labels.peer_principal = o.up_principal.clone();
            }
            if c.stats {
                super::stats::record_request(
                    &labels,
                    o.status,
                    o.grpc,
                    o.flag,
                    start.elapsed().as_secs_f64() * 1000.0,
                    o.req_bytes.max(req_len),
                    o.resp_bytes,
                );
            }
            l7::access_log(
                &c,
                &view,
                start_sys,
                "HTTP/2",
                o.status,
                o.flag,
                o.req_bytes.max(req_len),
                o.resp_bytes,
                start.elapsed().as_millis() as u64,
                o.upstream,
                o.cluster.as_deref(),
                &f.route().name,
                o.upstream_ms,
            );
            l7::finish_span(&c, &f, &view, o.status, o.cluster.as_deref());
            #[cfg(feature = "mesh-linkerd")]
            if c.hcm.linkerd {
                super::linkerd::metrics::record_http(
                    &c,
                    &super::linkerd::metrics::HttpDone {
                        view: &view,
                        upstream: o.upstream,
                        status: o.status,
                        grpc: o.grpc,
                        latency: start.elapsed(),
                        resp_bytes: o.resp_bytes,
                        ep_labels: o.ep_labels.as_deref(),
                        server_id: o.server_id.as_deref(),
                    },
                );
            }
        }
    }
}

pub(crate) struct Outcome {
    pub status: u16,
    pub grpc: Option<u32>,
    pub flag: ResponseFlag,
    pub req_bytes: u64,
    pub resp_bytes: u64,
    pub peer: Option<Arc<super::peer::Workload>>,
    pub svc: Option<Arc<super::stats::ServiceLabels>>,
    /// アクセスログ用（上流のアドレス・クラスタ・上流の所要時間）
    pub upstream: Option<std::net::SocketAddr>,
    pub cluster: Option<Arc<super::model::ClusterCfg>>,
    pub upstream_ms: Option<u64>,
    /// 選んだエンドポイントの観測のラベルと相手の ID（Linkerd のメトリクス）
    pub ep_labels: Option<Arc<str>>,
    pub server_id: Option<Arc<str>>,
    /// 上流の ID（outbound の destination_principal）
    pub up_principal: Option<Arc<str>>,
}

fn grpc_status_of(h: &[(Bytes, Bytes)]) -> Option<u32> {
    h.iter()
        .find(|(k, _)| k.as_ref() == b"grpc-status")
        .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok())
}

#[allow(clippy::too_many_arguments)]
async fn forward(
    c: &ConnCtx,
    f: &Forward,
    rq: &H2RequestCtx,
    headers: &[(Bytes, Bytes)],
    first_body: Bytes,
    mut req_rx: Option<Receiver<Bytes>>,
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    is_grpc: bool,
    origin: Option<&Bytes>,
) -> Outcome {
    let svc = f
        .cluster
        .cfg
        .load()
        .as_ref()
        .as_ref()
        .and_then(|cc| cc.svc_labels.clone());
    let mut out = Outcome {
        status: 0,
        grpc: None,
        flag: ResponseFlag::None,
        req_bytes: first_body.len() as u64,
        resp_bytes: 0,
        peer: None,
        svc,
        upstream: None,
        cluster: None,
        upstream_ms: None,
        ep_labels: None,
        server_id: None,
        up_principal: None,
    };
    let retry = f.action.retry.clone().or_else(|| f.vhost().retry.clone());
    let max_attempts = 1 + retry.as_ref().map_or(0, |r| r.num_retries);
    let new_path = l7::rewritten_path(f, &rq.path);
    let path: &[u8] = new_path.as_deref().unwrap_or(&rq.path);
    let authority: Bytes = f
        .action
        .host_rewrite
        .clone()
        .unwrap_or_else(|| rq.authority.clone());
    let deadline = f.action.timeout.map(|t| Instant::now() + t);
    let mut tried = Vec::new();
    let mut attempt = 0;
    loop {
        attempt += 1;
        // 本文がまだ届いている（チャネル）なら、上流へ流し始めた後はリトライできない
        let replayable = req_rx.is_none();
        let picked = match upstream::pick(&f.cluster, c.orig_dst, f.hash, &tried) {
            // B-375: auto_sni のクラスタは上流へ送る Host を TLS の名前にする
            Ok(p) => p.with_request_host(&authority),
            Err(flag) => {
                out.status = 503;
                out.flag = flag;
                let mut lr = LocalReply::new(503, flag);
                if is_grpc {
                    lr.grpc_status = Some(14);
                }
                out.status = local_after_filters(tx, notify, f, lr, is_grpc, &c.hcm).await;
                return out;
            }
        };
        out.upstream = Some(picked.addr);
        out.ep_labels = picked.endpoint().and_then(|e| e.metric_labels.clone());
        out.server_id = picked
            .tls
            .as_ref()
            .filter(|t| t.mesh_mtls && t.transport.is_some())
            .map(|t| Arc::<str>::from(t.sni.as_str()));
        out.up_principal = picked
            .tls
            .as_ref()
            .filter(|t| t.mesh_mtls)
            .and_then(|t| t.principal.clone());
        out.cluster = Some(picked.cfg.clone());
        let (req_headers, peer_req) =
            l7::upstream_request_headers(c, f, headers, attempt, false, false);
        // Linkerd の inbound: 相手のプロキシが HTTP/1.1 から昇格させた要求（`l5d-orig-proto`）はアプリへ HTTP/1.1 で
        let up_h2 = l7::upstream_is_h2(&picked.cfg, true)
            && !(c.hcm.linkerd
                && headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case(b"l5d-orig-proto")));
        let _admission = match upstream::admit(&f.cluster, &picked.cfg, up_h2) {
            Ok(a) => a,
            Err(flag) => {
                out.status = 503;
                out.flag = flag;
                let mut lr = LocalReply::new(503, flag);
                if is_grpc {
                    lr.grpc_status = Some(14);
                }
                out.status = local_after_filters(tx, notify, f, lr, is_grpc, &c.hcm).await;
                return out;
            }
        };
        if attempt == 1 && !f.action.mirrors.is_empty() && req_rx.is_none() {
            super::mirror::spawn_h1(
                f,
                c,
                &rq.method,
                path,
                &authority,
                headers,
                first_body.clone(),
                false,
            );
        }
        if !up_h2 {
            return to_h1(
                c,
                f,
                &picked,
                &rq.method,
                path,
                &authority,
                req_headers,
                peer_req,
                first_body,
                req_rx,
                tx,
                notify,
                is_grpc,
                out,
                origin,
            )
            .await;
        }
        picked.begin();
        let started = Instant::now();
        let mux = match upstream::h2_mux(&picked).await {
            Ok(m) => m,
            Err(e) => {
                picked.end(false, true);
                tried.push(picked.addr);
                ftlog::debug!("[mesh] h2 connect to {} failed: {}", picked.addr, e);
                if attempt < max_attempts
                    && retry
                        .as_ref()
                        .is_some_and(|r| r.on_connect_failure || r.on_reset_before_request)
                {
                    continue;
                }
                out.status = 503;
                out.flag = ResponseFlag::UpstreamConnectFailure;
                out.peer = l7::peer_workload(c, peer_req, None, picked.endpoint());
                let mut lr = LocalReply::new(503, out.flag);
                if is_grpc {
                    lr.grpc_status = Some(14);
                }
                out.status = local_after_filters(tx, notify, f, lr, is_grpc, &c.hcm).await;
                return out;
            }
        };
        let no_body = req_rx.is_none() && first_body.is_empty();
        let Some(mut st) = mux.open(
            &rq.method,
            path,
            &authority,
            req_headers.iter().map(|(k, v)| (k.as_ref(), v.as_ref())),
            no_body,
        ) else {
            picked.end(false, true);
            tried.push(picked.addr);
            if attempt < max_attempts {
                continue;
            }
            out.status = 503;
            out.flag = ResponseFlag::UpstreamConnectFailure;
            out.status = local_after_filters(
                tx,
                notify,
                f,
                LocalReply::new(503, out.flag),
                is_grpc,
                &c.hcm,
            )
            .await;
            return out;
        };
        if !first_body.is_empty() {
            if let Some(t) = &st.req_tx {
                let _ = t.send(first_body.clone()).await;
            }
        }
        if req_rx.is_none() {
            st.finish_request();
        }
        // 要求本文（チャネル）と応答を同時に流す
        let mut head_sent = false;
        // 上流の応答の代わりに送ったステータス（メッシュのローカル応答・プラグインの応答をフィルタが替えた値）。`out.status` は
        // `picked.end` までは上流の結果（上流のステータスか、メッシュが作った 503）のままにして外れ値検出に数え、その後で
        // これにする（B-646。Envoy の外れ値検出はフィルタが替える前の上流の結果を見る）
        let mut replied: Option<u16> = None;
        let mut retry_now = false;
        let mut done = false;
        while !done {
            let wait_left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            if wait_left == Some(Duration::ZERO) && !head_sent {
                out.status = 504;
                out.flag = ResponseFlag::UpstreamTimeout;
                let mut lr = LocalReply::new(504, out.flag);
                if is_grpc {
                    lr.grpc_status = Some(4);
                }
                out.status = local_after_filters(tx, notify, f, lr, is_grpc, &c.hcm).await;
                picked.end(false, true);
                return out;
            }
            enum Ev {
                Req(Option<Bytes>),
                Resp(Option<UpResp>),
                Timeout,
            }
            let ev = {
                let resp = st.resp_rx.recv();
                let mut resp = std::pin::pin!(resp);
                let reqf = async {
                    match &req_rx {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let mut reqf = std::pin::pin!(reqf);
                let sleep =
                    crate::runtime::time::sleep(wait_left.unwrap_or(Duration::from_secs(3600)));
                let mut sleep = std::pin::pin!(sleep);
                poll_fn(|cx| {
                    if let Poll::Ready(v) = resp.as_mut().poll(cx) {
                        return Poll::Ready(Ev::Resp(v));
                    }
                    if req_rx.is_some() {
                        if let Poll::Ready(v) = reqf.as_mut().poll(cx) {
                            return Poll::Ready(Ev::Req(v));
                        }
                    }
                    if wait_left.is_some() && sleep.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(Ev::Timeout);
                    }
                    Poll::Pending
                })
                .await
            };
            match ev {
                Ev::Timeout => continue,
                Ev::Req(Some(chunk)) => {
                    // 消費したら駆動部を起こして受信ウィンドウを補充させる（B-123 と同じ。起こさないと
                    // 64KB を超える本文が WINDOW_UPDATE を待って止まる）
                    notify.notify();
                    out.req_bytes += chunk.len() as u64;
                    if let Some(t) = &st.req_tx {
                        let _ = t.send(chunk).await;
                    }
                }
                Ev::Req(None) => {
                    req_rx = None;
                    st.finish_request();
                }
                Ev::Resp(Some(UpResp::Head {
                    status,
                    mut headers,
                })) => {
                    let grpc = grpc_status_of(&headers);
                    if !head_sent
                        && attempt < max_attempts
                        && replayable
                        && retry
                            .as_ref()
                            .is_some_and(|r| l7::retry_on_status(r, status, grpc))
                    {
                        picked.end(status >= 500, matches!(status, 502..=504));
                        tried.push(picked.addr);
                        retry_now = true;
                        break;
                    }
                    let ums = started.elapsed().as_millis() as u64;
                    out.upstream_ms = Some(ums);
                    if let Err(lr) = f.response_filters(status, &mut headers).await {
                        // Wasm のローカル応答（B-300）。上流のストリームはここで捨てる。外れ値検出は上流のステータスで数える
                        out.status = status;
                        replied = Some(lr.status);
                        local(tx, notify, &lr, is_grpc, &c.hcm).await;
                        head_sent = true;
                        done = true;
                        continue;
                    }
                    let peer_resp = l7::downstream_response_headers(
                        c,
                        Some(f),
                        &mut headers,
                        Some(ums),
                        origin,
                    );
                    out.peer = l7::peer_workload(c, peer_req.clone(), peer_resp, picked.endpoint());
                    out.status = status;
                    if grpc.is_some() {
                        out.grpc = grpc;
                    }
                    // Trailers-Only（grpc-status が HEADERS にある）なら END_STREAM
                    let end = grpc.is_some() && is_grpc;
                    if !send(
                        tx,
                        notify,
                        H2RespMsg::Head {
                            status,
                            headers,
                            end_stream: end,
                        },
                    )
                    .await
                    {
                        out.flag = ResponseFlag::DownstreamConnectionTermination;
                        done = true;
                    }
                    head_sent = true;
                    if end {
                        done = true;
                    }
                }
                Ev::Resp(Some(UpResp::Data(d))) => {
                    out.resp_bytes += d.len() as u64;
                    if !send(tx, notify, H2RespMsg::Body(d)).await {
                        out.flag = ResponseFlag::DownstreamConnectionTermination;
                        done = true;
                    }
                }
                Ev::Resp(Some(UpResp::Trailers(t))) => {
                    out.grpc = grpc_status_of(&t).or(out.grpc);
                    send(tx, notify, H2RespMsg::Trailers(t)).await;
                    done = true;
                }
                Ev::Resp(Some(UpResp::Reset { retryable })) => {
                    if !head_sent && retryable && attempt < max_attempts && replayable {
                        picked.end(false, true);
                        tried.push(picked.addr);
                        retry_now = true;
                        break;
                    }
                    if !head_sent {
                        out.status = 503;
                        out.flag = ResponseFlag::UpstreamConnectionTermination;
                        let mut lr = LocalReply::new(503, out.flag);
                        if is_grpc {
                            lr.grpc_status = Some(14);
                        }
                        replied =
                            Some(local_after_filters(tx, notify, f, lr, is_grpc, &c.hcm).await);
                    } else {
                        out.flag = ResponseFlag::UpstreamConnectionTermination;
                        send(tx, notify, H2RespMsg::Reset(0x2)).await;
                    }
                    done = true;
                }
                Ev::Resp(None) => {
                    if !head_sent {
                        out.status = 503;
                        out.flag = ResponseFlag::UpstreamConnectionTermination;
                        replied = Some(
                            local_after_filters(
                                tx,
                                notify,
                                f,
                                LocalReply::new(503, out.flag),
                                is_grpc,
                                &c.hcm,
                            )
                            .await,
                        );
                    }
                    done = true;
                }
            }
        }
        if retry_now {
            continue;
        }
        picked.end(out.status >= 500, matches!(out.status, 502..=504));
        if let Some(s) = replied {
            out.status = s;
        }
        return out;
    }
}

/// HTTP/2 の下流 → HTTP/1.1 の上流。
#[allow(clippy::too_many_arguments)]
async fn to_h1(
    c: &ConnCtx,
    f: &Forward,
    picked: &upstream::Picked,
    method: &Bytes,
    path: &[u8],
    authority: &Bytes,
    req_headers: Vec<(Bytes, Bytes)>,
    peer_req: Option<Arc<super::peer::Workload>>,
    first_body: Bytes,
    req_rx: Option<Receiver<Bytes>>,
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    is_grpc: bool,
    mut out: Outcome,
    origin: Option<&Bytes>,
) -> Outcome {
    picked.begin();
    let started = Instant::now();
    let (mut up, uses) = match upstream::h1_take(picked) {
        Some(x) => x,
        None => match upstream::connect(picked, Alpn::H1).await {
            Ok(u) => (u, 0),
            Err(_) => {
                picked.end(false, true);
                out.status = 503;
                out.flag = ResponseFlag::UpstreamConnectFailure;
                out.status = local_after_filters(
                    tx,
                    notify,
                    f,
                    LocalReply::new(503, out.flag),
                    is_grpc,
                    &c.hcm,
                )
                .await;
                return out;
            }
        },
    };
    // B-315: content-length が複数あるときは、すべてが同じ正しい値でなければ不正とする。以前は最初の 1 つだけを
    // 確かめて全部を HTTP/1.1 の上流へ書き、上流が 2 つ目を使うと本文の切れ目が食い違っていた（F26）
    let mut declared_len: Option<Option<u64>> = None;
    for (_, v) in req_headers
        .iter()
        .filter(|(k, _)| k.as_ref() == b"content-length")
    {
        let n = crate::http_utils::parse_content_length(v);
        declared_len = match declared_len {
            None => Some(n),
            Some(prev) if prev == n => Some(prev),
            Some(_) => Some(None),
        };
    }
    let has_len = declared_len.is_some();
    // F-236（F1）: 宣言された content-length と本文が合わない要求は malformed（RFC 9113 §8.1.1）。そのまま
    // HTTP/1.1 の上流へ送ると、足りない分を次の要求（プールの接続）で埋められて密輸になる
    if let Some(d) = declared_len {
        if d.is_none() || (req_rx.is_none() && d != Some(first_body.len() as u64)) {
            picked.end(false, false);
            out.status = 400;
            out.status = local_after_filters(
                tx,
                notify,
                f,
                LocalReply::new(400, ResponseFlag::None),
                is_grpc,
                &c.hcm,
            )
            .await;
            return out;
        }
    }
    let streaming = req_rx.is_some() && !has_len;
    let mut head = BytesMut::with_capacity(512);
    head.put_slice(method);
    head.put_u8(b' ');
    head.put_slice(path);
    head.put_slice(b" HTTP/1.1\r\nhost: ");
    head.put_slice(authority);
    head.put_slice(b"\r\n");
    for (k, v) in &req_headers {
        if k.as_ref() == b"host" || k.as_ref() == b"te" {
            continue;
        }
        head.put_slice(k);
        head.put_slice(b": ");
        head.put_slice(v);
        head.put_slice(b"\r\n");
    }
    if streaming {
        head.put_slice(b"transfer-encoding: chunked\r\n");
    } else if !has_len && req_rx.is_none() && !first_body.is_empty() {
        let mut it = itoa::Buffer::new();
        head.put_slice(b"content-length: ");
        head.put_slice(it.format(first_body.len()).as_bytes());
        head.put_slice(b"\r\n");
    } else if !has_len && req_rx.is_none() && matches!(method.as_ref(), b"POST" | b"PUT" | b"PATCH")
    {
        // 本文の無い POST・PUT・PATCH は content-length: 0 を付ける（hyper = linkerd2-proxy・Envoy と同じ。
        // 付けないと WEBrick 等は 411 を返す）
        head.put_slice(b"content-length: 0\r\n");
    }
    head.put_slice(b"\r\n");
    let write_chunk = |b: Bytes| -> Bytes {
        if streaming {
            let mut c = BytesMut::with_capacity(b.len() + 16);
            c.put_slice(format!("{:x}\r\n", b.len()).as_bytes());
            c.put_slice(&b);
            c.put_slice(b"\r\n");
            c.freeze()
        } else {
            b
        }
    };
    let mut body_total = first_body.len() as u64;
    let ok = async {
        up.write_all(head.freeze()).await.0?;
        if !first_body.is_empty() {
            up.write_all(write_chunk(first_body.clone())).await.0?;
        }
        if let Some(rx) = &req_rx {
            while let Some(b) = rx.recv().await {
                notify.notify();
                out.req_bytes += b.len() as u64;
                body_total += b.len() as u64;
                if matches!(declared_len, Some(Some(d)) if body_total > d) {
                    return Err(std::io::Error::other(
                        "request body longer than content-length",
                    ));
                }
                if !b.is_empty() {
                    up.write_all(write_chunk(b)).await.0?;
                }
            }
            if streaming {
                up.write_all(Bytes::from_static(b"0\r\n\r\n")).await.0?;
            }
        }
        Ok::<(), std::io::Error>(())
    }
    .await;
    // 宣言より短い・長い本文: 上流の接続は捨てる（プールへ返さない）、クライアントへは 400
    if matches!(declared_len, Some(Some(d)) if body_total != d) {
        drop(up);
        picked.end(false, false);
        out.status = 400;
        out.status = local_after_filters(
            tx,
            notify,
            f,
            LocalReply::new(400, ResponseFlag::None),
            is_grpc,
            &c.hcm,
        )
        .await;
        return out;
    }
    if ok.is_err() {
        picked.end(false, true);
        out.status = 503;
        out.flag = ResponseFlag::UpstreamConnectionTermination;
        out.status = local_after_filters(
            tx,
            notify,
            f,
            LocalReply::new(503, out.flag),
            is_grpc,
            &c.hcm,
        )
        .await;
        return out;
    }
    // 応答
    let mut rbuf = BytesMut::with_capacity(16 * 1024);
    let head = loop {
        if let Some(i) = memchr::memmem::find(&rbuf, b"\r\n\r\n") {
            break rbuf.split_to(i + 4).freeze();
        }
        // B-392: 応答のヘッダは HTTP/1.1 の中継と同じ大きさまで（終わらないヘッダを溜め続けない）
        if rbuf.len() > super::http1::MAX_HEAD_BYTES {
            picked.end(false, true);
            out.status = 502;
            out.status = local_after_filters(
                tx,
                notify,
                f,
                LocalReply::new(502, ResponseFlag::None),
                is_grpc,
                &c.hcm,
            )
            .await;
            return out;
        }
        let b: Vec<u8> = Vec::with_capacity(16 * 1024);
        let (r, b) = up.read(b).await;
        match r {
            Ok(n) if n > 0 => rbuf.extend_from_slice(&b[..n]),
            _ => {
                picked.end(false, true);
                out.status = 503;
                out.flag = ResponseFlag::UpstreamConnectionTermination;
                out.status = local_after_filters(
                    tx,
                    notify,
                    f,
                    LocalReply::new(503, out.flag),
                    is_grpc,
                    &c.hcm,
                )
                .await;
                return out;
            }
        }
    };
    let mut hb = [httparse::EMPTY_HEADER; 100];
    let mut resp = httparse::Response::new(&mut hb);
    if !matches!(resp.parse(&head), Ok(httparse::Status::Complete(_))) {
        picked.end(false, true);
        out.status = 502;
        out.status = local_after_filters(
            tx,
            notify,
            f,
            LocalReply::new(502, ResponseFlag::None),
            is_grpc,
            &c.hcm,
        )
        .await;
        return out;
    }
    let status = resp.code.unwrap_or(502);
    let mut headers = Vec::with_capacity(resp.headers.len());
    let mut len: Option<u64> = None;
    let mut chunked = false;
    let mut keep = resp.version != Some(0);
    for h in resp.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        match name.as_str() {
            "content-length" => {
                len = std::str::from_utf8(h.value)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
            }
            "transfer-encoding" => {
                chunked = h
                    .value
                    .windows(7)
                    .any(|w| w.eq_ignore_ascii_case(b"chunked"))
            }
            "connection" => {
                if h.value.windows(5).any(|w| w.eq_ignore_ascii_case(b"close")) {
                    keep = false;
                }
                continue;
            }
            _ => {}
        }
        if super::httpcore::is_hop_by_hop(name.as_bytes()) {
            continue;
        }
        headers.push((Bytes::from(name), Bytes::copy_from_slice(h.value)));
    }
    let ums = started.elapsed().as_millis() as u64;
    out.upstream_ms = Some(ums);
    if let Err(lr) = f.response_filters(status, &mut headers).await {
        // Wasm のローカル応答（B-300）。上流の本文は読まないので上流の接続は戻さない。外れ値検出は上流のステータスで数える
        // （B-646。Envoy と同じ。以前は数えずに連続の 5xx を 0 に戻していた）
        picked.end(status >= 500, matches!(status, 502..=504));
        out.status = lr.status;
        local(tx, notify, &lr, is_grpc, &c.hcm).await;
        return out;
    }
    let peer_resp = l7::downstream_response_headers(c, Some(f), &mut headers, Some(ums), origin);
    // Linkerd の inbound で HTTP/1.1 に戻した要求の応答には元の版を付ける（相手のプロキシが外す）
    if c.hcm.linkerd && c.direction == super::model::Direction::Inbound {
        headers.push((
            Bytes::from_static(b"l5d-orig-proto"),
            Bytes::from_static(b"HTTP/1.1"),
        ));
    }
    out.peer = l7::peer_workload(c, peer_req, peer_resp, picked.endpoint());
    out.status = status;
    let no_body = method.as_ref() == b"HEAD" || status == 204 || status == 304 || len == Some(0);
    if !send(
        tx,
        notify,
        H2RespMsg::Head {
            status,
            headers,
            end_stream: no_body,
        },
    )
    .await
    {
        picked.end(false, false);
        return out;
    }
    if !no_body {
        // 本文（Content-Length / chunked / 接続が閉じるまで）
        let mut remaining = len;
        // B-392: chunked は厳格なデコーダで少しずつほどき、届いた中身から送る（以前は 1 つのチャンクが全部
        // 揃うまで溜めたので、巨大なサイズを宣言した上流の本文を際限なく抱えた）。不正な chunked は
        // ストリームのリセットにする（B-315）
        let mut dec = chunked.then(|| crate::http_utils::ChunkedDecoder::new_request(0));
        loop {
            if rbuf.is_empty() {
                if remaining == Some(0) {
                    break;
                }
                let b: Vec<u8> = Vec::with_capacity(16 * 1024);
                let (r, b) = up.read(b).await;
                match r {
                    Ok(n) if n > 0 => rbuf.extend_from_slice(&b[..n]),
                    _ => {
                        keep = false;
                        // 長さ・chunked で区切った本文が途中で切れたら、切り詰めを正常な終わりに見せない
                        if dec.is_some() || remaining.is_some() {
                            let _ = send(tx, notify, H2RespMsg::Reset(2)).await;
                        }
                        break;
                    }
                }
            }
            if let Some(dec) = dec.as_mut() {
                let span = dec.next_data_span(&rbuf);
                if span.limit_exceeded {
                    keep = false;
                    let _ = send(tx, notify, H2RespMsg::Reset(2)).await;
                    break;
                }
                if span.data_len == 0 {
                    rbuf.advance(span.consumed);
                } else {
                    rbuf.advance(span.data_start);
                    let data = rbuf.split_to(span.data_len).freeze();
                    out.resp_bytes += data.len() as u64;
                    if !send(tx, notify, H2RespMsg::Body(data)).await {
                        keep = false;
                        break;
                    }
                }
                if span.complete {
                    break;
                }
                continue;
            }
            let take = match remaining {
                Some(r) => (r as usize).min(rbuf.len()),
                None => rbuf.len(),
            };
            let data = rbuf.split_to(take).freeze();
            if let Some(r) = remaining.as_mut() {
                *r -= take as u64;
            }
            out.resp_bytes += data.len() as u64;
            if !send(tx, notify, H2RespMsg::Body(data)).await {
                keep = false;
                break;
            }
            if remaining == Some(0) {
                break;
            }
        }
    }
    picked.end(status >= 500, matches!(status, 502..=504));
    if keep && rbuf.is_empty() && (len.is_some() || chunked) {
        upstream::h1_put(picked, up, uses + 1);
    }
    out
}

#[cfg(all(test, feature = "wasm"))]
// 理由付き allow: 試験の前提（下流と上流のソケット）を同期の I/O で作る（データプレーンの外）
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::http2::upstream_mux::H2Mux;
    use crate::mesh::model::UpstreamProto;
    use crate::mesh::wasm::fixture::{self, values};

    fn rt(s: std::net::TcpStream) -> crate::runtime::tcp::TcpStream {
        use std::os::fd::IntoRawFd;
        s.set_nonblocking(true).unwrap();
        // SAFETY: 所有権を移す
        unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(s.into_raw_fd()) }
    }

    /// HTTP/2 の接続を 1 本張ってメッシュ（[`serve`]）へ要求を 1 つ送り、応答のステータス・ヘッダ・本文を返す。`grpc` なら
    /// gRPC の要求（`content-type: application/grpc`）。応答を読んだらクライアントの側を閉じ、メッシュの接続のタスクが
    /// 終わるのを待つ（残したまま試験のスレッドが終わると、epoll のビルドではスレッドローカルのエグゼキュータの破棄の中で
    /// 接続を捨て、先に破棄されたスレッドローカルの読み取りバッファの置き場を触って落ちる）
    async fn get(ctx: &Arc<ConnCtx>, grpc: bool) -> (u16, Vec<(Bytes, Bytes)>, Vec<u8>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let closer = c.try_clone().unwrap();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let (d, ctx) = (done.clone(), ctx.clone());
        crate::runtime::spawn(async move {
            serve(rt(s), Vec::new(), ctx).await;
            d.set(true);
        });
        let mux = H2Mux::start(rt(c), false, Duration::from_secs(60));
        let headers: &[(&[u8], &[u8])] = if grpc {
            &[(b"content-type", b"application/grpc")]
        } else {
            &[]
        };
        let st = mux
            .open(b"GET", b"/", b"svc", headers.iter().copied(), true)
            .expect("a stream");
        let mut head = None;
        let mut body = Vec::new();
        while let Some(r) = st.resp_rx.recv().await {
            match r {
                UpResp::Head { status, headers } => head = Some((status, headers)),
                UpResp::Data(d) => body.extend_from_slice(&d),
                UpResp::Trailers(_) => break,
                UpResp::Reset { .. } => panic!("the stream was reset"),
            }
        }
        let (status, headers) = head.expect("a response head");
        drop(st);
        let _ = closer.shutdown(std::net::Shutdown::Both);
        for _ in 0..2000 {
            if done.get() {
                break;
            }
            crate::runtime::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            done.get(),
            "the mesh connection ends after the client closes"
        );
        drop(mux);
        (status, headers, body)
    }

    /// B-646: フィルタが応答ヘッダの段で応答を 2xx に替えても、外れ値検出は上流の結果（応答の前に切れた HTTP/2 の上流の
    /// メッシュの 503・HTTP/1.1 の上流の 503）で数え、続けて 3 回で上流を外す（Envoy の外れ値検出はフィルタの前の上流の
    /// 結果を見る）。クライアントが受けるのはフィルタの 200
    #[test]
    fn filter_replacing_a_reply_still_counts_the_upstream_failure() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        for (proto, reply) in [
            (UpstreamProto::Http2, None),
            (UpstreamProto::Http1, Some(fixture::UPSTREAM_503)),
        ] {
            let m = fixture::mesh(
                fixture::REPLACE_WITH_200,
                Some(fixture::upstream(3, reply)),
                proto,
                3,
                None,
            );
            // `block_on` は `'static` の future を取るので、メッシュを渡して返してもらう
            let m = crate::runtime::block_on(async move {
                for i in 1..=3 {
                    assert!(!m.ejected(), "{proto:?}: ejected before failure {i}");
                    let (status, _, body) = get(&m.ctx, false).await;
                    assert_eq!((status, &body[..]), (200, &b"replaced"[..]), "{proto:?}");
                }
                m
            });
            assert!(m.ejected(), "{proto:?}: three upstream failures eject it");
        }
    }

    /// B-646: メッシュが作ったローカル応答（使える上流が無い 503）の応答ヘッダの段で、フィルタは書き手が足すヘッダ
    /// （`content-length`・`content-type`。gRPC の形なら `content-type`・`grpc-status`）を読め、置き換えた `content-type` は
    /// 1 つだけ出る。`server` は転送した応答と同じくメッシュのものに置き換わり、フィルタが置いた `date` はそのまま
    #[test]
    fn filter_sees_and_replaces_the_headers_of_a_mesh_reply() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        // 使える上流が無い 503（転送の段）と、フォルトの注入の 503（ルートを選ぶ段。gRPC の要求には grpc-status 14）
        let m = fixture::mesh(fixture::SEE_AND_SET, None, UpstreamProto::Http1, 5, None);
        let grpc = fixture::mesh(
            fixture::SEE_AND_SET,
            None,
            UpstreamProto::Http1,
            5,
            Some(503),
        );
        crate::runtime::block_on(async move {
            let (status, h, body) = get(&m.ctx, false).await;
            assert_eq!(status, 503);
            assert_eq!(body, b"no healthy upstream");
            let len = body.len().to_string();
            assert_eq!(values(&h, "x-seen-cl"), [len.as_bytes()]);
            assert_eq!(values(&h, "x-seen-ct"), [b"text/plain"]);
            assert_eq!(values(&h, "x-seen-grpc"), [b"-none-"]);
            assert_eq!(values(&h, "content-type"), [b"text/x-filter"]);
            assert_eq!(values(&h, "content-length"), [len.as_bytes()]);
            assert_eq!(values(&h, "server"), [b"veil-mesh"]);
            assert_eq!(values(&h, "date"), [fixture::FILTER_DATE.as_bytes()]);

            let (status, h, body) = get(&grpc.ctx, true).await;
            assert_eq!(status, 200);
            assert!(body.is_empty());
            assert_eq!(values(&h, "x-seen-grpc"), [b"14"]);
            assert_eq!(values(&h, "x-seen-ct"), [b"application/grpc"]);
            assert_eq!(values(&h, "x-seen-cl"), [b"-none-"]);
            assert_eq!(values(&h, "grpc-status"), [b"14"]);
            assert_eq!(values(&h, "content-type"), [b"text/x-filter"]);
            assert_eq!(values(&h, "server"), [b"veil-mesh"]);
        });
    }
}
