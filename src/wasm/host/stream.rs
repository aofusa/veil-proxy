//! Stream Control Host Functions

use crate::wasm::exports::GuestMemory;
use wasmtime::{Caller, Linker};

// B-19: マップ直列化は SDK 互換の共通モジュールを使用
use super::abi::{pairs_hint, visit_headers};
use crate::wasm::constants::*;
use crate::wasm::context::HostState;
use crate::wasm::types::LocalResponse;

/// Add stream control functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // proxy_continue_stream
    linker.func_wrap(
        "env",
        "proxy_continue_stream",
        |mut caller: Caller<'_, HostState>, _stream_type: i32| -> i32 {
            // B-320: Pause の後で再開したかを記録する（`FilterEngine::settle` が見る）
            caller.data_mut().http_ctx.stream_resumed = true;
            PROXY_RESULT_OK
        },
    )?;

    // proxy_close_stream
    // F-133: network filter（L4）が接続クローズを要求する経路。Proxy-Wasm ABI の
    // Action（Continue/Pause）には Close が無いため、host 関数呼び出しでフラグを立て、
    // FilterEngine 側で `HttpContext::close_requested` を確認してクローズを決定する。
    linker.func_wrap(
        "env",
        "proxy_close_stream",
        |mut caller: Caller<'_, HostState>, _stream_type: i32| -> i32 {
            let state = caller.data_mut();
            state.http_ctx.close_requested = true;
            PROXY_RESULT_OK
        },
    )?;

    // proxy_send_local_response
    linker.func_wrap(
        "env",
        "proxy_send_local_response",
        |mut caller: Caller<'_, HostState>,
         status_code: i32,
         details_ptr: i32,
         details_size: i32,
         body_ptr: i32,
         body_size: i32,
         headers_ptr: i32,
         headers_size: i32,
         _grpc_status: i32|
         -> i32 {
            // Check capability
            // B-564: details はルートのどれかのモジュールが `response.code_details` を読めるときだけ持つ（読めなければ
            // 確保しない。要求の属性の無い context〈メッシュ・試験〉は持つ）
            let keep_details = {
                let state = caller.data();
                if !state.http_ctx.capabilities.allow_send_local_response {
                    return PROXY_RESULT_NOT_ALLOWED;
                }
                state
                    .http_ctx
                    .request_info
                    .as_ref()
                    .is_none_or(|i| i.attrs & crate::wasm::attr_group::DETAILS != 0)
            };

            // Read body from WASM memory
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            let data = memory.data(&caller);

            // Read body
            let body = if body_size > 0 {
                let start = body_ptr as u32 as usize;
                let end = start + body_size as u32 as usize;
                if end > data.len() {
                    return PROXY_RESULT_INVALID_MEMORY_ACCESS;
                }
                data[start..end].to_vec()
            } else {
                Vec::new()
            };

            // Read headers
            let (headers, close) = if headers_size > 0 {
                let start = headers_ptr as u32 as usize;
                let end = start + headers_size as u32 as usize;
                if end > data.len() {
                    return PROXY_RESULT_INVALID_MEMORY_ACCESS;
                }
                local_response_headers(&data[start..end])
            } else {
                (Vec::new(), false)
            };
            // `response.code_details` になる details（SDK の `status_code_details`。Envoy と同じく空白は `_` にする）。
            // 範囲は読むかどうかにかかわらず確かめる
            let details: &[u8] = if details_size == 0 {
                b""
            } else {
                let start = details_ptr as u32 as usize;
                match start
                    .checked_add(details_size as u32 as usize)
                    .and_then(|end| data.get(start..end))
                {
                    Some(d) => d,
                    None => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
                }
            };
            // 範囲外のステータスは 500（u16 への切り詰めで 0 や別の値にしない）。ローカル応答は最後の応答なので 1xx も
            // 範囲外（B-725。以前は 1xx をそのまま送り、HTTP/2 は END_STREAM の付いた 1xx の HEADERS〈malformed〉、HTTP/1.1 の
            // クライアントは最後の応答を待ち続けた）
            let status_code = if (200..=599).contains(&status_code) {
                status_code as u16
            } else {
                500
            };

            // `response.code_details`（B-564）: ローカル応答の値には持たず、context に置く（エンジンがローカル応答を取り出す
            // ところで要求の並びへ渡す。この後で同じフィルタが読めばこの値。Envoy の `sendLocalReply` も details をすぐ置く）
            let details =
                keep_details.then(|| crate::wasm::types::CodeDetails::from_filter(details));

            // Set local response
            let state = caller.data_mut();
            if details.is_some() {
                state.http_ctx.code_details = details;
            }
            state.http_ctx.local_response = Some(LocalResponse {
                status_code,
                headers,
                body,
                close,
            });

            PROXY_RESULT_OK
        },
    )?;

    // proxy_set_effective_context
    linker.func_wrap(
        "env",
        "proxy_set_effective_context",
        |mut caller: Caller<'_, HostState>, context_id: i32| -> i32 {
            let state = caller.data_mut();
            state.http_ctx.context_id = context_id;
            PROXY_RESULT_OK
        },
    )?;

    // proxy_done
    linker.func_wrap(
        "env",
        "proxy_done",
        |_caller: Caller<'_, HostState>| -> i32 { PROXY_RESULT_OK },
    )?;

    // proxy_set_tick_period_milliseconds
    // Sets the timer period for periodic on_tick callbacks
    // Currently stores the value but tick callbacks are not yet implemented
    linker.func_wrap(
        "env",
        "proxy_set_tick_period_milliseconds",
        |mut caller: Caller<'_, HostState>, period_ms: i32| -> i32 {
            let state = caller.data_mut();
            state.http_ctx.tick_period_ms = period_ms as u32;
            if period_ms > 0 {
                ftlog::debug!("WASM module requested tick period: {}ms", period_ms);
            }
            PROXY_RESULT_OK
        },
    )?;

    // proxy_get_status
    // Returns the status code and message from an HTTP call or gRPC response
    // Typically called in proxy_on_http_call_response or proxy_on_grpc_close callbacks
    linker.func_wrap(
        "env",
        "proxy_get_status",
        |mut caller: Caller<'_, HostState>,
         return_status_code_ptr: i32,
         return_status_msg_ptr: i32,
         return_status_msg_size_ptr: i32|
         -> i32 {
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return PROXY_RESULT_INVALID_MEMORY_ACCESS,
            };

            // Get the current HTTP call response status if available
            let status_code = {
                let state = caller.data();
                if let Some(token) = state.http_ctx.current_http_call_token {
                    state
                        .http_ctx
                        .http_call_responses
                        .get(&token)
                        .map(|r| r.status_code as u32)
                        .unwrap_or(0)
                } else {
                    state.http_ctx.response_status as u32
                }
            };

            // Write status code
            let data = memory.data_mut(&mut caller);
            let ptr = return_status_code_ptr as u32 as usize;
            if ptr + 4 > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }
            data[ptr..ptr + 4].copy_from_slice(&status_code.to_le_bytes());

            // For message, write empty string (no message stored currently)
            let _msg_ptr = return_status_msg_ptr as u32 as usize;
            let msg_size_ptr = return_status_msg_size_ptr as u32 as usize;
            if msg_size_ptr + 4 > data.len() {
                return PROXY_RESULT_INVALID_MEMORY_ACCESS;
            }
            // Write size = 0 (no message)
            data[msg_size_ptr..msg_size_ptr + 4].copy_from_slice(&0u32.to_le_bytes());

            PROXY_RESULT_OK
        },
    )?;

    // Note: proxy_get_current_time_nanoseconds is defined in logging.rs

    Ok(())
}

/// `proxy_send_local_response` のヘッダ（直列化した表）を、どのプロトコルでもそのまま書ける形で取り出す。モジュールの返す
/// ヘッダはそのままクライアントへ書かれるので、名前は小文字にし（HTTP/2・HTTP/3 は大文字を PROTOCOL_ERROR にする）、
/// 次の組は捨てる。表が壊れていれば空（今までと同じ）。ゲストのメモリから 1 回の走査で取り出し、捨てる組は写さない（F-330）。
///
/// - フィールドとして書けない組: 名前が token でない（空・空白・`:` を含む。疑似ヘッダの `:status` 等も。B-724）、値に HTAB
///   以外の制御文字（0x00〜0x08・0x0a〜0x1f・0x7f）がある（B-745）。値の前後の SP・HTAB は除く（B-745。写す範囲を狭める
///   だけで確保しない。HTTP/1.1 では同じ意味〈OWS〉で、HTTP/2・HTTP/3 では前後の空白は malformed）
/// - 枠付けと接続のヘッダ（B-736）: `content-length`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・
///   `te`・`trailer`。枠付けはどの書き手も送る本文から決める。`connection` も捨て、値に `close` の token があれば戻り値の
///   2 つ目（閉じる求め）を立てる（HTTP/1.1 の書き手は応答の後に閉じ、自分の `Connection: close` を書く。HTTP/2・HTTP/3 は
///   見ない）
// B-724: 以前は CR・LF・NUL だけを見た。`content-length `（後ろに空白）・`x:y`・`:status` の名前も通り、書き手は名前が
// 合うものだけを自分の値に置き換えるので、HTTP/1.1 は書き手の `content-length` の隣に `content-length : 3` を書き、HTTP/2 は
// 通常のヘッダの後ろに疑似ヘッダを置いた（malformed）
// B-736: 以前は名前が token なら枠付けのヘッダも通した。HTTP/1.1 は書き手の `Content-Length` の隣に `transfer-encoding:
// chunked` を書き、プラグインの `content-length` があると書き手は自分の値を書かず、送る本文と食い違った。HTTP/2・HTTP/3 は
// 接続ごとのヘッダを HEADERS に載せた（malformed。RFC 9113 §8.2.2・RFC 9114 §4.2）
// B-745: 以前は値の前後の空白・CR LF NUL 以外の制御文字も通し、HTTP/2・HTTP/3 では malformed な HEADERS になった
fn local_response_headers(data: &[u8]) -> (Vec<(Vec<u8>, Vec<u8>)>, bool) {
    let mut headers = Vec::with_capacity(pairs_hint(data));
    let mut close = false;
    let complete = visit_headers(data, |name, value| {
        let value = trim_sp_htab(value);
        if !crate::http_utils::is_writable_h1_field(name, value) || has_ctl(value) {
            return;
        }
        if name.eq_ignore_ascii_case(b"connection") {
            close |= crate::http_utils::has_token(value, b"close");
            return;
        }
        if is_framing_field(name) {
            return;
        }
        headers.push((name.to_ascii_lowercase(), value.to_vec()));
    });
    if !complete {
        return (Vec::new(), false);
    }
    (headers, close)
}

/// ローカル応答から捨てる枠付けと接続のヘッダ（`connection` 以外。B-736）
#[inline]
fn is_framing_field(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"content-length")
        || name.eq_ignore_ascii_case(b"transfer-encoding")
        || name.eq_ignore_ascii_case(b"keep-alive")
        || name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"upgrade")
        || name.eq_ignore_ascii_case(b"te")
        || name.eq_ignore_ascii_case(b"trailer")
}

/// 前後の SP・HTAB を除いた部分（B-745。ほかの空白〈CR・LF 等〉は残して [`has_ctl`] が捨てる）
#[inline]
fn trim_sp_htab(v: &[u8]) -> &[u8] {
    let ows = |b: &u8| *b == b' ' || *b == b'\t';
    let start = v.iter().position(|b| !ows(b)).unwrap_or(v.len());
    let end = v.iter().rposition(|b| !ows(b)).map_or(start, |i| i + 1);
    &v[start..end]
}

/// HTAB 以外の制御文字（0x00〜0x08・0x0a〜0x1f・0x7f）を含むか（B-745。RFC 9110 §5.5 の field-value に無い）
#[inline]
fn has_ctl(v: &[u8]) -> bool {
    v.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

#[cfg(test)]
mod local_response_tests {
    use super::local_response_headers;
    use crate::wasm::host::abi::serialize_headers;

    #[test]
    fn local_response_headers_are_lowercased_and_injection_free() {
        let map = serialize_headers(&[
            (b"X-Blocked".to_vec(), b"1".to_vec()),
            (b"x-evil".to_vec(), b"a\r\nset-cookie: x".to_vec()),
            (b"bad\nname".to_vec(), b"v".to_vec()),
            (Vec::new(), b"v".to_vec()),
            (b"x-nul".to_vec(), b"a\0b".to_vec()),
            (b"Content-Type".to_vec(), b"text/plain".to_vec()),
            (b"x-cr".to_vec(), b"a\rb".to_vec()),
            (b"x-lf".to_vec(), b"a\nb".to_vec()),
            (b"bad\rname".to_vec(), b"v".to_vec()),
            (b"bad\0name".to_vec(), b"v".to_vec()),
            // 値の ASCII でないバイトはそのまま（obs-text）
            (b"X-Utf8".to_vec(), b"\xC3\x84".to_vec()),
        ]);
        assert_eq!(
            local_response_headers(&map).0,
            vec![
                (b"x-blocked".to_vec(), b"1".to_vec()),
                (b"content-type".to_vec(), b"text/plain".to_vec()),
                (b"x-utf8".to_vec(), b"\xC3\x84".to_vec()),
            ]
        );
    }

    /// B-724: 名前が token でない組（後ろに空白のある `content-length `・`:` を含む名前・疑似ヘッダ・空白・ASCII でない名前）は
    /// 捨てる（書き手は名前の合う `content-length` 等だけを自分の値に置き換えるので、残すと HTTP/1.1 は 2 つ目の長さに見える
    /// 行を、HTTP/2 は通常のヘッダの後ろの疑似ヘッダを送った）。token の名前（大文字・記号を含む）と値はそのまま
    #[test]
    fn local_response_headers_keep_only_field_names() {
        let map = serialize_headers(&[
            (b"content-length ".to_vec(), b"3".to_vec()),
            (b" content-type".to_vec(), b"text/html".to_vec()),
            (b"x:y".to_vec(), b"1".to_vec()),
            (b":status".to_vec(), b"200".to_vec()),
            (b":path".to_vec(), b"/admin".to_vec()),
            (b"a b".to_vec(), b"1".to_vec()),
            (b"x-\xC3\x84".to_vec(), b"1".to_vec()),
            (b"x-tab\t".to_vec(), b"1".to_vec()),
            (b"X-Wasm_Ok.1!#$%&'*+^`|~".to_vec(), b"v".to_vec()),
            (b"Content-Type".to_vec(), b"application/json".to_vec()),
            (b"www-authenticate".to_vec(), b"Bearer realm=\"x\"".to_vec()),
            (b"x-empty".to_vec(), Vec::new()),
        ]);
        assert_eq!(
            local_response_headers(&map).0,
            vec![
                (b"x-wasm_ok.1!#$%&'*+^`|~".to_vec(), b"v".to_vec()),
                (b"content-type".to_vec(), b"application/json".to_vec()),
                (b"www-authenticate".to_vec(), b"Bearer realm=\"x\"".to_vec()),
                (b"x-empty".to_vec(), Vec::new()),
            ]
        );
    }

    // 壊れた表はヘッダ無し（途中まで読めた組も使わない。今までと同じ）
    #[test]
    fn a_broken_map_gives_no_headers() {
        let mut map = serialize_headers(&[
            (b"x-a".to_vec(), b"1".to_vec()),
            (b"x-b".to_vec(), b"2".to_vec()),
        ]);
        map.truncate(map.len() - 2);
        assert_eq!(local_response_headers(&map), (Vec::new(), false));
        assert_eq!(local_response_headers(&[1, 0]), (Vec::new(), false));
        assert_eq!(local_response_headers(&[]), (Vec::new(), false));
        // 収まらない組の数（確保もしない）
        let mut big = vec![0u8; 1 << 16];
        big[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let (none, close) = local_response_headers(&big);
        assert!(none.is_empty() && none.capacity() == 0 && !close);
        // 壊れた表の `connection: close` は閉じる求めにしない（ヘッダ無しと同じ）
        let mut map = serialize_headers(&[
            (b"connection".to_vec(), b"close".to_vec()),
            (b"x-b".to_vec(), b"2".to_vec()),
        ]);
        map.truncate(map.len() - 2);
        assert_eq!(local_response_headers(&map), (Vec::new(), false));
    }

    /// B-736: 枠付けと接続のヘッダ（`content-length`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・
    /// `trailer`。名前の大文字小文字によらず）は捨てる（書き手が送る本文から決める）。`connection` も捨て、値に `close` の
    /// token があれば閉じる求めを立てる（ほかの token だけなら立てない）。`proxy-authenticate` 等ほかの名前は残す
    #[test]
    fn local_response_framing_fields_are_dropped_and_close_is_recorded() {
        let map = serialize_headers(&[
            (b"Content-Length".to_vec(), b"99".to_vec()),
            (b"transfer-encoding".to_vec(), b"chunked".to_vec()),
            (b"Keep-Alive".to_vec(), b"timeout=5".to_vec()),
            (b"proxy-connection".to_vec(), b"keep-alive".to_vec()),
            (b"upgrade".to_vec(), b"h2c".to_vec()),
            (b"TE".to_vec(), b"trailers".to_vec()),
            (b"trailer".to_vec(), b"x-t".to_vec()),
            (b"Connection".to_vec(), b"x-foo, Close".to_vec()),
            (b"proxy-authenticate".to_vec(), b"Basic".to_vec()),
            (b"x-ok".to_vec(), b"1".to_vec()),
        ]);
        assert_eq!(
            local_response_headers(&map),
            (
                vec![
                    (b"proxy-authenticate".to_vec(), b"Basic".to_vec()),
                    (b"x-ok".to_vec(), b"1".to_vec()),
                ],
                true
            )
        );
        for value in [&b"keep-alive"[..], b"x-foo, upgrade", b"closed", b""] {
            let map = serialize_headers(&[
                (b"connection".to_vec(), value.to_vec()),
                (b"x-ok".to_vec(), b"1".to_vec()),
            ]);
            assert_eq!(
                local_response_headers(&map),
                (vec![(b"x-ok".to_vec(), b"1".to_vec())], false),
                "{value:?}"
            );
        }
        // 書けない値の `connection`（制御文字）は捨てるだけで閉じる求めにしない
        let map = serialize_headers(&[(b"connection".to_vec(), b"close\x01".to_vec())]);
        assert_eq!(local_response_headers(&map), (Vec::new(), false));
    }

    /// B-745: 値の前後の SP・HTAB は除き（中の HTAB・SP は残す）、HTAB 以外の制御文字（0x00〜0x08・0x0a〜0x1f・0x7f）の
    /// ある組は捨てる。空白だけの値は空の値になる。ASCII でないバイト（obs-text）は残す
    #[test]
    fn local_response_values_are_trimmed_and_control_characters_dropped() {
        let mut pairs = vec![
            (b"x-pad".to_vec(), b" \t v \t".to_vec()),
            (b"x-in".to_vec(), b"a\tb c".to_vec()),
            (b"x-blank".to_vec(), b" \t ".to_vec()),
            (b"x-hi".to_vec(), b" \xC3\x84".to_vec()),
            (b"x-del".to_vec(), b"a\x7fb".to_vec()),
            (b"x-ff".to_vec(), b"v\x0c".to_vec()),
            (b"x-vt".to_vec(), b"\x0bv".to_vec()),
        ];
        for b in (0u8..0x20).filter(|&b| b != b'\t') {
            pairs.push((format!("x-c{b:02x}").into_bytes(), vec![b'a', b, b'b']));
        }
        let map = serialize_headers(&pairs);
        assert_eq!(
            local_response_headers(&map),
            (
                vec![
                    (b"x-pad".to_vec(), b"v".to_vec()),
                    (b"x-in".to_vec(), b"a\tb c".to_vec()),
                    (b"x-blank".to_vec(), Vec::new()),
                    (b"x-hi".to_vec(), b"\xC3\x84".to_vec()),
                ],
                false
            )
        );
    }
}
