//! Buffer Host Functions (Body Access)

use crate::wasm::exports::GuestMemory;
use wasmtime::{Caller, Linker};

use crate::wasm::constants::*;
use crate::wasm::context::HostState;

/// Get buffer by type
///
/// F-61: ボディは CoW `BodyBuffer` の共有 `Bytes` を O(1) で取得する
/// （従来は Vec 全体を clone していた）。その他のバッファは従来どおりコピー。
fn get_buffer(state: &HostState, buffer_type: i32) -> Option<bytes::Bytes> {
    match buffer_type {
        HTTP_REQUEST_BODY => Some(state.http_ctx.request_body.share()),
        HTTP_RESPONSE_BODY => Some(state.http_ctx.response_body.share()),
        // F-133: L4 network filter バッファ（HTTP コンテキストでは空のまま未使用）。
        DOWNSTREAM_DATA => Some(state.http_ctx.downstream_data.share()),
        UPSTREAM_DATA => Some(state.http_ctx.upstream_data.share()),
        HTTP_CALL_RESPONSE_BODY => {
            if let Some(token) = state.http_ctx.current_http_call_token {
                state
                    .http_ctx
                    .http_call_responses
                    .get(&token)
                    .map(|r| bytes::Bytes::copy_from_slice(&r.body))
            } else {
                None
            }
        }
        PLUGIN_CONFIGURATION => Some(bytes::Bytes::copy_from_slice(
            &state.http_ctx.plugin_configuration,
        )),
        VM_CONFIGURATION => Some(bytes::Bytes::copy_from_slice(
            &state.http_ctx.vm_configuration,
        )),
        // F-134: gRPC 受信メッセージ本体（proxy_on_grpc_receive 呼び出し前に
        // engine.rs が書き込む）。
        #[cfg(feature = "grpc")]
        GRPC_RECEIVE_BUFFER => Some(state.http_ctx.grpc_receive_message.clone()),
        // F-134: `CallData` は host が Wasm ゲストの `proxy_on_foreign_function` を
        // 呼び出す経路（veil 未実装、下記チケット参照）専用のバッファで、veil では
        // 常に空。認識しない型として BadArgument を返すのは不適合だったため、
        // 「型として認識するが常に空」を返す（Empty 相当の 0 バイト、trap しない）。
        // docs/backlog/features/F-138-proxy-wasm-buffer-maptype-gaps.md
        CALL_DATA => Some(bytes::Bytes::new()),
        _ => None,
    }
}

/// [`get_buffer`] の長さだけ（中身を写さない）
fn buffer_len(state: &HostState, buffer_type: i32) -> Option<usize> {
    let ctx = &state.http_ctx;
    match buffer_type {
        HTTP_REQUEST_BODY => Some(ctx.request_body.len()),
        HTTP_RESPONSE_BODY => Some(ctx.response_body.len()),
        DOWNSTREAM_DATA => Some(ctx.downstream_data.len()),
        UPSTREAM_DATA => Some(ctx.upstream_data.len()),
        HTTP_CALL_RESPONSE_BODY => ctx
            .current_http_call_token
            .and_then(|token| ctx.http_call_responses.get(&token))
            .map(|r| r.body.len()),
        PLUGIN_CONFIGURATION => Some(ctx.plugin_configuration.len()),
        VM_CONFIGURATION => Some(ctx.vm_configuration.len()),
        #[cfg(feature = "grpc")]
        GRPC_RECEIVE_BUFFER => Some(ctx.grpc_receive_message.len()),
        CALL_DATA => Some(0),
        _ => None,
    }
}

/// Check read capability for buffer type
fn check_read_capability(state: &HostState, buffer_type: i32) -> bool {
    match buffer_type {
        HTTP_REQUEST_BODY => state.http_ctx.capabilities.allow_request_body_read,
        HTTP_RESPONSE_BODY => state.http_ctx.capabilities.allow_response_body_read,
        DOWNSTREAM_DATA => state.http_ctx.capabilities.allow_downstream_data_read,
        UPSTREAM_DATA => state.http_ctx.capabilities.allow_upstream_data_read,
        HTTP_CALL_RESPONSE_BODY => state.http_ctx.capabilities.allow_http_calls,
        #[cfg(feature = "grpc")]
        GRPC_RECEIVE_BUFFER => state.http_ctx.capabilities.allow_http_calls,
        PLUGIN_CONFIGURATION | VM_CONFIGURATION => true, // Always allowed
        // CallData は中身が常に空でセキュリティ上の意味を持たないため常に許可する。
        CALL_DATA => true,
        _ => false,
    }
}

/// Check write capability for buffer type
fn check_write_capability(state: &HostState, buffer_type: i32) -> bool {
    match buffer_type {
        HTTP_REQUEST_BODY => state.http_ctx.capabilities.allow_request_body_write,
        HTTP_RESPONSE_BODY => state.http_ctx.capabilities.allow_response_body_write,
        DOWNSTREAM_DATA => state.http_ctx.capabilities.allow_downstream_data_write,
        UPSTREAM_DATA => state.http_ctx.capabilities.allow_upstream_data_write,
        _ => false,
    }
}

/// F-134 適合度修正: 書き込み可能な BufferType（0-3）かどうか。
///
/// veil 独自拡張の `NOT_ALLOWED(13)` は「capability による拒否」専用に限定する
/// （`src/wasm/constants.rs` 参照）。読み取り専用 BufferType（HttpCallResponseBody=4 /
/// GrpcReceiveBuffer=5 / VmConfiguration=6 / PluginConfiguration=7）や CallData=8、
/// 未知の BufferType への書き込みは capability の有無に関わらず仕様上
/// `BadArgument(2)` であるべきなので、capability チェックより前にこの判定を行う。
fn is_writable_buffer_type(buffer_type: i32) -> bool {
    matches!(
        buffer_type,
        HTTP_REQUEST_BODY | HTTP_RESPONSE_BODY | DOWNSTREAM_DATA | UPSTREAM_DATA
    )
}

/// F-134 適合度修正: host が認識する BufferType（0-8）かどうか。
///
/// 未知の BufferType（例: 99）は capability の有無に関わらず `BadArgument(2)`。
/// capability チェックの `_ => false` 分岐に落ちて `NOT_ALLOWED(13)` を返すのは
/// veil 拡張の誤用（NOT_ALLOWED は capability 拒否専用）なので、認識判定を
/// capability チェックより前に行う。
fn is_known_buffer_type(buffer_type: i32) -> bool {
    matches!(
        buffer_type,
        HTTP_REQUEST_BODY
            | HTTP_RESPONSE_BODY
            | DOWNSTREAM_DATA
            | UPSTREAM_DATA
            | HTTP_CALL_RESPONSE_BODY
            | GRPC_RECEIVE_BUFFER
            | VM_CONFIGURATION
            | PLUGIN_CONFIGURATION
            | CALL_DATA
    )
}

/// Helper to write to WASM memory
fn write_to_wasm(caller: &mut Caller<'_, HostState>, ptr: i32, data: &[u8]) -> bool {
    let memory = match caller.guest_memory() {
        Some(mem) => mem,
        _ => return false,
    };

    let mem_data = memory.data_mut(caller);
    let start = ptr as u32 as usize;
    let end = start + data.len();

    if end > mem_data.len() {
        return false;
    }

    mem_data[start..end].copy_from_slice(data);
    true
}

/// Add buffer functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // proxy_get_buffer_bytes
    // ゲストのアロケータを今のファイバーの上で呼ぶ同期のホスト関数（F-318。`exports::allocate_guest_memory`）
    linker.func_wrap(
        "env",
        "proxy_get_buffer_bytes",
        |mut caller: Caller<'_, HostState>,
         buffer_type: i32,
         start: i32,
         max_size: i32,
         return_buffer_ptr: i32,
         return_buffer_size: i32|
         -> anyhow::Result<i32> {
            let state = caller.data();

            // F-134: 未知の BufferType は capability に関わらず BadArgument
            // （NOT_ALLOWED は capability 拒否専用の veil 拡張のため誤用しない）。
            if !is_known_buffer_type(buffer_type) {
                return Ok(PROXY_RESULT_BAD_ARGUMENT);
            }

            // Check capability
            if !check_read_capability(state, buffer_type) {
                return Ok(PROXY_RESULT_NOT_ALLOWED);
            }

            // F-61: ボディは Bytes の参照カウント共有で取得（deep copy なし）
            let buffer = match get_buffer(state, buffer_type) {
                Some(b) => b,
                None => return Ok(PROXY_RESULT_BAD_ARGUMENT),
            };

            // Calculate range
            let start_idx = start as u32 as usize;
            let end_idx = std::cmp::min(start_idx + max_size as u32 as usize, buffer.len());

            if start_idx > buffer.len() {
                return Ok(PROXY_RESULT_BAD_ARGUMENT);
            }

            let slice = &buffer[start_idx..end_idx];
            let size = slice.len();

            if size == 0 {
                // Write null pointer and zero size
                let memory = match caller.guest_memory() {
                    Some(mem) => mem,
                    _ => return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS),
                };

                let data = memory.data_mut(&mut caller);
                let ptr_offset = return_buffer_ptr as u32 as usize;
                let size_offset = return_buffer_size as u32 as usize;

                if ptr_offset + 4 > data.len() || size_offset + 4 > data.len() {
                    return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS);
                }

                data[ptr_offset..ptr_offset + 4].copy_from_slice(&0i32.to_le_bytes());
                data[size_offset..size_offset + 4].copy_from_slice(&0i32.to_le_bytes());

                return Ok(PROXY_RESULT_OK);
            }

            // Allocate memory in WASM
            let ptr = match crate::wasm::exports::allocate_guest_memory(&mut caller, size)? {
                Some(p) => p,
                None => return Ok(PROXY_RESULT_INTERNAL_FAILURE),
            };

            // Write buffer data
            if !write_to_wasm(&mut caller, ptr, slice) {
                return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS);
            }

            // Write return values
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS),
            };

            let data = memory.data_mut(&mut caller);
            let ptr_offset = return_buffer_ptr as u32 as usize;
            let size_offset = return_buffer_size as u32 as usize;

            if ptr_offset + 4 > data.len() || size_offset + 4 > data.len() {
                return Ok(PROXY_RESULT_INVALID_MEMORY_ACCESS);
            }

            data[ptr_offset..ptr_offset + 4].copy_from_slice(&ptr.to_le_bytes());
            data[size_offset..size_offset + 4].copy_from_slice(&(size as i32).to_le_bytes());

            Ok(PROXY_RESULT_OK)
        },
    )?;

    // proxy_get_buffer_status（B-997。長さと、常に 0 のフラグを返す。意味は proxy-wasm-cpp-host と同じ）
    linker.func_wrap(
        "env",
        "proxy_get_buffer_status",
        |mut caller: Caller<'_, HostState>,
         buffer_type: i32,
         return_length_ptr: i32,
         return_flags_ptr: i32|
         -> i32 {
            if !is_known_buffer_type(buffer_type) {
                return PROXY_RESULT_BAD_ARGUMENT;
            }
            let state = caller.data();
            if !check_read_capability(state, buffer_type) {
                return PROXY_RESULT_NOT_ALLOWED;
            }
            let Some(length) = buffer_len(state, buffer_type) else {
                return PROXY_RESULT_NOT_FOUND;
            };
            let Some(memory) = caller.guest_memory() else {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            };
            let length = (length as u32).to_le_bytes();
            if memory
                .write(&mut caller, return_length_ptr as u32 as usize, &length)
                .is_err()
                || memory
                    .write(&mut caller, return_flags_ptr as u32 as usize, &[0; 4])
                    .is_err()
            {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }
            PROXY_RESULT_OK
        },
    )?;

    // proxy_set_buffer_bytes
    linker.func_wrap(
        "env",
        "proxy_set_buffer_bytes",
        |mut caller: Caller<'_, HostState>,
         buffer_type: i32,
         start: i32,
         size: i32,
         value_ptr: i32,
         value_size: i32|
         -> i32 {
            // F-134: 読み取り専用/未知の BufferType は capability に関わらず BadArgument
            if !is_writable_buffer_type(buffer_type) {
                return PROXY_RESULT_BAD_ARGUMENT;
            }
            // Check capability
            {
                let state = caller.data();
                if !check_write_capability(state, buffer_type) {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
            }

            // Read value from WASM memory
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let data = memory.data(&caller);
            let start_idx = value_ptr as u32 as usize;
            let end_idx = start_idx + value_size as u32 as usize;

            if end_idx > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }

            let value = data[start_idx..end_idx].to_vec();

            // Get mutable buffer
            // F-61: CoW — モジュールが書き込む時のみ Owned(Vec) へ昇格する
            let state = caller.data_mut();
            let buffer = match buffer_type {
                HTTP_REQUEST_BODY => state.http_ctx.request_body.to_mut(),
                HTTP_RESPONSE_BODY => state.http_ctx.response_body.to_mut(),
                DOWNSTREAM_DATA => state.http_ctx.downstream_data.to_mut(),
                UPSTREAM_DATA => state.http_ctx.upstream_data.to_mut(),
                _ => return PROXY_RESULT_BAD_ARGUMENT,
            };

            let start_pos = start as u32 as usize;

            // Handle replacement
            if start_pos > buffer.len() {
                return PROXY_RESULT_BAD_ARGUMENT;
            }
            // B-320: 置き換える範囲はバッファの終わりで切る（Envoy と同じ）。以前はゲストの `size`
            // （最大 4GiB）までバッファを 0 で埋めて伸ばしてから捨てていて、ゲストのメモリの上限と
            // 関係なくホストのヒープを確保できた（F21）
            let end_pos = start_pos
                .saturating_add(size as u32 as usize)
                .min(buffer.len());

            // Replace range with new value
            let mut new_buffer =
                Vec::with_capacity(start_pos + value.len() + buffer.len() - end_pos);
            new_buffer.extend_from_slice(&buffer[..start_pos]);
            new_buffer.extend_from_slice(&value);
            if end_pos < buffer.len() {
                new_buffer.extend_from_slice(&buffer[end_pos..]);
            }

            *buffer = new_buffer;

            // Mark as modified
            match buffer_type {
                HTTP_REQUEST_BODY => {
                    state.http_ctx.request_body_modified = true;
                }
                HTTP_RESPONSE_BODY => {
                    state.http_ctx.response_body_modified = true;
                }
                DOWNSTREAM_DATA => {
                    state.http_ctx.downstream_data_modified = true;
                }
                UPSTREAM_DATA => {
                    state.http_ctx.upstream_data_modified = true;
                }
                _ => {}
            }

            PROXY_RESULT_OK
        },
    )?;

    Ok(())
}
