//! B-950: Proxy-Wasm の `http_call` をワーカーのランタイムの上で行う。期限は呼び出しの全体に掛かり、待つ間も同じワーカーが
//! ほかの要求に答え、溜める応答の量に上限があり、TLS・ホスト名の上流へは上流の設定どおりにつながる。
//!
//! veil は `threads = 1`（呼び出しを待つワーカーと、ほかの要求・自分自身への呼び出しを受けるワーカーが同じ）。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

/// 要求ヘッダの段で上流 `upstream` へ `GET <path>` を出して待ち、応答の本文をそのまま本文にした 200 のローカル応答を返す
/// モジュール（失敗した呼び出しの本文は、veil が書いた理由）
fn module(upstream: &str, path: &str, timeout_ms: u32) -> String {
    let mut map = Vec::new();
    let rows = [(":method", "GET"), (":path", path), (":authority", "x")];
    map.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (k, v) in rows {
        map.extend_from_slice(&(k.len() as u32).to_le_bytes());
        map.extend_from_slice(&(v.len() as u32).to_le_bytes());
    }
    for (k, v) in rows {
        map.extend(k.bytes().chain([0]).chain(v.bytes()).chain([0]));
    }
    let hex: String = map.iter().map(|b| format!("\\{b:02x}")).collect();
    format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_buffer_bytes"
    (func $buffer (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "{upstream}")
  (data (i32.const 256) "{hex}")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (call $http_call (i32.const 32) (i32.const {name_len}) (i32.const 256) (i32.const {map_len})
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const {timeout_ms}) (i32.const 128))
    (if (result i32) (then unreachable) (else (i32.const 1))))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32) (param $size i32) (param i32)
    (if (call $buffer (i32.const 4) (i32.const 0) (local.get $size) (i32.const 136) (i32.const 140))
      (then unreachable))
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0)
      (i32.load (i32.const 136)) (i32.load (i32.const 140))
      (i32.const 0) (i32.const 0) (i32.const -1))))
)"#,
        name_len = upstream.len(),
        map_len = map.len(),
    )
}

/// 接続ごとに、要求の見出しを読んでから `serve` を呼ぶ上流
fn spawn_upstream(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let serve = std::sync::Arc::new(serve);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let serve = serve.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
                let (mut req, mut tmp) = (Vec::new(), [0u8; 4096]);
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => req.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                serve(s);
            });
        }
    });
    port
}

/// `[[wasm.modules]]` とルート（`/<name>`）を足す
fn add(dir: &std::path::Path, wasm: &mut String, routes: &mut String, name: &str, wat: &str) {
    let path = dir.join(format!("{name}.wat"));
    std::fs::write(&path, wat).unwrap();
    wasm.push_str(&format!(
        "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\n[wasm.modules.capabilities]\n\
         allow_http_calls = true\nallow_send_local_response = true\n\
         allow_request_headers_read = true\n",
        tp(&path)
    ));
    routes.push_str(&format!(
        "\n[[route]]\nmodules = [\"{name}\"]\n[route.conditions]\npath = \"/{name}\"\n\
         [route.action]\ntype = \"Respond\"\nbody = \"the module did not answer\"\n"
    ));
}

fn respond(path: &str, body: &str) -> String {
    format!(
        "\n[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Respond\"\nbody = \"{body}\"\n"
    )
}

/// 少しずつ送る上流（50ms に 1 バイト、全部で約 30 秒）への呼び出しは、読みの 1 回ごとには進んでいても、`timeout_ms` で失敗する
/// （どのプロトコルのクライアントでも）
#[test]
fn b950_http_call_to_a_trickling_upstream_ends_at_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let slow = spawn_upstream(|mut s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 600\r\n\r\n");
        while s.write_all(b".").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let mut config = listeners_toml(ports, &cert, &key);
    let mut routes = String::new();
    config.push_str("\n[wasm]\nenabled = true\n");
    let wat = module("slow", "/", 700);
    add(dir.path(), &mut config, &mut routes, "trickle", &wat);
    config.push_str(&format!(
        "\n[upstreams.\"slow\"]\nservers = [\"http://127.0.0.1:{slow}\"]\n{routes}"
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    for proto in all_protos() {
        let r = fetch(proto, ports, "GET", "/trickle", &[], b"");
        assert_eq!(
            (r.status, String::from_utf8_lossy(&r.body).as_ref()),
            (200, "HTTP call failed: timed out after 700 ms"),
            "{proto:?}\n{}",
            veil.log()
        );
    }
}

/// 呼び出しが応答を待つ間、同じワーカーがほかの要求に答える: 上流は、ほかの要求の応答が届いてから答える（ワーカーが塞がって
/// いれば、呼び出しが期限で失敗するまで届かない）
#[test]
fn b950_the_worker_serves_other_requests_while_an_http_call_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (asked, seen) = mpsc::channel::<()>();
    let (go, gate) = mpsc::channel::<()>();
    let (asked, gate) = (std::sync::Mutex::new(asked), std::sync::Mutex::new(gate));
    let hold = spawn_upstream(move |mut s| {
        let _ = asked.lock().unwrap().send(());
        if gate.lock().unwrap().recv().is_ok() {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nreleased");
        }
    });
    let mut config = listeners_toml(ports, &cert, &key);
    let mut routes = respond("/ok", "ok");
    config.push_str("\n[wasm]\nenabled = true\n");
    let wat = module("hold", "/", 20_000);
    add(dir.path(), &mut config, &mut routes, "wait", &wat);
    config.push_str(&format!(
        "\n[upstreams.\"hold\"]\nservers = [\"http://127.0.0.1:{hold}\"]\n{routes}"
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    let waiting = std::thread::spawn(move || fetch(Proto::H1, ports, "GET", "/wait", &[], b""));
    seen.recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("the call did not reach its upstream: {e}\n{}", veil.log()));
    for proto in all_protos() {
        let r = fetch(proto, ports, "GET", "/ok", &[], b"");
        assert_eq!(
            (r.status, r.body.as_slice()),
            (200, &b"ok"[..]),
            "{proto:?}"
        );
    }
    go.send(()).unwrap();
    let r = waiting.join().unwrap();
    assert_eq!(
        (r.status, String::from_utf8_lossy(&r.body).as_ref()),
        (200, "released"),
        "{}",
        veil.log()
    );
}

/// 上流の設定どおりにつながる: 自前の CA と `sni_name` の TLS の上流・ホスト名の上流（どちらも veil 自身）。既定の信頼
/// アンカーで検証できない TLS の上流と、`http_call_max_response_bytes` を超える応答は失敗になる
#[test]
fn b950_http_call_uses_the_upstream_settings_and_the_response_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let mut routes = respond("/ok", "ok") + &respond("/big", &"b".repeat(1001));
    config.push_str("\n[wasm]\nenabled = true\nhttp_call_max_response_bytes = 1000\n");
    for (name, upstream, path) in [
        ("own-ca", "tls", "/ok"),
        ("unknown-ca", "tls-unknown", "/ok"),
        ("host-name", "name", "/ok"),
        ("too-big", "name", "/big"),
    ] {
        let wat = module(upstream, path, 20_000);
        add(dir.path(), &mut config, &mut routes, name, &wat);
    }
    config.push_str(&format!(
        r#"
[upstreams."tls"]
servers = [{{ url = "https://127.0.0.1:{tls}", sni_name = "localhost" }}]
tls_ca = "{ca}"

[upstreams."tls-unknown"]
servers = [{{ url = "https://127.0.0.1:{tls}", sni_name = "localhost" }}]

[upstreams."name"]
servers = ["http://localhost:{clear}"]
{routes}"#,
        tls = ports.tls,
        clear = ports.clear,
        ca = tp(&cert),
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    for (path, expected) in [
        ("/own-ca", "ok"),
        ("/unknown-ca", "HTTP call failed: TLS handshake failed: "),
        ("/host-name", "ok"),
        (
            "/too-big",
            "HTTP call failed: response body exceeds the 1000 byte limit",
        ),
    ] {
        let r = fetch(Proto::H1, ports, "GET", path, &[], b"");
        let body = String::from_utf8_lossy(&r.body);
        let matches = if expected.ends_with(' ') {
            body.starts_with(expected)
        } else {
            body == expected
        };
        assert!(
            r.status == 200 && matches,
            "{path}: {} {body:?}\n{}",
            r.status,
            veil.log()
        );
    }
}
