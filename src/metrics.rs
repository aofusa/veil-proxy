// ====================
// Prometheusメトリクス
// ====================
//
// リクエスト数、レイテンシ、エラー率などを計測し、
// Prometheusフォーマットでエクスポートします。
//
// メトリクスエンドポイント: /__metrics (設定で変更可能)
//
// ## 計測対象
//
// - http_requests_total: リクエスト総数（method, status, hostラベル付き）
// - http_request_duration_seconds: リクエスト処理時間のヒストグラム
// - http_request_size_bytes: リクエストボディサイズのヒストグラム
// - http_response_size_bytes: レスポンスボディサイズのヒストグラム
// - http_active_connections: アクティブな接続数（ホスト別）
// - http_upstream_health: アップストリームの健康状態
// - http3_active_connections: HTTP/3 (QUIC) アクティブ接続数（F-99）
// - http3_active_streams: HTTP/3 アクティブリクエストストリーム数（F-99）
//
// metrics feature が無効の場合、全公開 API はノーオップスタブとして提供されます。
//
// ====================

use std::sync::atomic::{AtomicBool, Ordering};

// ====================
// ランタイム有効/無効トグル（F-09）
// ====================
//
// compile-time の `metrics` feature とは独立した実行時スイッチ。
// `[metrics] enabled = false` の場合、エンドポイントは 404 を返し、
// record_* 関数はノーオップになる。
static METRICS_RUNTIME_ENABLED: AtomicBool = AtomicBool::new(true);

/// メトリクスのランタイム有効状態を設定する（設定読み込み時に呼ぶ）
#[inline]
pub fn set_metrics_runtime_enabled(enabled: bool) {
    #[cfg(all(test, feature = "metrics", feature = "wasm"))]
    ENABLED_ON_THIS_THREAD.with(|on| on.set(false));
    METRICS_RUNTIME_ENABLED.store(enabled, Ordering::Relaxed);
}

/// メトリクスがランタイムで有効かどうか
#[inline]
pub fn metrics_runtime_enabled() -> bool {
    #[cfg(all(test, feature = "metrics", feature = "wasm"))]
    if ENABLED_ON_THIS_THREAD.with(std::cell::Cell::get) {
        return true;
    }
    METRICS_RUNTIME_ENABLED.load(Ordering::Relaxed)
}

#[cfg(all(test, feature = "metrics", feature = "wasm"))]
thread_local! {
    static ENABLED_ON_THIS_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// テスト用: このスレッドでは、次の [`set_metrics_runtime_enabled`] まで有効とみなす（並んで走る設定の読み込みの試験が、
/// プロセス全体のスイッチを切っても、数えを見る試験が偽に落ちない）
#[cfg(all(test, feature = "metrics", feature = "wasm"))]
pub(crate) fn enable_metrics_on_this_thread() {
    ENABLED_ON_THIS_THREAD.with(|on| on.set(true));
}

// ====================
// Prometheus 実装（metrics feature 有効時）
// ====================
#[cfg(feature = "metrics")]
use once_cell::sync::Lazy;

#[cfg(feature = "metrics")]
use prometheus::{
    CounterVec, Encoder, Histogram, HistogramOpts, HistogramVec, IntGaugeVec, Opts, Registry,
    TextEncoder,
};

// ====================
// ラベルの値を有限にする（B-158）
// ====================
//
// クライアントが決められる値（Host ヘッダ・メソッド・gRPC のパス）をそのままラベルにすると、でたらめな値を
// 送るだけで系列が際限なく増える（系列は消えないので、プロセスのメモリと /__metrics の応答が増え続ける。
// 実測で Host 5000 種類で応答 10.8MB・RSS +35MB）。host は設定のルートの host 条件（パターンそのもの。
// `*.example.com` に当たった Host は `*.example.com`）だけ、メソッドは標準のものだけ、gRPC のメソッドは
// 上流が UNIMPLEMENTED 以外を返したものを上限つきでラベルにし、ほかは `other` にまとめる。

/// どの値にも当たらないもののラベル
#[cfg(feature = "metrics")]
pub(crate) const OTHER_LABEL: &str = "other";

/// gRPC のメソッドのラベルの種類の上限（超えた分は `other`）
#[cfg(all(feature = "metrics", feature = "grpc"))]
const MAX_GRPC_METHOD_LABELS: usize = 1024;

/// 設定のルートの host 条件から作る host ラベルの表（設定のロード・リロードで作り直す）
#[cfg(feature = "metrics")]
#[derive(Default)]
pub(crate) struct HostLabels {
    /// 完全一致（小文字）→ ラベル
    exact: std::collections::HashMap<Box<str>, std::sync::Arc<str>>,
    /// `*.example.com` → (`example.com`, ラベル `*.example.com`)
    suffix: Vec<(Box<str>, std::sync::Arc<str>)>,
    /// `api.*` → (`api`, ラベル `api.*`)
    prefix: Vec<(Box<str>, std::sync::Arc<str>)>,
}

#[cfg(feature = "metrics")]
impl HostLabels {
    /// ルートの host 条件から作る（分類は `routing::HostRouter::add_route` と同じ）
    pub(crate) fn from_routes(routes: &[crate::config::Route]) -> Self {
        let mut t = Self::default();
        for route in routes {
            let Some(pattern) = route.conditions.host.as_deref() else {
                continue;
            };
            let lower = pattern.to_ascii_lowercase();
            if let Some(suffix) = lower.strip_prefix("*.") {
                if !t.suffix.iter().any(|(s, _)| &**s == suffix) {
                    t.suffix.push((suffix.into(), lower.as_str().into()));
                }
            } else if let Some(prefix) = lower.strip_suffix(".*") {
                if !t.prefix.iter().any(|(p, _)| &**p == prefix) {
                    t.prefix.push((prefix.into(), lower.as_str().into()));
                }
            } else {
                let label: std::sync::Arc<str> = lower.as_str().into();
                t.exact.entry(lower.into_boxed_str()).or_insert(label);
            }
        }
        t
    }

    /// 要求の Host（ポート付きでもよい）に当たるラベル。当たらなければ None（ホットパス: アロケーションしない）
    pub(crate) fn lookup(&self, host: &str) -> Option<&std::sync::Arc<str>> {
        // ポートを外す（`routing::HostRouter::get_candidates` と同じく最初の ':' まで）
        let host = host.split(':').next().unwrap_or(host);
        // DNS 名は 253 文字まで。それより長いものはどの条件にも当たらない
        let mut buf = [0u8; 253];
        let lower = buf.get_mut(..host.len())?;
        lower.copy_from_slice(host.as_bytes());
        lower.make_ascii_lowercase();
        // ASCII の小文字化は UTF-8 の妥当性を変えない
        let lower = std::str::from_utf8(lower).ok()?;
        if let Some(l) = self.exact.get(lower) {
            return Some(l);
        }
        // `routing::HostRouter` と同じく localhost と 127.0.0.1 は同じものとして扱う
        let alt = match lower {
            "localhost" => Some("127.0.0.1"),
            "127.0.0.1" => Some("localhost"),
            _ => None,
        };
        if let Some(l) = alt.and_then(|a| self.exact.get(a)) {
            return Some(l);
        }
        for (suffix, l) in &self.suffix {
            if let Some(sub) = lower
                .strip_suffix(&**suffix)
                .and_then(|s| s.strip_suffix('.'))
            {
                if !sub.contains('.') {
                    return Some(l);
                }
            }
        }
        for (prefix, l) in &self.prefix {
            if lower
                .strip_prefix(&**prefix)
                .is_some_and(|rest| rest.starts_with('.'))
            {
                return Some(l);
            }
        }
        None
    }

    /// 要求の Host のラベル（当たらなければ `other`）
    pub(crate) fn label<'a>(&'a self, host: &str) -> &'a str {
        self.lookup(host).map(|l| &**l).unwrap_or(OTHER_LABEL)
    }
}

#[cfg(feature = "metrics")]
static HOST_LABELS: Lazy<arc_swap::ArcSwap<HostLabels>> =
    Lazy::new(|| arc_swap::ArcSwap::from_pointee(HostLabels::default()));

#[cfg(feature = "metrics")]
static OTHER_LABEL_ARC: Lazy<std::sync::Arc<str>> = Lazy::new(|| OTHER_LABEL.into());

/// 設定のルートの host 条件を host ラベルの表に反映する（設定のロード・リロードで呼ぶ）
pub(crate) fn set_host_labels(_routes: &[crate::config::Route]) {
    #[cfg(feature = "metrics")]
    HOST_LABELS.store(std::sync::Arc::new(HostLabels::from_routes(_routes)));
}

/// HTTP のメソッドのラベル（RFC 9110 §9 と PATCH 以外は `OTHER`）
#[cfg(feature = "metrics")]
fn method_label(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "PATCH" => "PATCH",
        _ => "OTHER",
    }
}

/// gRPC の状態コードのラベル（0〜16 以外は `other`。値は上流が決める）
#[cfg(all(feature = "metrics", feature = "grpc"))]
fn grpc_status_label(code: &str) -> &str {
    match code.parse::<u8>() {
        Ok(0..=16) => code,
        _ => OTHER_LABEL,
    }
}

#[cfg(all(feature = "metrics", feature = "grpc"))]
static GRPC_METHOD_LABELS: Lazy<std::sync::RwLock<std::collections::HashSet<Box<str>>>> =
    Lazy::new(|| std::sync::RwLock::new(std::collections::HashSet::new()));

/// gRPC のメソッド（`/package.Service/Method`）のラベルで `f` を呼ぶ。
///
/// UNIMPLEMENTED（12）は上流に無いメソッドなので、パスがでたらめでも返る。これはラベルにしない。
/// 残りも形が `/<service>/<method>` でないもの・上限（[`MAX_GRPC_METHOD_LABELS`]）を超えた新しいものは `other`。
#[cfg(all(feature = "metrics", feature = "grpc"))]
fn with_grpc_method_label(path: &str, status: &str, f: impl FnOnce(&str)) {
    let well_formed = path.len() <= 256
        && path
            .strip_prefix('/')
            .and_then(|p| p.split_once('/'))
            .is_some_and(|(svc, m)| {
                !svc.is_empty()
                    && !m.is_empty()
                    && !m.contains('/')
                    && path.bytes().all(|b| b.is_ascii_graphic())
            });
    if status == "12" || !well_formed {
        return f(OTHER_LABEL);
    }
    {
        let known = GRPC_METHOD_LABELS.read().unwrap_or_else(|e| e.into_inner());
        if known.contains(path) {
            return f(path);
        }
        if known.len() >= MAX_GRPC_METHOD_LABELS {
            return f(OTHER_LABEL);
        }
    }
    let mut known = GRPC_METHOD_LABELS
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if known.contains(path) || known.len() < MAX_GRPC_METHOD_LABELS {
        known.insert(path.into());
        drop(known);
        f(path)
    } else {
        drop(known);
        f(OTHER_LABEL)
    }
}

#[cfg(feature = "metrics")]
/// Prometheusメトリクスレジストリ（グローバル）
pub(crate) static METRICS_REGISTRY: Lazy<Registry> = Lazy::new(Registry::new);

#[cfg(feature = "metrics")]
/// HTTPリクエスト総数カウンター（method, status, host ラベル付き）
pub(crate) static HTTP_REQUESTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts =
        Opts::new("http_requests_total", "Total number of HTTP requests").namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["method", "status", "host"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// HTTPリクエスト処理時間ヒストグラム（method, host ラベル付き）
pub(crate) static HTTP_REQUEST_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    let opts = HistogramOpts::new(
        "http_request_duration_seconds",
        "HTTP request duration in seconds",
    )
    .namespace("veil_proxy")
    .buckets(vec![
        0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ]);
    let histogram = HistogramVec::new(opts, &["method", "host"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(histogram.clone()))
        .unwrap();
    histogram
});

#[cfg(feature = "metrics")]
/// HTTPリクエストボディサイズヒストグラム
pub(crate) static HTTP_REQUEST_SIZE_BYTES: Lazy<Histogram> = Lazy::new(|| {
    let opts = HistogramOpts::new("http_request_size_bytes", "HTTP request body size in bytes")
        .namespace("veil_proxy")
        .buckets(vec![
            100.0, 1000.0, 10000.0, 100000.0, 1000000.0, 10000000.0,
        ]);
    let histogram = Histogram::with_opts(opts).unwrap();
    METRICS_REGISTRY
        .register(Box::new(histogram.clone()))
        .unwrap();
    histogram
});

#[cfg(feature = "metrics")]
/// HTTPレスポンスボディサイズヒストグラム
pub(crate) static HTTP_RESPONSE_SIZE_BYTES: Lazy<Histogram> = Lazy::new(|| {
    let opts = HistogramOpts::new(
        "http_response_size_bytes",
        "HTTP response body size in bytes",
    )
    .namespace("veil_proxy")
    .buckets(vec![
        100.0,
        1000.0,
        10000.0,
        100000.0,
        1000000.0,
        10000000.0,
        100000000.0,
    ]);
    let histogram = Histogram::with_opts(opts).unwrap();
    METRICS_REGISTRY
        .register(Box::new(histogram.clone()))
        .unwrap();
    histogram
});

#[cfg(feature = "metrics")]
/// アクティブ接続数ゲージ（ホスト別）
pub(crate) static HTTP_ACTIVE_CONNECTIONS: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "http_active_connections",
        "Number of active HTTP connections",
    )
    .namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["host"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// アクティブ接続メトリクスの自動管理（Dropトレイトで自動デクリメント）
pub(crate) struct ActiveConnectionMetric {
    #[cfg(feature = "metrics")]
    host_name: Option<std::sync::Arc<str>>,
    #[cfg(feature = "metrics")]
    enabled: bool,
}

impl ActiveConnectionMetric {
    pub(crate) fn new(_enabled: bool) -> Self {
        Self {
            #[cfg(feature = "metrics")]
            host_name: None,
            #[cfg(feature = "metrics")]
            enabled: _enabled,
        }
    }

    /// `set_host` がまだラベルを必要としているか（接続の最初の要求だけ。呼び出し側が毎回ホスト名を検査しないように）
    #[inline]
    pub(crate) fn wants_host(&self) -> bool {
        #[cfg(feature = "metrics")]
        {
            self.enabled && self.host_name.is_none()
        }
        #[cfg(not(feature = "metrics"))]
        {
            false
        }
    }

    pub(crate) fn set_host(&mut self, _host: &str) {
        #[cfg(feature = "metrics")]
        if self.enabled && self.host_name.is_none() {
            // ラベルは設定の host 条件か `other`（B-158）。表の Arc を持つので接続ごとの確保はしない
            let label = HOST_LABELS
                .load()
                .lookup(_host)
                .cloned()
                .unwrap_or_else(|| OTHER_LABEL_ARC.clone());
            HTTP_ACTIVE_CONNECTIONS.with_label_values(&[&*label]).inc();
            self.host_name = Some(label);
        }
    }
}

impl Drop for ActiveConnectionMetric {
    fn drop(&mut self) {
        #[cfg(feature = "metrics")]
        if self.enabled {
            if let Some(ref host) = self.host_name {
                HTTP_ACTIVE_CONNECTIONS.with_label_values(&[&**host]).dec();
            }
        }
    }
}

/// 接続カウンターの自動管理（Dropトレイトで自動デクリメント）
///
/// パニック発生時もDropが呼ばれるため、接続カウンターの整合性が保証されます。
/// これにより、`max_concurrent_connections`制限が正しく機能し続けます。
pub(crate) struct ConnectionGuard;

impl ConnectionGuard {
    /// 新しいガードを作成し、接続カウンターをインクリメント
    pub(crate) fn new() -> Self {
        crate::CURRENT_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        crate::CURRENT_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

// ====================
// HTTP/3 接続・ストリームゲージ（F-99）
// ====================
//
// ホットパス規則: ラベル無し IntGauge の inc/dec のみ（アロケーション無し）。
// `http3` feature 無効時はシンボル自体を出さない（default / no-default の dead_code 回避）。
// metrics 無効時・ランタイム無効時は完全ノーオップ。

#[cfg(all(feature = "metrics", feature = "http3"))]
/// HTTP/3 (QUIC) アクティブ接続数
pub(crate) static HTTP3_ACTIVE_CONNECTIONS: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "http3_active_connections",
        "Number of active HTTP/3 (QUIC) connections",
    )
    .namespace("veil_proxy");
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "metrics", feature = "http3"))]
/// HTTP/3 アクティブリクエストストリーム数
pub(crate) static HTTP3_ACTIVE_STREAMS: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "http3_active_streams",
        "Number of active HTTP/3 request streams",
    )
    .namespace("veil_proxy");
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

// 接続を集約しているワーカーの数（リスナーごと。F-303）。変わったときだけ書く（要求の経路には載らない）。
// 集約は Linux の TCP リスナーだけなので、記録する関数ごと Linux に限る（B-363）
#[cfg(all(feature = "metrics", target_os = "linux"))]
static ACTIVE_WORKERS: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "active_workers",
        "Number of workers receiving new connections on each listener",
    )
    .namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["listener"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// リスナーの新しい接続を受けるワーカーの数を記録する（F-303）
#[cfg(target_os = "linux")]
#[cfg_attr(not(feature = "metrics"), allow(unused_variables))]
pub(crate) fn set_active_workers(listener: &str, n: usize) {
    #[cfg(feature = "metrics")]
    ACTIVE_WORKERS.with_label_values(&[listener]).set(n as i64);
}

// ====================
// アロケーション計測ゲージ（F-165 Phase 1、`alloc-stats` feature）
// ====================
//
// `src/alloc_stats.rs::snapshot()` の値をスクレイプ直前に反映するだけの
// ゲージ。バックグラウンドスレッドでポーリングはしない
// （`encode_prometheus_metrics()` 内で都度 `set()` する）。
// メトリクス名はプロジェクト既定の `veil_proxy_` namespace を使わず、
// F-165 の設計どおり `veil_alloc_*` を直接指定する。

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// アロケーション（`alloc` + `alloc_zeroed`）呼び出し累計回数
pub(crate) static ALLOC_STATS_ALLOCS_TOTAL: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_allocs_total",
        "Cumulative number of heap allocation calls observed by CountingAllocator",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// 解放（`dealloc`）呼び出し累計回数
pub(crate) static ALLOC_STATS_DEALLOCS_TOTAL: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_deallocs_total",
        "Cumulative number of heap deallocation calls observed by CountingAllocator",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// 再確保（`realloc`）呼び出し累計回数
pub(crate) static ALLOC_STATS_REALLOCS_TOTAL: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_reallocs_total",
        "Cumulative number of heap reallocation calls observed by CountingAllocator",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// 確保した合計バイト数
pub(crate) static ALLOC_STATS_BYTES_TOTAL: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_bytes_total",
        "Cumulative number of bytes requested via heap allocation calls",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// 生存しているバイト数（確保 − 解放。F-185 のリーク試験で使う）
pub(crate) static ALLOC_STATS_LIVE_BYTES: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_live_bytes",
        "Bytes currently allocated (allocated minus freed) observed by CountingAllocator",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
/// 生存しているアロケーションの数（allocs − deallocs）
pub(crate) static ALLOC_STATS_LIVE_ALLOCS: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_alloc_live_allocs",
        "Number of live heap allocations (allocs minus deallocs) observed by CountingAllocator",
    );
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// アロケーション計測ゲージへ最新のスナップショットを反映する。
///
/// スクレイプ直前（`encode_prometheus_metrics()`）にのみ呼び出し、常時ポーリング
/// する背景スレッドは持たない。
#[cfg(all(feature = "alloc-stats", feature = "metrics"))]
#[inline]
fn refresh_alloc_stats_gauges() {
    let snap = crate::alloc_stats::snapshot();
    ALLOC_STATS_ALLOCS_TOTAL.set(snap.allocs as i64);
    ALLOC_STATS_DEALLOCS_TOTAL.set(snap.deallocs as i64);
    ALLOC_STATS_REALLOCS_TOTAL.set(snap.reallocs as i64);
    ALLOC_STATS_BYTES_TOTAL.set(snap.alloc_bytes as i64);
    ALLOC_STATS_LIVE_BYTES.set(snap.live_bytes());
    ALLOC_STATS_LIVE_ALLOCS.set(snap.live_allocs());
}

// ====================
// io_uring の状態（F-280）
// ====================

#[cfg(all(veil_rt_uring, feature = "metrics"))]
/// CQ が溢れた回数。0 以外ならリングの大きさが負荷に対して小さい（完了は失われないが余分な syscall が増える）
static URING_CQ_OVERFLOW_TOTAL: Lazy<prometheus::IntCounter> = Lazy::new(|| {
    let counter = prometheus::IntCounter::with_opts(
        Opts::new(
            "uring_cq_overflow_total",
            "Number of times an io_uring completion queue overflowed",
        )
        .namespace("veil"),
    )
    .unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// スクレイプ直前に実行器のカウンタを反映する
#[cfg(all(veil_rt_uring, feature = "metrics"))]
fn refresh_uring_counters() {
    let now =
        crate::runtime::executor::CQ_OVERFLOW_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
    let c = &*URING_CQ_OVERFLOW_TOTAL;
    c.inc_by(now.saturating_sub(c.get()));
}

// ====================
// VDS の状態（F-211）
// ====================
//
// VDS の専用スレッドが接続・適用・拒否のたびに更新する（データプレーンからは触らない）。
// `[vds] enabled = true` で起動したときだけ登録される（最初の `vds_set_connected` で生成）。

#[cfg(all(feature = "metrics", feature = "vds"))]
/// 制御プレーンにつながっているか（1 / 0）。
static VDS_CONNECTED: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "vds_connected",
        "Whether VDS is connected to a control plane (1) or not (0)",
    )
    .namespace("veil_proxy");
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "metrics", feature = "vds"))]
/// 適用中のスナップショットの版（値は常に 1、`version_info` ラベルが版）。
static VDS_APPLIED_INFO: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "vds_applied_info",
        "The VDS snapshot version currently applied (always 1)",
    )
    .namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["version_info"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(feature = "metrics", feature = "vds"))]
/// 受け取ったスナップショットの数（`result` = applied / rejected）。
static VDS_UPDATES_TOTAL: Lazy<prometheus::IntCounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "vds_updates_total",
        "VDS snapshots received, by result (applied, rejected)",
    )
    .namespace("veil_proxy");
    let counter = prometheus::IntCounterVec::new(opts, &["result"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(all(feature = "metrics", feature = "vds"))]
/// 最後にスナップショットを適用・拒否した時刻（UNIX 秒）。
static VDS_LAST_UPDATE_TIMESTAMP: Lazy<prometheus::IntGauge> = Lazy::new(|| {
    let opts = Opts::new(
        "vds_last_update_timestamp_seconds",
        "Unix time of the last VDS snapshot applied or rejected",
    )
    .namespace("veil_proxy");
    let gauge = prometheus::IntGauge::with_opts(opts).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// VDS の接続状態（VDS のスレッドから。初回の呼び出しで VDS のメトリクスを全部登録する）。
#[cfg(all(feature = "metrics", feature = "vds"))]
pub(crate) fn vds_set_connected(connected: bool) {
    VDS_CONNECTED.set(connected as i64);
    Lazy::force(&VDS_APPLIED_INFO);
    let _ = VDS_UPDATES_TOTAL.with_label_values(&["applied"]);
    let _ = VDS_UPDATES_TOTAL.with_label_values(&["rejected"]);
    Lazy::force(&VDS_LAST_UPDATE_TIMESTAMP);
}

/// スナップショットを適用した（`Some(版)`）・拒否した（`None`）。
#[cfg(all(feature = "metrics", feature = "vds"))]
pub(crate) fn vds_record_update(applied_version: Option<&str>, unix_secs: u64) {
    match applied_version {
        Some(v) => {
            VDS_APPLIED_INFO.reset();
            VDS_APPLIED_INFO.with_label_values(&[v]).set(1);
            VDS_UPDATES_TOTAL.with_label_values(&["applied"]).inc();
        }
        None => VDS_UPDATES_TOTAL.with_label_values(&["rejected"]).inc(),
    }
    VDS_LAST_UPDATE_TIMESTAMP.set(unix_secs as i64);
}

// ====================
// veil-alloc の状態（F-183、`veil-alloc` feature）
// ====================
//
// `veil_alloc::stats()`（遅いパスで更新するアトミックの近似値）をスクレイプ直前に反映する。
// RSS の内訳（使用中 / purge 待ち / huge）を運用で追えるようにする。

#[cfg(all(veil_alloc_active, feature = "metrics"))]
/// veil-alloc のメモリ量（バイト）。`state` = active（スパン使用中）/ dirty（purge 待ち）/
/// huge（OS 直接）/ purged_total（purge した累計）
pub(crate) static VEIL_ALLOCATOR_BYTES: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_allocator_bytes",
        "veil-alloc memory by state (active, dirty, huge, purged_total)",
    );
    let gauge = IntGaugeVec::new(opts, &["state"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(veil_alloc_active, feature = "metrics"))]
/// veil-alloc の構造の個数。`kind` = segments（マップ中の 4MiB セグメント）/
/// cached_segments / heaps / abandoned_heaps / remote_frees_total
pub(crate) static VEIL_ALLOCATOR_COUNT: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "veil_allocator_count",
        "veil-alloc structure counts (segments, cached_segments, heaps, abandoned_heaps, remote_frees_total)",
    );
    let gauge = IntGaugeVec::new(opts, &["kind"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(all(veil_alloc_active, feature = "metrics"))]
fn refresh_veil_allocator_gauges() {
    let s = crate::veil_alloc::stats();
    let b = &*VEIL_ALLOCATOR_BYTES;
    b.with_label_values(&["active"]).set(s.active_bytes as i64);
    b.with_label_values(&["dirty"]).set(s.dirty_bytes as i64);
    b.with_label_values(&["huge"]).set(s.huge_bytes as i64);
    b.with_label_values(&["purged_total"])
        .set(s.purged_bytes_total as i64);
    let c = &*VEIL_ALLOCATOR_COUNT;
    c.with_label_values(&["segments"]).set(s.segments as i64);
    c.with_label_values(&["cached_segments"])
        .set(s.cached_segments as i64);
    c.with_label_values(&["heaps"]).set(s.heaps as i64);
    c.with_label_values(&["abandoned_heaps"])
        .set(s.abandoned_heaps as i64);
    c.with_label_values(&["remote_frees_total"])
        .set(s.remote_frees_total as i64);
}

/// HTTP/3 接続メトリクスの RAII ガード（Drop で自動 dec）
#[cfg(feature = "http3")]
pub(crate) struct Http3ActiveConnGuard {
    #[cfg(feature = "metrics")]
    active: bool,
}

#[cfg(feature = "http3")]
impl Http3ActiveConnGuard {
    #[inline]
    pub(crate) fn new() -> Self {
        #[cfg(feature = "metrics")]
        {
            if metrics_runtime_enabled() {
                HTTP3_ACTIVE_CONNECTIONS.inc();
                return Self { active: true };
            }
            Self { active: false }
        }
        #[cfg(not(feature = "metrics"))]
        Self {}
    }
}

#[cfg(feature = "http3")]
impl Drop for Http3ActiveConnGuard {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "metrics")]
        if self.active {
            HTTP3_ACTIVE_CONNECTIONS.dec();
        }
    }
}

/// HTTP/3 リクエストストリームを 1 本 open として計上
#[cfg(feature = "http3")]
#[inline]
pub(crate) fn http3_stream_opened() {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        HTTP3_ACTIVE_STREAMS.inc();
    }
}

/// HTTP/3 リクエストストリームを 1 本 close として計上
#[cfg(feature = "http3")]
#[inline]
pub(crate) fn http3_stream_closed() {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        HTTP3_ACTIVE_STREAMS.dec();
    }
}

/// 残存ストリーム数ぶん一括 dec（接続破棄時）
#[cfg(feature = "http3")]
#[inline]
pub(crate) fn http3_streams_closed_n(n: usize) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() && n > 0 {
        HTTP3_ACTIVE_STREAMS.sub(n as i64);
    }
    #[cfg(not(feature = "metrics"))]
    let _ = n;
}

#[cfg(feature = "metrics")]
/// アップストリーム健康状態ゲージ（upstream, server ラベル付き）
/// 1 = healthy, 0 = unhealthy
pub(crate) static HTTP_UPSTREAM_HEALTH: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "http_upstream_health",
        "Upstream server health status (1=healthy, 0=unhealthy)",
    )
    .namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["upstream", "server"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

// ====================
// キャッシュメトリクス（metrics feature 有効時）
// ====================

#[cfg(feature = "metrics")]
/// キャッシュヒット数カウンター（host ラベル付き）
pub(crate) static CACHE_HITS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new("cache_hits_total", "Total number of cache hits").namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["host"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// キャッシュミス数カウンター（host ラベル付き）
pub(crate) static CACHE_MISSES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts =
        Opts::new("cache_misses_total", "Total number of cache misses").namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["host"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(all(feature = "metrics", feature = "cache"))]
/// キャッシュ保存数カウンター（host, storage ラベル付き）
/// storage: "memory" or "disk"
pub(crate) static CACHE_STORES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts =
        Opts::new("cache_stores_total", "Total number of cache stores").namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["host", "storage"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// キャッシュ削除数カウンター（reason ラベル付き）
/// reason: "expired", "lru", "disk", "purge", "full"（"full" はストアの上限で保存しなかった応答。B-570）
// cache feature 有効時のみ参照される
#[cfg(feature = "cache")]
pub(crate) static CACHE_EVICTIONS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new("cache_evictions_total", "Total number of cache evictions")
        .namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["reason"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// キャッシュサイズゲージ（storage ラベル付き）
/// storage: "memory" or "disk"
// cache feature 有効時のみ参照される
#[cfg(feature = "cache")]
pub(crate) static CACHE_SIZE_BYTES: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new("cache_size_bytes", "Current cache size in bytes").namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["storage"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(feature = "metrics")]
/// キャッシュエントリ数ゲージ
// cache feature 有効時のみ参照される
#[cfg(feature = "cache")]
pub(crate) static CACHE_ENTRIES: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts =
        Opts::new("cache_entries", "Current number of cache entries").namespace("veil_proxy");
    let gauge = IntGaugeVec::new(opts, &["storage"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(feature = "metrics")]
/// バッファリング使用数カウンター（mode ラベル付き）
/// バッファリングが使用された回数（ホストごと）
pub(crate) static BUFFERING_USED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "buffering_used_total",
        "Total number of requests using buffering",
    )
    .namespace("veil_proxy");
    let counter = CounterVec::new(opts, &["host"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: アップストリームヘルス状態を更新 (1=healthy, 0=unhealthy)
#[inline]
pub(crate) fn update_upstream_health(_upstream: &str, _server: &str, _healthy: bool) {
    #[cfg(feature = "metrics")]
    HTTP_UPSTREAM_HEALTH
        .with_label_values(&[_upstream, _server])
        .set(if _healthy { 1 } else { 0 });
}

// B-235: 解析できない HTTP/3 のデータグラム（送信元を偽装したゴミを含む）。1 通ごとに warn! を出す代わりに数える。
#[cfg(all(feature = "metrics", feature = "http3"))]
static HTTP3_INVALID_PACKETS_TOTAL: Lazy<prometheus::IntCounter> = Lazy::new(|| {
    let counter = prometheus::IntCounter::with_opts(
        Opts::new(
            "http3_invalid_packets_total",
            "Total number of UDP datagrams on the HTTP/3 port that are not valid QUIC packets",
        )
        .namespace("veil"),
    )
    .unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: 解析できない HTTP/3 のデータグラムを数える（B-235）
#[cfg(feature = "http3")]
#[inline]
pub(crate) fn record_http3_invalid_packet() {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        HTTP3_INVALID_PACKETS_TOTAL.inc();
    }
}

// B-308: プロキシの WebSocket のトンネル（ハンドラが終端する接続は `websocket_connections`）。ラベルはクライアント側の
// プロトコル（"http/1.1"・"h2"・"h3"）だけ（系列の上限。B-159）
#[cfg(feature = "metrics")]
static WEBSOCKET_TUNNELS: Lazy<prometheus::IntGaugeVec> = Lazy::new(|| {
    let g = prometheus::IntGaugeVec::new(
        Opts::new(
            "websocket_tunnels",
            "Number of open WebSocket tunnels relayed to upstreams",
        )
        .namespace("veil_proxy"),
        &["protocol"],
    )
    .unwrap();
    METRICS_REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

/// 開いている WebSocket のトンネルを数える（drop で減らす。トンネルの task が途中で捨てられても数を戻す）
pub(crate) struct WebSocketTunnelGuard {
    #[cfg(feature = "metrics")]
    gauge: Option<prometheus::IntGauge>,
}

/// トンネルを開いた（`protocol` は "http/1.1"・"h2"・"h3"）
pub(crate) fn websocket_tunnel_opened(_protocol: &'static str) -> WebSocketTunnelGuard {
    #[cfg(feature = "metrics")]
    {
        let gauge = metrics_runtime_enabled().then(|| {
            let g = WEBSOCKET_TUNNELS.with_label_values(&[_protocol]);
            g.inc();
            g
        });
        WebSocketTunnelGuard { gauge }
    }
    #[cfg(not(feature = "metrics"))]
    WebSocketTunnelGuard {}
}

impl Drop for WebSocketTunnelGuard {
    fn drop(&mut self) {
        #[cfg(feature = "metrics")]
        if let Some(g) = &self.gauge {
            g.dec();
        }
    }
}

// B-251: 上流への接続の失敗（要求ごとの error! の代わりに数える）。上流のアドレスはラベルにしない（系列の上限。B-159）
#[cfg(feature = "metrics")]
static UPSTREAM_CONNECT_ERRORS_TOTAL: Lazy<prometheus::IntCounterVec> = Lazy::new(|| {
    let counter = prometheus::IntCounterVec::new(
        Opts::new(
            "upstream_connect_errors_total",
            "Total number of failed connections to upstream servers",
        )
        .namespace("veil"),
        &["kind"],
    )
    .unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// 上流への接続の失敗の種類。
#[derive(Clone, Copy)]
pub(crate) enum UpstreamConnectError {
    /// 接続できなかった（拒否・到達不能等）
    Error,
    /// 接続がタイムアウトした
    Timeout,
    /// TLS のハンドシェイクに失敗した（タイムアウトを含む）
    Tls,
    /// 使える上流が無い（全て unhealthy）
    NoHealthy,
}

/// メトリクス: 上流への接続の失敗を数える（B-251）
#[inline]
pub(crate) fn record_upstream_connect_error(_kind: UpstreamConnectError) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        UPSTREAM_CONNECT_ERRORS_TOTAL
            .with_label_values(&[match _kind {
                UpstreamConnectError::Error => "error",
                UpstreamConnectError::Timeout => "timeout",
                UpstreamConnectError::Tls => "tls",
                UpstreamConnectError::NoHealthy => "no_healthy",
            }])
            .inc();
    }
}

/// メトリクス: キャッシュヒットを記録
#[inline]
pub(crate) fn record_cache_hit(_host: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CACHE_HITS_TOTAL
            .with_label_values(&[HOST_LABELS.load().label(_host)])
            .inc();
    }
}

/// メトリクス: キャッシュミスを記録
#[inline]
pub(crate) fn record_cache_miss(_host: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CACHE_MISSES_TOTAL
            .with_label_values(&[HOST_LABELS.load().label(_host)])
            .inc();
    }
}

/// メトリクス: キャッシュ保存を記録
#[inline]
// cache feature 有効時のみ呼び出される
#[cfg(feature = "cache")]
pub(crate) fn record_cache_store(_host: &str, _storage: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CACHE_STORES_TOTAL
            .with_label_values(&[HOST_LABELS.load().label(_host), _storage])
            .inc();
    }
}

/// メトリクス: キャッシュ削除を記録（キャッシュのストアと掃除のスレッドだけが呼ぶ）
#[cfg(feature = "cache")]
#[inline]
pub(crate) fn record_cache_eviction(_reason: &str, _count: usize) {
    #[cfg(feature = "metrics")]
    CACHE_EVICTIONS_TOTAL
        .with_label_values(&[_reason])
        .inc_by(_count as f64);
}

/// メトリクス: キャッシュサイズを更新（全部のストアの合計。掃除のスレッドだけが呼ぶ）
#[cfg(feature = "cache")]
#[inline]
pub(crate) fn update_cache_size_metrics(_stats: &crate::cache::CacheStats) {
    #[cfg(all(feature = "metrics", feature = "cache"))]
    {
        CACHE_SIZE_BYTES
            .with_label_values(&["memory"])
            .set(_stats.memory_usage as i64);
        CACHE_SIZE_BYTES
            .with_label_values(&["disk"])
            .set(_stats.disk_usage as i64);
        CACHE_ENTRIES
            .with_label_values(&["memory"])
            .set(_stats.entries as i64);
        CACHE_ENTRIES.with_label_values(&["disk"]).set(0);
    }
}

/// メトリクス: バッファリング使用を記録
#[inline]
pub(crate) fn record_buffering_used(_host: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        BUFFERING_USED_TOTAL
            .with_label_values(&[HOST_LABELS.load().label(_host)])
            .inc();
    }
}

// ====================
// F-09: 新規メトリクス（veil_ プレフィックス）
// ====================
// 既存メトリクスは後方互換のため veil_proxy_ プレフィックスを維持する。
// 新規メトリクスは veil_ プレフィックスへ標準化する。

// --- サーキットブレーカー・リトライ・異常検知（F-06 連携）---

#[cfg(feature = "metrics")]
/// サーキットブレーカーが Open になった累計回数（upstream ラベル）
pub(crate) static CIRCUIT_BREAKER_OPEN_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "circuit_breaker_open_total",
        "Total times a circuit breaker opened",
    )
    .namespace("veil");
    let counter = CounterVec::new(opts, &["upstream"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// サーキットブレーカーの状態ゲージ（0=closed,1=open,2=half_open）
pub(crate) static CIRCUIT_BREAKER_STATE: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "circuit_breaker_state",
        "Circuit breaker state (0=closed,1=open,2=half_open)",
    )
    .namespace("veil");
    let gauge = IntGaugeVec::new(opts, &["upstream"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(feature = "metrics")]
/// リトライ回数カウンター（upstream, result ラベル）
pub(crate) static RETRY_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new("retry_total", "Total number of upstream retries").namespace("veil");
    let counter = CounterVec::new(opts, &["upstream", "result"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// 異常検知による排除状態ゲージ（upstream, server ラベル、1=排除中）
pub(crate) static OUTLIER_EJECTED: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new(
        "outlier_ejected",
        "Outlier-ejected upstream servers (1=ejected)",
    )
    .namespace("veil");
    let gauge = IntGaugeVec::new(opts, &["upstream", "server"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

/// メトリクス: サーキットブレーカー Open を記録
#[inline]
pub fn record_circuit_breaker_open(_upstream: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CIRCUIT_BREAKER_OPEN_TOTAL
            .with_label_values(&[_upstream])
            .inc();
    }
}

/// メトリクス: サーキットブレーカー状態を更新
#[inline]
pub fn set_circuit_breaker_state(_upstream: &str, _state: u64) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CIRCUIT_BREAKER_STATE
            .with_label_values(&[_upstream])
            .set(_state as i64);
    }
}

/// メトリクス: 上流への再送を記録（upstream は上流サーバの接続先、result は再送の理由。
/// 今は F-177 のプール接続が応答前に切れていたときの `stale_connection` だけ）
#[inline]
pub fn record_retry(_upstream: &str, _result: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        RETRY_TOTAL.with_label_values(&[_upstream, _result]).inc();
    }
}

/// メトリクス: 異常検知による排除状態を更新
#[inline]
pub fn set_outlier_ejected(_upstream: &str, _server: &str, _ejected: bool) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        OUTLIER_EJECTED
            .with_label_values(&[_upstream, _server])
            .set(if _ejected { 1 } else { 0 });
    }
}

// --- コネクションプール（F-09）---

#[cfg(feature = "metrics")]
/// コネクションプールのサイズゲージ（upstream ラベル）
pub(crate) static CONNECTION_POOL_SIZE: Lazy<IntGaugeVec> = Lazy::new(|| {
    let opts = Opts::new("connection_pool_size", "Current connection pool size").namespace("veil");
    let gauge = IntGaugeVec::new(opts, &["upstream"]).unwrap();
    METRICS_REGISTRY.register(Box::new(gauge.clone())).unwrap();
    gauge
});

#[cfg(feature = "metrics")]
/// コネクションプールのヒット数カウンター（upstream ラベル）
pub(crate) static CONNECTION_POOL_HITS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts =
        Opts::new("connection_pool_hits_total", "Total connection pool hits").namespace("veil");
    let counter = CounterVec::new(opts, &["upstream"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(feature = "metrics")]
/// コネクションプールのミス数カウンター（upstream ラベル）
pub(crate) static CONNECTION_POOL_MISSES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "connection_pool_misses_total",
        "Total connection pool misses",
    )
    .namespace("veil");
    let counter = CounterVec::new(opts, &["upstream"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: コネクションプールサイズを更新
#[inline]
pub fn set_connection_pool_size(_upstream: &str, _size: usize) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CONNECTION_POOL_SIZE
            .with_label_values(&[_upstream])
            .set(_size as i64);
    }
}

/// メトリクス: コネクションプールヒットを記録
#[inline]
pub fn record_connection_pool_hit(_upstream: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CONNECTION_POOL_HITS_TOTAL
            .with_label_values(&[_upstream])
            .inc();
    }
}

/// メトリクス: コネクションプールミスを記録
#[inline]
pub fn record_connection_pool_miss(_upstream: &str) {
    #[cfg(feature = "metrics")]
    if metrics_runtime_enabled() {
        CONNECTION_POOL_MISSES_TOTAL
            .with_label_values(&[_upstream])
            .inc();
    }
}

// --- gRPC（F-09、metrics + grpc 両方有効時）---

#[cfg(all(feature = "metrics", feature = "grpc"))]
/// gRPC リクエスト総数（method, status_code, upstream）
pub(crate) static GRPC_REQUESTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new("grpc_requests_total", "Total number of gRPC requests").namespace("veil");
    let counter = CounterVec::new(opts, &["method", "status_code", "upstream"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

#[cfg(all(feature = "metrics", feature = "grpc"))]
/// gRPC ストリーム継続時間ヒストグラム（method）
pub(crate) static GRPC_STREAM_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    let opts = HistogramOpts::new(
        "grpc_stream_duration_seconds",
        "gRPC stream duration in seconds",
    )
    .namespace("veil")
    .buckets(vec![
        0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0,
    ]);
    let histogram = HistogramVec::new(opts, &["method"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(histogram.clone()))
        .unwrap();
    histogram
});

/// メトリクス: gRPC リクエストを記録
#[inline]
pub fn record_grpc_request(_method: &str, _status_code: &str, _upstream: &str) {
    #[cfg(all(feature = "metrics", feature = "grpc"))]
    if metrics_runtime_enabled() {
        let status = grpc_status_label(_status_code);
        with_grpc_method_label(_method, status, |method| {
            GRPC_REQUESTS_TOTAL
                .with_label_values(&[method, status, _upstream])
                .inc();
        });
    }
}

/// メトリクス: 中継した gRPC の要求の終わり（トレーラーの `grpc-status`）を記録する（要求数とストリームの時間。B-273）
///
/// `started` は要求を始めた時刻（HTTP/2 は要求の受信、HTTP/3 は上流への要求の開始）。
#[inline]
pub fn record_grpc_completion(
    _method: &str,
    _status_code: &str,
    _upstream: &str,
    _started: std::time::Instant,
) {
    #[cfg(all(feature = "metrics", feature = "grpc"))]
    if metrics_runtime_enabled() {
        record_grpc_request(_method, _status_code, _upstream);
        observe_grpc_stream_duration(
            _method,
            crate::runtime::time::coarse_now()
                .saturating_duration_since(_started)
                .as_secs_f64(),
        );
    }
}

/// メトリクス: gRPC ストリーム継続時間を記録
#[inline]
pub fn observe_grpc_stream_duration(_method: &str, _duration_secs: f64) {
    #[cfg(all(feature = "metrics", feature = "grpc"))]
    if metrics_runtime_enabled() {
        // 状態コードを知らない経路なので、UNIMPLEMENTED の除外は効かない（形と上限だけで絞る）
        with_grpc_method_label(_method, "", |method| {
            GRPC_STREAM_DURATION_SECONDS
                .with_label_values(&[method])
                .observe(_duration_secs);
        });
    }
}

// --- WASM（F-09、metrics + wasm 両方有効時）---

#[cfg(all(feature = "metrics", feature = "wasm"))]
/// WASM フィルタ実行時間ヒストグラム（filter, phase）
pub(crate) static WASM_FILTER_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    let opts = HistogramOpts::new(
        "wasm_filter_duration_seconds",
        "WASM filter execution time in seconds",
    )
    .namespace("veil")
    .buckets(vec![
        0.00001, 0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5,
    ]);
    let histogram = HistogramVec::new(opts, &["filter", "phase"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(histogram.clone()))
        .unwrap();
    histogram
});

/// メトリクス: WASM フィルタ実行時間を記録
#[inline]
pub fn observe_wasm_filter_duration(_filter: &str, _phase: &str, _duration_secs: f64) {
    #[cfg(all(feature = "metrics", feature = "wasm"))]
    if metrics_runtime_enabled() {
        WASM_FILTER_DURATION_SECONDS
            .with_label_values(&[_filter, _phase])
            .observe(_duration_secs);
    }
}

#[cfg(all(feature = "metrics", feature = "wasm"))]
/// WASM フィルタの失敗の数（F-293。filter, phase, reason, action）
pub(crate) static WASM_FAILURES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "wasm_failures_total",
        "Total Proxy-Wasm filter failures (trap, fuel, timeout, instantiate, lifecycle, http_call_resume, unsupported_pause, instance_lost, queue_wait) by the action taken",
    )
    .namespace("veil");
    let counter = CounterVec::new(opts, &["filter", "phase", "reason", "action"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: WASM フィルタの失敗を数える（F-293。`action` は `rejected` か `continued`）
#[inline]
pub fn inc_wasm_failure(_filter: &str, _phase: &str, _reason: &str, _action: &str) {
    #[cfg(all(feature = "metrics", feature = "wasm"))]
    if metrics_runtime_enabled() {
        WASM_FAILURES_TOTAL
            .with_label_values(&[_filter, _phase, _reason, _action])
            .inc();
    }
}

#[cfg(all(feature = "metrics", feature = "wasm"))]
/// 上限を超えて捨てた、tick のスレッドを待つ `http_call` の数（B-971。モジュールの名前のラベルは付けない）
static WASM_HTTP_CALLS_DROPPED_TOTAL: Lazy<prometheus::IntCounter> = Lazy::new(|| {
    let counter = prometheus::IntCounter::with_opts(
        Opts::new(
            "wasm_http_calls_dropped_total",
            "Total Proxy-Wasm HTTP calls dropped because too many calls waited to be sent in the background",
        )
        .namespace("veil"),
    )
    .unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: 上限を超えて捨てた、tick のスレッドを待つ `http_call` を数える（B-971）
#[inline]
pub fn inc_wasm_http_call_dropped() {
    #[cfg(all(feature = "metrics", feature = "wasm"))]
    if metrics_runtime_enabled() {
        WASM_HTTP_CALLS_DROPPED_TOTAL.inc();
    }
}

#[cfg(all(feature = "metrics", feature = "wasm"))]
/// WASM fuel 消費量カウンタ（filter, phase。F-48: ベンチ・運用での CPU 消費観測用）
pub(crate) static WASM_FUEL_CONSUMED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    let opts = Opts::new(
        "wasm_fuel_consumed_total",
        "Total wasmtime fuel consumed by WASM filters",
    )
    .namespace("veil");
    let counter = CounterVec::new(opts, &["filter", "phase"]).unwrap();
    METRICS_REGISTRY
        .register(Box::new(counter.clone()))
        .unwrap();
    counter
});

/// メトリクス: WASM フィルタの fuel 消費量を記録（F-48）
#[inline]
pub fn observe_wasm_fuel_consumed(_filter: &str, _phase: &str, _fuel: u64) {
    #[cfg(all(feature = "metrics", feature = "wasm"))]
    if metrics_runtime_enabled() {
        WASM_FUEL_CONSUMED_TOTAL
            .with_label_values(&[_filter, _phase])
            .inc_by(_fuel as f64);
    }
}

// ====================
// キャッシュ保存コンテキスト
// ====================

/// キャッシュ保存コンテキスト
///
/// プロキシ処理中にレスポンスをキャプチャしてキャッシュに保存するために使用します。
/// splice転送では使用できないため、このコンテキストが存在する場合は通常転送を使用します。
/// cache feature が無効の場合はノーオップスタブとして機能します。
pub struct CacheSaveContext {
    /// キャッシュキー
    #[cfg(feature = "cache")]
    pub key: crate::cache::CacheKey,
    /// ルートの `[route.cache]`（保存してよい応答かをこの設定で決める。B-491）
    #[cfg(feature = "cache")]
    pub route: std::sync::Arc<crate::cache::CacheConfig>,
    /// ホスト名（メトリクス用）
    pub host: String,
    /// キャプチャしたレスポンスヘッダー
    pub captured_headers: Vec<(Box<[u8]>, Box<[u8]>)>,
    /// キャプチャしたレスポンスボディ
    pub captured_body: Vec<u8>,
    /// ステータスコード
    pub status_code: u16,
    /// キャプチャサイズ上限（これを超えるとキャプチャを中止）
    pub max_capture_size: usize,
    /// キャプチャ中止フラグ
    pub capture_aborted: bool,
    /// レスポンスのVaryヘッダーで指定されたヘッダー名のリスト
    pub vary_headers: Option<Vec<String>>,
    /// 要求に Cookie が付いていた（キーに Cookie を含めないとき）。B-321: このときは応答が `public`・`s-maxage`
    /// で共有を明示したときだけ保存する（利用者ごとのページを別の利用者へ返さない。F22）
    pub request_has_cookie: bool,
}

impl CacheSaveContext {
    /// 新しいキャッシュ保存コンテキストを作成
    #[cfg(feature = "cache")]
    pub fn new(
        key: crate::cache::CacheKey,
        route: std::sync::Arc<crate::cache::CacheConfig>,
        host: String,
        max_capture_size: usize,
    ) -> Self {
        Self {
            key,
            route,
            host,
            captured_headers: Vec::new(),
            captured_body: Vec::with_capacity(4096),
            status_code: 0,
            max_capture_size,
            capture_aborted: false,
            vary_headers: None,
            request_has_cookie: false,
        }
    }

    /// cache feature 無効時の new（引数は無視、常にノーオップ）
    #[cfg(not(feature = "cache"))]
    pub fn new(
        _key: crate::cache::CacheKey,
        _route: std::sync::Arc<crate::cache::CacheConfig>,
        host: String,
        _max_capture_size: usize,
    ) -> Self {
        Self {
            host,
            captured_headers: Vec::new(),
            captured_body: Vec::new(),
            status_code: 0,
            max_capture_size: 0,
            capture_aborted: true,
            vary_headers: None,
            request_has_cookie: false,
        }
    }

    /// ヘッダーを設定
    #[inline]
    pub fn set_headers(&mut self, headers: Vec<(Box<[u8]>, Box<[u8]>)>, status_code: u16) {
        #[cfg(feature = "cache")]
        {
            // Varyヘッダーを抽出
            self.vary_headers = crate::cache::CachePolicy::parse_vary(&headers);
        }
        self.captured_headers = headers;
        self.status_code = status_code;
    }

    /// 名前と値の組から応答ヘッダを取り込む（HTTP/2・HTTP/3 の上流の応答・HTTP/2 の上流への中継。F-257）
    pub fn set_header_pairs<'a>(
        &mut self,
        headers: impl Iterator<Item = (&'a [u8], &'a [u8])>,
        status_code: u16,
    ) {
        let headers = headers.map(|(n, v)| (Box::from(n), Box::from(v))).collect();
        self.set_headers(headers, status_code);
    }

    /// ボディチャンクを追加（サイズ制限付き）
    #[inline]
    pub fn append_body(&mut self, data: &[u8]) {
        if self.capture_aborted {
            return;
        }

        let new_size = self.captured_body.len() + data.len();
        if new_size > self.max_capture_size {
            self.capture_aborted = true;
            self.captured_body.clear();
            self.captured_headers.clear();
            return;
        }

        self.captured_body.extend_from_slice(data);
    }

    /// キャッシュに保存（キャプチャ成功時のみ）。取り込んだヘッダと本文は保存へ渡す（2 回目は何もしない）。
    ///
    /// 保存してよい応答かはルートの設定で決め、ディスクへ置く本文は offload で書く（B-491・F-257。以前は全体の既定で
    /// 判定し、本文とヘッダを丸ごと写してから渡していた）。
    pub async fn save_to_cache(&mut self) -> bool {
        #[cfg(feature = "cache")]
        {
            if self.capture_aborted || self.captured_body.is_empty() {
                return false;
            }
            if self.request_has_cookie
                && !crate::cache::CachePolicy::explicitly_shared(&self.captured_headers)
            {
                return false;
            }

            // ルートのストア（B-494。以前は全体のマネージャーを `Arc` で複製していた）
            if let Some(store) = self.route.store.get() {
                self.capture_aborted = true;
                let size = self.captured_body.len();
                // 保存（キーと応答の写し・ディスクへの offload）は箱に入れる。応答を中継する関数は保存を await するので、
                // 箱に入れないとキャッシュの無いルートの要求のフューチャの状態にも保存の分の大きさが載る（F-257。
                // HTTP/2 の要求のフューチャが 320 バイト大きくなった）
                let stored = Box::pin(store.store_async(
                    &self.route,
                    self.key.clone(),
                    self.status_code,
                    std::mem::take(&mut self.captured_headers),
                    std::mem::take(&mut self.captured_body),
                    self.vary_headers.take(),
                ))
                .await;
                if let Some(storage) = stored {
                    // B-273: ディスクへ置いた応答も "memory" と数えていた
                    record_cache_store(&self.host, storage);
                    ftlog::debug!(
                        "Cached response for {} (status={}, size={})",
                        self.host,
                        self.status_code,
                        size
                    );
                    return true;
                }
            }
        }
        false
    }
}

/// Prometheusメトリクスをテキストフォーマットでエンコード
#[cfg(feature = "metrics")]
pub(crate) fn encode_prometheus_metrics() -> Vec<u8> {
    #[cfg(feature = "alloc-stats")]
    refresh_alloc_stats_gauges();
    #[cfg(veil_alloc_active)]
    refresh_veil_allocator_gauges();
    #[cfg(veil_rt_uring)]
    refresh_uring_counters();

    let encoder = TextEncoder::new();
    let metric_families = METRICS_REGISTRY.gather();
    let mut buffer = Vec::new();
    encoder
        .encode(&metric_families, &mut buffer)
        .unwrap_or_default();
    buffer
}

/// metrics feature 無効時のスタブ
///
/// HTTP/2・HTTP/3 のメトリクスエンドポイント経路（cfg ゲートなしで呼び出す）が
/// metrics 無効ビルドでもコンパイルできるように提供する。
#[cfg(all(not(feature = "metrics"), any(feature = "http2", feature = "http3")))]
#[inline]
pub(crate) fn encode_prometheus_metrics() -> Vec<u8> {
    Vec::new()
}

/// メトリクスファミリーを (メトリクス名, [(ラベル集合, 値)]) 形式で収集する（F-10）
///
/// OpenTelemetry エクスポータが Prometheus レジストリの値をブリッジする際に使用する。
/// metrics feature 無効時は空配列を返す。
#[allow(clippy::type_complexity)]
pub fn gather_metric_families() -> Vec<(String, Vec<(Vec<(String, String)>, f64)>)> {
    #[cfg(feature = "metrics")]
    {
        let mut result = Vec::new();
        for mf in METRICS_REGISTRY.gather() {
            let name = mf.name().to_string();
            let mut samples = Vec::new();
            for m in mf.get_metric() {
                let labels: Vec<(String, String)> = m
                    .get_label()
                    .iter()
                    .map(|l| (l.name().to_string(), l.value().to_string()))
                    .collect();
                // カウンタ/ゲージ/ヒストグラムの代表値を抽出
                // MessageField は Option ライクなので as_ref で内部を取り出す
                let value = if let Some(c) = m.get_counter().as_ref() {
                    c.value()
                } else if let Some(g) = m.get_gauge().as_ref() {
                    g.value()
                } else if let Some(h) = m.get_histogram().as_ref() {
                    h.get_sample_sum()
                } else {
                    continue;
                };
                samples.push((labels, value));
            }
            if !samples.is_empty() {
                result.push((name, samples));
            }
        }
        result
    }

    #[cfg(not(feature = "metrics"))]
    {
        Vec::new()
    }
}

/// メトリクスを記録（リクエスト完了時に呼び出し）
///
/// ## パフォーマンス最適化
///
/// status.to_string() による毎回のアロケーションを回避するため、
/// itoa クレートを使用してスタック上のバッファに書き込みます。
/// これにより、高負荷時（数万RPS）でもヒープアロケーションを削減。
#[inline]
pub(crate) fn record_request_metrics(
    _method: &str,
    _host: &str,
    _status: u16,
    _req_body_size: u64,
    _resp_body_size: u64,
    _duration_secs: f64,
) {
    #[cfg(feature = "metrics")]
    {
        // ランタイムで無効化されている場合は記録しない
        if !metrics_runtime_enabled() {
            return;
        }
        // ステータスコードを事前割り当てバッファで文字列化（アロケーション回避）
        let mut status_buf = itoa::Buffer::new();
        let status_str = status_buf.format(_status);

        // ラベルの値を有限にする（B-158）
        let labels = HOST_LABELS.load();
        let host = labels.label(_host);
        let method = method_label(_method);

        HTTP_REQUESTS_TOTAL
            .with_label_values(&[method, status_str, host])
            .inc();

        // B-308: 101（アップグレードしたトンネル）の時間はトンネルの寿命なので、所要時間・大きさの分布に入れない
        // （トンネルは `websocket_tunnels` で数える）
        if _status != 101 {
            HTTP_REQUEST_DURATION_SECONDS
                .with_label_values(&[method, host])
                .observe(_duration_secs);

            HTTP_REQUEST_SIZE_BYTES.observe(_req_body_size as f64);
            HTTP_RESPONSE_SIZE_BYTES.observe(_resp_body_size as f64);
        }
    }
}

/// メトリクスエンドポイント用のHTTPレスポンスを生成
pub(crate) fn build_metrics_response() -> Vec<u8> {
    // ランタイムで無効化されている場合は 404 を返す（F-09）
    if !metrics_runtime_enabled() {
        return b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_vec();
    }
    #[cfg(feature = "metrics")]
    {
        let body = encode_prometheus_metrics();
        let mut response = Vec::with_capacity(256 + body.len());
        response.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: ");

        let mut num_buf = itoa::Buffer::new();
        response.extend_from_slice(num_buf.format(body.len()).as_bytes());
        response.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
        response.extend_from_slice(&body);
        response
    }

    #[cfg(not(feature = "metrics"))]
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
}

// ====================
// メトリクスのテスト（F-09）
// ====================
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    /// `METRICS_RUNTIME_ENABLED` と HTTP/3 ゲージはプロセスグローバル。
    /// 並列テストでトグルと inc/dec が交差すると偽失敗になるため直列化する。
    fn metrics_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn runtime_toggle_controls_endpoint() {
        let _guard = metrics_test_lock();
        // デフォルトは有効
        set_metrics_runtime_enabled(true);
        assert!(metrics_runtime_enabled());
        // 有効時は 200 を返すこと（metrics feature 有効時のみ検証。無効時は下の 404 検証のみ）
        #[cfg(feature = "metrics")]
        {
            let resp = build_metrics_response();
            let s = String::from_utf8_lossy(&resp);
            assert!(
                s.starts_with("HTTP/1.1 200"),
                "expected 200 when enabled: {}",
                s
            );
        }

        // 無効化すると 404 を返す
        set_metrics_runtime_enabled(false);
        assert!(!metrics_runtime_enabled());
        let resp = build_metrics_response();
        let s = String::from_utf8_lossy(&resp);
        assert!(
            s.starts_with("HTTP/1.1 404"),
            "expected 404 when disabled: {}",
            s
        );

        // 後続テストに影響しないよう元に戻す
        set_metrics_runtime_enabled(true);
    }

    #[test]
    fn record_functions_are_noop_when_disabled() {
        let _guard = metrics_test_lock();
        // 無効時に record_* がパニックしないことを確認
        set_metrics_runtime_enabled(false);
        record_circuit_breaker_open("up");
        set_circuit_breaker_state("up", 1);
        record_retry("up", "success");
        set_outlier_ejected("up", "s1", true);
        record_connection_pool_hit("up");
        record_connection_pool_miss("up");
        set_connection_pool_size("up", 3);
        record_grpc_request("/svc/Method", "0", "up");
        record_grpc_completion("/svc/Method", "0", "up", std::time::Instant::now());
        observe_grpc_stream_duration("/svc/Method", 0.1);
        observe_wasm_filter_duration("auth", "request", 0.001);
        // F-99: HTTP/3 ゲージも無効時ノーオップ（http3 feature 時のみシンボルあり）
        #[cfg(feature = "http3")]
        {
            let _g = Http3ActiveConnGuard::new();
            http3_stream_opened();
            http3_stream_closed();
            http3_streams_closed_n(3);
        }
        set_metrics_runtime_enabled(true);
    }

    /// B-289: サーキットブレーカーのあるグループは、状態が一度も変わらなくてもロード時に 0（Closed）の系列を持つ。
    /// ブレーカーの無いグループは系列を作らない
    #[test]
    #[cfg(feature = "metrics")]
    fn circuit_breaker_state_is_exported_at_load() {
        use crate::config::{
            CircuitBreakerConfig, LoadBalanceAlgorithm, OutlierConfig, UpstreamGroup,
            UpstreamServerEntry,
        };
        let _guard = metrics_test_lock();
        set_metrics_runtime_enabled(true);
        let group = |name: &str, enabled: bool| {
            let entry = UpstreamServerEntry {
                url: "http://10.0.0.1:80".into(),
                sni_name: None,
                use_h2c: false,
                http2: None,
                weight: 1,
            };
            let cb: CircuitBreakerConfig = toml::from_str(&format!("enabled = {enabled}")).unwrap();
            UpstreamGroup::new(
                name.into(),
                vec![entry],
                LoadBalanceAlgorithm::RoundRobin,
                None,
                false,
            )
            .unwrap()
            .with_resilience(&cb, &OutlierConfig::default())
        };
        group("b289-cb", true).export_circuit_state();
        group("b289-nocb", false).export_circuit_state();
        let series = |name: &str| {
            METRICS_REGISTRY
                .gather()
                .iter()
                .filter(|f| f.name() == "veil_circuit_breaker_state")
                .flat_map(|f| f.get_metric().iter())
                .filter(|m| m.get_label().iter().any(|l| l.value() == name))
                .map(|m| m.get_gauge().value())
                .collect::<Vec<_>>()
        };
        assert_eq!(series("b289-cb"), vec![0.0]);
        assert!(series("b289-nocb").is_empty());
    }

    /// B-1129: 排除の期限が過ぎた後の最初の結果で、排除のゲージが 0 に戻る（以前は選ぶ道が期限の過ぎた排除を黙って消し、
    /// ゲージは 1 のまま残った）
    #[test]
    #[cfg(feature = "metrics")]
    // 理由付き allow: テストコードは sleep を使用してよい（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b1129_outlier_gauge_returns_to_zero_after_the_ejection() {
        use crate::config::{CircuitBreakerConfig, ProxyTarget, UpstreamGroup};
        let _guard = metrics_test_lock();
        set_metrics_runtime_enabled(true);
        let mut group = UpstreamGroup::single(ProxyTarget::parse("http://10.0.0.1:80").unwrap())
            .with_resilience(
                &CircuitBreakerConfig::default(),
                &toml::from_str("enabled = true\ninterval_secs = 1\nbase_ejection_time_secs = 1")
                    .unwrap(),
            );
        group.name = "b1129-gauge".into();
        let gauge = || {
            OUTLIER_EJECTED
                .with_label_values(&["b1129-gauge", "10.0.0.1:80"])
                .get()
        };
        let server = &group.servers[0];
        let now = std::time::Instant::now();
        for _ in 0..5 {
            group.record_request(server, now, false);
        }
        assert_eq!(gauge(), 1);
        // エラー率の窓（1 秒）も過ぎるまで待つ（残っていると、次の結果ですぐ排除し直す）
        std::thread::sleep(std::time::Duration::from_millis(1100));
        while server.is_ejected() {
            assert!(now.elapsed() < std::time::Duration::from_secs(20));
            std::thread::yield_now();
        }
        assert!(group.select("c").is_some());
        group.record_request(server, now, true);
        assert_eq!(gauge(), 0);
    }

    /// B-158: host のラベルは設定の host 条件（パターン）か `other` だけ。でたらめな Host で系列が増えない
    #[test]
    #[cfg(feature = "metrics")]
    fn host_labels_are_bounded_by_config() {
        let routes: Vec<crate::config::Route> = ["Example.COM", "*.svc.example", "api.*"]
            .iter()
            .map(|h| {
                toml::from_str(&format!(
                    "[conditions]\nhost = \"{h}\"\n[action]\ntype = \"File\"\npath = \"/x\"\n"
                ))
                .unwrap()
            })
            .collect();
        let t = HostLabels::from_routes(&routes);
        assert_eq!(t.label("example.com"), "example.com");
        assert_eq!(t.label("EXAMPLE.com:8443"), "example.com");
        assert_eq!(t.label("a.svc.example"), "*.svc.example");
        assert_eq!(t.label("random123.svc.example"), "*.svc.example");
        assert_eq!(t.label("a.b.svc.example"), OTHER_LABEL);
        assert_eq!(t.label("api.internal"), "api.*");
        assert_eq!(t.label("attacker-chosen.invalid"), OTHER_LABEL);
        assert_eq!(t.label(""), OTHER_LABEL);
        assert_eq!(t.label(&"a".repeat(300)), OTHER_LABEL);
        assert_eq!(t.label("ｅｘａｍｐｌｅ.com"), OTHER_LABEL);
        // host 条件の無い設定では全部 `other`
        assert_eq!(HostLabels::default().label("example.com"), OTHER_LABEL);
    }

    /// B-158: 標準以外のメソッドは `OTHER`
    #[test]
    #[cfg(feature = "metrics")]
    fn method_labels_are_bounded() {
        assert_eq!(method_label("GET"), "GET");
        assert_eq!(method_label("PATCH"), "PATCH");
        assert_eq!(method_label("get"), "OTHER");
        assert_eq!(method_label("XYZZY"), "OTHER");
    }

    /// B-158: gRPC のメソッドは UNIMPLEMENTED・形の崩れたもの・上限を超えたものを `other` にする
    #[test]
    #[cfg(all(feature = "metrics", feature = "grpc"))]
    fn grpc_method_labels_are_bounded() {
        let _guard = metrics_test_lock();
        let got = |path: &str, status: &str| {
            let mut out = String::new();
            with_grpc_method_label(path, status, |m| out = m.to_string());
            out
        };
        assert_eq!(got("/pkg.Svc/Method", "0"), "/pkg.Svc/Method");
        assert_eq!(got("/pkg.Svc/Nope", "12"), OTHER_LABEL);
        assert_eq!(got("/no-method", "0"), OTHER_LABEL);
        assert_eq!(got("/a/b/c", "0"), OTHER_LABEL);
        assert_eq!(got("/pkg.Svc/with space", "0"), OTHER_LABEL);
        assert_eq!(grpc_status_label("5"), "5");
        assert_eq!(grpc_status_label("17"), OTHER_LABEL);
        assert_eq!(grpc_status_label("x"), OTHER_LABEL);
        for i in 0..(MAX_GRPC_METHOD_LABELS + 10) {
            let _ = got(&format!("/flood.Svc/M{i}"), "0");
        }
        assert!(GRPC_METHOD_LABELS.read().unwrap().len() <= MAX_GRPC_METHOD_LABELS);
        assert_eq!(got("/flood.Svc/Late", "0"), OTHER_LABEL);
        // 既に入っているものは上限に達した後もそのまま
        assert_eq!(got("/pkg.Svc/Method", "0"), "/pkg.Svc/Method");
    }

    /// F-99: HTTP/3 接続ガードが Drop で dec し、ストリーム open/close が対称であること
    #[test]
    #[cfg(all(feature = "metrics", feature = "http3"))]
    fn http3_conn_and_stream_gauges_are_symmetric() {
        let _guard = metrics_test_lock();
        set_metrics_runtime_enabled(true);
        let before_conn = HTTP3_ACTIVE_CONNECTIONS.get();
        let before_streams = HTTP3_ACTIVE_STREAMS.get();

        {
            let _g = Http3ActiveConnGuard::new();
            assert_eq!(HTTP3_ACTIVE_CONNECTIONS.get(), before_conn + 1);
            http3_stream_opened();
            http3_stream_opened();
            assert_eq!(HTTP3_ACTIVE_STREAMS.get(), before_streams + 2);
            http3_stream_closed();
            assert_eq!(HTTP3_ACTIVE_STREAMS.get(), before_streams + 1);
            // 残 1 本を一括 close
            http3_streams_closed_n(1);
            assert_eq!(HTTP3_ACTIVE_STREAMS.get(), before_streams);
        }
        // Drop で接続ゲージが戻る
        assert_eq!(HTTP3_ACTIVE_CONNECTIONS.get(), before_conn);
    }
}
