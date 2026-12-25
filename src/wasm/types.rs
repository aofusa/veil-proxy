//! Types for WASM Extension System

use serde::{Deserialize, Serialize};

use super::capabilities::ModuleCapabilities;
use crate::wasm_plugin_config::PluginConfiguration;

/// WASM extension configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WasmConfig {
    /// Enable WASM extensions
    #[serde(default)]
    pub enabled: bool,

    /// Default settings
    #[serde(default)]
    pub defaults: WasmDefaults,

    /// Module definitions
    #[serde(default)]
    pub modules: Vec<ModuleConfig>,

    /// Wasm を Cranelift ネイティブ JIT ではなく Pulley インタープリタで実行する。
    ///
    /// 既定 false（= Cranelift JIT）。true にすると `Config::target("pulley64")` /
    /// `("pulley32")` を指定し、ネイティブコードを一切生成しない。
    /// W^X 制約のある環境・実行可能 mmap を許可できない環境向け。
    /// **OpenBSD ではこの値は常に無視され、常に Pulley が使われる**（B-52）。
    #[serde(default)]
    pub interpreter: bool,

    /// ゲストの CPU の上限（`max_execution_time_ms`）と協調的な yield（`yield_interval_us`）の計り方（F-319）。
    /// `clock` はエポックを進める専用スレッドの割り込みで、スレッドの CPU 時間を数える（ゲストのコードに入る検査は
    /// エポックの比較だけ）。`fuel` は wasmtime の fuel で命令数を数える（ゲストが遅くなる。
    /// `veil_wasm_fuel_consumed_total` は `fuel` のときだけ記録する）。未指定なら `clock`、ただし Pulley
    /// インタープリタでは `fuel`（`metering::resolve`）。エンジンの設定なので、明示した `.cwasm` は同じ方式で
    /// コンパイルしたものに限る
    #[serde(default)]
    pub metering: Option<Metering>,

    /// Proxy-Wasm の gRPC 呼び出しで上流へ新しく接続する（TCP + TLS）のを待つ時間の上限（ミリ秒）。
    /// ゲストの `timeout_ms` がこれより長くても接続はこの時間で諦める（F-283）
    #[serde(default = "default_grpc_connect_timeout_ms")]
    pub grpc_connect_timeout_ms: u32,

    /// `proxy_http_call` の `timeout_ms` の上限（ミリ秒）。負の値・これより長い値はこの値で打ち切る（F-282）。
    /// `timeout_ms` は接続から応答の終わりまでの全体に掛かる（B-950）
    #[serde(default = "default_http_call_max_timeout_ms")]
    pub http_call_max_timeout_ms: u32,

    /// `proxy_http_call` で溜める応答の本文の上限（バイト）。超えた呼び出しは失敗（504）になる。0 は上限なし（B-950）
    #[serde(default = "default_http_call_max_response_bytes")]
    pub http_call_max_response_bytes: usize,

    /// モジュールごとの shared data のキーの数の上限。超える新しいキーの `proxy_set_shared_data` は失敗する（F-282）
    #[serde(default = "default_shared_data_max_keys")]
    pub shared_data_max_keys: usize,
}

/// `[wasm] grpc_connect_timeout_ms` の既定（F-283）
pub const DEFAULT_GRPC_CONNECT_TIMEOUT_MS: u32 = 5_000;

fn default_grpc_connect_timeout_ms() -> u32 {
    DEFAULT_GRPC_CONNECT_TIMEOUT_MS
}

/// `[wasm] http_call_max_timeout_ms` の既定（F-282）
pub const DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS: u32 = 60_000;

fn default_http_call_max_timeout_ms() -> u32 {
    DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS
}

/// `[wasm] http_call_max_response_bytes` の既定（B-950。`[vds] max_response_bytes` と同じ）
pub const DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

fn default_http_call_max_response_bytes() -> usize {
    DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES
}

/// `[wasm] shared_data_max_keys` の既定（F-282）
pub const DEFAULT_SHARED_DATA_MAX_KEYS: usize = 100_000;

fn default_shared_data_max_keys() -> usize {
    DEFAULT_SHARED_DATA_MAX_KEYS
}

impl Default for WasmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            defaults: WasmDefaults::default(),
            modules: Vec::new(),
            interpreter: false,
            metering: None,
            grpc_connect_timeout_ms: DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: DEFAULT_SHARED_DATA_MAX_KEYS,
        }
    }
}

/// ゲストの CPU の上限と yield の計り方（`[wasm] metering`。F-319。`super::metering`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Metering {
    /// エポック（専用スレッドが進める。長く走るゲストがいる間は `yield_interval_us` ごと）の割り込みで、スレッドの CPU 時間を測る
    Clock,
    /// wasmtime の fuel で、ゲストの命令数を数える
    Fuel,
}

/// Default WASM settings
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WasmDefaults {
    /// Maximum execution time in milliseconds
    #[serde(default = "default_max_execution_time")]
    pub max_execution_time_ms: u64,

    /// コールバックがワーカーへ制御を返す間隔（マイクロ秒の目安。`metering = "clock"` は 5ms を超えて走り続ける
    /// コールバックがいる間にエポックを進める間隔で、100µs〜100ms に収める。`"fuel"` は燃料の換算で約 1,000 で 1µs）。
    /// B-175: 既定 1,000（約 1ms）。小さくすると CPU を長く使うフィルタと同じワーカーの他の要求の待ちが短くなるが、
    /// 普通のコールバックも止まって、`instance_reuse` のインスタンスを待つ要求の待ちが長くなる。
    #[serde(default = "default_yield_interval_us")]
    pub yield_interval_us: u64,

    /// Pooling allocator settings
    #[serde(default)]
    pub pooling: PoolingConfig,

    /// フィルタが失敗した（トラップ・実行時間の超過・インスタンスを作れない・守れない Pause 等）ときの扱い（F-293）。
    /// 既定は `fail_closed`（要求を 503 で拒否する。Envoy の既定と同じ）。モジュールごとに上書きできる。
    #[serde(default)]
    pub failure_policy: FailurePolicy,
}

impl Default for WasmDefaults {
    fn default() -> Self {
        Self {
            max_execution_time_ms: default_max_execution_time(),
            yield_interval_us: default_yield_interval_us(),
            pooling: PoolingConfig::default(),
            failure_policy: FailurePolicy::default(),
        }
    }
}

/// フィルタが失敗したときの扱い（F-293。Envoy の `envoy.extensions.wasm.v3.FailurePolicy` に対応）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    /// 要求を 503（gRPC は `grpc-status: 14`）で拒否する。応答を送り始めた後ならストリームを打ち切る
    #[default]
    FailClosed,
    /// フィルタの失敗を記録し、その段のそのフィルタが無かったものとして続ける（失敗の前に加えたヘッダの変更は残る）
    FailOpen,
    /// `fail_closed` と同じく拒否し、そのモジュールの使い回しているインスタンスを捨てて作り直す
    FailReload,
}

impl FailurePolicy {
    /// 失敗した要求を拒否するか
    pub fn rejects(self) -> bool {
        !matches!(self, FailurePolicy::FailOpen)
    }

    /// Envoy の `PluginConfig` の `fail_open`（非推奨の bool）と `failure_policy`（UNSPECIFIED=0・FAIL_RELOAD=1・
    /// FAIL_CLOSED=2・FAIL_OPEN=3）から決める。明示の `failure_policy` を優先する（B-298）。
    pub fn from_envoy(fail_open: bool, failure_policy: i32) -> Self {
        match failure_policy {
            1 => FailurePolicy::FailReload,
            2 => FailurePolicy::FailClosed,
            3 => FailurePolicy::FailOpen,
            _ if fail_open => FailurePolicy::FailOpen,
            _ => FailurePolicy::FailClosed,
        }
    }

    /// メトリクス・ログの表記
    pub fn as_str(self) -> &'static str {
        match self {
            FailurePolicy::FailClosed => "fail_closed",
            FailurePolicy::FailOpen => "fail_open",
            FailurePolicy::FailReload => "fail_reload",
        }
    }
}

fn default_max_execution_time() -> u64 {
    100
}

fn default_yield_interval_us() -> u64 {
    1_000
}

/// Pooling allocator configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PoolingConfig {
    /// 使い回さないインスタンス（既定のモジュール・L4・要求の外のコールバック）の数の上限（全ワーカーで合わせて）。
    /// `instance_reuse` のモジュールの分は、これに足して確保する。足したときは、`total_tables` が少なければその値が
    /// 使い回さないインスタンスの上限になる（F-425）
    #[serde(default = "default_total_memories")]
    pub total_memories: u32,

    /// 表の数の上限（`total_memories` と同じ数え方）
    #[serde(default = "default_total_tables")]
    pub total_tables: u32,

    /// Maximum memory size per instance (bytes)
    #[serde(default = "default_max_memory_size")]
    pub max_memory_size: usize,
}

impl Default for PoolingConfig {
    fn default() -> Self {
        Self {
            total_memories: default_total_memories(),
            total_tables: default_total_tables(),
            max_memory_size: default_max_memory_size(),
        }
    }
}

fn default_total_memories() -> u32 {
    128
}
fn default_total_tables() -> u32 {
    128
}
fn default_max_memory_size() -> usize {
    10 * 1024 * 1024 // 10MB
}

/// Module configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ModuleConfig {
    /// Module name (unique identifier)
    pub name: String,

    /// Path to .wasm or .cwasm file
    pub path: String,

    /// Plugin configuration（TOML では文字列（JSON 相当）またはテーブルで記述可能。F-148）
    #[serde(default)]
    pub configuration: PluginConfiguration,

    /// The plugin's Proxy-Wasm `root_id` (property `plugin_root_id`). A filter registered under a name
    /// picks its contexts by it. Unset is the empty string, as in Envoy
    // B-1008
    #[serde(default)]
    pub root_id: Option<String>,

    /// Capability settings
    #[serde(default)]
    pub capabilities: ModuleCapabilities,

    /// HTTP のコールバックで VM の文脈（インスタンスと root context）を使い回す（F-271）。
    /// 既定は false（コールバックごとに新しいインスタンスで `_start`・`on_vm_start`・`on_configure` を実行する）
    #[serde(default)]
    pub instance_reuse: bool,

    /// 起動時（設定ロード時）に veil が読むファイル（F-271）。名前 → パス。モジュールはプロパティ
    /// `plugin_data.<名前>` で中身を読める（WASI の `path_open` は足さない）
    #[serde(default)]
    pub data_files: std::collections::BTreeMap<String, String>,

    /// このモジュールが失敗したときの扱い（F-293）。未設定なら `[wasm.defaults] failure_policy`
    #[serde(default)]
    pub failure_policy: Option<FailurePolicy>,
}

/// Filter action returned by callbacks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterAction {
    /// Continue processing
    Continue,
    /// Pause processing (async operation)
    Pause,
}

impl From<i32> for FilterAction {
    fn from(value: i32) -> Self {
        match value {
            0 => FilterAction::Continue,
            _ => FilterAction::Pause,
        }
    }
}

/// Local response to send instead of proxying
#[derive(Debug, Clone)]
pub struct LocalResponse {
    pub status_code: u16,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
    /// The filter asked to close the connection (a `connection` header with the `close` token; the header itself is not
    /// kept). HTTP/1.1 writers close after the response and write their own `Connection: close`; HTTP/2 and HTTP/3 ignore
    /// it (B-736). It fits in the padding after `status_code`, so the size below is unchanged
    pub close: bool,
    // B-564: `response.code_details` になる details はここに持たない（ローカル応答の無い要求でも段の呼び出しごとに
    // `Option<LocalResponse>` を写すので、1 語でも足すと写しの命令が増える）。フィルタの details は
    // `proxy_send_local_response` が context の `HttpContext::code_details` に置き、エンジンがローカル応答を取り出すところで
    // 要求の並びへ渡す。`fail_closed` の 503 の値はエンジンが要求の並びへ置く
}

// B-564: `LocalResponse` に欄を足すと、ローカル応答の無い要求でも段の呼び出しごとの `Option<LocalResponse>` の写しが増える
// （上の注記。命令数の退行は A/B でしか見えない）。欄を足すとここでビルドが止まるので、B-564 の費用を測り直してから値を直す
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<LocalResponse>() == 56);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Option<LocalResponse>>() == 56);

/// Response code details (the `response.code_details` property, Envoy's `StreamInfo::responseCodeDetails`)
#[derive(Debug, Clone)]
pub enum CodeDetails {
    /// A value veil chooses (Envoy's `ResponseCodeDetails` value closest to the response's origin)
    Static(&'static str),
    /// The details a filter passed to `proxy_send_local_response`, with whitespace replaced by `_`
    Local(std::sync::Arc<[u8]>),
}

impl CodeDetails {
    /// The value's bytes
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            CodeDetails::Static(s) => s.as_bytes(),
            CodeDetails::Local(b) => b,
        }
    }

    /// フィルタが `proxy_send_local_response` に渡した details の値。空白（空白・タブ・改行・復帰・垂直タブ・改ページ）を
    /// 1 文字ずつ `_` にする（Envoy v1.36.0 の `Context::sendLocalResponse` が `StringUtil::replaceAllEmptySpace` を通して
    /// `sendLocalReply` へ渡すのと同じ）。空なら確保しない
    pub(crate) fn from_filter(details: &[u8]) -> Self {
        if details.is_empty() {
            return CodeDetails::Static("");
        }
        let replaced: Vec<u8> = details
            .iter()
            .map(|&c| {
                if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
                    b'_'
                } else {
                    c
                }
            })
            .collect();
        CodeDetails::Local(replaced.into())
    }
}

/// veil が置く `response.code_details` の値（Envoy v1.36.0 の `StreamInfo::ResponseCodeDetailValues` の値）
pub(crate) mod code_details {
    /// 上流の応答
    pub(crate) const VIA_UPSTREAM: &str = "via_upstream";
    /// veil 自身が返した応答（静的な応答・ファイル・リダイレクト等。Envoy のルートの直接の応答）
    pub(crate) const DIRECT_RESPONSE: &str = "direct_response";
    /// 上流へ繋がらない・応答の前に切れた・応答が壊れていた（502）
    pub(crate) const UPSTREAM_RESET: &str = "upstream_reset_before_response_started";
    /// 使える上流が無い（503）
    pub(crate) const NO_HEALTHY_UPSTREAM: &str = "no_healthy_upstream";
    /// 上流の応答を待ちきれなかった（504）
    pub(crate) const RESPONSE_TIMEOUT: &str = "response_timeout";
    /// 要求の本文が上限を超えた（413）
    pub(crate) const REQUEST_PAYLOAD_TOO_LARGE: &str = "request_payload_too_large";
    /// 要求を受け終わる前に時間切れになった（408）
    pub(crate) const REQUEST_OVERALL_TIMEOUT: &str = "request_overall_timeout";
    /// Wasm のフィルタが失敗した（Envoy の `Context::failStream` と同じ値）
    pub(crate) const WASM_FAIL_STREAM: &str = "wasm_fail_stream";

    /// ほかの何も値を置かなかった応答（veil 自身の応答）の値を、クライアントへ送ったステータスから選ぶ（0 は応答が無い）
    pub(crate) fn for_own_response(status: u16) -> Option<&'static str> {
        Some(match status {
            0 => return None,
            502 => UPSTREAM_RESET,
            503 => NO_HEALTHY_UPSTREAM,
            504 => RESPONSE_TIMEOUT,
            413 => REQUEST_PAYLOAD_TOO_LARGE,
            408 => REQUEST_OVERALL_TIMEOUT,
            _ => DIRECT_RESPONSE,
        })
    }
}

/// Pending HTTP call with full request data
#[derive(Debug, Clone)]
pub struct PendingHttpCall {
    pub token: u32,
    pub upstream: String,
    pub timeout_ms: u32,
    /// Request headers (binary)
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// Request body
    pub body: Vec<u8>,
    /// Request trailers (binary)
    pub trailers: Vec<(Vec<u8>, Vec<u8>)>,
}

/// HTTP call response
#[derive(Debug, Clone)]
pub struct HttpCallResponse {
    pub status_code: u16,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
    pub trailers: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Metric value
#[derive(Debug, Clone)]
pub enum MetricValue {
    Counter(i64),
    Gauge(i64),
    Histogram(Vec<u64>),
}

/// Defined metric
#[derive(Debug, Clone)]
pub struct Metric {
    pub name: String,
    pub metric_type: i32,
    pub value: MetricValue,
}

impl WasmConfig {
    /// Validate WASM configuration
    pub fn validate(&self) -> anyhow::Result<()> {
        use std::collections::HashSet;

        // OpenBSD/NetBSD では interpreter の値に関わらず常に Pulley を使う（B-52/F-140）。
        // false が明示された場合は無視される旨を起動時に警告する（コールドパス）。
        #[cfg(target_os = "openbsd")]
        if !self.interpreter {
            ftlog::warn!(
                "[wasm] interpreter=false is ignored on OpenBSD; the Pulley interpreter is always used"
            );
        }
        #[cfg(target_os = "netbsd")]
        if !self.interpreter {
            ftlog::warn!(
                "[wasm] interpreter=false is ignored on NetBSD; the Pulley interpreter is always used"
            );
        }

        // モジュール名の重複チェック
        let mut module_names = HashSet::new();
        for module in &self.modules {
            if !module_names.insert(&module.name) {
                anyhow::bail!("Duplicate module name: {}", module.name);
            }
        }

        // モジュールファイルの存在チェック
        //
        // F-178: FreeBSD の capability mode 中（＝リロード時）は絶対パスの stat ができず
        // 常に「無い」と判定されるため省く。リロードはモジュールを読み直さない
        // （WASM エンジンは起動時のものを引き継ぐ）ので、存在は結果に影響しない。
        #[cfg(target_os = "freebsd")]
        let skip_exists = crate::security::capsicum::is_capability_mode();
        #[cfg(not(target_os = "freebsd"))]
        let skip_exists = false;
        if !skip_exists {
            for module in &self.modules {
                let path = std::path::Path::new(&module.path);
                if !path.exists() {
                    anyhow::bail!("WASM module file not found: {}", module.path);
                }
            }
        }

        Ok(())
    }
}
