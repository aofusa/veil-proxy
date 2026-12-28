//! Linkerd の inbound（4143）と outbound（4140）の接続の処理（F-223）。
//!
//! - outbound: 元の宛先のポリシー（[`super::discovery::outbound`]）で HTTP なら HTTP の処理（ルート・
//!   バックエンドの選択・相手のプロキシへの mTLS・HTTP/2 への昇格）、それ以外は L4 で転送する（TLS のルートは
//!   ClientHello の SNI で選び、TLS でない接続・SNI の無い接続は閉じる）。ポリシーが拒否する接続・当たるルートの無い接続は、上流へ繋がずに閉じる。
//! - inbound: 自分の ID を SNI にした TLS は終端し（相手の ID は `l5d-client-id`）、ALPN が
//!   `transport.l5d.io/v1` なら最初の transport header で本来のポートを知る。ポートのポリシーの認可を
//!   見て、アプリ（元の宛先）へ送る。それ以外（平文・アプリ自身の TLS）はそのまま。HTTP と宣言したポートへは、
//!   どの道で来た接続も HTTP の処理を通す（HTTP でない接続は断る）。

use super::discovery::{self, InCfg, InProto, OutCfg};
use super::env::Config;
use super::proto as p;
use crate::mesh::detect::{self, Detected};
use crate::mesh::httpcore::LogError;
use crate::mesh::l7::ConnCtx;
use crate::mesh::model::*;
use crate::mesh::server::DownStream;
use crate::runtime::handle::AsRawFd;
use crate::runtime::io::AsyncReadRent;
use crate::runtime::tcp::TcpStream;
use once_cell::sync::OnceCell;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub static CONFIG: OnceCell<Arc<Config>> = OnceCell::new();

/// プロトコルの検出の待ちの既定（10 秒。ポリシーの `Detect.timeout` が無い時。サーバが先に話すプロトコルは opaque に倒す）
pub(super) const DETECT_TIMEOUT: Duration = Duration::from_secs(10);

/// ワーカーが受けた接続（`laddr` で inbound / outbound を分ける）。
pub async fn handle(stream: TcpStream, peer: SocketAddr, laddr: SocketAddr) {
    let _cx = crate::mesh::stats::CxGuard::new();
    let _ = stream.set_nodelay(true);
    let Some(cfg) = CONFIG.get().cloned() else {
        return;
    };
    let fd = stream.as_raw_fd();
    // 宛先は SO_ORIGINAL_DST（getsockopt 1 本）。取れないときだけ getsockname
    let dst = crate::mesh::net::original_dst(fd)
        .unwrap_or_else(|| crate::mesh::net::local_addr(fd).unwrap_or(laddr));
    if laddr.port() == cfg.outbound_addr.port() {
        outbound(&cfg, stream, peer, dst).await;
    } else if laddr.port() == cfg.admin_addr.port() {
        super::admin::serve(&cfg, stream, peer, dst).await;
    } else if laddr.port() == cfg.control_addr.port() {
        super::tap::serve(&cfg, stream, peer).await;
    } else {
        inbound(&cfg, stream, peer, dst).await;
    }
}

pub(super) fn ctx(
    hcm: Arc<HttpCm>,
    direction: Direction,
    dst: SocketAddr,
    peer: SocketAddr,
    client_id: Option<String>,
) -> Arc<ConnCtx> {
    Arc::new(ConnCtx {
        hcm,
        direction,
        orig_dst: Some(dst),
        peer,
        tls: client_id.is_some(),
        peer_principal: client_id.as_deref().map(Arc::from),
        peer_cert_hash: None,
        peer_dns: client_id.into_iter().collect(),
        sni: None,
        relookup: None,
        table_version: 0,
        // Linkerd は自分のメトリクス（linkerd::metrics）を数える
        stats: false,
    })
}

async fn serve_http(ds: DownStream, initial: Vec<u8>, h2: bool, c: Arc<ConnCtx>) {
    if h2 {
        crate::mesh::h2::serve(ds, initial, c).await;
    } else {
        crate::mesh::http1::serve(ds, initial, c).await;
    }
}

/// L4 で転送する（`dst` は元の宛先。ORIGINAL_DST のクラスタはそこへ、それ以外はバックエンドへ）。
async fn relay(mut ds: DownStream, tp: &TcpProxyCfg, dst: SocketAddr) {
    let Some(slot) = tp.pick().cloned() else {
        ftlog::debug!("[linkerd] tcp to {} refused by the policy", dst);
        return;
    };
    let picked = match crate::mesh::upstream::pick(&slot, Some(dst), None, &[]) {
        Ok(p) => p,
        Err(_) => {
            ftlog::debug!("[linkerd] tcp to {}: no endpoint in {}", dst, slot.name);
            return;
        }
    };
    picked.begin();
    let mut up =
        match crate::mesh::upstream::connect(&picked, crate::mesh::upstream::Alpn::Tcp).await {
            Ok(u) => u,
            Err(e) => {
                picked.end(false, true);
                ftlog::debug!(
                    "[linkerd] tcp connect to {} failed: {}",
                    picked.addr,
                    LogError(&e)
                );
                return;
            }
        };
    let _ = crate::mesh::tcp::relay(&mut ds, &mut up, Duration::from_secs(3600)).await;
    picked.end(false, false);
}

pub(super) async fn outbound(cfg: &Config, stream: TcpStream, peer: SocketAddr, dst: SocketAddr) {
    // 自分自身への接続（ループ）は受けない
    if dst.port() == cfg.outbound_addr.port() && dst.ip().is_loopback() {
        return;
    }
    let oc = discovery::outbound(dst).await;
    // B-1035: 検出の宛先の期限は、ポリシーの値
    let within = match oc.as_deref() {
        Some(OutCfg::Http { detect_timeout, .. }) => Some(*detect_timeout),
        Some(OutCfg::Tls(_)) => Some(DETECT_TIMEOUT),
        _ => None,
    };
    let (det, initial) = match within {
        Some(t) => detect::sniff(&stream, Some(t)).await,
        None => (Detected::Other, Vec::new()),
    };
    if det == Detected::Closed {
        return;
    }
    let Ok(ds) = crate::mesh::server::plain(stream, initial).await else {
        return;
    };
    match oc.as_deref() {
        Some(OutCfg::Http { hcm, opaque, .. }) => match det {
            Detected::Http1 | Detected::H2c => {
                let c = ctx(hcm.clone(), Direction::Outbound, dst, peer, None);
                serve_http(ds, Vec::new(), det == Detected::H2c, c).await;
            }
            _ => match opaque {
                Some(tp) => relay(ds, tp, dst).await,
                // HTTP だけの宛先。ポリシーに無い L4 の素通しにしない（B-1021）
                None if det.is_tls() => {
                    ftlog::debug!("[linkerd] TLS from {} to HTTP-only {} refused", peer, dst);
                }
                // HTTP と見分けられない接続。HTTP の処理が 400 で断る
                None => {
                    let c = ctx(hcm.clone(), Direction::Outbound, dst, peer, None);
                    serve_http(ds, Vec::new(), false, c).await;
                }
            },
        },
        Some(OutCfg::Tls(routes)) => {
            // 許可は TLS の接続へのもの。TLS でない接続・SNI の無い接続は、条件の無いルートにも当てない（B-1021）
            let tp = match &det {
                Detected::Tls { sni: Some(sni), .. } => routes.find(sni),
                _ => None,
            };
            match tp {
                Some(tp) => relay(ds, tp, dst).await,
                None => ftlog::debug!("[linkerd] no TLS route to {} for {:?}", dst, det),
            }
        }
        Some(OutCfg::Opaque(tp)) => relay(ds, tp, dst).await,
        // B-1151: ポリシーが届いていない。拒否や mTLS を外さないよう、元の宛先へ平文で送らずに閉じる
        None => ftlog::debug!("[linkerd] {} to {} closed: no policy yet", peer, dst),
    }
}

/// TLS を終端した後の先頭を読んで分類する。`timeout` は検出の全体の期限（[`detect::sniff`] と同じ。B-1159）。
pub(super) async fn read_classify(
    ds: &mut DownStream,
    mut acc: Vec<u8>,
    timeout: Duration,
) -> (Detected, Vec<u8>) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(d) = detect::classify(&acc) {
            return (d, acc);
        }
        if acc.len() > 64 * 1024 {
            return (Detected::Other, acc);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return (detect::undecided(&acc), acc);
        }
        let buf: Vec<u8> = Vec::with_capacity(4096);
        let (r, buf) = match crate::runtime::timeout(left, ds.read(buf)).await {
            Ok(r) => r,
            Err(_) => return (detect::undecided(&acc), acc),
        };
        match r {
            Ok(0) | Err(_) => {
                let d = if acc.is_empty() {
                    Detected::Closed
                } else {
                    Detected::Other
                };
                return (d, acc);
            }
            Ok(n) => acc.extend_from_slice(&buf[..n]),
        }
    }
}

/// opaque transport の transport header を読む（残りのバイトも返す）。
pub(super) async fn read_transport_header(
    ds: &mut DownStream,
) -> Option<(p::TransportHeader, Vec<u8>)> {
    let mut acc: Vec<u8> = Vec::new();
    loop {
        match p::TransportHeader::decode_prefaced(&acc) {
            Ok(Some((h, used))) => return Some((h, acc.split_off(used))),
            Ok(None) => {}
            Err(e) => {
                ftlog::debug!("[linkerd] transport header: {}", e);
                return None;
            }
        }
        let buf: Vec<u8> = Vec::with_capacity(1024);
        let (r, buf) = crate::runtime::timeout(Duration::from_secs(10), ds.read(buf))
            .await
            .ok()?;
        match r {
            Ok(0) | Err(_) => return None,
            Ok(n) => acc.extend_from_slice(&buf[..n]),
        }
    }
}

/// 自分の ID の TLS を終端する（相手の ID は DNS の SAN）。
pub(super) async fn accept_tls(
    stream: TcpStream,
    initial: Vec<u8>,
    peer: SocketAddr,
) -> Option<(DownStream, Option<String>)> {
    accept_tls_with(server_config(), stream, initial, peer).await
}

async fn accept_tls_with(
    config: Arc<rustls::ServerConfig>,
    stream: TcpStream,
    initial: Vec<u8>,
    peer: SocketAddr,
) -> Option<(DownStream, Option<String>)> {
    let accept = async {
        #[cfg(veil_ktls)]
        {
            crate::ktls_rustls::accept_with_peer_cert(
                stream,
                config,
                false,
                true,
                false,
                Some(initial),
            )
            .await
        }
        #[cfg(not(veil_ktls))]
        {
            crate::simple_tls::accept_with_peer_cert(stream, config, Some(initial)).await
        }
    };
    let (ds, cert) = match crate::runtime::timeout(ACCEPT_TIMEOUT, accept).await {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => {
            ftlog::debug!("[linkerd] TLS from {} failed: {}", peer, e);
            return None;
        }
        Err(_) => return None,
    };
    // B-1244: 相手の SAN は、身元にする・ヘッダとラベルに書く前にここで 1 回調べる
    if let Err(e) = crate::mesh::identity::check_peer_names(cert.as_deref()) {
        ftlog::debug!("[linkerd] TLS from {} failed: {}", peer, e);
        return None;
    }
    let client_id = cert.as_deref().and_then(|c| {
        crate::mesh::identity::parse_sans(c)
            .into_iter()
            .find_map(|s| match s {
                crate::mesh::identity::San::Dns(d) => Some(d),
                _ => None,
            })
    });
    Some((ds, client_id))
}

/// 受け口の TLS のハンドシェイクの期限。`identity::RESUMPTION_SETTLE` はこれより長くする（B-705。`const` の検査がある）。
pub(crate) const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

fn server_config() -> Arc<rustls::ServerConfig> {
    static CFG: OnceCell<Arc<rustls::ServerConfig>> = OnceCell::new();
    CFG.get_or_init(|| {
        crate::mesh::identity::server_config(
            super::CERT,
            Some(super::ROOTS),
            Vec::new(),
            false,
            &[p::TRANSPORT_ALPN.to_vec()],
        )
        .expect("linkerd server TLS config")
    })
    .clone()
}

/// プロキシ自身が受けるポート（inbound・outbound・管理・tap）
fn proxy_ports(cfg: &Config) -> [u16; 4] {
    [
        cfg.inbound_addr.port(),
        cfg.outbound_addr.port(),
        cfg.admin_addr.port(),
        cfg.control_addr.port(),
    ]
}

/// transport のヘッダの宛先のポート。0・範囲外・プロキシ自身のポートは `None`（中継しない）
fn transport_target_port(proxy_ports: &[u16], port: i32) -> Option<u16> {
    u16::try_from(port)
        .ok()
        .filter(|p| *p != 0 && !proxy_ports.contains(p))
}

pub(super) async fn inbound(cfg: &Config, stream: TcpStream, peer: SocketAddr, dst: SocketAddr) {
    // B-445: 中継先をプロキシ自身のポートにしない。以前は直接来た接続（宛先が inbound のポート）や transport のヘッダの
    // ポートが自分のポートでも中継し、入れ子の接続の送信元が Pod 自身の IP になってネットワークでの認可を外せた。
    // 直接来た接続は、ID のある mTLS で transport のヘッダを付けたものだけを受ける（linkerd2-proxy の direct と同じ）
    let ports = proxy_ports(cfg);
    let direct = ports.contains(&dst.port());
    let (det, initial) = detect::sniff(&stream, Some(DETECT_TIMEOUT)).await;
    match det {
        Detected::Closed => {}
        Detected::Tls { sni: Some(sni), .. } if sni == cfg.local_name => {
            let Some((mut ds, client_id)) = accept_tls(stream, initial, peer).await else {
                return;
            };
            if ds.alpn_protocol() == Some(p::TRANSPORT_ALPN) {
                if direct && client_id.is_none() {
                    ftlog::debug!("[linkerd] direct connection from {} without identity", peer);
                    return;
                }
                let Some((h, rest)) = read_transport_header(&mut ds).await else {
                    return;
                };
                let Some(port) = transport_target_port(&ports, h.port) else {
                    ftlog::debug!("[linkerd] transport header port {} refused", h.port);
                    return;
                };
                let target = SocketAddr::new(dst.ip(), port);
                let session = h.session_protocol.and_then(|s| s.kind);
                serve_port(cfg, ds, rest, peer, target, client_id, session.is_some()).await;
            } else if !direct {
                serve_port(cfg, ds, Vec::new(), peer, dst, client_id, true).await;
            }
        }
        _ if direct => {}
        _ => {
            // 平文・アプリ自身の TLS（SNI が自分ではない）
            let Ok(ds) = crate::mesh::server::plain(stream, initial).await else {
                return;
            };
            serve_port(cfg, ds, Vec::new(), peer, dst, None, !det.is_tls()).await;
        }
    }
}

/// 接続を Server の認可（L4）で認可する
pub(super) fn tcp_authorized(
    ic: &InCfg,
    dst: SocketAddr,
    peer: SocketAddr,
    client: Option<&str>,
) -> bool {
    let header = |_: &str| None;
    let md = |_: &str, _: &[String]| None;
    let input = crate::mesh::xds::rbac::RbacInput {
        header: &header,
        path: b"",
        dst: Some(dst),
        sni: None,
        principal: client,
        direct_remote: Some(peer.ip()),
        remote: Ok(peer.ip()),
        metadata: &md,
        http: false,
    };
    crate::mesh::xds::rbac::allowed(&ic.tcp_rbac, &input) == Ok(true)
}

/// ポートのポリシーで HTTP / L4 を処理する。`http_ok` が false（opaque transport・アプリ自身の TLS）なら、検出のポートは
/// 検出せず L4 で送る。HTTP と宣言したポートは、どの接続も HTTP として扱う
pub(super) async fn serve_port(
    cfg: &Config,
    mut ds: DownStream,
    initial: Vec<u8>,
    peer: SocketAddr,
    dst: SocketAddr,
    client_id: Option<String>,
    http_ok: bool,
) {
    let _tcp = super::metrics::TcpGuard::inbound(dst, client_id.as_deref());
    // B-323: ポリシーが 3 秒で届かなければ既定のポリシー（`LINKERD2_PROXY_INBOUND_DEFAULT_POLICY`）で
    // 判定する（届かないまま認可せずにアプリへ中継していた。制御プレーンが遅い・識別子の発行待ちでも開かない）
    let ic = match discovery::inbound(dst.port()).await {
        Ok(Some(ic)) => ic,
        Ok(None) => std::sync::Arc::new(discovery::default_inbound(cfg, dst.port())),
        // B-1335: ポリシーを待つ接続が上限を超えた。既定のポリシーで通さずに閉じる
        Err(_) => {
            ftlog::debug!(
                "[linkerd] inbound from {} to {} closed: too many connections are waiting for a policy",
                peer,
                dst
            );
            return;
        }
    };
    if !ic.accepts(dst.ip()) {
        ftlog::debug!(
            "[linkerd] inbound from {} to {} refused: not a server address",
            peer,
            dst
        );
        return;
    }
    let tcp_allowed = |client: Option<&str>| tcp_authorized(&ic, dst, peer, client);
    // B-1164: HTTP と宣言したポートは、相手が何と名乗っても先頭を見て、HTTP の処理（ルートの認可）だけを通す。L4 で
    // アプリへ送ると、ルートの認可を通らない（Server の認可だけになる）
    let http_only = matches!(ic.proto, InProto::Http1 | InProto::Http2);
    if http_only || (http_ok && ic.proto == InProto::Detect) {
        // B-1035: HTTP と宣言したポートには期限が届かないので、10 秒のまま
        let (det, acc) = read_classify(&mut ds, initial, ic.detect_timeout).await;
        match det {
            Detected::Closed => {}
            Detected::Http1 | Detected::H2c => {
                let c = ctx(ic.hcm.clone(), Direction::Inbound, dst, peer, client_id);
                serve_http(ds, acc, det == Detected::H2c, c).await;
            }
            _ if http_only && det.is_tls() => {
                ftlog::debug!("[linkerd] TLS from {} to HTTP-only {} refused", peer, dst);
            }
            // HTTP と見分けられない接続。HTTP の処理が 400 で断る
            _ if http_only => {
                let c = ctx(ic.hcm.clone(), Direction::Inbound, dst, peer, client_id);
                serve_http(ds, acc, false, c).await;
            }
            _ => {
                if tcp_allowed(client_id.as_deref()) {
                    let mut ds = ds;
                    if !acc.is_empty() {
                        // 読んだ分を返せないので、アプリへ先に送る
                        relay_with_prefix(&mut ds, acc, &discovery::app_tcp(cfg), dst).await;
                    } else {
                        relay(ds, &discovery::app_tcp(cfg), dst).await;
                    }
                } else {
                    ftlog::debug!("[linkerd] inbound TCP from {} to {} denied", peer, dst);
                }
            }
        }
        return;
    }
    if !tcp_allowed(client_id.as_deref()) {
        ftlog::debug!("[linkerd] inbound TCP from {} to {} denied", peer, dst);
        return;
    }
    if initial.is_empty() {
        relay(ds, &discovery::app_tcp(cfg), dst).await;
    } else {
        relay_with_prefix(&mut ds, initial, &discovery::app_tcp(cfg), dst).await;
    }
}

/// 先に読んでしまった `prefix` をアプリへ送ってから L4 で転送する。
async fn relay_with_prefix(
    ds: &mut DownStream,
    prefix: Vec<u8>,
    tp: &TcpProxyCfg,
    dst: SocketAddr,
) {
    use crate::runtime::io::AsyncWriteRentExt;
    let Some(slot) = tp.pick().cloned() else {
        return;
    };
    let picked = match crate::mesh::upstream::pick(&slot, Some(dst), None, &[]) {
        Ok(p) => p,
        Err(_) => return,
    };
    picked.begin();
    let mut up =
        match crate::mesh::upstream::connect(&picked, crate::mesh::upstream::Alpn::Tcp).await {
            Ok(u) => u,
            Err(_) => {
                picked.end(false, true);
                return;
            }
        };
    if up.write_all(prefix).await.0.is_err() {
        picked.end(false, true);
        return;
    }
    let _ = crate::mesh::tcp::relay(ds, &mut up, Duration::from_secs(3600)).await;
    picked.end(false, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-445: transport のヘッダの宛先はプロキシ自身のポート・0・範囲外を受けない（i32 を u16 へ切り詰めない）
    #[test]
    fn transport_target_port_refuses_proxy_ports() {
        let ports = [4143, 4140, 4191, 4190];
        assert_eq!(transport_target_port(&ports, 8080), Some(8080));
        for bad in [4143, 4140, 4191, 4190, 0, -1, 65536 + 4143, i32::MAX] {
            assert_eq!(transport_target_port(&ports, bad), None, "{bad}");
        }
    }

    /// B-1244: Linkerd の受け口も、使えない字面の SAN の証明書の接続を閉じ、相手の ID を返さない
    #[test]
    // 理由付き allow: 試験のクライアントを同期の I/O の別スレッドで作る（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b1244_linkerd_accept_refuses_delimiters_in_san() {
        use crate::mesh::identity::{self, test_pki};
        use std::io::{Read as _, Write as _};
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let ca = test_pki::root("b1244-lk-ca");
        let srv = test_pki::leaf(&ca, 1, "srv.test", "spiffe://cluster.local/ns/demo/sa/srv");
        identity::set_cert_der("b1244-lk-cert", vec![srv.der.clone()], srv.key()).unwrap();
        identity::set_roots_pem("b1244-lk-roots", ca.pem.as_bytes()).unwrap();
        let server = identity::server_config(
            "b1244-lk-cert",
            Some("b1244-lk-roots"),
            Vec::new(),
            false,
            &[],
        )
        .unwrap();
        // (クライアント証明書の DNS の SAN, 受け付けた相手の ID〈断るなら `None`〉)
        for (dns, want) in [
            ("c.test", Some(Some("c.test".to_string()))),
            ("c.test\r\nl5d-client-id: forged", None),
        ] {
            let client = test_pki::leaf(&ca, 2, dns, "spiffe://cluster.local/ns/demo/sa/c");
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            let config = test_pki::stock_client(&ca, Some(&client), &[]);
            let requester = std::thread::spawn(move || {
                let s = std::net::TcpStream::connect(addr).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
                let name = rustls::pki_types::ServerName::try_from("srv.test").unwrap();
                let conn = rustls::ClientConnection::new(config, name).unwrap();
                let mut t = rustls::StreamOwned::new(conn, s);
                // ハンドシェイクを終え、受け口が閉じる（断る時）か、受け付ける（通す時）まで待つ
                let _ = t.write_all(b"x");
                let mut rest = Vec::new();
                let _ = t.read_to_end(&mut rest);
            });
            let (stream, peer) = l.accept().unwrap();
            let server = server.clone();
            let got = crate::runtime::block_on(async move {
                let stream = crate::mesh::testing::rt(stream);
                accept_tls_with(server, stream, Vec::new(), peer)
                    .await
                    .map(|(_, id)| id)
            });
            requester.join().unwrap();
            assert_eq!(got, want, "{dns:?}");
        }
    }

    /// B-1159: TLS を終端した後の検出の期限も、全体で 1 つ
    #[test]
    fn b1159_the_deadline_covers_the_detection_after_tls() {
        use crate::mesh::detect::tests::{drip, long_request_line, DRIP_LIMIT};
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let read = |s: TcpStream| async move {
                let mut ds = crate::mesh::server::plain(s, Vec::new()).await.unwrap();
                read_classify(&mut ds, Vec::new(), DRIP_LIMIT).await
            };
            assert_eq!(drip(long_request_line(), read).await, Detected::Http1);
        });
    }
}
