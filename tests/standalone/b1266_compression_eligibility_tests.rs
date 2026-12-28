//! B-1266〜B-1269: 中継と静的配信の「圧縮してよい応答」。206・`Content-Range` の応答と、上流が
//! `Cache-Control: no-transform` を付けた応答は圧縮しない。圧縮した中継の応答の ETag は弱くする。
//! `deflate` は zlib の形（RFC 9110 §8.4.1.2）で送る。
//!
//! 上流の振る舞いは、要求の `x-case` ヘッダ（中継がそのまま上流へ渡す）で選ぶ。失敗は全部の組を集めてから
//! まとめて出す（どのプロトコルのどの経路が違うかを 1 回の実行で見る）。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::Read;

/// 中継の経路。`/h1` は平文の HTTP/1.1 の上流、`/h1tls` は TLS の HTTP/1.1 の上流、`/h2c`・`/h2tls` は
/// 自分の `/origin`（圧縮しない中継）を h2c・TLS の HTTP/2 で引く。`/full` は応答を溜める経路
const RELAY_PATHS: [&str; 5] = ["/h1", "/h1tls", "/h2c", "/h2tls", "/full"];

const COMPRESSION: &str = "[route.compression]\nenabled = true\n\
     preferred_encodings = [\"gzip\", \"deflate\"]\nmin_size = 100\n";

fn text() -> Vec<u8> {
    (0..4800).map(|i| b'a' + (i % 26) as u8).collect()
}

fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// `deflate` の content coding（zlib の形。生の deflate は先頭の検査で読めない）
fn unzlib(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// `x-case` ごとの上流の応答（ステータスと追加のヘッダ行）
fn upstream_response(head: &str) -> (u16, String, Vec<u8>) {
    let case = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| l.strip_prefix("x-case:").map(|v| v.trim().to_string()))
        .unwrap_or_default();
    let (status, extra) = match case.as_str() {
        "partial" => (206, "Content-Range: bytes 0-4799/9600\r\n"),
        "content-range" => (200, "Content-Range: bytes 0-4799/9600\r\n"),
        "no-transform" => (200, "Cache-Control: public, No-Transform , max-age=60\r\n"),
        "no-transform-lines" => (
            200,
            "Cache-Control: max-age=60\r\nCache-Control: NO-TRANSFORM\r\n",
        ),
        "etag" => (200, "ETag: \"abc\"\r\n"),
        "weak-etag" => (200, "ETag: W/\"abc\"\r\n"),
        // 指示の名前を含むだけの別の指示は、圧縮を止めない
        "other-directive" => (200, "Cache-Control: x-no-transform-ext, max-age=60\r\n"),
        _ => (200, ""),
    };
    (
        status,
        format!("Content-Type: text/plain\r\n{extra}"),
        text(),
    )
}

struct Env {
    _dir: tempfile::TempDir,
    veil: VeilProcess,
    ports: Ports,
}

fn relay_env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, _seen) = spawn_recording_upstream(upstream_response);
    let (tls_up, _tls_seen, ca) = spawn_recording_tls_upstream(dir.path(), upstream_response);
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let routes = [
        ("/origin", format!("http://127.0.0.1:{up}/"), String::new()),
        (
            "/h1",
            format!("http://127.0.0.1:{up}/"),
            COMPRESSION.to_string(),
        ),
        (
            "/h1tls",
            format!("https://127.0.0.1:{tls_up}/"),
            format!("tls_ca = \"{}\"\n{COMPRESSION}", tp(&ca)),
        ),
        (
            "/h2c",
            format!("http://127.0.0.1:{}/origin", ports.clear),
            format!("use_h2c = true\n{COMPRESSION}"),
        ),
        (
            "/h2tls",
            format!("https://127.0.0.1:{}/origin", ports.tls),
            format!("http2 = \"on\"\ntls_ca = \"{}\"\n{COMPRESSION}", tp(&cert)),
        ),
        (
            "/full",
            format!("http://127.0.0.1:{up}/"),
            format!("[route.buffering]\nmode = \"full\"\n{COMPRESSION}"),
        ),
    ];
    for (path, url, extra) in routes {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Proxy\"\n\
             url = \"{url}\"\n{extra}"
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
    }
}

/// `proto` で `path` を `x-case: case` と `Accept-Encoding: accept` で取る
fn get(env: &Env, proto: Proto, path: &str, case: &str, accept: &str) -> HttpResponse {
    let mut headers = vec![("x-case", case)];
    if !accept.is_empty() {
        headers.push(("accept-encoding", accept));
    }
    if case == "partial" {
        headers.push(("range", "bytes=0-4799"));
    }
    fetch(proto, env.ports, "GET", path, &headers, b"")
}

/// 圧縮せずに、上流の本文がそのまま届く
fn expect_identity(failures: &mut Vec<String>, ctx: &str, r: &HttpResponse, status: u16) {
    if r.status != status {
        failures.push(format!("{ctx}: status {}", r.status));
    }
    if let Some(e) = r.header("content-encoding") {
        failures.push(format!("{ctx}: content-encoding {e}"));
    } else if r.body != text() {
        failures.push(format!("{ctx}: body differs ({} bytes)", r.body.len()));
    }
}

/// `encoding` で圧縮されて届き、解くと上流の本文になる
fn expect_encoded(failures: &mut Vec<String>, ctx: &str, r: &HttpResponse, encoding: &str) {
    if r.status != 200 {
        failures.push(format!("{ctx}: status {}", r.status));
    }
    if r.header("content-encoding") != Some(encoding) {
        failures.push(format!(
            "{ctx}: content-encoding {:?}",
            r.header("content-encoding")
        ));
        return;
    }
    let decoded = if encoding == "deflate" {
        unzlib(&r.body)
    } else {
        gunzip(&r.body)
    };
    match decoded {
        Ok(d) if d == text() => {}
        Ok(d) => failures.push(format!("{ctx}: decoded {} bytes differ", d.len())),
        Err(e) => failures.push(format!("{ctx}: not decodable as {encoding}: {e}")),
    }
}

fn finish(failures: Vec<String>, veil: &VeilProcess) {
    assert!(
        failures.is_empty(),
        "{} failures:\n{}\n{}",
        failures.len(),
        failures.join("\n"),
        veil.log()
    );
}

/// B-1266: 206 の応答と `Content-Range` の付いた応答は圧縮しない
#[test]
fn b1266_partial_content_is_relayed_uncompressed() {
    let env = relay_env();
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in RELAY_PATHS {
            for (case, status) in [("partial", 206), ("content-range", 200)] {
                let ctx = format!("{proto:?} {path} {case}");
                let r = get(&env, proto, path, case, "gzip");
                expect_identity(&mut failures, &ctx, &r, status);
                if r.header("content-range") != Some("bytes 0-4799/9600") {
                    failures.push(format!(
                        "{ctx}: content-range {:?}",
                        r.header("content-range")
                    ));
                }
            }
        }
    }
    finish(failures, &env.veil);
}

/// B-1267: 上流が `Cache-Control: no-transform` を付けた応答は圧縮しない（ほかの指示と並んだ形・大文字小文字・
/// 複数の行）
#[test]
fn b1267_no_transform_is_relayed_uncompressed() {
    let env = relay_env();
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in RELAY_PATHS {
            for case in ["no-transform", "no-transform-lines"] {
                let ctx = format!("{proto:?} {path} {case}");
                let r = get(&env, proto, path, case, "gzip");
                expect_identity(&mut failures, &ctx, &r, 200);
            }
        }
    }
    finish(failures, &env.veil);
}

/// B-1268: 圧縮した中継の応答の ETag は弱い。圧縮しない応答の ETag は上流のまま
#[test]
fn b1268_compressed_relay_carries_a_weak_etag() {
    let env = relay_env();
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in RELAY_PATHS {
            for (case, accept, want) in [
                ("etag", "gzip", "W/\"abc\""),
                ("weak-etag", "gzip", "W/\"abc\""),
                ("etag", "", "\"abc\""),
            ] {
                let ctx = format!("{proto:?} {path} {case} {accept:?}");
                let r = get(&env, proto, path, case, accept);
                if accept.is_empty() {
                    expect_identity(&mut failures, &ctx, &r, 200);
                } else {
                    expect_encoded(&mut failures, &ctx, &r, accept);
                }
                let etags: Vec<&str> = r
                    .headers
                    .iter()
                    .filter(|(n, _)| n.eq_ignore_ascii_case("etag"))
                    .map(|(_, v)| v.as_str())
                    .collect();
                if etags != [want] {
                    failures.push(format!("{ctx}: etag {etags:?}"));
                }
            }
        }
    }
    finish(failures, &env.veil);
}

/// B-1269: 中継の `deflate` は zlib の形
#[test]
fn b1269_deflate_relay_is_zlib() {
    let env = relay_env();
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in RELAY_PATHS {
            let ctx = format!("{proto:?} {path}");
            let r = get(&env, proto, path, "plain", "deflate");
            expect_encoded(&mut failures, &ctx, &r, "deflate");
        }
    }
    finish(failures, &env.veil);
}

/// 直しすぎの見張り: 普通の 200 と、`no-transform` でない指示の付いた 200 は今まで通り圧縮する
#[test]
fn b1266_plain_responses_are_still_compressed() {
    let env = relay_env();
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in RELAY_PATHS {
            for case in ["plain", "other-directive"] {
                let ctx = format!("{proto:?} {path} {case}");
                let r = get(&env, proto, path, case, "gzip");
                expect_encoded(&mut failures, &ctx, &r, "gzip");
            }
        }
    }
    finish(failures, &env.veil);
}

/// B-1269: 静的配信（sendfile・memory）の `deflate` も zlib の形。圧縮した応答の ETag は弱い
#[test]
fn b1269_deflate_static_is_zlib() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("a.txt"), text()).unwrap();
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    for (route, file, mode) in [
        ("/sendfile/*", tp(&www), "sendfile"),
        ("/memory", tp(&www.join("a.txt")), "memory"),
    ] {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{route}\"\n[route.action]\ntype = \"File\"\n\
             path = \"{file}\"\nmode = \"{mode}\"\n{COMPRESSION}"
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in ["/sendfile/a.txt", "/memory"] {
            // 2 回目は圧縮した結果のキャッシュから返る
            for attempt in 0..2 {
                let ctx = format!("{proto:?} {path} #{attempt}");
                let r = fetch(
                    proto,
                    ports,
                    "GET",
                    path,
                    &[("accept-encoding", "deflate")],
                    b"",
                );
                expect_encoded(&mut failures, &ctx, &r, "deflate");
                if !r.header("etag").is_some_and(|e| e.starts_with("W/\"")) {
                    failures.push(format!("{ctx}: etag {:?}", r.header("etag")));
                }
            }
        }
    }
    finish(failures, &veil);
}

/// 本文の段を持つ（何も変えない）Proxy-Wasm モジュール（WAT）。応答の本文を溜める経路を通す
#[cfg(feature = "wasm")]
const BODY_PASSTHROUGH: &str = r#"
(module
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 65536))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_response_body") (param $ctx i32) (param $len i32) (param $eos i32) (result i32)
    (i32.const 0))
)
"#;

/// B-1266〜B-1269: Proxy-Wasm の応答の本文の段を通る経路でも同じ決まり
#[cfg(feature = "wasm")]
#[test]
fn b1266_wasm_body_path_follows_the_same_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let wat = dir.path().join("passthrough.wat");
    std::fs::write(&wat, BODY_PASSTHROUGH).unwrap();
    let (up, _seen) = spawn_recording_upstream(upstream_response);
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        r#"[wasm]
enabled = true

[[wasm.modules]]
name = "passthrough"
path = "{wat}"
[wasm.modules.capabilities]
allow_response_body_read = true
allow_response_body_write = true

[[route]]
[route.conditions]
path = "/origin"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
"#,
        wat = tp(&wat),
    ));
    for (path, url, extra) in [
        ("/w-h1", format!("http://127.0.0.1:{up}/"), ""),
        (
            "/w-h2c",
            format!("http://127.0.0.1:{}/origin", ports.clear),
            "use_h2c = true\n",
        ),
    ] {
        config.push_str(&format!(
            "[[route]]\nmodules = [\"passthrough\"]\n[route.conditions]\npath = \"{path}\"\n\
             [route.action]\ntype = \"Proxy\"\nurl = \"{url}\"\n{extra}{COMPRESSION}"
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let env = Env {
        _dir: dir,
        veil,
        ports,
    };
    let mut failures = Vec::new();
    for proto in all_protos() {
        for path in ["/w-h1", "/w-h2c"] {
            for (case, status) in [
                ("partial", 206),
                ("content-range", 200),
                ("no-transform", 200),
                ("no-transform-lines", 200),
            ] {
                let ctx = format!("{proto:?} {path} {case}");
                let r = get(&env, proto, path, case, "gzip");
                expect_identity(&mut failures, &ctx, &r, status);
            }
            let ctx = format!("{proto:?} {path} etag");
            let r = get(&env, proto, path, "etag", "gzip");
            expect_encoded(&mut failures, &ctx, &r, "gzip");
            if r.header("etag") != Some("W/\"abc\"") {
                failures.push(format!("{ctx}: etag {:?}", r.header("etag")));
            }
            let ctx = format!("{proto:?} {path} deflate");
            let r = get(&env, proto, path, "plain", "deflate");
            expect_encoded(&mut failures, &ctx, &r, "deflate");
        }
    }
    finish(failures, &env.veil);
}
