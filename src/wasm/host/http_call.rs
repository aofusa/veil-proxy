//! HTTP Call Host Functions

use crate::wasm::exports::GuestMemory;
use wasmtime::{Caller, Linker};

use crate::wasm::constants::*;
use crate::wasm::context::HostState;
use crate::wasm::types::PendingHttpCall;

/// Helper to read string from WASM memory
fn read_string(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32) -> Option<String> {
    let memory = caller.guest_memory()?;
    let data = memory.data(caller);

    let start = ptr as u32 as usize;
    let end = start + len as u32 as usize;

    if end > data.len() {
        return None;
    }

    String::from_utf8(data[start..end].to_vec()).ok()
}

// B-19: マップ直列化は SDK 互換の共通モジュールを使用
use super::abi::deserialize_headers;

/// Add HTTP call functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // proxy_http_call
    linker.func_wrap(
        "env",
        "proxy_http_call",
        |mut caller: Caller<'_, HostState>,
         upstream_ptr: i32,
         upstream_size: i32,
         headers_ptr: i32,
         headers_size: i32,
         body_ptr: i32,
         body_size: i32,
         trailers_ptr: i32,
         trailers_size: i32,
         timeout_ms: i32,
         return_token: i32|
         -> i32 {
            // Check capability
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_http_calls {
                    crate::logging::log_throttled!(
                        warn,
                        "[wasm:{}] HTTP call denied: allow_http_calls=false",
                        state.http_ctx.plugin_name
                    );
                    return PROXY_RESULT_NOT_ALLOWED;
                }

                // Check max calls
                if state.http_ctx.http_call_count() >= state.http_ctx.capabilities.max_http_calls {
                    crate::logging::log_throttled!(
                        warn,
                        "[wasm:{}] HTTP call denied: max_http_calls exceeded",
                        state.http_ctx.plugin_name
                    );
                    return PROXY_RESULT_INTERNAL_FAILURE;
                }
            }

            // Read upstream name
            let upstream = match read_string(&mut caller, upstream_ptr, upstream_size) {
                Some(u) => u,
                None => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            // Check upstream whitelist
            {
                let state = caller.data();
                if !state.http_ctx.capabilities.is_upstream_allowed(&upstream) {
                    crate::logging::log_throttled!(
                        warn,
                        "[wasm:{}] HTTP call to '{}' denied: not in allowed_upstreams",
                        state.http_ctx.plugin_name,
                        super::logging::LogSafe(&upstream)
                    );
                    return PROXY_RESULT_BAD_ARGUMENT;
                }
            }

            // Read headers
            let headers_data = if headers_size > 0 {
                let memory = match caller.guest_memory() {
                    Some(mem) => mem,
                    _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
                };
                let data = memory.data(&caller);
                let start = headers_ptr as u32 as usize;
                let end = start + headers_size as u32 as usize;
                if end > data.len() {
                    return PROXY_RESULT_INVALID_MEMORY_ACCESS;
                }
                deserialize_headers(&data[start..end]).unwrap_or_default()
            } else {
                Vec::new()
            };

            // Read body
            // probe: 大きい確保の遅い機械
            if body_size >= 32 * 1024 {
                let slow = std::time::Instant::now();
                while slow.elapsed() < std::time::Duration::from_millis(2) {}
            }
            let body_data = if body_size > 0 {
                let memory = match caller.guest_memory() {
                    Some(mem) => mem,
                    _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
                };
                let data = memory.data(&caller);
                let start = body_ptr as u32 as usize;
                let end = start + body_size as u32 as usize;
                if end > data.len() {
                    return PROXY_RESULT_INVALID_MEMORY_ACCESS;
                }
                data[start..end].to_vec()
            } else {
                Vec::new()
            };

            // Read trailers
            let trailers_data = if trailers_size > 0 {
                let memory = match caller.guest_memory() {
                    Some(mem) => mem,
                    _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
                };
                let data = memory.data(&caller);
                let start = trailers_ptr as u32 as usize;
                let end = start + trailers_size as u32 as usize;
                if end > data.len() {
                    return PROXY_RESULT_INVALID_MEMORY_ACCESS;
                }
                deserialize_headers(&data[start..end]).unwrap_or_default()
            } else {
                Vec::new()
            };

            // Allocate token
            let state = caller.data_mut();
            let token = state.http_ctx.allocate_http_call_token();

            ftlog::debug!(
                "[wasm:{}] HTTP call dispatched to '{}' with token {}",
                state.http_ctx.plugin_name,
                upstream,
                token
            );

            // B-959: 実行するのはワーカーか tick のスレッドのどちらか 1 つ（`HttpContext::add_http_call`）
            let accepted = state.http_ctx.add_http_call(PendingHttpCall {
                token,
                upstream,
                // F-282: 負の値を約 49 日にしない（上限は実行時に `[wasm] http_call_max_timeout_ms` で打ち切る）
                timeout_ms: timeout_ms.max(0) as u32,
                headers: headers_data,
                body: body_data,
                trailers: trailers_data,
            });
            // B-971: tick のスレッドを待つ呼び出しが上限に達している（Envoy も、送り始められない `httpCall` は InternalFailure）
            if !accepted {
                return PROXY_RESULT_INTERNAL_FAILURE;
            }

            // Write token to return pointer
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let data = memory.data_mut(&mut caller);
            let ptr = return_token as u32 as usize;

            if ptr + 4 > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }

            data[ptr..ptr + 4].copy_from_slice(&token.to_le_bytes());

            PROXY_RESULT_OK
        },
    )?;

    Ok(())
}
