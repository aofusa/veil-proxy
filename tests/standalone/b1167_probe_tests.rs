//! B-1167 の切り分けの probe（main へ入れない）: `http_call` を出して待つ要求の呼び出しが、全部上流に届くか。
//!
//! `f425_a_trap_reaches_only_requests_sharing_the_instance` の形から、呼び出しを出して待つ要求だけを残した物。F-425 の前の
//! 木でも同じソースで動くように、上流の台・門・モジュールはこのファイルの中に持ち、`instance_reuse` は書かない（既定）。
//!
//! veil は `threads = 1`。

use super::b1167_diag::diagnose;
use super::standalone::parity::*;
use super::standalone::*;
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

/// veil を起こし直して繰り返す回数（[`workers`] の組ごと）
const ROUNDS: usize = 5;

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

/// 要求ヘッダ `x-do: c` で、名前と同じ名前の上流へ `http_call` を出して待ち、応答で続けるモジュール
fn module(upstream: &str) -> String {
    let (hex, map_len) = get_headers(&format!("/{upstream}"));
    format!(
        r#"(module
  (import "env" "proxy_get_header_map_value"
    (func $header (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "x-do")
  (data (i32.const 32) "{upstream}")
  (data (i32.const 256) "{hex}")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $do i32)
    (if (i32.eqz (call $header (i32.const 0) (i32.const 16) (i32.const 4) (i32.const 136) (i32.const 140)))
      (then (local.set $do (i32.load8_u (i32.load (i32.const 136))))))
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

/// 接続ごとに、要求の見出しを読んでから `serve`（接続と、要求のパス）を呼ぶ上流。受理した接続の数を `accepted` に数える
fn spawn_upstream(
    accepted: Arc<AtomicUsize>,
    serve: impl Fn(TcpStream, &str) + Send + Sync + 'static,
) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let serve = std::sync::Arc::new(serve);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            accepted.fetch_add(1, Ordering::SeqCst);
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

/// 呼び出しを受けると知らせ、門が開いてから答える上流
struct Gate {
    port: u16,
    asked: mpsc::Receiver<()>,
    open: Arc<(Mutex<bool>, Condvar)>,
    /// 上流が受理した接続の数
    accepted: Arc<AtomicUsize>,
    /// 届いた知らせの数
    arrived: Cell<usize>,
    /// veil の平文のポート
    veil_port: u16,
}

impl Gate {
    fn new(veil_port: u16) -> Self {
        let (tx, asked) = mpsc::channel();
        let tx = Mutex::new(tx);
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&open);
        let accepted = Arc::new(AtomicUsize::new(0));
        let port = spawn_upstream(Arc::clone(&accepted), move |mut s, _| {
            let _ = tx.lock().unwrap().send(());
            let (open, changed) = &*gate;
            let open = open.lock().unwrap();
            drop(changed.wait_while(open, |open| !*open).unwrap());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });
        Self {
            port,
            asked,
            open,
            accepted,
            arrived: Cell::new(0),
            veil_port,
        }
    }

    fn wait_for_call(&self, veil: &VeilProcess, expected: usize) {
        if let Err(e) = self.asked.recv_timeout(Duration::from_secs(30)) {
            let diagnosis = diagnose(
                &self.asked,
                self.arrived.get(),
                expected,
                self.port,
                self.veil_port,
                &self.accepted,
            );
            panic!(
                "no call reached the upstream: {e}\n{diagnosis}\n{}",
                veil.log()
            );
        }
        self.arrived.set(self.arrived.get() + 1);
    }

    fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
}

/// 応答が届かなかったルートの固定の応答
const PASSED: &str = "passed";

/// モジュールと、そのモジュールだけのルート `/<名前>`、上流の門
fn start(modules: &[&str]) -> (tempfile::TempDir, Ports, Vec<Gate>, VeilProcess) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str("\n[wasm]\nenabled = true\n[wasm.defaults]\nmax_execution_time_ms = 10000\n");
    let mut rest = String::new();
    let mut gates = Vec::new();
    for name in modules {
        let path = dir.path().join(format!("{name}.wat"));
        std::fs::write(&path, module(name)).unwrap();
        config.push_str(&format!(
            "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\n\
             failure_policy = \"fail_closed\"\n[wasm.modules.capabilities]\nallow_http_calls = true\n\
             allow_send_local_response = true\nallow_request_headers_read = true\n",
            tp(&path)
        ));
        let gate = Gate::new(ports.clear);
        rest.push_str(&format!(
            "\n[upstreams.\"{name}\"]\nservers = [\"http://127.0.0.1:{}\"]\n\
             [[route]]\nmodules = [\"{name}\"]\n[route.conditions]\npath = \"/{name}\"\n\
             [route.action]\ntype = \"Respond\"\nbody = \"{PASSED}\"\n",
            gate.port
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

/// 同じワーカーが受けるプロトコルの組（平文の TCP・TLS の TCP・HTTP/3）
fn workers() -> Vec<Vec<Proto>> {
    let mut v = vec![vec![Proto::H1, Proto::H2c]];
    v.extend(
        all_protos()
            .into_iter()
            .filter(|p| !matches!(p, Proto::H1 | Proto::H2c))
            .map(|p| vec![p]),
    );
    v
}

/// `protos` のそれぞれで 2 つずつ、`http_call` を出して待つ要求を送る（全部の呼び出しが上流に届くまで待つ）
fn wait_in_calls(
    protos: &[Proto],
    ports: Ports,
    module: &'static str,
    gate: &Gate,
    veil: &VeilProcess,
) -> Vec<std::thread::JoinHandle<(u16, String)>> {
    let waiting: Vec<_> = protos
        .iter()
        .flat_map(|&proto| [proto, proto])
        .map(|proto| std::thread::spawn(move || ask(proto, ports, module, "c")))
        .collect();
    // 1 つがインスタンスを占有していれば、2 つ目は届かない
    for _ in &waiting {
        gate.wait_for_call(veil, waiting.len());
    }
    waiting
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_string())
}

/// `http_call` を出して待つ要求の呼び出しは全部上流に届き、門が開くと要求は先へ進む
#[test]
fn b1167_probe_http_calls_reach_the_upstream() {
    for protos in workers() {
        for round in 0..ROUNDS {
            let (_dir, ports, gates, veil) = start(&["one", "two", "bystander"]);
            // 落ちた時に、どの段かが分かる
            eprintln!("b1167: {protos:?} round {round} bystander");
            let bystanders = wait_in_calls(&protos, ports, "bystander", &gates[2], &veil);
            for (gate, name) in gates.iter().zip(["one", "two"]) {
                let what = format!("{name} {protos:?} round {round}");
                eprintln!("b1167: {what}");
                let waiting = wait_in_calls(&protos, ports, name, gate, &veil);
                gate.open();
                for w in waiting {
                    assert_eq!(w.join().unwrap(), ok(PASSED), "{what}\n{}", veil.log());
                }
            }
            gates[2].open();
            for w in bystanders {
                let r = w.join().unwrap();
                assert_eq!(r, ok(PASSED), "{protos:?} round {round}\n{}", veil.log());
            }
        }
    }
}
