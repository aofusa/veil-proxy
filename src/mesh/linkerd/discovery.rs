//! Linkerd の宛先・ポリシーの購読とメッシュモデルへの変換（F-223）。
//!
//! - outbound: 元の宛先（IP:ポート）ごとに `OutboundPolicies.Watch` を購読し、プロトコル（検出・HTTP・opaque・TLS）・
//!   HTTPRoute のルール（一致・フィルタ・バックエンドの重み・タイムアウト・リトライ）・failure accrual を
//!   HTTP の接続管理（[`HttpCm`]）と L4（[`TcpProxyCfg`]。TLS のルートは SNI で選ぶ [`TlsRoutes`]）にする。バックエンドは `Destination.Get`
//!   （サービスの authority）を購読してエンドポイント（アドレス・重み・相手の ID・HTTP/2 のヒント・
//!   opaque transport のポート）を [`ClusterSlot`] に入れる。
//! - inbound: ポートごとに `InboundServerPolicies.WatchPort` を購読し、プロトコルと認可（Server・
//!   AuthorizationPolicy・ルート単位の認可）を RBAC にする。
//! - 購読は制御のスレッド（[`super::control`]）で動き、結果を `ArcSwap` に入れる。ワーカーは最初の接続で
//!   依頼して、届くまで少し待つ（届かなければ、outbound は閉じ、inbound は既定のポリシー）。

use super::control::{self, CallError, CtlTarget, Request};
use super::env::{Config, DefaultPolicy};
use super::proto as p;
use crate::mesh::host_routes::{HostGroup, HostPattern, HostRoutes};
use crate::mesh::httpcore::{
    collect_notes, config_added_header, config_host, config_path, config_value, is_framing_header,
    is_proxy_set_header, note_closed, note_closed_leaf, note_ignored, notes_mark, prefix_notes,
};
use crate::mesh::model::*;
use crate::mesh::wire::{self, Seg, Unreads, WireKnown};
use arc_swap::{ArcSwap, ArcSwapOption};
use bytes::Bytes;
use once_cell::sync::Lazy;
use std::cell::Cell;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const OUTBOUND_WATCH: &str = "/io.linkerd.proxy.outbound.OutboundPolicies/Watch";
pub(super) const INBOUND_WATCH: &str = "/io.linkerd.proxy.inbound.InboundServerPolicies/WatchPort";
pub(super) const DST_GET: &str = "/io.linkerd.proxy.destination.Destination/Get";

/// 制御プレーンの購読が黙っていてよい時間（本家の `CONTROL_STREAM_IDLE_TIMEOUT` より長め）
const WATCH_IDLE: Duration = Duration::from_secs(15 * 60);

// ---------------------------------------------------------------------------
// 状態（ワーカーが読む）
// ---------------------------------------------------------------------------

/// outbound の宛先の設定。
pub enum OutCfg {
    /// HTTP（検出の宛先は、先読みで HTTP でなければ `opaque` へ。HTTP と宣言した宛先は `opaque` が無い = HTTP だけの宛先）。
    /// `detect_timeout` はプロトコルの検出の期限
    Http {
        hcm: Arc<HttpCm>,
        detect_timeout: Duration,
        opaque: Option<Arc<TcpProxyCfg>>,
    },
    Opaque(Arc<TcpProxyCfg>),
    /// ClientHello の SNI でルートを選ぶ
    Tls(TlsRoutes),
}

/// TLS のルート（SNI の条件と行き先）。`HostPattern::rank` の順に並べてあり、最初に当たった物を使う。
pub struct TlsRoutes(Vec<(HostPattern, Arc<TcpProxyCfg>)>);

impl TlsRoutes {
    /// 接続の行き先。`sni` は小文字。空の名前・どのルートにも当たらない名前は `None` = 閉じる
    pub fn find(&self, sni: &str) -> Option<&Arc<TcpProxyCfg>> {
        let sni = sni.strip_suffix('.').unwrap_or(sni);
        if sni.is_empty() {
            return None;
        }
        self.0
            .iter()
            .find(|(p, _)| p.matches(sni))
            .map(|(_, tp)| tp)
    }
}

impl HostPattern {
    /// 制御プレーンの一致の条件（[`p::HostMatch`]）。種類の読めない物・名前の空の物・読まない欄の在る物は `Err`
    fn read(raw: &[u8]) -> Result<Self, String> {
        let (m, found) =
            wire::decode_lossy::<p::HostMatch>(raw).map_err(|e| format!("cannot be read: {e}"))?;
        match (Self::of(&m), found.refusal()) {
            (_, Some(e)) => Err(format!("cannot be read: {e}")),
            (None, None) => Err("cannot be read".into()),
            (Some(p), None) => Ok(p),
        }
    }

    fn of(m: &p::HostMatch) -> Option<Self> {
        let name = |s: &str| {
            let s = s.strip_suffix('.').unwrap_or(s).to_ascii_lowercase();
            (!s.is_empty()).then_some(s)
        };
        Some(match m.r#match.as_ref()? {
            p::host_match::Match::Exact(h) => HostPattern::Exact(name(h)?),
            p::host_match::Match::Suffix(s) => {
                let labels: Vec<&str> = s.reverse_labels.iter().rev().map(|l| l.as_str()).collect();
                HostPattern::Suffix(format!(".{}", name(&labels.join("."))?))
            }
        })
    }

    /// 優先の順（小さい方が先）: 完全一致 → 長い接尾辞 → 条件なし。同じ順位は、ルートの並びのまま
    fn rank(&self) -> (u8, std::cmp::Reverse<usize>) {
        match self {
            HostPattern::Exact(_) => (0, std::cmp::Reverse(0)),
            HostPattern::Suffix(s) => (1, std::cmp::Reverse(s.len())),
            HostPattern::Any => (2, std::cmp::Reverse(0)),
        }
    }

    /// `name` は小文字・末尾の `.` 無し
    fn matches(&self, name: &str) -> bool {
        match self {
            HostPattern::Any => true,
            HostPattern::Exact(p) => p == name,
            HostPattern::Suffix(p) => name.len() > p.len() && name.ends_with(p.as_str()),
        }
    }
}

pub struct OutTarget {
    pub cfg: ArcSwapOption<OutCfg>,
    /// 最初のポリシーを待つ期限（購読を頼んだ時から [`POLICY_WAIT`]。過ぎた後の接続は待たない。B-1335）
    until: Instant,
}

impl OutTarget {
    fn new() -> Self {
        OutTarget {
            cfg: ArcSwapOption::empty(),
            until: Instant::now() + POLICY_WAIT,
        }
    }
}

/// inbound のポートの設定。
pub struct InCfg {
    pub proto: InProto,
    /// HTTP（ルートと認可）
    pub hcm: Arc<HttpCm>,
    /// L4 の認可（Server の authorizations）
    pub tcp_rbac: Arc<RbacCfg>,
    /// 接続を受けてよい宛先のアドレス（`None` = どれでも）
    server_ips: Option<Vec<IpAddr>>,
    /// TLS を解いた後のプロトコルの検出の期限（HTTP と宣言したポートは 10 秒）
    pub detect_timeout: Duration,
}

impl InCfg {
    /// `ip` 宛ての接続を受けてよいか（接続ごとに 1 回だけ呼ぶ）
    // B-1331
    pub fn accepts(&self, ip: IpAddr) -> bool {
        self.server_ips
            .as_ref()
            .is_none_or(|l| l.contains(&ip.to_canonical()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProto {
    Detect,
    Opaque,
    Http1,
    Http2,
    Tls,
}

pub struct InPort {
    pub cfg: ArcSwapOption<InCfg>,
}

static OUT: Lazy<ArcSwap<HashMap<SocketAddr, Arc<OutTarget>>>> =
    Lazy::new(|| ArcSwap::from_pointee(HashMap::new()));
static IN: Lazy<ArcSwap<HashMap<u16, Arc<InPort>>>> =
    Lazy::new(|| ArcSwap::from_pointee(HashMap::new()));
/// バックエンドの表の鍵: クラスタの名前（ログに出る）と、`forward` の相手の区別（[`peer_key`]。ほかは空）
type BackendKey = (String, Vec<u8>);
/// バックエンド（`Destination.Get` の path・forward の宛先と相手）→ クラスタ（制御のスレッドだけが触る）
static BACKENDS: Lazy<Mutex<HashMap<BackendKey, Arc<ClusterSlot>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
/// 相手の ID → TLS の設定
static TLS: Lazy<Mutex<HashMap<String, Arc<UpstreamTls>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
/// 最初の更新が届いたバックエンド（届くまで要求を待たせる。本家の queue と同じ考え方）
static RESOLVED: Lazy<Mutex<std::collections::HashSet<String>>> =
    Lazy::new(|| Mutex::new(std::collections::HashSet::new()));

fn resolved(name: &str) -> bool {
    // F-283: poison したロックを「解決済み」に丸めない（他と同じく中身を使う）
    RESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(name)
}

fn mark_resolved(name: &str) {
    RESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name.to_string());
}

/// 設定が参照するバックエンドのクラスタ。
fn backends_of(oc: &OutCfg) -> Vec<Arc<ClusterSlot>> {
    let mut v = Vec::new();
    let mut tcp = |t: &TcpProxyCfg| v.extend(t.clusters.iter().map(|(s, _)| s.clone()));
    let hcm = match oc {
        OutCfg::Http { hcm, opaque, .. } => {
            if let Some(t) = opaque {
                tcp(t);
            }
            Some(hcm)
        }
        OutCfg::Opaque(t) => {
            tcp(t);
            None
        }
        OutCfg::Tls(routes) => {
            routes.0.iter().for_each(|(_, t)| tcp(t));
            None
        }
    };
    if let Some(RouteRef::Inline(t)) = hcm.map(|h| &h.routes) {
        for vh in &t.vhosts {
            for r in &vh.routes {
                if let RouteAction::Forward(fa) = &r.action {
                    match &fa.target {
                        ClusterTarget::Single(c) => v.push(c.clone()),
                        ClusterTarget::Weighted { clusters, .. } => {
                            v.extend(clusters.iter().map(|w| w.cluster.clone()))
                        }
                        ClusterTarget::WithFailures { targets, .. } => {
                            v.extend(targets.iter().filter_map(|t| t.cluster.clone()))
                        }
                        ClusterTarget::Header(_) => {}
                    }
                }
            }
        }
    }
    v
}

// ---------------------------------------------------------------------------
// 最初のポリシー・端点を待つ接続（B-1335）。認可の前の接続が fd と起床を積み上げないようにする
// ---------------------------------------------------------------------------

/// 待つ期限。接続 1 本はこれより長く待たない
const POLICY_WAIT: Duration = Duration::from_secs(3);
/// 待つ間の見回りの間（倍々に伸ばし、上限まで）
const POLL_FIRST: Duration = Duration::from_millis(2);
const POLL_MAX: Duration = Duration::from_millis(64);
/// ワーカー 1 本で同時に待てる接続の数（受ける側・送る側のそれぞれ。超えた接続は閉じる）
const MAX_WAITING: usize = 1024;
/// ワーカー 1 本で同時に待てる管理ポートの要求の数（超えた要求は断る）。管理ポートの HTTP/2 は要求ごとに枠を取るので小さい
const MAX_WAITING_ADMIN: usize = 64;

/// 待ちの枠の種類。分けないと、認可の前の外の相手が受ける側を埋めて、アプリの外向きの最初の接続を閉じさせられる
#[derive(Clone, Copy)]
pub(super) enum Waiter {
    Inbound,
    Outbound,
    Admin,
}

impl Waiter {
    const fn cap(self) -> usize {
        match self {
            Waiter::Inbound | Waiter::Outbound => MAX_WAITING,
            Waiter::Admin => MAX_WAITING_ADMIN,
        }
    }
}

thread_local! {
    /// このワーカーで、最初のポリシー・端点を待っている数（[`Waiter`] の順）
    static WAITING: [Cell<usize>; 3] = const { [Cell::new(0), Cell::new(0), Cell::new(0)] };
}

/// 待っている接続・要求 1 つの分。drop（タスクが途中で捨てられた時も）で、取った種類へ返す
pub(super) struct Waiting(Waiter);

impl Waiting {
    pub(super) fn enter(kind: Waiter) -> Option<Self> {
        WAITING.with(|w| {
            let n = &w[kind as usize];
            (n.get() < kind.cap()).then(|| {
                n.set(n.get() + 1);
                Waiting(kind)
            })
        })
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.with(|w| {
            let n = &w[self.0 as usize];
            n.set(n.get() - 1);
        });
    }
}

/// 同時に待つ数が上限を超えた。接続は閉じる・要求は断る（既定のポリシーで通さない）
#[derive(Debug)]
pub struct TooManyWaiting;

/// `ready` が値を返すか `until` を過ぎるまで見回る
async fn poll_until<T>(until: Instant, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    let mut step = POLL_FIRST;
    loop {
        if let Some(v) = ready() {
            return Some(v);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        crate::runtime::time::sleep(step.min(left)).await;
        step = (step * 2).min(POLL_MAX);
    }
}

/// outbound の宛先の設定（初めての宛先なら購読を依頼して届くまで待つ。`None` は、制御プレーンの答えがまだ無いか、
/// 待つ接続が上限を超えた。どちらも接続は閉じる）。
pub async fn outbound(dst: SocketAddr) -> Option<Arc<OutCfg>> {
    let t = match OUT.load().get(&dst) {
        Some(t) => t.clone(),
        None => {
            let t = Arc::new(OutTarget::new());
            let mut created = None;
            OUT.rcu(|m| {
                let mut m = (**m).clone();
                created = Some(m.entry(dst).or_insert_with(|| t.clone()).clone());
                m
            });
            control::request(Request::Outbound(dst));
            created.unwrap_or(t)
        }
    };
    // ポリシーと端点が在る接続は、数にも時計にも触らない
    let mut held = None;
    let mut limit = None;
    let oc = match t.cfg.load_full() {
        Some(c) => c,
        None => {
            held = Some(Waiting::enter(Waiter::Outbound)?);
            limit = Some(Instant::now() + POLICY_WAIT);
            // 期限はスロットを作った時から（過ぎていれば、眠らずに返る）
            poll_until(t.until, || t.cfg.load_full()).await?
        }
    };
    // バックエンドのエンドポイントが届くまで待つ（最初の要求を `no healthy upstream` にしない）
    let slots = backends_of(&oc);
    let pending = |s: &Arc<ClusterSlot>| !resolved(&s.name) && s.requested.elapsed() < POLICY_WAIT;
    if slots.iter().any(pending) {
        if held.is_none() {
            held = Some(Waiting::enter(Waiter::Outbound)?);
        }
        // ポリシーの待ちと合わせても、接続 1 本の上限を超えない
        let limit = limit.unwrap_or_else(|| Instant::now() + POLICY_WAIT);
        poll_until(limit, || (!slots.iter().any(pending)).then_some(())).await;
    }
    drop(held);
    Some(oc)
}

/// 受ける側の接続が引く inbound のポートの設定（`Ok(None)` は、期限までに答えが無い = 呼び出し側が既定のポリシーで
/// 判定する）。
pub fn inbound(
    port: u16,
) -> impl std::future::Future<Output = Result<Option<Arc<InCfg>>, TooManyWaiting>> {
    inbound_as(port, Waiter::Inbound)
}

/// 管理ポートの要求が引く [`inbound`]（待ちの枠だけが違う）
pub fn inbound_for_admin(
    port: u16,
) -> impl std::future::Future<Output = Result<Option<Arc<InCfg>>, TooManyWaiting>> {
    inbound_as(port, Waiter::Admin)
}

async fn inbound_as(port: u16, kind: Waiter) -> Result<Option<Arc<InCfg>>, TooManyWaiting> {
    let t = match IN.load().get(&port) {
        Some(t) => t.clone(),
        None => {
            let t = Arc::new(InPort {
                cfg: ArcSwapOption::empty(),
            });
            let mut created = None;
            IN.rcu(|m| {
                let mut m = (**m).clone();
                created = Some(m.entry(port).or_insert_with(|| t.clone()).clone());
                m
            });
            control::request(Request::Inbound(port));
            created.unwrap_or(t)
        }
    };
    if let Some(c) = t.cfg.load_full() {
        return Ok(Some(c));
    }
    let _held = Waiting::enter(kind).ok_or(TooManyWaiting)?;
    // B-1335: 期限は接続ごと。スロットごとにすると、後から届くポリシーの代わりに既定のポリシーで判定する接続が増える
    Ok(poll_until(Instant::now() + POLICY_WAIT, || t.cfg.load_full()).await)
}

/// 続いている HTTP の接続から見た、宛先・ポートの今のポリシー。
pub enum CurrentHcm {
    /// HTTP の設定
    Http(Arc<HttpCm>),
    /// 届いているポリシーが HTTP を扱わない（TLS・opaque に替わった・読めないので断っている）
    NotHttp,
    /// ポリシーが届いていない（購読が無い・制御プレーンに繋がらない）
    Unknown,
}

/// 接続の途中でポリシーが更新されたときの現在の HTTP の設定（要求ごとに呼ぶ。表を 1 回引くだけ）。
pub fn current_hcm(direction: Direction, dst: SocketAddr) -> CurrentHcm {
    match direction {
        Direction::Inbound => match IN
            .load()
            .get(&dst.port())
            .and_then(|t| t.cfg.load_full())
            .as_deref()
        {
            Some(c) => match c.proto {
                InProto::Detect | InProto::Http1 | InProto::Http2 => {
                    CurrentHcm::Http(c.hcm.clone())
                }
                InProto::Opaque | InProto::Tls => CurrentHcm::NotHttp,
            },
            None => CurrentHcm::Unknown,
        },
        _ => match OUT
            .load()
            .get(&dst)
            .and_then(|t| t.cfg.load_full())
            .as_deref()
        {
            Some(OutCfg::Http { hcm, .. }) => CurrentHcm::Http(hcm.clone()),
            Some(OutCfg::Opaque(_) | OutCfg::Tls(_)) => CurrentHcm::NotHttp,
            None => CurrentHcm::Unknown,
        },
    }
}

/// 管理 API 用: 購読中の宛先・ポートの数。
pub fn counts() -> (usize, usize, usize) {
    (
        OUT.load().len(),
        IN.load().len(),
        BACKENDS.lock().unwrap_or_else(|e| e.into_inner()).len(),
    )
}

// ---------------------------------------------------------------------------
// 購読（制御のスレッド）
// ---------------------------------------------------------------------------

fn policy_target(cfg: &Config) -> CtlTarget {
    CtlTarget {
        addr: cfg.policy_addr.clone(),
        name: cfg.policy_name.clone(),
        client_cert: true,
    }
}

async fn wait_identity() {
    while !super::identity::READY.load(Ordering::Relaxed) {
        crate::runtime::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 購読の種類。`veil_linkerd_closed` の系列と、制御プレーンへ届かない警告の単位
#[derive(Debug, Clone, Copy)]
enum Watched {
    Inbound,
    Outbound,
    Destination,
}

/// 使えるポリシーが無いために何かを閉じている購読の数（並びは [`Watched`]）。書くのは制御のスレッドだけで、`/metrics` が読む
#[cfg(not(test))]
static CLOSED_NOW: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
// 試験は、並んで走るほかの試験の購読を数えない
#[cfg(test)]
thread_local! {
    static CLOSED_NOW: [AtomicUsize; 3] = const { [const { AtomicUsize::new(0) }; 3] };
}

#[cfg(not(test))]
fn with_closed_now<R>(f: impl FnOnce(&[AtomicUsize; 3]) -> R) -> R {
    f(&CLOSED_NOW)
}

#[cfg(test)]
fn with_closed_now<R>(f: impl FnOnce(&[AtomicUsize; 3]) -> R) -> R {
    CLOSED_NOW.with(f)
}

/// 閉じている購読の数（inbound・outbound・destination の順）。
pub fn closed_counts() -> [usize; 3] {
    with_closed_now(|c| std::array::from_fn(|i| c[i].load(Ordering::Relaxed)))
}

/// 購読 1 本の「閉じている」の印。変わった時だけ、種類の数へ足し引きする
struct ClosedMark {
    kind: Watched,
    on: bool,
}

impl ClosedMark {
    fn new(kind: Watched) -> Self {
        ClosedMark { kind, on: false }
    }

    fn set(&mut self, on: bool) {
        if std::mem::replace(&mut self.on, on) == on {
            return;
        }
        with_closed_now(|c| {
            let n = &c[self.kind as usize];
            if on {
                n.fetch_add(1, Ordering::Relaxed);
            } else {
                n.fetch_sub(1, Ordering::Relaxed);
            }
        });
    }
}

impl Drop for ClosedMark {
    fn drop(&mut self) {
        self.set(false);
    }
}

// 購読は全部、制御のスレッドで動くので、スレッドローカルで足りる
thread_local! {
    /// 制御プレーンへ届かないと警告した種類（[`Watched`] のビット）
    static UNREACHABLE: Cell<u8> = const { Cell::new(0) };
}

// 試験: このスレッドが出した、制御プレーンへ届かない警告
#[cfg(test)]
thread_local! {
    static SAID_UNREACHABLE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 制御プレーンの答え（ポリシー・grpc-status・読めない応答）が来た
fn reached(kind: Watched) {
    UNREACHABLE.set(UNREACHABLE.get() & !(1 << kind as u8));
}

/// 制御プレーンへ届かない警告。種類ごとに、届かなくなった時に 1 回（答えが来た後でまた届かなくなれば、また 1 回）
fn tell_unreachable(kind: Watched, e: &CallError) {
    let bit = 1 << kind as u8;
    let told = UNREACHABLE.get();
    if told & bit != 0 {
        return;
    }
    UNREACHABLE.set(told | bit);
    let why = crate::config::bounded_line(&e.to_string(), 256);
    let (controller, then) = match kind {
        Watched::Inbound => (
            "policy",
            "inbound ports keep their policy, or use the default policy if none has arrived",
        ),
        Watched::Outbound => (
            "policy",
            "destinations that have a policy, or that the controller answered as not found, stay as \
             they are; connections to destinations that have not been answered yet are closed",
        ),
        Watched::Destination => ("destination", "endpoints stay as they are"),
    };
    let line = format!("[linkerd] the {controller} controller cannot be reached: {why}; {then}");
    #[cfg(test)]
    SAID_UNREACHABLE.with(|s| s.borrow_mut().push(line.clone()));
    ftlog::warn!("{line}");
}

/// 購読の失敗を知らせる。届かない失敗（`lost` = 呼び出しの失敗か、ポリシーが 1 度も届かないうちの失敗）は種類ごとに 1 回、
/// 答えの在る失敗は購読ごと（[`WatchErrors`]）。ポリシーが届いた後の切断・期限は `debug!` だけ
fn tell_failure(kind: Watched, errors: &mut WatchErrors, e: &CallError, lost: bool, then: &str) {
    ftlog::debug!("{}: {e}; {then}", errors.what);
    if matches!(e, CallError::Other(_)) {
        if lost {
            tell_unreachable(kind, e);
        }
    } else {
        reached(kind);
        errors.tell(e, then);
    }
}

/// 答えの在る購読の誤りの警告。読めない応答と、「無い」でない grpc-status を、同じ状態なら 1 回
struct WatchErrors {
    what: String,
    /// 警告に出した grpc-status のビット（文は制御プレーンが変え得るので、`tell_once` の
    /// 覚える枠を使い切らせない）
    told: u32,
    /// 読めない応答を警告に出した（文が変わっても 1 回）
    told_decode: bool,
}

impl WatchErrors {
    fn new(what: String) -> Self {
        WatchErrors {
            what,
            told: 0,
            told_decode: false,
        }
    }

    /// `then` は、この誤りの後の動き
    fn tell(&mut self, e: &CallError, then: &str) {
        match e {
            CallError::Decode(_) => {
                if std::mem::replace(&mut self.told_decode, true) {
                    return;
                }
            }
            CallError::Status(code, _) if !e.is_absent() => {
                let bit = 1 << (*code).min(31);
                if self.told & bit != 0 {
                    return;
                }
                self.told |= bit;
            }
            // 届かない誤りは [`tell_unreachable`]。「無い」は答え
            _ => return,
        }
        let why = crate::config::bounded_line(&e.to_string(), 256);
        crate::mesh::wire::tell_once(format!("{}: {why}; {then}", self.what));
    }
}

const CLOSED: &str = "connections are closed until a policy arrives";

/// 最初のポリシーが届く前に outbound の購読の試み（接続・応答・ポリシーの無い終わり）が終わった時の、宛先の設定。
/// 戻り値は、警告に書く動きと、宛先が閉じる設定になっているか
fn outbound_unanswered(
    cfg: &Config,
    dst: SocketAddr,
    t: &OutTarget,
    e: &CallError,
) -> (&'static str, bool) {
    // B-1151: 元の宛先へ送るのは、制御プレーンが「この宛先のポリシーは無い」と答えた時だけ
    if e.is_absent() {
        t.cfg
            .store(Some(Arc::new(OutCfg::Opaque(forward_tcp(cfg, dst)))));
        return (KEPT, false);
    }
    // ほかの誤りの間は、拒否や mTLS が在るかもしれないので閉じる。待たせないのは、待つ接続が fd と待ちの枠を持ち、
    // 2〜64 ms ごとに見回るため。読めない応答は、「無い」の後の素通しもやめる
    let empty = t.cfg.load().is_none();
    if empty || matches!(e, CallError::Decode(_)) {
        t.cfg.store(Some(Arc::new(OutCfg::Opaque(refuse_tcp()))));
    }
    let closed = matches!(
        t.cfg.load().as_deref(),
        Some(OutCfg::Opaque(tp)) if tp.clusters.is_empty()
    );
    (if closed { CLOSED } else { KEPT }, closed)
}

/// 最初のポリシーが届く前に inbound の購読が誤りで終わった時の、ポートの設定。戻り値は警告に書く動きと、この誤りで
/// ポートを断ったか
fn inbound_unanswered(t: &InPort, e: &CallError) -> (&'static str, bool) {
    // B-1026: 読めないポリシーは、既定のポリシー（許可かもしれない）で代えない。届かない間に既定を入れた後でも同じ
    if matches!(e, CallError::Decode(_)) {
        t.cfg.store(Some(Arc::new(refuse_inbound())));
        return ("connections are refused until a valid policy arrives", true);
    }
    (
        "the port stays as it is, on the default policy if nothing has arrived yet",
        false,
    )
}

const KEPT: &str = "the previous answer stays in use";

pub async fn watch_outbound(cfg: Arc<Config>, dst: SocketAddr) {
    let Some(t) = OUT.load().get(&dst).cloned() else {
        return;
    };
    wait_identity().await;
    let ct = policy_target(&cfg);
    let req = p::TrafficSpec {
        source_workload: cfg.workload.clone(),
        target: Some(p::traffic_spec::Target::Addr(p::TcpAddress {
            ip: Some(p::IpAddress::from_ip(dst.ip())),
            port: dst.port() as u32,
        })),
    };
    let mut backoff = Duration::from_millis(100);
    let mut errors = WatchErrors::new(format!("[linkerd] outbound policy for {dst}"));
    let mut closed = ClosedMark::new(Watched::Outbound);
    // ポリシーが 1 度でも届いた
    let mut answered = false;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        // 2 つ目は、呼び出し（接続）そのものが失敗した
        let (failed, at_call) = match control::call(&ct, OUTBOUND_WATCH, &req).await {
            Ok(mut c) => {
                let failed = loop {
                    match c.next::<p::OutboundPolicy>(WATCH_IDLE).await {
                        Ok(Some(pol)) => {
                            backoff = Duration::from_millis(100);
                            answered = true;
                            reached(Watched::Outbound);
                            closed.set(apply_outbound(&cfg, dst, &t, &pol));
                        }
                        Ok(None) if answered => break None,
                        Ok(None) => {
                            let why = "the stream ended without a policy".to_string();
                            break Some(CallError::Other(why));
                        }
                        Err(e) => break Some(e),
                    }
                };
                (failed, false)
            }
            Err(e) => (Some(e), true),
        };
        if let Some(e) = failed {
            // 届いた後の誤りは、前の版のまま
            let then = if answered {
                KEPT
            } else {
                let (then, refused) = outbound_unanswered(&cfg, dst, &t, &e);
                closed.set(refused);
                then
            };
            let lost = at_call || !answered;
            tell_failure(Watched::Outbound, &mut errors, &e, lost, then);
        }
        crate::runtime::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// 変換の指摘（閉じた物・当てなかった操作）の警告。同じ内容の更新のたびに繰り返さない
fn tell_notes(what: &str, notes: Option<String>) {
    if let Some(notes) = notes {
        crate::mesh::wire::tell_once(format!("{what}: {notes}"));
    }
}

/// 読めないポリシーの警告（外から来た文字列を含む）
fn tell_refused(what: &str, why: &str) {
    let why = crate::config::bounded_line(why, crate::config::MAX_LOAD_ERROR_BYTES);
    crate::mesh::wire::tell_once(format!(
        "{what}: {why}; connections are refused until a valid policy arrives"
    ));
}

/// 変換 `f` の間に、葉（バイト列のまま持つ型）の中で見つかった読まない欄を警告する（種類ごとに 1 回）。閉じた葉の理由は、
/// 変換が自分で書く
fn warn_unread<T>(resource: &str, f: impl FnOnce() -> T) -> T {
    let (out, found) = wire::collect(f);
    let mut report = wire::Report::default();
    report.add(resource, found);
    report.emit("[linkerd]");
    out
}

/// 届いたポリシーを宛先の設定にする。戻り値は、何かを閉じているか（`veil_linkerd_closed` に数える）
fn apply_outbound(
    cfg: &Arc<Config>,
    dst: SocketAddr,
    t: &OutTarget,
    pol: &p::OutboundPolicy,
) -> bool {
    let (translated, notes) = warn_unread(&format!("outbound policy for {dst}"), || {
        collect_notes(|| translate_outbound(cfg, dst, pol))
    });
    let what = format!("[linkerd] outbound policy for {dst}");
    let closed = notes.closed_summary();
    let refuses = closed.is_some() || translated.is_err();
    let oc = match translated {
        Ok(oc) => {
            tell_notes(&what, notes.ignored_summary());
            tell_notes(&what, closed);
            oc
        }
        // B-1021: 読めないポリシーは拒否かもしれないので、元の宛先へ素通しにしない。更新でも同じ: 前の設定で続けると、許可を
        // 取り消す更新が当たらないまま開いている（B-1033）
        Err(e) => {
            tell_notes(&what, closed);
            tell_refused(&what, &e);
            OutCfg::Opaque(refuse_tcp())
        }
    };
    t.cfg.store(Some(Arc::new(oc)));
    refuses
}

/// 届いたポリシーをポートの設定にする。戻り値は、何かを閉じているか（`veil_linkerd_closed` に数える）
fn apply_inbound(cfg: &Config, port: u16, t: &InPort, srv: &p::Server) -> bool {
    let (translated, notes) = warn_unread(&format!("inbound policy for port {port}"), || {
        collect_notes(|| translate_inbound(cfg, port, srv))
    });
    let what = format!("[linkerd] inbound policy for port {port}");
    let closed = notes.closed_summary();
    let refuses = closed.is_some() || translated.is_err();
    let ic = match translated {
        Ok(ic) => {
            tell_notes(&what, notes.ignored_summary());
            tell_notes(&what, closed);
            if let RouteRef::Inline(rt) = &ic.hcm.routes {
                ftlog::debug!(
                    "[linkerd] inbound {}: {:?} routes {:?}, {} server authorizations",
                    port,
                    ic.proto,
                    rt.vhosts
                        .iter()
                        .flat_map(|v| v.routes.iter())
                        .map(|r| format!("{} {:?}", r.name, r.path))
                        .collect::<Vec<_>>(),
                    srv.authorizations.len()
                );
            }
            ic
        }
        // B-1145: 読めないポリシーは、既定のポリシー（許可かもしれない）でも、前の設定（B-1033）でも代えない
        Err(e) => {
            tell_notes(&what, closed);
            tell_refused(&what, &e);
            refuse_inbound()
        }
    };
    t.cfg.store(Some(Arc::new(ic)));
    refuses
}

pub async fn watch_inbound(cfg: Arc<Config>, port: u16) {
    let Some(t) = IN.load().get(&port).cloned() else {
        return;
    };
    wait_identity().await;
    let ct = policy_target(&cfg);
    let req = p::PortSpec {
        workload: cfg.workload.clone(),
        port: port as u32,
    };
    let mut backoff = Duration::from_millis(100);
    let mut errors = WatchErrors::new(format!("[linkerd] inbound policy for port {port}"));
    let mut closed = ClosedMark::new(Watched::Inbound);
    // ポリシーが 1 度でも届いた
    let mut answered = false;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        // 2 つ目は、呼び出し（接続）そのものが失敗した
        let (failed, at_call) = match control::call(&ct, INBOUND_WATCH, &req).await {
            Ok(mut c) => {
                let failed = loop {
                    match c.next::<p::Server>(WATCH_IDLE).await {
                        Ok(Some(srv)) => {
                            backoff = Duration::from_millis(100);
                            answered = true;
                            reached(Watched::Inbound);
                            closed.set(apply_inbound(&cfg, port, &t, &srv));
                        }
                        Ok(None) if answered => break None,
                        Ok(None) => {
                            let why = "the stream ended without a policy".to_string();
                            break Some(CallError::Other(why));
                        }
                        Err(e) => break Some(e),
                    }
                };
                (failed, false)
            }
            Err(e) => (Some(e), true),
        };
        if let Some(e) = failed {
            let then = if answered {
                KEPT
            } else {
                let (then, refused) = inbound_unanswered(&t, &e);
                // 届かないだけなら、前に断ったポートは断ったまま
                if refused {
                    closed.set(true);
                }
                then
            };
            let lost = at_call || !answered;
            tell_failure(Watched::Inbound, &mut errors, &e, lost, then);
        }
        if t.cfg.load().is_none() {
            t.cfg.store(Some(Arc::new(default_inbound(&cfg, port))));
        }
        crate::runtime::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// 宛先の今のエンドポイントと、読めないので外している物（購読 1 回分）
#[derive(Default)]
struct Endpoints {
    /// アドレス → 届いた項目と、組のラベル
    usable: HashMap<SocketAddr, (p::WeightedAddr, Arc<HashMap<String, String>>)>,
    /// 読まない欄が在るので外したアドレス
    unread: std::collections::HashSet<SocketAddr>,
    /// アドレスの読めない端点が在った（どれか分からないので、`NoEndpoints` か次の購読まで残る）
    unaddressed: bool,
}

impl Endpoints {
    fn new() -> Self {
        Self::default()
    }
}

/// 届いた更新をクラスタのエンドポイントに当てる。使えないエンドポイントは外す（残りへ寄る。全部なら、エンドポイントなし）。
/// 戻り値は、使えないので外している端点が在るか（何も変えない更新は `None`）
fn apply_update(
    path: &str,
    slot: &ClusterSlot,
    current: &mut Endpoints,
    u: p::Update,
) -> Option<bool> {
    // アドレスは入れ替わり続けるので、警告の行には入れない（覚える枠を使い切る）
    let unused = |addr: Option<SocketAddr>, why: &str| {
        crate::mesh::wire::tell_once(format!(
            "[linkerd] destination {path}: an endpoint is not used: {why}"
        ));
        ftlog::debug!("[linkerd] {}: {:?} is not used: {}", path, addr, why);
    };
    match u.update {
        Some(p::update::Update::Add(set)) => {
            let labels = Arc::new(set.metric_labels);
            let read = || -> Vec<_> { set.addrs.iter().map(|raw| read_endpoint(raw)).collect() };
            for wa in warn_unread(&format!("destination {path}"), read) {
                let (wa, unread) = match wa {
                    Ok(wa) => wa,
                    // アドレスが分からないので、前の項目が在れば、そのまま
                    Err(e) => {
                        current.unaddressed = true;
                        unused(None, &e);
                        continue;
                    }
                };
                match (wa.addr.as_ref().and_then(|a| a.to_addr()), unread) {
                    (None, _) => {
                        current.unaddressed = true;
                        unused(None, BAD_ADDR);
                    }
                    // 前の項目で続けると、受け取った条件（相手の ID など）と違う相手へ送る
                    (Some(a), Some(e)) => {
                        current.usable.remove(&a);
                        current.unread.insert(a);
                        unused(Some(a), &e);
                    }
                    (Some(a), None) => {
                        current.unread.remove(&a);
                        current.usable.insert(a, (wa, labels.clone()));
                    }
                }
            }
        }
        Some(p::update::Update::Remove(set)) => {
            for a in set.addrs.iter().filter_map(|a| a.to_addr()) {
                current.usable.remove(&a);
                current.unread.remove(&a);
            }
        }
        Some(p::update::Update::NoEndpoints(_)) => *current = Endpoints::new(),
        // B-1033: 何が変わったか分からないので、エンドポイントは今のまま
        None => {
            crate::mesh::wire::tell_once(format!(
                "[linkerd] destination {path}: an update of an unknown kind is ignored"
            ));
            return None;
        }
    }
    let mut eps = Vec::with_capacity(current.usable.len());
    let mut unusable = current.unaddressed || !current.unread.is_empty();
    for (a, (wa, labels)) in current.usable.iter() {
        match endpoint(wa, labels) {
            Ok(e) => eps.push(e),
            Err(why) => {
                unusable = true;
                unused(Some(*a), why);
            }
        }
    }
    ftlog::debug!("[linkerd] {}: {} endpoints", path, eps.len());
    slot.replace_endpoints(EndpointSet::new(eps));
    mark_resolved(&slot.name);
    Some(unusable)
}

/// `Destination.Get` を購読してクラスタのエンドポイントを更新する。
async fn watch_destination(cfg: Arc<Config>, path: String, slot: Arc<ClusterSlot>) {
    wait_identity().await;
    let ct = CtlTarget {
        addr: cfg.dst_addr.clone(),
        name: cfg.dst_name.clone(),
        client_cert: true,
    };
    let req = p::GetDestination {
        scheme: "k8s".into(),
        path: path.clone(),
        context_token: cfg.dst_context.clone(),
    };
    let mut backoff = Duration::from_millis(100);
    let mut errors = WatchErrors::new(format!("[linkerd] destination {path}"));
    let mut closed = ClosedMark::new(Watched::Destination);
    // 更新が 1 度でも届いた
    let mut answered = false;
    loop {
        if crate::config::SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            return;
        }
        let mut current = Endpoints::new();
        // 2 つ目は、呼び出し（接続）そのものが失敗した
        let (failed, at_call) = match control::call(&ct, DST_GET, &req).await {
            Ok(mut c) => {
                let failed = loop {
                    match c.next::<p::Update>(WATCH_IDLE).await {
                        Ok(Some(u)) => {
                            backoff = Duration::from_millis(100);
                            answered = true;
                            reached(Watched::Destination);
                            if let Some(unusable) = apply_update(&path, &slot, &mut current, u) {
                                closed.set(unusable);
                            }
                        }
                        Ok(None) if answered => break None,
                        Ok(None) => {
                            let why = "the stream ended without an update".to_string();
                            break Some(CallError::Other(why));
                        }
                        Err(e) => break Some(e),
                    }
                };
                (failed, false)
            }
            Err(e) => (Some(e), true),
        };
        if let Some(e) = failed {
            let lost = at_call || !answered;
            tell_failure(
                Watched::Destination,
                &mut errors,
                &e,
                lost,
                "its endpoints stay as they are",
            );
        }
        crate::runtime::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

// ---------------------------------------------------------------------------
// エンドポイント・TLS
// ---------------------------------------------------------------------------

/// 相手の ID（と SNI）の mTLS の設定。HTTP は ALPN なし（HTTP/2 はプリフェースで判別）、opaque transport は
/// `transport.l5d.io/v1`。
fn tls_for(identity: &str, sni: &str) -> Option<Arc<UpstreamTls>> {
    let key = format!("{}|{}", identity, sni);
    let mut cache = TLS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = cache.get(&key) {
        return Some(t.clone());
    }
    let san = vec![SanMatcher::exact(identity)];
    let mk = |alpn: &[&[u8]]| {
        crate::mesh::identity::client_config(
            Some(super::CERT),
            Some(super::ROOTS),
            san.clone(),
            alpn,
            false,
        )
        .ok()
    };
    let plain = mk(&[])?;
    let t = Arc::new(UpstreamTls {
        id: TlsId::issue(),
        sni: sni.to_string(),
        san_matchers: san.clone(),
        tcp: plain.clone(),
        h1: plain.clone(),
        h2: plain,
        mesh_mtls: true,
        transport: Some(mk(&[p::TRANSPORT_ALPN])?),
        principal: None,
        trust_gen: crate::mesh::identity::trust_generation(),
        regen: Default::default(),
    });
    cache.insert(key, t.clone());
    Some(t)
}

const BAD_ADDR: &str = "the address or the port cannot be read";

/// エンドポイント 1 つ（[`p::WeightedAddr`]）と、読まない欄が在って使えない理由
fn read_endpoint(raw: &[u8]) -> Result<(p::WeightedAddr, Option<String>), String> {
    let (wa, found) = wire::decode_lossy::<p::WeightedAddr>(raw)?;
    let unread = found.refusal();
    wire::note(found.handled());
    Ok((wa, unread))
}

/// 相手の ID から TLS の設定を作る（`tls` は [`tls_for`]）
fn peer_tls(
    id: &p::TlsIdentity,
    tls: impl FnOnce(&str, &str) -> Option<Arc<UpstreamTls>>,
) -> Result<Arc<UpstreamTls>, &'static str> {
    let name = match &id.strategy {
        Some(p::tls_identity::Strategy::DnsLikeIdentity(d)) => &d.name,
        Some(p::tls_identity::Strategy::UriLikeIdentity(u)) => &u.uri,
        None => return Err("the kind of the TLS identity cannot be read"),
    };
    let sni = id.server_name.as_ref().map_or(name, |s| &s.name);
    tls(name, sni).ok_or("the TLS settings cannot be built")
}

/// 制御プレーンのエンドポイント。アドレス・ポート・相手の ID が読めない物と、TLS の設定を作れない物は `Err`（使わない）。ID の
/// 欄そのものが無い物は、メッシュの外の相手なので平文
// B-1033: 以前は、読めない ID の相手へ平文で、範囲の外のポート（B-1326）は切り詰めた別のポートへ送った
fn endpoint(
    wa: &p::WeightedAddr,
    set_labels: &HashMap<String, String>,
) -> Result<MeshEndpoint, &'static str> {
    let addr = wa.addr.as_ref().and_then(|a| a.to_addr());
    let mut me = MeshEndpoint::new(addr.ok_or(BAD_ADDR)?);
    me.weight = wa.weight.max(1);
    if let Some(id) = &wa.tls_identity {
        me.tls = Some(peer_tls(id, tls_for)?);
    }
    if let Some(h) = &wa.protocol_hint {
        me.h2_upgrade = matches!(h.protocol, Some(p::protocol_hint::Protocol::H2(_)));
        let port = h.opaque_transport.as_ref().map_or(0, |o| o.inbound_port);
        let port =
            u16::try_from(port).map_err(|_| "the port of the opaque transport is out of range")?;
        if me.tls.is_some() {
            me.tagged_port = (port != 0).then_some(port);
        }
    }
    let mut labels: Vec<(&String, &String)> =
        set_labels.iter().chain(wa.metric_labels.iter()).collect();
    labels.sort();
    labels.dedup_by(|a, b| a.0 == b.0);
    if !labels.is_empty() {
        let s = labels
            .iter()
            .map(|(k, v)| format!("dst_{}=\"{}\"", k, v.replace('"', "")))
            .collect::<Vec<_>>()
            .join(",");
        me.metric_labels = Some(Arc::from(s.as_str()));
    }
    Ok(me)
}

fn backend_cfg(cfg: &Config, name: &str, outlier: Option<OutlierCfg>) -> ClusterCfg {
    ClusterCfg {
        name: name.to_string(),
        kind: ClusterKind::Eds,
        lb: LbPolicy::LeastRequest,
        connect_timeout: cfg.outbound_connect_timeout,
        bind: None,
        tls_matches: Vec::new(),
        tls_default: None,
        auto_sni: false,
        proto: UpstreamProto::UseDownstream,
        idle_timeout: Duration::from_secs(60),
        max_requests_per_conn: 0,
        outlier,
        max_connections: u32::MAX / 4,
        max_pending: u32::MAX / 4,
        max_requests: u32::MAX / 4,
        max_retries: u32::MAX / 4,
        service_host: Bytes::from(name.split(':').next().unwrap_or("").to_string()),
        service_name: Bytes::new(),
        service_namespace: Bytes::new(),
        eds_name: name.to_string(),
        svc_labels: None,
        port_override: None,
    }
}

/// `forward` の相手の区別: 相手の ID とプロトコルの手掛かりの欄の符号化。欄がどちらも無ければ空
// B-1033: アドレスだけの鍵だと、同じアドレスの `forward` を後の物が上書きし、ID の読めない相手へ平文で届いた
fn peer_key(wa: &p::WeightedAddr) -> Vec<u8> {
    // 中身が空の欄も、長さ 0 の欄として書かれる（欄が無い物とは別）。どちらの型にも map は無いので、同じ中身は同じ並び
    let peer = p::WeightedAddr {
        tls_identity: wa.tls_identity.clone(),
        protocol_hint: wa.protocol_hint.clone(),
        ..Default::default()
    };
    prost::Message::encode_to_vec(&peer)
}

/// バックエンドのクラスタ（`Destination.Get` を購読する。forward は宛先 1 つ）。
fn backend_slot(
    cfg: &Arc<Config>,
    b: &p::Backend,
    outlier: Option<OutlierCfg>,
) -> Option<Arc<ClusterSlot>> {
    let (name, path, forward) = match &b.kind {
        Some(p::backend::Kind::Balancer(bal)) => {
            let path = bal.discovery.as_ref()?.dst.as_ref()?.path.clone();
            (path.clone(), Some(path), None)
        }
        Some(p::backend::Kind::Forward(raw)) => {
            let read = read_endpoint(raw).and_then(|(wa, unread)| match unread {
                Some(e) => Err(e),
                None => Ok(wa),
            });
            let wa = read
                .inspect_err(|e| note_closed(format!("a backend is not used: {e}")))
                .ok()?;
            let a = wa.addr.as_ref()?.to_addr()?;
            (format!("forward:{}", a), None, Some(wa))
        }
        None => return None,
    };
    let key = (
        name.clone(),
        forward.as_ref().map_or_else(Vec::new, peer_key),
    );
    let mut backends = BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = match backends.get(&key) {
        Some(s) => s.clone(),
        None => {
            let s = Arc::new(ClusterSlot::new(&name));
            backends.insert(key, s.clone());
            if let Some(path) = path {
                crate::runtime::spawn(watch_destination(cfg.clone(), path, s.clone()));
            }
            s
        }
    };
    // 更新のたびに入れ直す（相手の ID が読めなくなった・変わった・読めるようになった）
    if let Some(wa) = &forward {
        let ep = endpoint(wa, &HashMap::new())
            .inspect_err(|e| note_closed(format!("backend {name:?} is not used: {e}")));
        slot.replace_endpoints(EndpointSet::new(ep.into_iter().collect()));
        mark_resolved(&name);
    }
    slot.cfg
        .store(Arc::new(Some(Arc::new(backend_cfg(cfg, &name, outlier)))));
    Some(slot)
}

/// 接続を閉じる行き先（設定もエンドポイントも持たないので、選ばれた接続は上流へ繋がらない）。無効なバックエンドの重みの分を持つ
// B-1021: 接続の道に分岐を足さずに、その割合だけを閉じる
static REFUSED: Lazy<Arc<ClusterSlot>> = Lazy::new(|| {
    let s = ClusterSlot::new("refused");
    // 購読しないので、届くのを待たせない
    mark_resolved(&s.name);
    Arc::new(s)
});

/// どの接続も閉じる L4 の設定（行き先が無い）。
fn refuse_tcp() -> Arc<TcpProxyCfg> {
    Arc::new(tcp_cfg(Vec::new()))
}

/// 元の宛先へそのまま送る（制御プレーンが「ポリシーは無い」と答えた時だけ。届かない・読めないポリシーの代わりには使わない）。
fn forward_tcp(cfg: &Config, dst: SocketAddr) -> Arc<TcpProxyCfg> {
    let key = format!("forward:{}", dst);
    let mut backends = BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = backends
        .entry((key.clone(), Vec::new()))
        .or_insert_with(|| {
            let s = Arc::new(ClusterSlot::new(&key));
            s.endpoints
                .store(Arc::new(EndpointSet::new(vec![MeshEndpoint::new(dst)])));
            s.cfg
                .store(Arc::new(Some(Arc::new(backend_cfg(cfg, &key, None)))));
            mark_resolved(&key);
            s
        })
        .clone();
    Arc::new(tcp_cfg(vec![(slot, 1)]))
}

fn tcp_cfg(clusters: Vec<(Arc<ClusterSlot>, u32)>) -> TcpProxyCfg {
    let total_weight = clusters.iter().fold(0u32, |n, (_, w)| n.saturating_add(*w));
    TcpProxyCfg {
        stat_prefix: "outbound".into(),
        clusters,
        total_weight,
        idle_timeout: None,
        rbac: Vec::new(),
        access_logs: Vec::new(),
        tunnel: None,
    }
}

// ---------------------------------------------------------------------------
// outbound の変換
// ---------------------------------------------------------------------------

/// 受けた期限・間隔の上限。タイマーは今の時刻に長さを足すので、受けた秒数のままでは時刻の加算が溢れる
// F-431
const MAX_DURATION: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// 欄の無い物・0 は `None`。[`MAX_DURATION`] を超える値は上限
fn dur(d: &Option<p::Duration>) -> Option<Duration> {
    let d = d.as_ref()?;
    let v = Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32);
    if v > MAX_DURATION {
        note_ignored(format!(
            "a duration longer than {} seconds is cut to that length",
            MAX_DURATION.as_secs()
        ));
        return Some(MAX_DURATION);
    }
    (!v.is_zero()).then_some(v)
}

fn outlier(fa: Option<&p::FailureAccrual>) -> Option<OutlierCfg> {
    let (max, backoff) = match fa?.kind.as_ref()? {
        p::failure_accrual::Kind::ConsecutiveFailures(c) => (c.max_failures, c.backoff.as_ref()),
        p::failure_accrual::Kind::Unified(u) => (u.max_consecutive_failures, u.backoff.as_ref()),
    };
    if max == 0 {
        return None;
    }
    let min = backoff
        .and_then(|b| dur(&b.min_backoff))
        .unwrap_or(Duration::from_secs(1));
    // B-728: 罰は探りが失敗するたびに倍（`max_backoff` まで。無い・最小より小さければ延ばさない）。ゆらぎの割合は
    // linkerd2-proxy が受ける 0〜100 に丸める（有限でなければ 0）
    let max_backoff = backoff
        .and_then(|b| dur(&b.max_backoff))
        .unwrap_or(min)
        .max(min);
    let jitter_ratio = backoff
        .map(|b| b.jitter_ratio)
        .filter(|j| j.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);
    // 外れの上限は無い（linkerd2-proxy にも無い）
    Some(OutlierCfg {
        consecutive_5xx: max,
        consecutive_gateway: max,
        base_ejection: min,
        max_ejection_percent: 100,
        always_eject_one: false,
        interval: Duration::from_secs(1),
        readmit: Readmit::Linkerd {
            max_backoff,
            jitter_ratio,
        },
    })
}

/// 失敗を返すフィルタ（HTTP と gRPC の `FailureInjector`、opaque と TLS の `Forbidden`・`Invalid`）。
// B-1021: 拒否（`EgressNetwork` の `Deny`）と、無効なバックエンドは、制御プレーンからこの形で来る
trait FailureFilter: prost::Message + Default + PartialEq + WireKnown {
    /// このフィルタが返す失敗。知らない種類は、拒否かもしれないので、いつも失敗にする。失敗でない種類は `None`
    fn failure(&self) -> Option<InjectedFailure>;

    /// backendRef の段のフィルタのうち、失敗でない物
    fn modifier(&self) -> Option<Modifier<'_>> {
        None
    }
}

/// backendRef の段の、失敗でないフィルタ
enum Modifier<'a> {
    Request(&'a p::HeaderModifier),
    Response(&'a p::HeaderModifier),
    /// backendRef の段では扱わないリダイレクト
    Redirect,
}

/// HTTP の `FailureInjector` が返す失敗
fn http_failure(f: &p::HttpFailureInjector) -> InjectedFailure {
    let status = failure_status(f.status);
    InjectedFailure {
        status,
        grpc: crate::mesh::l7::httpcore_grpc_from_http(status),
        per_million: ratio_per_million(&f.ratio),
    }
}

// inbound はバックエンドを持たないので、`modifier`（backendRef の段）は既定のまま
impl FailureFilter for p::InboundHttpFilter {
    fn failure(&self) -> Option<InjectedFailure> {
        match &self.kind {
            Some(p::inbound_http_filter::Kind::FailureInjector(f)) => Some(http_failure(f)),
            Some(_) => None,
            None => Some(InjectedFailure::UNREADABLE),
        }
    }
}

impl FailureFilter for p::HttpFilter {
    fn failure(&self) -> Option<InjectedFailure> {
        match &self.kind {
            Some(p::http_filter::Kind::FailureInjector(f)) => Some(http_failure(f)),
            Some(_) => None,
            None => Some(InjectedFailure::UNREADABLE),
        }
    }

    fn modifier(&self) -> Option<Modifier<'_>> {
        use p::http_filter::Kind;
        match self.kind.as_ref()? {
            Kind::RequestHeaderModifier(m) => Some(Modifier::Request(m)),
            Kind::ResponseHeaderModifier(m) => Some(Modifier::Response(m)),
            Kind::Redirect(_) => Some(Modifier::Redirect),
            Kind::FailureInjector(_) => None,
        }
    }
}

impl FailureFilter for p::GrpcFilter {
    fn failure(&self) -> Option<InjectedFailure> {
        match &self.kind {
            Some(p::grpc_filter::Kind::FailureInjector(f)) => {
                let (status, grpc) = grpc_failure_code(f.code);
                Some(InjectedFailure {
                    status,
                    grpc,
                    per_million: ratio_per_million(&f.ratio),
                })
            }
            Some(_) => None,
            None => Some(InjectedFailure::UNREADABLE),
        }
    }

    fn modifier(&self) -> Option<Modifier<'_>> {
        match self.kind.as_ref()? {
            p::grpc_filter::Kind::RequestHeaderModifier(m) => Some(Modifier::Request(m)),
            p::grpc_filter::Kind::FailureInjector(_) => None,
        }
    }
}

impl FailureFilter for p::OpaqueFilter {
    /// 種類は `Forbidden` と `Invalid` だけなので、読めない物も含めて、どれも接続を閉じる（値は使わない）
    fn failure(&self) -> Option<InjectedFailure> {
        Some(InjectedFailure::UNREADABLE)
    }
}

/// gRPC の `FailureInjector` の `code` → gRPC でない要求への HTTP のステータスと、gRPC の要求への `grpc-status`。
/// gRPC の状態に無い値（制御プレーンは無効なバックエンドに 500 を入れる）は、Linkerd のアプリから見える値と同じ UNKNOWN。
/// 0 は成功に見えるので、これも UNKNOWN にする。gRPC でない要求には、200 でなく失敗のステータスを返す
fn grpc_failure_code(code: u32) -> (u16, u32) {
    match code {
        7 => (403, 7),
        1..=16 => (500, code),
        _ => (500, 2),
    }
}

/// フィルタの並びの `i` 番目。解けない・種類が読めない・読まない欄が在る物は `Err`（呼ぶ側が失敗にする）
fn read_filter<F: FailureFilter>(i: usize, raw: &[u8]) -> Result<F, String> {
    let (f, found) =
        wire::decode_lossy::<F>(raw).map_err(|e| format!("filters[{i}] cannot be read: {e}"))?;
    let unread = found.refusal();
    wire::note(found.handled());
    // 種類の無いフィルタは、既定値と同じ
    if f == F::default() {
        return Err(format!("the kind of filters[{i}] cannot be read"));
    }
    match unread {
        Some(e) => Err(format!("filters[{i}]: {e}")),
        None => Ok(f),
    }
}

/// ルートの段のフィルタと、その失敗（要求ごとに順に見る）。読めないフィルタの在る規則は、いつも失敗する
fn rule_filters<F: FailureFilter>(route: &str, raw: &[Bytes]) -> (Vec<F>, Vec<InjectedFailure>) {
    let mut filters = Vec::with_capacity(raw.len());
    let mut failures = Vec::new();
    let mut unread = false;
    for (i, raw) in raw.iter().enumerate() {
        match read_filter::<F>(i, raw) {
            Ok(f) => {
                failures.extend(f.failure());
                filters.push(f);
            }
            Err(e) => {
                unread = true;
                note_closed(format!("route {route:?}: {e}; this rule answers 500"));
                failures.push(InjectedFailure::UNREADABLE);
            }
        }
    }
    // B-1161: 変換のたびに来るので、同じ行は 1 回
    if !unread && failures.contains(&InjectedFailure::UNREADABLE) {
        wire::tell_once(format!(
            "[linkerd] route {route:?}: every request is answered with 500 (the control plane sent a failure filter)"
        ));
    }
    (filters, failures)
}

/// ルートのバックエンドの分配。失敗を返すバックエンドと、送り先を読めないバックエンドも、重みの分だけ残す
/// （黙って消すと、その割合がほかのバックエンドへ振り直される）。
fn route_targets<F: FailureFilter>(
    cfg: &Arc<Config>,
    route: &str,
    d: Option<&p::Distribution>,
    out: Option<OutlierCfg>,
) -> Vec<FailableTarget> {
    let target = |rb: Option<&p::RouteBackend>, weight: u32| {
        let at_start = notes_mark();
        let cluster = rb
            .and_then(|rb| rb.backend.as_ref())
            .and_then(|b| backend_slot(cfg, b, out.clone()));
        let mut failures = Vec::new();
        let mut request_ops = HeaderOps::default();
        let mut response_ops = HeaderOps::default();
        let mark = notes_mark();
        for (i, raw) in rb.iter().flat_map(|rb| rb.filters.iter()).enumerate() {
            let f = match read_filter::<F>(i, raw) {
                Ok(f) => f,
                Err(e) => {
                    note_closed(format!("{e}; the share of this backend fails"));
                    failures.push(InjectedFailure::UNREADABLE);
                    continue;
                }
            };
            failures.extend(f.failure());
            // B-1272: ヘッダの書き換えは、この宛先を選んだ要求と応答だけに当てる
            let read = match f.modifier() {
                Some(Modifier::Request(m)) => {
                    header_ops("request_header_modifier", m).map(|o| merge_ops(&mut request_ops, o))
                }
                Some(Modifier::Response(m)) => header_ops("response_header_modifier", m)
                    .map(|o| merge_ops(&mut response_ops, o)),
                Some(Modifier::Redirect) => Err("a redirect on a backend is not supported".into()),
                None => Ok(()),
            };
            // 使えない値と扱わないフィルタは、黙って無視せず、この宛先の重みの分を失敗にする
            if let Err(e) = read {
                note_closed(format!("{e}; the share of this backend fails"));
                failures.push(InjectedFailure::UNREADABLE);
            }
        }
        // 理由の無いまま使えないバックエンド（種類の読めない物など）も、閉じた物に数える
        if cluster.is_none() && failures.is_empty() && notes_mark()[1..] == at_start[1..] {
            note_closed("a backend cannot be read; the share of this backend fails".into());
        }
        prefix_notes(mark, || format!("route {route:?}: backend: "));
        if cluster.is_none() || !failures.is_empty() {
            wire::tell_once(format!(
                "[linkerd] outbound route {route:?}: a backend with weight {weight} is invalid or cannot be read; \
                 its share of the traffic fails"
            ));
        }
        FailableTarget {
            cluster,
            weight,
            failures,
            request_ops,
            response_ops,
        }
    };
    match d.and_then(|d| d.kind.as_ref()) {
        Some(p::distribution::Kind::FirstAvailable(f)) => f
            .backends
            .iter()
            .take(1)
            .map(|rb| target(Some(rb), 1))
            .collect(),
        Some(p::distribution::Kind::RandomAvailable(r)) => r
            .backends
            .iter()
            .map(|wb| target(wb.backend.as_ref(), wb.weight))
            .collect(),
        _ => Vec::new(),
    }
}

/// ヘッダの書き換え。足し込めない名前・値は断る（[`config_added_header`]）。プロキシが自分で決めるヘッダへの足し込みと、
/// 本文の切れ目を決めるヘッダの削除は、その操作だけを落として指摘する。`filter` はフィルタの欄の名前。
///
/// proto の適用の順は add → set → remove で、[`HeaderOps`] は削除が先なので、後の操作で消える足し込みは入れない
// B-1327: 前は、remove にも add・set にも在る名前のヘッダが残った
fn header_ops(filter: &str, m: &p::HeaderModifier) -> Result<HeaderOps, String> {
    let mut ops = HeaderOps::default();
    for n in &m.remove {
        if is_framing_header(n) {
            note_ignored(format!(
                "{filter}.remove: removal of \"{n}\" is ignored; the proxy frames the message"
            ));
            continue;
        }
        ops.remove.push(Bytes::from(n.to_ascii_lowercase()));
    }
    for (kind, hs, action) in [
        ("set", &m.set, AppendAction::Overwrite),
        ("add", &m.add, AppendAction::Append),
    ] {
        if let Some(hs) = hs {
            for h in &hs.headers {
                if is_proxy_set_header(&h.name) {
                    note_ignored(format!(
                        "{filter}.{kind}: header \"{}\" is set by the proxy; this operation is ignored",
                        h.name
                    ));
                    continue;
                }
                config_added_header(&format!("{filter}.{kind}"), &h.name, &h.value)?;
                let removed = m.remove.iter().any(|n| n.eq_ignore_ascii_case(&h.name));
                let replaced = action == AppendAction::Append
                    && m.set.as_ref().is_some_and(|s| {
                        s.headers
                            .iter()
                            .any(|x| x.name.eq_ignore_ascii_case(&h.name))
                    });
                if removed || replaced {
                    continue;
                }
                ops.add.push(HeaderAdd {
                    name: Bytes::from(h.name.to_ascii_lowercase()),
                    value: Bytes::from(h.value.clone()),
                    action,
                });
            }
        }
    }
    Ok(ops)
}

/// 後のフィルタの操作を足す。後のフィルタの削除は、先のフィルタの足し込みにも効く
fn merge_ops(into: &mut HeaderOps, ops: HeaderOps) {
    into.add
        .retain(|a| !ops.remove.iter().any(|r| r.eq_ignore_ascii_case(&a.name)));
    into.remove.extend(ops.remove);
    into.add.extend(ops.add);
}

fn ratio_per_million(r: &Option<p::Ratio>) -> u32 {
    match r {
        Some(r) if r.denominator > 0 => {
            ((r.numerator as u64 * 1_000_000) / r.denominator as u64).min(1_000_000) as u32
        }
        _ => 1_000_000,
    }
}

// B-1033: 読めない条件を消すと、規則が広く当たるだけでなく弱くなり、その規則に当たるはずの要求が、弱い兄弟の規則（許可かも
// しれない）へ行く。代わりの条件を置いて条件の数（= 強さ）を保ち、その規則は 500 で答える（[`answered_failures`]）

/// 読めないメソッド・ヘッダの条件の代わり、読めないクエリの条件の代わりが見る名前。どちらも、どの要求にも在る
const UNREAD_HEADER: &str = ":method";
const UNREAD_QUERY: &str = ":path";

/// 読めない条件の代わりに置く、どの要求にも当たる条件
fn stand_in(name: &str, what: &str) -> HeaderMatch {
    note_closed(format!("{what}; this rule answers 500"));
    HeaderMatch {
        name: name.into(),
        kind: HeaderMatchKind::Present(true),
        invert: false,
        treat_missing_as_empty: false,
    }
}

/// [`stand_in`] の条件か。制御プレーンの条件は値の照合だけなので、在るだけの条件はほかに無い
fn is_stand_in(h: &HeaderMatch) -> bool {
    matches!(h.kind, HeaderMatchKind::Present(_))
}

/// 規則の失敗。読めない一致の条件の在る規則は、いつも 500
fn answered_failures(
    headers: &[HeaderMatch],
    failures: &[InjectedFailure],
) -> Vec<InjectedFailure> {
    if headers.iter().any(is_stand_in) {
        return vec![InjectedFailure::UNREADABLE];
    }
    failures.to_vec()
}

fn regex_matcher(re: &str) -> Result<StringMatcher, String> {
    Ok(StringMatcher {
        pattern: StrMatch::Regex(FullRegex::new(re)?),
        ignore_case: false,
    })
}

/// 値がそのまま一致するヘッダの条件
fn exact_header(name: &str, value: &str) -> HeaderMatch {
    HeaderMatch {
        name: name.into(),
        kind: HeaderMatchKind::Str(StringMatcher::exact(value)),
        invert: false,
        treat_missing_as_empty: false,
    }
}

/// 一致の条件 1 つと、その中の読まない欄（道は条件から）
type ReadMatch<M> = (M, Unreads);

/// 規則の一致の条件（`M` のバイト列）を読む。条件の無い規則は、無条件の 1 つ。解けない条件は、強さが決まらないので `Err`
fn read_matches<M>(route: &str, raw: &[Bytes]) -> Result<Vec<Option<ReadMatch<M>>>, String>
where
    M: prost::Message + Default + WireKnown,
{
    if raw.is_empty() {
        return Ok(vec![None]);
    }
    let read = |raw: &Bytes| {
        wire::decode_lossy::<M>(raw)
            .map(Some)
            .map_err(|e| format!("route {route:?}: {e}"))
    };
    raw.iter().map(read).collect()
}

/// 条件の `at` の中の、読まない欄の文
fn unread_in(found: &mut Unreads, at: &[Seg]) -> Option<String> {
    found.take_under(at).refusal()
}

/// パスの条件（`at`）の中に読まない欄が在れば `Err`。数だけの欄が在る（どこの物か分からない）時も同じ
// F-431
fn path_is_read(found: &mut Unreads, at: &'static str) -> Result<(), String> {
    let e = match found.more_refused {
        0 => unread_in(found, &[Seg::Field(at)]),
        _ => found.refusal(),
    };
    match e {
        Some(e) => Err(format!("a path match cannot be read: {e}")),
        None => Ok(()),
    }
}

/// ヘッダの条件の並び（HTTP・gRPC）
fn header_matches<'a>(
    hs: &'a [p::HeaderMatch],
    found: &'a mut Unreads,
) -> impl Iterator<Item = HeaderMatch> + 'a {
    hs.iter().enumerate().map(|(i, h)| {
        let unread = unread_in(found, &[Seg::Field("headers"), Seg::Index(i)]);
        header_match(h, unread)
    })
}

/// 条件のほかの所（条件の型そのものの、知らない番号）に、読まない欄が在れば、代わりの条件を 1 つ足す
fn unread_rest(found: Unreads) -> Option<HeaderMatch> {
    let e = found.refusal()?;
    Some(stand_in(UNREAD_HEADER, &format!("a match: {e}")))
}

/// ヘッダの条件 1 つ。`unread` は、その中の読まない欄
fn header_match(h: &p::HeaderMatch, unread: Option<String>) -> HeaderMatch {
    // 空の名前の条件はどの要求にも当たらず、当たるはずの要求が弱い兄弟の規則へ行くので、読めない条件にする
    let value = match &h.value {
        _ if h.name.is_empty() => Err("its name is empty".into()),
        Some(p::header_match::Value::Exact(v)) => std::str::from_utf8(v)
            .map(StringMatcher::exact)
            .map_err(|_| "its value is not UTF-8".to_string()),
        Some(p::header_match::Value::Regex(r)) => regex_matcher(r),
        None => Err("its kind cannot be read".into()),
    };
    match value.and_then(|m| unread.map_or(Ok(m), Err)) {
        Ok(m) => HeaderMatch {
            name: h.name.to_ascii_lowercase(),
            kind: HeaderMatchKind::Str(m),
            invert: false,
            treat_missing_as_empty: false,
        },
        Err(e) => stand_in(UNREAD_HEADER, &format!("header match {:?}: {e}", h.name)),
    }
}

/// HTTPRoute の一致を [`MeshRoute`] の条件にする（パス・メソッド・ヘッダ・クエリ）。パスが読めなければ `Err`（強さが決まらない）。
/// ほかの読めない条件は [`stand_in`]
fn route_match(
    m: Option<ReadMatch<p::HttpRouteMatch>>,
) -> Result<(PathMatch, Vec<HeaderMatch>, Vec<QueryMatch>), String> {
    let Some((m, mut found)) = m else {
        return Ok((PathMatch::Any, Vec::new(), Vec::new()));
    };
    let path = match m.path.as_ref().map(|p| &p.kind) {
        None => PathMatch::Any,
        Some(Some(p::path_match::Kind::Exact(s))) => PathMatch::Exact(s.clone()),
        Some(Some(p::path_match::Kind::Prefix(s))) if s.is_empty() || s == "/" => PathMatch::Any,
        // Gateway API の PathPrefix は区切り単位（`/a` は `/a`・`/a/..`）
        Some(Some(p::path_match::Kind::Prefix(s))) => {
            PathMatch::Separated(s.trim_end_matches('/').to_string())
        }
        Some(Some(p::path_match::Kind::Regex(r))) => PathMatch::Regex(FullRegex::new(r)?),
        Some(None) => return Err("the kind of a path match cannot be read".into()),
    };
    path_is_read(&mut found, "path")?;
    let mut headers = Vec::new();
    if let Some(method) = &m.method {
        let unread = unread_in(&mut found, &[Seg::Field("method")]);
        headers.push(match (method.as_str(), unread) {
            (Some(m), None) if !m.is_empty() => exact_header(":method", &m),
            (Some(m), Some(e)) if !m.is_empty() => {
                stand_in(UNREAD_HEADER, &format!("method match {m:?}: {e}"))
            }
            _ => stand_in(UNREAD_HEADER, "the method match cannot be read"),
        });
    }
    headers.extend(header_matches(&m.headers, &mut found));
    let mut query = Vec::new();
    for (i, q) in m.query_params.iter().enumerate() {
        let unread = unread_in(&mut found, &[Seg::Field("query_params"), Seg::Index(i)]);
        let value = match &q.value {
            _ if q.name.is_empty() => Err("its name is empty".into()),
            Some(p::query_param_match::Value::Exact(v)) => Ok(StringMatcher::exact(v)),
            Some(p::query_param_match::Value::Regex(r)) => regex_matcher(r),
            None => Err("its kind cannot be read".into()),
        };
        match value.and_then(|m| unread.map_or(Ok(m), Err)) {
            Ok(m) => query.push(QueryMatch {
                name: q.name.clone(),
                value: Some(m),
            }),
            Err(e) => headers.push(stand_in(
                UNREAD_QUERY,
                &format!("query match {:?}: {e}", q.name),
            )),
        }
    }
    headers.extend(unread_rest(found));
    Ok((path, headers, query))
}

/// ルートの強さ（大きい方が先）
type Precedence = (u8, usize, usize, usize);

/// Gateway API の優先順（完全一致のパス → 長い接頭辞 → メソッド → ヘッダの数 → クエリの数）。読めないクエリの条件の代わりは、
/// クエリに数える
fn precedence(r: &MeshRoute) -> Precedence {
    let (kind, len) = match &r.path {
        PathMatch::Exact(s) => (3, s.len()),
        PathMatch::Separated(s) | PathMatch::Prefix(s) => (2, s.len()),
        PathMatch::Regex(re) => (1, re.as_str().len()),
        _ => (0, 0),
    };
    let unread_query = r
        .headers
        .iter()
        .filter(|h| is_stand_in(h) && h.name == UNREAD_QUERY)
        .count();
    (
        kind,
        len,
        r.headers.len() - unread_query,
        r.query.len() + unread_query,
    )
}

/// GRPCRoute の規則の優先順。[`grpc_match`] がどの規則にも足す `:method` の条件は数えない（条件の無い規則との並びを変えない）
fn grpc_precedence(r: &MeshRoute) -> Precedence {
    let (kind, len, headers, query) = precedence(r);
    let method = r.headers.first().is_some_and(|h| h.name == ":method");
    (kind, len, headers - usize::from(method), query)
}

fn base_route(name: &str, action: RouteAction) -> MeshRoute {
    MeshRoute {
        name: name.to_string(),
        path: PathMatch::Any,
        case_sensitive: true,
        headers: Vec::new(),
        query: Vec::new(),
        rare: None,
        grpc_only: false,
        action,
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        operation: Bytes::new(),
        fault: None,
        cors: None,
        rbac: None,
        failures: Vec::new(),
    }
}

/// 分配からクラスタの選び方を作る（行き先が 1 つも無ければ `None`）。
fn cluster_target(targets: Vec<FailableTarget>) -> Option<ClusterTarget> {
    let total = targets
        .iter()
        .fold(0u32, |n, t| n.saturating_add(t.weight))
        .max(1);
    if targets
        .iter()
        .any(|t| t.cluster.is_none() || !t.failures.is_empty())
    {
        return Some(ClusterTarget::WithFailures { targets, total });
    }
    let mut clusters: Vec<WeightedTarget> = targets
        .into_iter()
        .filter_map(|t| {
            Some(WeightedTarget {
                cluster: t.cluster?,
                weight: t.weight,
                request_ops: t.request_ops,
                response_ops: t.response_ops,
                host_rewrite: None,
            })
        })
        .collect();
    // 宛先が 1 本でも、宛先ごとのヘッダの書き換えが在れば重みつきの形にする（無ければ 1 本の形のまま）
    match clusters.len() {
        0 => None,
        1 if clusters[0].request_ops.is_empty() && clusters[0].response_ops.is_empty() => {
            clusters.pop().map(|t| ClusterTarget::Single(t.cluster))
        }
        _ => Some(ClusterTarget::Weighted { clusters, total }),
    }
}

/// 分配をルートの動作にする（行き先の無い分配は 500）。
fn route_action(
    targets: Vec<FailableTarget>,
    timeouts: Option<&p::Timeouts>,
    request_timeout: &Option<p::Duration>,
    retry: Option<Arc<RetryPolicy>>,
) -> RouteAction {
    match cluster_target(targets) {
        Some(t) => RouteAction::Forward(Arc::new(forward_action(
            t,
            timeouts,
            request_timeout,
            retry,
        ))),
        None => RouteAction::Direct {
            status: 500,
            body: Bytes::from_static(b"no backends"),
        },
    }
}

fn forward_action(
    target: ClusterTarget,
    timeouts: Option<&p::Timeouts>,
    request_timeout: &Option<p::Duration>,
    retry: Option<Arc<RetryPolicy>>,
) -> ForwardAction {
    // `response` は要求を送り終えてから、`request`（と古い `request_timeout`）は要求の始まりから数える。両方在れば両方効く
    let timeout = RouteTimeout::new(
        timeouts.and_then(|t| dur(&t.response)),
        timeouts
            .and_then(|t| dur(&t.request))
            .or_else(|| dur(request_timeout)),
    );
    ForwardAction {
        cluster_not_found: 503,
        target,
        timeout,
        idle_timeout: timeouts.and_then(|t| dur(&t.idle)),
        retry,
        prefix_rewrite: None,
        regex_rewrite: None,
        host_rewrite: None,
        mirrors: Vec::new(),
        hash: Vec::new(),
        websocket: Some(true),
        connect_terminate: false,
    }
}

fn http_retry(r: &p::HttpRetry) -> Option<Arc<RetryPolicy>> {
    if r.max_retries == 0 {
        return None;
    }
    let mut codes = Vec::new();
    for sr in r
        .conditions
        .as_ref()
        .map(|c| c.status_ranges.as_slice())
        .unwrap_or(&[])
    {
        let end = if sr.end == 0 { sr.start } else { sr.end };
        for c in sr.start..=end.min(599) {
            codes.push(c as u16);
        }
    }
    let on_5xx = codes.is_empty();
    Some(Arc::new(RetryPolicy {
        num_retries: r.max_retries,
        per_try_timeout: dur(&r.timeout),
        on_5xx,
        on_gateway_error: false,
        on_connect_failure: true,
        on_reset: false,
        on_refused_stream: true,
        on_reset_before_request: true,
        on_retriable_status: !codes.is_empty(),
        retriable_status_codes: codes,
        grpc_codes: Vec::new(),
    }))
}

fn grpc_retry(r: &p::GrpcRetry) -> Option<Arc<RetryPolicy>> {
    if r.max_retries == 0 {
        return None;
    }
    let c = r.conditions.clone().unwrap_or_default();
    let mut codes = Vec::new();
    for (on, code) in [
        (c.cancelled, 1),
        (c.deadline_exceeded, 4),
        (c.resource_exhausted, 8),
        (c.internal, 13),
        (c.unavailable, 14),
    ] {
        if on {
            codes.push(code);
        }
    }
    Some(Arc::new(RetryPolicy {
        num_retries: r.max_retries,
        per_try_timeout: dur(&r.timeout),
        on_5xx: false,
        on_gateway_error: false,
        on_connect_failure: true,
        on_reset: false,
        on_refused_stream: true,
        on_reset_before_request: true,
        on_retriable_status: false,
        retriable_status_codes: Vec::new(),
        grpc_codes: codes,
    }))
}

/// リダイレクトの行き先。方式・パスの書き換えの種類が読めない物と、ポート・ステータスが範囲の外の物は `Err`（https・元のパス・
/// 切り詰めた値に化けさせない）。欄の省略は、要求のまま
// B-726・B-1225
fn redirect_cfg(rd: &p::RequestRedirect) -> Result<RedirectCfg, String> {
    use p::path_modifier::Replace;
    use p::scheme::Type;
    let scheme = match rd.scheme.as_ref().map(|s| &s.r#type) {
        None => None,
        Some(Some(Type::Registered(0))) => Some("http".to_string()),
        Some(Some(Type::Registered(1))) => Some("https".to_string()),
        Some(Some(Type::Unregistered(u))) if !u.is_empty() => Some(u.clone()),
        Some(_) => return Err("redirect.scheme cannot be read".into()),
    };
    let (path, prefix_rewrite) = match rd.path.as_ref().map(|p| &p.replace) {
        None => (None, None),
        Some(Some(Replace::Full(f))) => (Some(f.clone()), None),
        Some(Some(Replace::Prefix(f))) => (None, Some(f.clone())),
        Some(None) => return Err("the kind of redirect.path cannot be read".into()),
    };
    let port =
        u16::try_from(rd.port).map_err(|_| format!("redirect.port {} is out of range", rd.port))?;
    let status = match rd.status {
        // B-1328: proto の `RequestRedirect.status` の省略の既定
        0 => 301,
        300..=399 => rd.status as u16,
        s => return Err(format!("redirect.status {s} is not a redirection")),
    };
    Ok(RedirectCfg {
        host: (!rd.host.is_empty()).then(|| rd.host.clone()),
        port: (port != 0).then_some(port),
        scheme,
        path,
        prefix_rewrite,
        strip_query: false,
        status,
    })
}

/// HTTP のフィルタのうち、ヘッダ・リダイレクトをルートに入れる（失敗の注入と読めない種類は [`rule_filters`]）。読めない
/// リダイレクトの在るルートは 500
fn apply_http_filters(r: &mut MeshRoute, filters: &[p::HttpFilter]) -> Result<(), String> {
    let mark = notes_mark();
    for f in filters {
        match &f.kind {
            Some(p::http_filter::Kind::RequestHeaderModifier(m)) => {
                let ops = header_ops("request_header_modifier", m)?;
                merge_ops(&mut r.request_ops, ops);
            }
            Some(p::http_filter::Kind::ResponseHeaderModifier(m)) => {
                let ops = header_ops("response_header_modifier", m)?;
                merge_ops(&mut r.response_ops, ops);
            }
            Some(p::http_filter::Kind::Redirect(rd)) => {
                // `location` に書く値を調べる
                config_host("redirect.host", &rd.host)?;
                if let Some(p::scheme::Type::Unregistered(u)) =
                    rd.scheme.as_ref().and_then(|s| s.r#type.as_ref())
                {
                    config_value("redirect.scheme", u.as_bytes())?;
                }
                match rd.path.as_ref().and_then(|p| p.replace.as_ref()) {
                    Some(p::path_modifier::Replace::Full(f)) => {
                        config_path("redirect.path.full", f)?
                    }
                    Some(p::path_modifier::Replace::Prefix(f)) => {
                        config_path("redirect.path.prefix", f)?
                    }
                    None => {}
                }
                match redirect_cfg(rd) {
                    Ok(rd) => r.action = RouteAction::Redirect(Arc::new(rd)),
                    Err(e) => {
                        note_closed(format!("{e}; this rule answers 500"));
                        r.failures.push(InjectedFailure::UNREADABLE);
                    }
                }
            }
            Some(p::http_filter::Kind::FailureInjector(_)) | None => {}
        }
    }
    prefix_notes(mark, || format!("route {:?}: ", r.name));
    Ok(())
}

/// Linkerd の FailureInjector の断るステータス。599 を超える値は 599 にする（今までと同じ）。最後の応答なので 200 未満
/// （1xx と、既定値の 0）は 500 にする（B-725: 以前は 100 に切り上げ、長さも本文も無い 1xx を最後の応答として送った）
fn failure_status(status: u32) -> u16 {
    match status {
        200..=599 => status as u16,
        600.. => 599,
        _ => 500,
    }
}

/// ルートのホスト名の条件。1 つでも読めなければ、ポリシー全体を読めない物にする（条件だけを落とすと広く当たり、ルートだけを
/// 落とすと、拒否のルートに当たるはずの要求が、ほかの許可のルートへ行く）
fn host_patterns(route: &str, hosts: &[Bytes]) -> Result<Vec<HostPattern>, String> {
    let read = |raw: &Bytes| {
        HostPattern::read(raw).map_err(|e| format!("a hostname match of route {route:?} {e}"))
    };
    hosts.iter().map(read).collect()
}

/// ルートの表（`strength` の順）。ホスト名の条件が 1 つも無ければ、全部のルートを `*` で引く。在れば、名前で選ぶ表を付ける
fn route_table(
    name: &str,
    mut groups: Vec<HostGroup>,
    strength: fn(&MeshRoute) -> Precedence,
) -> RouteTable {
    groups.retain(|g| !g.routes.is_empty());
    let mut t = RouteTable::empty(name);
    let routes = if groups.iter().all(|g| g.hosts.is_empty()) {
        let mut routes: Vec<_> = groups.into_iter().flat_map(|g| g.routes).collect();
        routes.sort_by_key(|r| std::cmp::Reverse(strength(r)));
        t.catch_all = Some(0);
        routes
    } else {
        let (by_host, routes) = HostRoutes::new(groups, strength);
        t.by_host = Some(Box::new(by_host));
        routes
    };
    t.vhosts.push(VirtualHost {
        name: "*".into(),
        require_tls: false,
        routes,
        request_ops: HeaderOps::default(),
        response_ops: HeaderOps::default(),
        include_attempt_count: false,
        retry: None,
        cors: None,
        fault: None,
    });
    t
}

/// Linkerd の HTTP の接続管理（Envoy 固有のヘッダを付けない）。
pub fn http_cm(
    name: &str,
    table: RouteTable,
    direction: Direction,
    filters: Vec<HttpFilterCfg>,
) -> HttpCm {
    HttpCm {
        stat_prefix: name.to_string(),
        routes: RouteRef::Inline(Arc::new(table)),
        codec: Codec::Auto,
        server_name: Bytes::new(),
        xfcc: XfccMode::AlwaysForwardOnly,
        xfcc_subject: false,
        xfcc_uri: false,
        xfcc_dns: false,
        generate_request_id: false,
        use_remote_address: false,
        xff_num_trusted_hops: 0,
        path_normalization: Default::default(),
        underscore_names: UnderscoreNames::Allow,
        websocket: true,
        filters,
        peer_metadata: false,
        istio_alpn: false,
        direction,
        stream_idle_timeout: None,
        trace_sampling: 0,
        access_logs: Vec::new(),
        tracer: None,
        linkerd: true,
    }
}

/// HTTPRoute の規則の一致 1 つ分のルート（outbound・inbound）
fn http_rule(
    name: &str,
    action: RouteAction,
    m: Option<ReadMatch<p::HttpRouteMatch>>,
    filters: &[p::HttpFilter],
    failures: &[InjectedFailure],
) -> Result<MeshRoute, String> {
    let mark = notes_mark();
    let mut r = base_route(name, action);
    (r.path, r.headers, r.query) = route_match(m).map_err(|e| format!("route {name:?}: {e}"))?;
    prefix_notes(mark, || format!("route {name:?}: "));
    r.failures = answered_failures(&r.headers, failures);
    // B-1218: 使えない値の在るフィルタは、その規則だけを 500 にする。ポリシー全体を断ると、更新でも閉じる決め（B-1033）と
    // 重なって、隣の規則と probe まで止まる
    if let Err(e) = apply_http_filters(&mut r, filters) {
        note_closed(format!("route {name:?}: {e}; this rule answers 500"));
        r.failures = vec![InjectedFailure::UNREADABLE];
    }
    Ok(r)
}

/// GRPCRoute の規則のヘッダの書き換えをルートに入れる（失敗の注入と読めない種類は [`rule_filters`]）
fn apply_grpc_filters(r: &mut MeshRoute, filters: &[p::GrpcFilter]) -> Result<(), String> {
    let mark = notes_mark();
    for f in filters {
        if let Some(p::grpc_filter::Kind::RequestHeaderModifier(m)) = &f.kind {
            let ops = header_ops("request_header_modifier", m)?;
            merge_ops(&mut r.request_ops, ops);
        }
    }
    prefix_notes(mark, || format!("route {:?}: ", r.name));
    Ok(())
}

/// GRPCRoute の規則の一致 1 つ分のルート（outbound・inbound）
fn grpc_rule(
    name: &str,
    action: RouteAction,
    m: Option<ReadMatch<p::GrpcRouteMatch>>,
    filters: &[p::GrpcFilter],
    failures: &[InjectedFailure],
) -> Result<MeshRoute, String> {
    let mark = notes_mark();
    let mut r = base_route(name, action);
    if let Some((m, found)) = m {
        grpc_match(&mut r, &m, found).map_err(|e| format!("route {name:?}: {e}"))?;
    }
    prefix_notes(mark, || format!("route {name:?}: "));
    r.failures = answered_failures(&r.headers, failures);
    // B-1272: 使えない値の在るフィルタは、HTTPRoute と同じく、その規則だけを 500 にする
    if let Err(e) = apply_grpc_filters(&mut r, filters) {
        note_closed(format!("route {name:?}: {e}; this rule answers 500"));
        r.failures = vec![InjectedFailure::UNREADABLE];
    }
    Ok(r)
}

fn outbound_http(
    cfg: &Arc<Config>,
    dst: SocketAddr,
    h: &p::OutboundHttp,
) -> Result<Arc<HttpCm>, String> {
    let out = outlier(h.failure_accrual.as_ref());
    let mut groups = Vec::new();
    for r in &h.routes {
        let rname = r.metadata.as_ref().map(|m| m.name()).unwrap_or_default();
        let hosts = host_patterns(&rname, &r.hosts)?;
        let mut routes = Vec::new();
        for rule in &r.rules {
            let (filters, failures) = rule_filters::<p::HttpFilter>(&rname, &rule.filters);
            let action = route_action(
                route_targets::<p::HttpFilter>(cfg, &rname, rule.backends.as_ref(), out.clone()),
                rule.timeouts.as_ref(),
                &rule.request_timeout,
                rule.retry.as_ref().and_then(http_retry),
            );
            for m in read_matches(&rname, &rule.matches)? {
                let action = clone_action(&action);
                routes.push(http_rule(&rname, action, m, &filters, &failures)?);
            }
        }
        groups.push(HostGroup { hosts, routes });
    }
    Ok(Arc::new(http_cm(
        &format!("outbound:{}", dst),
        route_table(&dst.to_string(), groups, precedence),
        Direction::Outbound,
        Vec::new(),
    )))
}

fn outbound_grpc(
    cfg: &Arc<Config>,
    dst: SocketAddr,
    g: &p::OutboundGrpc,
) -> Result<Arc<HttpCm>, String> {
    let out = outlier(g.failure_accrual.as_ref());
    let mut groups = Vec::new();
    for r in &g.routes {
        let rname = r.metadata.as_ref().map(|m| m.name()).unwrap_or_default();
        let hosts = host_patterns(&rname, &r.hosts)?;
        let mut routes = Vec::new();
        for rule in &r.rules {
            let (filters, failures) = rule_filters::<p::GrpcFilter>(&rname, &rule.filters);
            let action = route_action(
                route_targets::<p::GrpcFilter>(cfg, &rname, rule.backends.as_ref(), out.clone()),
                rule.timeouts.as_ref(),
                &rule.request_timeout,
                rule.retry.as_ref().and_then(grpc_retry),
            );
            for m in read_matches(&rname, &rule.matches)? {
                let action = clone_action(&action);
                routes.push(grpc_rule(&rname, action, m, &filters, &failures)?);
            }
        }
        groups.push(HostGroup { hosts, routes });
    }
    Ok(Arc::new(http_cm(
        &format!("outbound:{}", dst),
        route_table(&dst.to_string(), groups, grpc_precedence),
        Direction::Outbound,
        Vec::new(),
    )))
}

/// GRPCRoute の規則の一致。gRPC の要求は必ず POST なので、ほかのメソッドには当てない（`matches` の無い規則には条件が無い）
// B-1158: 前はパスだけで決めたので、gRPC を許可したルートに、同じパスへの `GET` などが当たった
fn grpc_match(mr: &mut MeshRoute, m: &p::GrpcRouteMatch, mut found: Unreads) -> Result<(), String> {
    // サービスとメソッドの条件はパスになる
    path_is_read(&mut found, "rpc")?;
    mr.headers.push(exact_header(":method", "POST"));
    if let Some(rpc) = &m.rpc {
        mr.path = match (rpc.service.is_empty(), rpc.method.is_empty()) {
            (false, false) => PathMatch::Exact(format!("/{}/{}", rpc.service, rpc.method)),
            (false, true) => PathMatch::Prefix(format!("/{}/", rpc.service)),
            (true, false) => PathMatch::Regex(FullRegex::new(&format!(
                "/[^/]+/{}",
                regex::escape(&rpc.method)
            ))?),
            (true, true) => PathMatch::Any,
        };
    }
    mr.headers.extend(header_matches(&m.headers, &mut found));
    mr.headers.extend(unread_rest(found));
    Ok(())
}

fn clone_action(a: &RouteAction) -> RouteAction {
    match a {
        RouteAction::Forward(f) => RouteAction::Forward(f.clone()),
        RouteAction::Redirect(r) => RouteAction::Redirect(r.clone()),
        RouteAction::Direct { status, body } => RouteAction::Direct {
            status: *status,
            body: body.clone(),
        },
        RouteAction::NonForwarding => RouteAction::NonForwarding,
    }
}

/// opaque・TLS のルートの行き先。閉じる物: 規則のフィルタ（`Forbidden`・`Invalid`・読めない物）の在るルート、送り先の無い分配、
/// 使えないバックエンドに当たった割合（使えるバックエンドへ振り直さない）。
fn l4_target(cfg: &Arc<Config>, route: &str, rules: &[p::OpaqueRule]) -> Arc<TcpProxyCfg> {
    // 規則には一致の条件が無いので、1 つでなければ、どれを使うか決まらない（linkerd2-proxy も受け付けない）
    let [rule] = rules else {
        note_closed(format!(
            "route {route:?}: expected one rule, got {}; its connections are refused",
            rules.len()
        ));
        return refuse_tcp();
    };
    if !rule.filters.is_empty() {
        for (i, raw) in rule.filters.iter().enumerate() {
            if let Err(e) = read_filter::<p::OpaqueFilter>(i, raw) {
                note_closed(format!("route {route:?}: {e}; its connections are refused"));
            }
        }
        return refuse_tcp();
    }
    let mut refused = false;
    let clusters = route_targets::<p::OpaqueFilter>(cfg, route, rule.backends.as_ref(), None)
        .into_iter()
        .map(|t| match t.cluster {
            Some(c) if t.failures.is_empty() => (c, t.weight),
            _ => {
                refused = true;
                (REFUSED.clone(), t.weight)
            }
        })
        .collect();
    let tp = tcp_cfg(clusters);
    // 重みが全部 0 だと先頭を使うので、使えないバックエンドが在るなら閉じる
    if refused && tp.total_weight == 0 {
        return refuse_tcp();
    }
    Arc::new(tp)
}

fn route_name(m: &Option<p::Metadata>) -> String {
    m.as_ref().map(|m| m.name()).unwrap_or_default()
}

fn outbound_opaque(cfg: &Arc<Config>, o: &p::OutboundOpaque) -> Arc<TcpProxyCfg> {
    // ルートにも一致の条件が無い（制御プレーンが送るのは 1 つだけ。linkerd2-proxy は 2 つ以上を受け付けない）
    let [r] = &o.routes[..] else {
        note_closed(format!(
            "expected one opaque route, got {}; connections are refused",
            o.routes.len()
        ));
        return refuse_tcp();
    };
    l4_target(cfg, &route_name(&r.metadata), &r.rules)
}

fn outbound_tls(cfg: &Arc<Config>, dst: SocketAddr, t: &p::OutboundTls) -> TlsRoutes {
    let mut routes = Vec::new();
    for r in &t.routes {
        let name = route_name(&r.metadata);
        let target = l4_target(cfg, &name, &r.rules);
        if r.snis.is_empty() {
            routes.push((HostPattern::Any, target));
            continue;
        }
        for m in &r.snis {
            match HostPattern::read(m) {
                Ok(p) => routes.push((p, target.clone())),
                // この条件を飛ばすと、当たるはずの接続がほかのルート（許可かもしれない）へ行く
                Err(e) => {
                    note_closed(format!(
                        "route {name:?}: an SNI match {e}; TLS connections to {dst} are refused"
                    ));
                    return TlsRoutes(Vec::new());
                }
            }
        }
    }
    routes.sort_by_key(|(p, _)| p.rank());
    TlsRoutes(routes)
}

fn translate_outbound(
    cfg: &Arc<Config>,
    dst: SocketAddr,
    pol: &p::OutboundPolicy,
) -> Result<OutCfg, String> {
    use p::outbound_protocol::Kind as K;
    match pol.protocol.as_ref().and_then(|p| p.kind.as_ref()) {
        Some(K::Detect(d)) => {
            let http = d.http1.as_ref().or(d.http2.as_ref());
            // opaque が無ければ、HTTP でない接続の行き先は決まっていない
            let opaque = d
                .opaque
                .as_ref()
                .map_or_else(refuse_tcp, |o| outbound_opaque(cfg, o));
            match http {
                Some(h) => Ok(OutCfg::Http {
                    hcm: outbound_http(cfg, dst, h)?,
                    detect_timeout: detect_timeout(&d.timeout),
                    opaque: Some(opaque),
                }),
                None => Ok(OutCfg::Opaque(opaque)),
            }
        }
        Some(K::Http1(h)) | Some(K::Http2(h)) => Ok(OutCfg::Http {
            hcm: outbound_http(cfg, dst, h)?,
            detect_timeout: super::conn::DETECT_TIMEOUT,
            opaque: None,
        }),
        Some(K::Grpc(g)) => Ok(OutCfg::Http {
            hcm: outbound_grpc(cfg, dst, g)?,
            detect_timeout: super::conn::DETECT_TIMEOUT,
            opaque: None,
        }),
        Some(K::Opaque(o)) => Ok(OutCfg::Opaque(outbound_opaque(cfg, o))),
        Some(K::Tls(t)) => Ok(OutCfg::Tls(outbound_tls(cfg, dst, t))),
        None => {
            note_closed("the protocol cannot be read; connections are refused".into());
            Ok(OutCfg::Opaque(refuse_tcp()))
        }
    }
}

/// 検出の期限の上限。受けた秒数をそのまま足すと時刻の加算が溢れ、認可の前の接続がいつまでも残る。HTTP の頭を待つ時間と同じ
const MAX_DETECT_TIMEOUT: Duration = Duration::from_secs(60);

/// `Detect.timeout`（プロトコルの検出の期限）。欄の無い物・0・負は 10 秒、[`MAX_DETECT_TIMEOUT`] を超える値は上限
// B-1035
fn detect_timeout(d: &Option<p::Duration>) -> Duration {
    let usable = d.as_ref().is_some_and(|d| d.seconds >= 0 && d.nanos >= 0);
    match dur(d).filter(|_| usable) {
        Some(v) if v > MAX_DETECT_TIMEOUT => {
            note_ignored(format!(
                "detect.timeout: {} seconds is used instead of the longer value",
                MAX_DETECT_TIMEOUT.as_secs()
            ));
            MAX_DETECT_TIMEOUT
        }
        Some(v) => v,
        None => super::conn::DETECT_TIMEOUT,
    }
}

// ---------------------------------------------------------------------------
// inbound の変換
// ---------------------------------------------------------------------------

// B-1026: 認可は許可の和だけなので、読めない部分を「一致しない」にすると、いつも閉じる側になる

/// 制御プレーンの網。アドレスの無い・読めない物と、桁が範囲の外の物は `Err`（桁を切り詰めると、256 が 0 = 全部に一致になる）
// B-1326
fn network(n: &p::IpNetwork) -> Result<Cidr, String> {
    let addr =
        n.ip.as_ref()
            .and_then(|i| i.to_ip())
            .ok_or("the address cannot be read")?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    match u8::try_from(n.prefix_len) {
        Ok(len) if len <= max => Ok(Cidr { addr, len }),
        _ => Err(format!(
            "the prefix length {} of {addr} is out of range",
            n.prefix_len
        )),
    }
}

/// 網の項 1 つの条件。除外が 1 つでも読めなければ項ごと `Err`（除外だけを落とすと、外すはずの相手に開く）
fn network_principal(n: &p::Network) -> Result<RbacPrincipal, String> {
    let net = n.net.as_ref().ok_or("net is missing")?;
    let inc = RbacPrincipal::DirectRemoteIp(network(net)?);
    if n.except.is_empty() {
        return Ok(inc);
    }
    let mut v = vec![inc];
    for (i, e) in n.except.iter().enumerate() {
        let e = network(e).map_err(|e| format!("except[{i}]: {e}"))?;
        v.push(RbacPrincipal::Not(Box::new(RbacPrincipal::DirectRemoteIp(
            e,
        ))));
    }
    Ok(RbacPrincipal::And(v))
}

/// 認可の中の、相手の ID の一覧の場所
const IDENTITIES: [Seg; 3] = [
    Seg::Field("authentication"),
    Seg::Field("mesh_tls"),
    Seg::Field("identities"),
];

/// 相手の ID の条件。種類の無い・読めない物は `Err`。読まない欄の在る ID は、その ID だけを外す（理由を `closed` へ渡す）
fn authn_principal(
    a: Option<&p::Authn>,
    found: &mut Unreads,
    closed: impl Fn(&str),
) -> Result<RbacPrincipal, &'static str> {
    let mut usable = |list: &'static str, i: usize| {
        let [a, b, c] = IDENTITIES;
        let e = unread_in(found, &[a, b, c, Seg::Field(list), Seg::Index(i)]);
        if let Some(e) = &e {
            closed(&format!("{list}[{i}]: {e}; it matches no client"));
        }
        e.is_none()
    };
    let permit = a
        .ok_or("authentication is missing")?
        .permit
        .as_ref()
        .ok_or("authentication.permit cannot be read")?;
    let clients = match permit {
        p::authn::Permit::Unauthenticated(_) => return Ok(RbacPrincipal::Any),
        p::authn::Permit::MeshTls(m) => m
            .clients
            .as_ref()
            .ok_or("authentication.meshTLS.clients cannot be read")?,
    };
    Ok(match clients {
        p::permit_mesh_tls::Clients::Identities(ids) => {
            let mut v: Vec<RbacPrincipal> = ids
                .identities
                .iter()
                .enumerate()
                .filter(|(i, _)| usable("identities", *i))
                .map(|(_, id)| RbacPrincipal::Authenticated(Some(StringMatcher::exact(&id.name))))
                .collect();
            for (i, s) in ids.suffixes.iter().enumerate() {
                if !usable("suffixes", i) {
                    continue;
                }
                if s.parts.is_empty() {
                    v.push(RbacPrincipal::Authenticated(None));
                } else {
                    v.push(RbacPrincipal::Authenticated(Some(StringMatcher {
                        pattern: StrMatch::Suffix(format!(".{}", s.parts.join("."))),
                        ignore_case: true,
                    })));
                }
            }
            RbacPrincipal::Or(v)
        }
        // ID の在る相手なら誰でも
        p::permit_mesh_tls::Clients::Unauthenticated(_) => RbacPrincipal::Authenticated(None),
    })
}

/// 認可 1 つ（制御プレーンの物か、veil の既定の物）
struct Authz {
    authz: p::Authz,
    /// 読まない欄（道は `authz` から）
    found: Unreads,
    /// バイト列が解けない理由（`authz` は空）
    broken: Option<String>,
}

impl Authz {
    fn read(raw: &Bytes) -> Self {
        let (authz, found, broken) = match wire::decode_lossy(raw) {
            Ok((a, found)) => (a, found, None),
            Err(e) => (p::Authz::default(), Unreads::default(), Some(e)),
        };
        wire::note(found.clone().handled());
        Authz {
            authz,
            found,
            broken,
        }
    }
}

/// 認可 1 つの条件。読めない網・ID はそれだけを外し、使える網が 1 つも無い物と、ほかの所が読めない物は、principal の無い
/// （= どの相手にも一致しない）ポリシーにする
fn authz_policy(name: &str, a: &Authz) -> RbacPolicy {
    let closed = |what: &str| note_closed_leaf(format!("authorization {name:?}: {what}"));
    let principals = if let Some(e) = &a.broken {
        closed(&format!("{e}; it matches no client"));
        Vec::new()
    } else {
        authz_principals(&a.authz, a.found.clone(), closed)
    };
    RbacPolicy {
        permissions: vec![RbacPermission::Any],
        principals,
    }
}

/// 認可の相手の条件（網と ID の両方）。どの相手にも一致しない認可は空
fn authz_principals(a: &p::Authz, mut found: Unreads, closed: impl Fn(&str)) -> Vec<RbacPrincipal> {
    let mut nets = Vec::with_capacity(a.networks.len());
    for (i, n) in a.networks.iter().enumerate() {
        let unread = unread_in(&mut found, &[Seg::Field("networks"), Seg::Index(i)]);
        match network_principal(n).and_then(|n| unread.map_or(Ok(n), Err)) {
            Ok(n) => nets.push(n),
            Err(e) => closed(&format!("networks[{i}]: {e}; it matches no client")),
        }
    }
    if nets.is_empty() {
        closed("there is no usable network; it matches no client");
    }
    let authn = authn_principal(a.authentication.as_ref(), &mut found, &closed)
        .inspect_err(|e| closed(&format!("{e}; it matches no client")));
    // 網でも ID でもない所の、読まない欄（条件かもしれない）
    let rest = found.refusal();
    if let Some(e) = &rest {
        closed(&format!("{e}; it matches no client"));
    }
    match authn {
        Ok(authn) if !nets.is_empty() && rest.is_none() => {
            vec![RbacPrincipal::And(vec![RbacPrincipal::Or(nets), authn])]
        }
        _ => Vec::new(),
    }
}

/// 認可の一覧（いずれかに一致すれば許可。空なら全拒否）。
fn rbac<'a>(authzs: impl IntoIterator<Item = &'a Authz>) -> Arc<RbacCfg> {
    Arc::new(RbacCfg {
        action: RbacAction::Allow,
        policies: authzs
            .into_iter()
            .enumerate()
            .map(|(i, a)| {
                let name = a
                    .authz
                    .metadata
                    .as_ref()
                    .map(|m| m.name())
                    .unwrap_or_else(|| format!("authz-{}", i));
                let policy = authz_policy(&name, a);
                (name, policy)
            })
            .collect(),
        shadow: false,
    })
}

/// inbound のアプリへのクラスタ（元の宛先へ）。
fn app_slot(cfg: &Config) -> Arc<ClusterSlot> {
    static APP: Lazy<Arc<ClusterSlot>> = Lazy::new(|| Arc::new(ClusterSlot::new("inbound")));
    if APP.cfg.load().is_none() {
        let mut c = backend_cfg(cfg, "inbound", None);
        c.kind = ClusterKind::OriginalDst;
        c.connect_timeout = cfg.inbound_connect_timeout.max(Duration::from_millis(100));
        APP.cfg.store(Arc::new(Some(Arc::new(c))));
    }
    APP.clone()
}

fn app_action(cfg: &Config) -> RouteAction {
    RouteAction::Forward(Arc::new(ForwardAction {
        cluster_not_found: 503,
        target: ClusterTarget::Single(app_slot(cfg)),
        timeout: None,
        idle_timeout: None,
        retry: None,
        prefix_rewrite: None,
        regex_rewrite: None,
        host_rewrite: None,
        mirrors: Vec::new(),
        hash: Vec::new(),
        websocket: Some(true),
        connect_terminate: false,
    }))
}

/// 全部の要求に当たり、Server の認可だけで判定するルート
fn inbound_default_route(cfg: &Config, server: &[Authz]) -> HostGroup {
    let mut r = base_route("default", app_action(cfg));
    r.rbac = Some(rbac(server));
    HostGroup {
        hosts: Vec::new(),
        routes: vec![r],
    }
}

fn inbound_http_routes(
    cfg: &Config,
    routes: &[p::InboundHttpRoute],
    server: &[Authz],
) -> Result<Vec<HostGroup>, String> {
    let mut out = Vec::new();
    if routes.is_empty() {
        // 古い制御プレーン: 全部に一致する既定のルート（Server の認可）
        out.push(inbound_default_route(cfg, server));
        return Ok(out);
    }
    for route in routes {
        let name = route
            .metadata
            .as_ref()
            .map(|m| m.name())
            .unwrap_or_default();
        let hosts = host_patterns(&name, &route.hosts)?;
        let mut routes = Vec::new();
        let own: Vec<_> = route.authorizations.iter().map(Authz::read).collect();
        let rb = rbac(own.iter().chain(server));
        for rule in &route.rules {
            // F-431: inbound の型で読む（outbound の型で読むと、inbound に無い番号 4 が応答の操作として通る）
            let (filters, failures) = rule_filters::<p::InboundHttpFilter>(&name, &rule.filters);
            let filters: Vec<p::HttpFilter> = filters.into_iter().map(Into::into).collect();
            for m in read_matches(&name, &rule.matches)? {
                let mut mr = http_rule(&name, app_action(cfg), m, &filters, &failures)?;
                mr.rbac = Some(rb.clone());
                routes.push(mr);
            }
        }
        out.push(HostGroup { hosts, routes });
    }
    Ok(out)
}

fn inbound_grpc_routes(
    cfg: &Config,
    routes: &[p::InboundGrpcRoute],
    server: &[Authz],
) -> Result<Vec<HostGroup>, String> {
    let mut out = Vec::new();
    // 規則の無いルートだけのポートは、HTTPRoute と同じく、どの要求にも当たらない（B-1329）
    if routes.is_empty() {
        out.push(inbound_default_route(cfg, server));
        return Ok(out);
    }
    for route in routes {
        let name = route
            .metadata
            .as_ref()
            .map(|m| m.name())
            .unwrap_or_default();
        let hosts = host_patterns(&name, &route.hosts)?;
        let mut routes = Vec::new();
        let own: Vec<_> = route.authorizations.iter().map(Authz::read).collect();
        let rb = rbac(own.iter().chain(server));
        for rule in &route.rules {
            let (filters, failures) = rule_filters::<p::GrpcFilter>(&name, &rule.filters);
            for m in read_matches(&name, &rule.matches)? {
                let mut mr = grpc_rule(&name, app_action(cfg), m, &filters, &failures)?;
                mr.rbac = Some(rb.clone());
                routes.push(mr);
            }
        }
        out.push(HostGroup { hosts, routes });
    }
    Ok(out)
}

/// 接続を受けてよい宛先のアドレス。読めない物は一覧に入れない（全部が読めなければ、どの接続も受けない）
// B-1331
fn server_ips(raw: &[Bytes]) -> Option<Vec<IpAddr>> {
    if raw.is_empty() {
        return None;
    }
    let mut ips = Vec::with_capacity(raw.len());
    for (i, raw) in raw.iter().enumerate() {
        let ip = wire::decode_lossy::<p::IpAddress>(raw).and_then(|(ip, found)| {
            match (ip.to_ip(), found.refusal()) {
                (_, Some(e)) => Err(e),
                (None, None) => Err("the address cannot be read".into()),
                (Some(ip), None) => Ok(ip.to_canonical()),
            }
        });
        match ip {
            Ok(ip) => ips.push(ip),
            Err(e) => note_closed(format!(
                "server_ips[{i}]: {e}; connections to it are refused"
            )),
        }
    }
    Some(ips)
}

fn translate_inbound(cfg: &Config, port: u16, srv: &p::Server) -> Result<InCfg, String> {
    let server: Vec<_> = srv.authorizations.iter().map(Authz::read).collect();
    let mut ic = inbound_cfg(cfg, port, srv.protocol.as_ref(), &server)?;
    ic.server_ips = server_ips(&srv.server_ips);
    Ok(ic)
}

/// ポートのプロトコルと、Server の認可 `server` から作る設定
fn inbound_cfg(
    cfg: &Config,
    port: u16,
    protocol: Option<&p::InboundProtocol>,
    server: &[Authz],
) -> Result<InCfg, String> {
    use p::inbound_protocol::Kind as K;
    let mut strength: fn(&MeshRoute) -> Precedence = precedence;
    let mut detect_within = super::conn::DETECT_TIMEOUT;
    let (proto, routes) = match protocol.and_then(|p| p.kind.as_ref()) {
        Some(K::Detect(d)) => {
            detect_within = detect_timeout(&d.timeout);
            (
                InProto::Detect,
                inbound_http_routes(cfg, &d.http_routes, server)?,
            )
        }
        Some(K::Http1(h)) => (InProto::Http1, inbound_http_routes(cfg, &h.routes, server)?),
        Some(K::Http2(h)) => (InProto::Http2, inbound_http_routes(cfg, &h.routes, server)?),
        Some(K::Grpc(g)) => {
            strength = grpc_precedence;
            (InProto::Http2, inbound_grpc_routes(cfg, &g.routes, server)?)
        }
        Some(K::Opaque(_)) => (InProto::Opaque, Vec::new()),
        Some(K::Tls(_)) => (InProto::Tls, Vec::new()),
        // B-1325: 読めない種類の中のルートごとの認可は分からないので、検出で代えず、ポートを断る
        None => {
            note_closed("the protocol cannot be read; connections are refused".into());
            return Ok(refuse_inbound());
        }
    };
    Ok(InCfg {
        proto,
        hcm: Arc::new(http_cm(
            &format!("inbound:{}", port),
            route_table(&format!("inbound:{}", port), routes, strength),
            Direction::Inbound,
            Vec::new(),
        )),
        tcp_rbac: rbac(server),
        server_ips: None,
        detect_timeout: detect_within,
    })
}

/// ポリシーが届かないときの既定（`LINKERD2_PROXY_INBOUND_DEFAULT_POLICY`）。
pub(super) fn default_inbound(cfg: &Config, port: u16) -> InCfg {
    let authzs = match &cfg.default_policy {
        DefaultPolicy::Deny => Vec::new(),
        DefaultPolicy::Allow {
            authenticated,
            networks,
        } => {
            let permit = if *authenticated {
                p::authn::Permit::MeshTls(p::PermitMeshTls {
                    clients: Some(p::permit_mesh_tls::Clients::Identities(
                        p::PermitClientIdentities {
                            identities: Vec::new(),
                            suffixes: vec![p::IdentitySuffix { parts: Vec::new() }],
                        },
                    )),
                })
            } else {
                p::authn::Permit::Unauthenticated(p::PermitUnauthenticated {})
            };
            let network = |n: &Cidr| p::Network {
                net: Some(p::IpNetwork {
                    ip: Some(p::IpAddress::from_ip(n.addr)),
                    prefix_len: n.len.into(),
                }),
                except: Vec::new(),
            };
            vec![Authz {
                authz: p::Authz {
                    networks: networks.iter().map(network).collect(),
                    authentication: Some(p::Authn {
                        permit: Some(permit),
                    }),
                    metadata: None,
                },
                found: Unreads::default(),
                broken: None,
            }]
        }
    };
    let proto = if cfg.opaque_ports.contains(&port) {
        p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Opaque(p::Empty {})),
        }
    } else {
        p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Detect(
                p::InboundDetect::default(),
            )),
        }
    };
    inbound_cfg(cfg, port, Some(&proto), &authzs).unwrap_or_else(|_| refuse_inbound())
}

/// 全部の接続を断る inbound の設定
fn refuse_inbound() -> InCfg {
    InCfg {
        proto: InProto::Opaque,
        hcm: Arc::new(http_cm(
            "inbound",
            RouteTable::empty("inbound"),
            Direction::Inbound,
            Vec::new(),
        )),
        tcp_rbac: rbac(&[]),
        server_ips: None,
        detect_timeout: super::conn::DETECT_TIMEOUT,
    }
}

/// inbound の L4 のクラスタ（元の宛先へ）。
pub fn app_tcp(cfg: &Config) -> Arc<TcpProxyCfg> {
    static TCP: Lazy<Mutex<Option<Arc<TcpProxyCfg>>>> = Lazy::new(|| Mutex::new(None));
    let mut g = TCP.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(|| {
        let mut t = tcp_cfg(vec![(app_slot(cfg), 1)]);
        t.stat_prefix = "inbound".into();
        Arc::new(t)
    })
    .clone()
}

// 失敗の注入と無効なバックエンド（制御プレーンが送る形から要求まで）
#[cfg(test)]
#[path = "failure_tests.rs"]
mod failure_tests;

// ホスト名の条件の在るルート（制御プレーンが送る形から要求まで）
#[cfg(test)]
#[path = "route_hosts_tests.rs"]
mod route_hosts_tests;

// 読めない認可・プロトコルと、既定のポリシー
#[cfg(test)]
#[path = "authz_tests.rs"]
mod authz_tests;

// 読めない一致の条件・フィルタ・エンドポイントと、読めない更新
#[cfg(test)]
#[path = "rules_tests.rs"]
mod rules_tests;

// HTTPRoute・GRPCRoute の規則の段と backendRef の段のヘッダの操作
#[cfg(test)]
#[path = "header_tests.rs"]
mod header_tests;

// 応答の、veil の型に無い番号と、ポートの種類・宛先と合わない接続
#[cfg(test)]
#[path = "wire_tests.rs"]
mod wire_tests;

// 届かない・読めない間の購読（偽の制御プレーンから接続まで）
#[cfg(test)]
#[path = "unreachable_tests.rs"]
mod unreachable_tests;

// 閉じている購読の数・警告の回数・検出の期限
#[cfg(test)]
#[path = "visibility_tests.rs"]
mod visibility_tests;

// 接続の途中で種類が HTTP でなくなったポリシー
#[cfg(test)]
// 理由付き allow: 試験のクライアント（同期のソケットの別スレッド。データプレーンの外）
#[allow(clippy::disallowed_methods)]
#[path = "kind_change_tests.rs"]
mod kind_change_tests;

// 本物の制御プレーンの応答の控えの変換
#[cfg(test)]
#[path = "fixture_tests.rs"]
mod fixture_tests;

// B-1335: 最初のポリシー・端点を待つ接続の期限・見回り・上限
#[cfg(test)]
#[path = "waiting_tests.rs"]
mod waiting_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// 読まない欄の無い条件
    fn route_match(
        m: Option<&p::HttpRouteMatch>,
    ) -> Result<(PathMatch, Vec<HeaderMatch>, Vec<QueryMatch>), String> {
        super::route_match(m.map(|m| (m.clone(), Unreads::default())))
    }

    fn grpc_match(r: &mut MeshRoute, m: &p::GrpcRouteMatch) -> Result<(), String> {
        super::grpc_match(r, m, Unreads::default())
    }

    /// B-725: FailureInjector の断るステータスは最後の応答なので 1xx にしない（200 未満は 500、599 を超えるものは 599）
    #[test]
    fn failure_injector_status_is_a_final_status() {
        for (given, sent) in [
            (0, 500),
            (100, 500),
            (103, 500),
            (199, 500),
            (200, 200),
            (204, 204),
            (503, 503),
            (599, 599),
            (600, 599),
            (u32::MAX, 599),
        ] {
            assert_eq!(failure_status(given), sent, "{given}");
        }
    }

    /// B-777: `response` は応答の窓、`request`（無ければ古い `request_timeout`）は全体の上限へ写し、両方在れば両方を持つ
    #[test]
    fn b777_route_timeouts_keep_both_limits() {
        let d = |s: i64| p::Duration {
            seconds: s,
            nanos: 0,
        };
        let read = |response: Option<i64>, request: Option<i64>, old: Option<i64>| {
            let t = p::Timeouts {
                response: response.map(d),
                request: request.map(d),
                idle: None,
            };
            let slot = Arc::new(ClusterSlot::new("c"));
            forward_action(ClusterTarget::Single(slot), Some(&t), &old.map(d), None)
                .timeout
                .map(|t| {
                    (
                        t.response.map(|d| d.as_secs()),
                        t.stream.map(|d| d.as_secs()),
                    )
                })
        };
        assert_eq!(read(None, None, None), None);
        assert_eq!(read(Some(3), None, None), Some((Some(3), None)));
        assert_eq!(read(None, Some(5), None), Some((None, Some(5))));
        assert_eq!(read(Some(3), Some(5), None), Some((Some(3), Some(5))));
        assert_eq!(read(Some(3), None, Some(7)), Some((Some(3), Some(7))));
        assert_eq!(read(None, Some(5), Some(7)), Some((None, Some(5))));
    }

    /// B-728: failure accrual の `backoff` の読み（`max_backoff` が無い・最小より小さいなら最小、範囲の外のゆらぎは 0〜100 に
    /// 丸める）
    #[test]
    fn b728_failure_accrual_reads_the_backoff() {
        let read = |min: Option<i64>, max: Option<i64>, jitter_ratio: f32| {
            let d = |s: i64| p::Duration {
                seconds: s,
                nanos: 0,
            };
            let fa = p::FailureAccrual {
                kind: Some(p::failure_accrual::Kind::ConsecutiveFailures(
                    p::ConsecutiveFailures {
                        max_failures: 7,
                        backoff: Some(p::ExponentialBackoff {
                            min_backoff: min.map(d),
                            max_backoff: max.map(d),
                            jitter_ratio,
                        }),
                    },
                )),
            };
            let o = outlier(Some(&fa)).unwrap();
            assert_eq!((o.consecutive_5xx, o.max_ejection_percent), (7, 100));
            match o.readmit {
                Readmit::Linkerd {
                    max_backoff,
                    jitter_ratio,
                } => (
                    o.base_ejection.as_secs(),
                    max_backoff.as_secs(),
                    jitter_ratio,
                ),
                r => panic!("{r:?}"),
            }
        };
        assert_eq!(read(Some(1), Some(60), 0.5), (1, 60, 0.5));
        assert_eq!(read(None, None, 0.0), (1, 1, 0.0));
        assert_eq!(read(Some(2), None, 0.0), (2, 2, 0.0));
        assert_eq!(read(Some(10), Some(5), 0.0), (10, 10, 0.0));
        assert_eq!(read(Some(1), Some(60), 250.0).2, 100.0);
        assert_eq!(read(Some(1), Some(60), -1.0).2, 0.0);
        assert_eq!(read(Some(1), Some(60), f32::NAN).2, 0.0);
    }

    /// B-1024: Linkerd の正規表現（パス・ヘッダ・クエリ・gRPC のヘッダ）も値の全体への一致。括弧が釣り合わない物は、包んで別の
    /// 意味で受けずに断る
    #[test]
    fn b1024_regex_matches_are_full_matches() {
        let read = |re: &str| {
            route_match(Some(&p::HttpRouteMatch {
                path: Some(p::PathMatch {
                    kind: Some(p::path_match::Kind::Regex(re.into())),
                }),
                headers: vec![p::HeaderMatch {
                    name: "x".into(),
                    value: Some(p::header_match::Value::Regex(re.into())),
                }],
                query_params: vec![p::QueryParamMatch {
                    name: "q".into(),
                    value: Some(p::query_param_match::Value::Regex(re.into())),
                }],
                ..Default::default()
            }))
        };
        let slot = Arc::new(ClusterSlot::new("c"));
        let action = forward_action(ClusterTarget::Single(slot), None, &None, None);
        let mut r = base_route("r", RouteAction::Forward(Arc::new(action)));
        (r.path, r.headers, r.query) = read("/a|/a/x|(?m)^/m$").unwrap();
        for (v, want) in [
            ("/a", true),
            ("/a/x", true),
            ("/a/xy", false),
            ("/z/a", false),
            ("/m", true),
            ("/m\n/n", false),
        ] {
            let h = |n: &str| (n == "x").then(|| Bytes::copy_from_slice(v.as_bytes()));
            let q = format!("q={v}");
            assert_eq!(
                r.matches(v.as_bytes(), q.as_bytes(), &h, false, &[]),
                Ok(want),
                "{v}"
            );
        }
        let mut grpc = base_route("g", RouteAction::NonForwarding);
        let rpc = p::GrpcRouteMatch {
            rpc: Some(p::GrpcRpcMatch {
                service: String::new(),
                method: "Get".into(),
            }),
            headers: Vec::new(),
        };
        grpc_match(&mut grpc, &rpc).unwrap();
        let post = |n: &str| (n == ":method").then(|| Bytes::from_static(b"POST"));
        assert_eq!(grpc.matches(b"/svc/Get", b"", &post, true, &[]), Ok(true));
        assert_eq!(
            grpc.matches(b"/svc/GetAll", b"", &post, true, &[]),
            Ok(false)
        );
        for re in ["(", "/a)|(?:/b", "(?x)/a # note"] {
            assert!(read(re).is_err(), "accepted: {re}");
        }
    }

    /// 左の枝が先に当たる `/a|/a/x` で、全体一致と部分一致が分かれる値。欄ごとの試験で使う
    const B1024_VALUES: [(&str, bool); 4] = [
        ("/a", true),
        ("/a/x", true),
        ("/a/xy", false),
        ("/z/a", false),
    ];

    /// B-1024: ヘッダの欄だけが正規表現（パス・クエリの条件なし）
    #[test]
    fn b1024_header_regex_alone_is_a_full_match() {
        let mut r = base_route("r", RouteAction::NonForwarding);
        (r.path, r.headers, r.query) = route_match(Some(&p::HttpRouteMatch {
            headers: vec![p::HeaderMatch {
                name: "x".into(),
                value: Some(p::header_match::Value::Regex("/a|/a/x".into())),
            }],
            ..Default::default()
        }))
        .unwrap();
        for (v, want) in B1024_VALUES {
            let h = |n: &str| (n == "x").then(|| Bytes::copy_from_slice(v.as_bytes()));
            assert_eq!(r.matches(b"/", b"", &h, false, &[]), Ok(want), "{v}");
        }
    }

    /// B-1024: クエリの欄だけが正規表現（パス・ヘッダの条件なし）
    #[test]
    fn b1024_query_regex_alone_is_a_full_match() {
        let mut r = base_route("r", RouteAction::NonForwarding);
        (r.path, r.headers, r.query) = route_match(Some(&p::HttpRouteMatch {
            query_params: vec![p::QueryParamMatch {
                name: "q".into(),
                value: Some(p::query_param_match::Value::Regex("/a|/a/x".into())),
            }],
            ..Default::default()
        }))
        .unwrap();
        let none = |_: &str| None;
        for (v, want) in B1024_VALUES {
            let q = format!("q={v}");
            assert_eq!(
                r.matches(b"/", q.as_bytes(), &none, false, &[]),
                Ok(want),
                "{v}"
            );
        }
    }

    /// B-1024: gRPC のルートのヘッダの正規表現（メソッドの条件なし）
    #[test]
    fn b1024_grpc_header_regex_is_a_full_match() {
        let mut r = base_route("g", RouteAction::NonForwarding);
        let m = p::GrpcRouteMatch {
            rpc: None,
            headers: vec![p::HeaderMatch {
                name: "x".into(),
                value: Some(p::header_match::Value::Regex("/a|/a/x".into())),
            }],
        };
        grpc_match(&mut r, &m).unwrap();
        for (v, want) in B1024_VALUES {
            let h = |n: &str| match n {
                "x" => Some(Bytes::copy_from_slice(v.as_bytes())),
                ":method" => Some(Bytes::from_static(b"POST")),
                _ => None,
            };
            assert_eq!(r.matches(b"/svc/Get", b"", &h, true, &[]), Ok(want), "{v}");
        }
    }

    /// 条件 `strict` だけを足した、直接の 403 のルートと、200 のルート（条件なし）の Linkerd のメッシュ
    fn b1072_ctx(strict: impl FnOnce(&mut MeshRoute)) -> Arc<crate::mesh::l7::ConnCtx> {
        let direct = |status| RouteAction::Direct {
            status,
            body: Bytes::new(),
        };
        let mut r = base_route("strict", direct(403));
        strict(&mut r);
        let table = route_table(
            "t",
            vec![HostGroup {
                hosts: Vec::new(),
                routes: vec![base_route("default", direct(200)), r],
            }],
            precedence,
        );
        super::super::conn::ctx(
            Arc::new(http_cm("t", table, Direction::Inbound, Vec::new())),
            Direction::Inbound,
            "127.0.0.1:80".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
    }

    /// B-1072: Linkerd の HTTP と gRPC のルートのヘッダの正規表現も、値が UTF-8 でない要求を次のルートへ渡さず 400 で断る
    #[test]
    fn b1072_unevaluable_linkerd_route_header_is_a_400() {
        use crate::mesh::testing;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let role = || {
            vec![p::HeaderMatch {
                name: "x-role".into(),
                value: Some(p::header_match::Value::Regex(".*admin.*".into())),
            }]
        };
        let http = b1072_ctx(|r| {
            (r.path, r.headers, r.query) = route_match(Some(&p::HttpRouteMatch {
                headers: role(),
                ..Default::default()
            }))
            .unwrap();
        });
        let grpc = b1072_ctx(|r| {
            let m = p::GrpcRouteMatch {
                rpc: None,
                headers: role(),
            };
            grpc_match(r, &m).unwrap();
        });
        crate::runtime::block_on(async move {
            let mut got = Vec::new();
            for c in [&http, &grpc] {
                for h in [
                    &[(&b"x-role"[..], &b"admin"[..])][..],
                    &[(b"x-role", b"user")],
                    &[(b"x-role", b"admin"), (b"x-role", b"\xff")],
                ] {
                    got.push(testing::h2_request_to(c, b"POST", b"/s/M", h).await.status);
                }
            }
            assert_eq!(got, [403, 200, 400, 403, 200, 400]);
        });
    }

    fn b1218_headers(name: &str, value: &str) -> p::Headers {
        p::Headers {
            headers: vec![p::Header {
                name: name.into(),
                value: value.as_bytes().to_vec(),
            }],
        }
    }

    /// フィルタ 1 つをルートに当てる
    fn b1218_apply(kind: p::http_filter::Kind) -> Result<(), String> {
        let mut r = base_route("r", RouteAction::NonForwarding);
        apply_http_filters(&mut r, &[p::HttpFilter { kind: Some(kind) }])
    }

    fn b1218_modifiers(name: &str, value: &str) -> [(&'static str, p::http_filter::Kind); 4] {
        use p::http_filter::Kind as K;
        let set = || p::HeaderModifier {
            set: Some(b1218_headers(name, value)),
            ..Default::default()
        };
        let add = || p::HeaderModifier {
            add: Some(b1218_headers(name, value)),
            ..Default::default()
        };
        [
            (
                "request_header_modifier.set",
                K::RequestHeaderModifier(set()),
            ),
            (
                "request_header_modifier.add",
                K::RequestHeaderModifier(add()),
            ),
            (
                "response_header_modifier.set",
                K::ResponseHeaderModifier(set()),
            ),
            (
                "response_header_modifier.add",
                K::ResponseHeaderModifier(add()),
            ),
        ]
    }

    /// B-1218: Linkerd のヘッダの足し込みは、CR・LF・NUL の在る値と、足し込めない名前を断る
    #[test]
    fn b1218_linkerd_header_additions_are_checked() {
        for value in ["a\rb", "a\nx-injected: 1", "a\0b"] {
            for (field, kind) in b1218_modifiers("x-a", value) {
                let got = b1218_apply(kind);
                assert!(
                    matches!(&got, Err(e) if e.contains(field)),
                    "{field} {value:?}: {got:?}"
                );
            }
        }
        for name in [":path", "Host", "x a", "x-a\r\nx-injected"] {
            for (field, kind) in b1218_modifiers(name, "v") {
                let got = b1218_apply(kind);
                assert!(
                    matches!(&got, Err(e) if e.contains(field) && e.contains("cannot be added")),
                    "{field} {name:?}: {got:?}"
                );
            }
        }
        for (_, kind) in b1218_modifiers("x-a", "a b, c") {
            b1218_apply(kind).unwrap();
        }
    }

    /// プロキシが自分で決めるヘッダへの足し込みは、その操作だけを落として指摘する（ポリシーは断らない）
    #[test]
    fn b1218_linkerd_proxy_set_header_additions_are_dropped_alone() {
        for name in [
            "content-length",
            "Transfer-Encoding",
            "Connection",
            "keep-alive",
            "proxy-connection",
            "TE",
            "trailer",
            "upgrade",
        ] {
            for (field, kind) in b1218_modifiers(name, "v") {
                let (r, notes) = collect_notes(|| {
                    let mut r = base_route("r", RouteAction::NonForwarding);
                    apply_http_filters(&mut r, &[p::HttpFilter { kind: Some(kind) }]).unwrap();
                    r
                });
                assert!(
                    r.request_ops.is_empty() && r.response_ops.is_empty(),
                    "{field} {name}"
                );
                let said = notes.ignored_summary().expect("noted");
                assert!(
                    said.contains(&format!("{field}: header \"{name}\""))
                        && said.contains("route \"r\": "),
                    "{said}"
                );
            }
        }
    }

    /// B-1242: Linkerd のヘッダの削除でも、本文の切れ目を決めるヘッダは消さず、ほかの削除は当てる
    #[test]
    fn b1242_linkerd_removal_of_framing_headers_is_dropped() {
        use p::http_filter::Kind as K;
        let modifier = || p::HeaderModifier {
            remove: ["Content-Length", "transfer-encoding", "x-gone"]
                .map(String::from)
                .into(),
            ..Default::default()
        };
        let (r, notes) = collect_notes(|| {
            let mut r = base_route("r", RouteAction::NonForwarding);
            let filters = [
                K::RequestHeaderModifier(modifier()),
                K::ResponseHeaderModifier(modifier()),
            ]
            .map(|k| p::HttpFilter { kind: Some(k) });
            apply_http_filters(&mut r, &filters).unwrap();
            r
        });
        assert_eq!(r.request_ops.remove, [&b"x-gone"[..]]);
        assert_eq!(r.response_ops.remove, [&b"x-gone"[..]]);
        let said = notes.ignored_summary().expect("noted");
        assert!(
            said.contains("request_header_modifier.remove: removal of \"Content-Length\"")
                && said
                    .contains("response_header_modifier.remove: removal of \"transfer-encoding\""),
            "{said}"
        );
    }

    /// B-1218: Linkerd のリダイレクトのホスト・方式・パスは、`location` に書けない物を断る
    #[test]
    fn b1218_linkerd_redirect_strings_are_checked() {
        use p::path_modifier::Replace;
        let redirect = |rd: p::RequestRedirect| b1218_apply(p::http_filter::Kind::Redirect(rd));
        let host = |h: &str| {
            redirect(p::RequestRedirect {
                host: h.into(),
                ..Default::default()
            })
        };
        let scheme = |s: &str| {
            redirect(p::RequestRedirect {
                scheme: Some(p::Scheme {
                    r#type: Some(p::scheme::Type::Unregistered(s.into())),
                }),
                ..Default::default()
            })
        };
        let path = |r: Replace| {
            redirect(p::RequestRedirect {
                path: Some(p::PathModifier { replace: Some(r) }),
                ..Default::default()
            })
        };
        let refused = |got: Result<(), String>, field: &str, value: &str| {
            assert!(
                matches!(&got, Err(e) if e.contains(field)),
                "{field} {value:?}: {got:?}"
            );
        };
        for v in ["a\rb", "a\nx-injected: 1", "a\0b"] {
            refused(host(v), "redirect.host", v);
            refused(scheme(v), "redirect.scheme", v);
            refused(path(Replace::Full(v.into())), "redirect.path.full", v);
            refused(path(Replace::Prefix(v.into())), "redirect.path.prefix", v);
        }
        refused(host("a b"), "redirect.host", "a b");
        for v in ["/a b", "/a#b", "/a\tb"] {
            refused(path(Replace::Full(v.into())), "redirect.path.full", v);
            refused(path(Replace::Prefix(v.into())), "redirect.path.prefix", v);
        }
        host("a.example").unwrap();
        scheme("https").unwrap();
        path(Replace::Full("/a?b=1".into())).unwrap();
        path(Replace::Prefix(String::new())).unwrap();
    }

    /// B-1218: 足し込めない値の在る規則は、outbound・inbound のポリシーを読んだまま、その規則だけが 500 になる。理由は
    /// ルートの名前つきで警告する
    #[test]
    fn b1218_linkerd_rule_with_an_unwritable_value_answers_500() {
        let filter = p::HttpFilter {
            kind: Some(p::http_filter::Kind::RequestHeaderModifier(
                p::HeaderModifier {
                    add: Some(b1218_headers("x-a", "a\r\nx-injected: 1")),
                    ..Default::default()
                },
            )),
        };
        let metadata = Some(p::Metadata {
            kind: Some(p::metadata::Kind::Default("b1218".into())),
        });
        let cfg = Arc::new(Config::for_test("all-unauthenticated"));
        let out = p::OutboundPolicy {
            protocol: Some(p::OutboundProtocol {
                kind: Some(p::outbound_protocol::Kind::Http1(p::OutboundHttp {
                    routes: vec![p::OutboundHttpRoute {
                        metadata: metadata.clone(),
                        rules: vec![p::OutboundHttpRule {
                            filters: p::leaves(std::slice::from_ref(&filter)),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    failure_accrual: None,
                })),
            }),
            metadata: None,
        };
        let inbound = p::Server {
            protocol: Some(p::InboundProtocol {
                kind: Some(p::inbound_protocol::Kind::Http1(p::InboundHttp {
                    routes: vec![p::InboundHttpRoute {
                        metadata,
                        rules: vec![p::InboundHttpRule {
                            matches: Vec::new(),
                            filters: p::leaves(&[filter]),
                        }],
                        ..Default::default()
                    }],
                })),
            }),
            ..Default::default()
        };
        let dst: SocketAddr = "192.0.2.1:80".parse().unwrap();
        let (translated, out_notes) = collect_notes(|| translate_outbound(&cfg, dst, &out));
        let Ok(OutCfg::Http { hcm: out_hcm, .. }) = translated else {
            panic!("the outbound policy is refused");
        };
        let (translated, in_notes) = collect_notes(|| translate_inbound(&cfg, 80, &inbound));
        let in_cfg = translated.expect("the inbound policy is read");
        for (hcm, notes) in [(out_hcm, out_notes), (in_cfg.hcm, in_notes)] {
            let RouteRef::Inline(t) = &hcm.routes else {
                panic!("an inline table");
            };
            let routes: Vec<_> = t.vhosts.iter().flat_map(|v| v.routes.iter()).collect();
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].failures, [InjectedFailure::UNREADABLE]);
            let said = notes.closed_summary().expect("noted");
            assert!(
                said.contains("route \"b1218\": request_header_modifier.add")
                    && said.contains("this rule answers 500"),
                "{said}"
            );
        }
    }
}
