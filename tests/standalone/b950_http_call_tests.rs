//! B-950: Proxy-Wasm の `http_call` をワーカーのランタイムの上で行う。期限は呼び出しの全体に掛かり、待つ間も同じワーカーが
//! ほかの要求に答え、溜める応答の量に上限があり、TLS・ホスト名の上流へは上流の設定どおりにつながる。
//! B-959: 1 つの `http_call` は、上流へ 1 回だけ届く。
//!
//! veil は `threads = 1`（呼び出しを待つワーカーと、ほかの要求・自分自身への呼び出しを受けるワーカーが同じ）。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// `GET <path>` の見出しの表（WAT の文字列と長さ）
fn get_headers(path: &str) -> (String, usize) {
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
    let hex = map.iter().map(|b| format!("\\{b:02x}")).collect();
    (hex, map.len())
}

/// 要求ヘッダの段で上流 `upstream` へ `GET <path>` を出して待ち、応答の本文をそのまま本文にした 200 のローカル応答を返す
/// モジュール（失敗した呼び出しの本文は、veil が書いた理由）
fn module(upstream: &str, path: &str, timeout_ms: u32) -> String {
    let (hex, map_len) = get_headers(path);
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
    )
}

/// 上流 `upstream` へ `/a`・`/b` を出せるモジュール（B-959）。`headers` は要求ヘッダの段（`(call $send 0)` が `/a`、
/// `(call $send 1)` が `/b`）と戻り値、`log` は `on_log`。`reply_at` 個目の応答で `ok` のローカル応答を返す
fn counting_module(upstream: &str, headers: &str, reply_at: u32, log: &str) -> String {
    let ((a, len), (b, _)) = (get_headers("/a"), get_headers("/b"));
    format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "{upstream}")
  (data (i32.const 64) "ok")
  (data (i32.const 256) "{a}")
  (data (i32.const 512) "{b}")
  (global $n (mut i32) (i32.const 0))
  (func $send (param i32)
    (if (call $http_call (i32.const 32) (i32.const {name_len})
        (i32.add (i32.const 256) (i32.mul (local.get 0) (i32.const 256))) (i32.const {len})
        (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 20000) (i32.const 128))
      (then unreachable)))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32) (global.set $n (i32.const 0)))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) {headers})
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (if (i32.eq (global.get $n) (i32.const {reply_at})) (then
      (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 64) (i32.const 2)
        (i32.const 0) (i32.const 0) (i32.const -1))))))
  (func (export "proxy_on_log") (param i32) {log})
)"#,
        name_len = upstream.len(),
    )
}

/// 接続ごとに、要求の見出しを読んでから `serve`（接続と、要求のパス）を呼ぶ上流
fn spawn_upstream(serve: impl Fn(TcpStream, &str) + Send + Sync + 'static) -> u16 {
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
                let req = String::from_utf8_lossy(&req).into_owned();
                serve(s, req.split(' ').nth(1).unwrap_or(""));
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

/// [`add`] のルートの応答（モジュールが答えなかった）
const NO_REPLY: &str = "the module did not answer";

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
    let slow = spawn_upstream(|mut s, _| {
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
    // 上流が受けた呼び出しの数（合図 1 つに 1 回しか答えないので、同じ呼び出しが 2 回届くと、片方は期限まで待つ。B-959）
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let hold = spawn_upstream(move |mut s, _| {
        counted.fetch_add(1, Ordering::SeqCst);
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
    let start = Instant::now();
    let waiting = std::thread::spawn(move || fetch(Proto::H1, ports, "GET", "/wait", &[], b""));
    seen.recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("the call did not reach its upstream: {e}\n{}", veil.log()));
    let mut steps = vec![("the call reached its upstream", start.elapsed())];
    for proto in all_protos() {
        let r = fetch(proto, ports, "GET", "/ok", &[], b"");
        assert_eq!(
            (r.status, r.body.as_slice()),
            (200, &b"ok"[..]),
            "{proto:?}"
        );
        steps.push(("another request was answered", start.elapsed()));
    }
    go.send(()).unwrap();
    steps.push(("the upstream was told to answer", start.elapsed()));
    let r = waiting
        .join()
        .map(|r| (r.status, String::from_utf8_lossy(&r.body).into_owned()));
    steps.push(("the waiting request ended", start.elapsed()));
    let calls = calls.load(Ordering::SeqCst);
    assert!(
        matches!(&r, Ok((200, body)) if body == "released") && calls == 1,
        "{:?}; the upstream got {calls} call(s); {steps:?}\n{}",
        r.ok(),
        veil.log()
    );
}

/// B-959: 1 つの `http_call` は、上流へ 1 回だけ届く。上流は 250ms 待って答えるので、1 つ目を待つ間に tick のスレッド
/// （100ms ごと）が必ず回る（ワーカーが行う呼び出しが tick のスレッドの登録にも在ると、2 つ目が 2 回届く）
#[test]
fn b959_each_http_call_reaches_its_upstream_once() {
    const REQUESTS: usize = 2;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // モジュールの名前（上流の組も分けるので、どのモジュールの呼び出しかが分かる）・中身・上流が受ける `/a`・`/b` の数
    let both = "(call $send (i32.const 0)) (call $send (i32.const 1))";
    let cases = [
        // 2 つとも待つ
        (
            "both",
            format!("{both} (i32.const 1)"),
            2,
            "",
            [REQUESTS, REQUESTS],
            "ok",
        ),
        // 1 つ目の応答で答えを決める: 2 つ目は送らない
        (
            "first",
            format!("{both} (i32.const 1)"),
            1,
            "",
            [REQUESTS, 0],
            "ok",
        ),
        // 待たずに続ける: 2 つとも送る
        (
            "forget",
            format!("{both} (i32.const 0)"),
            9,
            "",
            [REQUESTS, REQUESTS],
            NO_REPLY,
        ),
        // `on_log` から出す
        (
            "log",
            "(i32.const 0)".to_string(),
            9,
            "(call $send (i32.const 0))",
            [REQUESTS, 0],
            NO_REPLY,
        ),
    ];
    let mut config = listeners_toml(ports, &cert, &key);
    let mut routes = String::new();
    config.push_str("\n[wasm]\nenabled = true\n");
    let mut upstreams = Vec::new();
    for (name, headers, reply_at, log, expected, body) in &cases {
        for reuse in [false, true] {
            let name = format!("{name}-{reuse}");
            let got = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
            let counted = got.clone();
            let port = spawn_upstream(move |mut s, path| {
                counted[usize::from(path == "/b")].fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(250));
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            });
            let wat = counting_module(&name, headers, *reply_at, log);
            add(dir.path(), &mut config, &mut routes, &name, &wat);
            if reuse {
                config = config.replace(
                    &format!("name = \"{name}\"\n"),
                    &format!("name = \"{name}\"\ninstance_reuse = true\n"),
                );
            }
            routes.push_str(&format!(
                "\n[upstreams.\"{name}\"]\nservers = [\"http://127.0.0.1:{port}\"]\n"
            ));
            upstreams.push((name, got, *expected, *body));
        }
    }
    config.push_str(&routes);
    let veil = spawn_config(dir.path(), ports, &config);
    for (name, _, _, body) in &upstreams {
        for _ in 0..REQUESTS {
            let r = fetch(Proto::H1, ports, "GET", &format!("/{name}"), &[], b"");
            assert_eq!(
                (r.status, String::from_utf8_lossy(&r.body).as_ref()),
                (200, *body),
                "{name}\n{}",
                veil.log()
            );
        }
    }
    let counts = || -> Vec<(&str, [usize; 2])> {
        upstreams
            .iter()
            .map(|(n, got, ..)| (n.as_str(), [0, 1].map(|i| got[i].load(Ordering::SeqCst))))
            .collect()
    };
    let expected: Vec<_> = upstreams
        .iter()
        .map(|(n, _, e, _)| (n.as_str(), *e))
        .collect();
    // tick のスレッドは 1 つずつ行うので、届き切るまで待ってから、余分が届かないことを見る
    wait_until(Duration::from_secs(30), || counts() == expected);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(counts(), expected, "{}", veil.log());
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
        ("h2-upstream", "tls-h2", "/ok"),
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

[upstreams."tls-h2"]
servers = [{{ url = "https://127.0.0.1:{tls}", sni_name = "localhost", http2 = "on" }}]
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
        // プロキシは HTTP/2 で話す上流（相手も `h2` を選べる）でも、`http_call` は HTTP/1.1 だけを名乗る
        ("/h2-upstream", "ok"),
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

/// 証拠: 1 件の呼び出しを何度も出し、上流が受けた数と、合図を待つ形が止まらないことを見る
#[test]
fn b950_evidence_single_call_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let up = spawn_upstream(move |mut s, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2));
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nreleased");
    });
    let mut config = listeners_toml(ports, &cert, &key);
    let mut routes = String::new();
    config.push_str("\n[wasm]\nenabled = true\n");
    let wat = module("hold", "/", 20_000);
    add(dir.path(), &mut config, &mut routes, "wait", &wat);
    config.push_str(&format!(
        "\n[upstreams.\"hold\"]\nservers = [\"http://127.0.0.1:{up}\"]\n{routes}"
    ));
    let _veil = spawn_config(dir.path(), ports, &config);
    let (mut n, mut slowest) = (0usize, Duration::ZERO);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        let t = Instant::now();
        let r = fetch(Proto::H1, ports, "GET", "/wait", &[], b"");
        assert_eq!(
            (r.status, &r.body[..]),
            (200, &b"released"[..]),
            "request {n}"
        );
        slowest = slowest.max(t.elapsed());
        n += 1;
    }
    std::thread::sleep(Duration::from_millis(500));
    let calls = calls.load(Ordering::SeqCst);
    println!("evidence: {n} requests, {calls} calls, slowest {slowest:?}");
    assert_eq!(calls, n, "{n} requests, {calls} calls, slowest {slowest:?}");
}

/// 証拠: 合図 1 つに 1 回しか答えない上流への呼び出しを、1 つの veil の中で繰り返す（赤になった試験と同じ形）
#[test]
fn b950_evidence_gated_calls() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (go, gate) = mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    let (calls, answers) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (counted, answered) = (calls.clone(), answers.clone());
    let hold = spawn_upstream(move |mut s, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        if gate.lock().unwrap().recv().is_ok() {
            answered.fetch_add(1, Ordering::SeqCst);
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
    let _veil = spawn_config(dir.path(), ports, &config);
    let load = |c: &Arc<AtomicUsize>| c.load(Ordering::SeqCst);
    let flush = || {
        for _ in 0..200 {
            let (c, a) = (load(&calls), load(&answers));
            if c == a {
                return;
            }
            let _ = go.send(());
            while load(&answers) == a {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    };
    let (mut n, mut stuck, mut twice) = (0usize, Vec::new(), 0usize);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(300) {
        flush();
        let before = load(&calls);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = fetch(Proto::H1, ports, "GET", "/wait", &[], b"");
            let _ = tx.send((r.status, r.body));
        });
        while load(&calls) == before {
            std::thread::sleep(Duration::from_micros(200));
        }
        let proto = if n % 4 == 0 { Proto::H2c } else { Proto::H1 };
        let r = fetch(proto, ports, "GET", "/ok", &[], b"");
        assert_eq!(r.status, 200);
        go.send(()).unwrap();
        let r = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(r) => r,
            Err(_) => {
                // 止まった: 上流が受けた数と、もう 1 回答えれば進むか
                let got = load(&calls) - before;
                go.send(()).unwrap();
                let r = rx.recv_timeout(Duration::from_secs(5));
                stuck.push((n, got, r.is_ok()));
                r.unwrap_or((0, Vec::new()))
            }
        };
        assert!(r.0 == 0 || r == (200, b"released".to_vec()), "{r:?}");
        twice += usize::from(load(&calls) - before > 1);
        n += 1;
    }
    println!("evidence: gated {n} requests, stuck (request, calls, freed by one more answer) {stuck:?}, twice {twice}");
    assert!(
        stuck.is_empty() && twice == 0,
        "{n} requests, stuck {stuck:?}, twice {twice}"
    );
}
