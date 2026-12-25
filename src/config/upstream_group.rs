//! ロードバランシング（Upstream Group）
//!
//! F-233 で `src/config.rs` から移した（中身は変えていない）。

use super::*;

// ====================
// ロードバランシング（Upstream Group）
// ====================
//
// 複数のバックエンドサーバーへのリクエスト分散をサポートします。
//
// ## サポートするアルゴリズム
// - RoundRobin: 順番に振り分け（デフォルト）
// - LeastConnections: 接続数が最も少ないサーバーを選択
// - IpHash: クライアントIPに基づいて一貫したサーバーを選択
//
// ## 設定例
// ```toml
// [upstreams."backend-pool"]
// algorithm = "round_robin"
// servers = ["http://localhost:8080", "http://localhost:8081"]
//
// [[route]]
// conditions = { host = "example.com", path = "/api/*" }
// type = "Proxy"
// upstream = "backend-pool"
// ```
// ====================

/// Consistent Hash 用のハッシュキー
///
/// シリアライズ形式:
/// - `"ip"`              -> クライアント IP（デフォルト）
/// - `"header:X-User-Id"` -> 指定ヘッダーの値
/// - `"cookie:session_id"` -> 指定 Cookie の値
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum HashKey {
    /// クライアント IP アドレス
    #[default]
    Ip,
    /// 指定したリクエストヘッダーの値
    Header(String),
    /// 指定した Cookie の値
    Cookie(String),
}

/// Cookie ヘッダ値から指定名の値を取り出す（アロケーションなし）。
/// `name=value` を `;` 区切りで走査し、名前一致時に value スライスを返す。
pub(super) fn extract_cookie_value<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim());
            }
        }
    }
    None
}

impl HashKey {
    /// 文字列からパース（`"ip"`, `"header:X-Foo"`, `"cookie:session"`）
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("ip") {
            return Ok(HashKey::Ip);
        }
        if let Some(rest) = s.strip_prefix("header:") {
            return Ok(HashKey::Header(rest.trim().to_string()));
        }
        if let Some(rest) = s.strip_prefix("cookie:") {
            return Ok(HashKey::Cookie(rest.trim().to_string()));
        }
        // B-801: 値は誤りの文に入れない（この下の自前の検査の文も同じ）
        Err("invalid hash_key, expected 'ip', 'header:NAME', or 'cookie:NAME'".to_string())
    }
}

impl<'de> serde::Deserialize<'de> for HashKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        HashKey::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// ロードバランシングアルゴリズム
#[derive(Clone, Debug, PartialEq, Default)]
pub enum LoadBalanceAlgorithm {
    /// ラウンドロビン（順番に振り分け）
    #[default]
    RoundRobin,
    /// Least Connections（接続数が最も少ないサーバー）
    LeastConnections,
    /// IP Hash（クライアントIPに基づく一貫したルーティング）
    IpHash,
    /// Weighted Round Robin（重み付きラウンドロビン）
    Weighted,
    /// Consistent Hash（仮想ノードリングによる一貫したルーティング）
    ConsistentHash {
        /// ハッシュキーの種類
        hash_key: HashKey,
    },
}

impl<'de> serde::Deserialize<'de> for LoadBalanceAlgorithm {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_lowercase().as_str() {
            "round_robin" | "roundrobin" => Ok(LoadBalanceAlgorithm::RoundRobin),
            "least_conn" | "least_connections" | "leastconn" => Ok(LoadBalanceAlgorithm::LeastConnections),
            "ip_hash" | "iphash" => Ok(LoadBalanceAlgorithm::IpHash),
            "weighted" | "weighted_round_robin" | "wrr" => Ok(LoadBalanceAlgorithm::Weighted),
            // hash_key は UpstreamConfig の別フィールドで上書きされる（デフォルト Ip）
            "consistent_hash" | "consistenthash" => Ok(LoadBalanceAlgorithm::ConsistentHash {
                hash_key: HashKey::Ip,
            }),
            _ => Err(serde::de::Error::custom(
                "unknown load balance algorithm, expected 'round_robin', 'least_conn', 'ip_hash', 'weighted', or 'consistent_hash'",
            )),
        }
    }
}

/// algorithm と hash_key 設定から実際に使うアルゴリズムを決定する。
///
/// algorithm が ConsistentHash の場合、UpstreamConfig 側の hash_key
/// フィールドがあればそれで上書きする。
pub fn resolve_algorithm(
    algorithm: &LoadBalanceAlgorithm,
    hash_key: &Option<HashKey>,
) -> LoadBalanceAlgorithm {
    match algorithm {
        LoadBalanceAlgorithm::ConsistentHash { hash_key: inner } => {
            let key = hash_key.clone().unwrap_or_else(|| inner.clone());
            LoadBalanceAlgorithm::ConsistentHash { hash_key: key }
        }
        other => other.clone(),
    }
}

/// 128 バイトにそろえた 1 区画（隣のラインまで取りにくるプリフェッチでも、隣の区画と混ざらない）
#[repr(align(128))]
struct Line<T>(T);

/// 選ぶ道が読む欄。書くのは状態が変わった時だけ（B-1129: 要求ごとに書く欄をここへ足さない）
struct ReadMostly {
    /// 利用可能か（ヘルスチェック用）
    healthy: AtomicBool,
    /// 排除の期限（[`eject_clock_ms`] のミリ秒。0 = 排除していない）。過ぎた値は残っていてよい（読む側が時計と比べる）
    ejected_until_ms: AtomicU64,
}

/// ヘルスチェックの連続の回数
struct HealthCounts {
    successes: AtomicUsize,
    failures: AtomicUsize,
}

/// サーバ 1 つの、全ワーカーとグループの写しが共有する状態（B-1129）。
///
/// 選ぶ道が読むのは `read` の 1 区画だけ。要求ごと・検査ごとに書く欄は別の区画に置く（同じラインに置くと、書くたびに全コアの
/// `read` の写しが無効になる）。`Arc` の参照の数も、128 バイトの整列で別のラインになる
struct ServerState {
    read: Line<ReadMostly>,
    /// アクティブな接続の数（`LeastConnections` のグループだけが書く）
    connections: Line<AtomicUsize>,
    health: Line<HealthCounts>,
}

// 3 区画が別々の 128 バイトに分かれていること（`Line` の整列を外すと落ちる）
const _: () = assert!(
    std::mem::size_of::<ServerState>() == 384 && std::mem::align_of::<ServerState>() == 128
);

/// 排除の期限の時計の起点（最初の排除で決まる）
static EJECT_ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// `now` の、排除の期限の時計のミリ秒（切り捨て）
fn eject_clock_ms(now: std::time::Instant) -> u64 {
    let origin = *EJECT_ORIGIN.get_or_init(|| now);
    u64::try_from(now.saturating_duration_since(origin).as_millis()).unwrap_or(u64::MAX)
}

/// 期限 `until`（0 でない）の前か。`now` は 1 回の選びの中で 1 度だけ読む粗い時計（システムコールを足さない）
#[cold]
#[inline(never)]
fn before_ejection_end(until: u64, now: &mut Option<u64>) -> bool {
    *now.get_or_insert_with(|| eject_clock_ms(crate::runtime::time::coarse_now())) < until
}

/// Upstream サーバーの状態
///
/// 写し（`clone`）は状態（健全・排除・接続の数・ブレーカー・エラー率の窓）を共有する
#[derive(Clone)]
pub struct UpstreamServer {
    /// バックエンドターゲット
    pub target: ProxyTarget,
    /// 共有の状態（選ぶ道が読む欄・接続の数・ヘルスチェックの連続の回数）
    state: Arc<ServerState>,
    /// 接続の数を数えるか（`LeastConnections` 以外のグループのサーバは数えない。B-1129）
    counts_connections: bool,
    /// サーキットブレーカー（F-06、有効時のみ Some）
    pub circuit_breaker: Option<crate::resilience::CircuitBreaker>,
    /// 異常検知用エラー率ウィンドウ（F-06）
    pub error_rate_window: Arc<std::sync::Mutex<crate::resilience::SlidingWindow>>,
}

/// ヘルスチェックの状態の変化のログの 1 行（B-806: URL の利用者名はホスト名の一部になり、改行も `ProxyTarget::parse` を通る）
fn health_change_text(host: &str, port: u16, healthy: bool) -> String {
    let state = if healthy { "healthy" } else { "unhealthy" };
    format!(
        "Upstream {}:{port} is now {state}",
        crate::config::shown_url(host)
    )
}

impl UpstreamServer {
    pub fn new(target: ProxyTarget) -> Self {
        Self {
            target,
            state: Arc::new(ServerState {
                read: Line(ReadMostly {
                    healthy: AtomicBool::new(true),
                    ejected_until_ms: AtomicU64::new(0),
                }),
                connections: Line(AtomicUsize::new(0)),
                health: Line(HealthCounts {
                    successes: AtomicUsize::new(0),
                    failures: AtomicUsize::new(0),
                }),
            }),
            counts_connections: true,
            circuit_breaker: None,
            error_rate_window: Arc::new(std::sync::Mutex::new(
                crate::resilience::SlidingWindow::new(std::time::Duration::from_secs(10)),
            )),
        }
    }

    /// サーキットブレーカーを設定したコピーを返す
    pub fn with_circuit_breaker(mut self, cb: Option<crate::resilience::CircuitBreaker>) -> Self {
        self.circuit_breaker = cb;
        self
    }

    /// 振り分けの方式に合わせて、接続の数を数えるかを決めたコピーを返す（数を読むのは `LeastConnections` だけ。B-1129）
    fn counting_for(mut self, algorithm: &LoadBalanceAlgorithm) -> Self {
        self.counts_connections = matches!(algorithm, LoadBalanceAlgorithm::LeastConnections);
        self
    }

    /// このサーバーが排除中かどうか（期限を過ぎていれば排除中でない）
    #[inline]
    pub fn is_ejected(&self) -> bool {
        self.is_ejected_at(&mut None)
    }

    /// [`Self::is_ejected`] の中身。`now` は 1 回の選びで使い回す時計（排除の期限が在るときだけ読む）
    #[inline]
    fn is_ejected_at(&self, now: &mut Option<u64>) -> bool {
        let until = self.state.read.0.ejected_until_ms.load(Ordering::Relaxed);
        until != 0 && before_ejection_end(until, now)
    }

    /// 要求を割り当ててよいか（健全 かつ 排除していない かつ ブレーカーが許す）。`healthy` は読み終えた健全の印
    #[inline]
    fn is_usable(&self, healthy: bool, now: &mut Option<u64>) -> bool {
        healthy
            && !self.is_ejected_at(now)
            && match &self.circuit_breaker {
                Some(cb) => cb.would_allow(),
                None => true,
            }
    }

    /// 指定時間だけサーバーを排除する
    pub fn eject_for(&self, dur: std::time::Duration) {
        let until = if dur.is_zero() {
            0
        } else {
            // 期限はミリ秒へ切り上げ、読む側の時計は切り捨てる（指定より早く戻さない）。長すぎる値は「戻さない」に丸める
            let now = std::time::Instant::now();
            let origin = *EJECT_ORIGIN.get_or_init(|| now);
            let nanos = now
                .saturating_duration_since(origin)
                .saturating_add(dur)
                .as_nanos();
            u64::try_from(nanos.div_ceil(1_000_000)).unwrap_or(u64::MAX)
        };
        self.state
            .read
            .0
            .ejected_until_ms
            .store(until, Ordering::Relaxed);
    }

    /// 期限の過ぎた排除を片付ける。片付けたら `true`（同時に呼んでも 1 つだけ。排除の終わりをメトリクスへ 1 度だけ出す）
    fn clear_expired_ejection(&self) -> bool {
        let until = self.state.read.0.ejected_until_ms.load(Ordering::Relaxed);
        until != 0 && !before_ejection_end(until, &mut None) && self.clear_ejection_read_as(until)
    }

    /// 期限が `until` と読んだ値のままなら 0 にする。読んだ後に書かれた新しい排除は消さない
    #[inline]
    fn clear_ejection_read_as(&self, until: u64) -> bool {
        self.state
            .read
            .0
            .ejected_until_ms
            .compare_exchange(until, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// リクエスト結果を記録し、必要なら排除判定を行う（パッシブ Outlier Detection）
    ///
    /// `outlier` が None または無効の場合はサーキットブレーカーへだけ反映する。遅延は使わない（引数は互換のため）。
    pub fn record_outcome(&self, success: bool, _latency_ms: u64, outlier: Option<&OutlierConfig>) {
        // サーキットブレーカーへ反映
        if let Some(cb) = &self.circuit_breaker {
            if success {
                cb.record_success();
            } else {
                cb.record_failure();
            }
        }

        // Outlier Detection
        if let Some(cfg) = outlier {
            if !cfg.enabled {
                return;
            }
            let (total, errors) = {
                let mut w = match self.error_rate_window.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                w.record(success);
                (w.total(), w.failures())
            };
            // 一定サンプル数を超えたらエラー率を評価
            if total >= 5 {
                let rate = errors as f64 / total as f64;
                if rate >= cfg.error_rate_threshold {
                    self.eject_for(std::time::Duration::from_secs(cfg.base_ejection_time_secs));
                }
            }
        }
    }

    /// 選んだこのサーバへ要求を送ると決めた（結果を [`UpstreamGroup::record_request`] で記録するか、記録しないで終われば
    /// [`UpstreamGroup::record_unfinished`] を呼ぶ経路だけが呼ぶ。HTTP/1.1・HTTP/2・HTTP/3 の Proxy の要求）。サーキット
    /// ブレーカーが HalfOpen ならプローブを 1 つ使う（B-651）。結果を記録しない経路（WebSocket・裏の取り直し・Proxy-Wasm の
    /// 呼び出しなど）は呼ばない（使ったプローブが返らない）。候補が全部使えないときの逃げ道で選んだサーバ（許さない）でも
    /// 要求は送る（以前と同じ）。プローブを使えなかった要求（同時に選ばれて最後のプローブを先に取られた等）も送り、記録しない
    /// で終われば返しもする（返し過ぎは HalfOpen のプローブが 1 つ増えるだけで、閉じなくなることはない）
    #[inline]
    pub fn admit(&self) {
        if let Some(cb) = &self.circuit_breaker {
            cb.admit();
        }
    }

    /// 接続カウンターを増加（`LeastConnections` 以外のグループのサーバでは何もしない）
    #[inline]
    pub fn acquire(&self) {
        if self.counts_connections {
            self.state.connections.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 接続カウンターを減少（`LeastConnections` 以外のグループのサーバでは何もしない）
    #[inline]
    pub fn release(&self) {
        if self.counts_connections {
            self.state.connections.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// 現在の接続数を取得（`LeastConnections` 以外のグループのサーバでは常に 0）
    pub fn connections(&self) -> usize {
        self.state.connections.0.load(Ordering::Relaxed)
    }

    /// サーバーが健全かどうか
    #[inline]
    pub fn is_healthy(&self) -> bool {
        self.state.read.0.healthy.load(Ordering::Relaxed)
    }

    /// 健康チェック成功を記録
    pub fn record_success(&self, healthy_threshold: u32) {
        let counts = &self.state.health.0;
        counts.failures.store(0, Ordering::Relaxed);
        let successes = counts.successes.fetch_add(1, Ordering::Relaxed) + 1;

        // 閾値に達したら healthy に設定
        if successes >= healthy_threshold as usize && !self.is_healthy() {
            self.state.read.0.healthy.store(true, Ordering::SeqCst);
            info!(
                "{}",
                health_change_text(&self.target.host, self.target.port, true)
            );
        }
    }

    /// 健康チェック失敗を記録
    pub fn record_failure(&self, unhealthy_threshold: u32) {
        let counts = &self.state.health.0;
        counts.successes.store(0, Ordering::Relaxed);
        let failures = counts.failures.fetch_add(1, Ordering::Relaxed) + 1;

        // 閾値に達したら unhealthy に設定
        if failures >= unhealthy_threshold as usize && self.is_healthy() {
            self.state.read.0.healthy.store(false, Ordering::SeqCst);
            warn!(
                "{}",
                health_change_text(&self.target.host, self.target.port, false)
            );
        }
    }

    /// Get the host address
    pub fn host(&self) -> &str {
        &self.target.host
    }

    /// Get the port number
    pub fn port(&self) -> u16 {
        self.target.port
    }

    /// Check if TLS is enabled
    pub fn use_tls(&self) -> bool {
        self.target.use_tls
    }
}

/// Consistent Hash の仮想ノード数（サーバーあたり）
pub(super) const CONSISTENT_HASH_VNODES: usize = 150;
/// Consistent Hash 用のシード（固定）
pub(super) const CONSISTENT_HASH_SEED: u64 = 0x9E3779B97F4A7C15;

/// 1 ワーカー・1 グループの回す数え
#[derive(Clone, Copy)]
struct RrEntry {
    /// この数えを始めた [`RrSlot`] の番号（0 = 空き。枠の番号を使い回した別のグループの数えを見分ける）
    id: u64,
    next: usize,
}

/// 数え 8 つ（128 バイト）。どのアロケータでも、ほかのスレッドのデータと同じラインに乗らない
#[derive(Clone, Copy)]
#[repr(align(128))]
struct RrLine([RrEntry; RR_LINE]);

const RR_LINE: usize = 8;

thread_local! {
    /// このスレッドの回す数えの表（枠の番号で引く。使った時に伸ばす。B-1129）
    static RR_TABLE: std::cell::RefCell<Vec<RrLine>> = const { std::cell::RefCell::new(Vec::new()) };
    /// サーバが 64 を超えるグループの、使えるサーバの印の置き場（選ぶたびに使い回す）
    static MASK_SCRATCH: std::cell::Cell<Vec<u64>> = const { std::cell::Cell::new(Vec::new()) };
}

/// 枠の番号の割り当て（グループの組み立てと破棄〈起動・リロード〉だけが触る）
struct RrSlots {
    free: Vec<usize>,
    next: usize,
}

static RR_SLOTS: std::sync::Mutex<RrSlots> = std::sync::Mutex::new(RrSlots {
    free: Vec::new(),
    next: 0,
});
static RR_NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 組み立てた時に数えの要らなかったグループ（サーバが 1 つ等）へ、後からサーバや方式を足して使う時の数え
static RR_SHARED: Lazy<RrCounter> = Lazy::new(RrCounter::new);

/// グループの枠。グループの写しが全部落ちたら番号を返す
struct RrSlot {
    index: usize,
    /// この枠で数え始めたスレッドの数（始める位置をずらす。スレッドごとに 1 回だけ書く）
    started: AtomicUsize,
}

impl Drop for RrSlot {
    fn drop(&mut self) {
        let mut slots = RR_SLOTS.lock().unwrap_or_else(|p| p.into_inner());
        slots.free.push(self.index);
    }
}

/// `RoundRobin`・`Weighted` の回す数え（B-1129）。数えはスレッドごとに独立で、選ぶ道はほかのスレッドと共有する所へ書かない。
///
/// 数えの実体は [`RR_TABLE`]（ワーカー 1 つ・グループ 1 つに 16 バイト）。グループの写しは同じ数えを使う。最初のスレッドは 0 から
/// 始め、後のスレッドは始める位置をずらす（起動の直後に、全ワーカーが 1 つ目のサーバへ揃わない）
#[derive(Clone)]
struct RrCounter {
    /// [`RrSlot::index`] の写し（選ぶ道で `slot` を辿らない）
    index: usize,
    id: u64,
    slot: Arc<RrSlot>,
}

impl RrCounter {
    fn new() -> Self {
        let mut slots = RR_SLOTS.lock().unwrap_or_else(|p| p.into_inner());
        let index = slots.free.pop().unwrap_or_else(|| {
            slots.next += 1;
            slots.next - 1
        });
        drop(slots);
        Self {
            index,
            id: RR_NEXT_ID.fetch_add(1, Ordering::Relaxed),
            slot: Arc::new(RrSlot {
                index,
                started: AtomicUsize::new(0),
            }),
        }
    }

    /// 今の数えを返して 1 進める。`cycle` は重みの合計（`Weighted` の始める位置を、周の中へ散らす）
    #[inline]
    fn next(&self, cycle: Option<u32>) -> usize {
        RR_TABLE
            .try_with(|t| {
                let mut t = t.borrow_mut();
                match t.get_mut(self.index / RR_LINE) {
                    Some(line) if line.0[self.index % RR_LINE].id == self.id => {
                        let e = &mut line.0[self.index % RR_LINE];
                        let n = e.next;
                        e.next = n.wrapping_add(1);
                        n
                    }
                    _ => self.start(&mut t, cycle),
                }
            })
            // スレッドの終わりの破棄の中（表がもう無い）
            .unwrap_or(0)
    }

    /// このスレッドで初めて使う
    #[cold]
    #[inline(never)]
    fn start(&self, table: &mut Vec<RrLine>, cycle: Option<u32>) -> usize {
        let nth = self.slot.started.fetch_add(1, Ordering::Relaxed);
        let first = match cycle {
            // 順に回す方式は 1 つずつずらせば均等
            None => nth,
            // 重み付きの周は同じサーバが重みの数だけ続くので、1 つずつでは揃ったまま。周を 1/2・1/4・3/4…に割った所から始める
            Some(total) => {
                ((u64::from((nth as u32).reverse_bits()) * u64::from(total)) >> 32) as usize
            }
        };
        let line = self.index / RR_LINE;
        if table.len() <= line {
            table.resize(line + 1, RrLine([RrEntry { id: 0, next: 0 }; RR_LINE]));
        }
        table[line].0[self.index % RR_LINE] = RrEntry {
            id: self.id,
            next: first.wrapping_add(1),
        };
        first
    }
}

/// `mask` の立っているビットの番号を、小さい順に返す
#[inline]
fn set_bits(mask: &[u64]) -> impl Iterator<Item = usize> + '_ {
    mask.iter().enumerate().flat_map(|(i, &w)| {
        let mut w = w;
        std::iter::from_fn(move || {
            if w == 0 {
                return None;
            }
            let bit = w.trailing_zeros() as usize;
            w &= w - 1;
            Some(i * 64 + bit)
        })
    })
}

/// Upstream グループ（複数バックエンドのロードバランシング）
///
/// 写し（`clone`・`with_h2c` など）は、サーバの状態と回す数えを共有する
#[derive(Clone)]
pub struct UpstreamGroup {
    /// グループ名（ログ出力用）
    pub name: String,
    /// バックエンドサーバーリスト
    pub servers: Vec<UpstreamServer>,
    /// ロードバランシングアルゴリズム
    pub algorithm: LoadBalanceAlgorithm,
    /// 回す数え（`RoundRobin`・`Weighted` で、サーバが 2 つ以上のときだけ持つ）
    rr: Option<RrCounter>,
    /// 健康チェック設定（オプション）
    pub health_check: Option<HealthCheckConfig>,
    /// 上流の TLS の種類（検証する・しない・上流の mTLS の設定。F-217）
    pub tls_profile: crate::upstream_tls::TlsProfile,
    /// H2C (HTTP/2 over cleartext) を強制するかどうか
    pub use_h2c: bool,
    /// Weighted Round Robin 用の累積重みオフセット（構築時計算、O(1) 選択用）
    /// servers と同じ順序。`weighted_offsets[i]` は `servers[0..=i]` の重みの累積和。
    pub weighted_offsets: Vec<u32>,
    /// 全サーバーの重み合計（0 の場合は Weighted を使わない）
    pub total_weight: u32,
    /// Consistent Hash の仮想ノードリング（(hash, server_idx) を hash 昇順でソート）
    pub consistent_ring: Vec<(u64, usize)>,
    /// 異常検知設定（select 時に排除中サーバーを除外するために保持）
    pub outlier_detection: OutlierConfig,
}

impl UpstreamGroup {
    /// 新しい Upstream グループを作成
    pub fn new(
        name: String,
        entries: Vec<UpstreamServerEntry>,
        algorithm: LoadBalanceAlgorithm,
        health_check: Option<HealthCheckConfig>,
        tls_insecure: bool,
    ) -> Option<Self> {
        // 有効なエントリのみを (entry, server) として残す
        let pairs: Vec<(UpstreamServerEntry, UpstreamServer)> = entries
            .iter()
            .filter_map(|entry| {
                ProxyTarget::parse(&entry.url)
                    .map(|target| target.with_sni_name(entry.sni_name.clone()))
                    .map(|target| target.with_h2c(entry.use_h2c))
                    .map(|target| target.with_http2(entry.http2.unwrap_or_default()))
                    .map(|target| {
                        let server = UpstreamServer::new(target).counting_for(&algorithm);
                        (entry.clone(), server)
                    })
            })
            .collect();

        if pairs.is_empty() {
            return None;
        }

        let servers: Vec<UpstreamServer> = pairs.iter().map(|(_, s)| s.clone()).collect();

        // Weighted Round Robin 用の累積オフセットを構築
        let mut weighted_offsets = Vec::with_capacity(pairs.len());
        let mut acc: u32 = 0;
        for (entry, _) in &pairs {
            acc = acc.saturating_add(entry.weight.max(1));
            weighted_offsets.push(acc);
        }
        let total_weight = acc;

        // Consistent Hash 用の仮想ノードリングを構築
        let consistent_ring = Self::build_ring(&pairs);

        let rotates = matches!(
            algorithm,
            LoadBalanceAlgorithm::RoundRobin | LoadBalanceAlgorithm::Weighted
        );
        let rr = (rotates && servers.len() > 1).then(RrCounter::new);

        Some(Self {
            name,
            servers,
            algorithm,
            rr,
            health_check,
            tls_profile: crate::upstream_tls::TlsProfile::from_insecure(tls_insecure),
            use_h2c: false, // デフォルトでは各サーバーの設定に従う
            weighted_offsets,
            total_weight,
            consistent_ring,
            outlier_detection: OutlierConfig::default(),
        })
    }

    /// 仮想ノードリングを構築する（サーバーごとに CONSISTENT_HASH_VNODES 個の vnode）
    fn build_ring(pairs: &[(UpstreamServerEntry, UpstreamServer)]) -> Vec<(u64, usize)> {
        use xxhash_rust::xxh3::xxh3_64_with_seed;
        let mut ring: Vec<(u64, usize)> = Vec::with_capacity(pairs.len() * CONSISTENT_HASH_VNODES);
        for (idx, (_, server)) in pairs.iter().enumerate() {
            // サーバー識別子（接続先表記。TCP は host:port、UDS は unix:<path>、F-170）を
            // 基に vnode を生成。TCP では conn_addr() は host:port と 1 バイトも変わらない。
            let id = server.target.conn_addr().as_str().to_string();
            for vnode in 0..CONSISTENT_HASH_VNODES {
                let key = format!("{}#{}", id, vnode);
                let h = xxh3_64_with_seed(key.as_bytes(), CONSISTENT_HASH_SEED);
                ring.push((h, idx));
            }
        }
        ring.sort_by_key(|(h, _)| *h);
        ring
    }

    /// サーキットブレーカー・異常検知を適用したグループを返す（設定読み込み時に使用）
    pub fn with_resilience(
        mut self,
        cb_config: &CircuitBreakerConfig,
        outlier: &OutlierConfig,
    ) -> Self {
        if cb_config.enabled {
            for server in &mut self.servers {
                server.circuit_breaker =
                    Some(crate::resilience::CircuitBreaker::new(cb_config.clone()));
            }
        }
        // error_rate_window の長さを interval に合わせて再構築
        if outlier.enabled {
            for server in &mut self.servers {
                server.error_rate_window = Arc::new(std::sync::Mutex::new(
                    crate::resilience::SlidingWindow::new(std::time::Duration::from_secs(
                        outlier.interval_secs,
                    )),
                ));
            }
        }
        self.outlier_detection = outlier.clone();
        self
    }

    /// 単一サーバーからグループを作成
    pub fn single(target: ProxyTarget) -> Self {
        let algorithm = LoadBalanceAlgorithm::RoundRobin;
        let server = UpstreamServer::new(target).counting_for(&algorithm);
        Self {
            name: String::new(),
            servers: vec![server],
            algorithm,
            rr: None,
            health_check: None, // 単一サーバーでは健康チェックなし
            // 単一サーバーではデフォルトで証明書検証を有効
            tls_profile: crate::upstream_tls::TlsProfile::Verify,
            use_h2c: false,
            weighted_offsets: vec![1],
            total_weight: 1,
            consistent_ring: Vec::new(),
            outlier_detection: OutlierConfig::default(),
        }
    }

    /// H2C設定を変更したコピーを作成
    ///
    /// B-322: h2c は TLS の上流には付けない（`ProxyTarget::with_h2c` と同じ）。以前はグループ全体に付け、
    /// HTTP/2・HTTP/3 の経路が `https://` のサーバへ平文の h2c で要求（Authorization・Cookie・本文）を送っていた（F47）。
    /// サーバごとに付け、グループの印は全サーバが平文のときだけ立てる
    pub fn with_h2c(&self, use_h2c: bool) -> Self {
        let mut new_group = self.clone();
        for s in &mut new_group.servers {
            s.target = s.target.clone().with_h2c(use_h2c);
        }
        new_group.use_h2c = use_h2c && new_group.servers.iter().all(|s| !s.target.use_tls);
        new_group
    }

    /// 次のバックエンドサーバーを選択
    ///
    /// # Arguments
    /// * `client_ip` - クライアントIPアドレス（IpHash / ConsistentHash 用）
    ///
    /// # Returns
    /// 選択されたサーバーへの参照（健全なサーバーがない場合は None）
    pub fn select(&self, client_ip: &str) -> Option<&UpstreamServer> {
        self.select_with_key(client_ip, None, None)
    }

    /// リクエストヘッダから Consistent Hash キーを解決してサーバーを選択する。
    ///
    /// - `ConsistentHash { Header }` / `Cookie` のときだけ `get_header` を呼ぶ
    ///   （それ以外のアルゴリズムではヘッダ走査ゼロ — ホットパス最適化）。
    /// - 値が取れない場合は `client_ip` にフォールバックする。
    ///
    /// `get_header` はヘッダ名（小文字比較用バイト列）を受け取り、値のバイト列を返す。
    /// Cookie 名は `HashKey::Cookie` の名前で `cookie` ヘッダをパースする。
    pub fn select_with_header_fn<'a, F>(
        &'a self,
        client_ip: &str,
        get_header: F,
    ) -> Option<&'a UpstreamServer>
    where
        F: FnMut(&[u8]) -> Option<&'a [u8]>,
    {
        let index = self.select_index_with_header_fn(client_ip, get_header)?;
        self.servers.get(index)
    }

    /// [`Self::select_with_header_fn`] の、サーバの番号（`servers` の添字）を返す形。`Arc<UpstreamGroup>` と番号を持てば、
    /// 要求のタスクへサーバを写さずに渡せる（HTTP/3）
    pub(crate) fn select_index_with_header_fn<'h, F>(
        &self,
        client_ip: &str,
        mut get_header: F,
    ) -> Option<usize>
    where
        F: FnMut(&[u8]) -> Option<&'h [u8]>,
    {
        match &self.algorithm {
            LoadBalanceAlgorithm::ConsistentHash {
                hash_key: HashKey::Header(name),
            } => {
                let val = get_header(name.as_bytes()).and_then(|v| std::str::from_utf8(v).ok());
                self.select_index(client_ip, val)
            }
            LoadBalanceAlgorithm::ConsistentHash {
                hash_key: HashKey::Cookie(name),
            } => {
                let cookie_hdr = get_header(b"cookie").and_then(|v| std::str::from_utf8(v).ok());
                let val = cookie_hdr.and_then(|c| extract_cookie_value(c, name));
                self.select_index(client_ip, val)
            }
            _ => self.select_index(client_ip, None),
        }
    }

    /// ハッシュキーの値を指定してサーバーを選択する
    ///
    /// ConsistentHash で `header:` / `cookie:` を使う場合は、呼び出し側で
    /// 該当ヘッダー/Cookie の値を解決して `hash_value` に渡す。値が解決
    /// できない場合は client_ip にフォールバックする。
    pub fn select_with_key(
        &self,
        client_ip: &str,
        hash_value: Option<&str>,
        _unused: Option<()>,
    ) -> Option<&UpstreamServer> {
        let index = self.select_index(client_ip, hash_value)?;
        self.servers.get(index)
    }

    /// 選ぶサーバの番号（B-1129: 確保・ロック・ワーカー間で共有する書き込みをしない。例外は、`LeastConnections` の接続の数〈書くのは
    /// `acquire`・`release`〉と、Closed でないブレーカーのロックだけ）
    #[inline]
    fn select_index(&self, client_ip: &str, hash_value: Option<&str>) -> Option<usize> {
        match self.servers.as_slice() {
            [] => None,
            // 1 つだけなら、排除・ブレーカーが外しても、健全なら逃げ道で同じサーバになる
            [only] => only.is_healthy().then_some(0),
            servers if servers.len() <= 64 => {
                self.select_in(&mut [0u64; 1], &mut [0u64; 1], client_ip, hash_value)
            }
            _ => self.select_among_many(client_ip, hash_value),
        }
    }

    /// サーバが 64 を超えるグループの選び（印の置き場をスレッドで使い回す）
    #[inline(never)]
    fn select_among_many(&self, client_ip: &str, hash_value: Option<&str>) -> Option<usize> {
        let words = self.servers.len().div_ceil(64);
        let mut buf = MASK_SCRATCH
            .try_with(std::cell::Cell::take)
            .unwrap_or_default();
        buf.clear();
        buf.resize(words * 2, 0);
        let (usable, healthy) = buf.split_at_mut(words);
        let index = self.select_in(usable, healthy, client_ip, hash_value);
        let _ = MASK_SCRATCH.try_with(|c| c.set(buf));
        index
    }

    /// 全部のサーバの状態を 1 回ずつ読み、その写し（1 サーバ 1 ビット。`usable`・`healthy` は 0 で渡す）から選ぶ。
    ///
    /// 使えるサーバ（健全 かつ 排除していない かつ サーキットブレーカーが許す）から選び、1 つも無ければ健全なサーバから選ぶ
    /// （全滅回避）。数えてから読み直すと、間に状態が変わって範囲の外を引くので、数えと選びは同じ写しを使う。ブレーカーが
    /// 許すかは HalfOpen のプローブを使わずに見る（`would_allow`。使うのは選んだサーバへ送ると決めた経路の
    /// [`UpstreamServer::admit`] だけ。B-651: 以前はここで全部のサーバの `allow_request` を呼び、選ばれなかったサーバの
    /// プローブも使って、記録されないまま HalfOpen から出られなくした）
    #[inline(always)]
    fn select_in(
        &self,
        usable: &mut [u64],
        healthy: &mut [u64],
        client_ip: &str,
        hash_value: Option<&str>,
    ) -> Option<usize> {
        let mut now = None;
        let mut count = 0;
        for ((servers, usable), healthy) in self
            .servers
            .chunks(64)
            .zip(usable.iter_mut())
            .zip(healthy.iter_mut())
        {
            for (bit, s) in servers.iter().enumerate() {
                let up = s.is_healthy();
                let ok = s.is_usable(up, &mut now);
                *healthy |= u64::from(up) << bit;
                *usable |= u64::from(ok) << bit;
                count += usize::from(ok);
            }
        }
        let mask: &[u64] = if count > 0 {
            usable
        } else {
            count = self.healthy_count(healthy);
            healthy
        };
        if count == 0 {
            return None;
        }
        let nth = |k: usize| {
            if count == self.servers.len() {
                Some(k)
            } else {
                set_bits(mask).nth(k)
            }
        };
        match &self.algorithm {
            LoadBalanceAlgorithm::RoundRobin => nth(self.rr().next(None) % count),
            // 同じ数なら番号の小さい方
            LoadBalanceAlgorithm::LeastConnections => {
                set_bits(mask).min_by_key(|&i| self.servers[i].connections())
            }
            LoadBalanceAlgorithm::IpHash => {
                nth((Self::fnv1a(client_ip.as_bytes()) as usize) % count)
            }
            LoadBalanceAlgorithm::Weighted => {
                self.weighted_index(mask, count == self.servers.len())
            }
            LoadBalanceAlgorithm::ConsistentHash { hash_key } => {
                use xxhash_rust::xxh3::xxh3_64_with_seed;
                // ハッシュ対象の値を決定
                let key: &str = match hash_key {
                    HashKey::Ip => client_ip,
                    HashKey::Header(_) | HashKey::Cookie(_) => hash_value.unwrap_or(client_ip),
                };
                let h = xxh3_64_with_seed(key.as_bytes(), CONSISTENT_HASH_SEED);
                if self.consistent_ring.is_empty() {
                    // リング未構築（単一サーバー等）の場合はハッシュで按分
                    nth((h as usize) % count)
                } else {
                    self.consistent_index(h, mask)
                }
            }
        }
    }

    /// 使えるサーバが 1 つも無い時の、健全なサーバの数。写しにも 1 つも無ければ、もう 1 度だけ読み直す（読む間に、読み終えた
    /// サーバが健全に、まだのサーバが不健全に変わると、いつも 1 つは健全でも全部を不健全と読む）
    #[cold]
    #[inline(never)]
    fn healthy_count(&self, healthy: &mut [u64]) -> usize {
        let count = set_bits(healthy).count();
        if count > 0 {
            return count;
        }
        for (i, s) in self.servers.iter().enumerate() {
            healthy[i / 64] |= u64::from(s.is_healthy()) << (i % 64);
        }
        set_bits(healthy).count()
    }

    /// 回す数え
    #[inline]
    fn rr(&self) -> &RrCounter {
        match &self.rr {
            Some(rr) => rr,
            None => &RR_SHARED,
        }
    }

    /// FNV-1a ハッシュ（IpHash 用）
    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash: u64 = 14695981039346656037;
        for &byte in bytes {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(1099511628211);
        }
        hash
    }

    /// Weighted Round Robin 選択（`mask` のサーバの重みで按分。`all` = 全部のサーバが候補）
    #[inline]
    fn weighted_index(&self, mask: &[u64], all: bool) -> Option<usize> {
        let count = self.rr().next(Some(self.total_weight)) as u32;
        if all && self.weighted_offsets.len() == self.servers.len() {
            // 構築時の累積和がそのまま使える
            let pos = count % self.weighted_offsets.last().copied()?.max(1);
            return Some(self.weighted_offsets.partition_point(|&end| end <= pos));
        }
        // 重みは 1 以上なので、候補が 1 つでも在れば合計は 0 にならない
        let total = set_bits(mask).fold(0u32, |sum, i| sum.saturating_add(self.weight_of(i)));
        let pos = count % total.max(1);
        let mut end = 0u32;
        set_bits(mask).find(|&i| {
            end = end.saturating_add(self.weight_of(i));
            end > pos
        })
    }

    /// 元インデックスのサーバーの重みを取得
    fn weight_of(&self, orig_idx: usize) -> u32 {
        let prev = if orig_idx == 0 {
            0
        } else {
            self.weighted_offsets
                .get(orig_idx - 1)
                .copied()
                .unwrap_or(0)
        };
        let cur = self
            .weighted_offsets
            .get(orig_idx)
            .copied()
            .unwrap_or(prev + 1);
        cur.saturating_sub(prev).max(1)
    }

    /// Consistent Hash 選択（リング上の二分探索）: ハッシュ `h` 以上の最初の仮想ノードから一周し、`mask` に在る最初のサーバ
    #[inline]
    fn consistent_index(&self, h: u64, mask: &[u64]) -> Option<usize> {
        let start = self.consistent_ring.partition_point(|(vh, _)| *vh < h);
        let (before, after) = self.consistent_ring.split_at(start);
        after
            .iter()
            .chain(before)
            .map(|&(_, i)| i)
            .find(|&i| mask.get(i / 64).is_some_and(|w| (w >> (i % 64)) & 1 == 1))
            .or_else(|| set_bits(mask).next())
    }

    /// 指定インデックスのサーバーのリクエスト結果を記録（F-06）
    pub fn record_outcome(&self, server_idx: usize, success: bool, latency_ms: u64) {
        if let Some(server) = self.servers.get(server_idx) {
            server.record_outcome(success, latency_ms, Some(&self.outlier_detection));
        }
    }

    /// `server` の結果を記録する必要があるか（サーキットブレーカーか外れ値の排除が有効）。
    #[inline]
    pub fn records_outcomes(&self, server: &UpstreamServer) -> bool {
        server.circuit_breaker.is_some() || self.outlier_detection.enabled
    }

    /// 上流の 1 要求の結果をサーキットブレーカー・外れ値の排除へ記録する（HTTP/1.1・HTTP/2・HTTP/3 で共有。B-272）。
    ///
    /// `server` は `select*` が返したこのグループのサーバ（またはそのクローン）。`start` は使わない（公開の形を保つための
    /// 引数。製品の経路は、開始の時刻を読まない `record_result` を呼ぶ）。
    /// どちらも設定していないグループは分岐だけで抜ける（要求ごとの経路に費用を足さない）。
    pub fn record_request(
        &self,
        server: &UpstreamServer,
        _start: std::time::Instant,
        success: bool,
    ) {
        self.record_result(server, success);
    }

    /// [`Self::record_request`] の中身
    pub(crate) fn record_result(&self, server: &UpstreamServer, success: bool) {
        if !self.records_outcomes(server) {
            return;
        }
        // メトリクスは状態が変わったときだけ更新する（ラベルの引き当てを要求ごとにしない）
        // B-1129: 期限の過ぎた排除は、選ぶ道では書き戻さない。ここで片付けて、ゲージを 0 に戻す（以前は選ぶ道が黙って消し、
        // 排除が解けてもゲージが 1 のまま残った）
        let _ejection_ended = server.clear_expired_ejection();
        #[cfg(feature = "metrics")]
        let before = (
            server.circuit_breaker.as_ref().map(|cb| {
                (
                    cb.state_code(),
                    cb.stats()
                        .open_count
                        .load(std::sync::atomic::Ordering::Relaxed),
                )
            }),
            server.is_ejected(),
        );
        // 状態は Arc で共有しているので、`select*` の返したサーバのクローン（HTTP/3 のタスク）でもよい
        server.record_outcome(success, 0, Some(&self.outlier_detection));
        #[cfg(feature = "metrics")]
        {
            if let (Some(cb), Some((state_before, opened_before))) =
                (&server.circuit_breaker, before.0)
            {
                if cb.state_code() != state_before {
                    // B-278: ゲージはグループに 1 系列なので、サーバごとの状態をまとめて出す
                    // （どれかが Open なら 1、どれかが HalfOpen なら 2、ほかは 0）。最後に記録したサーバの
                    // 状態で上書きすると、健全なサーバの成功で Open が消えていた
                    crate::metrics::set_circuit_breaker_state(
                        &self.name,
                        self.circuit_state_code(),
                    );
                }
                // B-273: Open へ移った回数（`veil_circuit_breaker_open_total`）
                let opened = cb
                    .stats()
                    .open_count
                    .load(std::sync::atomic::Ordering::Relaxed);
                for _ in opened_before..opened {
                    crate::metrics::record_circuit_breaker_open(&self.name);
                }
            }
            let ejected = server.is_ejected();
            if _ejection_ended || ejected != before.1 {
                // F-170: 接続先表記（conn_addr）で識別する。TCP は従来と不変。
                // B-278: 排除が解けたら 0 に戻す（以前は 1 のまま残った）
                let addr = server.target.conn_addr();
                crate::metrics::set_outlier_ejected(&self.name, addr.as_str(), ejected);
                // 0 を書く前に、ほかのワーカーが排除し直して 1 を書いていることがある（その 1 を 0 で消す）。書いた後に
                // 読み直す（書きと読みが入れ替わらないように区切る）。状態が変わった時だけの道
                if !ejected {
                    std::sync::atomic::fence(Ordering::SeqCst);
                    if server.is_ejected() {
                        crate::metrics::set_outlier_ejected(&self.name, addr.as_str(), true);
                    }
                }
            }
        }
    }

    /// [`UpstreamServer::admit`] した要求が結果を記録しないで終わった（クライアントが去った・要求の本文がクライアントの側で
    /// 終わった。上流の成否ではない）。HalfOpen のサーキットブレーカーのプローブを返す（B-651: 以前は返さず、許したプローブが
    /// 全部そう終わると、そのサーバは HalfOpen のまま二度と選ばれなかった）。まれな経路だけが呼ぶ
    #[cold]
    #[inline(never)]
    pub fn record_unfinished(&self, server: &UpstreamServer) {
        if let Some(cb) = &server.circuit_breaker {
            cb.release_probe();
        }
    }

    /// サーキットブレーカーのあるグループの状態ゲージを今の値で出す（設定のロード・リロードでメトリクスを
    /// 有効にした直後に呼ぶ）。
    // B-289: ゲージは状態が変わったときだけ更新するので、一度も変わらないと系列が無いままだった
    #[cfg(feature = "metrics")]
    pub fn export_circuit_state(&self) {
        if self.servers.iter().any(|s| s.circuit_breaker.is_some()) {
            crate::metrics::set_circuit_breaker_state(&self.name, self.circuit_state_code());
        }
    }

    /// グループのサーキットブレーカーの状態（どれかが Open なら 1、どれかが HalfOpen なら 2、ほかは 0）
    #[cfg(feature = "metrics")]
    fn circuit_state_code(&self) -> u64 {
        let mut code = 0;
        for cb in self
            .servers
            .iter()
            .filter_map(|s| s.circuit_breaker.as_ref())
        {
            match cb.state_code() {
                1 => return 1,
                2 => code = 2,
                _ => {}
            }
        }
        code
    }

    /// サーバー数を取得
    pub fn len(&self) -> usize {
        self.servers.len()
    }

    /// サーバーが空かどうか
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// 上流の TLS の種類（接続の作り方とプールの鍵。F-217）
    pub fn tls_profile(&self) -> crate::upstream_tls::TlsProfile {
        self.tls_profile
    }

    /// 上流の mTLS の設定を使う（F-217。`tls_insecure` より優先）
    pub fn with_tls_client(mut self, c: &'static crate::upstream_tls::UpstreamTlsClient) -> Self {
        self.tls_profile = crate::upstream_tls::TlsProfile::Custom(c);
        self
    }

    /// H2C (HTTP/2 over cleartext) を強制するかどうかを取得
    pub fn use_h2c(&self) -> bool {
        self.use_h2c
    }

    /// どのサーバが選ばれても HTTP/2（h2c、または ALPN で h2 を試す HTTPS）で中継するか。
    ///
    /// B-481: 上流を選ぶ前に経路を決めるための判定（HTTP/2 の下見・HTTP/3 の分類）。選ぶとラウンドロビン・重み付けの
    /// カウンタが進み、本番の選択と合わせて 1 要求で 2 つ進んでいた。サーバの数だけ見る（設定のロード後は変わらない）
    pub fn all_servers_h2(&self) -> bool {
        self.use_h2c
            || self
                .servers
                .iter()
                .all(|s| s.target.use_h2c || s.target.h2_over_tls())
    }
}

#[cfg(test)]
mod selection_tests;

#[cfg(test)]
mod b806_tests {
    /// B-806: ヘルスチェックの状態の変化のログは、ホスト名の利用者名を伏せて 1 行
    #[test]
    fn b806_health_change_text_masks_and_escapes_the_host() {
        assert_eq!(
            super::health_change_text("veil-b806-token@h\nFAKE", 80, false),
            "Upstream ***@h\\nFAKE:80 is now unhealthy"
        );
        assert_eq!(
            super::health_change_text("db", 1, true),
            "Upstream db:1 is now healthy"
        );
    }
}

#[cfg(test)]
mod h2c_tests {
    use super::*;

    /// B-322: h2c は TLS の上流に付けない（グループの印も立てない）
    #[test]
    fn with_h2c_never_overrides_tls() {
        let tls = UpstreamGroup::single(ProxyTarget::parse("https://a.example:443").unwrap())
            .with_h2c(true);
        assert!(!tls.use_h2c());
        assert!(!tls.servers[0].target.use_h2c);
        let plain = UpstreamGroup::single(ProxyTarget::parse("http://a.example:80").unwrap())
            .with_h2c(true);
        assert!(plain.use_h2c());
        assert!(plain.servers[0].target.use_h2c);
    }

    fn entry(url: &str) -> UpstreamServerEntry {
        UpstreamServerEntry {
            url: url.to_string(),
            sni_name: None,
            use_h2c: false,
            http2: None,
            weight: 1,
        }
    }

    /// B-481: 選ばずに「どのサーバでも HTTP/2 で中継するか」を答える（選ぶとラウンドロビンのカウンタが進む）
    #[test]
    fn all_servers_h2_without_advancing_round_robin() {
        let g = |urls: &[&str]| {
            UpstreamGroup::new(
                "g".into(),
                urls.iter().map(|u| entry(u)).collect(),
                LoadBalanceAlgorithm::RoundRobin,
                None,
                false,
            )
            .unwrap()
        };
        // HTTPS は ALPN で h2 を試す（既定の `http2 = "auto"`）
        assert!(g(&["https://a.example:443", "https://b.example:443"]).all_servers_h2());
        // 平文は h2c を付けたときだけ
        let plain = g(&["http://a.example:80", "http://b.example:80"]);
        assert!(!plain.all_servers_h2());
        assert!(plain.with_h2c(true).all_servers_h2());
        // 混在（平文の HTTP/1.1 と HTTPS）は HTTP/2 と言えない
        let mixed = g(&["http://a.example:80", "https://b.example:443"]);
        assert!(!mixed.all_servers_h2());
        assert_eq!(mixed.select("x").unwrap().host(), "a.example");
    }
}
