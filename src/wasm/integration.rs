//! WASM Integration Helpers
//!
//! Provides helper functions for integrating WASM lifecycle callbacks
//! into the proxy request handling flow.

use std::sync::Arc;

use super::engine::FilterEngine;
use super::types::HttpCallResponse;
use crate::wasm_plugin_config::ModuleRef;

/// Execute on_log callback for WASM modules at the end of request processing
///
/// This should be called after the response has been sent and access logging
/// is about to occur. It allows WASM modules to perform final processing
/// or logging before the request context is destroyed.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `modules` - List of module references to invoke
pub fn on_request_complete(engine: &Arc<FilterEngine>, modules: &[ModuleRef]) {
    if modules.is_empty() {
        return;
    }

    futures::executor::block_on(engine.on_log_with_modules(modules, None));
}

/// Execute on_log callback for WASM modules at the end of request processing ASYNCHRONOUSLY
/// 空のモジュールリスト（F-43: リクエストごとの確保排除）。F-321: スレッドに 1 個（プロセスで 1 個の `Arc` だと、
/// Wasm の無いルートの要求ごとに全ワーカーが同じ参照カウントへ書く）
pub fn empty_wasm_modules() -> crate::wasm_plugin_config::WasmModules {
    thread_local! {
        static EMPTY: Arc<crate::wasm_plugin_config::ModuleList> = Arc::default();
    }
    crate::wasm_plugin_config::WasmModules::shared(EMPTY.with(Arc::clone))
}

/// ゲストに見せる要求の文字列の種類（[`request_str`]。F-331）
#[derive(Clone, Copy)]
pub enum RequestStr {
    /// パス（クエリ文字列を含む）
    Path,
    /// クライアントの IP アドレス
    ClientIp,
    /// `:authority`（`Host`）
    Authority,
    /// メソッド
    Method,
}

/// [`RECENT_STRS`] の枠: パス・クライアントの IP・`:authority`・よく使うメソッド 7 つとそれ以外のメソッド
const RECENT_SLOTS: usize = 3 + 8;

thread_local! {
    /// ワーカーのスレッドで直前に作った要求の文字列（F-331。[`request_str`]）
    static RECENT_STRS: std::cell::RefCell<[Option<Arc<str>>; RECENT_SLOTS]> =
        const { std::cell::RefCell::new([const { None }; RECENT_SLOTS]) };
}

/// [`request_str`] がスレッドに持つ文字列の長さの上限（長いものは持たない。要求の後まで持ち続けず、持っている短いものを
/// 追い出さない）
const RECENT_STR_MAX: usize = 256;

/// ゲストに見せる要求の文字列（`bytes` が UTF-8 でなければ `fallback`）。
///
/// 種類ごとにワーカーのスレッドで直前に作ったものと同じバイト列なら、その `Arc` を複製して返す（F-331。キープアライブで
/// 同じクライアント・ホスト・パスから続く要求は、要求ごとに文字列を確保して写さない。メソッドは種類ごとに持つ）。
/// 値はスレッドの中で作って複製するだけ（全ワーカー共有の値にすると、参照カウントへの書き込みがコアをまたぐ。F-321）。
/// `RECENT_STR_MAX` より長いもの・UTF-8 でないものは持たずに作る
pub fn request_str(kind: RequestStr, bytes: &[u8], fallback: &'static str) -> Arc<str> {
    let make = || Arc::<str>::from(std::str::from_utf8(bytes).unwrap_or(fallback));
    if bytes.len() > RECENT_STR_MAX {
        return make();
    }
    let slot = match kind {
        RequestStr::Path => 0,
        RequestStr::ClientIp => 1,
        RequestStr::Authority => 2,
        RequestStr::Method => match bytes {
            b"GET" => 3,
            b"POST" => 4,
            b"HEAD" => 5,
            b"PUT" => 6,
            b"DELETE" => 7,
            b"PATCH" => 8,
            b"OPTIONS" => 9,
            _ => 10,
        },
    };
    RECENT_STRS
        .try_with(|r| {
            let mut r = r.borrow_mut();
            if let Some(s) = &r[slot] {
                if s.as_bytes() == bytes {
                    return Arc::clone(s);
                }
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Arc::from(fallback);
            };
            let s = Arc::<str>::from(text);
            r[slot] = Some(Arc::clone(&s));
            s
        })
        .unwrap_or_else(|_| make())
}

/// 要求の文字列のスレッドの持ち分を手放す（ワーカーのスレッドの終わり）
fn release_request_strs() {
    let _ = RECENT_STRS.try_with(|r| std::mem::take(&mut *r.borrow_mut()));
}

/// 要求の終わり（`on_log`）。`instance_reuse` のモジュールはここで要求の http context を消す（B-177）。
/// エンジンは要求の並びが持つもの（要求の入口で置いた。B-501）。
///
/// `status` はクライアントへ送った応答のステータス（F-336。ログの段の `response.code`・`:status`）。0 は分からない
/// （エンジンが応答ヘッダの段・ローカル応答で置いた値のまま）
pub async fn on_request_complete_async(
    modules: &crate::wasm_plugin_config::WasmModules,
    status: u16,
) {
    // F-329: ローカル応答の要求は、要求の段の続きで `proxy_on_log`・`proxy_on_delete` を呼び終えている（B-504: ログの段を
    // もう呼んだ要求も）
    if modules.is_empty() {
        return;
    }
    if let Some(s) = modules.sessions() {
        if s.logged() {
            return;
        }
        s.set_response_status(status);
        // B-564: エンジンが上流の応答・ローカル応答で値を置かなかった応答は veil 自身の応答（Envoy の近い値）。どの
        // モジュールも `response.code_details` を読めないルートでは選ばない
        if s.attrs() & crate::wasm::attr_group::DETAILS != 0 && !s.has_code_details() {
            if let Some(d) = crate::wasm::types::code_details::for_own_response(status) {
                s.set_code_details_if_unset(d);
            }
        }
    }
    if let Some(engine) = modules.engine() {
        engine.on_log_with_modules_async(modules).await;
    }
}

/// トンネル（HTTP/1.1 の WebSocket・HTTP/2 と HTTP/3 の拡張 CONNECT）の要求の終わり（[`on_request_complete_async`]）。
///
/// トンネルの応答（`101`・`200`・上流が断った応答）は応答ヘッダの段を通らないので、ここで出どころを置く（B-564）: veil が
/// 上流へ繋げなかった・待ちきれなかった応答（`502`・`503`・`504`）と応答の無いもの（0）のほかは上流の応答
pub async fn on_tunnel_complete_async(
    modules: &crate::wasm_plugin_config::WasmModules,
    status: u16,
) {
    if modules.is_empty() {
        return;
    }
    if !matches!(status, 0 | 502..=504) {
        modules.set_response_origin(true);
    }
    on_request_complete_async(modules, status).await;
}

/// ワーカーのエンジンの写し（B-501）。要求の並びはこれを `Rc` で持つ（要求ごとに全ワーカー共有の `Arc` の
/// 参照カウントへ書かない。F-321 と同じ）。元の `Arc` を持っておくので、エンジンが差し替わるまで同じ番地が
/// 別のエンジンに使い回されることはない
pub struct WorkerEngine(Arc<FilterEngine>);

impl WorkerEngine {
    /// エンジン
    #[inline]
    pub fn engine(&self) -> &Arc<FilterEngine> {
        &self.0
    }
}

thread_local! {
    static WORKER_ENGINE: std::cell::RefCell<Option<std::rc::Rc<WorkerEngine>>> =
        const { std::cell::RefCell::new(None) };
}

/// `engine`（今の設定のエンジン）のワーカーの写し（B-501）。設定が差し替わってエンジンが変わったら写し直す
pub fn worker_engine(engine: &Arc<FilterEngine>) -> std::rc::Rc<WorkerEngine> {
    WORKER_ENGINE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(rc) = c.as_ref() {
            if Arc::ptr_eq(&rc.0, engine) {
                return std::rc::Rc::clone(rc);
            }
        }
        let rc = std::rc::Rc::new(WorkerEngine(Arc::clone(engine)));
        *c = Some(std::rc::Rc::clone(&rc));
        rc
    })
}

/// ワーカーのエンジンの写しを手放す（ワーカーのスレッドの終わりで、ランタイムが生きているうちに呼ぶ。
/// スレッドローカルの破棄の中でエンジンを落とさない。B-118 と同じ）
pub fn release_worker_engine() {
    drop_worker_engine();
    super::keeper::release_local();
    // 使い回すインスタンスも、ランタイムが生きているうちに手放す（F-425）
    super::resident::release_local();
}

fn drop_worker_engine() {
    let _ = WORKER_ENGINE.try_with(|c| {
        let old = c.borrow_mut().take();
        drop(old);
    });
    // 使い回す要求の状態・要求の文字列も同じ時点で手放す（F-331）
    super::RequestSessions::release_free();
    release_request_strs();
}

/// ワーカーのエンジンの写しが `current`（今の設定のエンジン）でなければ手放す（ワーカーのアイドル点で呼ぶ。
/// リロードの後に Wasm の要求の来ないワーカーが古いエンジンを持ち続けない）
pub fn release_stale_worker_engine(current: Option<&Arc<FilterEngine>>) {
    let stale = WORKER_ENGINE
        .try_with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|rc| !current.is_some_and(|cur| Arc::ptr_eq(&rc.0, cur)))
        })
        .unwrap_or(false);
    if stale {
        drop_worker_engine();
    }
    // 使い回すインスタンスは、もう誰も使わないエンジンのものを手放す（F-425。最後の参照をほかのワーカーが後から手放した
    // エンジンのものも、次のアイドル点で）
    super::resident::release_unloaded();
    // リロードで、どのルートも使わなくなった組のインスタンスも手放す（替わったエンジンのものは全部。Wasm の要求の来ない
    // ワーカーは、先に作ったインスタンスだけを持ち、エンジンの写しを持たない）
    super::resident::release_unused();
}

/// Execute on_done callback for WASM modules when request context is destroyed
///
/// This should be called after all request processing is complete.
/// Returns true if any module requested to keep the context alive
/// (for pending async operations).
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `modules` - List of module references to invoke
///
/// # Returns
/// `true` if any module wants to keep the context alive
pub fn on_context_destroy(engine: &Arc<FilterEngine>, modules: &[ModuleRef]) -> bool {
    if modules.is_empty() {
        return false;
    }

    futures::executor::block_on(engine.on_done_with_modules(modules))
}

/// HTTP call result for delivering back to WASM modules
pub struct WasmHttpCallResult {
    pub module_name: String,
    pub token: u32,
    pub response: HttpCallResponse,
}

/// Execute HTTP call response callback for a WASM module
///
/// This should be called when an HTTP call initiated by a WASM module
/// has completed and the response is ready.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `result` - The HTTP call result containing module name, token, and response
pub fn on_http_call_complete(engine: &Arc<FilterEngine>, result: WasmHttpCallResult) {
    let _ = futures::executor::block_on(engine.on_http_call_response(
        &result.module_name,
        result.token,
        result.response,
    ));
}

/// Information about a pending HTTP call for async execution
///
/// This struct is used to extract pending HTTP call information
/// for async execution outside the WASM context.
#[derive(Debug, Clone)]
pub struct PendingHttpCallInfo {
    /// Module name that initiated the call
    pub module_name: String,
    /// Call token
    pub token: u32,
    /// Upstream service name (maps to upstream_groups)
    pub upstream: String,
    /// Timeout in milliseconds
    pub timeout_ms: u32,
    /// Request headers
    pub headers: Vec<(String, String)>,
    /// Request body
    pub body: Vec<u8>,
    /// Request trailers
    pub trailers: Vec<(String, String)>,
}

/// Tick timer configuration for a module
#[derive(Debug, Clone)]
pub struct TickConfig {
    /// Module name
    pub module_name: String,
    /// Tick period in milliseconds
    pub period_ms: u32,
}

/// Execute on_tick callback for a WASM module
///
/// This should be called periodically based on the tick period
/// configured by the module.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `module_name` - Name of the module to tick
pub fn on_tick(engine: &Arc<FilterEngine>, module_name: &str) {
    futures::executor::block_on(engine.on_tick(module_name));
}

/// Execute on_queue_ready callback for a WASM module
///
/// This should be called when a message is enqueued to a shared queue
/// that a module is subscribed to.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `module_name` - Name of the module to notify
/// * `queue_id` - ID of the queue with new data
pub fn on_queue_ready(engine: &Arc<FilterEngine>, module_name: &str, queue_id: u32) {
    futures::executor::block_on(engine.on_queue_ready(module_name, queue_id));
}

/// Process all pending HTTP calls from stored contexts
///
/// This function takes pending HTTP calls from the persistent context registry,
/// executes them, and delivers the results back to the originating contexts.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `http_executor` - Function to execute HTTP requests
///
/// # Returns
/// Number of HTTP calls processed
pub fn process_pending_http_calls<F>(engine: &Arc<FilterEngine>, http_executor: F) -> usize
where
    F: Fn(&super::persistent_context::PendingHttpCallWithContext) -> Option<HttpCallResponse>,
{
    use super::persistent_context::{
        deliver_http_call_response, take_all_pending_http_calls, take_context,
    };

    let pending_calls = take_all_pending_http_calls();
    let count = pending_calls.len();

    for pending in pending_calls {
        // Execute the HTTP call
        if let Some(response) = http_executor(&pending) {
            // Deliver response to context
            deliver_http_call_response(pending.context_id, pending.token, response.clone());

            // Take the context and call on_http_call_response
            if let Some(_stored) = take_context(pending.context_id) {
                let _ = futures::executor::block_on(engine.on_http_call_response(
                    &pending.module_name,
                    pending.token,
                    response,
                ));
            }
        }
    }

    count
}

/// Resume a context after HTTP call completes
///
/// This should be called after an async HTTP call completes to resume
/// the WASM module's execution.
///
/// # Arguments
/// * `engine` - The WASM filter engine
/// * `context_id` - The stored context ID
/// * `token` - The HTTP call token
/// * `response` - The HTTP call response
pub fn resume_after_http_call(
    engine: &Arc<FilterEngine>,
    context_id: u64,
    token: u32,
    response: HttpCallResponse,
) -> bool {
    use super::persistent_context::{deliver_http_call_response, take_context};

    // First deliver the response to the context
    if !deliver_http_call_response(context_id, token, response.clone()) {
        return false;
    }

    // Then take the context and invoke the callback
    if let Some(stored) = take_context(context_id) {
        let _ = futures::executor::block_on(engine.on_http_call_response(
            &stored.module_name,
            token,
            response,
        ));
        true
    } else {
        false
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn test_empty_modules_handling() {
        // Test that empty module lists are handled gracefully
        // (can't test without a real engine, but validates API)
        let modules: Vec<String> = vec![];
        assert!(modules.is_empty());
    }

    #[test]
    fn test_wasm_http_call_result_creation() {
        let result = WasmHttpCallResult {
            module_name: "test_module".to_string(),
            token: 1,
            response: HttpCallResponse {
                status_code: 200,
                headers: vec![(b"content-type".to_vec(), b"application/json".to_vec())],
                body: b"{\"ok\":true}".to_vec(),
                trailers: vec![],
            },
        };

        assert_eq!(result.module_name, "test_module");
        assert_eq!(result.token, 1);
        assert_eq!(result.response.status_code, 200);
    }

    #[test]
    fn test_tick_config() {
        let config = TickConfig {
            module_name: "rate_limiter".to_string(),
            period_ms: 1000,
        };

        assert_eq!(config.module_name, "rate_limiter");
        assert_eq!(config.period_ms, 1000);
    }
}

#[cfg(test)]
mod request_str_tests {
    use super::{release_request_strs, request_str, RequestStr};
    use std::sync::Arc;

    /// 同じバイト列なら同じ `Arc`、違えば作り直す。UTF-8 でなければ `fallback`（F-331）
    #[test]
    fn request_strs_are_reused_only_for_the_same_bytes() {
        release_request_strs();
        let a = request_str(RequestStr::Path, b"/a?x=1", "/");
        let b = request_str(RequestStr::Path, b"/a?x=1", "/");
        assert!(Arc::ptr_eq(&a, &b));
        let c = request_str(RequestStr::Path, b"/a?x=2", "/");
        assert_eq!(&*c, "/a?x=2");
        assert!(!Arc::ptr_eq(&a, &c));
        // 種類ごとに別（同じバイト列でも）
        let ip = request_str(RequestStr::ClientIp, b"/a?x=2", "");
        assert!(!Arc::ptr_eq(&ip, &c));
        // 空のバイト列も持つ
        let e = request_str(RequestStr::Authority, b"", "");
        assert!(Arc::ptr_eq(
            &e,
            &request_str(RequestStr::Authority, b"", "")
        ));
        release_request_strs();
        assert!(!Arc::ptr_eq(
            &a,
            &request_str(RequestStr::Path, b"/a?x=1", "/")
        ));
    }

    /// メソッドは種類ごとに持つ（交互に来ても作り直さない）。それ以外のメソッドは 1 つの枠を分け合う
    #[test]
    fn methods_have_their_own_slots() {
        release_request_strs();
        let names: [&[u8]; 7] = [
            b"GET", b"POST", b"HEAD", b"PUT", b"DELETE", b"PATCH", b"OPTIONS",
        ];
        let first: Vec<_> = names
            .iter()
            .map(|m| request_str(RequestStr::Method, m, "GET"))
            .collect();
        for (m, a) in names.iter().zip(&first) {
            let again = request_str(RequestStr::Method, m, "GET");
            assert!(Arc::ptr_eq(a, &again), "{m:?}");
            assert_eq!(again.as_bytes(), *m);
        }
        let p1 = request_str(RequestStr::Method, b"PROPFIND", "GET");
        assert!(Arc::ptr_eq(
            &p1,
            &request_str(RequestStr::Method, b"PROPFIND", "GET")
        ));
        let m = request_str(RequestStr::Method, b"MKCOL", "GET");
        assert_eq!(&*m, "MKCOL");
        let p2 = request_str(RequestStr::Method, b"PROPFIND", "GET");
        assert!(!Arc::ptr_eq(&p1, &p2));
        assert_eq!(&*p2, "PROPFIND");
        // それ以外のメソッドは決まったメソッドの枠を追い出さない
        assert!(Arc::ptr_eq(
            &first[0],
            &request_str(RequestStr::Method, b"GET", "GET")
        ));
        release_request_strs();
    }

    /// UTF-8 でないもの・長いものは持たない（持っている文字列を追い出さない）
    #[test]
    fn invalid_or_long_bytes_do_not_evict() {
        release_request_strs();
        let hot = request_str(RequestStr::Path, b"/json", "/");
        let bad = request_str(RequestStr::Path, b"/\xff\xfe", "/");
        assert_eq!(&*bad, "/");
        assert_eq!(&*request_str(RequestStr::Authority, b"\xff", "x"), "x");
        let long = vec![b'a'; super::RECENT_STR_MAX + 1];
        let l1 = request_str(RequestStr::Path, &long, "/");
        let l2 = request_str(RequestStr::Path, &long, "/");
        assert_eq!(l1.len(), long.len());
        assert!(!Arc::ptr_eq(&l1, &l2));
        let bad_long = [&long[..], b"\xff"].concat();
        assert_eq!(&*request_str(RequestStr::Path, &bad_long, "/"), "/");
        assert!(Arc::ptr_eq(
            &hot,
            &request_str(RequestStr::Path, b"/json", "/")
        ));
        // 上限ちょうどは持つ
        let edge = vec![b'b'; super::RECENT_STR_MAX];
        let e1 = request_str(RequestStr::Path, &edge, "/");
        assert!(Arc::ptr_eq(&e1, &request_str(RequestStr::Path, &edge, "/")));
        release_request_strs();
    }
}
