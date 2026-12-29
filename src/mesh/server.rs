//! メッシュのワーカー・リスナー・接続の振り分け（F-216）。
//!
//! - ワーカー（スレッド）ごとに veil のランタイムを 1 本動かす。ポートを開くリスナー（Envoy の
//!   `bind_to_port`。virtualOutbound・virtualInbound・ブートストラップの静的リスナー）は LDS の更新に
//!   合わせて各ワーカーが `SO_REUSEPORT` で開き直す（`server::create_listener`）。
//! - 接続ごとに元の宛先（`SO_ORIGINAL_DST`）→ リスナー → フィルタチェーン（Envoy と同じ選択順）→
//!   TLS の終端 → HTTP / L4 の処理。接続の受理ごとにリスナーの表を 1 回 `load` するだけ。

use super::detect::{self, Detected};
use super::httpcore::LogError;
use super::l7::{AcceptedOn, ConnCtx, Relookup};
use super::model::*;
use super::state::state;
use crate::listener_workers::AcceptBackoff;
use crate::runtime::handle::AsRawFd;
use crate::runtime::tcp::TcpStream;
use once_cell::sync::OnceCell;
use std::cell::Cell;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// 下流のストリーム（平文も TLS も同じ型。`accept_plain` は先読みした分を持つ）。
#[cfg(veil_ktls)]
pub type DownStream = crate::ktls_rustls::KtlsServerStream;
#[cfg(not(veil_ktls))]
pub type DownStream = crate::simple_tls::SimpleTlsServerStream;

/// ブートストラップの静的リスナー（15021・15090 等）。
pub static STATIC_LISTENERS: OnceCell<Vec<Arc<MeshListener>>> = OnceCell::new();

static WORKERS: OnceCell<usize> = OnceCell::new();

/// Linkerd のプロキシとして動く（接続の処理を Linkerd のものにする。F-223）
#[cfg(feature = "mesh-linkerd")]
static LINKERD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "mesh-linkerd")]
pub fn set_linkerd_mode() {
    LINKERD.store(true, Ordering::Relaxed);
}

/// ワーカーを起動し、停止まで戻らない。
pub fn run(workers: usize) {
    // B-525: 乱数の最初の使用は CPU のジッタから種を作り 150 ms ほどかかる。ワーカーの最初の TLS ハンドシェイクで
    // 払わず、リスナーを開く前に起動のスレッドで済ませる
    let rng_warm_up = crate::tls_provider::warm_up_rng();
    ftlog::info!(
        "Random number generator ready ({} ms)",
        rng_warm_up.as_millis()
    );
    // B-575: キャッシュのキーのハッシュのシードも、ワーカーを起こす前にここで決める
    #[cfg(feature = "cache")]
    crate::cache::init_key_seed();
    // io_uring のビルドで io_uring が使えない（コンテナの seccomp が RuntimeDefault 等。Linkerd の注入は
    // これを付ける）なら、ワーカーごとに panic する前に理由を出して終わる
    #[cfg(veil_rt_uring)]
    if let Err(e) = crate::runtime::ring::IoUring::new(8, 0) {
        let msg = format!(
            "[mesh] io_uring is not available ({}): the container's seccomp profile forbids it \
             (RuntimeDefault, which Linkerd's proxy injector sets, blocks io_uring). \
             Use the image built with the `epoll` feature, or put the epoll build next to this one as \
             `<this binary>.epoll` (or set VEIL_FALLBACK_BIN) to switch to it at start-up",
            e
        );
        ftlog::error!("{}", msg);
        eprintln!("{}", msg);
        std::process::exit(1);
    }
    // B-1334: メッシュの起動は `entry::run` の本体の道より手前で分かれるので、fd の soft の上限はここで上げる
    // （本体と同じく、ワーカーの起動の前）
    crate::system::raise_nofile_limit();
    let workers = workers.max(1);
    let _ = WORKERS.set(workers);
    let mut handles = Vec::new();
    for id in 0..workers {
        let h = std::thread::Builder::new()
            .name(format!("veil-mesh-{}", id))
            .spawn(move || {
                crate::runtime::block_on(worker(id, workers));
                crate::runtime::shutdown_thread();
            });
        match h {
            Ok(h) => handles.push(h),
            Err(e) => ftlog::error!("[mesh] cannot spawn worker {}: {}", id, e),
        }
    }
    for h in handles {
        let _ = h.join();
    }
}

struct Active {
    stop: Rc<Cell<bool>>,
}

/// 開くべきリスナーのアドレス（静的 + LDS の bind_to_port）。
fn desired_listeners() -> Vec<SocketAddr> {
    let mut v: Vec<SocketAddr> = STATIC_LISTENERS
        .get()
        .map(|l| l.iter().map(|x| x.addr).collect())
        .unwrap_or_default();
    for l in &state().listeners.load().bound {
        v.push(l.addr);
    }
    v.sort();
    v.dedup();
    v
}

/// `laddr` で受けた接続を処理する受け口・接続の宛先・受け口を取った表の版（LDS で変わらない静的な受け口は `None`）。受ける
/// 受け口が無い・終了中なら `None`。`dst_of` は、受けた受け口から接続の宛先を決める。
///
/// 受け口も版も、表の 1 回の読みから取る。別々に読むと、間に入った更新の版が古い受け口に付き、次の更新まで選び直されない
/// （B-1287）。表の Guard はこの関数の中だけで持つ（`.await` へ持ち越さない。B-501）
pub(super) fn route(
    laddr: SocketAddr,
    dst_of: impl FnOnce(&MeshListener) -> SocketAddr,
) -> Option<(Arc<MeshListener>, SocketAddr, Option<u64>)> {
    let table = state().listeners.load();
    let fixed = STATIC_LISTENERS
        .get()
        .and_then(|v| v.iter().find(|l| l.addr == laddr));
    let lst = match fixed {
        Some(l) => l,
        None => table.bound.iter().find(|l| l.addr == laddr)?,
    };
    if state().is_draining(lst.direction) {
        return None;
    }
    let dst = dst_of(lst);
    // virtualOutbound は元の宛先に対応するリスナーへ渡す
    let target = if lst.use_original_dst {
        table.find_original_dst(dst).unwrap_or(lst)
    } else {
        lst
    };
    // 静的なリスナー（ブートストラップ）は LDS で変わらないので選び直さない
    let version = fixed.is_none().then_some(table.version);
    Some((target.clone(), dst, version))
}

async fn worker(id: usize, workers: usize) {
    let mut active: HashMap<SocketAddr, Active> = HashMap::new();
    let mut announced = false;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            for a in active.values() {
                a.stop.set(true);
            }
            break;
        }
        let want = desired_listeners();
        for addr in &want {
            if active.contains_key(addr) {
                continue;
            }
            match crate::server::create_listener(
                *addr,
                crate::config::ReuseportBalancing::Kernel,
                workers,
                id,
            ) {
                Ok(l) => {
                    let stop = Rc::new(Cell::new(false));
                    #[cfg(feature = "mesh-linkerd")]
                    if LINKERD.load(Ordering::Relaxed) {
                        crate::runtime::spawn(accept_loop(
                            l,
                            *addr,
                            id,
                            stop.clone(),
                            super::linkerd::conn::handle,
                        ));
                        active.insert(*addr, Active { stop });
                        continue;
                    }
                    crate::runtime::spawn(accept_loop(l, *addr, id, stop.clone(), handle));
                    active.insert(*addr, Active { stop });
                    ftlog::debug!("[mesh] worker {} listening on {}", id, addr);
                }
                Err(e) => {
                    ftlog::warn!("[mesh] worker {}: cannot listen on {}: {}", id, addr, e);
                }
            }
        }
        active.retain(|addr, a| {
            if want.contains(addr) {
                true
            } else {
                a.stop.set(true);
                false
            }
        });
        if !announced && !want.is_empty() {
            super::stats::WORKERS_STARTED.fetch_add(1, Ordering::Relaxed);
            announced = true;
        }
        crate::runtime::time::sleep(Duration::from_millis(100)).await;
    }
}

/// accept が失敗した後の待ち（B-1334）。fd・メモリの不足は、バックログに接続が残る限りやり直しがすぐ失敗し続けるので
/// 止めてからやり直す。ほか（相手がバックログの接続を切った等）は 1 回譲ってやり直す。`error!` へは上げない（相手の操作で
/// 行が増える）。戻り値は [`AcceptBackoff::pause_if_exhausted`] のもの
async fn accept_failed(
    backoff: &mut AcceptBackoff,
    e: &std::io::Error,
    addr: SocketAddr,
    id: usize,
) -> Option<bool> {
    let paused = backoff
        .pause_if_exhausted(e, "mesh", id, "raise the open file limit")
        .await;
    if paused.is_none() {
        ftlog::debug!("[mesh] accept on {}: {}", addr, e);
        crate::runtime::yield_now().await;
    }
    paused
}

async fn accept_loop<F, Fut>(
    l: crate::runtime::TcpListener,
    addr: SocketAddr,
    id: usize,
    stop: Rc<Cell<bool>>,
    h: F,
) where
    F: Fn(TcpStream, SocketAddr, SocketAddr) -> Fut,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let pool = crate::runtime::TaskPool::new();
    let mut backoff = AcceptBackoff::new();
    // B-475: 1 秒の区切りで受理の要求を取り消さない（取り消しと行き違って受理された接続を閉じていた）
    let mut accept = std::pin::pin!(l.accept());
    loop {
        if stop.get() || crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        let r = crate::runtime::time::timeout_tick(Duration::from_secs(1), accept.as_mut()).await;
        if r.is_ok() {
            accept.set(l.accept());
        }
        match r {
            Ok(Ok((stream, peer))) => {
                backoff.on_success();
                // B-314: 接続タスクの panic をタスクの中で止める（データプレーンの accept と同じ）。
                // 止めないと 1 つの要求の panic でワーカーと、その上の全接続が落ちる
                crate::system::spawn_pooled_with_panic_catch(&pool, h(stream, peer, addr));
            }
            Ok(Err(e)) => {
                accept_failed(&mut backoff, &e, addr, id).await;
            }
            Err(_) => crate::alloc_tune::idle_tick(),
        }
    }
}

/// Envoy のフィルタチェーンの選択（宛先ポート → 宛先 IP → SNI → トランスポート → ALPN → 送信元）。
pub fn select_chain<'a>(l: &'a MeshListener, f: &ConnFacts<'_>) -> Option<&'a Arc<FilterChain>> {
    if let Some(m) = &l.matcher {
        return m
            .eval(f)
            .and_then(|i| l.chains.get(i))
            .or(l.default_chain.as_ref());
    }
    let mut cands: Vec<&Arc<FilterChain>> = l.chains.iter().collect();
    // 宛先ポート
    let port = f.dst.map(|d| d.port());
    let exact: Vec<_> = cands
        .iter()
        .copied()
        .filter(|c| c.m.dst_port.is_some() && c.m.dst_port == port)
        .collect();
    cands = if exact.is_empty() {
        cands
            .into_iter()
            .filter(|c| c.m.dst_port.is_none())
            .collect()
    } else {
        exact
    };
    // 宛先 IP（最長一致）
    if let Some(dst) = f.dst {
        let best = cands
            .iter()
            .filter_map(|c| {
                c.m.prefix_ranges
                    .iter()
                    .filter(|r| r.contains(dst.ip()))
                    .map(|r| r.len)
                    .max()
            })
            .max();
        cands = match best {
            Some(len) => cands
                .into_iter()
                .filter(|c| {
                    c.m.prefix_ranges
                        .iter()
                        .any(|r| r.len == len && r.contains(dst.ip()))
                })
                .collect(),
            None => cands
                .into_iter()
                .filter(|c| c.m.prefix_ranges.is_empty())
                .collect(),
        };
    } else {
        cands.retain(|c| c.m.prefix_ranges.is_empty());
    }
    // SNI（完全一致 → ワイルドカード〈最長一致〉 → 指定なし）
    if let Some(sni) = f.sni {
        let exact: Vec<_> = cands
            .iter()
            .copied()
            .filter(|c| c.m.server_names.iter().any(|n| n == sni))
            .collect();
        cands = if !exact.is_empty() {
            exact
        } else {
            // 重なるワイルドカードは、鎖の並びの順でなく、合った名前が最も長い鎖だけを残す（B-1256）。合う名前はどれも
            // `sni` の末尾なので、長さが同じなら同じ名前
            let matched = |c: &Arc<FilterChain>| {
                c.m.server_names
                    .iter()
                    .filter(|n| n.starts_with("*.") && sni.ends_with(&n[1..]))
                    .map(|n| n.len())
                    .max()
            };
            match cands.iter().filter_map(|c| matched(c)).max() {
                Some(len) => cands
                    .into_iter()
                    .filter(|c| matched(c) == Some(len))
                    .collect(),
                None => cands
                    .into_iter()
                    .filter(|c| c.m.server_names.is_empty())
                    .collect(),
            }
        };
    } else {
        cands.retain(|c| c.m.server_names.is_empty());
    }
    // トランスポート
    let exact: Vec<_> = cands
        .iter()
        .copied()
        .filter(|c| c.m.transport.is_some() && c.m.transport == f.transport)
        .collect();
    cands = if exact.is_empty() {
        cands
            .into_iter()
            .filter(|c| c.m.transport.is_none())
            .collect()
    } else {
        exact
    };
    // ALPN（検出したプロトコル）
    let exact: Vec<_> = cands
        .iter()
        .copied()
        .filter(|c| {
            !c.m.application_protocols.is_empty()
                && c.m
                    .application_protocols
                    .iter()
                    .any(|p| f.alpn.iter().any(|a| a == p))
        })
        .collect();
    cands = if exact.is_empty() {
        cands
            .into_iter()
            .filter(|c| c.m.application_protocols.is_empty())
            .collect()
    } else {
        exact
    };
    // 送信元
    if let Some(src) = f.src {
        let best = cands
            .iter()
            .filter_map(|c| {
                c.m.source_prefix_ranges
                    .iter()
                    .filter(|r| r.contains(src.ip()))
                    .map(|r| r.len)
                    .max()
            })
            .max();
        cands = match best {
            Some(len) => cands
                .into_iter()
                .filter(|c| {
                    c.m.source_prefix_ranges
                        .iter()
                        .any(|r| r.len == len && r.contains(src.ip()))
                })
                .collect(),
            None => cands
                .into_iter()
                .filter(|c| c.m.source_prefix_ranges.is_empty())
                .collect(),
        };
        let exact: Vec<_> = cands
            .iter()
            .copied()
            .filter(|c| c.m.source_ports.contains(&src.port()))
            .collect();
        cands = if exact.is_empty() {
            cands
                .into_iter()
                .filter(|c| c.m.source_ports.is_empty())
                .collect()
        } else {
            exact
        };
    }
    cands.first().copied().or(l.default_chain.as_ref())
}

/// 受け口の TLS のハンドシェイクの期限。`identity::RESUMPTION_SETTLE` はこれより長くする（B-705。`const` の検査がある）。
pub(crate) const TLS_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);

async fn tls_accept(
    stream: TcpStream,
    tls: &DownstreamTls,
    initial: Vec<u8>,
    client_alpn: &[String],
) -> std::io::Result<(DownStream, Option<Vec<u8>>)> {
    // 証明書が SDS でまだ届いていなければ少し待つ（Envoy は秘密が揃うまでリスナーを有効にしない＝ウォーミング）
    let mut waited = 0;
    while super::identity::cert(&tls.cert_name).is_none() && waited < 200 {
        crate::runtime::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    // クライアントの ALPN に合う設定（kTLS の有無に関わらず同じ。以前は kTLS 無しのビルドだけ ALPN を見ていなかった）
    let server_config = tls.config_for(client_alpn);
    let fut = async {
        #[cfg(veil_ktls)]
        {
            // 設定の Guard はハンドシェイクの `.await` へ持ち越さない（B-501）
            let (ktls, fallback, cork) = {
                let c = crate::config::CURRENT_CONFIG.load();
                (
                    c.ktls_config.enabled,
                    c.ktls_config.fallback_enabled,
                    c.ktls_config.tcp_cork_enabled,
                )
            };
            crate::ktls_rustls::accept_with_peer_cert(
                stream,
                server_config,
                ktls,
                fallback,
                cork,
                Some(initial),
            )
            .await
        }
        #[cfg(not(veil_ktls))]
        {
            crate::simple_tls::accept_with_peer_cert(stream, server_config, Some(initial)).await
        }
    };
    match crate::runtime::timeout(TLS_ACCEPT_TIMEOUT, fut).await {
        // B-1244: 相手の SAN は、身元にする・ヘッダに書く前にここで 1 回調べる
        Ok(r) => r.and_then(|(stream, cert)| {
            super::identity::check_peer_names(cert.as_deref())?;
            Ok((stream, cert))
        }),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "TLS handshake timeout",
        )),
    }
}

pub(crate) async fn plain(stream: TcpStream, initial: Vec<u8>) -> std::io::Result<DownStream> {
    #[cfg(veil_ktls)]
    {
        crate::ktls_rustls::accept_plain(stream, Some(initial)).await
    }
    #[cfg(not(veil_ktls))]
    {
        crate::simple_tls::accept_plain(stream, Some(initial)).await
    }
}

/// 接続 1 本の処理。
pub(crate) async fn handle(stream: TcpStream, peer: SocketAddr, laddr: SocketAddr) {
    let _cx = super::stats::CxGuard::new();
    let _ = stream.set_nodelay(true);
    let fd = stream.as_raw_fd();
    // 透過転送の接続は SO_ORIGINAL_DST（getsockopt）1 本で宛先が決まる。取れないとき・透過転送でないリスナーが
    // ワイルドカードに bind しているときだけ getsockname で自分の側のアドレスを取る
    let local = || {
        if laddr.ip().is_unspecified() {
            super::net::local_addr(fd).unwrap_or(laddr)
        } else {
            laddr
        }
    };
    let dst_of = |lst: &MeshListener| {
        if lst.use_original_dst || lst.direction == Direction::Inbound {
            super::net::original_dst(fd).unwrap_or_else(local)
        } else {
            local()
        }
    };
    let Some((target, dst, table_version)) = route(laddr, dst_of) else {
        return;
    };
    dispatch(stream, peer, laddr, dst, target, table_version, None).await;
}

/// 外側の接続（HBONE の mTLS）から引き継ぐ相手の ID。内部リスナーへ渡した接続で使う。
#[derive(Clone, Default)]
pub struct Inherited {
    /// 外側の接続が TLS か（既定は「TLS でない」。平文の要求を HTTPS へ回す判定が使う）
    pub tls: bool,
    pub principal: Option<Arc<str>>,
    pub cert_hash: Option<Arc<str>>,
    pub dns: Vec<String>,
}

/// 内部リスナーへ渡された接続（HBONE の CONNECT の中身）を処理する。`dst` は CONNECT の宛先。リスナーの更新は、続いている
/// 接続にも次の要求から効く（引き継いだ相手の ID は変わらない）。
pub async fn handle_internal(
    stream: TcpStream,
    to: super::hbone::InternalListener,
    peer: SocketAddr,
    dst: SocketAddr,
    inherited: Inherited,
) {
    let _cx = super::stats::CxGuard::new();
    dispatch(
        stream,
        peer,
        dst,
        dst,
        to.listener,
        Some(to.table_version),
        Some(inherited),
    )
    .await;
}

/// 先読み → フィルタチェーンの選択 → HTTP / L4 の処理。`table_version` は `target` を取った表の版（LDS で変わらない受け口は
/// `None`）。
async fn dispatch(
    stream: TcpStream,
    peer: SocketAddr,
    laddr: SocketAddr,
    dst: SocketAddr,
    target: Arc<MeshListener>,
    table_version: Option<u64>,
    inherited: Option<Inherited>,
) {
    let (det, initial) = if target.needs_sniff {
        detect::sniff(&stream, None).await
    } else {
        (Detected::Other, Vec::new())
    };
    if det == Detected::Closed {
        return;
    }
    let (transport, sni, alpn): (TransportProto, Option<String>, Vec<String>) = match &det {
        Detected::Tls { sni, alpn } => (TransportProto::Tls, sni.clone(), alpn.clone()),
        Detected::Http1 if target.http_inspector => {
            (TransportProto::RawBuffer, None, vec!["http/1.1".into()])
        }
        Detected::H2c if target.http_inspector => {
            (TransportProto::RawBuffer, None, vec!["h2c".into()])
        }
        _ => (TransportProto::RawBuffer, None, Vec::new()),
    };
    ftlog::debug!(
        "[mesh] conn {} -> {} on {} (listener {}, detected {:?})",
        peer,
        dst,
        laddr,
        target.name,
        det
    );
    let chain = {
        let alpn: Vec<&str> = alpn.iter().map(|s| s.as_str()).collect();
        let facts = ConnFacts {
            dst: Some(dst),
            src: Some(peer),
            sni: sni.as_deref(),
            transport: Some(transport),
            alpn: &alpn,
        };
        select_chain(&target, &facts).cloned()
    };
    let Some(chain) = chain else {
        ftlog::debug!("[mesh] no filter chain for {} on {}", dst, target.name);
        return;
    };
    let direction = target.direction;
    match &chain.action {
        ChainAction::Close => {}
        ChainAction::Http(hcm) => {
            let hcm = hcm.clone();
            let accepted_on = table_version.map(|v| {
                let on = if target.internal {
                    AcceptedOn::Internal(target)
                } else {
                    AcceptedOn::Bound(laddr)
                };
                (on, v)
            });
            serve_http(
                stream,
                initial,
                det,
                chain,
                hcm,
                peer,
                dst,
                direction,
                sni,
                transport,
                alpn,
                accepted_on,
                inherited,
            )
            .await;
        }
        ChainAction::Tcp(tp) => {
            let tp = tp.clone();
            serve_tcp(
                stream, initial, &chain, tp, peer, dst, direction, sni, &alpn, inherited,
            )
            .await;
        }
    }
}

fn principal_of(cert: &Option<Vec<u8>>) -> (Option<Arc<str>>, Option<Arc<str>>, Vec<String>) {
    let Some(c) = cert else {
        return (None, None, Vec::new());
    };
    let sans = super::identity::parse_sans(c);
    let uri = sans.iter().find_map(|s| match s {
        super::identity::San::Uri(u) => Some(Arc::<str>::from(u.as_str())),
        _ => None,
    });
    let dns = sans
        .iter()
        .filter_map(|s| match s {
            super::identity::San::Dns(d) => Some(d.clone()),
            _ => None,
        })
        .collect();
    (
        uri,
        Some(Arc::from(super::identity::cert_sha256_hex(c).as_str())),
        dns,
    )
}

#[allow(clippy::too_many_arguments)]
async fn serve_http(
    stream: TcpStream,
    initial: Vec<u8>,
    det: Detected,
    chain: Arc<FilterChain>,
    hcm: Arc<HttpCm>,
    peer: SocketAddr,
    dst: SocketAddr,
    direction: Direction,
    sni: Option<String>,
    transport: TransportProto,
    client_alpn: Vec<String>,
    accepted_on: Option<(AcceptedOn, u64)>,
    inherited: Option<Inherited>,
) {
    let direction = if hcm.direction == Direction::Unspecified {
        direction
    } else {
        hcm.direction
    };
    // 平文で Codec が AUTO なのに先頭を読んでいない（先読みの要らないリスナー。ゲートウェイ等）なら、ここで
    // HTTP/2 の prior knowledge かを見分ける（Envoy の HCM の AUTO と同じ）
    let (det, initial) = if chain.tls.is_none()
        && matches!(hcm.codec, Codec::Auto)
        && initial.is_empty()
        && det == Detected::Other
    {
        detect::sniff(&stream, None).await
    } else {
        (det, initial)
    };
    if det == Detected::Closed {
        return;
    }
    let (ds, peer_cert, h2) = match &chain.tls {
        Some(tls) => match tls_accept(stream, tls, initial, &client_alpn).await {
            Ok((s, pc)) => {
                let h2 = s.alpn_protocol() == Some(b"h2");
                (s, pc, h2)
            }
            Err(e) => {
                ftlog::debug!("[mesh] TLS handshake from {} failed: {}", peer, e);
                return;
            }
        },
        None => match plain(stream, initial).await {
            Ok(s) => (s, None, det == Detected::H2c),
            Err(_) => return,
        },
    };
    let h2 = match hcm.codec {
        Codec::Http2 => true,
        Codec::Http1 => false,
        Codec::Auto => h2,
    };
    let tls = chain.tls.is_some() || inherited.as_ref().is_some_and(|i| i.tls);
    let (principal, hash, dns) = match inherited {
        Some(i) => (i.principal, i.cert_hash, i.dns),
        None => principal_of(&peer_cert),
    };
    let stats = chain.stats;
    let (relookup, table_version) = match accepted_on {
        Some((listener, version)) => (
            Some(Arc::new(Relookup {
                listener,
                dst,
                transport,
                alpn: client_alpn,
                chain,
                client_cert: peer_cert,
            })),
            version,
        ),
        None => (None, 0),
    };
    let ctx = Arc::new(ConnCtx {
        hcm,
        direction,
        orig_dst: Some(dst),
        peer,
        tls,
        peer_principal: principal,
        peer_cert_hash: hash,
        peer_dns: dns,
        sni,
        relookup,
        table_version,
        stats,
    });
    if h2 {
        super::h2::serve(ds, Vec::new(), ctx).await;
    } else {
        super::http1::serve(ds, Vec::new(), ctx).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_tcp(
    stream: TcpStream,
    initial: Vec<u8>,
    chain: &FilterChain,
    tp: Arc<TcpProxyCfg>,
    peer: SocketAddr,
    dst: SocketAddr,
    direction: Direction,
    sni: Option<String>,
    client_alpn: &[String],
    inherited: Option<Inherited>,
) {
    let (mut ds, peer_cert) = match &chain.tls {
        Some(tls) => match tls_accept(stream, tls, initial, client_alpn).await {
            Ok(x) => x,
            Err(e) => {
                ftlog::debug!("[mesh] TLS handshake from {} failed: {}", peer, e);
                return;
            }
        },
        None => match plain(stream, initial).await {
            Ok(s) => (s, None),
            Err(_) => return,
        },
    };
    let mtls = chain.tls.is_some() || inherited.is_some();
    let principal = match inherited {
        Some(i) => i.principal,
        None => principal_of(&peer_cert).0,
    };
    for r in &tp.rbac {
        let header = |_: &str| None;
        let md = |_: &str, _: &[String]| None;
        let input = super::xds::rbac::RbacInput {
            header: &header,
            path: b"",
            dst: Some(dst),
            sni: sni.as_deref(),
            principal: principal.as_deref(),
            direct_remote: Some(peer.ip()),
            remote: Ok(peer.ip()),
            metadata: &md,
            http: false,
        };
        if super::xds::rbac::allowed(r, &input) != Ok(true) {
            ftlog::debug!("[mesh] TCP RBAC denied {} -> {}", peer, dst);
            return;
        }
    }
    let Some(cluster) = tp.pick().cloned() else {
        return;
    };
    let picked = match super::upstream::pick(&cluster, Some(dst), None, &[]) {
        Ok(p) => p,
        Err(_) => return,
    };
    let labels = super::stats::ReqLabels {
        reporter: if direction == Direction::Inbound {
            super::stats::Reporter::Destination
        } else {
            super::stats::Reporter::Source
        },
        peer: picked
            .endpoint()
            .and_then(|e| super::peer::cached_endpoint(&e.workload)),
        peer_principal: principal.clone(),
        service: picked.cfg.svc_labels.clone(),
        proto: super::stats::Proto::Tcp,
        mtls: mtls && principal.is_some(),
    };
    let stats = chain.stats;
    if stats {
        super::stats::record_tcp(
            &labels,
            true,
            false,
            0,
            0,
            super::httpcore::ResponseFlag::None,
        );
    }
    picked.begin();
    ftlog::debug!(
        "[mesh] tcp connecting to {} (tls={})",
        picked.addr,
        picked.tls().is_some()
    );
    let mut up = match super::upstream::connect(&picked, super::upstream::Alpn::Tcp).await {
        Ok(u) => u,
        Err(e) => {
            picked.end(false, true);
            ftlog::debug!(
                "[mesh] tcp connect to {} failed: {}",
                picked.addr,
                LogError(&e)
            );
            if stats {
                super::stats::record_tcp(
                    &labels,
                    false,
                    true,
                    0,
                    0,
                    super::httpcore::ResponseFlag::UpstreamConnectFailure,
                );
            }
            return;
        }
    };
    let idle = tp.idle_timeout.unwrap_or(Duration::from_secs(3600));
    ftlog::debug!(
        "[mesh] tcp {} -> {} via {} (tls down={}, up={})",
        peer,
        dst,
        picked.addr,
        chain.tls.is_some(),
        picked.tls().is_some()
    );
    let start_sys = std::time::SystemTime::now();
    let started = std::time::Instant::now();
    let (sent, received) = super::tcp::relay(&mut ds, &mut up, idle).await;
    picked.end(false, false);
    if !tp.access_logs.is_empty() {
        let none = |_: &str| None;
        let rec = super::accesslog::Record {
            start: start_sys,
            protocol: "-",
            code: 0,
            flags: "-",
            details: "-",
            bytes_received: sent,
            bytes_sent: received,
            duration_ms: started.elapsed().as_millis() as u64,
            req: &none,
            resp: &none,
            upstream_host: Some(picked.addr),
            cluster: &picked.cfg.name,
            downstream_local: Some(dst),
            downstream_remote: Some(peer),
            sni: sni.as_deref(),
            route_name: "",
        };
        super::accesslog::emit(&tp.access_logs, &rec);
    }
    if stats {
        super::stats::record_tcp(
            &labels,
            false,
            true,
            received,
            sent,
            super::httpcore::ResponseFlag::None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(name: &str, m: ChainMatch) -> Arc<FilterChain> {
        Arc::new(FilterChain {
            name: name.into(),
            m,
            tls: None,
            action: ChainAction::Close,
            stats: false,
        })
    }

    /// 内部リスナーへ渡された接続（HBONE の中身）は、外側の接続が TLS の時だけ TLS で届いたとみなす（B-1022: 以前は外側が平文でも
    /// TLS の扱いで、HTTPS へ回すべき平文の要求を通せた）
    // 表の版が変わると受け口を引き直すので、表を替える試験と順番に走る
    #[test]
    #[serial_test::serial(trust_gen)]
    fn b1022_inner_connection_is_tls_only_if_the_outer_one_is() {
        use crate::runtime::io::AsyncWriteRentExt;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        // ルートの無い仮想ホスト: 平文は 301、TLS は 404
        let mut table = RouteTable::empty("t");
        table.vhosts.push(VirtualHost {
            name: "*".into(),
            require_tls: true,
            routes: Vec::new(),
            request_ops: HeaderOps::default(),
            response_ops: HeaderOps::default(),
            include_attempt_count: false,
            retry: None,
            cors: None,
            fault: None,
        });
        table.catch_all = Some(0);
        let mut m = crate::mesh::testing::mesh(Default::default());
        let ctx = Arc::get_mut(&mut m.ctx).unwrap();
        Arc::get_mut(&mut ctx.hcm).unwrap().routes = RouteRef::Inline(Arc::new(table));
        let lst = Arc::new(MeshListener {
            name: "main_internal".into(),
            addr: "0.0.0.0:0".parse().unwrap(),
            use_original_dst: false,
            bind_to_port: false,
            direction: Direction::Inbound,
            chains: vec![Arc::new(FilterChain {
                name: "http".into(),
                m: ChainMatch::default(),
                tls: None,
                action: ChainAction::Http(ctx.hcm.clone()),
                stats: false,
            })],
            default_chain: None,
            tls_inspector: false,
            http_inspector: false,
            needs_sniff: false,
            internal: true,
            matcher: None,
        });
        crate::runtime::block_on(async move {
            let addr: SocketAddr = "10.0.0.5:80".parse().unwrap();
            for (tls, want) in [(false, "HTTP/1.1 301 "), (true, "HTTP/1.1 404 ")] {
                let (mut client, inner) = crate::mesh::hbone::socketpair().unwrap();
                let inherited = Inherited {
                    tls,
                    ..Default::default()
                };
                let done = std::rc::Rc::new(std::cell::Cell::new(false));
                let (d, lst) = (done.clone(), lst.clone());
                crate::runtime::spawn(async move {
                    let to = crate::mesh::hbone::InternalListener {
                        listener: lst,
                        table_version: state().listeners.load().version,
                    };
                    handle_internal(inner, to, addr, addr, inherited).await;
                    d.set(true);
                });
                let req = b"GET / HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n".to_vec();
                assert!(client.write_all(req).await.0.is_ok());
                let mut resp = Vec::new();
                while !crate::mesh::testing::read_more(&mut client, &mut resp).await {}
                drop(client);
                crate::mesh::testing::wait_done(&done).await;
                let resp = String::from_utf8_lossy(&resp);
                assert!(resp.starts_with(want), "outer TLS {tls}: {resp}");
            }
        });
    }

    /// B-1334: fd・メモリの不足の後は `PAUSE` 以上あけてやり直す。知らせるのは不足の始まりに 1 回で、受理の後の不足は
    /// また知らせる
    #[test]
    fn b1334_exhausted_accept_pauses_and_is_told_once() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        crate::runtime::block_on(async {
            let addr: SocketAddr = "127.0.0.1:15001".parse().unwrap();
            let mut backoff = AcceptBackoff::new();
            let failure = std::io::Error::from_raw_os_error;
            for (errno, first) in [
                (libc::EMFILE, true),
                (libc::ENFILE, false),
                (libc::ENOBUFS, false),
                (libc::ENOMEM, false),
            ] {
                let start = std::time::Instant::now();
                let told = accept_failed(&mut backoff, &failure(errno), addr, 0).await;
                assert_eq!(told, Some(first), "errno {errno}");
                // タイマーの丸めの分を引いて見る
                let least = AcceptBackoff::PAUSE - Duration::from_millis(10);
                assert!(start.elapsed() >= least, "errno {errno}: retried at once");
            }
            backoff.on_success();
            let told = accept_failed(&mut backoff, &failure(libc::EMFILE), addr, 0).await;
            assert_eq!(told, Some(true), "not told after a success");
        });
    }

    /// B-1334: ほかの失敗では眠らない
    #[test]
    fn b1334_other_accept_errors_do_not_pause() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        crate::runtime::block_on(async {
            let addr: SocketAddr = "127.0.0.1:15001".parse().unwrap();
            let mut backoff = AcceptBackoff::new();
            let reset = std::io::Error::from_raw_os_error(libc::ECONNABORTED);
            let start = std::time::Instant::now();
            for _ in 0..100 {
                let told = accept_failed(&mut backoff, &reset, addr, 0).await;
                assert_eq!(told, None);
            }
            // 眠れば 100 回で 10 秒
            assert!(start.elapsed() < AcceptBackoff::PAUSE * 100);
        });
    }

    const B1244_CLIENT: &str = "spiffe://cluster.local/ns/demo/sa/client";

    /// クライアント証明書を必須にした受け口の接続を 1 本受け、`dns`・`uri` の SAN の証明書のクライアントから GET を 1 つ
    /// 送る。戻り値は（上流へ届いた要求の頭〈届かなければ `None`〉, クライアントが受けたバイト, 証明書の SHA-256）
    // 理由付き allow: 試験の前提（下流と上流のソケット）を同期の I/O で作る（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    fn b1244_exchange(
        tag: &str,
        dns: &str,
        uri: &str,
        linkerd: bool,
    ) -> (Option<String>, Vec<u8>, String) {
        use crate::mesh::identity::{self, test_pki};
        use std::io::{Read as _, Write as _};
        let ca = test_pki::root(&format!("b1244-ca-{tag}"));
        let srv = test_pki::leaf(&ca, 1, "srv.test", "spiffe://cluster.local/ns/demo/sa/srv");
        let client = test_pki::leaf(&ca, 2, dns, uri);
        let cert_name = format!("b1244-cert-{tag}");
        let roots_name = format!("b1244-roots-{tag}");
        identity::set_cert_der(&cert_name, vec![srv.der.clone()], srv.key()).unwrap();
        identity::set_roots_pem(&roots_name, ca.pem.as_bytes()).unwrap();
        let server =
            identity::server_config(&cert_name, Some(&roots_name), Vec::new(), true, &[]).unwrap();
        let tls = Arc::new(DownstreamTls {
            require_client_cert: true,
            alpn: Vec::new(),
            san_matchers: Vec::new(),
            cert_name,
            validation_name: Some(roots_name),
            server_config: server.clone(),
            server_config_no_alpn: server,
        });

        let up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = up.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let upstream = std::thread::spawn(move || {
            let Ok((mut s, _)) = up.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
            let mut head = Vec::new();
            let mut b = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => head.extend_from_slice(&b[..n]),
                    _ => return,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        });

        let mut m = crate::mesh::testing::mesh(crate::mesh::testing::Opts {
            upstream: Some(up_addr),
            ..Default::default()
        });
        let hcm = {
            let ctx = Arc::get_mut(&mut m.ctx).unwrap();
            let hcm = Arc::get_mut(&mut ctx.hcm).unwrap();
            hcm.xfcc = XfccMode::AppendForward;
            hcm.xfcc_uri = true;
            hcm.xfcc_dns = true;
            hcm.linkerd = linkerd;
            ctx.hcm.clone()
        };
        let lst = Arc::new(MeshListener {
            name: "b1244".into(),
            addr: "127.0.0.1:1".parse().unwrap(),
            use_original_dst: false,
            bind_to_port: false,
            direction: Direction::Inbound,
            chains: vec![Arc::new(FilterChain {
                name: "c".into(),
                m: ChainMatch::default(),
                tls: Some(tls),
                action: ChainAction::Http(hcm),
                stats: false,
            })],
            default_chain: None,
            tls_inspector: false,
            http_inspector: false,
            needs_sniff: false,
            internal: false,
            matcher: None,
        });

        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let config = test_pki::stock_client(&ca, Some(&client), &[]);
        let requester = std::thread::spawn(move || {
            let s = std::net::TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let name = rustls::pki_types::ServerName::try_from("srv.test").unwrap();
            let conn = rustls::ClientConnection::new(config, name).unwrap();
            let mut t = rustls::StreamOwned::new(conn, s);
            // 受け口が閉じる時は、書き込みも読み取りも失敗し得る
            let _ = t.write_all(b"GET / HTTP/1.1\r\nhost: svc\r\nconnection: close\r\n\r\n");
            let mut resp = Vec::new();
            let _ = t.read_to_end(&mut resp);
            resp
        });
        let (stream, peer) = l.accept().unwrap();
        crate::runtime::block_on(async move {
            let stream = crate::mesh::testing::rt(stream);
            dispatch(stream, peer, addr, addr, lst, None, None).await;
        });
        let resp = requester.join().unwrap();
        // 上流が何も受けていなければ、待っている受け付けを終わらせる
        drop(std::net::TcpStream::connect(up_addr));
        upstream.join().unwrap();
        (
            rx.try_recv().ok(),
            resp,
            identity::cert_sha256_hex(&client.der),
        )
    }

    /// B-1244: 使える字面の SAN の証明書は通り、上流へ書く `x-forwarded-client-cert`・`l5d-client-id` は値そのまま
    #[test]
    fn b1244_plain_san_is_written_as_is() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        let (head, resp, hash) = b1244_exchange("good", "c.test", B1244_CLIENT, false);
        let head = head.expect("the request reaches the upstream");
        assert!(resp.starts_with(b"HTTP/1.1 200 "), "{resp:?}");
        let xfcc = head
            .split("\r\n")
            .find_map(|l| l.strip_prefix("x-forwarded-client-cert: "))
            .unwrap_or_else(|| panic!("{head}"));
        // `By=` は自分の証明書（プロセスに 1 つの `default`。ほかの試験が置いた時だけ在る）
        let by = xfcc
            .strip_suffix(&format!("Hash={hash};URI={B1244_CLIENT};DNS=c.test"))
            .unwrap_or_else(|| panic!("{xfcc}"));
        assert!(
            by.is_empty() || (by.starts_with("By=") && by.ends_with(';')),
            "{xfcc}"
        );
        let (head, _, _) = b1244_exchange("good-linkerd", "c.test", B1244_CLIENT, true);
        let head = head.expect("the request reaches the upstream");
        assert!(head.contains("\r\nl5d-client-id: c.test\r\n"), "{head}");
    }

    /// B-1244: 使えない字面の SAN の証明書の接続は閉じ、上流へ何も書かない（身元なしとして通さない）
    #[test]
    fn b1244_delimiters_in_san_close_the_connection() {
        if crate::mesh::route_condition_tests::no_runtime() {
            return;
        }
        for (tag, dns, uri) in [
            (
                "crlf",
                "c.test",
                "spiffe://cluster.local/ns/demo/sa/x\r\nx-injected: 1",
            ),
            ("forged", "c.test,URI=spiffe://forged", B1244_CLIENT),
        ] {
            let (head, resp, _) = b1244_exchange(tag, dns, uri, false);
            assert_eq!(head, None, "{tag}");
            assert!(resp.is_empty(), "{tag}: {resp:?}");
        }
    }

    #[test]
    fn selects_like_envoy_virtual_inbound() {
        let l = MeshListener {
            name: "virtualInbound".into(),
            addr: "0.0.0.0:15006".parse().unwrap(),
            use_original_dst: false,
            bind_to_port: true,
            direction: Direction::Inbound,
            chains: vec![
                chain(
                    "blackhole",
                    ChainMatch {
                        dst_port: Some(15006),
                        ..Default::default()
                    },
                ),
                chain(
                    "catchall-http-tls",
                    ChainMatch {
                        transport: Some(TransportProto::Tls),
                        application_protocols: vec!["istio-http/1.1".into(), "istio-h2".into()],
                        ..Default::default()
                    },
                ),
                chain(
                    "catchall-http-plain",
                    ChainMatch {
                        transport: Some(TransportProto::RawBuffer),
                        application_protocols: vec!["http/1.1".into(), "h2c".into()],
                        ..Default::default()
                    },
                ),
                chain(
                    "tcp-tls",
                    ChainMatch {
                        transport: Some(TransportProto::Tls),
                        ..Default::default()
                    },
                ),
                chain(
                    "tcp-plain",
                    ChainMatch {
                        transport: Some(TransportProto::RawBuffer),
                        ..Default::default()
                    },
                ),
                chain(
                    "8080-tls",
                    ChainMatch {
                        dst_port: Some(8080),
                        transport: Some(TransportProto::Tls),
                        application_protocols: vec!["istio".into(), "istio-http/1.1".into()],
                        ..Default::default()
                    },
                ),
                chain(
                    "8080-plain",
                    ChainMatch {
                        dst_port: Some(8080),
                        transport: Some(TransportProto::RawBuffer),
                        ..Default::default()
                    },
                ),
            ],
            default_chain: None,
            tls_inspector: true,
            http_inspector: true,
            needs_sniff: true,
            internal: false,
            matcher: None,
        };
        let f = |port: u16, t: TransportProto, alpn: &'static [&'static str]| ConnFacts {
            dst: Some(SocketAddr::new("10.0.0.5".parse().unwrap(), port)),
            src: Some("10.0.0.9:1234".parse().unwrap()),
            sni: None,
            transport: Some(t),
            alpn,
        };
        assert_eq!(
            select_chain(
                &l,
                &f(8080, TransportProto::Tls, &["istio-http/1.1", "istio"])
            )
            .unwrap()
            .name,
            "8080-tls"
        );
        assert_eq!(
            select_chain(&l, &f(8080, TransportProto::RawBuffer, &["http/1.1"]))
                .unwrap()
                .name,
            "8080-plain"
        );
        assert_eq!(
            select_chain(&l, &f(9000, TransportProto::Tls, &["istio-h2"]))
                .unwrap()
                .name,
            "catchall-http-tls"
        );
        assert_eq!(
            select_chain(&l, &f(9000, TransportProto::Tls, &["istio"]))
                .unwrap()
                .name,
            "tcp-tls"
        );
        assert_eq!(
            select_chain(&l, &f(9000, TransportProto::RawBuffer, &[]))
                .unwrap()
                .name,
            "tcp-plain"
        );
        assert_eq!(
            select_chain(&l, &f(15006, TransportProto::RawBuffer, &[]))
                .unwrap()
                .name,
            "blackhole"
        );
    }

    /// `server_names` だけを持つ鎖。`open` でなければ閉じる鎖
    fn b1256_chain(name: &str, server_names: &[&str], open: bool) -> Arc<FilterChain> {
        let action = if open {
            ChainAction::Tcp(Arc::new(TcpProxyCfg {
                stat_prefix: name.into(),
                clusters: Vec::new(),
                total_weight: 0,
                idle_timeout: None,
                rbac: Vec::new(),
                access_logs: Vec::new(),
                tunnel: None,
            }))
        } else {
            ChainAction::Close
        };
        Arc::new(FilterChain {
            name: name.into(),
            m: ChainMatch {
                server_names: server_names.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            tls: None,
            action,
            stats: false,
        })
    }

    fn b1256_listener(
        chains: Vec<Arc<FilterChain>>,
        default_chain: Option<Arc<FilterChain>>,
    ) -> MeshListener {
        MeshListener {
            name: "b1256".into(),
            addr: "0.0.0.0:443".parse().unwrap(),
            use_original_dst: false,
            bind_to_port: true,
            direction: Direction::Outbound,
            chains,
            default_chain,
            tls_inspector: true,
            http_inspector: false,
            needs_sniff: true,
            internal: false,
            matcher: None,
        }
    }

    fn b1256_pick<'a>(l: &'a MeshListener, sni: &str, alpn: &[&str]) -> Option<&'a FilterChain> {
        let f = ConnFacts {
            dst: Some("10.0.0.5:443".parse().unwrap()),
            src: Some("10.0.0.9:1234".parse().unwrap()),
            sni: Some(sni),
            transport: Some(TransportProto::Tls),
            alpn,
        };
        select_chain(l, &f).map(|c| c.as_ref())
    }

    /// 鎖の並びを全部の順（3 本まで）にして、それぞれの受け口で確かめる
    fn b1256_every_order(
        chains: &[Arc<FilterChain>],
        default_chain: Option<Arc<FilterChain>>,
        check: impl Fn(&MeshListener, &str),
    ) {
        assert!((2..=3).contains(&chains.len()));
        let mut orders = Vec::new();
        for at in 0..chains.len() {
            let mut order = chains.to_vec();
            order.rotate_left(at);
            orders.push(order.clone());
            order.reverse();
            orders.push(order);
        }
        for order in orders {
            let names: Vec<&str> = order.iter().map(|c| c.name.as_str()).collect();
            let label = names.join(",");
            check(&b1256_listener(order, default_chain.clone()), &label);
        }
    }

    fn b1256_name<'a>(l: &'a MeshListener, sni: &str, alpn: &[&str]) -> &'a str {
        b1256_pick(l, sni, alpn).map_or("(none)", |c| c.name.as_str())
    }

    /// B-1256: 重なるワイルドカードの SNI は、鎖の並びの順でなく、最も長く合う鎖を選ぶ
    #[test]
    fn b1256_longest_wildcard_wins_in_either_order() {
        let chains = [
            b1256_chain("com", &["*.com"], true),
            b1256_chain("example", &["*.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            assert_eq!(b1256_name(l, "a.example.com", &[]), "example", "{order}");
            assert_eq!(b1256_name(l, "a.b.example.com", &[]), "example", "{order}");
            assert_eq!(b1256_name(l, "a.other.com", &[]), "com", "{order}");
            assert_eq!(b1256_name(l, "example.com", &[]), "com", "{order}");
        });
    }

    /// B-1256: 3 段でも最も長く合う鎖。どれにも合わなければ、指定なしの鎖、無ければ既定の鎖
    #[test]
    fn b1256_longest_wildcard_of_three_levels() {
        let chains = [
            b1256_chain("com", &["*.com"], true),
            b1256_chain("example", &["*.example.com"], true),
            b1256_chain("a", &["*.a.example.com"], true),
        ];
        let default_chain = b1256_chain("default", &[], true);
        b1256_every_order(&chains, Some(default_chain.clone()), |l, order| {
            assert_eq!(b1256_name(l, "x.a.example.com", &[]), "a", "{order}");
            assert_eq!(b1256_name(l, "y.example.com", &[]), "example", "{order}");
            assert_eq!(b1256_name(l, "z.com", &[]), "com", "{order}");
            assert_eq!(b1256_name(l, "z.org", &[]), "default", "{order}");
        });
        let mut with_nameless = chains.to_vec();
        with_nameless.push(b1256_chain("nameless", &[], true));
        let l = b1256_listener(with_nameless, Some(default_chain));
        assert_eq!(b1256_name(&l, "z.org", &[]), "nameless");
        assert_eq!(b1256_name(&l, "y.example.com", &[]), "example");
    }

    /// B-1256: 完全一致は、どのワイルドカードより先
    #[test]
    fn b1256_exact_name_beats_every_wildcard() {
        let chains = [
            b1256_chain("com", &["*.com"], true),
            b1256_chain("example", &["*.example.com"], true),
            b1256_chain("exact", &["a.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            assert_eq!(b1256_name(l, "a.example.com", &[]), "exact", "{order}");
            assert_eq!(b1256_name(l, "b.example.com", &[]), "example", "{order}");
        });
    }

    /// B-1256: 名前を複数持つ鎖は、合った名前のうち最も長い物で比べる（合わない長い名前は数えない）
    #[test]
    fn b1256_chain_with_several_names_is_ranked_by_its_longest_match() {
        let chains = [
            b1256_chain("two", &["*.com", "*.a.example.com"], true),
            b1256_chain("example", &["*.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            assert_eq!(b1256_name(l, "x.a.example.com", &[]), "two", "{order}");
            assert_eq!(b1256_name(l, "y.example.com", &[]), "example", "{order}");
        });
        let chains = [
            b1256_chain("unmatched-long", &["*.a-very-long-name.org", "*.com"], true),
            b1256_chain("example", &["*.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            assert_eq!(b1256_name(l, "a.example.com", &[]), "example", "{order}");
        });
    }

    /// B-1256: 同じ長さで合う鎖が 2 本あれば、後の条件（ALPN など）で決まる
    #[test]
    fn b1256_equal_length_is_decided_by_later_conditions() {
        let with_h2 = |name: &str, server_name: &str| {
            let mut c = b1256_chain(name, &[server_name], true);
            Arc::get_mut(&mut c).unwrap().m.application_protocols = vec!["h2".into()];
            c
        };
        let chains = [
            with_h2("com-h2", "*.com"),
            with_h2("example-h2", "*.example.com"),
            b1256_chain("example", &["*.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            assert_eq!(
                b1256_name(l, "a.example.com", &["h2"]),
                "example-h2",
                "{order}"
            );
            assert_eq!(b1256_name(l, "a.example.com", &[]), "example", "{order}");
        });
    }

    /// B-1256: 閉じた狭い鎖の名前の接続は閉じる（開いた広い鎖へ落ちない）
    #[test]
    fn b1256_closed_narrow_chain_is_not_bypassed_by_a_wide_one() {
        let chains = [
            b1256_chain("open-com", &["*.com"], true),
            b1256_chain("closed-example", &["*.example.com"], false),
        ];
        b1256_every_order(&chains, None, |l, order| {
            let c = b1256_pick(l, "a.example.com", &[]).unwrap();
            assert!(
                matches!(c.action, ChainAction::Close),
                "{order}: {}",
                c.name
            );
            assert_eq!(b1256_name(l, "a.other.com", &[]), "open-com", "{order}");
        });
    }

    /// B-1256: 閉じた広い鎖があっても、開いた狭い鎖の名前の接続は開いた鎖へ行く
    #[test]
    fn b1256_closed_wide_chain_does_not_take_a_narrow_name() {
        let chains = [
            b1256_chain("closed-com", &["*.com"], false),
            b1256_chain("open-example", &["*.example.com"], true),
        ];
        b1256_every_order(&chains, None, |l, order| {
            let c = b1256_pick(l, "a.example.com", &[]).unwrap();
            assert!(
                matches!(c.action, ChainAction::Tcp(_)),
                "{order}: {}",
                c.name
            );
            assert_eq!(b1256_name(l, "a.other.com", &[]), "closed-com", "{order}");
        });
    }
}
