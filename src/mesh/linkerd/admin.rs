//! Linkerd のプロキシの管理ポート（4191。F-223）: `/ready`（証明書が届いた）・`/live`・`/metrics`・
//! `/shutdown`（`LINKERD2_PROXY_SHUTDOWN_ENDPOINT_ENABLED`）・`/env.json`・`/proxy-log-level`。
//!
//! メッシュの Pod（viz の Prometheus 等）は相手のプロキシ経由で mTLS（HTTP/2 に昇格することもある）で来るので、
//! データプレーンのワーカーで受ける（自分の ID の TLS を終端し、HTTP/1.1・HTTP/2 の両方に答える）。
//!
//! 認可（linkerd2-proxy と同じ）: `/live`・`/ready` は誰にでも答える（kubelet のプローブ）。`/shutdown`・`/env.json`・
//! `/proxy-log-level` はポッドの中（ループバック）からだけ受ける。それ以外（`/metrics`）は、ポッドの外からなら管理ポートの
//! inbound のポリシー（Server・HTTPRoute・AuthorizationPolicy。届かなければ既定のポリシー）で認可する。
// B-446: 以前は管理ポートのポリシーを見ず、`/metrics`・`/proxy-log-level` を誰にでも返していた（既定のポリシーが
// deny・all-authenticated のクラスタでも、Pod の IP へ届けば要求の宛先・相手の ID・宛先の Pod のラベルが読めた）

use super::discovery::{InCfg, InProto};
use crate::mesh::detect::{self, Detected};
use crate::mesh::l7::ReqView;
use crate::mesh::model::Direction;
use crate::mesh::server::DownStream;
use crate::proxy::{H2RequestCtx, H2RespMsg, H2Service};
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
use crate::runtime::tcp::TcpStream;
use crate::stream_channel::{Notify, Receiver, Sender};
use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// 管理ポートへの接続。
pub async fn serve(cfg: &super::env::Config, stream: TcpStream, peer: SocketAddr, dst: SocketAddr) {
    let (det, initial) = detect::sniff(&stream, Some(Duration::from_secs(10))).await;
    let (mut ds, acc, client_id) = match det {
        Detected::Closed => return,
        Detected::Tls { sni: Some(sni), .. } if sni == cfg.local_name => {
            let Some((mut ds, id)) = super::conn::accept_tls(stream, initial, peer).await else {
                return;
            };
            let rest = if ds.alpn_protocol() == Some(super::proto::TRANSPORT_ALPN) {
                match super::conn::read_transport_header(&mut ds).await {
                    Some((_, rest)) => rest,
                    None => return,
                }
            } else {
                Vec::new()
            };
            (ds, rest, id)
        }
        _ => match crate::mesh::server::plain(stream, initial).await {
            Ok(ds) => (ds, Vec::new(), None),
            Err(_) => return,
        },
    };
    let who = Arc::new(AdminPeer {
        peer,
        dst,
        client_id,
    });
    let (det, acc) = super::conn::read_classify(&mut ds, acc, super::conn::DETECT_TIMEOUT).await;
    match det {
        Detected::H2c => serve_h2(ds, acc, who).await,
        Detected::Http1 => serve_h1(ds, acc, &who).await,
        _ => {}
    }
}

/// ポッドの中（ループバック。IPv4 射影も含む）からの接続か
fn is_local(ip: std::net::IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// ポッドの中からだけ受けるパス
fn loopback_only(path: &str) -> bool {
    matches!(path, "/shutdown" | "/env.json" | "/proxy-log-level")
}

/// 管理ポートの接続の相手（要求の認可に使う）
struct AdminPeer {
    peer: SocketAddr,
    dst: SocketAddr,
    /// mTLS の相手の ID（平文は `None`）
    client_id: Option<String>,
}

impl AdminPeer {
    /// 要求を管理ポートのポリシーで認可しなければならないか（プローブ・ループバック専用のパス・ポッドの中からは要らない）
    fn needs_policy(&self, path: &str) -> bool {
        !matches!(path, "/live" | "/ready") && !loopback_only(path) && !is_local(self.peer.ip())
    }

    /// 管理ポートの inbound のポリシーで要求を認可する（3 秒で届かなければ既定のポリシー）
    async fn policy_allows(
        &self,
        method: &[u8],
        target: &[u8],
        authority: &[u8],
        headers: &[(Bytes, Bytes)],
    ) -> bool {
        let Some(cfg) = super::conn::CONFIG.get() else {
            return false;
        };
        let port = cfg.admin_addr.port();
        let ic = match super::discovery::inbound_for_admin(port).await {
            Ok(Some(ic)) => ic,
            Ok(None) => Arc::new(super::discovery::default_inbound(cfg, port)),
            // B-1335: 待つ数の上限を超えた要求は許さない（既定のポリシーで通さない）
            Err(_) => return false,
        };
        self.allowed_by(&ic, method, target, authority, headers)
    }

    /// ポリシーの判定。HTTP の Server はルート（HTTPRoute）の認可、opaque・TLS の Server は接続の認可で見る
    fn allowed_by(
        &self,
        ic: &InCfg,
        method: &[u8],
        target: &[u8],
        authority: &[u8],
        headers: &[(Bytes, Bytes)],
    ) -> bool {
        if matches!(ic.proto, InProto::Opaque | InProto::Tls) {
            return super::conn::tcp_authorized(ic, self.dst, self.peer, self.client_id.as_deref());
        }
        let ctx = super::conn::ctx(
            ic.hcm.clone(),
            Direction::Inbound,
            self.dst,
            self.peer,
            self.client_id.clone(),
        );
        let req = ReqView {
            method,
            path: target,
            authority,
            headers,
            scheme: b"http",
        };
        crate::mesh::l7::route_authorized(&ctx, &req)
    }
}

/// HTTP/1.1 の要求のヘッダ（`Host`, その他）。ポリシーのルートの一致に使う
fn admin_head_fields(head: &[u8]) -> (Bytes, Vec<(Bytes, Bytes)>) {
    let mut hb = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut hb);
    let _ = req.parse(head);
    let mut authority = Bytes::new();
    let mut headers = Vec::with_capacity(req.headers.len());
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("host") {
            authority = Bytes::copy_from_slice(h.value);
        }
        headers.push((
            Bytes::copy_from_slice(h.name.as_bytes()),
            Bytes::copy_from_slice(h.value),
        ));
    }
    (authority, headers)
}

fn forbidden() -> (u16, &'static str, String) {
    (403, "text/plain", "forbidden\n".into())
}

async fn serve_h1(mut ds: DownStream, mut acc: Vec<u8>, who: &AdminPeer) {
    loop {
        let head_end = loop {
            if let Some(i) = memchr::memmem::find(&acc, b"\r\n\r\n") {
                break i + 4;
            }
            if acc.len() > 64 * 1024 {
                return;
            }
            let buf: Vec<u8> = Vec::with_capacity(4096);
            let (r, buf) =
                match crate::runtime::timeout(Duration::from_secs(60), ds.read(buf)).await {
                    Ok(r) => r,
                    Err(_) => return,
                };
            match r {
                Ok(0) | Err(_) => return,
                Ok(n) => acc.extend_from_slice(&buf[..n]),
            }
        };
        let (method, target, close, body_len) = match parse_admin_head(&acc[..head_end]) {
            Ok(h) => h,
            Err(None) => return,
            Err(Some(status)) => {
                let head = format!(
                    "HTTP/1.1 {} {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    status,
                    crate::mesh::httpcore::reason(status),
                );
                let _ = ds.write_all(head.into_bytes()).await;
                return;
            }
        };
        // 本文は読み捨てる（POST /shutdown 等）。B-393: 長さは parse_admin_head が上限で抑え、読み取りにも期限を付ける
        while acc.len() < head_end + body_len {
            let buf: Vec<u8> = Vec::with_capacity(4096);
            let (r, buf) =
                match crate::runtime::timeout(Duration::from_secs(60), ds.read(buf)).await {
                    Ok(r) => r,
                    Err(_) => return,
                };
            match r {
                Ok(0) | Err(_) => return,
                Ok(n) => acc.extend_from_slice(&buf[..n]),
            }
        }
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let permitted = if who.needs_policy(path) {
            let (authority, headers) = admin_head_fields(&acc[..head_end]);
            who.policy_allows(method.as_bytes(), target.as_bytes(), &authority, &headers)
                .await
        } else {
            true
        };
        acc.drain(..head_end + body_len);
        let (status, ctype, body) = if permitted {
            route(&method, path, query, who.peer.ip())
        } else {
            forbidden()
        };
        let head = format!(
            "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\n{}\r\n",
            status,
            crate::mesh::httpcore::reason(status),
            ctype,
            body.len(),
            if close { "connection: close\r\n" } else { "" }
        );
        let mut out = head.into_bytes();
        out.extend_from_slice(body.as_bytes());
        if ds.write_all(out).await.0.is_err() || close {
            return;
        }
    }
}

/// 管理ポートの要求の本文の上限（管理用の要求に本文は要らない。B-393）
const MAX_ADMIN_BODY: u64 = 64 * 1024;

/// 管理ポートの HTTP/1.1 の要求のヘッダを読む: (メソッド, 要求先, `Connection: close` か, 本文の長さ)。
/// 読めない要求は `Err(None)`（閉じる）、断る要求は `Err(Some(ステータス))`。
///
/// B-393: 本文の長さは厳格に読み（数字だけ）、上限を超えるものは 413、`Transfer-Encoding` の付いたもの・
/// 不正な長さは 400 にする。以前はクライアントの Content-Length の分を上限・期限なしに溜め、`head_end + 長さ`
/// が折り返すと同じ要求を際限なく処理し直していた。
fn parse_admin_head(head: &[u8]) -> Result<(String, String, bool, usize), Option<u16>> {
    let mut hb = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut hb);
    if !matches!(req.parse(head), Ok(httparse::Status::Complete(_))) {
        return Err(None);
    }
    let close = req.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("connection") && h.value.eq_ignore_ascii_case(b"close")
    });
    if req
        .headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(Some(400));
    }
    let mut len: Option<u64> = None;
    for h in req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("content-length"))
    {
        match crate::http_utils::parse_content_length(h.value) {
            Some(n) if len.is_none_or(|l| l == n) => len = Some(n),
            _ => return Err(Some(400)),
        }
    }
    let len = len.unwrap_or(0);
    if len > MAX_ADMIN_BODY {
        return Err(Some(413));
    }
    Ok((
        req.method.unwrap_or("GET").to_string(),
        req.path.unwrap_or("/").to_string(),
        close,
        len as usize,
    ))
}

/// HTTP/2 の管理ポートの要求の処理（要求の認可に接続の相手を使う）
struct AdminH2 {
    who: Arc<AdminPeer>,
}

impl H2Service for AdminH2 {
    fn streaming_plan<S>(
        &self,
        _conn: &crate::http2::Http2Connection<S>,
        _stream_id: u32,
        _client_ip: &str,
        _client_socket_addr: SocketAddr,
    ) -> crate::proxy::H2StreamPlan
    where
        S: AsyncReadRent + AsyncWriteRentExt + Unpin,
    {
        crate::proxy::H2StreamPlan::BUFFERED
    }

    fn spawn(
        &self,
        ctx: H2RequestCtx,
        _req_rx: Option<Receiver<Bytes>>,
        resp_tx: Sender<H2RespMsg>,
        notify: Notify,
    ) {
        let method = String::from_utf8_lossy(&ctx.method).into_owned();
        let target = String::from_utf8_lossy(&ctx.path).into_owned();
        let orig_proto = ctx
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(b"l5d-orig-proto"));
        let who = self.who.clone();
        let path = target.split_once('?').map_or(target.as_str(), |(p, _)| p);
        let policy_req = who.needs_policy(path).then(|| {
            let headers: Vec<(Bytes, Bytes)> = ctx
                .headers
                .iter()
                .map(|h| (h.name.clone(), h.value.clone()))
                .collect();
            (ctx.authority.clone(), headers)
        });
        crate::runtime::spawn(async move {
            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            let permitted = match &policy_req {
                Some((authority, headers)) => {
                    who.policy_allows(method.as_bytes(), target.as_bytes(), authority, headers)
                        .await
                }
                None => true,
            };
            let (status, ctype, body) = if permitted {
                route(&method, path, query, who.peer.ip())
            } else {
                forbidden()
            };
            let mut headers = vec![
                (
                    Bytes::from_static(b"content-type"),
                    Bytes::from_static(ctype.as_bytes()),
                ),
                (
                    Bytes::from_static(b"content-length"),
                    Bytes::from(body.len().to_string()),
                ),
            ];
            if orig_proto {
                headers.push((
                    Bytes::from_static(b"l5d-orig-proto"),
                    Bytes::from_static(b"HTTP/1.1"),
                ));
            }
            let empty = body.is_empty();
            let ok = resp_tx
                .send(H2RespMsg::Head {
                    status,
                    headers,
                    end_stream: empty,
                })
                .await
                .is_ok();
            notify.notify();
            if ok && !empty {
                let _ = resp_tx.send(H2RespMsg::Body(Bytes::from(body))).await;
                notify.notify();
            }
            drop(resp_tx);
            notify.notify();
        });
    }
}

async fn serve_h2(ds: DownStream, acc: Vec<u8>, who: Arc<AdminPeer>) {
    let settings = crate::config::CURRENT_CONFIG
        .load()
        .http2_config
        .to_http2_settings();
    let mut conn = crate::http2::Http2Connection::new_with_initial_buffer(ds, settings, acc);
    if conn.handshake().await.is_err() {
        return;
    }
    let mut metric = crate::metrics::ActiveConnectionMetric::new(false);
    let ip = who.peer.ip().to_string();
    let client = crate::proxy::H2ClientConn::new(&ip, who.peer, conn.raw_fd());
    let svc = AdminH2 { who };
    let _ = crate::proxy::handle_http2_requests_with(
        &mut conn,
        client.client(),
        &mut metric,
        None,
        &svc,
    )
    .await;
}

pub fn route(
    method: &str,
    path: &str,
    _query: &str,
    peer: std::net::IpAddr,
) -> (u16, &'static str, String) {
    let cfg = super::conn::CONFIG.get();
    // `/shutdown`・`/env.json`・`/proxy-log-level` はポッドの中（ループバック）からだけ受ける（linkerd2-proxy と同じ）。
    // 管理ポートは 0.0.0.0 で待つので、以前はクラスタ内のどこからでも止め・設定を読めた
    // （F-236 の再走査の F8。`/proxy-log-level` は B-446）。IPv4 射影のループバックもループバックとして扱う。
    match path {
        p if loopback_only(p) && !is_local(peer) => forbidden(),
        "/ready" => {
            if super::identity::READY.load(Ordering::Relaxed) {
                (200, "text/plain", "ready\n".into())
            } else {
                (503, "text/plain", "not ready\n".into())
            }
        }
        "/live" => (200, "text/plain", "live\n".into()),
        "/metrics" => (200, "text/plain; version=0.0.4", super::metrics::text()),
        "/shutdown" if method == "POST" => {
            if cfg.is_some_and(|c| c.shutdown_enabled) {
                crate::mesh::state::state()
                    .draining
                    .store(true, Ordering::Relaxed);
                crate::config::SHUTDOWN_FLAG.store(true, Ordering::Relaxed);
                (200, "text/plain", "shutdown\n".into())
            } else {
                (
                    404,
                    "text/plain",
                    "shutdown endpoint is not enabled\n".into(),
                )
            }
        }
        "/env.json" => {
            let mut m = serde_json::Map::new();
            for (k, v) in std::env::vars() {
                if k.starts_with("LINKERD2_PROXY_") {
                    m.insert(k, serde_json::Value::String(v));
                }
            }
            (
                200,
                "application/json",
                serde_json::Value::Object(m).to_string(),
            )
        }
        "/proxy-log-level" => (
            200,
            "text/plain",
            cfg.map(|c| c.log.clone()).unwrap_or_default(),
        ),
        _ => (404, "text/plain", "not found\n".into()),
    }
}

#[cfg(test)]
mod admin_access_tests {
    use super::*;

    /// B-393: 本文の長さは上限付きで厳格に読む（溜め続けない・足し算を溢れさせない）
    #[test]
    fn admin_head_bounds_the_body() {
        let ok = parse_admin_head(b"POST /shutdown HTTP/1.1\r\nContent-Length: 3\r\n\r\n").unwrap();
        assert_eq!(
            (ok.0.as_str(), ok.1.as_str(), ok.2, ok.3),
            ("POST", "/shutdown", false, 3)
        );
        let ok = parse_admin_head(b"GET /ready HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(ok.2);
        assert_eq!(ok.3, 0);
        assert_eq!(
            parse_admin_head(b"POST /ready HTTP/1.1\r\nContent-Length: 100000000000\r\n\r\n"),
            Err(Some(413))
        );
        assert_eq!(
            parse_admin_head(
                b"GET /metrics HTTP/1.1\r\nContent-Length: 18446744073709551556\r\n\r\n"
            ),
            Err(Some(413))
        );
        assert_eq!(
            parse_admin_head(b"GET / HTTP/1.1\r\nContent-Length: +1\r\n\r\n"),
            Err(Some(400))
        );
        assert_eq!(
            parse_admin_head(b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"),
            Err(Some(400))
        );
        assert_eq!(
            parse_admin_head(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Err(Some(400))
        );
        assert_eq!(parse_admin_head(b"\x00\r\n\r\n"), Err(None));
    }

    /// F-236 の再走査の F8: `/shutdown`・`/env.json` はループバックからだけ受ける
    #[test]
    fn shutdown_and_env_are_loopback_only() {
        let remote: std::net::IpAddr = "10.1.2.3".parse().unwrap();
        assert_eq!(route("POST", "/shutdown", "", remote).0, 403);
        assert_eq!(route("GET", "/env.json", "", remote).0, 403);
        assert_eq!(route("GET", "/proxy-log-level", "", remote).0, 403);
        let mapped: std::net::IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(route("GET", "/env.json", "", mapped).0, 200);
        assert_eq!(route("GET", "/proxy-log-level", "", mapped).0, 200);
        assert_eq!(route("GET", "/live", "", remote).0, 200);
    }

    /// B-1335: 管理ポートの要求は自分の枠だけを使い、超えた要求は、既定のポリシーが許しても断る
    #[test]
    fn b1335_an_admin_request_over_its_cap_is_refused() {
        use super::super::discovery::{default_inbound, Waiter, Waiting};
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let cfg = super::super::conn::CONFIG
            .get_or_init(|| Arc::new(super::super::env::Config::for_test("all-unauthenticated")));
        let who = AdminPeer {
            peer: "10.1.2.3:40000".parse().unwrap(),
            dst: "10.0.0.5:4191".parse().unwrap(),
            client_id: None,
        };
        // 既定のポリシーはこの要求を許す（下で断るのは、枠のため）
        let default = default_inbound(cfg, cfg.admin_addr.port());
        assert!(who.allowed_by(&default, b"GET", b"/metrics", b"a", &[]));
        let fill = |kind: Waiter| -> Vec<Waiting> {
            std::iter::from_fn(|| Waiting::enter(kind)).collect()
        };
        crate::runtime::block_on(async move {
            // 受ける側の接続の枠を埋めても、管理ポートの要求は待てる（すぐには返らない）
            let inbound = fill(Waiter::Inbound);
            let mut waiting = Box::pin(who.policy_allows(b"GET", b"/metrics", b"a", &[]));
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(waiting.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            drop(waiting);
            drop(inbound);
            let held = fill(Waiter::Admin);
            assert_eq!(held.len(), 64);
            assert!(!who.policy_allows(b"GET", b"/metrics", b"a", &[]).await);
        });
        crate::runtime::shutdown_thread();
    }

    /// B-446: ポッドの外からの `/metrics` は管理ポートのポリシーで認可する（プローブ・ループバックは見ない）
    #[test]
    fn admin_policy_gates_metrics() {
        let dst: SocketAddr = "10.0.0.5:4191".parse().unwrap();
        let peer = |ip: &str, id: Option<&str>| AdminPeer {
            peer: SocketAddr::new(ip.parse().unwrap(), 40000),
            dst,
            client_id: id.map(str::to_string),
        };
        let remote = peer("10.1.2.3", None);
        let meshed = peer(
            "10.1.2.3",
            Some("prometheus.linkerd-viz.serviceaccount.identity.linkerd.cluster.local"),
        );
        assert!(remote.needs_policy("/metrics"));
        assert!(!remote.needs_policy("/live") && !remote.needs_policy("/ready"));
        // ループバック専用のパスは route が断る
        assert!(!remote.needs_policy("/shutdown") && !remote.needs_policy("/proxy-log-level"));
        assert!(!peer("127.0.0.1", None).needs_policy("/metrics"));
        assert!(!peer("::ffff:127.0.0.1", None).needs_policy("/metrics"));

        let check = |policy: &str, who: &AdminPeer| {
            let cfg = super::super::env::Config::for_test(policy);
            let ic = super::super::discovery::default_inbound(&cfg, 4191);
            who.allowed_by(&ic, b"GET", b"/metrics", b"10.0.0.5:4191", &[])
        };
        assert!(check("all-unauthenticated", &remote));
        assert!(!check("all-authenticated", &remote));
        assert!(check("all-authenticated", &meshed));
        assert!(!check("deny", &meshed));
        assert!(!check("deny", &remote));
    }
}
