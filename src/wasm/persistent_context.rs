//! Persistent Context Registry for Async HTTP Call Support
//!
//! Stores HttpContext instances across callback invocations to support
//! async operations like HTTP calls.

use std::collections::HashMap;
use std::sync::{atomic::AtomicU64, atomic::Ordering, RwLock};

use once_cell::sync::Lazy;

use super::context::HttpContext;
use super::types::PendingHttpCall;

/// Global context registry for persistent contexts
static CONTEXT_REGISTRY: Lazy<RwLock<ContextRegistry>> =
    Lazy::new(|| RwLock::new(ContextRegistry::new()));

/// Next context ID counter
static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Registry for storing persistent HttpContext instances
pub struct ContextRegistry {
    /// Map from context_id to (module_name, HttpContext)
    contexts: HashMap<u64, StoredContext>,
}

/// A stored context with metadata
pub struct StoredContext {
    /// Module name that owns this context
    pub module_name: String,
    /// The stored HttpContext
    pub context: HttpContext,
    /// Whether this context has pending async operations
    pub has_pending_calls: bool,
}

impl ContextRegistry {
    fn new() -> Self {
        Self {
            contexts: HashMap::new(),
        }
    }
}

/// Allocate a new unique context ID
pub fn allocate_context_id() -> u64 {
    NEXT_CONTEXT_ID.fetch_add(1, Ordering::SeqCst)
}

/// Store a context for later retrieval
///
/// Returns the context ID assigned to the stored context.
pub fn store_context(module_name: &str, context: HttpContext) -> u64 {
    let context_id = allocate_context_id();
    let has_pending = !context.pending_http_calls.is_empty();

    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        registry.contexts.insert(
            context_id,
            StoredContext {
                module_name: module_name.to_string(),
                context,
                has_pending_calls: has_pending,
            },
        );

        ftlog::debug!(
            "[wasm:context] Stored context {} for module '{}' (pending_calls={})",
            context_id,
            module_name,
            has_pending
        );
    }

    context_id
}

/// Retrieve and remove a stored context
pub fn take_context(context_id: u64) -> Option<StoredContext> {
    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        let ctx = registry.contexts.remove(&context_id);
        if ctx.is_some() {
            ftlog::debug!("[wasm:context] Retrieved context {}", context_id);
        }
        ctx
    } else {
        None
    }
}

/// Check if a context exists and has pending calls
pub fn context_has_pending_calls(context_id: u64) -> bool {
    if let Ok(registry) = CONTEXT_REGISTRY.read() {
        registry
            .contexts
            .get(&context_id)
            .map(|sc| sc.has_pending_calls)
            .unwrap_or(false)
    } else {
        false
    }
}

/// Check if a context exists
pub fn context_exists(context_id: u64) -> bool {
    if let Ok(registry) = CONTEXT_REGISTRY.read() {
        registry.contexts.contains_key(&context_id)
    } else {
        false
    }
}

/// Information about a pending HTTP call with context reference
#[derive(Debug, Clone)]
pub struct PendingHttpCallWithContext {
    /// Context ID where the call originated
    pub context_id: u64,
    /// Module name
    pub module_name: String,
    /// Call token
    pub token: u32,
    /// The pending HTTP call data
    pub call: PendingHttpCall,
}

/// Take all pending HTTP calls from all contexts
///
/// Returns a list of pending calls with their context IDs and module names.
/// The calls are removed from the contexts.
pub fn take_all_pending_http_calls() -> Vec<PendingHttpCallWithContext> {
    let mut result = Vec::new();

    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        for (&context_id, stored) in registry.contexts.iter_mut() {
            if stored.has_pending_calls {
                let calls = std::mem::take(&mut stored.context.pending_http_calls);
                for (token, call) in calls {
                    result.push(PendingHttpCallWithContext {
                        context_id,
                        module_name: stored.module_name.clone(),
                        token,
                        call,
                    });
                }
                stored.has_pending_calls = false;
            }
        }
    }

    if !result.is_empty() {
        ftlog::debug!("[wasm:context] Took {} pending HTTP calls", result.len());
    }

    result
}

/// Take pending HTTP calls for a specific module
pub fn take_pending_http_calls_for_module(module_name: &str) -> Vec<PendingHttpCallWithContext> {
    let mut result = Vec::new();

    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        for (&context_id, stored) in registry.contexts.iter_mut() {
            if stored.module_name == module_name && stored.has_pending_calls {
                let calls = std::mem::take(&mut stored.context.pending_http_calls);
                for (token, call) in calls {
                    result.push(PendingHttpCallWithContext {
                        context_id,
                        module_name: module_name.to_string(),
                        token,
                        call,
                    });
                }
                stored.has_pending_calls = false;
            }
        }
    }

    result
}

/// Deliver HTTP call response to a stored context
///
/// Updates the context with the response data. The context can then be
/// used to resume the WASM module execution.
pub fn deliver_http_call_response(
    context_id: u64,
    token: u32,
    response: super::types::HttpCallResponse,
) -> bool {
    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        if let Some(stored) = registry.contexts.get_mut(&context_id) {
            stored.context.http_call_responses.insert(token, response);
            stored.context.current_http_call_token = Some(token);

            ftlog::debug!(
                "[wasm:context] Delivered HTTP call response to context {} token {}",
                context_id,
                token
            );
            return true;
        }
    }

    crate::logging::log_throttled!(
        warn,
        "[wasm:context] Failed to deliver HTTP call response: context {} not found",
        context_id
    );
    false
}

/// Get statistics about stored contexts
pub fn get_context_stats() -> ContextStats {
    if let Ok(registry) = CONTEXT_REGISTRY.read() {
        let total = registry.contexts.len();
        let with_pending = registry
            .contexts
            .values()
            .filter(|c| c.has_pending_calls)
            .count();

        ContextStats {
            total_contexts: total,
            contexts_with_pending_calls: with_pending,
        }
    } else {
        ContextStats::default()
    }
}

/// Remove a context (for cleanup)
pub fn remove_context(context_id: u64) -> bool {
    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        let removed = registry.contexts.remove(&context_id).is_some();
        if removed {
            ftlog::debug!("[wasm:context] Removed context {}", context_id);
        }
        removed
    } else {
        false
    }
}

/// Cleanup expired contexts (contexts older than max_age_secs)
///
/// Note: This is a placeholder - for proper cleanup we'd need timestamps
pub fn cleanup_old_contexts(max_count: usize) {
    if let Ok(mut registry) = CONTEXT_REGISTRY.write() {
        // Simple cleanup: remove oldest contexts if count exceeds max
        if registry.contexts.len() > max_count {
            let excess = registry.contexts.len() - max_count;
            let mut ids_to_remove: Vec<u64> =
                registry.contexts.keys().take(excess).copied().collect();

            for id in ids_to_remove.drain(..) {
                registry.contexts.remove(&id);
            }

            ftlog::debug!("[wasm:context] Cleaned up {} old contexts", excess);
        }
    }
}

/// Statistics about stored contexts
#[derive(Debug, Default, Clone)]
pub struct ContextStats {
    pub total_contexts: usize,
    pub contexts_with_pending_calls: usize,
}

// ============================================================================
// Global Pending HTTP Call Registry
// ============================================================================

/// Global registry for pending HTTP calls (independent of context storage)
/// This allows tick thread to pick up and execute pending calls
static GLOBAL_PENDING_CALLS: RwLock<GlobalPendingCalls> = RwLock::new(GlobalPendingCalls::new());

/// Most calls the global registry holds
// B-971: tick のスレッドは 1 件ずつ（1 件に最大 `http_call_max_timeout_ms`）行うので、遅い上流では要求の数だけ溜まる。gRPC の
// 側（`grpc_executor::MAX_PENDING_GRPC`）と同じ数
pub(super) const MAX_GLOBAL_PENDING_CALLS: usize = 4096;

/// Most bytes (headers, bodies and trailers) the calls in the global registry hold together. A single larger call is
/// accepted while the registry is empty
pub(super) const MAX_GLOBAL_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// The calls waiting for the tick thread, bounded by count and by bytes
struct GlobalPendingCalls {
    calls: Vec<GlobalPendingCall>,
    /// `calls` の [`call_bytes`] の合計
    bytes: usize,
}

impl GlobalPendingCalls {
    const fn new() -> Self {
        Self {
            calls: Vec::new(),
            bytes: 0,
        }
    }

    /// 積む（`size` はその [`call_bytes`]）。件数かバイトの上限を超えるなら、積まずに返す（ロックの外で捨てられるように）
    fn push(&mut self, call: GlobalPendingCall, size: usize) -> Option<GlobalPendingCall> {
        let bytes = self.bytes.saturating_add(size);
        // 1 件だけで上限を超える呼び出しは、ほかに無い時に受ける（その大きさはゲストのメモリの上限で決まる）
        if self.calls.len() >= MAX_GLOBAL_PENDING_CALLS
            || (bytes > MAX_GLOBAL_PENDING_BYTES && !self.calls.is_empty())
        {
            return Some(call);
        }
        self.bytes = bytes;
        self.calls.push(call);
        None
    }

    fn take(&mut self) -> Vec<GlobalPendingCall> {
        self.bytes = 0;
        std::mem::take(&mut self.calls)
    }
}

/// 呼び出し 1 件が溜める量。中身の無い見出しを並べても数えに入るように、組の入れ物も数える
pub(super) fn call_bytes(module_name: &str, c: &PendingHttpCall) -> usize {
    let pairs = c.headers.iter().chain(&c.trailers);
    let fields: usize = pairs
        .map(|p| std::mem::size_of_val(p) + p.0.len() + p.1.len())
        .sum();
    std::mem::size_of::<GlobalPendingCall>()
        + module_name.len()
        + c.upstream.len()
        + c.body.len()
        + fields
}

/// A globally registered pending HTTP call
#[derive(Debug, Clone)]
pub struct GlobalPendingCall {
    /// Module name that initiated the call
    pub module_name: String,
    /// Call token
    pub token: u32,
    /// The pending call data
    pub call: PendingHttpCall,
}

/// Register a pending HTTP call in the global registry
///
/// Everything registered here is executed by the tick thread, so a call that a worker executes must never be
/// registered (B-959: `HttpContext::add_http_call` decides which side runs a call).
///
/// Returns `false`, and drops the call, when the registry is full (4096 calls, or 64 MiB together; B-971).
#[must_use]
pub fn register_global_pending_call(module_name: &str, token: u32, call: PendingHttpCall) -> bool {
    let size = call_bytes(module_name, &call);
    let call = GlobalPendingCall {
        module_name: module_name.to_string(),
        token,
        call,
    };
    let refused = match GLOBAL_PENDING_CALLS.write() {
        Ok(mut registry) => registry.push(call, size),
        Err(_) => Some(call),
    };
    if refused.is_none() {
        ftlog::debug!(
            "[wasm:pending] Registered global pending call for '{}' token {}",
            module_name,
            token
        );
    } else {
        note_dropped_call(module_name);
    }
    refused.is_none()
}

// このスレッドで捨てた呼び出しの数（試験用。メトリクスはプロセスで 1 つなので、並んで走る試験の分が混ざる）
#[cfg(test)]
thread_local!(static DROPPED_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// [`DROPPED_CALLS`]
#[cfg(test)]
pub(super) fn dropped_calls() -> usize {
    DROPPED_CALLS.with(std::cell::Cell::get)
}

/// 上限を超えて捨てた呼び出しを数えて警告する
pub(super) fn note_dropped_call(module_name: &str) {
    #[cfg(test)]
    DROPPED_CALLS.with(|d| d.set(d.get() + 1));
    crate::metrics::inc_wasm_http_call_dropped();
    crate::logging::log_throttled!(
        warn,
        "[wasm:{}] HTTP call dropped: too many calls wait to be sent in the background",
        module_name
    );
}

/// 試験用: `module_name` の登録済みの呼び出しの token（登録は取り出さない。ほかの試験のものに触らない）
#[cfg(test)]
pub(crate) fn global_pending_tokens(module_name: &str) -> Vec<u32> {
    let registry = GLOBAL_PENDING_CALLS
        .read()
        .unwrap_or_else(|e| e.into_inner());
    registry
        .calls
        .iter()
        .filter(|c| c.module_name == module_name)
        .map(|c| c.token)
        .collect()
}

/// Take all globally registered pending HTTP calls
///
/// Returns all pending calls and clears the global registry.
pub fn take_global_pending_calls() -> Vec<GlobalPendingCall> {
    if let Ok(mut registry) = GLOBAL_PENDING_CALLS.write() {
        let calls = registry.take();
        if !calls.is_empty() {
            ftlog::debug!("[wasm:pending] Took {} global pending calls", calls.len());
        }
        calls
    } else {
        Vec::new()
    }
}

/// Get the number of pending HTTP calls in the global registry
pub fn get_global_pending_call_count() -> usize {
    if let Ok(registry) = GLOBAL_PENDING_CALLS.read() {
        registry.calls.len()
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::capabilities::ModuleCapabilities;

    #[test]
    fn test_store_and_retrieve_context() {
        let ctx = HttpContext::new(1, ModuleCapabilities::default());
        let context_id = store_context("test_module", ctx);

        assert!(context_exists(context_id));

        let stored = take_context(context_id);
        assert!(stored.is_some());
        assert_eq!(stored.unwrap().module_name, "test_module");

        // Should be removed now
        assert!(!context_exists(context_id));
    }

    #[test]
    fn test_pending_http_calls() {
        let mut ctx = HttpContext::new(1, ModuleCapabilities::default());
        ctx.pending_http_calls.insert(
            1,
            PendingHttpCall {
                token: 1,
                upstream: "backend".to_string(),
                timeout_ms: 1000,
                headers: vec![],
                body: vec![],
                trailers: vec![],
            },
        );

        let context_id = store_context("test_http_module", ctx);

        let pending = take_all_pending_http_calls();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].context_id, context_id);
        assert_eq!(pending[0].token, 1);
        assert_eq!(pending[0].module_name, "test_http_module");

        // Cleanup
        remove_context(context_id);
    }

    #[test]
    fn test_deliver_response() {
        let ctx = HttpContext::new(1, ModuleCapabilities::default());
        let context_id = store_context("test_response_module", ctx);

        let response = super::super::types::HttpCallResponse {
            status_code: 200,
            headers: vec![],
            body: vec![1, 2, 3],
            trailers: vec![],
        };

        let delivered = deliver_http_call_response(context_id, 42, response);
        assert!(delivered);

        // Verify the response was stored
        let stored = take_context(context_id);
        assert!(stored.is_some());
        let ctx = stored.unwrap().context;
        assert!(ctx.http_call_responses.contains_key(&42));
        assert_eq!(ctx.current_http_call_token, Some(42));
    }

    fn pending(headers: usize, body: usize) -> GlobalPendingCall {
        GlobalPendingCall {
            module_name: "m".to_string(),
            token: 1,
            call: PendingHttpCall {
                token: 1,
                upstream: "u".to_string(),
                timeout_ms: 1000,
                headers: vec![(Vec::new(), Vec::new()); headers],
                body: vec![0; body],
                trailers: vec![],
            },
        }
    }

    fn push(r: &mut GlobalPendingCalls, call: GlobalPendingCall) -> bool {
        let size = call_bytes(&call.module_name, &call.call);
        r.push(call, size).is_none()
    }

    /// B-971: tick のスレッドを待つ呼び出しは、件数の上限で断る。取り出すと空きが戻る
    #[test]
    fn b971_waiting_calls_are_bounded_by_count() {
        let mut r = GlobalPendingCalls::new();
        for round in 0..2 {
            for i in 0..MAX_GLOBAL_PENDING_CALLS {
                assert!(push(&mut r, pending(0, 0)), "round {round}: {i}");
            }
            assert!(!push(&mut r, pending(0, 0)), "round {round}");
            assert_eq!(r.take().len(), MAX_GLOBAL_PENDING_CALLS);
            assert_eq!((r.calls.len(), r.bytes), (0, 0));
        }
    }

    /// B-971: 見出し・本文のバイトの合計の上限でも断る（小さい物は、入る間は受ける）。上限より大きい 1 件は、空の時だけ受ける
    #[test]
    fn b971_waiting_calls_are_bounded_by_bytes() {
        let half = MAX_GLOBAL_PENDING_BYTES / 2;
        let mut r = GlobalPendingCalls::new();
        assert!(push(&mut r, pending(0, half)));
        // 入れ物の分だけ超える
        assert!(!push(&mut r, pending(0, half)));
        assert_eq!(r.calls.len(), 1);
        assert!(push(&mut r, pending(0, half / 2)));
        assert_eq!(r.take().len(), 2);
        assert!(push(&mut r, pending(0, half)));
        r.take();

        // 中身の無い見出しも数える
        let pairs = half / std::mem::size_of::<(Vec<u8>, Vec<u8>)>();
        assert!(push(&mut r, pending(pairs, 0)));
        assert!(!push(&mut r, pending(pairs, 0)));
        r.take();

        assert!(push(&mut r, pending(0, MAX_GLOBAL_PENDING_BYTES + 1)));
        assert!(!push(&mut r, pending(0, 0)));
        r.take();
        assert!(push(&mut r, pending(0, 0)));
        assert!(!push(&mut r, pending(0, MAX_GLOBAL_PENDING_BYTES + 1)));
    }

    #[test]
    fn test_context_stats() {
        let stats = get_context_stats();
        // Just verify it doesn't panic
        // Note: stats.total_contexts is usize, always >= 0
        let _ = stats.total_contexts;
    }
}
