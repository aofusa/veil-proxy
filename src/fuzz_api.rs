//! cargo-fuzz 向けの薄い公開 API（ホットパス外）。

/// HTTP/1 ヘッダー名・値の境界検証（RFC 7230 token / injection 防止）。
#[inline]
pub fn validate_http_header_boundary(name: &[u8], value: &[u8]) -> bool {
    crate::http_utils::is_valid_header_name(name) && crate::http_utils::is_valid_header_value(value)
}

/// HTTP リクエストスマグリング分類（B-23 デシンク防御）のファジング（ホットパス外）。
///
/// `classify_request_framing` はフロントエンド／バックエンドの本文長解釈を一致させ、
/// CL.TE / TE.CL デシンクを塞ぐ **信頼境界の関門**である。外部から HTTP ヘッダーで
/// 任意の Content-Length / Transfer-Encoding 組み合わせが到達し得る。
///
/// 本エントリは `data` を改行区切りのヘッダーブロックとみなして `(name, value)` へ分解し、
/// 分類器に通す。任意入力で **panic せず**、かつ **反スマグリング不変条件**（Content-Length と
/// Transfer-Encoding が同時に存在するなら必ず拒否 = `Err`。`Ok` になればデシンクの温床）を
/// 満たすことを検証する。ファザーは戻り値を捨て、クラッシュ / assert 失敗だけを不具合として扱う。
pub fn http_request_smuggling_smoke(data: &[u8]) {
    use crate::http_utils::classify_request_framing;

    let mut headers: Vec<(&[u8], &[u8])> = Vec::new();
    let mut saw_content_length = false;
    let mut saw_transfer_encoding = false;

    for line in data.split(|&b| b == b'\n') {
        // CR を落とし、空行はスキップ（ヘッダー終端相当）。
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(idx) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = line[..idx].trim_ascii();
        let value = line[idx + 1..].trim_ascii();
        if name.eq_ignore_ascii_case(b"content-length") {
            saw_content_length = true;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            saw_transfer_encoding = true;
        }
        headers.push((name, value));
    }

    let result = classify_request_framing(headers.iter().copied());

    // 反スマグリング不変条件: CL と TE が両方存在するなら必ず拒否されねばならない。
    if saw_content_length && saw_transfer_encoding {
        assert!(
            result.is_err(),
            "CL+TE combination must be rejected (anti-desync invariant); headers={headers:?}"
        );
    }
    // それ以外は Ok/Err どちらでも良い（panic しないことが主目的）。
    let _ = result;
}

/// WASM モジュールバイト列の検証・コンパイル境界のスモークファジング（ホットパス外）。
///
/// Proxy-Wasm では信頼できない `.wasm` バイト列が wasmtime のバリデータ/コンパイラへ
/// 渡される。任意バイト列でパニックや UB を起こさず、必ず `Ok`/`Err` を返して
/// グレースフルに拒否することを検証するためのエントリポイント。
///
/// 返値はコンパイルが成功したか（`Ok`）。ファザーは戻り値を捨て、
/// クラッシュ（panic / SIGABRT / sanitizer 検知）だけを不具合として扱う。
#[cfg(feature = "wasm")]
pub fn wasm_module_smoke(bytes: &[u8]) -> bool {
    // 本番 registry と同じく信頼境界の外側。default Config でバイト列を
    // 検証・コンパイルのみ行う（インスタンス化はしない）。
    // wasmtime-plain-engine-ok: compile only (Module::new); no guest code runs, so no fiber is created
    let engine = wasmtime::Engine::default();
    wasmtime::Module::new(&engine, bytes).is_ok()
}

/// Proxy-Wasm ホスト ABI 境界（マップ直列化）のファジング（ホットパス外）。
///
/// WASM ゲスト側がホストへ渡すマップ（ヘッダ等）は `deserialize_headers` で
/// 復元される。B-19 で SDK 互換のワイヤ形式へ移行した経路であり、信頼できない
/// バイト列（オフセット/長さ/NUL 位置）が直接この関数へ到達する。任意入力で
/// パニック・UB を起こさず必ず `Some`/`None` を返し、さらに **復元に成功した
/// マップは再直列化・再復元でビット同一（ラウンドトリップ冪等）** であることを
/// 検証する。冪等性が崩れると host/guest 間でマップ内容が食い違い、
/// リクエストスマグリング等の温床になり得るため不変条件として検査する。
///
/// ファザーは戻り値を捨て、クラッシュ（panic / sanitizer 検知 / assert 失敗）
/// だけを不具合として扱う。
#[cfg(feature = "wasm")]
pub fn wasm_host_abi_map_smoke(bytes: &[u8]) {
    use crate::wasm::host::abi::{deserialize_headers, serialize_headers};

    let Some(map) = deserialize_headers(bytes) else {
        return;
    };
    // 復元に成功したマップは正規形へ直列化でき、再復元で同一に戻ること（冪等）。
    let reserialized = serialize_headers(&map);
    let reparsed =
        deserialize_headers(&reserialized).expect("re-serialized canonical map must deserialize");
    assert_eq!(
        map, reparsed,
        "host ABI map roundtrip must be idempotent (guest/host consistency)"
    );
}

/// io_uring executor への擬似 CQE 注入ファジング（F-84、ホットパス外）。
///
/// コアランタイム（`src/runtime/uring/executor.rs`）の op テーブル・完了ディスパッチ経路を、
/// 実リング（カーネル）を介さずに Fuzzer 生成の操作列で駆動する。異常な `res` 値、
/// `user_data` の偽造・stale 世代、完了順序の逆転・重複到着に対して panic せず、
/// detach ガードの exactly-once 実行（B-07 の UAF/リーク対策の意味論）と
/// スロット非リークを不変条件として検査する。詳細は
/// `runtime::executor::fuzz_op_table_sequence` の doc コメントを参照。
///
/// io_uring 固有の op テーブル実装が対象のため、reactor（`--features epoll`）ビルドでは
/// 該当する完了ディスパッチ経路自体が存在しない（readiness モデルのため op テーブル・
/// detach ガードの概念が構造的に無い。`src/runtime/reactor/mod.rs` の doc 参照）。
/// そのビルドでは no-op にする（fuzz クレートは既定で uring バックエンドを使用するため
/// 通常はこの分岐へ到達しない）。
#[cfg(veil_rt_uring)]
pub fn io_uring_executor_smoke(data: &[u8]) {
    crate::runtime::executor::fuzz_op_table_sequence(data);
}

/// reactor ビルド向け no-op（上記 doc 参照）。
#[cfg(veil_rt_reactor)]
pub fn io_uring_executor_smoke(_data: &[u8]) {}

/// HTTP/3 フレームワイヤ形式のファジング（F-112、ホットパス外）。
///
/// 本番経路は quiche 内部で H3 フレームを解釈する。本エントリは RFC 9114 の
/// type/length varint レイアウトを純関数で走査し、任意バイト列で panic しないことを検証する。
pub fn http3_frame_decode_smoke(data: &[u8]) {
    crate::http3_wire::http3_frame_decode_smoke(data);
}

/// QPACK 整数/文字列プレフィックスのファジング（F-112、ホットパス外）。
///
/// 本番経路は quiche の QPACK に委譲。本エントリは RFC 9204 のプレフィックス整数・
/// 文字列リテラル・命令先頭の走査を純関数で行い、任意入力で panic しないことを検証する。
pub fn qpack_decode_smoke(data: &[u8]) {
    crate::http3_wire::qpack_decode_smoke(data);
}

/// ネイティブ gRPC Content-Type 判定のファジング（F-112、ホットパス外）。
/// `application/grpc` と `application/grpc-web*` の境界を任意入力で刺激する。
pub fn native_grpc_content_type_smoke(data: &[u8]) {
    let _ = crate::proxy::is_native_grpc_content_type(data);
}

// F-279: 上流の応答のヘッダの解析と chunked の本文の復号
/// Parses `data` as an upstream response head followed by its body (must not panic).
///
/// Invariants: the head length is within the input; the chunked decoder gives the same result fed in one
/// piece and byte by byte; when the strict (request) decoder completes, the lenient (response) decoder
/// completes at the same byte (the two never disagree on where an accepted body ends).
pub fn http_response_parse_smoke(data: &[u8]) {
    use crate::http_utils::{parse_http_response, ChunkedDecoder, ChunkedFeedResult};

    let mut interim = data.to_vec();
    crate::http_utils::drain_interim_responses(&mut interim);
    assert!(interim.len() <= data.len());

    let Some(parsed) = parse_http_response(data) else {
        return;
    };
    assert!(parsed.header_len <= data.len());
    let body = &data[parsed.header_len..];
    if !parsed.is_chunked {
        return;
    }
    const LIMIT: u64 = 1 << 20;
    let mut whole = ChunkedDecoder::new(LIMIT);
    let (r_whole, n_whole) = whole.feed_counted(body);
    assert!(n_whole <= body.len());
    let mut bytewise = ChunkedDecoder::new(LIMIT);
    let mut r_byte = ChunkedFeedResult::Continue;
    let mut n_byte = body.len();
    for (i, &b) in body.iter().enumerate() {
        r_byte = bytewise.feed_byte(b);
        if r_byte != ChunkedFeedResult::Continue {
            n_byte = i + 1;
            break;
        }
    }
    assert_eq!(r_whole, r_byte);
    assert_eq!(n_whole, n_byte);

    let mut strict = ChunkedDecoder::new_request(LIMIT);
    let (r_strict, n_strict) = strict.feed_counted(body);
    if r_strict == ChunkedFeedResult::Complete {
        assert_eq!(r_whole, ChunkedFeedResult::Complete);
        assert_eq!(n_whole, n_strict);
    }
}

// F-279: パスの正規化
/// Normalizes `data[1..]` as a request path with the configuration chosen by `data[0]` (must not panic).
///
/// Invariants: a rewritten path starts with `/` and keeps the query; with `normalize` on, the result
/// has no `.` or `..` segment (a decoded `%2E` counts), every `%` in it starts an escape that does not
/// stand for an unreserved character, and normalizing it again changes nothing, so a route prefix cannot
/// be escaped.
pub fn path_norm_smoke(data: &[u8]) {
    use crate::path_norm::{normalize, EscapedSlashes, PathNormalization};

    let Some((&flags, path)) = data.split_first() else {
        return;
    };
    let cfg = PathNormalization {
        normalize: flags & 1 != 0,
        merge_slashes: flags & 2 != 0,
        escaped_slashes: match (flags >> 2) % 3 {
            0 => EscapedSlashes::Keep,
            1 => EscapedSlashes::Reject,
            _ => EscapedSlashes::Unescape,
        },
    };
    let query_of = |p: &[u8]| {
        p.iter()
            .position(|&b| b == b'?')
            .map_or(&b""[..], |i| &p[i..])
            .to_vec()
    };
    let checked = match normalize(path, &cfg) {
        Ok(Some(out)) => {
            assert_eq!(out.first(), Some(&b'/'));
            assert_eq!(query_of(&out), query_of(path));
            out
        }
        Ok(None) => path.to_vec(),
        Err(_) => return,
    };
    if cfg.normalize && checked.first() == Some(&b'/') {
        let p = &checked[..checked
            .iter()
            .position(|&b| b == b'?')
            .unwrap_or(checked.len())];
        for seg in p.split(|&b| b == b'/') {
            assert!(
                seg != b"." && seg != b"..",
                "dot segment left in {:?}",
                String::from_utf8_lossy(&checked)
            );
        }
        // B-412: 戻した文字が前の `%` と組み合わさって新しいエスケープを作っていない
        let hex = |b: u8| (b as char).to_digit(16);
        let mut i = 0;
        while let Some(off) = p[i..].iter().position(|&b| b == b'%') {
            let at = i + off;
            let (Some(h), Some(l)) = (
                p.get(at + 1).copied().and_then(hex),
                p.get(at + 2).copied().and_then(hex),
            ) else {
                panic!("stray % left in {:?}", String::from_utf8_lossy(&checked));
            };
            let c = (h * 16 + l) as u8;
            assert!(
                !(c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~')),
                "escaped unreserved character left in {:?}",
                String::from_utf8_lossy(&checked)
            );
            i = at + 3;
        }
        assert_eq!(
            normalize(&checked, &cfg),
            Ok(None),
            "normalization is not idempotent for {:?}",
            String::from_utf8_lossy(path)
        );
    }
}

// F-279: HTTP/3 のリクエストのフィールドセクションの検査
/// Checks `data` as an HTTP/3 field section: one field per line, `name:value` (a leading `:` is part of
/// a pseudo-header name). Must not panic; an accepted request has `:method` and valid field values.
#[cfg(any(feature = "http2", feature = "http3"))]
pub fn h3_field_section_smoke(data: &[u8]) {
    use crate::h3_fields::{h3_check_field_section, H3FieldSection};

    fn split(line: &[u8]) -> (&[u8], &[u8]) {
        let from = usize::from(line.first() == Some(&b':'));
        match line[from..].iter().position(|&b| b == b':') {
            Some(i) => (&line[..from + i], &line[from + i + 1..]),
            None => (line, &b""[..]),
        }
    }
    let fields = || data.split(|&b| b == b'\n').map(split);
    // 拡張 CONNECT（F-288）を広告していないときと、しているときの両方
    for extended_connect in [false, true] {
        match h3_check_field_section(fields(), extended_connect) {
            Ok(H3FieldSection::Request { content_length }) => {
                assert!(fields().any(|(n, _)| n == b":method"));
                // B-556: `content-length` があれば読めた値
                assert_eq!(
                    content_length.is_some(),
                    fields().any(|(n, _)| n == b"content-length")
                );
                assert!(fields().all(|(_, v)| crate::http_utils::is_valid_h2_field_value(v)));
                if fields().any(|(n, _)| n == b":protocol") {
                    assert!(extended_connect);
                    assert!(fields().any(|(n, v)| n == b":method" && v == b"CONNECT"));
                }
            }
            Ok(H3FieldSection::NoPseudo) => {
                assert!(fields().all(|(n, _)| n.first() != Some(&b':')));
            }
            Ok(H3FieldSection::BadContentLength) => {
                assert!(fields().any(|(n, _)| n == b"content-length"));
            }
            Err(_) => {}
        }
    }
}

// F-360: HTTP/3 の要求の優先度（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE の値）
/// Reads `data` as an RFC 9218 priority field value: as one line on top of every possible earlier value, and split at
/// `\n` into field lines combined in order. Must not panic; a result always holds an urgency of 0..=7 and the
/// incremental bit only (combined lines also mark a signal equal to the default), and a value without members leaves the
/// earlier value unchanged.
#[cfg(any(feature = "http2", feature = "http3"))]
pub fn h3_priority_smoke(data: &[u8]) {
    use crate::h3_fields::{h3_priority_parse, H3PriorityLines, H3_PRIORITY_SENT};

    let blank = data.iter().all(|&b| b == b' ');
    for base in 0..16u8 {
        if let Some(p) = h3_priority_parse(data, base) {
            assert!(p < 16, "out of range: {p} for base {base}");
            if blank {
                assert_eq!(p, base, "a value without members changed the priority");
            }
        } else {
            assert!(!blank, "an empty dictionary failed to parse");
        }
    }
    // 改行で分けた行を `priority` の複数の行として重ねる（`classify` と同じ重ね方）
    let acc = data
        .split(|&b| b == b'\n')
        .fold(H3PriorityLines::new(), |acc, line| acc.line(line))
        .value();
    // 既定と同じ値の信号の印（B-938）を除いて、同じ範囲に収まる
    assert!(acc & !H3_PRIORITY_SENT < 16, "out of range: {acc}");
}

// F-379: 失効リストを選ぶための印（証明書・失効リストの DER、issuingDistributionPoint と CRL 配布点の突き合わせ）
/// Reads `data` as a certificate, as a CRL and as an issuing distribution point extension value, and matches the CRL
/// distribution points in `data[n + 1..]` against the names in `data[1..=n]` (`n` is `data[0]`). Must not panic; the
/// readers must agree with each other, and a distribution point must match a list whose names it repeats. The same two
/// pieces are compared as distinguished names: the result must not depend on the order, and a name must match itself with
/// another string type, letter case and spacing.
pub fn crl_scope_smoke(data: &[u8]) {
    use crate::x509_san::{
        crldp_matches, der_next, names_may_match, parse_cert_crl_scope, parse_crl_scope,
        parse_crl_this_update, parse_idp,
    };

    // 中身を長い形（4 バイト）の長さで包む
    fn wrap(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag, 0x84];
        v.extend_from_slice(&(body.len() as u32).to_be_bytes());
        v.extend_from_slice(body);
        v
    }
    fn check_idp(full_name: &[u8]) {
        assert!(!full_name.is_empty(), "an accepted scope without a name");
        let mut rest = full_name;
        let mut uri = false;
        while !rest.is_empty() {
            let (tag, _, r) = der_next(rest).expect("an accepted scope with a broken name");
            uri |= tag == 0x86;
            // 同じ名前を 1 つだけ持つ配布点は合う
            let one = &rest[..rest.len() - r.len()];
            let point = wrap(0x30, &wrap(0xa0, &wrap(0xa0, one)));
            assert!(
                crldp_matches(&point, full_name),
                "a repeated name must match"
            );
            rest = r;
        }
        assert!(uri, "an accepted scope without a URI");
    }

    if let Some(s) = parse_cert_crl_scope(data) {
        // 同じ TBS を読む有効期限の読み手も panic しない
        let _ = crate::x509_san::parse_not_after(data);
        if let Some(dps) = s.crldp {
            // 後ろに壊れた配布点を足すと「合わない」と言い切らない
            let mut rest = dps;
            while let Some((_, _, r)) = der_next(rest) {
                rest = r;
            }
            if rest.is_empty() {
                let broken = [dps, &[0x30, 0x7f]].concat();
                assert!(crldp_matches(&broken, &[0x86, 0x01, b'x']));
            }
        }
    }
    if let Ok(s) = parse_crl_scope(data) {
        assert_eq!(parse_crl_this_update(data), Some(s.this_update));
        if let Some(idp) = s.idp {
            check_idp(idp.full_name);
        }
    }
    if let Ok(idp) = parse_idp(data) {
        check_idp(idp.full_name);
    }
    if let Some((&n, rest)) = data.split_first() {
        let (names, crldp) = rest.split_at(usize::from(n).min(rest.len()));
        let _ = crldp_matches(crldp, names);
        // B-776: 名前の緩い比べ
        assert_eq!(
            names_may_match(names, crldp),
            names_may_match(crldp, names),
            "the order of the names must not matter"
        );
        let cn = |tag: u8, value: &[u8]| {
            let attr = [&[6, 3, 0x55, 4, 3][..], &wrap(tag, value)].concat();
            wrap(0x31, &wrap(0x30, &attr))
        };
        let spaced = [&b" \x0b"[..], &crldp.to_ascii_uppercase()[..], b"\t "].concat();
        assert!(
            names_may_match(&cn(0x0c, crldp), &cn(0x13, &spaced)),
            "another encoding of the same name must match"
        );
    }
}

// F-279: HTTP/2 の接続状態機械（SETTINGS・ストリームの列・CONTINUATION）
/// Feeds the client preface and `data[1..]` (read in pieces of `data[0] + 1` bytes) to an HTTP/2
/// server connection and checks the resource limits after each frame (must not panic).
#[cfg(feature = "http2")]
pub fn http2_connection_state_smoke(data: &[u8]) {
    crate::http2::connection::fuzz_connection_state(data);
}

// F-262: WebSocket のフレームの復号器（ライブラリ専用。`handler` feature のときだけ）
/// Feeds `data` to the WebSocket decoder in one piece and byte by byte (must not panic).
#[cfg(feature = "handler")]
pub fn ws_frame_decode_smoke(data: &[u8]) {
    crate::api::ws::fuzz_decode(data);
}

// F-266
/// Parses `data` as a multipart body buffered and streamed in two pieces (must not panic; both give the same parts).
#[cfg(feature = "handler")]
pub fn multipart_parse_smoke(data: &[u8]) {
    crate::api::multipart::fuzz_parse(data);
}

// F-279: 新しい fuzz の入口を代表的な入力で回す（cargo test で panic・不変条件の破れを見る）
#[cfg(test)]
mod f279_smoke_tests {
    use super::*;

    #[test]
    fn response_parse_smoke_handles_representative_inputs() {
        for input in [
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;a=b\r\nhello\r\n0\r\nx: 1\r\n\r\nrest",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5 \r\nhello\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffffff\r\n",
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
            b"",
        ] {
            http_response_parse_smoke(input);
        }
    }

    #[test]
    fn path_norm_smoke_handles_representative_inputs() {
        for flags in 0u8..12 {
            for path in [
                &b"/a/./b/../c?q=/../x"[..],
                b"/%2e%2E/%2E/x",
                b"//a//b/%2F..",
                b"/%%32F/..",
                b"/public/%2%45%2%45/admin",
                b"/x/..%2%46y%2",
                b"/a\\..\\b",
                b"relative/../x",
                b"/",
                b"",
            ] {
                let mut d = vec![flags];
                d.extend_from_slice(path);
                path_norm_smoke(&d);
            }
        }
    }

    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn h3_field_section_smoke_handles_representative_inputs() {
        for input in [
            &b":method:GET\n:scheme:https\n:path:/\n:authority:a.example"[..],
            b":method:CONNECT\n:authority:a.example:443",
            b"x-trailer:1",
            b":method:GET\n:method:GET",
            b"x:1\n:path:/",
            b":method:GET\n:scheme:https\n:path:/\nhost:a\nx:v\r",
            b":method:POST\n:scheme:https\n:path:/\n:authority:a\ncontent-length:5",
            b":method:POST\n:scheme:https\n:path:/\n:authority:a\ncontent-length:1, 2",
            b"",
        ] {
            h3_field_section_smoke(input);
        }
    }

    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn f360_h3_priority_smoke_handles_representative_inputs() {
        for input in [
            &b"u=5, i"[..],
            b"u=1\ni",
            b"u=9;x=\"y\", i=?0",
            b"u=(1 2);a, b=:AA==:, c=-1.5",
            b"u=1,",
            b"   ",
            b"",
            b"\n\n",
            b"\xff",
        ] {
            h3_priority_smoke(input);
        }
    }

    #[test]
    fn f379_crl_scope_smoke_handles_representative_inputs() {
        // issuingDistributionPoint（URI 1 つ・directoryName との組・URI 無し・間接・壊れた）
        for input in [
            &b"\x30\x07\xa0\x05\xa0\x03\x86\x01a"[..],
            b"\x30\x0b\xa0\x09\xa0\x07\x86\x01a\xa4\x02\x30\x00",
            b"\x30\x06\xa0\x04\xa0\x02\xa4\x00",
            b"\x30\x0a\xa0\x05\xa0\x03\x86\x01a\x84\x01\xff",
            b"\x30\x07\xa0\x05\xa0\x03\x86\x05a",
            // 配布点の突き合わせ（名前 3 バイト + CRL 配布点）
            b"\x03\x86\x01a\x30\x07\xa0\x05\xa0\x03\x86\x01a",
            b"\x03\x86\x01a\x30\x04\xa0\x02\xa1\x00",
            b"\xff\x86",
            // 名前の突き合わせ（CN 1 つずつ。文字列の型・大文字小文字だけが違う / 値が違う / ASCII でない）
            b"\x0c\x31\x0a\x30\x08\x06\x03\x55\x04\x03\x0c\x01a\x31\x0a\x30\x08\x06\x03\x55\x04\x03\x13\x01A",
            b"\x0c\x31\x0a\x30\x08\x06\x03\x55\x04\x03\x0c\x01a\x31\x0a\x30\x08\x06\x03\x55\x04\x03\x13\x01b",
            b"\x00\xc3\xa9 A",
            b"\x00\xe9 A",
            b"",
        ] {
            crl_scope_smoke(input);
        }
        // 証明書（自己署名。CRL 配布点あり）と失効リスト（分割）と、それをどこで切ったもの
        let mut p = rcgen::CertificateParams::new(vec!["a.test".to_string()]).unwrap();
        let point = rcgen::CrlDistributionPoint {
            uris: vec!["http://crl.test/a".into()],
        };
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        p.crl_distribution_points = vec![point.clone()];
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = p.self_signed(&key).unwrap();
        let list = rcgen::CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2030, 1, 2),
            next_update: rcgen::date_time_ymd(2031, 1, 2),
            crl_number: rcgen::SerialNumber::from(1u64),
            issuing_distribution_point: Some(rcgen::CrlIssuingDistributionPoint {
                distribution_point: point,
                scope: None,
            }),
            revoked_certs: Vec::new(),
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        }
        .signed_by(&rcgen::Issuer::from_params(&p, &key))
        .unwrap();
        for der in [&cert.der()[..], &list.der()[..]] {
            crl_scope_smoke(der);
            for n in 0..der.len() {
                crl_scope_smoke(&der[..n]);
            }
        }
    }

    #[cfg(feature = "http2")]
    #[test]
    fn http2_connection_state_smoke_handles_representative_inputs() {
        // SETTINGS（空）・HEADERS（END_HEADERS、静的表の GET / https /）・PING・巨大な表サイズの SETTINGS・CONTINUATION
        let mut frames = Vec::new();
        frames.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        frames.extend_from_slice(&[0, 0, 4, 1, 4, 0, 0, 0, 1, 0x82, 0x87, 0x84, 0x41]);
        frames.extend_from_slice(&[0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        frames.extend_from_slice(&[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff]);
        frames.extend_from_slice(&[0, 0, 3, 1, 0, 0, 0, 0, 3, 0x82, 0x87, 0x84]);
        frames.extend_from_slice(&[0, 0, 2, 9, 0, 0, 0, 0, 3, 0x40, 0x01]);
        for chunk in [0u8, 6, 255] {
            let mut d = vec![chunk];
            d.extend_from_slice(&frames);
            http2_connection_state_smoke(&d);
            http2_connection_state_smoke(&d[..d.len() / 2]);
        }
        http2_connection_state_smoke(b"");
    }
}

#[cfg(test)]
mod io_uring_executor_tests {
    use super::*;

    /// 代表的な操作列（正常完了・detach・偽造 CQE・境界）で不変条件が成立すること。
    #[test]
    fn io_uring_executor_smoke_handles_representative_sequences() {
        // 空・単一 alloc・切り詰め入力。
        io_uring_executor_smoke(b"");
        io_uring_executor_smoke(&[0]);
        io_uring_executor_smoke(&[1]); // id 指定バイト不足で途中終了

        // alloc → CQE(res=-1) → take の正常完了経路。
        io_uring_executor_smoke(&[0, 1, 0, 0xFF, 0xFF, 0xFF, 0xFF, 4, 0]);

        // alloc → detach(pending) → （フラッシュで遅延 CQE が届きガードが 1 回走る）。
        io_uring_executor_smoke(&[0, 3, 0]);

        // alloc → CQE → detach(done: ガード即時実行) 。
        io_uring_executor_smoke(&[0, 1, 0, 42, 0, 0, 0, 3, 0]);

        // 偽造 user_data への CQE（センチネル u64::MAX・無効 0・ランダム）。
        io_uring_executor_smoke(&[
            0, // alloc
            2, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // u64::MAX
            2, 0, 0, 0, 0, 0, 0, 0, 0, // 無効 ID 0
            2, 0x37, 0x13, 0, 0, 0x01, 0, 0, 0, // 適当な世代不一致
        ]);
    }

    /// 決定的な擬似乱数列による長い操作列でも不変条件が成立すること（ミニファザー）。
    #[test]
    fn io_uring_executor_smoke_survives_pseudo_random_sequences() {
        // 単純な LCG で 256 本の 96 バイト列を決定的に生成する。
        let mut state = 0x243F_6A88_85A3_08D3u64;
        for _ in 0..256 {
            let mut buf = [0u8; 96];
            for b in buf.iter_mut() {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *b = (state >> 33) as u8;
            }
            io_uring_executor_smoke(&buf);
        }
    }
}

#[cfg(test)]
mod smuggling_tests {
    use super::*;

    /// スマグリング smoke: 任意入力で panic せず、CL+TE は必ず拒否される（反デシンク不変条件）。
    #[test]
    fn http_request_smuggling_smoke_handles_arbitrary_input() {
        // 無害・不正・境界入力（panic しないこと）。
        for bad in [
            &b""[..],
            &b"\n\n\n"[..],
            &b"Content-Length"[..], // コロンなし
            &b":\r\n"[..],
            &b"Transfer-Encoding: chunked\r\n"[..],
            &b"Content-Length: 10\r\n"[..],
            &b"garbage \xff\x00 bytes: value"[..],
        ] {
            http_request_smuggling_smoke(bad);
        }

        // CL+TE の各種組み合わせ（`Content-Length: 0` + chunked = B-23 の取りこぼしを含む）は
        // すべて assert（Err 要求）を通過すること。もし分類器が Ok を返せば panic する。
        for desync in [
            &b"Content-Length: 0\r\nTransfer-Encoding: chunked\r\n"[..],
            &b"content-length: 5\r\ntransfer-encoding: chunked\r\n"[..],
            &b"Transfer-Encoding: chunked\r\nContent-Length: 42\r\n"[..],
        ] {
            http_request_smuggling_smoke(desync);
        }
    }
}

#[cfg(all(test, feature = "wasm"))]
mod tests {
    use super::*;

    /// ホスト ABI マップ smoke: 有効・不正・境界入力のいずれでも panic せず、
    /// 有効入力ではラウンドトリップ冪等（assert）が成立すること。
    #[test]
    fn wasm_host_abi_map_smoke_handles_arbitrary_input() {
        // 空・切り詰め・過大 num_pairs 等の不正入力（None 経路、panic しない）。
        for bad in [
            &b""[..],
            &b"\x01"[..],
            &b"\xff\xff\xff\xff"[..],
            &[2, 0, 0, 0, 0, 0, 0, 0][..],
        ] {
            wasm_host_abi_map_smoke(bad);
        }

        // 有効なマップを正規形で構築し、冪等 assert 経路を通す。
        use crate::wasm::host::abi::serialize_headers;
        let valid = serialize_headers(&[
            (b":method".to_vec(), b"GET".to_vec()),
            (b"x-empty".to_vec(), b"".to_vec()),
        ]);
        wasm_host_abi_map_smoke(&valid);
    }
}
