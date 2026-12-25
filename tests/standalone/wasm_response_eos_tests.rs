//! B-758: Proxy-Wasm の応答ヘッダの段に渡す `end_of_stream` の E2E（HTTP/1.1 の平文と TLS・h2c・HTTP/2・HTTP/3）。
//!
//! 応答本文の段が後に続く応答だけ偽にし、本文を待つ Pause が本文の段で続く（以前は常に真で、Pause は `fail_closed` の 503）。
//! HTTP/2 と h2c の上流では、本文の段をヘッダの段より先に呼んでいた。本文の段を呼ばない応答（HEAD・204・304・静的配信・
//! ディスクへ溢れた本文）は真のままで、そこで待つ Pause は守れないので `failure_policy` に従う。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// 応答ヘッダの段で受けた `end_of_stream` を `x-eos`（`0`・`1`）に書き、`{ret}`（0 = Continue、1 = Pause）を返すモジュール。
/// 本文の段は `{body}`。`$armed` は、この context の応答ヘッダの段が先に走ったか
const MODULE: &str = r#"
(module
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_buffer_bytes"
    (func $set_buffer (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "x-eos")
  (data (i32.const 24) "01")
  (data (i32.const 32) "after-headers")
  (data (i32.const 48) "before-headers")
  (data (i32.const 64) "denied")
  (global $bump (mut i32) (i32.const 65536))
  (global $armed (mut i32) (i32.const 0))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_context_create") (param i32 i32)
    (global.set $armed (i32.const 0))
    (global.set $bump (i32.const 65536)))
  (func (export "proxy_on_response_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (drop (call $add (i32.const 2) (i32.const 16) (i32.const 5)
      (i32.add (i32.const 24) (local.get $eos)) (i32.const 1)))
    (global.set $armed (i32.const 1))
    (i32.const {ret}))
  (func (export "proxy_on_response_body") (param $ctx i32) (param $len i32) (param $eos i32) (result i32)
    {body})
)
"#;

/// 本文を差し替えて続ける（ヘッダの段の後なら `after-headers`）
const REWRITE: &str = r#"(if (global.get $armed)
      (then (drop (call $set_buffer (i32.const 1) (i32.const 0) (local.get $len) (i32.const 32) (i32.const 13))))
      (else (drop (call $set_buffer (i32.const 1) (i32.const 0) (local.get $len) (i32.const 48) (i32.const 14)))))
    (i32.const 0)"#;

/// 403 で断る
const DENY: &str = r#"(drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 64) (i32.const 6)
      (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)"#;

/// (モジュール, ヘッダの段の戻り値, 本文の段, 本文を読む権限, `instance_reuse`)
const MODULES: [(&str, u8, &str, bool, bool); 5] = [
    ("rewrite", 1, REWRITE, true, true),
    ("deny", 1, DENY, true, false),
    ("report", 0, "(i32.const 0)", true, false),
    // 本文の段を受けないモジュール（このモジュールだけのルートは本文の段が無い）
    ("headonly", 0, "(i32.const 0)", false, false),
    ("headpause", 1, "(i32.const 0)", false, false),
];

/// 本文を読む権限の無いモジュール。応答ヘッダの段で受けた `end_of_stream` を `x-gate` に書き、偽なら Pause（本文を待つ
/// Envoy 向けのフィルタの普通の書き方）
const GATE: &str = r#"
(module
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "x-gate")
  (data (i32.const 24) "01")
  (global $bump (mut i32) (i32.const 65536))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_response_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (drop (call $add (i32.const 2) (i32.const 16) (i32.const 6)
      (i32.add (i32.const 24) (local.get $eos)) (i32.const 1)))
    (i32.eqz (local.get $eos)))
)
"#;

/// 応答ヘッダの段から見える `content-length`・`content-encoding` を `x-seen-len`・`x-seen-ce`（無ければ `-`）に書き、
/// 本文の段で本文を `after-headers` に差し替えるモジュール
const PEEK: &str = r#"
(module
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_buffer_bytes"
    (func $set_buffer (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "content-length")
  (data (i32.const 32) "content-encoding")
  (data (i32.const 48) "x-seen-len")
  (data (i32.const 64) "x-seen-ce")
  (data (i32.const 80) "-")
  (data (i32.const 112) "after-headers")
  (global $bump (mut i32) (i32.const 65536))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param i32 i32)
    (global.set $bump (i32.const 65536)))
  ;; 値の場所と長さは 96・100 に返る
  (func $report (param $key i32) (param $key_len i32) (param $out i32) (param $out_len i32)
    (if (i32.eqz (call $get (i32.const 2) (local.get $key) (local.get $key_len) (i32.const 96) (i32.const 100)))
      (then (drop (call $add (i32.const 2) (local.get $out) (local.get $out_len)
        (i32.load (i32.const 96)) (i32.load (i32.const 100)))))
      (else (drop (call $add (i32.const 2) (local.get $out) (local.get $out_len) (i32.const 80) (i32.const 1))))))
  (func (export "proxy_on_response_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (call $report (i32.const 16) (i32.const 14) (i32.const 48) (i32.const 10))
    (call $report (i32.const 32) (i32.const 16) (i32.const 64) (i32.const 9))
    (i32.const 0))
  (func (export "proxy_on_response_body") (param $ctx i32) (param $len i32) (param $eos i32) (result i32)
    (drop (call $set_buffer (i32.const 1) (i32.const 0) (local.get $len) (i32.const 112) (i32.const 13)))
    (i32.const 0))
)
"#;

/// 応答ヘッダの段で `content-type` を `{value}` に置き換えるモジュール（本文の段は何もしない）
const RETYPE: &str = r#"
(module
  (import "env" "proxy_replace_header_map_value"
    (func $replace (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "content-type")
  (data (i32.const 32) "{value}")
  (global $bump (mut i32) (i32.const 65536))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_response_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (drop (call $replace (i32.const 2) (i32.const 16) (i32.const 12) (i32.const 32) (i32.const {len})))
    (i32.const 0))
  (func (export "proxy_on_response_body") (param $ctx i32) (param $len i32) (param $eos i32) (result i32)
    (i32.const 0))
)
"#;

const GZIP: &str =
    "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 1\n";

const H1_BODY: &str = "original upstream body";
const H2_BODY: &str = "original h2c origin body";

/// クライアント（`None` は TLS の上の HTTP/1.1）
type Client = Option<Proto>;

fn clients() -> Vec<Client> {
    let mut v: Vec<Client> = all_protos().into_iter().map(Some).collect();
    v.push(None);
    v
}

fn send(client: Client, ports: Ports, method: &str, path: &str) -> HttpResponse {
    send_with(client, ports, method, path, &[])
}

fn send_with(
    client: Client,
    ports: Ports,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> HttpResponse {
    if let Some(proto) = client {
        return fetch(proto, ports, method, path, headers, b"");
    }
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn =
        rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
    let sock = connect_local(ports.tls, Duration::from_secs(2)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (n, v) in headers {
        req.push_str(&format!("{n}: {v}\r\n"));
    }
    req.push_str("\r\n");
    tls.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    // close_notify なしで閉じられても読めた分で解析する
    let _ = tls.read_to_end(&mut raw);
    parse_http1_response(&raw).unwrap_or_else(|e| panic!("HTTP/1.1 over TLS {path}: {e}"))
}

/// 長さの書き方だけが違う HTTP/1.1 の上流（`/chunked` は chunked、ほかは接続の終わりが本文の終わり）
fn spawn_framing_upstream() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n";
                let resp = if buf.starts_with(b"GET /chunked") {
                    let (a, b) = H1_BODY.split_at(8);
                    format!(
                        "{head}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                        a.len(),
                        b.len()
                    )
                } else {
                    format!("{head}\r\n{H1_BODY}")
                };
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
    port
}

/// `[[wasm.modules]]` を 1 つ足す
fn push_module(c: &mut String, dir: &Path, name: &str, text: &str, reuse: bool, reads_body: bool) {
    let wat = dir.join(format!("{name}.wat"));
    std::fs::write(&wat, text).unwrap();
    c.push_str(&format!(
        r#"
[[wasm.modules]]
name = "{name}"
path = "{wat}"
instance_reuse = {reuse}
failure_policy = "fail_closed"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_response_headers_read = true
allow_response_headers_write = true
allow_response_body_read = {reads_body}
allow_response_body_write = {reads_body}
"#,
        wat = tp(&wat),
    ));
}

/// Proxy のルートを 1 つ足す（`extra` は `[route.action]` の続きと、その後の表）
fn push_route(c: &mut String, modules: &[&str], path: &str, port: u16, extra: &str) {
    c.push_str(&format!(
        "\n[[route]]\nmodules = {modules:?}\n[route.conditions]\npath = \"{path}\"\n\
         [route.action]\ntype = \"Proxy\"\nurl = \"http://127.0.0.1:{port}\"\n{extra}"
    ));
}

/// `/<モジュール>-h1/*`・`-h2`（HTTP/1.1・h2c の上流）・`-fr`（[`spawn_framing_upstream`]）・`-split`（ヘッダと本文を分けて
/// 送る）・`-disk`（4 バイトを超える本文をディスクへ溢れさせる）・`-file`（静的配信）のルートを持つ veil を起動する。
/// ほかに `/mix-*`（`gate` と `rewrite` の 2 つ）と、gzip で圧縮する `/peek-*`・`/to-binary-*`・`/to-text-*`
fn start(dir: &Path) -> (Ports, VeilProcess) {
    let (cert, key) = write_self_signed(dir);
    let file = dir.join("o.txt");
    std::fs::write(&file, H2_BODY).unwrap();
    // 圧縮の対象でない型の静的ファイル
    let blob = dir.join("o.bin");
    std::fs::write(&blob, H2_BODY).unwrap();
    let spill = dir.join("spill");
    std::fs::create_dir_all(&spill).unwrap();
    let (up, _seen) = spawn_recording_upstream(|head| {
        let path = head.split(' ').nth(1).unwrap_or("");
        let status = match path {
            "/204" => 204,
            "/304" => 304,
            _ => 200,
        };
        let body = if status == 200 && head.starts_with("GET ") {
            H1_BODY.as_bytes().to_vec()
        } else {
            Vec::new()
        };
        let headers = match path {
            "/bin" => "Content-Type: application/octet-stream\r\n",
            "/identity" => "Content-Type: text/plain\r\nContent-Encoding: identity\r\n",
            "/two" => {
                "Content-Type: text/plain\r\nContent-Encoding: identity\r\nContent-Encoding: br\r\n"
            }
            _ => "Content-Type: text/plain\r\n",
        };
        (status, headers.to_string(), body)
    });
    let framing = spawn_framing_upstream();
    let ports = Ports::alloc();
    let mut c = listeners_toml(ports, &cert, &key);
    c.push_str("\n[wasm]\nenabled = true\n");
    for (name, ret, body, reads_body, reuse) in MODULES {
        let text = MODULE
            .replace("{ret}", &ret.to_string())
            .replace("{body}", body);
        push_module(&mut c, dir, name, &text, reuse, reads_body);
    }
    push_module(&mut c, dir, "gate", GATE, true, false);
    push_module(&mut c, dir, "peek", PEEK, true, true);
    for (name, value) in [
        ("to-binary", "application/octet-stream"),
        ("to-text", "text/plain"),
    ] {
        let text = RETYPE
            .replace("{value}", value)
            .replace("{len}", &value.len().to_string());
        push_module(&mut c, dir, name, &text, true, true);
    }
    c.push_str(&format!(
        r#"
[[route]]
[route.conditions]
path = "/origin"
[route.action]
type = "File"
path = "{file}"
mode = "memory"

[[route]]
[route.conditions]
path = "/blob"
[route.action]
type = "File"
path = "{blob}"
mode = "memory"

[[route]]
[route.conditions]
path = "/204"
[route.action]
type = "Respond"
status = 204
"#,
        file = tp(&file),
        blob = tp(&blob),
    ));
    for (suffix, port, extra) in [("h1", up, ""), ("h2", ports.clear, "use_h2c = true\n")] {
        let path = format!("/mix-{suffix}");
        push_route(&mut c, &["gate", "rewrite"], &path, port, extra);
        for module in ["peek", "to-binary", "to-text"] {
            let path = format!("/{module}-{suffix}");
            push_route(&mut c, &[module], &path, port, &format!("{extra}{GZIP}"));
        }
    }
    let spill = format!(
        "[route.buffering]\nmode = \"full\"\nmax_memory_buffer = 4\ndisk_buffer_path = \"{}\"\n",
        tp(&spill)
    );
    for (name, ..) in MODULES {
        for (suffix, port, extra) in [
            ("h1", up, ""),
            ("h2", ports.clear, "use_h2c = true\n"),
            ("fr", framing, ""),
            (
                "split",
                up,
                "[route.buffering]\nmode = \"full\"\nbuffer_headers = false\n",
            ),
            ("disk", up, spill.as_str()),
        ] {
            let path = format!("/{name}-{suffix}");
            push_route(&mut c, &[name], &path, port, extra);
        }
        c.push_str(&format!(
            "\n[[route]]\nmodules = [\"{name}\"]\n[route.conditions]\npath = \"/{name}-file\"\n\
             [route.action]\ntype = \"File\"\npath = \"{}\"\nmode = \"memory\"\n",
            tp(&file)
        ));
    }
    let veil = spawn_config(dir, ports, &c);
    (ports, veil)
}

/// (ステータス, `x-eos`, 本文) を比べる
#[track_caller]
fn check(
    veil: &VeilProcess,
    client: Client,
    what: &str,
    r: &HttpResponse,
    want: (u16, Option<&str>, &str),
) {
    assert_eq!(
        (r.status, r.header("x-eos"), r.text().as_str()),
        want,
        "{client:?} {what} {:?}\n{}",
        r.headers,
        veil.log()
    );
}

/// 応答ヘッダの段が本文を待つ Pause を返したら、続く本文の段の書き換え・拒否が効く。本文の段の無いルートの Pause は
/// 守れないので `fail_closed` の 503 のまま
#[test]
fn b758_response_header_pause_is_settled_by_the_body_phase() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for path in ["h1/x", "h2/origin", "split/x"] {
            let rewrite = format!("/rewrite-{path}");
            let r = send(client, ports, "GET", &rewrite);
            check(
                &veil,
                client,
                &rewrite,
                &r,
                (200, Some("0"), "after-headers"),
            );
            assert_eq!(
                r.header("content-length"),
                Some("13"),
                "{client:?} {rewrite} {:?}",
                r.headers
            );
            let deny = format!("/deny-{path}");
            let r = send(client, ports, "GET", &deny);
            check(&veil, client, &deny, &r, (403, None, "denied"));
            let no_body_phase = format!("/headpause-{path}");
            let r = send(client, ports, "GET", &no_body_phase);
            assert_eq!(r.status, 503, "{client:?} {no_body_phase}\n{}", veil.log());
        }
    }
}

/// 応答ヘッダの段の `end_of_stream` は、応答本文の段が続くときだけ偽
#[test]
fn b758_response_end_of_stream_is_false_only_before_a_body_phase() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for (method, path, status, eos, body) in [
            ("GET", "/report-h1/x", 200, "0", H1_BODY),
            ("GET", "/report-h2/origin", 200, "0", H2_BODY),
            // 本文の段を受けるモジュールの無いルート
            ("GET", "/headonly-h1/x", 200, "1", H1_BODY),
            ("GET", "/headonly-h2/origin", 200, "1", H2_BODY),
            // 本文の無い応答
            ("HEAD", "/report-h1/x", 200, "1", ""),
            ("HEAD", "/report-h2/origin", 200, "1", ""),
            ("GET", "/report-h1/204", 204, "1", ""),
            ("GET", "/report-h2/204", 204, "1", ""),
            ("GET", "/report-h1/304", 304, "1", ""),
            // 静的配信は本文の段を呼ばない
            ("GET", "/report-file", 200, "1", H2_BODY),
        ] {
            let r = send(client, ports, method, path);
            let what = format!("{method} {path}");
            check(&veil, client, &what, &r, (status, Some(eos), body));
            // HEAD の長さは上流のまま（以前の HTTP/2・HTTP/3 は空の本文で本文の段を呼び、0 に書き換えていた）
            if method == "HEAD" && path == "/report-h2/origin" {
                let len = H2_BODY.len().to_string();
                assert_eq!(
                    r.header("content-length"),
                    Some(len.as_str()),
                    "{client:?} {what} {:?}",
                    r.headers
                );
            }
        }
        // 本文の段を呼ばない応答で本文を待つ Pause は守れない
        for (method, path) in [
            ("HEAD", "/rewrite-h1/x"),
            ("HEAD", "/rewrite-h2/origin"),
            ("GET", "/rewrite-h1/204"),
            ("GET", "/rewrite-file"),
        ] {
            let r = send(client, ports, method, path);
            assert_eq!(r.status, 503, "{client:?} {method} {path}\n{}", veil.log());
        }
    }
}

/// chunked・接続の終わりで区切る上流の応答でも同じで、`Content-Length` は 1 行だけ付く。HTTP/1.1 のクライアントでディスクへ
/// 溢れた本文は本文の段を通らないので、`end_of_stream` は真で、本文を待つ Pause は 503（黙って通さない）
#[test]
fn b758_response_end_of_stream_follows_the_buffered_body() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for path in ["fr/chunked", "fr/close"] {
            for (module, body) in [("report", H1_BODY), ("rewrite", "after-headers")] {
                let what = format!("/{module}-{path}");
                let r = send(client, ports, "GET", &what);
                check(&veil, client, &what, &r, (200, Some("0"), body));
                let lens: Vec<&str> = r
                    .headers
                    .iter()
                    .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                    .map(|(_, v)| v.as_str())
                    .collect();
                assert_eq!(
                    lens,
                    [body.len().to_string()],
                    "{client:?} {what} {:?}",
                    r.headers
                );
            }
        }
        // ディスクへ溢れるのは HTTP/1.1 のクライアントの経路だけ（HTTP/2・HTTP/3 はメモリに溜める）
        let spills = matches!(client, None | Some(Proto::H1));
        let r = send(client, ports, "GET", "/report-disk/x");
        let eos = if spills { "1" } else { "0" };
        check(
            &veil,
            client,
            "/report-disk/x",
            &r,
            (200, Some(eos), H1_BODY),
        );
        let r = send(client, ports, "GET", "/rewrite-disk/x");
        assert_eq!(
            r.status,
            if spills { 503 } else { 200 },
            "{client:?} /rewrite-disk/x\n{}",
            veil.log()
        );
    }
}

/// 本文を読む権限の無いモジュールは、同じルートに本文の段を持つモジュールがあっても真を受ける（偽を受けて Pause すると
/// `unsupported_pause` の 503 になる）。権限のあるモジュールは偽を受け、その本文の段が効く
#[test]
fn b758_response_end_of_stream_is_per_module() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for path in ["/mix-h1/x", "/mix-h2/origin"] {
            let r = send(client, ports, "GET", path);
            check(&veil, client, path, &r, (200, Some("0"), "after-headers"));
            assert_eq!(
                r.header("x-gate"),
                Some("1"),
                "{client:?} {path} {:?}",
                r.headers
            );
        }
    }
}

#[cfg(feature = "compression")]
fn gunzip(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut out)
        .expect("gzip body");
    out
}

/// `Content-Encoding` の全部の行の値（[`HttpResponse::header`] は最初の行だけ）
#[cfg(feature = "compression")]
fn content_encodings(r: &HttpResponse) -> Vec<&str> {
    r.headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// 本文の段が続く応答でも、応答ヘッダの段から見える `content-length`・`content-encoding` は上流の値（本文の段の
/// 書き換えと veil の圧縮より前）。HTTP/3 のクライアントと HTTP/1.1 の上流では、veil がフィルタの前に上流の
/// `content-length` を外すので、長さは見えないことがある（書き換えた後の値が見えないことは同じ）
#[cfg(feature = "compression")]
#[test]
fn b758_response_headers_phase_sees_the_upstream_framing() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for (path, len, encoding) in [
            ("/peek-h1/x", H1_BODY.len(), "-"),
            ("/peek-h1/identity", H1_BODY.len(), "identity"),
            ("/peek-h2/origin", H2_BODY.len(), "-"),
        ] {
            let r = send_with(client, ports, "GET", path, &[("accept-encoding", "gzip")]);
            assert_eq!(
                (
                    r.status,
                    r.header("x-seen-ce"),
                    r.header("content-encoding")
                ),
                (200, Some(encoding), Some("gzip")),
                "{client:?} {path} {:?}\n{}",
                r.headers,
                veil.log()
            );
            let seen = r.header("x-seen-len");
            #[cfg(feature = "http3")]
            let hidden = client == Some(Proto::H3) && path.starts_with("/peek-h1/");
            #[cfg(not(feature = "http3"))]
            let hidden = false;
            assert!(
                seen == Some(len.to_string().as_str()) || (hidden && seen == Some("-")),
                "{client:?} {path} {:?}",
                r.headers
            );
            assert_eq!(content_encodings(&r), ["gzip"], "{client:?} {path}");
            assert_eq!(gunzip(&r.body), b"after-headers", "{client:?} {path}");
        }
        // `identity` でない符号化の行が 1 つでもあれば圧縮せず、行もそのまま
        let path = "/peek-h1/two";
        let r = send_with(client, ports, "GET", path, &[("accept-encoding", "gzip")]);
        assert_eq!(
            (r.status, content_encodings(&r), r.text().as_str()),
            (200, vec!["identity", "br"], "after-headers"),
            "{client:?} {path} {:?}\n{}",
            r.headers,
            veil.log()
        );
    }
}

/// 応答ヘッダの段が `content-type` を圧縮の対象の型・対象でない型に置き換えると、圧縮の有無はそれに従う
#[cfg(feature = "compression")]
#[test]
fn b758_response_compression_follows_the_filtered_content_type() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil) = start(dir.path());
    for client in clients() {
        for (path, content_type, encoding, body) in [
            ("/to-binary-h1/x", "application/octet-stream", None, H1_BODY),
            (
                "/to-binary-h2/origin",
                "application/octet-stream",
                None,
                H2_BODY,
            ),
            ("/to-text-h1/bin", "text/plain", Some("gzip"), H1_BODY),
            ("/to-text-h2/blob", "text/plain", Some("gzip"), H2_BODY),
        ] {
            let r = send_with(client, ports, "GET", path, &[("accept-encoding", "gzip")]);
            assert_eq!(
                (
                    r.status,
                    r.header("content-type"),
                    r.header("content-encoding")
                ),
                (200, Some(content_type), encoding),
                "{client:?} {path} {:?}\n{}",
                r.headers,
                veil.log()
            );
            let got = match encoding {
                Some(_) => gunzip(&r.body),
                None => r.body,
            };
            assert_eq!(got, body.as_bytes(), "{client:?} {path}");
        }
    }
}
