//! F-425: `instance_reuse = true` のモジュールは、ワーカーの処理中の要求で 1 つのインスタンスを共有する。`http_call` の応答を
//! 待つ間はほかの要求が進み、トラップはそのインスタンスに context を持つ要求だけに及ぶ。`false` は要求ごとに別のインスタンス。
//!
//! veil は `threads = 1`（どのプロトコルの要求も同じワーカー）。

use super::b950_http_call_tests::{get_headers, spawn_upstream};
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

/// 要求ヘッダ `x-do` で振る舞いを変えるモジュール（名前と同じ名前の上流を呼ぶ）。`c`: `http_call` を出して待ち、応答で続ける。
/// `t`: トラップ。`r`: `on_configure` の回数と要求の段の回数を 2 文字（`'0'` からの差）で返す。ほか: 続ける（ルートの固定の応答）
fn module(upstream: &str) -> String {
    let (hex, map_len) = get_headers(&format!("/{upstream}"));
    format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_value"
    (func $header (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "x-do")
  (data (i32.const 32) "{upstream}")
  (data (i32.const 256) "{hex}")
  (global $conf (mut i32) (i32.const 0))
  (global $reqs (mut i32) (i32.const 0))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (global.set $conf (i32.add (global.get $conf) (i32.const 1)))
    (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $do i32)
    (if (i32.eqz (call $header (i32.const 0) (i32.const 16) (i32.const 4) (i32.const 136) (i32.const 140)))
      (then (local.set $do (i32.load8_u (i32.load (i32.const 136))))))
    (global.set $reqs (i32.add (global.get $reqs) (i32.const 1)))
    (if (i32.eq (local.get $do) (i32.const 116)) (then unreachable))
    (if (i32.eq (local.get $do) (i32.const 114))
      (then
        (i32.store8 (i32.const 0) (i32.add (i32.const 48) (global.get $conf)))
        (i32.store8 (i32.const 1) (i32.add (i32.const 48) (global.get $reqs)))
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 2)
          (i32.const 0) (i32.const 0) (i32.const -1)))))
    (if (i32.eq (local.get $do) (i32.const 99))
      (then
        (if (call $http_call (i32.const 32) (i32.const {name_len}) (i32.const 256) (i32.const {map_len})
            (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 60000) (i32.const 128))
          (then unreachable))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (drop (call $continue (i32.const 0))))
)"#,
        name_len = upstream.len(),
    )
}

/// 呼び出しを受けると知らせ、門が開いてから答える上流
struct Gate {
    port: u16,
    asked: mpsc::Receiver<()>,
    open: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    fn new() -> Self {
        let (tx, asked) = mpsc::channel();
        let tx = Mutex::new(tx);
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&open);
        let port = spawn_upstream(move |mut s, _| {
            let _ = tx.lock().unwrap().send(());
            let (open, changed) = &*gate;
            let open = open.lock().unwrap();
            drop(changed.wait_while(open, |open| !*open).unwrap());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });
        Self { port, asked, open }
    }

    fn wait_for_call(&self, veil: &VeilProcess) {
        self.asked
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|e| panic!("no call reached the upstream: {e}\n{}", veil.log()));
    }

    fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
}

/// 応答が届かなかったルートの固定の応答
const PASSED: &str = "passed";

/// `(名前, instance_reuse, failure_policy)` のモジュールと、そのモジュールだけのルート `/<名前>`、上流の門
fn start(modules: &[(&str, bool, &str)]) -> (tempfile::TempDir, Ports, Vec<Gate>, VeilProcess) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str("\n[wasm]\nenabled = true\n");
    let mut rest = String::new();
    let mut gates = Vec::new();
    for (name, reuse, policy) in modules {
        let path = dir.path().join(format!("{name}.wat"));
        std::fs::write(&path, module(name)).unwrap();
        config.push_str(&format!(
            "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\ninstance_reuse = {reuse}\n\
             failure_policy = \"{policy}\"\n[wasm.modules.capabilities]\nallow_http_calls = true\n\
             allow_send_local_response = true\nallow_request_headers_read = true\n",
            tp(&path)
        ));
        let gate = Gate::new();
        // `loop` の上流は veil 自身
        let upstream = if *name == "loop" {
            ports.clear
        } else {
            gate.port
        };
        rest.push_str(&format!(
            "\n[upstreams.\"{name}\"]\nservers = [\"http://127.0.0.1:{}\"]\n\
             [[route]]\nmodules = [\"{name}\"]\n[route.conditions]\npath = \"/{name}\"\n\
             [route.action]\ntype = \"Respond\"\nbody = \"{PASSED}\"\n",
            upstream
        ));
        gates.push(gate);
    }
    config.push_str(&rest);
    let veil = spawn_config(dir.path(), ports, &config);
    (dir, ports, gates, veil)
}

/// `x-do: <what>` の要求の応答（ステータスと本文）
fn ask(proto: Proto, ports: Ports, module: &str, what: &str) -> (u16, String) {
    let path = format!("/{module}");
    let r = fetch(proto, ports, "GET", &path, &[("x-do", what)], b"");
    (r.status, String::from_utf8_lossy(&r.body).into_owned())
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_string())
}

/// `http_call` の応答を待つ要求は、同じインスタンスを使うほかの要求を止めない。どのプロトコルの要求も同じインスタンスで進む
#[test]
fn f425_other_requests_run_in_the_instance_while_an_http_call_waits() {
    let (_dir, ports, gates, veil) = start(&[
        ("shared", true, "fail_closed"),
        ("fresh", false, "fail_closed"),
    ]);
    for (gate, (name, shared)) in gates.iter().zip([("shared", true), ("fresh", false)]) {
        let waiting: Vec<_> = all_protos()
            .into_iter()
            .map(|proto| std::thread::spawn(move || ask(proto, ports, name, "c")))
            .collect();
        // 全部の呼び出しが同時に上流で待つ（1 つがインスタンスを占有していれば、2 つ目は届かない）
        for _ in &waiting {
            gate.wait_for_call(&veil);
        }
        let mut seen = waiting.len() as u8;
        for proto in all_protos() {
            seen = if shared { seen + 1 } else { 1 };
            let expected = format!("1{}", char::from(b'0' + seen));
            assert_eq!(
                ask(proto, ports, name, "r"),
                ok(&expected),
                "{proto:?}\n{}",
                veil.log()
            );
        }
        gate.open();
        for w in waiting {
            assert_eq!(w.join().unwrap(), ok(PASSED), "{name}\n{}", veil.log());
        }
    }
}

/// トラップは、同じインスタンスに context を持つ処理中の要求にだけ及ぶ（`failure_policy` に従う）。後から来る要求は新しい
/// インスタンスで進み、別のモジュールの要求と、使い回さないモジュールの処理中の要求は影響を受けない
#[test]
fn f425_a_trap_reaches_only_requests_sharing_the_instance() {
    let modules = [
        ("closed", true, "fail_closed"),
        ("open", true, "fail_open"),
        ("fresh", false, "fail_closed"),
        ("bystander", true, "fail_closed"),
    ];
    let (_dir, ports, gates, veil) = start(&modules);
    let bystander = std::thread::spawn(move || ask(Proto::H1, ports, "bystander", "c"));
    gates[3].wait_for_call(&veil);
    for (gate, (name, reuse, policy)) in gates.iter().zip(modules).take(3) {
        let open = policy == "fail_open";
        let waiting: Vec<_> = all_protos()
            .into_iter()
            .map(|proto| std::thread::spawn(move || (proto, ask(proto, ports, name, "c"))))
            .collect();
        for _ in &waiting {
            gate.wait_for_call(&veil);
        }
        let (status, _) = ask(Proto::H1, ports, name, "t");
        assert_eq!(
            status,
            if open { 200 } else { 503 },
            "{name}\n{}",
            veil.log()
        );
        // 後から来る要求
        assert_eq!(
            ask(Proto::H1, ports, name, "r"),
            ok("11"),
            "{name}\n{}",
            veil.log()
        );
        gate.open();
        for w in waiting {
            let (proto, (status, body)) = w.join().unwrap();
            if reuse && !open {
                assert_eq!(status, 503, "{name} {proto:?}\n{}", veil.log());
            } else {
                assert_eq!(
                    (status, body),
                    ok(PASSED),
                    "{name} {proto:?}\n{}",
                    veil.log()
                );
            }
        }
    }
    gates[3].open();
    assert_eq!(bystander.join().unwrap(), ok(PASSED), "{}", veil.log());
    // 別のモジュールのインスタンスは替わっていない
    assert_eq!(
        ask(Proto::H1, ports, "bystander", "r"),
        ok("12"),
        "{}",
        veil.log()
    );
}

/// 応答を待つ途中でクライアントが接続を切っても、インスタンスは残る（要求をまたぐ状態が消えない）
#[test]
fn f425_a_closed_connection_does_not_replace_the_instance() {
    let (_dir, ports, gates, veil) = start(&[("shared", true, "fail_closed")]);
    for _ in 0..3 {
        let mut s = connect_local(ports.clear, Duration::from_secs(5)).unwrap();
        s.write_all(b"GET /shared HTTP/1.1\r\nHost: localhost\r\nx-do: c\r\n\r\n")
            .unwrap();
        gates[0].wait_for_call(&veil);
        drop(s);
    }
    assert_eq!(
        ask(Proto::H1, ports, "shared", "r"),
        ok("14"),
        "{}",
        veil.log()
    );
    gates[0].open();
    // 切れた要求の応答の後も、同じインスタンスで進む
    let mut s = connect_local(ports.clear, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(b"GET /shared HTTP/1.1\r\nHost: localhost\r\nx-do: r\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    s.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("15"), "{response}\n{}", veil.log());
}

/// `http_call` で自分自身の、同じモジュールのルートを呼べる（ワーカーは 1 本。待つ要求がインスタンスを占有していれば、
/// 呼ばれた側が進めずに期限切れになる）
#[test]
fn f425_an_http_call_can_reach_the_same_module() {
    let (_dir, ports, _gates, veil) = start(&[("loop", true, "fail_closed")]);
    for proto in all_protos() {
        let r = ask(proto, ports, "loop", "c");
        assert_eq!(r, ok(PASSED), "{proto:?}\n{}", veil.log());
    }
    // 呼んだ側と呼ばれた側が、同じインスタンスで 1 回ずつ
    let seen = char::from(b'0' + 2 * all_protos().len() as u8 + 1);
    let expected = format!("1{seen}");
    assert_eq!(
        ask(Proto::H1, ports, "loop", "r"),
        ok(&expected),
        "{}",
        veil.log()
    );
}
