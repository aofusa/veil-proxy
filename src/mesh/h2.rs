//! メッシュの HTTP/2（F-219）。下流のフレーム処理は `proxy.rs` の HTTP/2 の駆動部（F-116 の
//! アクターモデル）をそのまま使い、per-stream の処理だけをメッシュのもの（[`MeshH2Service`]）に差し替える。
//!
//! - 要求本文は常にストリーミング（gRPC の双方向ストリームを全二重で中継する）。
//! - 上流が HTTP/2 なら多重化接続のストリームで、HTTP/1.1 なら要求を HTTP/1.1 に直して送る。

use super::httpcore::{LogError, ResponseFlag};
use super::l7::{self, ConnCtx, Decision, Forward, LocalReply, ReqView};
use super::limits::{Limits, Over};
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
        let c = self.ctx.borrow().clone();
        // B-314: ストリームの処理の panic はそのストリームだけで止める
        crate::system::spawn_with_panic_catch(async move {
            task(c, ctx, req_rx, &resp_tx, &notify).await;
            drop(resp_tx);
            notify.notify();
        });
    }

    /// 受け口の更新で設定が変わっていれば選び直す。HTTP でなくなっていれば、この接続ではもう受けない
    // B-1251・B-1156: 以前は、取り消された設定（認可・ルート）で、クライアントが接続を閉じるまで受け続けた
    #[inline]
    fn admit(&self) -> bool {
        let refreshed = self.ctx.borrow().refreshed();
        if let Some(r) = refreshed {
            *self.ctx.borrow_mut() = r;
            return true;
        }
        let c = self.ctx.borrow().clone();
        if !c.is_closed() {
            ftlog::debug!(
                "[mesh] h2 connection from {}: its listener no longer serves HTTP, refusing new streams",
                c.peer
            );
            *self.ctx.borrow_mut() = c.closed();
        }
        false
    }

    #[inline]
    fn closing(&self) -> bool {
        self.ctx.borrow().is_closed()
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
        tls: c.tls,
        principal: c.peer_principal.clone(),
        cert_hash: c.peer_cert_hash.clone(),
        dns: c.peer_dns.clone(),
    };
    super::hbone::terminate(lst, c.peer, dst, inherited, req_rx, notify.clone(), |b| {
        send(tx, notify, H2RespMsg::Body(b))
    })
    .await;
}

/// メッシュが作ったローカル応答を送る。`head_req` はクライアントの要求が HEAD か（フィルタが書き換える前の値）。HEAD への
/// 応答は GET と同じヘッダ（`content-length` は本文の大きさ）で、HEADERS に END_STREAM を付けて本文（DATA）を送らない。
/// 1xx・204 は長さも本文も、304 は本文を送らない（[`super::httpcore::local_content_length`]）
// B-701: 以前はどの要求・ステータスにも本文を DATA で送った（204 には `content-length` と DATA が届いた。HEAD の DATA は
// 接続の層〈`crate::proxy::h2` の送り出し。B-266〉が捨てていた）
///
/// 戻り値は応答を全部渡せたか（偽なら送った本文のバイト数は 0。B-701 の見直し）
async fn local(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    lr: &LocalReply,
    is_grpc: bool,
    head_req: bool,
    hcm: &super::model::HttpCm,
) -> bool {
    #[cfg(feature = "wasm")]
    if lr.complete_headers {
        return local_complete(tx, notify, lr, is_grpc, head_req, hcm).await;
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
        return send(
            tx,
            notify,
            H2RespMsg::Head {
                status: 200,
                headers,
                end_stream: true,
            },
        )
        .await;
    }
    let len = super::httpcore::local_content_length(lr.status, lr.body.len());
    if let Some(n) = len {
        if n > 0 {
            headers.push((
                Bytes::from_static(b"content-type"),
                Bytes::from_static(b"text/plain"),
            ));
        }
        let mut it = itoa::Buffer::new();
        headers.push((
            Bytes::from_static(b"content-length"),
            Bytes::copy_from_slice(it.format(n).as_bytes()),
        ));
    }
    let send_body = super::httpcore::local_sends_body(lr.status, lr.body.len(), head_req);
    send(
        tx,
        notify,
        H2RespMsg::Head {
            status: lr.status,
            headers,
            end_stream: !send_body,
        },
    )
    .await
        && (!send_body || send(tx, notify, H2RespMsg::Body(lr.body.clone())).await)
}

/// Wasm のフィルタの応答ヘッダの段を通したローカル応答（`complete_headers`。B-646）を送る。ヘッダはフィルタが残したものを
/// そのまま使い（`content-type`・gRPC の `grpc-status` 等を足さない）、`server` は転送した応答と同じくメッシュのものに置き換える
/// （[`l7::downstream_response_headers`]。Linkerd は置き換えずに `l5d-proxy-error` を 1 つ付ける）。`date` は転送した応答と
/// 同じく足さない。接続ごとのヘッダ（`connection`・`transfer-encoding` 等）は HTTP/2 では送れないので捨てる。
///
/// `content-length` は書き手が決める（B-646 の第 6 段）: フィルタが残した値は全部捨て、送る DATA の大きさを 1 つ置く（HEAD への
/// 応答は GET と同じ値で DATA を送らない。1xx・204・304 は [`super::httpcore::local_content_length`]）。gRPC の形は Trailers-Only
/// で `content-length` を置かない（メッシュの Wasm の無いローカル応答・Envoy と同じ。HEADERS の END_STREAM で終わる）
#[cfg(feature = "wasm")]
async fn local_complete(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    lr: &LocalReply,
    is_grpc: bool,
    head_req: bool,
    hcm: &super::model::HttpCm,
) -> bool {
    // 1 つだけ付けるヘッダ（Linkerd は `server` を置き換えない）
    let own: &[u8] = if hcm.linkerd {
        b"l5d-proxy-error"
    } else {
        b"server"
    };
    let mut headers = lr.headers.clone();
    headers.retain(|(k, _)| {
        !k.eq_ignore_ascii_case(own)
            && !k.eq_ignore_ascii_case(b"content-length")
            && !super::httpcore::is_hop_by_hop(k)
    });
    if hcm.linkerd {
        headers.push((
            Bytes::from_static(b"l5d-proxy-error"),
            Bytes::from_static(super::httpcore::reason(lr.status).as_bytes()),
        ));
    } else {
        headers.push((Bytes::from_static(b"server"), hcm.server_name.clone()));
    }
    // gRPC の形は Trailers-Only（HEADERS に END_STREAM。本文は送らない）
    let grpc = is_grpc && lr.grpc_status.is_some();
    let send_body = !grpc && super::httpcore::local_sends_body(lr.status, lr.body.len(), head_req);
    if !grpc {
        if let Some(n) = super::httpcore::local_content_length(lr.status, lr.body.len()) {
            let mut it = itoa::Buffer::new();
            headers.push((
                Bytes::from_static(b"content-length"),
                Bytes::copy_from_slice(it.format(n).as_bytes()),
            ));
        }
    }
    send(
        tx,
        notify,
        H2RespMsg::Head {
            status: if grpc { 200 } else { lr.status },
            headers,
            end_stream: !send_body,
        },
    )
    .await
        && (!send_body || send(tx, notify, H2RespMsg::Body(lr.body.clone())).await)
}

/// 転送の段でメッシュが作るローカル応答。要求の段を通った Wasm のフィルタの応答ヘッダの段に通してから送り（B-646。
/// Envoy と同じくローカル応答もフィルタの並びを通る）、送ったステータスを返す（フィルタがローカル応答で替えたらその値）
async fn local_after_filters(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    f: &Forward,
    lr: LocalReply,
    is_grpc: bool,
    head_req: bool,
    hcm: &super::model::HttpCm,
) -> u16 {
    let lr = f.local_reply(lr, is_grpc).await;
    local(tx, notify, &lr, is_grpc, head_req, hcm).await;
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
    // クライアントの要求が HEAD か。Wasm のフィルタが `:method` を書き換える前に取る（B-701）
    let head_req = rq.method.as_ref() == b"HEAD";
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
            let delivered = local(tx, notify, &lr, is_grpc, head_req, &c.hcm).await;
            // 送った本文のバイト数（HEAD・204・304 と gRPC の形は 0。渡せなければ 0。B-701 の見直し）
            let sent = if delivered {
                lr.body_sent(is_grpc, head_req)
            } else {
                0
            };
            let labels = c.labels(None, None, is_grpc);
            if c.stats {
                super::stats::record_request(
                    &labels,
                    lr.status,
                    lr.grpc_status,
                    lr.flag,
                    start.elapsed().as_secs_f64() * 1000.0,
                    req_len,
                    sent,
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
                sent,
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
            // `origin` を引くのは、応答のヘッダに使う CORS の指定が在る時だけ（B-1223）
            let origin = f.cors.as_ref().and_then(|_| view.header("origin"));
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
                head_req,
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
    head_req: bool,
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
    let authority: &Bytes = f.host_rewrite().unwrap_or(&rq.authority);
    // タスクは HEADERS を受けた所で始まるので、本文の在る要求（`content-length: 0` でも、終わりを後から送るものを含む）は、
    // 続きが同じ読み取りで届いていても、まだクライアントが送っているとみなす（すぐ送り終えたかは `Limits::sent` が見る）
    let mut limits = f
        .action
        .timeout
        .as_ref()
        .map(|t| Limits::new(t, req_rx.is_some()));
    let mut tried = Vec::new();
    let mut attempt = 0;
    loop {
        attempt += 1;
        // 本文がまだ届いている（チャネル）なら、上流へ流し始めた後はリトライできない
        let replayable = req_rx.is_none();
        let picked = match upstream::pick(&f.cluster, c.orig_dst, f.hash, &tried) {
            // B-375: auto_sni のクラスタは上流へ送る Host を TLS の名前にする
            Ok(p) => p.with_request_host(authority),
            Err(flag) => {
                out.status = 503;
                out.flag = flag;
                let mut lr = LocalReply::new(503, flag);
                if is_grpc {
                    lr.grpc_status = Some(14);
                }
                out.status =
                    local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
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
                out.status =
                    local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
                return out;
            }
        };
        if attempt == 1 && !f.action.mirrors.is_empty() && req_rx.is_none() {
            super::mirror::spawn_h1(
                f,
                c,
                &rq.method,
                path,
                authority,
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
                authority,
                req_headers,
                peer_req,
                first_body,
                req_rx,
                tx,
                notify,
                is_grpc,
                head_req,
                out,
                origin,
                &mut limits,
                attempt,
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
                ftlog::debug!(
                    "[mesh] h2 connect to {} failed: {}",
                    picked.addr,
                    LogError(&e)
                );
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
                out.status =
                    local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
                return out;
            }
        };
        let no_body = req_rx.is_none() && first_body.is_empty();
        let Some(mut st) = mux.open(
            &rq.method,
            path,
            authority,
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
                head_req,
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
            if let Some(l) = &mut limits {
                l.sent(attempt);
            }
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
            // 期限は応答のヘッダまで（届いた後は待ちを張らない）
            let left = match &limits {
                Some(l) if !head_sent => l.left(Instant::now()),
                _ => None,
            };
            if let Some((Duration::ZERO, over)) = left {
                // 要求がまだ終わっていなければ、待っているのはクライアント（B-755）
                let over = if req_rx.is_some() { Over::Client } else { over };
                return route_over(tx, notify, c, f, &picked, over, is_grpc, head_req, out).await;
            }
            let wait_left = left.map(|(d, _)| d);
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
                        match &limits {
                            Some(l) if !head_sent => {
                                // 待つのは、上流がフロー制御の窓を開けずにチャネルが満杯のときだけ
                                if let Err(over) = l.send(|| false, t.send(chunk)).await {
                                    return route_over(
                                        tx, notify, c, f, &picked, over, is_grpc, head_req, out,
                                    )
                                    .await;
                                }
                            }
                            _ => {
                                let _ = t.send(chunk).await;
                            }
                        }
                    }
                }
                Ev::Req(None) if req_rx.as_ref().is_some_and(Receiver::is_cut_off) => {
                    // クライアントが要求の途中でストリームを終えた（リセット・切断）: 切れた本文を正常な終わりに見せず、
                    // 上流のストリームをリセットする（`st` を捨てる）。応答のヘッダが届いていればその状態を結果にし、
                    // 届いていなければ上流の結果にしない（B-755）
                    out.flag = ResponseFlag::DownstreamConnectionTermination;
                    if head_sent {
                        break;
                    }
                    picked.abandon();
                    out.status = 400;
                    return out;
                }
                Ev::Req(None) => {
                    req_rx = None;
                    st.finish_request();
                    match &mut limits {
                        Some(l) if !head_sent => {
                            l.sent(attempt);
                        }
                        _ => {}
                    }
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
                        local(tx, notify, &lr, is_grpc, head_req, &c.hcm).await;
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
                    // B-722: フィルタが GET を HEAD に替えた要求への上流の応答は DATA を持たない。クライアントは HEAD を
                    // 送っていないので、上流の `content-length` を捨てる（残すと `content-length` と DATA が食い違う。
                    // RFC 9113 §8.1.1）。304 の長さは表現の大きさなので残す（ほかの 3 つの中継と同じ）。HEAD を GET に替えた要求への
                    // 応答の DATA は、接続の層がクライアントの HEAD を見て捨てる（B-266）
                    let up_head = rq.method.as_ref() == b"HEAD";
                    let down_no_body = head_req || status == 204 || status == 304;
                    if up_head && !down_no_body {
                        headers.retain(|(k, _)| k.as_ref() != b"content-length");
                    }
                    // Trailers-Only（grpc-status が HEADERS にある）なら END_STREAM。本文を持たない応答（クライアントが送った HEAD
                    // への応答・204・304）もヘッダで終え、上流の DATA は読まずにストリームを捨てる（B-722・B-723。フィルタが HEAD を
                    // GET に替えた要求には上流が本文を返し、204・304 に DATA を付ける上流もある。以前は DATA を中継した）。上流へ
                    // 送った HEAD（フィルタが GET を替えた要求）への応答も本文を持たないので、上流の終わりを待たずにヘッダで終える
                    // （HTTP/1.1 の上流の `to_h1` と同じ。以前は上流の終わりの後に空の DATA で終えた）
                    let end = (grpc.is_some() && is_grpc) || down_no_body || up_head;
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
                        replied = Some(
                            local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await,
                        );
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
                                head_req,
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

/// ルートの期限が切れた要求を終える。
#[cold]
#[allow(clippy::too_many_arguments)]
async fn route_over(
    tx: &Sender<H2RespMsg>,
    notify: &Notify,
    c: &ConnCtx,
    f: &Forward,
    picked: &upstream::Picked,
    over: Over,
    is_grpc: bool,
    head_req: bool,
    mut out: Outcome,
) -> Outcome {
    over.settle(picked);
    let mut lr = over.reply();
    out.flag = lr.flag;
    if is_grpc {
        lr.grpc_status = Some(4);
    }
    out.status = local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
    out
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
    head_req: bool,
    mut out: Outcome,
    origin: Option<&Bytes>,
    limits: &mut Option<Limits>,
    attempt: u32,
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
                    head_req,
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
            // 上流の答えが無い終わり（B-728）
            picked.abandon();
            out.status = 400;
            out.status = local_after_filters(
                tx,
                notify,
                f,
                LocalReply::new(400, ResponseFlag::None),
                is_grpc,
                head_req,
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
    // 要求を送れなかった側（B-755）
    enum Unsent {
        Upstream,
        Client,
    }
    let up_failed = |_: std::io::Error| Unsent::Upstream;
    let sending = async {
        up.write_all(head.freeze()).await.0.map_err(up_failed)?;
        if !first_body.is_empty() {
            let b = write_chunk(first_body.clone());
            up.write_all(b).await.0.map_err(up_failed)?;
        }
        if let Some(rx) = &req_rx {
            while let Some(b) = rx.recv().await {
                notify.notify();
                out.req_bytes += b.len() as u64;
                body_total += b.len() as u64;
                if matches!(declared_len, Some(Some(d)) if body_total > d) {
                    return Err(Unsent::Client);
                }
                if !b.is_empty() {
                    up.write_all(write_chunk(b)).await.0.map_err(up_failed)?;
                }
            }
            // クライアントが途中でストリームを終えた（リセット・切断）: 切れた本文を正常な終わりに見せない
            if rx.is_cut_off() {
                out.flag = ResponseFlag::DownstreamConnectionTermination;
                return Err(Unsent::Client);
            }
            if streaming {
                let end = Bytes::from_static(b"0\r\n\r\n");
                up.write_all(end).await.0.map_err(up_failed)?;
            }
        }
        // 宣言より短い本文（F-236）
        if matches!(declared_len, Some(Some(d)) if body_total != d) {
            return Err(Unsent::Client);
        }
        Ok(())
    };
    let sent = match &*limits {
        Some(l) => {
            let client_waits = || req_rx.as_ref().is_some_and(Receiver::is_awaited);
            match l.send(client_waits, sending).await {
                Ok(r) => r,
                Err(over) => {
                    return route_over(tx, notify, c, f, picked, over, is_grpc, head_req, out).await
                }
            }
        }
        None => sending.await,
    };
    // 送りが失敗しても、届いている応答があれば中継する（B-778）。上流の接続は戻さない
    let mut unsent = false;
    // 応答
    let mut rbuf = match sent {
        Ok(()) => BytesMut::with_capacity(16 * 1024),
        // 上流が途中で切った。本文は宣言した長さに届いていないが、クライアントの誤りではない（B-755。以前は長さを先に見て、
        // 400 を返し上流の失敗に数えなかった）
        Err(Unsent::Upstream) => {
            let left = limits.as_ref().and_then(|l| l.left(Instant::now()));
            match Box::pin(super::http1::early_reply(&mut up, left)).await {
                Some(buf) => {
                    unsent = true;
                    buf
                }
                None => {
                    picked.end(false, true);
                    out.flag = ResponseFlag::UpstreamConnectionTermination;
                    let lr = LocalReply::new(503, out.flag);
                    out.status =
                        local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
                    return out;
                }
            }
        }
        // 宣言より短い・長い本文、途中で切れた本文: 上流の接続は捨てる（プールへ返さない）、クライアントへは 400
        Err(Unsent::Client) => {
            drop(up);
            picked.abandon();
            let lr = LocalReply::new(400, out.flag);
            out.status = local_after_filters(tx, notify, f, lr, is_grpc, head_req, &c.hcm).await;
            return out;
        }
    };
    // ここでは再試行しないが、前の試行（HTTP/2 の上流）の後にクラスタの設定が HTTP/1.1 に変わって来ることがある
    let mut left = limits.as_mut().and_then(|l| l.sent(attempt));
    let mut interim_bytes = 0;
    let (status, mut headers, len, chunked, mut keep) = loop {
        if let Some(i) = memchr::memmem::find(&rbuf, b"\r\n\r\n") {
            let head = rbuf.split_to(i + 4).freeze();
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
                    head_req,
                    &c.hcm,
                )
                .await;
                return out;
            }
            let status = resp.code.unwrap_or(502);
            // 上流の 1xx は捨てて次のヘッダを読む（B-872。HTTP/1.1 の下流の `read_resp_head` と同じ）。続きは `rbuf` に
            // 残っている。終わらない 1xx は、合計がヘッダの大きさの上限を超えたら打ち切る。101 は、HTTP/2 の下流からは
            // upgrade を求められない（RFC 9113 8.6）ので、上流の誤り（B-876）
            if (100..200).contains(&status) {
                if status != 101 {
                    interim_bytes += head.len();
                    if interim_bytes <= super::http1::MAX_HEAD_BYTES {
                        continue;
                    }
                }
                picked.end(false, true);
                out.status = 502;
                out.status = local_after_filters(
                    tx,
                    notify,
                    f,
                    LocalReply::new(502, ResponseFlag::None),
                    is_grpc,
                    head_req,
                    &c.hcm,
                )
                .await;
                return out;
            }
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
            break (status, headers, len, chunked, keep);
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
                head_req,
                &c.hcm,
            )
            .await;
            return out;
        }
        let b: Vec<u8> = Vec::with_capacity(16 * 1024);
        let (r, b) = match left {
            Some((wait, over)) => match crate::runtime::timeout(wait, up.read(b)).await {
                Ok(r) => {
                    // ヘッダが分かれて届くときの次の読みまでの残り
                    left = limits.as_ref().and_then(|l| l.left(Instant::now()));
                    r
                }
                Err(_) => {
                    return route_over(tx, notify, c, f, picked, over, is_grpc, head_req, out).await
                }
            },
            None => up.read(b).await,
        };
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
                    head_req,
                    &c.hcm,
                )
                .await;
                return out;
            }
        }
    };
    let ums = started.elapsed().as_millis() as u64;
    out.upstream_ms = Some(ums);
    if let Err(lr) = f.response_filters(status, &mut headers).await {
        // Wasm のローカル応答（B-300）。上流の本文は読まないので上流の接続は戻さない。外れ値検出は上流のステータスで数える
        // （B-646。Envoy と同じ。以前は数えずに連続の 5xx を 0 に戻していた）
        picked.end(status >= 500, matches!(status, 502..=504));
        out.status = lr.status;
        local(tx, notify, &lr, is_grpc, head_req, &c.hcm).await;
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
    // 上流の応答の本文の有無は上流へ送ったメソッドで、クライアントへの本文の有無はクライアントが送ったメソッド（フィルタが
    // 書き換える前）で決まる（B-722）。フィルタが HEAD を GET に替えれば上流の本文は読まずに捨て（上流の接続も捨てる）、GET を
    // HEAD に替えれば上流は本文を返さないので `content-length` を捨てて DATA の無い応答にする（以前は上流の値のまま
    // END_STREAM を付け、`content-length` と DATA が食い違う応答〈RFC 9113 §8.1.1 の malformed〉だった）
    let up_head = method.as_ref() == b"HEAD";
    let down_no_body = head_req || status == 204 || status == 304;
    // 上流が本文を付けた応答をクライアントへ本文なしで返す（読まない本文が上流の接続に残る）
    let unread = down_no_body && !up_head && status != 204 && status != 304 && len != Some(0);
    let no_body = down_no_body || up_head || len == Some(0);
    if up_head && !down_no_body {
        headers.retain(|(k, _)| k.as_ref() != b"content-length");
    }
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
        // 客が切れただけで、上流は答えている（B-728）
        picked.end(status >= 500, matches!(status, 502..=504));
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
                    r => {
                        keep = false;
                        // 長さ・chunked で区切った本文が途中で切れたら、切り詰めを正常な終わりに見せない。接続が閉じるまでの
                        // 本文は、TLS なら close_notify を受けた EOF だけが終わり（B-775。F-282 と同じ。読み取りの誤りは
                        // 終わりにしない）
                        if dec.is_some()
                            || remaining.is_some()
                            || !(r.is_ok() && up.eof_was_clean())
                        {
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
    if keep && rbuf.is_empty() && (len.is_some() || chunked) && !unread && !unsent {
        upstream::h1_put(picked, up, uses + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::model::UpstreamProto;
    use crate::mesh::testing::{self, h2_frames, h2_request, values, Opts};
    #[cfg(feature = "wasm")]
    use crate::mesh::wasm::fixture;

    /// B-775: HTTP/2 の下流 → HTTP/1.1 の上流でも、長さの無い応答の本文の途中で上流の TLS が close_notify 無しに切れたら
    /// END_STREAM でなく RST_STREAM で終える。close_notify の後の EOF と平文の上流の EOF は今までどおり完了にする
    #[test]
    fn b775_truncated_until_close_body_resets_the_stream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nhello";
        for (close_notify, reset) in [(Some(false), true), (Some(true), false), (None, false)] {
            let m = match close_notify {
                Some(clean) => {
                    let (addr, cert) = crate::test_tls_upstream::upstream(1, REPLY, clean);
                    testing::mesh(Opts {
                        upstream: Some(addr),
                        tls: Some(testing::upstream_tls(cert)),
                        ..Opts::default()
                    })
                }
                None => testing::mesh(Opts {
                    upstream: Some(testing::upstream(1, Some(REPLY))),
                    ..Opts::default()
                }),
            };
            crate::runtime::block_on(async move {
                let r = h2_frames(&m.ctx, b"GET", b"/").await;
                assert_eq!(
                    (r.status, &r.body[..], r.reset),
                    (200, &b"hello"[..], reset),
                    "{close_notify:?}: {r:?}"
                );
            });
        }
    }

    /// ルートの直接の応答の本文（要求の中身を返すローカル応答の代わり）
    const DIRECT_BODY: &[u8] = b"direct body";

    /// B-646: フィルタが応答ヘッダの段で応答を 2xx に替えても、外れ値検出は上流の結果（応答の前に切れた HTTP/2 の上流の
    /// メッシュの 503・HTTP/1.1 の上流の 503）で数え、続けて 3 回で上流を外す（Envoy の外れ値検出はフィルタの前の上流の
    /// 結果を見る）。クライアントが受けるのはフィルタの 200
    #[cfg(feature = "wasm")]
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
                    let r = h2_request(&m.ctx, b"GET", false).await;
                    assert_eq!(
                        (r.status, &r.body[..]),
                        (200, &b"replaced"[..]),
                        "{proto:?}"
                    );
                }
                m
            });
            assert!(m.ejected(), "{proto:?}: three upstream failures eject it");
        }
    }

    /// B-646: メッシュが作ったローカル応答（使える上流が無い 503）の応答ヘッダの段で、フィルタは書き手が足すヘッダ
    /// （`content-length`・`content-type`。gRPC の形なら `content-type`・`grpc-status`）を読め、置き換えた `content-type` は
    /// 1 つだけ出る。`server` は転送した応答と同じくメッシュのものに置き換わり、フィルタが置いた `date` はそのまま
    #[cfg(feature = "wasm")]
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
            let r = h2_request(&m.ctx, b"GET", false).await;
            let (status, h, body) = (r.status, r.headers, r.body);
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

            let r = h2_request(&grpc.ctx, b"GET", true).await;
            let (status, h, body) = (r.status, r.headers, r.body);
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

    /// B-701: メッシュが作ったローカル応答への HEAD は、GET と同じヘッダ（`content-length` は GET の本文の大きさ）で DATA を
    /// 送らない。転送の段（使える上流が無い 503）・ルートを選ぶ段（直接の応答）、Wasm のビルドではフィルタを通したもの
    /// （`complete_headers` の書き手）とプラグインのローカル応答も。HEAD の DATA は接続の層（B-266）も捨てるので、この試験は
    /// クライアントから見た形を確かめる（書き手が DATA を送らないことは `head_and_204_replies_end_the_stream_on_headers` が見る）
    #[test]
    fn head_gets_the_get_headers_and_no_data() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let direct = || Opts {
            direct: Some((200, DIRECT_BODY)),
            ..Opts::default()
        };
        #[allow(unused_mut)]
        let mut cases: Vec<(&str, testing::Mesh, u16, &'static [u8])> = vec![
            (
                "forward",
                testing::mesh(Opts::default()),
                503,
                &b"no healthy upstream"[..],
            ),
            ("direct", testing::mesh(direct()), 200, DIRECT_BODY),
        ];
        #[cfg(feature = "wasm")]
        cases.extend([
            (
                "forward, filter",
                fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], Opts::default()),
                503,
                &b"no healthy upstream"[..],
            ),
            (
                "direct, filter",
                fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], direct()),
                200,
                DIRECT_BODY,
            ),
            (
                "plugin reply",
                fixture::plugin_reply_mesh(),
                403,
                fixture::PLUGIN_BODY,
            ),
        ]);
        crate::runtime::block_on(async move {
            for (name, m, status, body) in &cases {
                let get = h2_request(&m.ctx, b"GET", false).await;
                assert_eq!((get.status, &get.body[..]), (*status, *body), "{name}: GET");
                let head = h2_request(&m.ctx, b"HEAD", false).await;
                assert_eq!(head.status, *status, "{name}: HEAD");
                assert_eq!(head.data, 0, "{name}: HEAD gets no DATA");
                assert!(head.body.is_empty(), "{name}: HEAD gets no body");
                let len = body.len().to_string();
                for (r, what) in [(&get, "GET"), (&head, "HEAD")] {
                    assert_eq!(
                        values(&r.headers, "content-length"),
                        [len.as_bytes()],
                        "{name}: {what}"
                    );
                }
                assert_eq!(
                    values(&head.headers, "content-type"),
                    values(&get.headers, "content-type"),
                    "{name}: HEAD has the GET content-type"
                );
            }
            cases
        });
    }

    /// 書き手が受けたメッセージ（`H2RespMsg` は `Debug` を持たないので写す）
    #[derive(Debug, PartialEq)]
    enum Sent {
        Head {
            status: u16,
            length: Vec<Vec<u8>>,
            end_stream: bool,
        },
        Body(Vec<u8>),
        Other,
    }

    /// `lr` を書き手（[`local`]）へ渡し、送ったメッセージを返す
    fn sent(lr: LocalReply, head_req: bool) -> Vec<Sent> {
        let hcm = testing::mesh(Opts::default()).ctx.hcm.clone();
        crate::runtime::block_on(async move {
            let (tx, rx) = crate::stream_channel::channel(8);
            let notify = Notify::new();
            local(&tx, &notify, &lr, false, head_req, &hcm).await;
            drop(tx);
            let mut out = Vec::new();
            while let Some(m) = rx.recv().await {
                out.push(match m {
                    H2RespMsg::Head {
                        status,
                        headers,
                        end_stream,
                    } => Sent::Head {
                        status,
                        length: values(&headers, "content-length")
                            .into_iter()
                            .map(|v| v.to_vec())
                            .collect(),
                        end_stream,
                    },
                    H2RespMsg::Body(b) => Sent::Body(b.to_vec()),
                    _ => Sent::Other,
                });
            }
            out
        })
    }

    /// B-701: HEAD への応答は HEADERS に END_STREAM を付け、DATA を送らない（Wasm のフィルタを通した `complete_headers` の
    /// 書き手も）。GET は本文を DATA で送る。204 は長さも DATA も無い
    #[test]
    fn head_and_204_replies_end_the_stream_on_headers() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let head = |length: &[u8], end_stream: bool, status: u16| Sent::Head {
            status,
            length: vec![length.to_vec()],
            end_stream,
        };
        let lr = || LocalReply::new(503, ResponseFlag::NoHealthyUpstream);
        assert_eq!(sent(lr(), true), [head(b"19", true, 503)]);
        assert_eq!(
            sent(lr(), false),
            [
                head(b"19", false, 503),
                Sent::Body(b"no healthy upstream".to_vec())
            ]
        );
        let no_content = || LocalReply::new(204, ResponseFlag::FaultInjected);
        let empty = Sent::Head {
            status: 204,
            length: Vec::new(),
            end_stream: true,
        };
        assert_eq!(sent(no_content(), false), [empty]);
        #[cfg(feature = "wasm")]
        {
            // フィルタを通した応答（フィルタが `content-length` を違う値に替えていても書き手が決め直す）
            let complete = |mut lr: LocalReply| {
                lr.headers = vec![
                    (
                        Bytes::from_static(b"content-length"),
                        Bytes::from_static(b"5"),
                    ),
                    (
                        Bytes::from_static(b"content-type"),
                        Bytes::from_static(b"text/plain"),
                    ),
                ];
                lr.complete_headers = true;
                lr
            };
            assert_eq!(sent(complete(lr()), true), [head(b"19", true, 503)]);
            assert_eq!(
                sent(complete(lr()), false),
                [
                    head(b"19", false, 503),
                    Sent::Body(b"no healthy upstream".to_vec())
                ]
            );
            assert_eq!(
                sent(complete(no_content()), false),
                [Sent::Head {
                    status: 204,
                    length: Vec::new(),
                    end_stream: true,
                }]
            );
        }
    }

    /// B-701: 204 のローカル応答（フォルトの注入）は `content-length` も本文も持たない（RFC 9110 §8.6。本文の
    /// `fault filter abort` は送らない）。Wasm のフィルタを通したものも同じで、フィルタは `content-length` を見ない
    #[test]
    fn local_reply_204_has_no_length_and_no_data() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let abort = || Opts {
            abort: Some(204),
            ..Opts::default()
        };
        #[allow(unused_mut)]
        let mut cases = vec![("no filter", testing::mesh(abort()))];
        #[cfg(feature = "wasm")]
        cases.push((
            "filter",
            fixture::mesh_with(&[(fixture::PASS, fixture::SEE)], abort()),
        ));
        crate::runtime::block_on(async move {
            for (name, m) in &cases {
                // フレームの単位で見る（END_STREAM は HEADERS に付き、空の DATA も来ない。R8-3）
                let r = h2_frames(&m.ctx, b"GET", b"/").await;
                assert_eq!(r.status, 204, "{name}");
                assert!(values(&r.headers, "content-length").is_empty(), "{name}");
                assert!(r.end_on_headers, "{name}: END_STREAM on HEADERS");
                assert_eq!((r.data_frames, r.body.len()), (0, 0), "{name}: no DATA");
                #[cfg(feature = "wasm")]
                if *name == "filter" {
                    assert_eq!(values(&r.headers, "x-seen-cl"), [b"-none-"]);
                }
            }
            cases
        });
    }

    /// B-646 の第 6 段: メッシュのローカル応答の `content-length` は書き手が送る DATA の大きさから決める。フィルタが消した・
    /// 短い値・長い値に替えた・2 つ目を足した応答も、`content-length` は 1 つで DATA と同じ大きさ
    #[cfg(feature = "wasm")]
    #[test]
    fn writer_owns_the_length_of_a_mesh_reply() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let cases: Vec<(&str, testing::Mesh)> = [
            ("removed", fixture::REMOVE_LENGTH),
            ("short", fixture::SHORT_LENGTH),
            ("long and a second one", fixture::LONG_AND_SECOND_LENGTH),
        ]
        .into_iter()
        .map(|(name, f)| {
            (
                name,
                fixture::mesh_with(&[(fixture::PASS, f)], Opts::default()),
            )
        })
        .collect();
        crate::runtime::block_on(async move {
            for (name, m) in &cases {
                let r = h2_request(&m.ctx, b"GET", false).await;
                assert_eq!(r.status, 503, "{name}");
                assert_eq!(r.body, b"no healthy upstream", "{name}");
                assert_eq!(values(&r.headers, "content-length"), [b"19"], "{name}");
            }
            cases
        });
    }

    /// B-646 の第 6 段: プラグインのローカル応答が自分の `content-type`（と違う値の `content-length`）を付けても、
    /// `content-type` はプラグインのもの 1 つ、`content-length` は本文の大きさ 1 つで届く。応答ヘッダの段のフィルタが読む
    /// 値も同じ（以前は `content-type: text/plain` と `content-length` を足して 2 つずつになった）
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_keeps_its_content_type_and_gets_one_length() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::plugin_reply_mesh();
        crate::runtime::block_on(async move {
            let r = h2_request(&m.ctx, b"GET", false).await;
            let len = fixture::PLUGIN_BODY.len().to_string();
            assert_eq!(r.status, 403);
            assert_eq!(r.body, fixture::PLUGIN_BODY);
            assert_eq!(values(&r.headers, "content-type"), [b"application/json"]);
            assert_eq!(values(&r.headers, "content-length"), [len.as_bytes()]);
            assert_eq!(values(&r.headers, "x-seen-ct"), [b"application/json"]);
            assert_eq!(values(&r.headers, "x-seen-cl"), [len.as_bytes()]);
        });
    }

    /// B-646 の第 6 段: 応答の前に切れる上流（HTTP/2 の上流は [`forward`]、HTTP/1.1 の上流は [`to_h1`]）は、ゲートウェイの
    /// 誤りとしても数える（`consecutive_gateway` が 2、`consecutive_5xx` が 5 なら 2 回で外す。Envoy は切断・リセットを 503
    /// として数える）
    #[test]
    fn upstream_resets_count_as_gateway_failures() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        for proto in [UpstreamProto::Http2, UpstreamProto::Http1] {
            let m = testing::mesh(Opts {
                upstream: Some(testing::upstream(2, None)),
                proto,
                consecutive_5xx: 5,
                consecutive_gateway: 2,
                ..Opts::default()
            });
            let m = crate::runtime::block_on(async move {
                for i in 1..=2 {
                    assert!(!m.ejected(), "{proto:?}: ejected before reset {i}");
                    let r = h2_request(&m.ctx, b"GET", false).await;
                    assert_eq!(r.status, 503, "{proto:?}");
                }
                m
            });
            assert!(
                m.ejected(),
                "HTTP/2 client, {proto:?} upstream: two resets eject it (consecutive_gateway = 2)"
            );
        }
    }

    /// B-722・B-723: HTTP/2 の上流から中継する本文を持たない応答（204・304）は HEADERS で終わり、上流が付けた DATA は
    /// 中継しない（以前は 204・304 に付いた DATA をそのまま送り、`content-length` の無い 204 に DATA の付いた応答になった）。
    /// HEAD への応答も DATA を持たない（接続の層も捨てる。B-266）。本文を持たない応答の後に上流が送るトレーラ（`/trailers`）・
    /// RST_STREAM（`/reset`）も中継しない。クライアントはフレームの単位で見る（END_STREAM は HEADERS に付き、空の DATA も
    /// 来ない。R8-3: 多重化の層を通す読み手は空の DATA を渡さないので、以前の試験は END_STREAM の場所を見ていなかった）
    #[test]
    fn no_body_responses_from_an_h2_upstream_carry_no_data() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = testing::mesh(Opts {
            upstream: Some(testing::h2_upstream(8)),
            proto: UpstreamProto::Http2,
            ..Opts::default()
        });
        crate::runtime::block_on(async move {
            let cases: [(&'static [u8], &'static [u8], u16, Option<&[u8]>); 12] = [
                (b"GET", b"/204", 204, None),
                (b"GET", b"/304", 304, Some(b"5")),
                (b"HEAD", b"/", 200, Some(b"5")),
                (b"GET", b"/rude/204", 204, None),
                (b"GET", b"/rude/304", 304, Some(b"5")),
                (b"HEAD", b"/rude", 200, Some(b"5")),
                (b"GET", b"/trailers/204", 204, None),
                (b"GET", b"/trailers/304", 304, Some(b"5")),
                (b"HEAD", b"/trailers", 200, Some(b"5")),
                (b"GET", b"/reset/204", 204, None),
                (b"GET", b"/reset/304", 304, Some(b"5")),
                (b"HEAD", b"/reset", 200, Some(b"5")),
            ];
            for (method, path, status, len) in cases {
                let name = String::from_utf8_lossy(path).into_owned();
                let r = h2_frames(&m.ctx, method, path).await;
                assert_eq!(r.status, status, "{name}");
                assert!(r.end_on_headers, "{name}: END_STREAM on HEADERS");
                assert_eq!(r.data_frames, 0, "{name}: no DATA");
                assert!(!r.trailers && !r.reset, "{name}: {r:?}");
                assert_eq!(
                    values(&r.headers, "content-length"),
                    len.into_iter().collect::<Vec<_>>(),
                    "{name}"
                );
            }
            let get = h2_request(&m.ctx, b"GET", false).await;
            assert_eq!((get.status, &get.body[..]), (200, &b"hello"[..]));
            m
        });
    }

    /// B-722: 中継する応答の本文の有無はクライアントが送ったメソッド（フィルタが書き換える前）で決める。フィルタが GET を
    /// HEAD に替えれば上流は本文を返さないので、上流の `content-length: 5` を捨てて DATA の無い応答にする（以前は
    /// `content-length: 5` のまま DATA の無い応答〈RFC 9113 §8.1.1 の malformed〉だった）。HEAD を GET に替えても、
    /// クライアントへは DATA を送らず、`content-length` は上流の GET の値。HTTP/1.1・HTTP/2 の上流で
    #[cfg(feature = "wasm")]
    #[test]
    fn relay_body_follows_the_method_the_client_sent() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let mut cases = Vec::new();
        for proto in [UpstreamProto::Http1, UpstreamProto::Http2] {
            let up = || match proto {
                UpstreamProto::Http2 => testing::h2_upstream(8),
                _ => testing::h1_upstream(8),
            };
            let opts = || Opts {
                upstream: Some(up()),
                proto,
                ..Opts::default()
            };
            let to_get = fixture::mesh_with(&[(fixture::TO_GET, fixture::PASS)], opts());
            let to_head = fixture::mesh_with(&[(fixture::TO_HEAD, fixture::PASS)], opts());
            cases.push((proto, to_get, to_head));
        }
        crate::runtime::block_on(async move {
            for (proto, to_get, to_head) in &cases {
                let r = h2_frames(&to_get.ctx, b"HEAD", b"/").await;
                assert_eq!(
                    (r.status, r.data_frames),
                    (200, 0),
                    "{proto:?}: HEAD to GET"
                );
                assert!(r.end_on_headers, "{proto:?}: HEAD to GET ends on HEADERS");
                assert_eq!(values(&r.headers, "content-length"), [b"5"], "{proto:?}");
                // R8-1: 流し続ける上流（ストリームを終えない）でも HEADERS で終える
                if *proto == UpstreamProto::Http2 {
                    let r = h2_frames(&to_get.ctx, b"HEAD", b"/stream").await;
                    assert_eq!((r.status, r.data_frames), (200, 0), "streaming upstream");
                    assert!(r.end_on_headers, "streaming upstream: ends on HEADERS");
                }
                // HTTP/2 の上流は、HEAD にも DATA を付ける（`/rude`）・ストリームを終えない（`/stream`）ものでも同じ
                let paths: &[&'static [u8]] = match proto {
                    UpstreamProto::Http2 => &[b"/", b"/rude", b"/stream"],
                    _ => &[b"/"],
                };
                for &path in paths {
                    let name = format!("{proto:?}: GET to HEAD {}", String::from_utf8_lossy(path));
                    let r = h2_frames(&to_head.ctx, b"GET", path).await;
                    assert_eq!((r.status, r.data_frames), (200, 0), "{name}");
                    assert!(r.end_on_headers, "{name}: ends on HEADERS");
                    assert!(
                        values(&r.headers, "content-length").is_empty(),
                        "{name}: drops the upstream length"
                    );
                }
                // 304 の `content-length` は表現の大きさなので、上流の値を残す（4 つの中継で同じ）
                let r = h2_frames(&to_head.ctx, b"GET", b"/304").await;
                assert_eq!((r.status, r.data_frames), (304, 0), "{proto:?}: 304");
                assert!(r.end_on_headers, "{proto:?}: 304 ends on HEADERS");
                assert_eq!(
                    values(&r.headers, "content-length"),
                    [b"5"],
                    "{proto:?}: 304 keeps the upstream length"
                );
            }
            cases
        });
    }

    /// B-724: プラグインのローカル応答のヘッダのうち、フィールドとして書けない名前（後ろに空白のある `content-length `・
    /// 疑似ヘッダの `:status`・`x:y`）は捨てる（以前は通常のヘッダの後ろに疑似ヘッダを置いた malformed な HEADERS になり、
    /// クライアントはストリームをリセットした）
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_drops_headers_that_are_not_fields() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::mesh_with(
            &[(fixture::BAD_HEADER_REPLY, fixture::PASS)],
            Opts::default(),
        );
        crate::runtime::block_on(async move {
            let r = h2_request(&m.ctx, b"GET", false).await;
            assert_eq!((r.status, &r.body[..]), (403, fixture::PLUGIN_BODY));
            let len = fixture::PLUGIN_BODY.len().to_string();
            assert_eq!(values(&r.headers, "content-length"), [len.as_bytes()]);
            assert_eq!(values(&r.headers, "content-type"), [b"application/json"]);
            assert!(
                !r.headers
                    .iter()
                    .any(|(k, _)| k.iter().any(|b| matches!(*b, b':' | b' '))),
                "{:?}",
                r.headers
            );
            m
        });
    }

    /// B-725: プラグインの 1xx のローカル応答は 500 で届く（以前は END_STREAM の付いた 103 の HEADERS を送り、クライアントは
    /// 最後の応答を受けずにストリームが終わった）
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_1xx_is_sent_as_500() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let m = fixture::mesh_with(&[(fixture::REPLY_103, fixture::PASS)], Opts::default());
        crate::runtime::block_on(async move {
            let methods: [&'static [u8]; 2] = [b"GET", b"HEAD"];
            for method in methods {
                let r = h2_request(&m.ctx, method, false).await;
                assert_eq!(r.status, 500);
            }
            m
        });
    }

    /// B-736・B-745: プラグインのローカル応答の枠付けと接続のヘッダは HEADERS に載らず（HTTP/2 では malformed）、
    /// `content-length` は送る DATA の大きさ 1 つ。`connection: close` の求めは HTTP/2 では見ない。値の前後の空白は除き
    /// （前後に空白のある値は HTTP/2 では malformed）、制御文字のある組は捨てる
    #[cfg(feature = "wasm")]
    #[test]
    fn plugin_reply_framing_and_connection_fields() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let ms = [
            fixture::mesh_with(
                &[(fixture::FRAMING_CLOSE_REPLY, fixture::PASS)],
                Opts::default(),
            ),
            fixture::mesh_with(
                &[(fixture::FRAMING_KEEP_REPLY, fixture::PASS)],
                Opts::default(),
            ),
        ];
        crate::runtime::block_on(async move {
            let len = fixture::PLUGIN_BODY.len().to_string();
            for m in &ms {
                let r = h2_frames(&m.ctx, b"GET", b"/").await;
                assert_eq!((r.status, &r.body[..]), (200, fixture::PLUGIN_BODY));
                assert_eq!(values(&r.headers, "content-length"), [len.as_bytes()]);
                for n in [
                    "connection",
                    "transfer-encoding",
                    "keep-alive",
                    "proxy-connection",
                    "upgrade",
                    "te",
                    "trailer",
                    "x-ctl",
                ] {
                    assert!(values(&r.headers, n).is_empty(), "{n}: {:?}", r.headers);
                }
                assert_eq!(values(&r.headers, "x-ok"), [b"1"]);
                assert_eq!(values(&r.headers, "x-pad"), [b"v"]);
                assert!(!r.reset);
            }
            ms
        });
    }

    /// B-701 の見直し（R8-7）: アクセスログの送った本文のバイト数は書き手が実際に送ったもの: HEAD への応答・本文を付けた
    /// 204 の直接の応答は 0、GET は本文の大きさ
    #[test]
    // 理由付き allow: 試験のアクセスログのファイルを消す（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn access_log_records_the_body_bytes_sent() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let logs = [
            testing::access_log_path("h2-200"),
            testing::access_log_path("h2-204"),
        ];
        let direct = |status: u16, log: &std::path::Path| {
            testing::mesh(Opts {
                direct: Some((status, DIRECT_BODY)),
                access_log: Some(log.to_path_buf()),
                ..Opts::default()
            })
        };
        let ms = [direct(200, &logs[0]), direct(204, &logs[1])];
        let ms = crate::runtime::block_on(async move {
            for (m, status) in ms.iter().zip([200, 204]) {
                let methods: [&'static [u8]; 2] = [b"GET", b"HEAD"];
                for method in methods {
                    let r = h2_request(&m.ctx, method, false).await;
                    assert_eq!(r.status, status);
                }
            }
            ms
        });
        let lines: Vec<Vec<String>> = logs
            .iter()
            .map(|l| testing::access_log_lines(l, 2))
            .collect();
        for l in &logs {
            let _ = std::fs::remove_file(l);
        }
        drop(ms);
        assert_eq!(lines[0], ["200 11", "200 0"]);
        assert_eq!(lines[1], ["204 0", "204 0"]);
    }

    /// 拡張 CONNECT（RFC 8441）の WebSocket の要求
    const WS_ADMIN: testing::Fields = &[
        (b":method", b"CONNECT"),
        (b":protocol", b"websocket"),
        (b":scheme", b"http"),
        (b":path", b"/admin/ws"),
        (b":authority", b"svc"),
    ];
    const GET_ADMIN: testing::Fields = &[
        (b":method", b"GET"),
        (b":scheme", b"http"),
        (b":path", b"/admin/ws"),
        (b":authority", b"svc"),
    ];

    /// B-920: メッシュは SETTINGS_ENABLE_CONNECT_PROTOCOL を広告せず、`:protocol` 付きの CONNECT をストリームの
    /// PROTOCOL_ERROR で断る（RFC 8441 §3。認可・ルートの前。同じ接続の次の要求は続く）。メッシュの起動（Envoy・Linkerd）は
    /// TOML の `[http2]` を読まず、`RuntimeConfig::default()` をそのまま使う
    #[test]
    fn b920_extended_connect_is_refused_before_routing() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        assert!(
            !crate::config::RuntimeConfig::default()
                .http2_config
                .enable_connect_protocol
        );
        // どの要求にも 200 を返すルート（要求の処理まで届けば 200 になる）
        let m = testing::mesh(Opts {
            direct: Some((200, DIRECT_BODY)),
            ..Opts::default()
        });
        crate::runtime::block_on(async move {
            // トンネルのクライアントは END_STREAM を付けない。付いた形も同じに断る
            let r = testing::h2_raw(
                &m.ctx,
                None,
                &[(WS_ADMIN, false), (WS_ADMIN, true), (GET_ADMIN, true)],
            )
            .await;
            assert!(!r.connect_protocol, "{r:?}");
            let refused = Err(crate::http2::Http2ErrorCode::ProtocolError as u32);
            assert_eq!(r.results, [refused, refused, Ok(200)]);
            m
        });
    }

    /// 1 本だけ受け、要求のヘッダを渡して 200 を返す上流
    fn recording_upstream() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            let mut b = [0u8; 4096];
            while memchr::memmem::find(&buf, b"\r\n\r\n").is_none() {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                    _ => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).to_ascii_lowercase());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        });
        (addr, rx)
    }

    /// B-920 の観測: **もし**メッシュが拡張 CONNECT を広告したら（今の起動では起きない）どう扱うか。`:path` は認可（パスの
    /// 規則）にもルートの選択にも渡るが、`:protocol` は読まれず、(1) メソッドは CONNECT に見えるので、GET とパスで絞る拒否
    /// （HTTP/1.1 の WebSocket と、拡張 CONNECT を GET + Upgrade に直してから認可する Envoy では効く）が効かず、(2) HTTP/1.1 の
    /// 上流へは Upgrade でなく `CONNECT <path>` が届く。広告を有効にする前に、この 2 つを直す（この試験を書き換える）
    #[test]
    fn b920_what_an_advertised_extended_connect_would_do() {
        use crate::mesh::model::*;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let admin = || {
            RbacPermission::Path(StringMatcher {
                pattern: StrMatch::Prefix("/admin".into()),
                ignore_case: false,
            })
        };
        let deny = |p: RbacPermission| {
            vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
                action: RbacAction::Deny,
                policies: vec![(
                    "p".into(),
                    RbacPolicy {
                        permissions: vec![p],
                        principals: vec![RbacPrincipal::Any],
                    },
                )],
                shadow: false,
            }))]
        };
        let get = RbacPermission::Header(HeaderMatch {
            name: ":method".into(),
            kind: HeaderMatchKind::Str(StringMatcher::exact("GET")),
            invert: false,
            treat_missing_as_empty: false,
        });
        let (addr, seen) = recording_upstream();
        let by_path = testing::mesh(Opts {
            filters: deny(admin()),
            ..Opts::default()
        });
        let by_get_and_path = testing::mesh(Opts {
            filters: deny(RbacPermission::And(vec![get, admin()])),
            upstream: Some(addr),
            ..Opts::default()
        });
        let mut other_route = testing::mesh(Opts::default());
        {
            let ctx = Arc::get_mut(&mut other_route.ctx).unwrap();
            let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
            let RouteRef::Inline(t) = &mut hcm.routes else {
                unreachable!()
            };
            Arc::get_mut(t).unwrap().vhosts[0].routes[0].path = PathMatch::Prefix("/ok".into());
        }
        crate::runtime::block_on(async move {
            let on = || {
                Some(crate::http2::Http2Settings {
                    enable_connect_protocol: true,
                    ..Default::default()
                })
            };
            let r = testing::h2_raw(&by_path.ctx, on(), &[(WS_ADMIN, true)]).await;
            assert!(r.connect_protocol, "{r:?}");
            assert_eq!(r.results, [Ok(403)], "a path rule");
            let r = testing::h2_raw(&other_route.ctx, on(), &[(WS_ADMIN, true)]).await;
            assert_eq!(r.results, [Ok(404)], "the route is selected by the path");
            let r = testing::h2_raw(
                &by_get_and_path.ctx,
                on(),
                &[(GET_ADMIN, true), (WS_ADMIN, true)],
            )
            .await;
            assert_eq!(r.results, [Ok(403), Ok(200)], "a GET + path rule");
            (by_path, other_route, by_get_and_path)
        });
        let head = seen.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(head.starts_with("connect /admin/ws http/1.1\r\n"), "{head}");
        assert!(!head.contains("\r\nupgrade:"), "{head}");
        assert!(!head.contains("websocket"), "{head}");
    }

    /// パスが `/public/` で始まる要求だけを許可する認可（メソッドは見ない）
    fn allow_public_only() -> Vec<crate::mesh::model::HttpFilterCfg> {
        use crate::mesh::model::*;
        vec![HttpFilterCfg::Rbac(Arc::new(RbacCfg {
            action: RbacAction::Allow,
            policies: vec![(
                "public".into(),
                RbacPolicy {
                    permissions: vec![RbacPermission::Path(StringMatcher {
                        pattern: StrMatch::Prefix("/public/".into()),
                        ignore_case: false,
                    })],
                    principals: vec![RbacPrincipal::Any],
                },
            )],
            shadow: false,
        }))]
    }

    /// 上流が受けた要求の形: HTTP/2 は擬似ヘッダ、HTTP/1.1 は要求の行（小文字）。何も届いていなければ `None`
    enum Seen {
        H1(std::sync::mpsc::Receiver<String>),
        H2(std::sync::mpsc::Receiver<Vec<String>>),
    }

    impl Seen {
        fn upstream(proto: UpstreamProto) -> (std::net::SocketAddr, Self) {
            if proto == UpstreamProto::Http2 {
                let (addr, rx) = testing::recording_h2_upstream(1);
                (addr, Self::H2(rx))
            } else {
                let (addr, rx) = recording_upstream();
                (addr, Self::H1(rx))
            }
        }

        /// クライアントが応答を受けた後に呼ぶ（届いた要求は、上流が応答の前に渡している）
        fn take(&self) -> Option<Vec<String>> {
            match self {
                Self::H1(rx) => rx
                    .try_recv()
                    .ok()
                    .map(|h| vec![h.lines().next().unwrap_or("").to_string()]),
                Self::H2(rx) => rx.try_recv().ok().map(|f| {
                    f.into_iter()
                        .filter(|l| l.starts_with(':'))
                        .collect::<Vec<_>>()
                }),
            }
        }
    }

    /// B-941: パスだけで許可する認可の下で、`:path` の在る CONNECT は認可の前に断り、上流へ届かない（以前は規則を通り、HTTP/2 の
    /// 上流へパスの無い CONNECT〈`:authority` へのトンネルの要求〉が届いた）。同じ接続の次の要求は続く。素の CONNECT は Envoy の
    /// 形だけが受け、形を変えずに送る（Linkerd の形は断る）
    #[test]
    fn b941_connect_with_a_path_does_not_pass_a_path_rule() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        type Reqs = &'static [(testing::Fields, bool)];
        const PLAIN: Reqs = &[(
            &[(b":method", b"CONNECT"), (b":authority", b"internal:22")],
            true,
        )];
        const PUBLIC: testing::Fields = &[
            (b":method", b"CONNECT"),
            (b":scheme", b"http"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        const GET: testing::Fields = &[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        const PRIVATE: Reqs = &[(
            &[
                (b":method", b"CONNECT"),
                (b":scheme", b"http"),
                (b":path", b"/private/x"),
                (b":authority", b"internal:22"),
            ],
            true,
        )];
        const REFUSED: Result<u16, u32> = Err(crate::http2::Http2ErrorCode::ProtocolError as u32);
        const GET_SEEN: &[&str] = &[
            ":method: GET",
            ":scheme: http",
            ":authority: internal:22",
            ":path: /public/x",
        ];
        const TUNNEL: &[&str] = &[":method: CONNECT", ":authority: internal:22"];
        for linkerd in [false, true] {
            let _allow = crate::http2::connection::AllowConnectForTest::set(!linkerd);
            for proto in [UpstreamProto::Http1, UpstreamProto::Http2] {
                let h2_up = proto == UpstreamProto::Http2;
                // （名前, 認可を掛けるか, 要求, 応答, 上流に届く形）
                type Results = &'static [Result<u16, u32>];
                let cases: [(&str, bool, Reqs, Results, Option<&[&str]>); 6] = [
                    (
                        "plain, no rule",
                        false,
                        PLAIN,
                        if linkerd { &[REFUSED] } else { &[Ok(200)] },
                        match (linkerd, h2_up) {
                            (true, _) => None,
                            (false, true) => Some(TUNNEL),
                            (false, false) => Some(&["connect  http/1.1"]),
                        },
                    ),
                    (
                        "plain, path rule",
                        true,
                        PLAIN,
                        if linkerd { &[REFUSED] } else { &[Ok(403)] },
                        None,
                    ),
                    (
                        "with an allowed path",
                        true,
                        &[(PUBLIC, true)],
                        &[REFUSED],
                        None,
                    ),
                    // トンネルのクライアントは END_STREAM を付けない
                    (
                        "with an allowed path, not ended",
                        true,
                        &[(PUBLIC, false)],
                        &[REFUSED],
                        None,
                    ),
                    (
                        "with an allowed path, then GET",
                        true,
                        &[(PUBLIC, true), (GET, true)],
                        &[REFUSED, Ok(200)],
                        Some(if h2_up {
                            GET_SEEN
                        } else {
                            &["get /public/x http/1.1"]
                        }),
                    ),
                    ("with a refused path", true, PRIVATE, &[REFUSED], None),
                ];
                for (name, rule, reqs, want, want_seen) in cases {
                    let at = format!("linkerd={linkerd} upstream={proto:?}: {name}");
                    let (addr, seen) = Seen::upstream(proto);
                    let mut m = testing::mesh(Opts {
                        filters: if rule {
                            allow_public_only()
                        } else {
                            Vec::new()
                        },
                        upstream: Some(addr),
                        proto,
                        ..Opts::default()
                    });
                    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
                    Arc::get_mut(&mut ctx.hcm).unwrap().linkerd = linkerd;
                    let (r, _m) = crate::runtime::block_on(async move {
                        (testing::h2_raw(&m.ctx, None, reqs).await, m)
                    });
                    assert_eq!(r.results, want, "{at}");
                    let got = seen.take();
                    let got: Option<Vec<&str>> =
                        got.as_ref().map(|v| v.iter().map(String::as_str).collect());
                    assert_eq!(got.as_deref(), want_seen, "{at}");
                }
            }
        }
    }

    /// B-941: HTTP/1.1 の下流の CONNECT は、要求先の形によらず 400 で、上流へ届かない（以前は origin 形式・絶対形式がパスの
    /// 規則を通り、HTTP/2 の上流へパスの無い CONNECT が届いた）
    #[test]
    fn b941_http1_connect_is_refused() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const ORIGIN: &[u8] = b"CONNECT /public/x HTTP/1.1\r\nhost: internal:22\r\n\r\n";
        const ABSOLUTE: &[u8] =
            b"CONNECT http://internal:22/public/x HTTP/1.1\r\nhost: internal:22\r\n\r\n";
        const AUTHORITY: &[u8] = b"CONNECT internal:22 HTTP/1.1\r\nhost: internal:22\r\n\r\n";
        const GET: &[u8] = b"GET /public/x HTTP/1.1\r\nhost: internal:22\r\n\r\n";
        for (linkerd, proto) in [
            (false, UpstreamProto::Http1),
            (false, UpstreamProto::Http2),
            (true, UpstreamProto::Http1),
            (true, UpstreamProto::Http2),
        ] {
            let h2_up = proto == UpstreamProto::Http2;
            let get: &[&str] = if h2_up {
                &[
                    ":method: GET",
                    ":scheme: http",
                    ":authority: internal:22",
                    ":path: /public/x",
                ]
            } else {
                &["get /public/x http/1.1"]
            };
            let cases: [(&'static [u8], u16, Option<&[&str]>); 4] = [
                (ORIGIN, 400, None),
                (ABSOLUTE, 400, None),
                (AUTHORITY, 400, None),
                (GET, 200, Some(get)),
            ];
            for (req, status, want_seen) in cases {
                let at = format!(
                    "linkerd={linkerd} upstream={proto:?}: {}",
                    String::from_utf8_lossy(req)
                );
                let (addr, seen) = Seen::upstream(proto);
                let mut m = testing::mesh(Opts {
                    filters: allow_public_only(),
                    upstream: Some(addr),
                    proto,
                    ..Opts::default()
                });
                let ctx = Arc::get_mut(&mut m.ctx).unwrap();
                Arc::get_mut(&mut ctx.hcm).unwrap().linkerd = linkerd;
                let (r, _m) = crate::runtime::block_on(async move {
                    (testing::h1_exchange(&m.ctx, &[req]).await, m)
                });
                assert_eq!(r[0].status, status, "{at}");
                let got = seen.take();
                let got: Option<Vec<&str>> =
                    got.as_ref().map(|v| v.iter().map(String::as_str).collect());
                assert_eq!(got.as_deref(), want_seen, "{at}");
            }
        }
    }

    /// 上流に届く、パスの無い CONNECT（擬似ヘッダだけ）
    fn tunnel(authority: &str) -> Option<Vec<String>> {
        Some(vec![
            ":method: CONNECT".into(),
            format!(":authority: {authority}"),
        ])
    }

    /// B-941: 正しい形の素の CONNECT（入口を通る）が、パスを書き換えるルート（`prefix_rewrite`）に当たっても、HTTP/2 の上流へ
    /// `:method`・`:authority` だけで送る。形を理由に上流の側で断ると、クライアントは CONNECT を繰り返すだけで健全な上流を外れ値
    /// 検出で外せる（1 回の失敗で外す設定で、何回送っても外れない）
    #[test]
    fn b941_repeated_connect_does_not_eject_the_endpoint() {
        use crate::mesh::model::{RouteAction, RouteRef};
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        const N: usize = 5;
        let _allow = crate::http2::connection::AllowConnectForTest::set(true);
        let (addr, rx) = testing::recording_h2_upstream(N);
        let seen = Seen::H2(rx);
        let mut m = testing::mesh(Opts {
            upstream: Some(addr),
            proto: UpstreamProto::Http2,
            consecutive_5xx: 1,
            consecutive_gateway: 1,
            ..Opts::default()
        });
        {
            let ctx = Arc::get_mut(&mut m.ctx).unwrap();
            let RouteRef::Inline(t) = &mut Arc::get_mut(&mut ctx.hcm).unwrap().routes else {
                unreachable!()
            };
            let route = &mut Arc::get_mut(t).unwrap().vhosts[0].routes[0];
            let RouteAction::Forward(f) = &mut route.action else {
                unreachable!()
            };
            Arc::get_mut(f).unwrap().prefix_rewrite = Some(Bytes::from_static(b"/v2"));
        }
        crate::runtime::block_on(async move {
            for i in 1..=N {
                let r = testing::h2_raw(
                    &m.ctx,
                    None,
                    &[(
                        &[(b":method", b"CONNECT"), (b":authority", b"internal:22")],
                        true,
                    )],
                )
                .await;
                assert!(!m.ejected(), "CONNECT {i} counts as an upstream failure");
                assert_eq!(r.results, [Ok(200)], "CONNECT {i}: the upstream response");
                assert_eq!(seen.take(), tunnel("internal:22"), "CONNECT {i}");
            }
            assert_eq!(seen.take(), None, "one upstream request for each CONNECT");
            m
        });
    }

    /// B-941: メソッドを CONNECT に書き換える Proxy-Wasm のフィルタの要求（下流は HTTP/2・HTTP/1.1 の GET）も、HTTP/2 の上流へ
    /// `:method`・`:authority` だけで届き、上流の失敗に数えない
    #[cfg(feature = "wasm")]
    #[test]
    fn b941_filter_rewriting_the_method_to_connect_reaches_the_upstream() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let (addr, rx) = testing::recording_h2_upstream(2);
        let seen = Seen::H2(rx);
        let m = fixture::mesh_with(
            &[(fixture::TO_CONNECT, fixture::PASS)],
            Opts {
                upstream: Some(addr),
                proto: UpstreamProto::Http2,
                consecutive_5xx: 1,
                consecutive_gateway: 1,
                ..Opts::default()
            },
        );
        crate::runtime::block_on(async move {
            let r = h2_request(&m.ctx, b"GET", false).await;
            assert!(!m.ejected(), "HTTP/2 client: counts as an upstream failure");
            assert_eq!(r.status, 200, "HTTP/2 client");
            assert_eq!(seen.take(), tunnel("svc"), "HTTP/2 client");
            let r = testing::h1_exchange(&m.ctx, &[b"GET /x HTTP/1.1\r\nhost: svc\r\n\r\n"]).await;
            assert!(
                !m.ejected(),
                "HTTP/1.1 client: counts as an upstream failure"
            );
            assert_eq!(r[0].status, 200, "HTTP/1.1 client");
            assert_eq!(seen.take(), tunnel("svc"), "HTTP/1.1 client");
            m
        });
    }
}
