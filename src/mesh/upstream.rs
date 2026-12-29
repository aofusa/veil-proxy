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
use std::cell::{Cell, RefCell};
use std::collections::hash_map::{Entry, HashMap};
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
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

    /// 中の接続のとおり（B-769）
    async fn read_ready<T: IoBufMut>(&mut self, buf: T) -> BufResult<usize, T> {
        match self {
            UpIo::Plain(s) => s.read_ready(buf).await,
            UpIo::Tls(s) => s.read_ready(buf).await,
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.read_ready(buf).await,
        }
    }

    /// 中の接続のとおり（B-775。長さの無い応答の EOF が close_notify の後かを見る）
    #[inline]
    fn eof_was_clean(&self) -> bool {
        match self {
            UpIo::Plain(s) => s.eof_was_clean(),
            UpIo::Tls(s) => s.eof_was_clean(),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.eof_was_clean(),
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

/// 上流の HTTP/2 の接続（B-833）
impl crate::http2::upstream_mux::MuxIo for UpIo {
    type Write = crate::http2::upstream_mux::MuxWrite;

    #[inline]
    fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write {
        match self {
            UpIo::Plain(s) => Self::Write::socket(s, buf, at),
            UpIo::Tls(s) => s.begin_write(buf, at),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.begin_write(buf, at),
        }
    }

    #[inline]
    fn poll_write(
        &mut self,
        write: &mut Self::Write,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<(io::Result<usize>, Vec<u8>)> {
        match self {
            UpIo::Plain(s) => write.poll(s.as_raw_fd(), None, cx),
            UpIo::Tls(s) => s.poll_write(write, cx),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.poll_write(write, cx),
        }
    }

    #[cfg(veil_rt_uring)]
    fn write_yielded(write: &Self::Write) -> bool {
        write.yielded()
    }

    fn try_read(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        match self {
            UpIo::Plain(s) => s.try_read(buf),
            UpIo::Tls(s) => s.try_read(buf),
            #[cfg(feature = "mesh-linkerd")]
            UpIo::Tracked(s, _) => s.try_read(buf),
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

/// 選んだエンドポイント。[`Picked::begin`] を呼んだら、要求の終わりに [`Picked::end`]（上流が答えた・上流の側で失敗した）
/// か [`Picked::abandon`]（上流の答えが無い）をちょうど 1 回呼ぶ。どちらも呼ばずに捨てたら、探りだけは返す（Drop。B-728）。
pub struct Picked {
    pub cfg: Arc<ClusterCfg>,
    pub eps: Arc<EndpointSet>,
    /// `eps.endpoints` の添字（元の宛先へ送るクラスタは `usize::MAX`）
    pub idx: usize,
    pub addr: SocketAddr,
    /// [`Picked::new`] だけが入れる（`tls_id` と食い違わせない）
    tls: Option<Arc<UpstreamTls>>,
    /// `tls` の番号（[`TlsId`]。平文は 0）。プールの鍵を作るたびに `tls` の中（参照の数をほかのワーカーが書く確保）を読まない
    tls_id: u64,
    /// TLS の名前にする要求の Host（ポートを除く）。`ClusterCfg::auto_sni` の HTTP の要求だけ（B-375）
    pub sni: Option<Bytes>,
    /// Linkerd の形の外れ値検出の探り（B-728）: 0 は探りでない。探りなら、取ったときにエンドポイントの
    /// `ejected_until_ms` へ書いた値（探りの期限。下の `ROUND_SHIFT` ビット）と、罰の回の印（その上の 16 ビット）。
    /// `end`・`abandon`・Drop が 0 に戻す
    pub probe: Cell<u64>,
}

/// 探りの期限（ミリ秒。B-728）: 探りがこの時間を過ぎても終わらなければ、次の要求も探りとして通す（linkerd2-proxy の探りに
/// 期限は無い。終わらない探りでエンドポイントが外れたままにならないように置く）。結果は先に出た方で決める。
const PROBE_DEADLINE_MS: u64 = 10_000;

/// 外れの 1 語（`EndpointState::ejected_until_ms`）の最下位のビット: 1 なら Linkerd の探りの最中、0 なら罰（B-728）。
const PROBING: u64 = 1;

/// [`Picked::probe`] の、罰の回の印（[`EndpointState::penalties`] の下の 16 ビット）の位置。時刻（ミリ秒）は 48 ビットに
/// 収まる。1 語にまとめ、探りでない要求の [`Picked`] を大きくしない・書く語を増やさない（B-728）。
const ROUND_SHIFT: u32 = 48;

/// 探りを取ったときの [`Picked::probe`] の値（探りの期限と、今の罰の回）。
fn probe_token(st: &EndpointState, deadline: u64) -> u64 {
    (deadline & ((1 << ROUND_SHIFT) - 1))
        | (st.penalties.load(Ordering::Relaxed) as u64) << ROUND_SHIFT
}

/// [`Picked::probe`] の探りの期限。
fn probe_deadline(token: u64) -> u64 {
    token & ((1 << ROUND_SHIFT) - 1)
}

/// 外れ値検出の今（`httpcore::now_ms`）。試験ではスレッドごとに時計を渡せる。
#[inline]
fn clock_ms() -> u64 {
    #[cfg(test)]
    if let Some(t) = tests::TEST_CLOCK.with(Cell::get) {
        return t;
    }
    super::httpcore::now_ms()
}

impl Picked {
    /// `sni` は無し、`probe` は [`Picked::probe`] の値（探りでなければ 0）
    #[inline(always)]
    pub(super) fn new(
        cfg: Arc<ClusterCfg>,
        eps: Arc<EndpointSet>,
        idx: usize,
        addr: SocketAddr,
        tls: Option<Arc<UpstreamTls>>,
        probe: u64,
    ) -> Self {
        Picked {
            cfg,
            eps,
            idx,
            addr,
            tls_id: tls.as_ref().map_or(0, |t| t.id.get()),
            tls,
            sni: None,
            probe: Cell::new(probe),
        }
    }

    /// 上流への TLS の設定（平文は `None`）
    #[inline(always)]
    pub fn tls(&self) -> Option<&Arc<UpstreamTls>> {
        self.tls.as_ref()
    }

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

    /// 上流が答えた（か、上流の側で失敗した）要求の終わり。`status_5xx` は 5xx の応答、`gateway_error` は 502・503・504 の
    /// 応答と上流の側の失敗（接続できない・リセット・タイムアウト）。どちらも偽なら成功。成功の続く経路では、失敗の数えを
    /// 読んで 0 と比べるだけで、共有の語へ書かない（B-728）。探りなら結果を書く（成功で戻し、失敗で次の罰）。
    pub fn end(&self, status_5xx: bool, gateway_error: bool) {
        let Some(e) = self.endpoint() else { return };
        e.state.active.fetch_sub(1, Ordering::Relaxed);
        // 外れ値検出（連続 5xx / ゲートウェイエラー）
        let Some(o) = &self.cfg.outlier else { return };
        let fail = status_5xx || gateway_error;
        if self.probe.get() != 0 && self.end_probe(e, o, fail) {
            return;
        }
        if fail {
            failed(&self.eps, e, o, gateway_error);
        } else if e.state.consecutive_5xx.load(Ordering::Relaxed) != 0 {
            e.state.consecutive_5xx.store(0, Ordering::Relaxed);
        }
    }

    /// 上流の答えの無い終わり（下流の誤り・ローカルの応答など）: 同時要求数だけを戻し、外れ値検出には成功にも失敗にも
    /// 数えない。探りなら探りを返す（次の要求がすぐ探りを取れる。B-728）。
    pub fn abandon(&self) {
        let Some(e) = self.endpoint() else { return };
        e.state.active.fetch_sub(1, Ordering::Relaxed);
        if self.probe.get() != 0 {
            self.give_back_probe(e);
        }
    }

    /// 探りの結果（Linkerd の probation）: 成功なら戻し（次の罰は最小から）、失敗なら次の罰（倍。最大まで）。期限を過ぎて次の
    /// 探りが出ていても、同じ罰の後の探りの間では先に出た結果で決める（要求がどれも期限より長いエンドポイントが、戻れない・
    /// 罰が延びないままにならない）。探りの段が既に終わっていれば（ほかの探りの結果で決まった。その後の罰の探りが出ている
    /// ものを含む）何も書かずに偽を返し、普通の要求として扱う（戻していれば数え、外れている間なら捨てる）。
    #[cold]
    #[inline(never)]
    fn end_probe(&self, e: &MeshEndpoint, o: &OutlierCfg, fail: bool) -> bool {
        let round = self.probe.replace(0) >> ROUND_SHIFT;
        let st = &e.state;
        let mut v = st.ejected_until_ms.load(Ordering::Relaxed);
        while v & PROBING != 0 && round == st.penalties.load(Ordering::Relaxed) as u16 as u64 {
            let n = st.ejections.load(Ordering::Relaxed);
            let to = if fail {
                ejected_until(clock_ms(), penalty_ms(o, n))
            } else {
                // 戻す前に 0 にする（戻した後の失敗の数えを消さない）。罰の回数は、次に外すときに最初から数える
                st.consecutive_5xx.store(0, Ordering::Relaxed);
                0
            };
            match st
                .ejected_until_ms
                .compare_exchange(v, to, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => {
                    if fail {
                        st.ejections.store(n.saturating_add(1), Ordering::Relaxed);
                        st.penalties.fetch_add(1, Ordering::Relaxed);
                    }
                    return true;
                }
                Err(cur) => v = cur,
            }
        }
        false
    }

    /// 結果の無いまま終わった探りを返す: 罰の明けた値に戻し、次の要求が探りを取れるようにする（ほかの要求が引き継いだ・
    /// 結果が決まった後の状態は上書きしない）。
    #[cold]
    #[inline(never)]
    fn give_back_probe(&self, e: &MeshEndpoint) {
        let p = probe_deadline(self.probe.replace(0));
        let over = (clock_ms().min(p) & !PROBING).max(2);
        let _ = e.state.ejected_until_ms.compare_exchange(
            p,
            over,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

impl Drop for Picked {
    /// `end`・`abandon` を呼ばずに捨てた探り（要求のフューチャの取り消し・送る前の終わり）を返す（B-728）。
    #[inline]
    fn drop(&mut self) {
        if self.probe.get() != 0 {
            if let Some(e) = self.endpoint() {
                self.give_back_probe(e);
            }
        }
    }
}

/// 上流の側の失敗 1 回: 続けての失敗を 1 足し、回数に達したら数えを 0 にして外すかを決める（外さなくても 0 にする。Envoy の
/// `onConsecutiveErrorWorker`）。外している間の失敗は数えない（Envoy は外したホストで検出せず、戻すときに数えを 0 にする。
/// Linkerd は門の閉じた間の応答を捨てるので、罰が明けて探りを待つ間も数えない）。
#[cold]
#[inline(never)]
fn failed(eps: &EndpointSet, e: &MeshEndpoint, o: &OutlierCfg, gateway_error: bool) {
    let st = &e.state;
    let v = st.ejected_until_ms.load(Ordering::Relaxed);
    if v != 0 && !(matches!(o.readmit, Readmit::Envoy { .. }) && v <= clock_ms()) {
        return;
    }
    let n = st.consecutive_5xx.fetch_add(1, Ordering::Relaxed) + 1;
    let hit = (o.consecutive_5xx > 0 && n >= o.consecutive_5xx as usize)
        || (gateway_error && o.consecutive_gateway > 0 && n >= o.consecutive_gateway as usize);
    if hit {
        st.consecutive_5xx.store(0, Ordering::Relaxed);
        try_eject(eps, e, o, v);
    }
}

/// 回数に達したエンドポイントを外す（Envoy の `ejectHost`）。`v` は呼び手が読んだ外れの 1 語（0 か、Envoy の時間の過ぎた値）。
/// - 上限（B-733）: 外れているものに 1 足した割合が `max_ejection_percent` 以下のときだけ外す（0 % は外さない）。
///   `always_eject_one` なら、外れているものが無いときは上限を超えても外す。
/// - 外す時間（B-728）: [`penalty_ms`]。Envoy の回数は、戻してから過ぎた `interval` の数だけ減らしてから数える（Envoy は
///   `interval` ごとの見回りで 1 ずつ減らす。時計の仕事をデータプレーンに足さないよう、次に外すときにまとめて引く）。
/// - `v` からの compare-exchange で書き、同時に回数に達した要求が 2 回外さない。
fn try_eject(eps: &EndpointSet, e: &MeshEndpoint, o: &OutlierCfg, v: u64) {
    let now = clock_ms();
    let ejected = eps.endpoints.iter().filter(|x| x.is_ejected(now)).count();
    let within = (ejected + 1) * 100 <= eps.endpoints.len() * o.max_ejection_percent as usize;
    if !(within || (o.always_eject_one && ejected == 0)) {
        return;
    }
    let st = &e.state;
    let n = match o.readmit {
        Readmit::Envoy { .. } => {
            // 戻した時刻（時間が過ぎてまだ選ばれていなければ、過ぎた時刻）
            let back = match v {
                0 => st.readmitted_ms.load(Ordering::Relaxed),
                v => v,
            };
            let quiet = now
                .saturating_sub(back)
                .checked_div(o.interval.as_millis() as u64)
                .unwrap_or(0);
            st.ejections
                .load(Ordering::Relaxed)
                .saturating_sub(quiet.min(u32::MAX as u64) as u32)
        }
        // 門が開いていた（戻した）後の最初の罰は最小から
        Readmit::Linkerd { .. } => 0,
    };
    let until = ejected_until(now, penalty_ms(o, n));
    if st
        .ejected_until_ms
        .compare_exchange(v, until, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        st.ejections.store(next_ejections(o, n), Ordering::Relaxed);
        st.penalties.fetch_add(1, Ordering::Relaxed);
    }
}

/// 外れの 1 語に書く、外す時間の終わり（0 でなく、探りの印の無い値）。
fn ejected_until(now: u64, penalty: u64) -> u64 {
    (now.saturating_add(penalty).saturating_add(1) & !PROBING).max(2)
}

/// 今までの回数 `n` から外した後の回数（Envoy は `n × base < max + base` の間だけ増やす。Linkerd は罰の回数）。
fn next_ejections(o: &OutlierCfg, n: u32) -> u32 {
    if let Readmit::Envoy { max_ejection, .. } = o.readmit {
        let base = o.base_ejection.as_millis() as u64;
        let max = max_ejection.as_millis() as u64;
        if (n as u64).saturating_mul(base) >= max.saturating_add(base) {
            return n;
        }
    }
    n.saturating_add(1)
}

/// 外す時間（ミリ秒。B-728）。`n` は今までの回数（Envoy は減らした後の数、Linkerd は罰の回数）。
/// - Envoy: `min(base × 外した後の回数, max_ejection)` に 0〜`jitter` のゆらぎを足す（`checkHostForUneject`）。
/// - Linkerd: `min(min_backoff × 2^n, max_backoff)` に、その `jitter_ratio` 倍までのゆらぎを足す（足して `max_backoff` を
///   超えない。linkerd2-proxy の `ExponentialBackoff`）。
fn penalty_ms(o: &OutlierCfg, n: u32) -> u64 {
    let base = o.base_ejection.as_millis() as u64;
    match o.readmit {
        Readmit::Envoy {
            max_ejection,
            jitter,
        } => {
            let t = base
                .saturating_mul(next_ejections(o, n) as u64)
                .min(max_ejection.as_millis() as u64);
            match jitter.as_millis() as u64 {
                0 => t,
                j => t.saturating_add(super::httpcore::rand_u64() % j.saturating_add(1)),
            }
        }
        Readmit::Linkerd {
            max_backoff,
            jitter_ratio,
        } => {
            let max = max_backoff.as_millis() as u64;
            let t = 1u64
                .checked_shl(n)
                .map_or(max, |m| base.saturating_mul(m).min(max));
            if jitter_ratio <= 0.0 {
                return t;
            }
            let r = (super::httpcore::rand_u64() >> 11) as f64 / (1u64 << 53) as f64;
            let j = (t as f64 * jitter_ratio as f64 * r) as u64;
            t.saturating_add(j.min(max.saturating_sub(t)))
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
        return Ok(Picked::new(cfg, eps, usize::MAX, addr, tls, 0));
    }
    if eps.healthy.is_empty() {
        return Err(ResponseFlag::NoHealthyUpstream);
    }
    let mut idx = select(&eps, &cfg, hash, exclude);
    // 外れの 1 語が 0 でないもの（外す時間が過ぎた・全部使えないので外れたものを選んだ）だけ、戻す・探りを取る（B-728）。
    // 外していないエンドポイントは、この 1 回の読みと 0 との比べだけ（時計は読まない）
    let mut probe = 0;
    if eps.endpoints[idx]
        .state
        .ejected_until_ms
        .load(Ordering::Relaxed)
        != 0
    {
        (idx, probe) = settle(&eps, &cfg, idx, hash, exclude);
    }
    let ep = &eps.endpoints[idx];
    let tls = match &ep.tls {
        Some(t) => Some(t.clone()),
        None => cfg.tls_for(ep).cloned(),
    };
    // 内部アドレスで元の宛先がメタデータに無いものは、接続の元の宛先を使う（waypoint の direct チェーン）
    let addr = match (&ep.internal, orig_dst) {
        (Some(_), Some(d)) if ep.addr.port() == 0 => d,
        _ => ep.addr,
    };
    Ok(Picked::new(cfg, eps, idx, addr, tls, probe))
}

/// 釣り合わせの方式で 1 つ選ぶ。どの方式も、使える（外れていない・外す時間が過ぎた・`exclude` に無い）エンドポイントがある
/// 間は使えないものを返さない。全部使えないときだけ使えないものを返す（パニック。B-710）。
#[inline(always)]
fn select(eps: &EndpointSet, cfg: &ClusterCfg, hash: Option<u64>, exclude: &[SocketAddr]) -> usize {
    let n = eps.healthy.len();
    if n == 1 {
        eps.healthy[0]
    } else if let Some(h) = hash {
        // 一貫性ハッシュ（jump consistent hash。リング・Maglev の代わり）。選んだものが使えなければ並びの次の使えるものへ
        // （ほかの鍵は自分のエンドポイントのまま）
        let b = jump_hash(h, n as i32) as usize;
        let i = eps.healthy[b];
        if usable(eps, i, exclude) {
            i
        } else {
            next_usable(eps, b, exclude).unwrap_or(i)
        }
    } else {
        match cfg.lb {
            LbPolicy::LeastRequest => {
                // power of two choices（Envoy の LEAST_REQUEST と同じ）
                let mut best = None;
                for _ in 0..2 {
                    let i = eps.healthy[super::httpcore::rand_u32() as usize % n];
                    if !usable(eps, i, exclude) {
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
                    None => rr_pick(eps, exclude),
                }
            }
            LbPolicy::Random => {
                let i = eps.healthy[super::httpcore::rand_u32() as usize % n];
                if usable(eps, i, exclude) {
                    i
                } else {
                    rr_pick(eps, exclude)
                }
            }
            _ => rr_pick(eps, exclude),
        }
    }
}

/// 選んだものの外れの 1 語が 0 でないとき（B-728）: 外す時間が過ぎていれば、Envoy の形は戻し、Linkerd の形は探りを取る
/// （`(添字, 探りの値)` を返す）。まだ外れている（全部使えないので選んだ〈パニック〉）ならそのまま送る（探りではないので、
/// 結果は数えない）。選んだ後にほかの要求が探りを取った・外したなら、使えるものがある間は選び直す。
#[cold]
#[inline(never)]
fn settle(
    eps: &EndpointSet,
    cfg: &ClusterCfg,
    mut idx: usize,
    hash: Option<u64>,
    exclude: &[SocketAddr],
) -> (usize, u64) {
    let linkerd = matches!(
        cfg.outlier,
        Some(OutlierCfg {
            readmit: Readmit::Linkerd { .. },
            ..
        })
    );
    // 選び直すのは、同じエンドポイントをほかの要求と取り合って負けたときだけ（エンドポイントの数で止める）
    for _ in 0..=eps.healthy.len() {
        let st = &eps.endpoints[idx].state;
        let now = clock_ms();
        let v = st.ejected_until_ms.load(Ordering::Relaxed);
        if v == 0 {
            return (idx, 0);
        }
        #[cfg(test)]
        tests::between_read_and_exchange();
        if v <= now {
            let to = if linkerd {
                now.saturating_add(PROBE_DEADLINE_MS) | PROBING
            } else {
                // 次に外すときに、ここから `interval` ごとに外した回数を減らす（後戻りさせない）
                st.readmitted_ms.fetch_max(v, Ordering::Relaxed);
                0
            };
            if st
                .ejected_until_ms
                .compare_exchange(v, to, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return (idx, if linkerd { probe_token(st, to) } else { 0 });
            }
        }
        if !eps.healthy.iter().any(|&h| usable(eps, h, exclude)) {
            return (idx, 0);
        }
        idx = select(eps, cfg, hash, exclude);
    }
    (idx, 0)
}

/// 使える（外れていない〈外れの 1 語が 0〉か外す時間が過ぎた・`exclude` に無い）エンドポイントか。閉包にせず値で渡す
/// （`&dyn Fn` で渡すと閉包の中身を毎回スタックに作り、使えないものの無い選択にも命令が載る。B-710）。外していない
/// エンドポイントは 1 回の読みと 0 との比べだけで、時計を読まない（B-728）。
#[inline(always)]
fn usable(eps: &EndpointSet, i: usize, exclude: &[SocketAddr]) -> bool {
    let e = &eps.endpoints[i];
    let v = e.state.ejected_until_ms.load(Ordering::Relaxed);
    (v == 0 || time_over(v)) && !exclude.contains(&e.addr)
}

/// 外れの 1 語が 0 でないエンドポイントの、外す時間（か探りの期限）が過ぎたか（B-728）。
#[cold]
#[inline(never)]
fn time_over(v: u64) -> bool {
    v <= clock_ms()
}

/// ラウンドロビン（重みがあれば重み付き。重みは最大公約数で割ってあり、等しければ単純なラウンドロビン）の次の 1 つ。
/// 使えなければ、使えるものの中から重みに比例して選ぶ（[`usable_by_weight`]）。使えるものが無ければ次の 1 つ（パニック）。
fn rr_pick(eps: &EndpointSet, exclude: &[SocketAddr]) -> usize {
    let n = eps.healthy.len();
    let c = eps.rr.fetch_add(1, Ordering::Relaxed);
    let i = if eps.total_weight != n as u64 {
        // 重み付き: 各エンドポイントが重みの数だけ続けて選ばれる（大きな重みは偏って続く。B-710）
        let mut r = (c as u64) % eps.total_weight.max(1);
        let mut pick = eps.healthy[0];
        for (&h, &w) in eps.healthy.iter().zip(&eps.weights) {
            let w = w as u64;
            if r < w {
                pick = h;
                break;
            }
            r -= w;
        }
        pick
    } else {
        eps.healthy[c % n]
    };
    if usable(eps, i, exclude) {
        return i;
    }
    usable_by_weight(eps, exclude).unwrap_or(i)
}

/// 使えるエンドポイントから、重みに比例して 1 つ選ぶ（健康な並びを 1 回だけ走査する重み付きの貯留抽出。確保しない）。
/// 使えるものが無ければ `None`。選んだものが使えなかったときだけ通る。
#[cold]
#[inline(never)]
fn usable_by_weight(eps: &EndpointSet, exclude: &[SocketAddr]) -> Option<usize> {
    let mut total = 0u64;
    let mut pick = None;
    for (&h, &w) in eps.healthy.iter().zip(&eps.weights) {
        if !usable(eps, h, exclude) {
            continue;
        }
        let w = w as u64;
        total += w;
        if super::httpcore::rand_u64() % total < w {
            pick = Some(h);
        }
    }
    pick
}

/// 健康な並びの `b` 番目の次から順に見て、最初の使えるエンドポイント（一貫性ハッシュの選んだものが使えないとき）。
#[cold]
#[inline(never)]
fn next_usable(eps: &EndpointSet, b: usize, exclude: &[SocketAddr]) -> Option<usize> {
    let n = eps.healthy.len();
    (1..n)
        .map(|k| eps.healthy[(b + k) % n])
        .find(|&i| usable(eps, i, exclude))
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
    /// TLS の設定（[`TlsId`]。平文は 0）
    tls: u64,
    bind: Option<SocketAddr>,
    /// 内部リスナー経由（HBONE のトンネル）か
    internal: bool,
    /// TLS の名前にした要求の Host（B-375。別の名前で検査した接続を使い回さない）
    sni: Option<Bytes>,
}

fn pool_key(p: &Picked) -> PoolKey {
    PoolKey {
        addr: p.addr,
        tls: p.tls_id,
        bind: p.cfg.bind,
        internal: p.endpoint().is_some_and(|e| e.internal.is_some()),
        sni: p.sni.clone(),
    }
}

struct Idle {
    io: UpIo,
    since: Instant,
    /// 返したクラスタのアイドルの期限
    timeout: Duration,
    uses: u32,
}

/// 1 つの鍵の下のアイドルの接続
struct H1Slot {
    idle: Vec<Idle>,
    /// 鍵の TLS の設定（平文は `None`）。解放されたら、この鍵はもう引かれない
    tls: Option<Weak<UpstreamTls>>,
}

thread_local! {
    static H1_POOL: RefCell<HashMap<PoolKey, H1Slot>> = RefCell::new(HashMap::new());
    static H2_POOL: RefCell<HashMap<PoolKey, Vec<Rc<crate::http2::upstream_mux::H2Mux>>>> =
        RefCell::new(HashMap::new());
    /// このワーカーの見回り（[`watch_pools`]）が居るか
    static WATCHING: Cell<bool> = const { Cell::new(false) };
}

const H1_POOL_MAX: usize = 128;

/// プールの見回りの間隔。もう引かれない接続を閉じるのは、HTTP/1.1 の、TLS の設定が解放された接続ならその後のこの時間まで、
/// ほかはアイドルの期限の後のこの時間まで。
pub(super) const SWEEP_EVERY: Duration = Duration::from_secs(10);

/// 見回りが居る間の印（タスクがどう終わっても下ろす）
struct Watching;

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = WATCHING.try_with(|w| w.set(false));
    }
}

/// このワーカーのプールの見回りが居なければ始める。取り出しと返却は同じ鍵の下しか見ないので、消えたエンドポイント・
/// 置き換わった TLS の設定の接続は、見回りだけが片付ける。プールに鍵を足した時（要求ごとではない）に呼ぶ。プールが全部空に
/// なれば終わる。
// B-1384
#[cold]
#[inline(never)]
pub(super) fn watch_pools() {
    if WATCHING.replace(true) {
        return;
    }
    let watching = Watching;
    crate::runtime::spawn(async move {
        let _watching = watching;
        // 試験は 10 秒を待たない
        let every = if cfg!(test) {
            Duration::from_millis(50)
        } else {
            SWEEP_EVERY
        };
        loop {
            crate::runtime::time::sleep(every).await;
            if !sweep_pools(Instant::now()) {
                return;
            }
        }
    });
}

/// 期限を過ぎた HTTP/1.1 の接続・解放された TLS の設定の HTTP/1.1 の接続・終わった HTTP/2 の接続の控えを捨て、空になった鍵を
/// 消す。まだ何か残っていれば真。
///
/// 終わっていない HTTP/2 の接続には触らない: 解放された設定の鍵は引かれないので新しいストリームは載らず、処理中のストリームが
/// 終われば、接続が自分のアイドルの期限（`H2Mux::start` に渡した物）で閉じる。
pub(super) fn sweep_pools(now: Instant) -> bool {
    let h1 = H1_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        pool.retain(|_, s| {
            if s.tls.as_ref().is_some_and(|t| t.strong_count() == 0) {
                return false;
            }
            s.idle
                .retain(|i| now.saturating_duration_since(i.since) < i.timeout);
            !s.idle.is_empty()
        });
        !pool.is_empty()
    });
    let h2 = H2_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        pool.retain(|_, v| {
            v.retain(|m| !m.is_dead());
            !v.is_empty()
        });
        !pool.is_empty()
    });
    let hbone = super::hbone::sweep();
    h1 || h2 || hbone
}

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
        let v = &mut pool.get_mut(&key)?.idle;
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
    // 受けたか）。平文は常に真を返すので除く
    if !matches!(io, UpIo::Plain(_)) && io.eof_was_clean() {
        return;
    }
    if p.cfg.max_requests_per_conn > 0 && uses >= p.cfg.max_requests_per_conn {
        return;
    }
    let key = pool_key(p);
    H1_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let v = match pool.entry(key) {
            Entry::Occupied(e) => &mut e.into_mut().idle,
            Entry::Vacant(e) => {
                watch_pools();
                let slot = H1Slot {
                    idle: Vec::new(),
                    tls: p.tls.as_ref().map(Arc::downgrade),
                };
                &mut e.insert(slot).idle
            }
        };
        if v.len() < H1_POOL_MAX {
            v.push(Idle {
                io,
                since: Instant::now(),
                timeout: p.cfg.idle_timeout,
                uses,
            });
        }
    });
}

/// このスレッドのプールに在る HTTP/1.1 の接続を数えて捨てる（残すとスレッドの終わりに捨てられる）
#[cfg(test)]
pub(super) fn h1_pooled() -> usize {
    H1_POOL.with(|pool| pool.borrow_mut().drain().map(|(_, s)| s.idle.len()).sum())
}

/// HTTP/2 の多重化接続を得る（空きのある既存の接続か、新しく張る）。
pub(crate) async fn h2_mux(p: &Picked) -> io::Result<Rc<crate::http2::upstream_mux::H2Mux>> {
    let key = pool_key(p);
    let existing = H2_POOL.with(|pool| {
        // 鍵は接続を張れてから足す（繋がらない宛先の鍵を残さない）
        let mut pool = pool.borrow_mut();
        let v = pool.get_mut(&key)?;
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
    watch_pools();
    Ok(mux)
}

/// このスレッドのプールの鍵の数（HTTP/1.1・HTTP/2）
#[cfg(test)]
pub(super) fn pool_keys() -> (usize, usize) {
    let h2 = H2_POOL.with(|p| p.borrow().len());
    (H1_POOL.with(|p| p.borrow().len()), h2)
}

/// このスレッドの HTTP/2 のプールの接続が全部終わるのを待つ（上流を閉じた後に呼ぶ。試験の後始末）。
#[cfg(test)]
pub(super) async fn h2_pool_drained() {
    let live = || H2_POOL.with(|p| p.borrow().values().flatten().any(|m| !m.is_dead()));
    for _ in 0..4000 {
        if !live() {
            return;
        }
        crate::runtime::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("an upstream HTTP/2 connection does not end after the upstream closes");
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// 外れ値検出の試験の時計（`None` は本物。スレッドごと）
        pub(super) static TEST_CLOCK: Cell<Option<u64>> = const { Cell::new(None) };
        /// `settle` が外れの 1 語を読んでから書くまでの間に 1 回だけ割り込む、ほかの要求（B-728）
        static OTHER_REQUEST: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// `settle` の読みと compare-exchange の間（ほかのワーカーが先に書く順を、1 つのスレッドで必ず作る）
    pub(super) fn between_read_and_exchange() {
        let other = OTHER_REQUEST.with(|o| o.borrow_mut().take());
        if let Some(f) = other {
            f();
        }
    }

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
        let out = linkerd_outlier(3, 30, 60);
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

    /// 重み付きのエンドポイント（`(アドレス, 重み)` の並び）のクラスタ
    fn weighted_slot(eps: &[(&str, u32)], lb: LbPolicy) -> ClusterSlot {
        let s = slot_with(vec![], lb);
        s.endpoints.store(Arc::new(EndpointSet::new(
            eps.iter()
                .map(|(a, w)| {
                    let mut e = MeshEndpoint::new(a.parse().unwrap());
                    e.weight = *w;
                    e
                })
                .collect(),
        )));
        s
    }

    /// エンドポイントを外れたことにする（外れ値検出の 30 秒の代わりに、ずっと）
    fn eject(s: &ClusterSlot, a: SocketAddr) {
        let eps = s.endpoints.load();
        let e = eps.endpoints.iter().find(|e| e.addr == a).unwrap();
        e.state.ejected_until_ms.store(u64::MAX, Ordering::Relaxed);
    }

    const POLICIES: [LbPolicy; 3] = [
        LbPolicy::LeastRequest,
        LbPolicy::Random,
        LbPolicy::RoundRobin,
    ];

    /// B-710: Linkerd の宛先は全部の重みが 10000。外れた（または `exclude` の）エンドポイントは、使えるものがある間は
    /// LEAST_REQUEST・RANDOM・ROUND_ROBIN・一貫性ハッシュのどれでも選ばれない。並びの両方の順と、ラウンドロビンの位置の
    /// 両方の範囲（直す前は 10000 ずつの範囲で、外れた方の範囲にいると同じ方を続けて試し、最後の 1 行が偶奇で選んで
    /// 外れた方へ送った）で確かめる
    #[test]
    fn pick_never_returns_an_unusable_endpoint_with_linkerd_weights() {
        let good: SocketAddr = "10.0.0.1:80".parse().unwrap();
        let bad: SocketAddr = "10.0.0.2:80".parse().unwrap();
        let orders = [
            [("10.0.0.1:80", 10000), ("10.0.0.2:80", 10000)],
            [("10.0.0.2:80", 10000), ("10.0.0.1:80", 10000)],
        ];
        let ex = [bad];
        for order in orders {
            for lb in POLICIES {
                for ejected in [true, false] {
                    let s = weighted_slot(&order, lb);
                    let exclude: &[SocketAddr] = if ejected {
                        eject(&s, bad);
                        &[]
                    } else {
                        &ex
                    };
                    let what = if ejected { "ejected" } else { "excluded" };
                    for start in [0usize, 1, 5_000, 9_999, 10_000, 10_001, 15_000, 19_999] {
                        s.endpoints.load().rr.store(start, Ordering::Relaxed);
                        for _ in 0..200 {
                            let p = pick(&s, None, None, exclude).unwrap();
                            assert_eq!(
                                p.addr, good,
                                "{lb:?}: {what} endpoint picked (order {order:?}, rr {start})"
                            );
                        }
                    }
                    for h in 0..2_000u64 {
                        let p = pick(&s, None, Some(h), exclude).unwrap();
                        assert_eq!(
                            p.addr, good,
                            "hash {h}: {what} endpoint picked (order {order:?})"
                        );
                    }
                }
            }
        }
    }

    /// B-710: 重みは健康なものの最大公約数で割る（等しい重みは重みの無い場合と同じ単純なラウンドロビンになる）
    #[test]
    fn endpoint_weights_are_divided_by_their_gcd() {
        let w = |eps: &[(&str, u32)]| {
            let s = weighted_slot(eps, LbPolicy::RoundRobin);
            let e = s.endpoints.load();
            (e.total_weight, e.weights.clone())
        };
        let (a, b, c) = ("10.0.0.1:80", "10.0.0.2:80", "10.0.0.3:80");
        assert_eq!(w(&[(a, 10000), (b, 10000)]), (2, vec![1, 1]));
        assert_eq!(w(&[(a, 30), (b, 10), (c, 30)]), (7, vec![3, 1, 3]));
        assert_eq!(w(&[(a, 7), (b, 5)]), (12, vec![7, 5]));
        assert_eq!(
            w(&[(a, 0), (b, 0)]),
            (2, vec![1, 1]),
            "weight 0 counts as 1"
        );
        assert_eq!(w(&[(a, u32::MAX), (b, u32::MAX)]), (2, vec![1, 1]));
        assert_eq!(w(&[(a, 10000)]), (1, vec![1]));
        // 等しい重みは単純なラウンドロビン（1 つおき。以前は 10000 回ずつ続いた）
        let s = weighted_slot(&[(a, 10000), (b, 10000)], LbPolicy::RoundRobin);
        let p: Vec<SocketAddr> = (0..4)
            .map(|_| pick(&s, None, None, &[]).unwrap().addr)
            .collect();
        assert!(p[0] != p[1] && p[0] == p[2] && p[1] == p[3], "{p:?}");
    }

    /// 重みの違うエンドポイント（3:1）と、外れたもの: 外れたものは選ばれず、ROUND_ROBIN は使えるものの重みの比（3:1）を
    /// 保つ（外れたものの番のときは、使えるものの中から重みに比例して選ぶ）。一貫性ハッシュは、選んだものが使えれば
    /// 外れる前と同じエンドポイント（ほかの鍵は動かない）
    #[test]
    fn weighted_pick_skips_unusable_endpoints_and_keeps_the_ratio() {
        let (a, b, x) = ("10.0.0.1:80", "10.0.0.2:80", "10.0.0.3:80");
        let xa: SocketAddr = x.parse().unwrap();
        for order in [[(a, 30), (b, 10), (x, 30)], [(x, 30), (b, 10), (a, 30)]] {
            for lb in POLICIES {
                let s = weighted_slot(&order, lb);
                let before: Vec<SocketAddr> = (0..500u64)
                    .map(|h| pick(&s, None, Some(h), &[]).unwrap().addr)
                    .collect();
                eject(&s, xa);
                let (mut na, mut nb) = (0, 0);
                for _ in 0..4_200 {
                    let p = pick(&s, None, None, &[]).unwrap();
                    assert_ne!(
                        p.addr, xa,
                        "{lb:?}: ejected endpoint picked (order {order:?})"
                    );
                    if p.addr == a.parse().unwrap() {
                        na += 1;
                    } else {
                        nb += 1;
                    }
                }
                if lb == LbPolicy::RoundRobin {
                    // 期待は B が 1,050（重みの番の 600 と、外れたものの番 1,800 の 4 分の 1）。標準偏差は約 18
                    assert!(
                        (950..=1150).contains(&nb),
                        "3:1 not kept: a={na} b={nb} (order {order:?})"
                    );
                }
                for (h, &prev) in before.iter().enumerate() {
                    let now = pick(&s, None, Some(h as u64), &[]).unwrap().addr;
                    assert_ne!(
                        now, xa,
                        "hash {h}: ejected endpoint picked (order {order:?})"
                    );
                    if prev != xa {
                        assert_eq!(now, prev, "hash {h}: a key of a usable endpoint moved");
                    }
                }
            }
        }
    }

    /// 全部使えない（外れた・`exclude`）ときは、今までどおり 1 つを返す（パニック）
    #[test]
    fn pick_with_every_endpoint_unusable_still_returns_one() {
        let all: [SocketAddr; 2] = [
            "10.0.0.1:80".parse().unwrap(),
            "10.0.0.2:80".parse().unwrap(),
        ];
        for lb in POLICIES {
            for w in [1, 10000] {
                let s = weighted_slot(&[("10.0.0.1:80", w), ("10.0.0.2:80", w)], lb);
                for _ in 0..50 {
                    assert!(all.contains(&pick(&s, None, None, &all).unwrap().addr));
                    assert!(all.contains(&pick(&s, None, Some(9), &all).unwrap().addr));
                }
                eject(&s, all[0]);
                eject(&s, all[1]);
                for _ in 0..50 {
                    assert!(all.contains(&pick(&s, None, None, &[]).unwrap().addr));
                    assert!(all.contains(&pick(&s, None, Some(9), &[]).unwrap().addr));
                }
            }
        }
    }

    /// 外れ値検出の試験の時計（このスレッドだけ。捨てると本物に戻る）
    struct TestClock;

    /// 試験の時計の始まり（偶数: 外れの 1 語が丸められない）
    const T0: u64 = 1_000_000;

    impl TestClock {
        fn at(ms: u64) -> TestClock {
            TEST_CLOCK.with(|c| c.set(Some(ms)));
            TestClock
        }
        fn set(&self, ms: u64) {
            TEST_CLOCK.with(|c| c.set(Some(ms)));
        }
        fn advance(&self, ms: u64) {
            self.set(clock_ms() + ms);
        }
    }

    impl Drop for TestClock {
        fn drop(&mut self) {
            TEST_CLOCK.with(|c| c.set(None));
        }
    }

    /// Linkerd の consecutive failures（`max` 回・`min_backoff` 秒・`max_backoff` 秒・ゆらぎ無し）
    fn linkerd_outlier(max: u32, min_s: u64, max_s: u64) -> OutlierCfg {
        OutlierCfg {
            consecutive_5xx: max,
            consecutive_gateway: max,
            base_ejection: Duration::from_secs(min_s),
            max_ejection_percent: 100,
            always_eject_one: false,
            interval: Duration::from_secs(1),
            readmit: Readmit::Linkerd {
                max_backoff: Duration::from_secs(max_s),
                jitter_ratio: 0.0,
            },
        }
    }

    /// Envoy の外れ値検出（連続 5xx `c5` 回・base 秒・max 秒・ゆらぎ無し・上限 100 %・interval 10 秒）
    fn envoy_outlier(c5: u32, base_s: u64, max_s: u64) -> OutlierCfg {
        OutlierCfg {
            consecutive_5xx: c5,
            consecutive_gateway: 0,
            base_ejection: Duration::from_secs(base_s),
            max_ejection_percent: 100,
            always_eject_one: false,
            interval: Duration::from_secs(10),
            readmit: Readmit::Envoy {
                max_ejection: Duration::from_secs(max_s),
                jitter: Duration::ZERO,
            },
        }
    }

    /// 重み付きで外れ値検出のあるクラスタ
    fn outlier_slot(eps: &[(&str, u32)], lb: LbPolicy, out: OutlierCfg) -> ClusterSlot {
        let s = slot_with_outlier(vec![], lb, Some(out));
        s.endpoints.store(Arc::new(EndpointSet::new(
            eps.iter()
                .map(|(a, w)| {
                    let mut e = MeshEndpoint::new(a.parse().unwrap());
                    e.weight = *w;
                    e
                })
                .collect(),
        )));
        s
    }

    fn state_of(s: &ClusterSlot, a: SocketAddr) -> Arc<EndpointState> {
        let eps = s.endpoints.load();
        eps.endpoints
            .iter()
            .find(|e| e.addr == a)
            .unwrap()
            .state
            .clone()
    }

    /// 外す時間の残り（ミリ秒）
    fn remaining(st: &EndpointState) -> u64 {
        st.ejected_until_ms
            .load(Ordering::Relaxed)
            .saturating_sub(clock_ms())
    }

    fn word(st: &EndpointState) -> u64 {
        st.ejected_until_ms.load(Ordering::Relaxed)
    }

    fn count(st: &EndpointState) -> u32 {
        st.ejections.load(Ordering::Relaxed)
    }

    /// `a` を選ぶまで選び（ほかを選んだら成功で終える）、選んだもの（`begin` 済み）を返す（1000 回で出なければ落とす）
    fn pick_until(s: &ClusterSlot, a: SocketAddr) -> Picked {
        for _ in 0..1000 {
            let p = pick(s, None, None, &[]).unwrap();
            p.begin();
            if p.addr == a {
                return p;
            }
            p.end(false, false);
        }
        panic!("{a} was not picked in 1000 picks");
    }

    /// `a` が選ばれない（200 回と、一貫性ハッシュの 200 個の鍵）
    fn assert_never_picked(s: &ClusterSlot, a: SocketAddr, what: &str) {
        for _ in 0..200 {
            assert_ne!(pick(s, None, None, &[]).unwrap().addr, a, "{what}");
        }
        for h in 0..200u64 {
            let p = pick(s, None, Some(h), &[]).unwrap();
            assert_ne!(p.addr, a, "{what}: hash {h}");
        }
    }

    const GOOD: &str = "10.0.0.1:80";
    const BAD: &str = "10.0.0.2:80";

    /// 失敗する方が先・後の 2 つの並びと、重み 1・10000（Linkerd）
    fn orders() -> Vec<[(&'static str, u32); 2]> {
        let mut v = Vec::new();
        for w in [1, 10000] {
            v.push([(GOOD, w), (BAD, w)]);
            v.push([(BAD, w), (GOOD, w)]);
        }
        v
    }

    /// B-728（Linkerd）: 最大の回数の失敗で外れ、罰の間は選ばれない。罰が明けたら探りの 1 要求だけが届き、探りの失敗は
    /// 罰を倍にして最大で止める（30→60→120→120 秒）。探りの成功で戻り（探りでない要求が届く）、次の罰は最小から
    #[test]
    fn b728_linkerd_penalty_probe_and_backoff() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for order in orders() {
            for lb in POLICIES {
                let what = format!("{lb:?} {order:?}");
                let clock = TestClock::at(T0);
                let s = outlier_slot(&order, lb, linkerd_outlier(3, 30, 120));
                let st = state_of(&s, bad);
                for _ in 0..3 {
                    pick_until(&s, bad).end(true, false);
                }
                assert_eq!(remaining(&st), 30_000, "{what}");
                for want in [60_000, 120_000, 120_000] {
                    clock.set(word(&st) - 1);
                    assert_never_picked(&s, bad, &format!("{what}: during the penalty"));
                    clock.advance(1);
                    let probe = pick_until(&s, bad);
                    assert_ne!(probe.probe.get(), 0, "{what}: not a probe");
                    assert_never_picked(&s, bad, &format!("{what}: while probing"));
                    probe.end(true, false);
                    assert_eq!(remaining(&st), want, "{what}: after a failed probe");
                }
                clock.set(word(&st));
                pick_until(&s, bad).end(false, false);
                assert_eq!(word(&st), 0, "{what}: readmitted");
                let p = pick_until(&s, bad);
                assert_eq!(p.probe.get(), 0, "{what}: an ordinary request");
                p.end(false, false);
                for _ in 0..3 {
                    pick_until(&s, bad).end(true, false);
                }
                assert_eq!(remaining(&st), 30_000, "{what}: the next penalty");
                assert_eq!(st.active.load(Ordering::Relaxed), 0, "{what}");
            }
        }
    }

    /// B-728（Linkerd）: 罰が明けた後に同時に来た要求（8 つのスレッドの 400 の要求を、全部持ったまま）のうち、失敗する方へ
    /// 届くのはちょうど 1 つ（探り）。結果の無いまま捨てた探りは返り、次の要求がまた探りを取る
    #[test]
    fn b728_linkerd_one_probe_among_simultaneous_requests() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for order in orders() {
            for lb in POLICIES {
                let what = format!("{lb:?} {order:?}");
                let clock = TestClock::at(T0);
                let s = Arc::new(outlier_slot(&order, lb, linkerd_outlier(1, 30, 120)));
                let st = state_of(&s, bad);
                pick_until(&s, bad).end(true, false);
                clock.set(word(&st));
                let now = clock_ms();
                // 選んだものは、全部のスレッドを待ってから捨てる（探りを返さない）。待ち合わせは始まりの 1 回だけにして、
                // 途中で落ちたスレッドをほかが待ち続けないようにする（落ちれば `join` の失敗になる）
                let start = Arc::new(std::sync::Barrier::new(8));
                let threads: Vec<_> = (0..8)
                    .map(|_| {
                        let (s, start) = (s.clone(), start.clone());
                        std::thread::spawn(move || {
                            start.wait();
                            let _clock = TestClock::at(now);
                            (0..50)
                                .map(|_| pick(&s, None, None, &[]).unwrap())
                                .collect::<Vec<Picked>>()
                        })
                    })
                    .collect();
                let held: Vec<Vec<Picked>> =
                    threads.into_iter().map(|t| t.join().unwrap()).collect();
                let all = || held.iter().flatten();
                let to_bad = all().filter(|p| p.addr == bad).count();
                let probes = all().filter(|p| p.probe.get() != 0).count();
                assert_eq!((to_bad, probes), (1, 1), "{what}");
                drop(held);
                assert_eq!(word(&st), now, "{what}: the dropped probe is given back");
                let p = pick_until(&s, bad);
                assert_ne!(p.probe.get(), 0, "{what}: the next request probes");
                p.end(false, false);
                assert_eq!(word(&st), 0, "{what}");
            }
        }
    }

    /// B-728（Linkerd）: 上流の答えの無い終わり（`abandon`）と、捨てた探りは、探りを返すだけで罰の回数を変えない。返した
    /// 探りの後の状態は、返した側が書き換えない
    #[test]
    fn b728_linkerd_probe_without_a_result_is_given_back() {
        let bad: SocketAddr = BAD.parse().unwrap();
        let clock = TestClock::at(T0);
        let s = outlier_slot(
            &[(GOOD, 1), (BAD, 1)],
            LbPolicy::LeastRequest,
            linkerd_outlier(1, 30, 120),
        );
        let st = state_of(&s, bad);
        pick_until(&s, bad).end(true, false);
        clock.set(word(&st));
        let p = pick_until(&s, bad);
        assert_ne!(p.probe.get(), 0);
        p.abandon();
        assert_eq!((word(&st), count(&st)), (clock_ms(), 1), "abandon");
        assert_eq!(st.active.load(Ordering::Relaxed), 0, "abandon");
        // 期限を過ぎて引き継がれた探りを捨てても、後の探りはそのまま
        let old = pick_until(&s, bad);
        clock.set(probe_deadline(old.probe.get()));
        let new = pick_until(&s, bad);
        assert_ne!(new.probe.get(), 0, "taken over");
        drop(old);
        let running = probe_deadline(new.probe.get());
        assert_eq!(word(&st), running, "the later probe still runs");
        assert_never_picked(&s, bad, "while the later probe runs");
        drop(new);
        // 返した値は、今（奇数なら 1 つ前の偶数）: 次の要求がすぐ探りを取れる
        assert_eq!((word(&st), count(&st)), (clock_ms() & !1, 1), "drop");
        // 探りでない要求の `abandon` は、失敗の数えに触らない
        let s = outlier_slot(
            &[(GOOD, 1), (BAD, 1)],
            LbPolicy::LeastRequest,
            linkerd_outlier(3, 30, 120),
        );
        let st = state_of(&s, bad);
        pick_until(&s, bad).end(true, false);
        pick_until(&s, bad).abandon();
        assert_eq!(st.consecutive_5xx.load(Ordering::Relaxed), 1);
    }

    /// B-728（Linkerd）: 期限を過ぎた探りは次の要求が引き継ぎ、結果は先に出た方で決める（期限より長くかかる要求だけの
    /// エンドポイントも、成功で戻り、失敗で罰が延びる）。後の結果は罰を 2 回進めず、戻した後なら普通の要求として数える
    #[test]
    fn b728_linkerd_first_result_of_overlapping_probes_decides() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for old_first in [true, false] {
            for fail in [true, false] {
                let what = format!("old first {old_first}, fail {fail}");
                let clock = TestClock::at(T0);
                let s = outlier_slot(
                    &[(GOOD, 1), (BAD, 1)],
                    LbPolicy::LeastRequest,
                    linkerd_outlier(2, 30, 120),
                );
                let st = state_of(&s, bad);
                for _ in 0..2 {
                    pick_until(&s, bad).end(true, false);
                }
                clock.set(word(&st));
                let old = pick_until(&s, bad);
                clock.set(probe_deadline(old.probe.get()) - 1);
                assert_never_picked(&s, bad, &format!("{what}: before the deadline"));
                clock.advance(1);
                let new = pick_until(&s, bad);
                assert_ne!(new.probe.get(), 0, "{what}: taken over");
                assert_never_picked(&s, bad, &format!("{what}: one takeover"));
                // 期限は奇数なので、罰が丸められないよう時計を偶数にする
                clock.advance(1);
                let (a, b) = if old_first { (old, new) } else { (new, old) };
                a.end(fail, false);
                if fail {
                    assert_eq!((remaining(&st), count(&st)), (60_000, 2), "{what}");
                } else {
                    assert_eq!(word(&st), 0, "{what}");
                }
                let after = (word(&st), count(&st));
                b.end(true, false);
                assert_eq!((word(&st), count(&st)), after, "{what}: the second result");
                let failures = st.consecutive_5xx.load(Ordering::Relaxed);
                assert_eq!(failures, !fail as usize, "{what}: failures counted");
            }
        }
    }

    /// B-728: 外す時間の過ぎた値を読んでから書くまでの間に、ほかの要求が先に書いたら、その値を上書きしない。Linkerd は、
    /// ほかの要求が取った探りをもう 1 つ出さず（使えるものを選び直す）、探りの失敗で始まった次の罰を消さない。Envoy は、
    /// 戻してからまた外したものを戻さない
    #[test]
    fn b728_settle_does_not_overwrite_another_request() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for linkerd in [true, false] {
            for fail in [true, false] {
                for lb in POLICIES {
                    let what = format!("linkerd {linkerd}, fail {fail}, {lb:?}");
                    let clock = TestClock::at(T0);
                    let out = if linkerd {
                        linkerd_outlier(1, 30, 120)
                    } else {
                        envoy_outlier(1, 30, 300)
                    };
                    let s = Arc::new(outlier_slot(&[(GOOD, 1), (BAD, 1)], lb, out));
                    let st = state_of(&s, bad);
                    pick_until(&s, bad).end(true, false);
                    clock.set(word(&st));
                    let first: Rc<RefCell<Option<Picked>>> = Rc::default();
                    let other = {
                        let (s, first) = (s.clone(), first.clone());
                        Box::new(move || {
                            let p = pick_until(&s, bad);
                            if fail {
                                p.end(true, false);
                            }
                            *first.borrow_mut() = Some(p);
                        })
                    };
                    OTHER_REQUEST.with(|o| *o.borrow_mut() = Some(other));
                    // `bad` を選んで割り込まれるまで選ぶ
                    let mut picked = pick(&s, None, None, &[]).unwrap();
                    for _ in 0..1000 {
                        if first.borrow().is_some() {
                            break;
                        }
                        picked = pick(&s, None, None, &[]).unwrap();
                    }
                    let first = first.borrow_mut().take().expect("not interrupted");
                    assert_eq!(picked.probe.get(), 0, "{what}: a second probe");
                    if fail {
                        let want = (60_000, 2);
                        assert_eq!((remaining(&st), count(&st)), want, "{what}: ejected again");
                        assert_ne!(picked.addr, bad, "{what}");
                    } else if linkerd {
                        assert_eq!(word(&st), probe_deadline(first.probe.get()), "{what}");
                        assert_ne!(picked.addr, bad, "{what}: only the probe goes there");
                    } else {
                        assert_eq!(word(&st), 0, "{what}: readmitted once");
                    }
                }
            }
        }
    }

    /// B-728（Linkerd）: 期限を過ぎた探りの結果は、その後の罰（引き継いだ探りの失敗・戻した後にまた外した罰）の探りが出て
    /// いる間に届いたら捨てる。後の探りの段を終わらせず、罰も進めない。後の探りは自分の結果で決まる
    #[test]
    fn b728_linkerd_late_probe_result_does_not_decide_a_later_round() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for readmitted in [true, false] {
            for late_fail in [true, false] {
                let what = format!("readmitted {readmitted}, late fail {late_fail}");
                let clock = TestClock::at(T0);
                let s = outlier_slot(
                    &[(GOOD, 1), (BAD, 1)],
                    LbPolicy::LeastRequest,
                    linkerd_outlier(1, 30, 120),
                );
                let st = state_of(&s, bad);
                pick_until(&s, bad).end(true, false);
                clock.set(word(&st));
                let late = pick_until(&s, bad);
                clock.set(probe_deadline(late.probe.get()) + 1);
                pick_until(&s, bad).end(!readmitted, false);
                if readmitted {
                    pick_until(&s, bad).end(true, false);
                }
                let n = if readmitted { 1 } else { 2 };
                assert_eq!(count(&st), n, "{what}");
                clock.set(word(&st));
                let running = pick_until(&s, bad);
                assert_ne!(running.probe.get(), 0, "{what}: the next round probes");
                let before = word(&st);
                late.end(late_fail, false);
                assert_eq!(
                    (word(&st), count(&st)),
                    (before, n),
                    "{what}: the late result"
                );
                clock.advance(2);
                running.end(true, false);
                let want = if readmitted { 60_000 } else { 120_000 };
                assert_eq!(remaining(&st), want, "{what}: its own result decides");
            }
        }
    }

    /// B-728（Linkerd）: エンドポイントが 1 つで外れている間は、今までどおりそこへ送り（パニック）、その結果は罰を変えない。
    /// 罰が明けた後の最初の要求が探りで、その成功で戻る
    #[test]
    fn b728_linkerd_single_endpoint_recovers_through_a_probe() {
        let clock = TestClock::at(T0);
        let bad: SocketAddr = BAD.parse().unwrap();
        let s = outlier_slot(
            &[(BAD, 1)],
            LbPolicy::LeastRequest,
            linkerd_outlier(1, 30, 120),
        );
        let st = state_of(&s, bad);
        pick_until(&s, bad).end(true, false);
        for fail in [true, false] {
            let p = pick_until(&s, bad);
            assert_eq!(p.probe.get(), 0);
            p.end(fail, false);
            assert_eq!((remaining(&st), count(&st)), (30_000, 1), "fail {fail}");
        }
        clock.set(word(&st));
        let probe = pick_until(&s, bad);
        assert_ne!(probe.probe.get(), 0);
        let other = pick_until(&s, bad);
        assert_eq!(other.probe.get(), 0, "only one probe");
        other.end(false, false);
        assert_ne!(
            word(&st),
            0,
            "a request that is not the probe does not readmit"
        );
        probe.end(false, false);
        assert_eq!(word(&st), 0);
    }

    /// B-728（Linkerd）: 罰とゆらぎ（linkerd2-proxy の `ExponentialBackoff`: min × 2^n を max で止め、その jitter_ratio 倍
    /// までを足し、足して max を超えない）
    #[test]
    fn b728_linkerd_penalty_and_jitter() {
        let mut o = linkerd_outlier(1, 1, 10);
        let want = [1_000, 2_000, 4_000, 8_000, 10_000, 10_000];
        for (n, w) in want.iter().enumerate() {
            assert_eq!(penalty_ms(&o, n as u32), *w, "n={n}");
        }
        for n in [63, 64, u32::MAX] {
            assert_eq!(penalty_ms(&o, n), 10_000, "n={n}");
        }
        o.readmit = Readmit::Linkerd {
            max_backoff: Duration::from_secs(10),
            jitter_ratio: 0.5,
        };
        let (mut lo, mut hi) = (u64::MAX, 0);
        for _ in 0..2_000 {
            let t = penalty_ms(&o, 1);
            (lo, hi) = (lo.min(t), hi.max(t));
            assert!((2_000..=3_000).contains(&t), "{t}");
            let t = penalty_ms(&o, 3);
            assert!((8_000..=10_000).contains(&t), "capped at max: {t}");
            assert_eq!(penalty_ms(&o, 4), 10_000, "no jitter past max");
        }
        assert!(lo < 2_200 && hi > 2_800, "jitter range {lo}..{hi}");
    }

    /// B-728（Envoy）: 外す時間は base × 続けて外した回数（`max_ejection_time` で止め、回数は `n × base < max + base` の間だけ
    /// 増える）。時間が過ぎたら探り無しで戻る（次に選ばれたとき）
    #[test]
    fn b728_envoy_ejection_time_grows_and_is_capped() {
        let bad: SocketAddr = BAD.parse().unwrap();
        for order in orders() {
            for lb in POLICIES {
                let what = format!("{lb:?} {order:?}");
                let clock = TestClock::at(T0);
                let s = outlier_slot(&order, lb, envoy_outlier(2, 30, 100));
                let st = state_of(&s, bad);
                for (want, n) in [
                    (30_000, 1),
                    (60_000, 2),
                    (90_000, 3),
                    (100_000, 4),
                    (100_000, 5),
                    (100_000, 5),
                ] {
                    let ended = word(&st);
                    // 2 つの要求を同時に持てる（探りの 1 つに絞らない）
                    let (a, b) = (pick_until(&s, bad), pick_until(&s, bad));
                    assert_eq!((a.probe.get(), b.probe.get()), (0, 0), "{what}: no probe");
                    assert_eq!(word(&st), 0, "{what}: readmitted when picked");
                    assert_eq!(st.readmitted_ms.load(Ordering::Relaxed), ended, "{what}");
                    a.end(true, false);
                    b.end(true, false);
                    assert_eq!((remaining(&st), count(&st)), (want, n), "{what}");
                    clock.set(word(&st) - 1);
                    assert_never_picked(&s, bad, &format!("{what}: ejection {n}"));
                    clock.advance(1);
                }
            }
        }
        let o = envoy_outlier(1, 30, 100);
        let times: Vec<u64> = (0..6).map(|n| penalty_ms(&o, n)).collect();
        assert_eq!(times, [30_000, 60_000, 90_000, 100_000, 100_000, 100_000]);
        // ゆらぎは 0〜max_ejection_time_jitter
        let mut j = envoy_outlier(1, 30, 100);
        j.readmit = Readmit::Envoy {
            max_ejection: Duration::from_secs(100),
            jitter: Duration::from_millis(500),
        };
        let all: Vec<u64> = (0..2_000).map(|_| penalty_ms(&j, 0)).collect();
        assert!(all.iter().all(|t| (30_000..=30_500).contains(t)));
        assert!(all.iter().any(|&t| t < 30_050) && all.iter().any(|&t| t > 30_450));
    }

    /// B-728（Envoy）: 続けて外した回数は、戻してから（外す時間が過ぎてから）`interval` ごとに 1 減る
    #[test]
    fn b728_envoy_ejection_count_decays_per_interval() {
        let bad: SocketAddr = BAD.parse().unwrap();
        let clock = TestClock::at(T0);
        let o = envoy_outlier(1, 30, 300);
        let s = outlier_slot(&[(GOOD, 1), (BAD, 1)], LbPolicy::LeastRequest, o.clone());
        let st = state_of(&s, bad);
        // 戻してからの時間（interval は 10 秒）と、減らした後の回数
        for (quiet, left) in [
            (0, 5),
            (9_999, 5),
            (10_000, 4),
            (25_000, 3),
            (40_000, 1),
            (50_000, 0),
            (1_000_000, 0),
        ] {
            st.ejections.store(5, Ordering::Relaxed);
            st.ejected_until_ms.store(T0, Ordering::Relaxed);
            st.readmitted_ms.store(0, Ordering::Relaxed);
            clock.set(T0);
            let p = pick_until(&s, bad);
            clock.advance(quiet);
            p.end(true, false);
            let what = format!("{quiet} ms after readmission");
            assert_eq!(count(&st), left + 1, "{what}");
            // 外れの 1 語は偶数へ切り上げる
            let want = 30_000 * (left as u64 + 1);
            assert!(remaining(&st) - want <= 1, "{what}: {}", remaining(&st));
        }
        // 時間が過ぎて、まだ選ばれていない（戻していない）なら、過ぎた時刻から数える
        let eps = s.endpoints.load();
        let e = eps.endpoints.iter().find(|e| e.addr == bad).unwrap();
        st.ejections.store(3, Ordering::Relaxed);
        st.readmitted_ms.store(0, Ordering::Relaxed);
        st.ejected_until_ms.store(T0, Ordering::Relaxed);
        clock.set(T0 + 20_000);
        failed(&eps, e, &o, false);
        assert_eq!((remaining(&st), count(&st)), (60_000, 2));
        // 外れている間の失敗と、同時に回数に達した要求は、外し直さない
        failed(&eps, e, &o, false);
        try_eject(&eps, e, &o, 0);
        assert_eq!((remaining(&st), count(&st)), (60_000, 2));
        assert_eq!(st.consecutive_5xx.load(Ordering::Relaxed), 0);
    }

    /// B-733: 外れの上限は Envoy の `ejectHost` と同じ: 外れているものに 1 足した割合が `max_ejection_percent` 以下のときだけ
    /// 外す（Istio の既定の 10 % は、10 未満のエンドポイントでは外さない。0 % は外さない）。`always_eject_one` なら、外れて
    /// いるものが無いときだけ 1 つは外す
    #[test]
    fn b733_ejection_cap_follows_envoy() {
        let _clock = TestClock::at(T0);
        let ejected = |pct: u32, always: bool, n: usize| {
            let mut o = envoy_outlier(2, 30, 300);
            o.max_ejection_percent = pct;
            o.always_eject_one = always;
            let addrs: Vec<String> = (1..=n).map(|i| format!("10.0.0.{i}:80")).collect();
            let eps: Vec<(&str, u32)> = addrs.iter().map(|a| (a.as_str(), 1)).collect();
            let s = outlier_slot(&eps, LbPolicy::RoundRobin, o.clone());
            let set = s.endpoints.load();
            for e in &set.endpoints {
                failed(&set, e, &o, false);
                failed(&set, e, &o, false);
                // 外さなかったときも、回数に達した数えは 0 にする
                assert_eq!(e.state.consecutive_5xx.load(Ordering::Relaxed), 0);
            }
            set.endpoints.iter().filter(|e| e.is_ejected(T0)).count()
        };
        // (上限, always_eject_one_host, エンドポイントの数, 外れる数)
        for (pct, always, n, want) in [
            (10, false, 1, 0),
            (10, false, 2, 0),
            (10, false, 9, 0),
            (10, false, 10, 1),
            (10, false, 19, 1),
            (10, false, 20, 2),
            (10, true, 3, 1),
            (10, true, 20, 2),
            (0, false, 3, 0),
            (0, false, 100, 0),
            (0, true, 3, 1),
            (50, false, 2, 1),
            (50, false, 3, 1),
            (66, false, 3, 1),
            (67, false, 3, 2),
            (100, false, 1, 1),
            (100, false, 3, 3),
        ] {
            let got = ejected(pct, always, n);
            assert_eq!(got, want, "{pct} % of {n}, always_eject_one {always}");
        }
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

    /// B-1163: 上流の HTTP/2 の接続は、張ったランタイム（`block_on`）と一緒に終わる。同じスレッドの次の `block_on` で同じ宛先へ送る
    /// 要求は、プールに残った接続（アクターのタスクはもう居ない）でなく、新しい接続で送る。以前は残った接続へ割り当てて応答を
    /// 待ち続けた。試験は往復ごとに `block_on` を呼ぶので、上流の代わりのポートの番号が前の往復と重なったときに止まった
    #[test]
    fn b1163_pooled_h2_connection_does_not_outlive_its_runtime() {
        use crate::mesh::testing;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        for down_h2 in [false, true] {
            // 接続を順に 2 本受ける
            let upstream = testing::h2_upstream(2);
            for round in 0..2 {
                let m = testing::mesh(testing::Opts {
                    upstream: Some(upstream),
                    proto: UpstreamProto::Http2,
                    ..testing::Opts::default()
                });
                let status = crate::runtime::block_on(async move {
                    if down_h2 {
                        testing::h2_request(&m.ctx, b"GET", false).await.status
                    } else {
                        let req: &[u8] = b"GET / HTTP/1.1\r\nhost: svc\r\n\r\n";
                        testing::h1_exchange(&m.ctx, &[req]).await[0].status
                    }
                });
                assert_eq!(status, 200, "down_h2={down_h2} round {round}");
            }
        }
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
