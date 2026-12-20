//! 上流（クラスタのエンドポイント）の選択と接続（F-216・F-217・F-219）。
//!
//! - エンドポイントの選択は EDS の集合（`ArcSwap<EndpointSet>`）の読み出しと原子的なカウンタだけ。
//! - 接続はワーカー（スレッド）ごとのプールに持つ（HTTP/1.1 はアイドル接続の再利用、HTTP/2 は多重化）。
//! - TLS はクラスタ（とエンドポイントのメタデータ）で決まる rustls の設定で張る。ALPN は用途
//!   （HTTP/1.1・HTTP/2・TCP）ごとの設定を使い分ける（Istio の `istio.alpn` と同じ）。

use super::httpcore::ResponseFlag;
use super::model::*;
use crate::runtime::handle::AsRawFd;
use crate::runtime::io::{
    AsyncReadRent, AsyncWriteRent, AsyncWriteRentExt, BufResult, BufferedReadState,
};
use crate::runtime::tcp::TcpStream;
use crate::runtime::{IoBuf, IoBufMut};
use bytes::Bytes;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type ClientTls = crate::pool::ClientTls;

/// 上流の接続（平文か TLS）。
pub enum UpIo {
    Plain(TcpStream),
    Tls(Box<ClientTls>),
    /// Linkerd のプロキシ同士の mTLS（接続の数を Linkerd のメトリクスに数える。F-223）
    #[cfg(feature = "mesh-linkerd")]
    Tracked(Box<ClientTls>, super::linkerd::metrics::TcpGuard),
}

impl AsyncReadRent for UpIo {
    async fn read<T: IoBufMut>(&mut self, buf: T) -> BufResult<usize, T> {
        match self {
            UpIo::Plain(s) => s.read(buf).await,
            UpIo::Tls(s) => s.read(buf).await,
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.read(buf).await,
        }
    }

    /// 中の接続のとおり（B-612）
    #[inline]
    fn reads_may_complete_inline(&self) -> bool {
        match self {
            UpIo::Plain(s) => s.reads_may_complete_inline(),
            UpIo::Tls(s) => s.reads_may_complete_inline(),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.reads_may_complete_inline(),
        }
    }
}

impl AsyncWriteRent for UpIo {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        match self {
            UpIo::Plain(s) => s.write(buf).await,
            UpIo::Tls(s) => s.write(buf).await,
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.write(buf).await,
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            UpIo::Plain(s) => s.flush().await,
            UpIo::Tls(s) => s.flush().await,
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.flush().await,
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        match self {
            UpIo::Plain(s) => AsyncWriteRent::shutdown(s).await,
            UpIo::Tls(s) => s.shutdown().await,
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.shutdown().await,
        }
    }
}

impl AsRawFd for UpIo {
    fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
        match self {
            UpIo::Plain(s) => s.as_raw_fd(),
            UpIo::Tls(s) => s.as_raw_fd(),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.as_raw_fd(),
        }
    }
}

impl BufferedReadState for UpIo {
    fn has_buffered_read_data(&self) -> bool {
        match self {
            UpIo::Plain(_) => false,
            UpIo::Tls(s) => s.has_buffered_read_data(),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.has_buffered_read_data(),
        }
    }
}

/// 選んだエンドポイント。
pub struct Picked {
    pub cfg: Arc<ClusterCfg>,
    pub eps: Arc<EndpointSet>,
    /// `eps.endpoints` の添字（元の宛先へ送るクラスタは `usize::MAX`）
    pub idx: usize,
    pub addr: SocketAddr,
    pub tls: Option<Arc<UpstreamTls>>,
    /// TLS の名前にする要求の Host（ポートを除く）。`ClusterCfg::auto_sni` の HTTP の要求だけ（B-375）
    pub sni: Option<Bytes>,
}

impl Picked {
    pub fn endpoint(&self) -> Option<&MeshEndpoint> {
        self.eps.endpoints.get(self.idx)
    }

    /// B-375: `auto_sni` のクラスタ（Istio の DestinationRule の TLS で `sni`・`subjectAltNames` を書かないもの）は、
    /// 要求の Host（ポートを除く）を SNI にして、その名前で証明書を検査する（Envoy の auto_sni・
    /// auto_san_validation）。接続のプールも名前ごとに分ける。
    pub fn with_request_host(mut self, host: &Bytes) -> Self {
        if self.cfg.auto_sni && self.tls.is_some() {
            self.sni = Some(host_without_port(host));
        }
        self
    }

    /// 同時要求数（LEAST_REQUEST）を数える。
    pub fn begin(&self) {
        if let Some(e) = self.endpoint() {
            e.state.active.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn end(&self, status_5xx: bool, gateway_error: bool) {
        let Some(e) = self.endpoint() else { return };
        e.state.active.fetch_sub(1, Ordering::Relaxed);
        // 外れ値検出（連続 5xx / ゲートウェイエラー）
        let Some(o) = &self.cfg.outlier else {
            ftlog::info!(
                "[b710] end {} cluster={} NO outlier cfg 5xx={} gw={}",
                e.addr,
                self.cfg.name,
                status_5xx,
                gateway_error
            );
            return;
        };
        if status_5xx || gateway_error {
            let n = e.state.consecutive_5xx.fetch_add(1, Ordering::Relaxed) + 1;
            let hit = (o.consecutive_5xx > 0 && n >= o.consecutive_5xx as usize)
                || (gateway_error
                    && o.consecutive_gateway > 0
                    && n >= o.consecutive_gateway as usize);
            ftlog::info!(
                "[b710] end {} cluster={} FAIL n={} hit={} base_ejection_ms={}",
                e.addr,
                self.cfg.name,
                n,
                hit,
                o.base_ejection.as_millis()
            );
            if hit {
                let total = self.eps.endpoints.len().max(1);
                let ejected = self
                    .eps
                    .endpoints
                    .iter()
                    .filter(|x| x.is_ejected(super::httpcore::now_ms()))
                    .count();
                if (ejected + 1) * 100 <= total * o.max_ejection_percent.max(1) as usize
                    || ejected == 0
                {
                    let until = super::httpcore::now_ms() + o.base_ejection.as_millis() as u64;
                    e.state.ejected_until_ms.store(until, Ordering::Relaxed);
                    e.state.consecutive_5xx.store(0, Ordering::Relaxed);
                    ftlog::info!("[b710] EJECT {} until_ms={}", e.addr, until);
                } else {
                    ftlog::info!("[b710] eject of {} refused (max_ejection_percent)", e.addr);
                }
            }
        } else {
            e.state.consecutive_5xx.store(0, Ordering::Relaxed);
            ftlog::info!("[b710] end {} cluster={} ok", e.addr, self.cfg.name);
        }
    }
}

/// クラスタからエンドポイントを選ぶ。`exclude` はリトライで避けるアドレス。
pub fn pick(
    slot: &ClusterSlot,
    orig_dst: Option<SocketAddr>,
    hash: Option<u64>,
    exclude: &[SocketAddr],
) -> Result<Picked, ResponseFlag> {
    let cfg = match slot.cfg.load().as_ref() {
        Some(c) => c.clone(),
        None => return Err(ResponseFlag::NoCluster),
    };
    let eps = slot.endpoints.load_full();
    if cfg.kind == ClusterKind::OriginalDst {
        let addr = orig_dst.ok_or(ResponseFlag::NoHealthyUpstream)?;
        let tls = cfg.tls_default.clone();
        return Ok(Picked {
            cfg,
            eps,
            idx: usize::MAX,
            addr,
            tls,
            sni: None,
        });
    }
    if eps.healthy.is_empty() {
        return Err(ResponseFlag::NoHealthyUpstream);
    }
    let now = super::httpcore::now_ms();
    let usable = |i: usize| {
        let e = &eps.endpoints[i];
        !e.is_ejected(now) && !exclude.contains(&e.addr)
    };
    let n = eps.healthy.len();
    let idx = if n == 1 {
        eps.healthy[0]
    } else if let Some(h) = hash {
        // 一貫性ハッシュ（jump consistent hash。リング・Maglev の代わり）
        let b = jump_hash(h, n as i32) as usize;
        eps.healthy[b]
    } else {
        match cfg.lb {
            LbPolicy::LeastRequest => {
                // power of two choices（Envoy の LEAST_REQUEST と同じ）
                let mut best = None;
                for _ in 0..2 {
                    let i = eps.healthy[super::httpcore::rand_u32() as usize % n];
                    if !usable(i) {
                        continue;
                    }
                    let a = eps.endpoints[i].state.active.load(Ordering::Relaxed);
                    match best {
                        Some((_, ba)) if ba <= a => {}
                        _ => best = Some((i, a)),
                    }
                }
                match best {
                    Some((i, _)) => i,
                    None => rr_pick(&eps, &usable),
                }
            }
            LbPolicy::Random => {
                let i = eps.healthy[super::httpcore::rand_u32() as usize % n];
                if usable(i) {
                    i
                } else {
                    rr_pick(&eps, &usable)
                }
            }
            _ => rr_pick(&eps, &usable),
        }
    };
    let ep = &eps.endpoints[idx];
    ftlog::info!(
        "[b710] pick {} cluster={} healthy={} endpoints={} ejected_now={} state_ptr={:p}",
        ep.addr,
        cfg.name,
        n,
        eps.endpoints.len(),
        eps.endpoints.iter().filter(|x| x.is_ejected(now)).count(),
        std::sync::Arc::as_ptr(&ep.state)
    );
    let tls = match &ep.tls {
        Some(t) => Some(t.clone()),
        None => cfg.tls_for(ep).cloned(),
    };
    // 内部アドレスで元の宛先がメタデータに無いものは、接続の元の宛先を使う（waypoint の direct チェーン）
    let addr = match (&ep.internal, orig_dst) {
        (Some(_), Some(d)) if ep.addr.port() == 0 => d,
        _ => ep.addr,
    };
    Ok(Picked {
        cfg,
        eps,
        idx,
        addr,
        tls,
        sni: None,
    })
}

fn rr_pick(eps: &EndpointSet, usable: &dyn Fn(usize) -> bool) -> usize {
    let n = eps.healthy.len();
    // 重み付き（重みが全部 1 なら単純なラウンドロビン）
    let weighted = eps.total_weight != n as u64;
    for _ in 0..n {
        let i = if weighted {
            let mut r = (eps.rr.fetch_add(1, Ordering::Relaxed) as u64) % eps.total_weight.max(1);
            let mut pick = eps.healthy[0];
            for &h in &eps.healthy {
                let w = eps.endpoints[h].weight.max(1) as u64;
                if r < w {
                    pick = h;
                    break;
                }
                r -= w;
            }
            pick
        } else {
            eps.healthy[eps.rr.fetch_add(1, Ordering::Relaxed) % n]
        };
        if usable(i) {
            return i;
        }
    }
    eps.healthy[eps.rr.fetch_add(1, Ordering::Relaxed) % n]
}

fn jump_hash(mut key: u64, buckets: i32) -> i32 {
    let (mut b, mut j) = (-1i64, 0i64);
    while j < buckets as i64 {
        b = j;
        key = key.wrapping_mul(2862933555777941757).wrapping_add(1);
        j = ((b + 1) as f64 * ((1u64 << 31) as f64 / ((key >> 33) + 1) as f64)) as i64;
    }
    b as i32
}

/// サーキットブレーカの入場券（処理中の要求数。Drop で返す）。
pub struct Admission<'a>(&'a ClusterSlot);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.stats.active_rq.fetch_sub(1, Ordering::Relaxed);
    }
}

/// クラスタの同時要求数の上限（Envoy の circuit_breakers。HTTP/1.1 は接続数 + 保留、HTTP/2 は
/// 要求数 + 保留）を超えていなければ入場させる。超えていれば `UpstreamOverflow`（503 UO）。
pub fn admit<'a>(
    slot: &'a ClusterSlot,
    cfg: &ClusterCfg,
    h2: bool,
) -> Result<Admission<'a>, ResponseFlag> {
    let limit = if h2 {
        cfg.max_requests as u64 + cfg.max_pending as u64
    } else {
        cfg.max_connections as u64 + cfg.max_pending as u64
    };
    let prev = slot.stats.active_rq.fetch_add(1, Ordering::Relaxed);
    if prev >= limit {
        slot.stats.active_rq.fetch_sub(1, Ordering::Relaxed);
        return Err(ResponseFlag::UpstreamOverflow);
    }
    slot.stats.upstream_rq_total.fetch_add(1, Ordering::Relaxed);
    Ok(Admission(slot))
}

/// TLS の用途。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Alpn {
    H1,
    H2,
    Tcp,
}

fn ktls_settings() -> (bool, bool, bool) {
    let c = crate::config::CURRENT_CONFIG.load();
    (
        c.ktls_config.enabled,
        c.ktls_config.fallback_enabled,
        c.ktls_config.tcp_cork_enabled,
    )
}

/// 上流へ接続する（TLS ならハンドシェイクまで）。
pub async fn connect(p: &Picked, alpn: Alpn) -> io::Result<UpIo> {
    super::stats::UPSTREAM_CX_TOTAL.fetch_add(1, Ordering::Relaxed);
    // 内部アドレス（Envoy の内部リスナー。ambient の waypoint の HBONE）
    if let Some(name) = p.endpoint().and_then(|e| e.internal.as_ref()) {
        // HBONE の送出は内側でこの関数（mTLS の接続）を呼ぶので Box で再帰を切る
        return Box::pin(super::hbone::connect_internal(name, p.addr))
            .await
            .map(UpIo::Plain);
    }
    // Linkerd の opaque transport: 相手のプロキシの受け口へ ALPN `transport.l5d.io/v1` で張り、
    // 最初に transport header（本来の宛先のポート）を送る
    let tagged = match (p.endpoint().and_then(|e| e.tagged_port), &p.tls) {
        (Some(port), Some(t)) if t.transport.is_some() => Some(port),
        _ => None,
    };
    let dial = match tagged {
        Some(port) => SocketAddr::new(p.addr.ip(), port),
        None => p.addr,
    };
    let tcp = match super::net::connect(dial, p.cfg.bind, p.cfg.connect_timeout).await {
        Ok(s) => s,
        Err(e) => {
            super::stats::UPSTREAM_CX_CONNECT_FAIL.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
    };
    let Some(tls) = &p.tls else {
        return Ok(UpIo::Plain(tcp));
    };
    // 信頼アンカーか失効リストが変わった後は、前のセッションを再開しない設定（B-705）
    let cfg = match (&tls.transport, tagged, &alpn) {
        (Some(_), Some(_), _) => tls.config(UpTlsUse::Transport),
        (_, _, Alpn::H1) => tls.config(UpTlsUse::H1),
        (_, _, Alpn::H2) => tls.config(UpTlsUse::H2),
        (_, _, Alpn::Tcp) => tls.config(UpTlsUse::Tcp),
    };
    let name = match &p.sni {
        Some(host) => match request_server_name(host) {
            Some(n) => n,
            None => {
                super::stats::UPSTREAM_CX_CONNECT_FAIL.fetch_add(1, Ordering::Relaxed);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "request host is not a valid TLS server name",
                ));
            }
        },
        None => server_name(&tls.sni, p.addr),
    };
    let hs = async {
        #[cfg(veil_ktls)]
        {
            let (ktls, fallback, cork) = ktls_settings();
            crate::ktls_rustls::connect(tcp, cfg, name, ktls, fallback, cork).await
        }
        #[cfg(not(veil_ktls))]
        {
            let _ = ktls_settings;
            crate::simple_tls::connect(tcp, cfg, name).await
        }
    };
    match crate::runtime::timeout(p.cfg.connect_timeout.max(Duration::from_secs(1)), hs).await {
        // Linkerd のプロキシ同士（接続を数える）
        #[cfg(feature = "mesh-linkerd")]
        Ok(Ok(s)) if tls.transport.is_some() => {
            let guard = super::linkerd::metrics::TcpGuard::outbound(
                p.addr,
                &tls.sni,
                p.endpoint().and_then(|e| e.metric_labels.as_deref()),
            );
            let mut io = UpIo::Tracked(Box::new(s), guard);
            if tagged.is_some() {
                let header = linkerd_transport_header(p.addr.port(), &alpn);
                let (r, _) = io.write_all(header).await;
                r?;
            }
            Ok(io)
        }
        Ok(Ok(s)) if tagged.is_some() => {
            let mut io = UpIo::Tls(Box::new(s));
            let header = linkerd_transport_header(p.addr.port(), &alpn);
            let (r, _) = io.write_all(header).await;
            r?;
            Ok(io)
        }
        Ok(Ok(s)) => Ok(UpIo::Tls(Box::new(s))),
        Ok(Err(e)) => {
            super::stats::UPSTREAM_CX_CONNECT_FAIL.fetch_add(1, Ordering::Relaxed);
            Err(e)
        }
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "TLS handshake timeout",
        )),
    }
}

/// Linkerd の transport header（`transport.l5d.io/v1`）。HTTP は中身の版も伝える。
fn linkerd_transport_header(port: u16, alpn: &Alpn) -> Vec<u8> {
    // プレフェース + 長さ（u32 BE） + proto（port = 1: int32、session_protocol = 3: {http1 = 1 | http2 = 2}）
    let mut msg = Vec::with_capacity(16);
    msg.push(0x08);
    let mut v = port as u64;
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            msg.push(b);
            break;
        }
        msg.push(b | 0x80);
    }
    match alpn {
        Alpn::H1 => msg.extend_from_slice(&[0x1a, 0x02, 0x0a, 0x00]),
        Alpn::H2 => msg.extend_from_slice(&[0x1a, 0x02, 0x12, 0x00]),
        Alpn::Tcp => {}
    }
    const PREFACE: &[u8] = b"transport.l5d.io/v1\r\n\r\n";
    let mut out = Vec::with_capacity(PREFACE.len() + 4 + msg.len());
    out.extend_from_slice(PREFACE);
    out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    out.extend_from_slice(&msg);
    out
}

/// Host からポートを除く（`[::1]:8080` は `::1`）。確保しない（同じバッファの切り出し）。
fn host_without_port(host: &Bytes) -> Bytes {
    if host.first() == Some(&b'[') {
        return match host.iter().position(|&b| b == b']') {
            Some(end) => host.slice(1..end),
            None => host.clone(),
        };
    }
    match host.iter().rposition(|&b| b == b':') {
        Some(i) => host.slice(..i),
        None => host.clone(),
    }
}

/// 要求の Host を TLS の名前にする（IP なら IP の名前。SNI は送らない）。名前にならない Host は `None`
/// （検査する名前が無いまま繋がない。B-375）。
fn request_server_name(host: &[u8]) -> Option<rustls::pki_types::ServerName<'static>> {
    let s = std::str::from_utf8(host).ok()?;
    rustls::pki_types::ServerName::try_from(s.to_string()).ok()
}

pub(crate) fn server_name(sni: &str, addr: SocketAddr) -> rustls::pki_types::ServerName<'static> {
    if !sni.is_empty() {
        if let Ok(n) = rustls::pki_types::ServerName::try_from(sni.to_string()) {
            return n;
        }
        // `_` を含む等で DNS 名として通らない SNI は IP に置き換える（SNI は送られない）
    }
    rustls::pki_types::ServerName::IpAddress(addr.ip().into())
}

/// HTTP/2 の接続が ALPN で h2 になったか（平文は常に true＝h2c）。
pub fn negotiated_h2(io: &UpIo) -> bool {
    match io {
        UpIo::Plain(_) => true,
        UpIo::Tls(s) => s.negotiated_h2(),
        #[cfg(feature = "mesh-linkerd")]
        UpIo::Tracked(s, _) => s.negotiated_h2(),
    }
}

// ---------------------------------------------------------------------------
// プール（ワーカーごと）
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    addr: SocketAddr,
    /// TLS の設定（`Arc` のポインタ。平文は 0）
    tls: usize,
    bind: Option<SocketAddr>,
    /// 内部リスナー経由（HBONE のトンネル）か
    internal: bool,
    /// TLS の名前にした要求の Host（B-375。別の名前で検査した接続を使い回さない）
    sni: Option<Bytes>,
}

fn pool_key(p: &Picked) -> PoolKey {
    PoolKey {
        addr: p.addr,
        tls: p.tls.as_ref().map_or(0, |t| Arc::as_ptr(t) as usize),
        bind: p.cfg.bind,
        internal: p.endpoint().is_some_and(|e| e.internal.is_some()),
        sni: p.sni.clone(),
    }
}

struct Idle {
    io: UpIo,
    since: Instant,
    uses: u32,
}

thread_local! {
    static H1_POOL: RefCell<HashMap<PoolKey, Vec<Idle>>> = RefCell::new(HashMap::new());
    static H2_POOL: RefCell<HashMap<PoolKey, Vec<Rc<crate::http2::upstream_mux::H2Mux>>>> =
        RefCell::new(HashMap::new());
}

const H1_POOL_MAX: usize = 128;

/// 平文の接続が相手に閉じられていないか（未読のデータがあれば使わない。B-93 と同じ考え方）。
fn still_open(io: &UpIo) -> bool {
    let fd = io.as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: 1 個の pollfd、待たない
    let r = unsafe { libc::poll(&mut pfd, 1, 0) };
    r == 0
}

/// HTTP/1.1 のアイドル接続を借りる（無ければ `None`）。
pub fn h1_take(p: &Picked) -> Option<(UpIo, u32)> {
    let key = pool_key(p);
    let idle_timeout = p.cfg.idle_timeout;
    H1_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let v = pool.get_mut(&key)?;
        while let Some(i) = v.pop() {
            if i.since.elapsed() >= idle_timeout {
                continue;
            }
            // 1ms 以上アイドルだったものだけ生存確認（B-93）
            if i.since.elapsed() >= Duration::from_millis(1) && !still_open(&i.io) {
                continue;
            }
            return Some((i.io, i.uses));
        }
        None
    })
}

/// HTTP/1.1 の接続を返す。
pub fn h1_put(p: &Picked, io: UpIo, uses: u32) {
    // B-661: TLS のセッションが応答を読む間に close_notify を受けた接続（上流が応答の最後のレコードのすぐ後ろに送り、TCP は
    // 開けたまま）は返さない。ソケットに読めるものが残らないので、取り出すときの `still_open` は開いていると見て渡し、次の
    // 要求が書いた先で EOF を読んで 503 になった。印は読み取りが立てる F-282 の `eof_was_clean`（TLS は close_notify を
    // 受けたか）。`UpIo` の `eof_was_clean` は中のストリームへ渡さず既定の真を返すので、中の TLS のストリームで見る
    let closed = match &io {
        UpIo::Plain(_) => false,
        UpIo::Tls(s) => AsyncReadRent::eof_was_clean(&**s),
        #[cfg(feature = "mesh-linkerd")]
        UpIo::Tracked(s, _) => AsyncReadRent::eof_was_clean(&**s),
    };
    if closed {
        return;
    }
    if p.cfg.max_requests_per_conn > 0 && uses >= p.cfg.max_requests_per_conn {
        return;
    }
    let key = pool_key(p);
    H1_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let v = pool.entry(key).or_default();
        if v.len() < H1_POOL_MAX {
            v.push(Idle {
                io,
                since: Instant::now(),
                uses,
            });
        }
    });
}

/// HTTP/2 の多重化接続を得る（空きのある既存の接続か、新しく張る）。
pub(crate) async fn h2_mux(p: &Picked) -> io::Result<Rc<crate::http2::upstream_mux::H2Mux>> {
    let key = pool_key(p);
    let existing = H2_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let v = pool.entry(key.clone()).or_default();
        v.retain(|m| !m.is_dead());
        v.iter().find(|m| m.has_capacity()).cloned()
    });
    if let Some(m) = existing {
        return Ok(m);
    }
    let io = connect(p, Alpn::H2).await?;
    // Linkerd のプロキシ同士は ALPN を使わず、HTTP/2 はプリフェースで判別する
    let linkerd = p.tls.as_ref().is_some_and(|t| t.transport.is_some());
    if !negotiated_h2(&io) && !linkerd {
        return Err(io::Error::other("upstream did not negotiate h2"));
    }
    let https = !matches!(io, UpIo::Plain(_));
    let mux = Rc::new(crate::http2::upstream_mux::H2Mux::start(
        io,
        https,
        p.cfg.idle_timeout,
    ));
    if linkerd {
        mux.set_keep_host();
    }
    H2_POOL.with(|pool| pool.borrow_mut().entry(key).or_default().push(mux.clone()));
    Ok(mux)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-375: 要求の Host からポートを除いて TLS の名前にする（名前にならない Host は繋がない）
    #[test]
    fn request_host_becomes_tls_server_name() {
        let h = |s: &'static str| host_without_port(&Bytes::from_static(s.as_bytes()));
        assert_eq!(h("api.example.com:443"), "api.example.com");
        assert_eq!(h("api.example.com"), "api.example.com");
        assert_eq!(h("[2001:db8::1]:8443"), "2001:db8::1");
        assert_eq!(h("10.0.0.1:80"), "10.0.0.1");
        assert!(matches!(
            request_server_name(b"api.example.com"),
            Some(rustls::pki_types::ServerName::DnsName(_))
        ));
        assert!(matches!(
            request_server_name(b"2001:db8::1"),
            Some(rustls::pki_types::ServerName::IpAddress(_))
        ));
        assert!(request_server_name(b"bad host").is_none());
        assert!(request_server_name(b"\xff").is_none());
    }

    /// EDS の更新で同じアドレスのエンドポイントの状態を引き継ぐ（F-218）。処理中の要求の終わりは新しい集合にも効く。
    #[test]
    fn endpoint_update_keeps_lb_state() {
        let s = slot_with(vec!["10.0.0.1:80", "10.0.0.2:80"], LbPolicy::LeastRequest);
        let p = pick(&s, None, None, &[]).unwrap();
        p.begin();
        let a = p.addr;
        // 外れ値で排出されたことにする
        s.endpoints.load().endpoints[0]
            .state
            .ejected_until_ms
            .store(u64::MAX, Ordering::Relaxed);
        // 更新: 1 つ目はそのまま、2 つ目は消え、3 つ目が増える
        s.replace_endpoints(EndpointSet::new(vec![
            MeshEndpoint::new("10.0.0.1:80".parse().unwrap()),
            MeshEndpoint::new("10.0.0.3:80".parse().unwrap()),
        ]));
        let eps = s.endpoints.load();
        assert!(eps.endpoints[0].is_ejected(0), "ejection is kept");
        let active = |addr: SocketAddr| {
            eps.endpoints
                .iter()
                .find(|e| e.addr == addr)
                .map(|e| e.state.active.load(Ordering::Relaxed))
        };
        if let Some(n) = active(a) {
            assert_eq!(n, 1, "in-flight request is still counted");
        }
        p.end(false, false);
        if let Some(n) = active(a) {
            assert_eq!(n, 0, "finishing the old pick updates the shared state");
        }
        assert_eq!(active("10.0.0.3:80".parse().unwrap()), Some(0));
    }

    fn slot_with(eps: Vec<&str>, lb: LbPolicy) -> ClusterSlot {
        slot_with_outlier(eps, lb, None)
    }

    fn slot_with_outlier(eps: Vec<&str>, lb: LbPolicy, outlier: Option<OutlierCfg>) -> ClusterSlot {
        let s = ClusterSlot::new("c");
        s.cfg.store(Arc::new(Some(Arc::new(ClusterCfg {
            name: "c".into(),
            kind: ClusterKind::Eds,
            lb,
            connect_timeout: Duration::from_secs(1),
            bind: None,
            tls_matches: Vec::new(),
            tls_default: None,
            auto_sni: false,
            proto: UpstreamProto::Http1,
            idle_timeout: Duration::from_secs(60),
            max_requests_per_conn: 0,
            outlier,
            max_connections: 1024,
            max_pending: 1024,
            max_requests: 1024,
            max_retries: 3,
            service_host: Default::default(),
            service_name: Default::default(),
            service_namespace: Default::default(),
            eds_name: "c".into(),
            svc_labels: None,
            port_override: None,
        }))));
        s.endpoints.store(Arc::new(EndpointSet::new(
            eps.iter()
                .map(|a| MeshEndpoint::new(a.parse().unwrap()))
                .collect(),
        )));
        s
    }

    /// Linkerd の consecutive failure accrual（`discovery::outlier` の形。B-710）: 失敗の数えはエンドポイントごとに 1 つで、
    /// どのワーカー（スレッド）・どの接続の要求も同じ数えに入る。宛先の更新（同じアドレス）は数えと外れを引き継ぐ。
    /// 最大の回数の連続した失敗で外れ、外れている間は選ばれない。成功した要求は数えを 0 に戻す
    #[test]
    fn linkerd_failure_accrual_counts_failures_from_every_worker() {
        let out = OutlierCfg {
            consecutive_5xx: 3,
            consecutive_gateway: 3,
            base_ejection: Duration::from_secs(30),
            max_ejection_percent: 100,
            interval: Duration::from_secs(1),
        };
        let good: SocketAddr = "10.0.0.1:80".parse().unwrap();
        let bad: SocketAddr = "10.0.0.2:80".parse().unwrap();
        let s = Arc::new(slot_with_outlier(
            vec!["10.0.0.1:80", "10.0.0.2:80"],
            LbPolicy::LeastRequest,
            Some(out),
        ));
        // 別のスレッドで、失敗する方を選んだ 1 要求を失敗で終える（1000 回選んで一度も出なければ落とす。止まらない）
        let fail_once = |s: &Arc<ClusterSlot>| {
            let s = s.clone();
            std::thread::spawn(move || {
                let p = (0..1000)
                    .find_map(|_| {
                        let p = pick(&s, None, None, &[]).unwrap();
                        (p.addr == bad).then_some(p)
                    })
                    .expect("the failing endpoint was not picked in 1000 picks");
                p.begin();
                p.end(true, false);
            })
            .join()
            .unwrap();
        };
        let state = |s: &ClusterSlot, a: SocketAddr| {
            let eps = s.endpoints.load();
            let e = eps.endpoints.iter().find(|e| e.addr == a).unwrap();
            (
                e.state.consecutive_5xx.load(Ordering::Relaxed),
                e.is_ejected(crate::mesh::httpcore::now_ms()),
            )
        };
        fail_once(&s);
        fail_once(&s);
        assert_eq!(state(&s, bad), (2, false));
        // 宛先の更新（同じアドレスの集合）は数えを引き継ぐ
        s.replace_endpoints(EndpointSet::new(vec![
            MeshEndpoint::new(good),
            MeshEndpoint::new(bad),
        ]));
        assert_eq!(state(&s, bad), (2, false));
        // 3 回目（また別のスレッド）で外れる
        fail_once(&s);
        assert_eq!(state(&s, bad), (0, true));
        for _ in 0..200 {
            let p = pick(&s, None, None, &[]).unwrap();
            assert_eq!(p.addr, good, "an ejected endpoint was picked");
            p.begin();
            p.end(false, false);
        }
        // 成功は数えを 0 に戻す
        let p = pick(&s, None, None, &[]).unwrap();
        p.begin();
        p.end(true, false);
        assert_eq!(state(&s, good).0, 1);
        let p = pick(&s, None, None, &[]).unwrap();
        p.begin();
        p.end(false, false);
        assert_eq!(state(&s, good), (0, false));
    }

    #[test]
    fn round_robin_and_exclusion() {
        let s = slot_with(vec!["10.0.0.1:80", "10.0.0.2:80"], LbPolicy::RoundRobin);
        let a = pick(&s, None, None, &[]).unwrap().addr;
        let b = pick(&s, None, None, &[]).unwrap().addr;
        assert_ne!(a, b);
        let c = pick(&s, None, None, &[a]).unwrap().addr;
        assert_ne!(c, a);
        let lr = slot_with(vec!["10.0.0.1:80", "10.0.0.2:80"], LbPolicy::LeastRequest);
        let p = pick(&lr, None, None, &[]).unwrap();
        p.begin();
        p.end(false, false);
    }

    #[test]
    fn missing_cluster_and_original_dst() {
        let s = ClusterSlot::new("x");
        assert_eq!(
            pick(&s, None, None, &[]).err(),
            Some(ResponseFlag::NoCluster)
        );
        let e = slot_with(vec![], LbPolicy::RoundRobin);
        assert_eq!(
            pick(&e, None, None, &[]).err(),
            Some(ResponseFlag::NoHealthyUpstream)
        );
    }

    /// B-661: TLS のセッションが応答と一緒に close_notify を受けた接続（上流が応答の最後のレコードのすぐ後ろに 1 回の書き込みで
    /// 送り、TCP は開けたまま）は、HTTP/1.1 のプールへ返さない（取り出せないので、次の要求は新しい接続で送る）。受けていない
    /// 接続は返して、次に取り出せる。以前は `h1_put` が要求の数とプールの大きさしか見ず、`still_open` も読めるものの無い
    /// ソケットを開いていると見たので、次の要求がその接続へ書いて EOF を読み 503 になった
    #[cfg(unix)]
    #[test]
    fn b661_h1_put_drops_tls_connection_that_received_close_notify() {
        use crate::pool::idle_tls_test_util as util;
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let s = slot_with(vec!["127.0.0.1:9"], LbPolicy::RoundRobin);
        let mut wrong = Vec::new();
        for close_notify in [false, true] {
            let picked = pick(&s, None, None, &[]).unwrap();
            let p = util::prepare(util::Sent::Nothing);
            let mut upstream = p.upstream.expect("upstream kept open");
            upstream.respond(close_notify);
            // メッシュと同じく `UpIo` を通して応答を読む（読み取りが close_notify の印を立てる）
            let tls = ClientTls::for_test(p.ours, p.client);
            let io = util::read_response(UpIo::Tls(Box::new(tls)));
            h1_put(&picked, io, 1);
            let taken = h1_take(&picked).is_some();
            if taken == close_notify {
                wrong.push(format!("close_notify {close_notify}: taken={taken}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "the mesh HTTP/1.1 pool decided wrongly: {wrong:?}"
        );
    }

    #[test]
    fn jump_hash_is_stable() {
        for k in 0..100u64 {
            let b = jump_hash(k, 7);
            assert!((0..7).contains(&b));
            assert_eq!(b, jump_hash(k, 7));
        }
    }
}
