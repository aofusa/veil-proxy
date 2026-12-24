//! Proxy-Wasm ABI Constants
//!
//! Constants defined by Proxy-Wasm ABI v0.2.1

// ============================================================
// proxy_status_t - Return status for host functions
// ============================================================

/// Success
pub const PROXY_RESULT_OK: i32 = 0;
/// Key/value not found
pub const PROXY_RESULT_NOT_FOUND: i32 = 1;
/// Invalid argument
pub const PROXY_RESULT_BAD_ARGUMENT: i32 = 2;
/// Serialization error
pub const PROXY_RESULT_SERIALIZATION_FAILURE: i32 = 3;
/// Parse error
pub const PROXY_RESULT_PARSE_FAILURE: i32 = 4;
/// Expression evaluation failed
pub const PROXY_RESULT_BAD_EXPRESSION: i32 = 5;
/// Invalid memory access
pub const PROXY_RESULT_INVALID_MEMORY_ACCESS: i32 = 6;
/// Empty result
pub const PROXY_RESULT_EMPTY: i32 = 7;
/// Compare-and-swap mismatch
pub const PROXY_RESULT_CAS_MISMATCH: i32 = 8;
/// Returned result is too large
pub const PROXY_RESULT_RESULT_MISMATCH: i32 = 9;
/// Internal error
pub const PROXY_RESULT_INTERNAL_FAILURE: i32 = 10;
/// Unimplemented
pub const PROXY_RESULT_UNIMPLEMENTED: i32 = 12;
/// veil 独自拡張（ABI v0.2.1 の `proxy_status_t` には存在しない値）。
///
/// F-134 適合度テストで確定した契約: **13 は「capability による拒否」専用**とする。
/// 読み取り専用の MapType/BufferType への書き込みや未知の enum 値は、capability の
/// 有無に関わらず標準の `BadArgument(2)` を返す（`src/wasm/host/headers.rs` の
/// `is_writable_map_type`、`src/wasm/host/buffers.rs` の `is_writable_buffer_type`/
/// `is_known_buffer_type` が判定を capability チェックより前に行う）。
/// `NOT_ALLOWED` は `ModuleCapabilities` の該当フィールドが false のときにのみ使う。
pub const PROXY_RESULT_NOT_ALLOWED: i32 = 13;

// ============================================================
// proxy_action_t - Action returned by callbacks
// ============================================================

/// Continue processing
pub const ACTION_CONTINUE: i32 = 0;
/// Pause processing
pub const ACTION_PAUSE: i32 = 1;

// ============================================================
// proxy_log_level_t - Log levels
// ============================================================

pub const LOG_TRACE: i32 = 0;
pub const LOG_DEBUG: i32 = 1;
pub const LOG_INFO: i32 = 2;
pub const LOG_WARN: i32 = 3;
pub const LOG_ERROR: i32 = 4;
pub const LOG_CRITICAL: i32 = 5;
/// ログを出さない設定（`proxy_get_log_level` だけが返す。Envoy の spdlog の `off` の番号）
pub const LOG_OFF: i32 = 6;

// ============================================================
// proxy_map_type_t - Header map types
// ============================================================

/// Request headers from downstream
pub const HTTP_REQUEST_HEADERS: i32 = 0;
/// Request trailers from downstream
pub const HTTP_REQUEST_TRAILERS: i32 = 1;
/// Response headers from upstream
pub const HTTP_RESPONSE_HEADERS: i32 = 2;
/// Response trailers from upstream
pub const HTTP_RESPONSE_TRAILERS: i32 = 3;
/// gRPC receive initial metadata (not supported)
pub const GRPC_RECEIVE_INITIAL_METADATA: i32 = 4;
/// gRPC receive trailing metadata (not supported)
pub const GRPC_RECEIVE_TRAILING_METADATA: i32 = 5;
/// HTTP call response headers
pub const HTTP_CALL_RESPONSE_HEADERS: i32 = 6;
/// HTTP call response trailers
pub const HTTP_CALL_RESPONSE_TRAILERS: i32 = 7;

// ============================================================
// proxy_buffer_type_t - Buffer types
// ============================================================

// B-19: 値は proxy-wasm ABI（Rust SDK `types::BufferType`）と一致させること。
// 旧実装は HTTP_CALL_RESPONSE_BODY=2 / PLUGIN_CONFIGURATION=4 / VM_CONFIGURATION=5 と
// 独自番号になっており、SDK の get_plugin_configuration()（=7）等が未知タイプ →
// NOT_ALLOWED となり SDK 側が panic していた。

/// Request body from downstream
pub const HTTP_REQUEST_BODY: i32 = 0;
/// Response body from upstream
pub const HTTP_RESPONSE_BODY: i32 = 1;
/// Downstream data (L4, not supported)
pub const DOWNSTREAM_DATA: i32 = 2;
/// Upstream data (L4, not supported)
pub const UPSTREAM_DATA: i32 = 3;
/// HTTP call response body
pub const HTTP_CALL_RESPONSE_BODY: i32 = 4;
/// gRPC receive buffer (not supported)
pub const GRPC_RECEIVE_BUFFER: i32 = 5;
/// VM configuration
pub const VM_CONFIGURATION: i32 = 6;
/// Plugin configuration
pub const PLUGIN_CONFIGURATION: i32 = 7;
/// Call data（`proxy_on_foreign_function` 呼び出し時に渡される引数バッファ）。
///
/// F-134: veil はホスト側から Wasm ゲストの `proxy_on_foreign_function` を
/// 呼び出す経路（Envoy 拡張、ABI 上はオプション）を実装していないため、
/// この型は常に「認識はするが中身は空」として扱う（未対応型として
/// `BadArgument` を返すのは不適合。詳細は
/// `docs/backlog/features/F-138-proxy-wasm-buffer-maptype-gaps.md`）。
pub const CALL_DATA: i32 = 8;

// ============================================================
// proxy_stream_type_t - Stream types
// ============================================================

/// HTTP request stream
pub const STREAM_TYPE_HTTP_REQUEST: i32 = 0;
/// HTTP response stream
pub const STREAM_TYPE_HTTP_RESPONSE: i32 = 1;
/// Downstream connection
pub const STREAM_TYPE_DOWNSTREAM: i32 = 2;
/// Upstream connection
pub const STREAM_TYPE_UPSTREAM: i32 = 3;

// ============================================================
// proxy_metric_type_t - Metric types
// ============================================================

/// Counter metric (cumulative)
pub const METRIC_TYPE_COUNTER: i32 = 0;
/// Gauge metric (current value)
pub const METRIC_TYPE_GAUGE: i32 = 1;
/// Histogram metric
pub const METRIC_TYPE_HISTOGRAM: i32 = 2;
