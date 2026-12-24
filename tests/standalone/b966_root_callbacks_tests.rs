//! B-966 の第 1 段: root（プラグイン）のコンテキストが出す呼び出しと、root へ届くコールバック。Rust SDK をそのまま使うフィルタ
//! （`tests/fixtures/b966-root-context-filter`）を試験の中で組み立てる。
//!
//! - B-966: `on_configure` で `http_call` を出すモジュールに要求が来ても、上流への呼び出しは、要求の段のために作ったインスタンスの
//!   数 × 件数で止まる（以前は、応答を届けるためのインスタンスの起動がまた呼び出しを出し、倍々に増え続けた）
//! - B-973: `http_call` の応答のコールバックの context_id は root の ID（Go・C++ の SDK は、その ID で root を引く）
//! - B-974: 起動時（とリロード）の検査は、プラグインの設定の中身を見せる。断られた設定では、起動せず、リロードもしない。検査の
//!   間の呼び出しは上流へ出ない

use super::b950_http_call_tests::get_headers;
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// フィルタを 1 回だけ組み立てる
fn filter() -> &'static Path {
    static WASM: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &WASM
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/b966-root-context-filter");
            let dir = tempfile::tempdir().unwrap();
            let run = |cmd: &mut Command| {
                let out = cmd.current_dir(&src).output().unwrap();
                assert!(
                    out.status.success(),
                    "{cmd:?}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            run(Command::new("rustup").args(["target", "add", "wasm32-unknown-unknown"]));
            run(Command::new("cargo")
                .args(["build", "--release", "--locked"])
                .args(["--target", "wasm32-unknown-unknown", "--target-dir"])
                .arg(dir.path())
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS"));
            let wasm = dir
                .path()
                .join("wasm32-unknown-unknown/release/b966_root_context_filter.wasm");
            assert!(wasm.exists());
            (dir, wasm)
        })
        .1
}

/// 上流が受けた要求のパス（受けた順）
type Calls = Arc<Mutex<Vec<String>>>;

/// すぐ答える上流（本文は `v<通し番号>`）。`hold` のパスは、`hold` のロックが外れるまで答えない
fn upstream(hold: Option<(&'static str, Arc<Mutex<()>>)>) -> (u16, Calls) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let (seen, hold) = (seen.clone(), hold.clone());
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let (mut req, mut tmp) = (Vec::new(), [0u8; 4096]);
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => req.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let req = String::from_utf8_lossy(&req).into_owned();
                let path = req.split(' ').nth(1).unwrap_or("").to_string();
                let n = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(path.clone());
                    seen.len()
                };
                if let Some((_, gate)) = hold.filter(|(held, _)| *held == path) {
                    drop(gate.lock().unwrap_or_else(|e| e.into_inner()));
                }
                let body = format!("v{n}");
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (port, calls)
}

fn count(calls: &Calls, path: &str) -> usize {
    calls.lock().unwrap().iter().filter(|p| *p == path).count()
}

/// モジュール `m`（`wasm`）1 つをルート `/p` で使う設定。`up` は上流 `u` のポート
fn module_toml(dir: &Path, ports: Ports, wasm: &Path, conf: &str, reuse: bool, up: u16) -> String {
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    let (cert, key) = if cert.exists() && key.exists() {
        (cert, key)
    } else {
        write_self_signed(dir)
    };
    format!(
        r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "m"
path = "{wasm}"
instance_reuse = {reuse}
configuration = "{conf}"

[wasm.modules.capabilities]
allow_logging = true
allow_shared_data = true
allow_http_calls = true
allow_send_local_response = true
allow_request_headers_read = true
allowed_properties = ["*"]

[upstreams."u"]
servers = ["http://127.0.0.1:{up}"]

[[route]]
modules = ["m"]
[route.conditions]
path = "/p"
[route.action]
type = "Respond"
body = "the module did not answer"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        wasm = tp(wasm),
    )
}

struct Server {
    veil: VeilProcess,
    ports: Ports,
    calls: Calls,
    up: u16,
    dir: tempfile::TempDir,
}

/// SDK のフィルタ 1 つの veil を起こす
fn start(conf: &str, reuse: bool) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (up, calls) = upstream(None);
    let conf = format!("up=u {conf}");
    let config = module_toml(dir.path(), ports, filter(), &conf, reuse, up);
    let veil = spawn_config(dir.path(), ports, &config);
    Server {
        veil,
        ports,
        calls,
        up,
        dir,
    }
}

impl Server {
    fn get(&self) -> HttpResponse {
        fetch(Proto::H1, self.ports, "GET", "/p", &[], b"")
    }
}

fn h<'a>(r: &'a HttpResponse, name: &str) -> &'a str {
    r.header(name).unwrap_or("")
}

/// `on_configure` の `http_call` は、要求の段のために作ったインスタンスの数 × 件数だけ上流へ届き、その後は増えない
#[test]
fn b966_calls_from_on_configure_do_not_multiply() {
    let shapes = [(1, 1), (2, 1), (2, 0)];
    filter();
    std::thread::scope(|scope| {
        for (n, cont) in shapes {
            for reuse in [false, true] {
                scope.spawn(move || {
                    let name = format!("calls={n} cont={cont} reuse={reuse}");
                    let s = start(&format!("calls={n} cont={cont}"), reuse);
                    // 要求が来るまでは、起動時の検査を含めて 1 件も出ない
                    std::thread::sleep(Duration::from_secs(1));
                    assert_eq!(count(&s.calls, "/cfg"), 0, "{name}");
                    assert_eq!(s.get().status, 200, "{name}\n{}", s.veil.log());
                    // 使い回さないモジュールは、要求ヘッダの段と on_log の段に 1 つずつインスタンスを作る
                    let want = n * if reuse { 1 } else { 2 };
                    assert!(
                        wait_until(Duration::from_secs(20), || count(&s.calls, "/cfg") >= want),
                        "{name}: {} of {want}\n{}",
                        count(&s.calls, "/cfg"),
                        s.veil.log()
                    );
                    // tick のスレッドは約 100 ms ごとに回る（以前はこの間に、1 件なら約 100 件、2 件なら約 8,000 件）
                    std::thread::sleep(Duration::from_secs(10));
                    assert_eq!(count(&s.calls, "/cfg"), want, "{name}\n{}", s.veil.log());
                    assert_eq!(s.get().status, 200, "{name}\n{}", s.veil.log());
                });
            }
        }
    });
}

/// 要求の段が待つなら、同じインスタンスの `on_configure` が出した呼び出しもワーカーが行い、応答は root へ 1 回届く
#[test]
fn b966_a_root_call_is_delivered_while_the_first_request_waits() {
    for reuse in [false, true] {
        let s = start("calls=1 own=1", reuse);
        let r = s.get();
        assert_eq!(r.status, 200, "reuse={reuse}\n{}", s.veil.log());
        assert_eq!(h(&r, "x-shared-rootresp"), "1", "reuse={reuse}");
        assert!(h(&r, "x-root-value").starts_with('v'), "reuse={reuse}");
    }
}

/// context_id が root の ID（1）でなければトラップするモジュール（Go・C++ の SDK の代わり）が、応答のコールバックで要求に答える・
/// 要求を再開する。コールバックの間のホスト関数は、その要求に働く
#[test]
fn b973_http_call_response_callback_receives_the_root_context_id() {
    let (hex, len) = get_headers("/own");
    // 応答の本文をそのまま本文にして答える・要求を再開する（ルートの応答になる）
    let reply = r#"(if (call $buffer (i32.const 4) (i32.const 0) (local.get $size) (i32.const 136) (i32.const 140))
      (then unreachable))
    (drop (call $slr (i32.const 201) (i32.const 0) (i32.const 0)
      (i32.load (i32.const 136)) (i32.load (i32.const 140)) (i32.const 0) (i32.const 0) (i32.const -1)))"#;
    let resume = "(drop (call $continue (i32.const 0)))";
    for (action, status, body) in [
        (reply, 201, "v"),
        (resume, 200, "the module did not answer"),
    ] {
        let wat = format!(
            r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_buffer_bytes"
    (func $buffer (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "u")
  (data (i32.const 256) "{hex}")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (if (call $http_call (i32.const 32) (i32.const 1) (i32.const 256) (i32.const {len})
        (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 5000) (i32.const 128))
      (then unreachable))
    (i32.const 1))
  (func (export "proxy_on_http_call_response") (param $ctx i32) (param i32 i32) (param $size i32) (param i32)
    (if (i32.ne (local.get $ctx) (i32.const 1)) (then unreachable))
    {action})
)"#
        );
        for reuse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let wasm = dir.path().join("m.wat");
            std::fs::write(&wasm, &wat).unwrap();
            let ports = Ports::alloc();
            let (up, _calls) = upstream(None);
            let config = module_toml(dir.path(), ports, &wasm, "", reuse, up);
            let veil = spawn_config(dir.path(), ports, &config);
            // 2 巡目は、使い回すモジュールでは同じインスタンスの 2 つ目からの要求
            for proto in all_protos().into_iter().chain(all_protos()) {
                let r = fetch(proto, ports, "GET", "/p", &[], b"");
                assert_eq!(r.status, status, "{proto:?} {reuse}\n{}", veil.log());
                assert!(
                    r.text().starts_with(body),
                    "{proto:?} {reuse}: {}",
                    r.text()
                );
            }
        }
    }
}

/// 設定を断るフィルタは、起動を拒否する
#[test]
fn b974_a_rejected_configuration_fails_the_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (up, _calls) = upstream(None);
    let config = module_toml(
        dir.path(),
        Ports::alloc(),
        filter(),
        "up=u reject=1",
        true,
        up,
    );
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let mut veil = VeilProcess::spawn(&path, &[], &[]);
    let status = veil.wait_exit(WASM_STARTUP);
    let log = veil.log();
    let status = status.unwrap_or_else(|| panic!("veil must not start\n{log}"));
    assert!(!status.success(), "{status}\n{log}");
    assert!(log.contains("proxy_on_configure returned false"), "{log}");
}

/// リロードで断られた設定は当たらず、前の設定のまま動く。受け入れられた設定は当たる。どの検査からも、上流へ呼び出しは出ない
#[test]
fn b974_a_rejected_configuration_keeps_the_previous_one_on_reload() {
    let s = start("calls=2 cont=1 mark=first", true);
    let write = |conf: &str| {
        let config = module_toml(s.dir.path(), s.ports, filter(), conf, true, s.up);
        std::fs::write(s.dir.path().join("config.toml"), config).unwrap();
        s.veil.sighup();
    };
    let rejected = || {
        s.veil
            .log()
            .matches("Keeping previous configuration")
            .count()
    };
    write("up=u calls=2 cont=1 mark=second reject=1");
    assert!(
        wait_until(WASM_STARTUP, || rejected() == 1),
        "{}",
        s.veil.log()
    );
    assert!(
        s.veil.log().contains("proxy_on_configure returned false"),
        "{}",
        s.veil.log()
    );
    // 起動とリロードの検査は呼び出しを出さない（tick のスレッドが回る時間を待つ）
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(count(&s.calls, "/cfg"), 0, "{}", s.veil.log());
    let r = s.get();
    assert_eq!((r.status, h(&r, "x-mark")), (200, "first"));
    // 検査も要求の段も、設定の中身を読めた
    assert_eq!(h(&r, "x-shared-noconf"), "0");
    write("up=u cont=1 mark=third");
    assert!(
        wait_until(WASM_STARTUP, || h(&s.get(), "x-mark") == "third"),
        "{}",
        s.veil.log()
    );
    assert_eq!(rejected(), 1, "{}", s.veil.log());
}
