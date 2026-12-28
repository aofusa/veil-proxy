//! Proxy-Wasm v0.2.1 Extension Module for veil-proxy
//!
//! This module implements a WebAssembly-based extension system
//! compatible with Proxy-Wasm ABI v0.2.1.
//!
//! # Features
//! - Pure Proxy-Wasm v0.2.1 compliant (Nginx/Envoy compatible)
//! - AOT compilation with .cwasm files
//! - Pooling allocator for fast instantiation
//! - Per-module capability restrictions
//!
//! # Usage
//! Enable the `wasm` feature in Cargo.toml:
//! ```toml
//! cargo build --features wasm
//! ```

mod capabilities;
mod constants;
mod context;
mod engine;
mod exports;
pub mod grpc_integration;
pub(crate) mod host;
pub mod http_executor;
pub mod integration;
// OpenBSD は wasmtime 既定のファイバスタック（MAP_STACK なし）で SIGSEGV するため、
// MAP_STACK 付きでスタックを確保する StackCreator を差し込む（B-52）。
mod instance_pool;
mod keeper;
mod metering;
#[cfg(target_os = "openbsd")]
mod openbsd_stack;
pub mod persistent_context;
pub mod queue_notify;
mod registry;
// F-425: 使い回すインスタンス（1 ワーカー・1〈モジュール, 設定〉に 1 つ）の持ち方と借り方
mod resident;
mod resident_set;
// F-425: 使い回すインスタンスの root が後で受けるコールバック（周期・待たない `http_call` の応答）
mod root;
// F-425: 使い回すインスタンスのコールバックのフューチャの箱
mod runner;
// B-1067: 枠を待つ順番
mod slot_turns;
// B-404: エンジンを作った元の `[wasm]` とファイルの印
mod source;
// B-179: shared data の表（モジュール名ごとにプロセスで共有）
pub(crate) mod shared_data;
pub mod tick_manager;
mod types;
// F-425: 使い回すインスタンスを待つ人の列
mod wait_list;

#[cfg(test)]
mod resident_tests;
#[cfg(test)]
mod tests;

pub use capabilities::{attr_group, CapabilityPreset, ModuleCapabilities};
pub use constants::*;
pub use context::{ConnAddrs, HostState, HttpContext, RequestInfo, RequestSizes};
// 接続のアドレスの IPv4 射影を IPv4 にする（B-562。HTTP/3 の接続の両端の比較）
#[cfg(feature = "http3")]
pub(crate) use context::canonical_addr;
pub use engine::{
    BodyFilterResult, FilterEngine, FilterResult, NetworkAction, NetworkFilterResult, RequestMeta,
};
pub use grpc_integration::{
    on_grpc_close, on_grpc_initial_metadata, on_grpc_message, on_grpc_trailing_metadata,
};
#[cfg(feature = "grpc")]
pub use grpc_integration::{process_grpc_response, status as grpc_status, GrpcCallResponse};
pub use instance_pool::RequestSessions;
pub use integration::{
    empty_wasm_modules, on_context_destroy, on_http_call_complete, on_queue_ready,
    on_request_complete, on_request_complete_async, on_tick, on_tunnel_complete_async,
    process_pending_http_calls, release_stale_worker_engine, release_worker_engine, request_str,
    resume_after_http_call, worker_engine, PendingHttpCallInfo, RequestStr, TickConfig,
    WasmHttpCallResult, WorkerEngine,
};
pub use keeper::keep_residents;
pub use persistent_context::{
    cleanup_old_contexts,
    context_exists,
    context_has_pending_calls,
    deliver_http_call_response,
    get_context_stats,
    get_global_pending_call_count,
    // Global pending calls (for tick thread processing)
    register_global_pending_call,
    remove_context,
    store_context,
    take_all_pending_http_calls,
    take_context,
    take_global_pending_calls,
    take_pending_http_calls_for_module,
    ContextStats,
    GlobalPendingCall,
    PendingHttpCallWithContext,
};
pub use queue_notify::{
    get_queue_stats, notify_queue_subscribers, process_pending_notifications, queue_enqueued,
    subscribe_to_queue, unsubscribe_from_queue, QueueStats,
};
pub use registry::{uses_pulley, ModuleRegistry};
// 使い回すインスタンスの組の一覧（設定の読み込みが作る。F-425）
pub(crate) use resident::release_unused;
pub(crate) use resident_set::{
    read_map_count_limit, PoolLoad, ResidentSet, ResidentSetBuilder, WorkerThreads,
};
pub use tick_manager::{
    get_min_tick_period, get_tick_stats, process_ticks, register_tick, TickStats,
};
pub use types::*;
// veil が置く `response.code_details` の値（B-564）
pub(crate) use types::code_details;

/// Initialize the WASM extension system
pub fn init(config: &WasmConfig) -> anyhow::Result<FilterEngine> {
    init_engine(config, || FilterEngine::new(config))
}

/// 設定ファイルのルートから作って、まだ落ちていないエンジンのプールの合計（B-1107）
pub(crate) fn live_pools() -> resident_set::PoolFootprint {
    resident_set::LIVE_POOLS.total()
}

/// 設定の読み込みの [`init`]: ルートが使う、使い回すモジュールの組と、要求の段を走らせるスレッドの数の分の枠を足す（F-425）。
/// 枠が番地の空間と写像の数に収まるかは、作る前に `load` に応じて検査する（B-1107）
pub(crate) fn init_for_routes(
    config: &WasmConfig,
    residents: std::sync::Arc<ResidentSet>,
    threads: WorkerThreads,
    load: PoolLoad,
) -> anyhow::Result<FilterEngine> {
    let extra = residents.reserve(threads.requests);
    let pool = resident_set::PoolFootprint::new(
        &config.defaults.pooling,
        extra,
        residents.len().saturating_mul(threads.instances),
        uses_pulley(config),
    );
    let limits = resident_set::SpaceLimits::current();
    let warnings = resident_set::check_pool_space(pool, load, limits, threads.requests)
        .map_err(anyhow::Error::msg)?;
    let mut engine = init_engine(config, || {
        FilterEngine::with_residents(config, Some(residents), threads.requests)
    })?;
    engine.count_pool(pool);
    for warning in warnings {
        ftlog::warn!("{}", warning);
        engine.startup_warnings.push(warning);
    }
    Ok(engine)
}

fn init_engine(
    config: &WasmConfig,
    build: impl FnOnce() -> anyhow::Result<FilterEngine>,
) -> anyhow::Result<FilterEngine> {
    #[cfg(feature = "grpc")]
    host::grpc_executor::set_connect_timeout_ms(config.grpc_connect_timeout_ms);
    http_executor::set_max_timeout_ms(config.http_call_max_timeout_ms);
    http_executor::set_max_response_bytes(config.http_call_max_response_bytes);
    shared_data::set_max_keys(config.shared_data_max_keys);
    let mut engine = build()?;
    engine.startup_warnings = engine.validate_by_failure_policy()?;
    Ok(engine)
}

// ============================================================================
// F-134: Proxy-Wasm ABI 適合度テスト向けサポート API
// ============================================================================
//
// `tests/proxy_wasm_conformance.rs`（外部統合テストクレート）はホスト関数を
// `Linker` へ登録した実体（`host::add_host_functions`、`pub(crate)`）へ直接
// アクセスできない。本番の `registry.rs::create_engine` はプーリングアロケータ・
// Pulley 切替・epoch/fuel 等の本番専用設定を伴うため流用せず、ホスト関数の
// 引数検証・ステータスコードのみを検証する最小構成をここに用意する。

/// 適合度テスト用の `Engine` を構築する（async host functions を使うため
/// `async_support(true)` のみ必要）。
///
/// OpenBSD では、製品のエンジン（`registry.rs` の `create_engine`）と同じ 2 点を入れる（B-828）: Pulley（ネイティブのコードを
/// 実行しない）と、`MAP_STACK` 付きのファイバーのスタック。素の設定のままだと、ファイバーへ切り替えた所でカーネルに SIGSEGV で
/// 止められ、試験のバイナリごと落ちる（B-52・B-634）。割り当ては既定の OnDemand のままにする（`with_host_stack` は
/// プーリングでは効かない）。
pub fn build_conformance_test_engine() -> anyhow::Result<wasmtime::Engine> {
    // 理由付き allow: この関数が正しい入口の 1 つ。下で OpenBSD のファイバーの設定を入れる（B-828）。
    #[allow(clippy::disallowed_methods)]
    // wasmtime-plain-engine-ok: this entry point adds the OpenBSD fiber stack settings below
    let mut config = wasmtime::Config::new();
    config.async_support(true);
    #[cfg(target_os = "openbsd")]
    {
        config.target(if cfg!(target_pointer_width = "64") {
            "pulley64"
        } else {
            "pulley32"
        })?;
        config.with_host_stack(std::sync::Arc::new(openbsd_stack::MapStackCreator));
    }
    wasmtime::Engine::new(&config)
}

/// 本番と同じホスト関数一式を登録した `Linker` を構築する。
pub fn build_conformance_test_linker(
    engine: &wasmtime::Engine,
) -> anyhow::Result<wasmtime::Linker<HostState>> {
    let mut linker = wasmtime::Linker::new(engine);
    host::add_host_functions(&mut linker)?;
    Ok(linker)
}
