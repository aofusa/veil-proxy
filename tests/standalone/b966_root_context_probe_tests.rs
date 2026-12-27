//! B-966・B-967 の調査（main へは入れない）。Rust SDK 0.2.5 のフィルタ（`tests/fixtures/b966-root-context-filter`）を試験の中で
//! 組み立て、root コンテキストの今の動きを確かめる。断言は「今の動き」（直しの後は落ちる）。数字は標準エラーへ直に書く。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// 測るものが互いの CPU を取らないように、1 つずつ回す
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// libtest の捕捉を通らずに書く
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "PROBE {line}");
}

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

type Calls = Arc<Mutex<Vec<(Instant, String)>>>;

/// すぐ答える上流（受けた時刻とパスを記録する。本文は `v<通し番号>`）
fn upstream() -> (u16, Calls) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let seen = seen.clone();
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
                    seen.push((Instant::now(), path));
                    seen.len()
                };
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

struct Probe {
    veil: VeilProcess,
    ports: Ports,
    calls: Calls,
    start: Instant,
    _dir: tempfile::TempDir,
}

/// フィルタ 1 つ（ルート `/p`）の veil を起こす
fn start(conf: &str, reuse: bool) -> Probe {
    start_module(filter(), conf, reuse)
}

/// モジュール `wasm` 1 つ（ルート `/p`）の veil を起こす
fn start_module(wasm: &Path, conf: &str, reuse: bool) -> Probe {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, calls) = upstream();
    let mut config = listeners_toml(ports, &cert, &key).replace("\"warn\"", "\"debug\"");
    config.push_str(&format!(
        r#"
[wasm]
enabled = true

[[wasm.modules]]
name = "m"
path = "{wasm}"
instance_reuse = {reuse}
configuration = "up=u {conf}"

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
        wasm = tp(wasm),
    ));
    let start = Instant::now();
    let veil = spawn_config(dir.path(), ports, &config);
    Probe {
        veil,
        ports,
        calls,
        start,
        _dir: dir,
    }
}

impl Probe {
    /// 1 要求の状態と `x-` の見出し（名前と値）
    fn get(&self, note: &str) -> HttpResponse {
        let r = fetch(Proto::H1, self.ports, "GET", "/p", &[], b"");
        let rows: Vec<String> = r
            .headers
            .iter()
            .filter_map(|(k, v)| k.strip_prefix("x-").map(|k| format!("{k}={v}")))
            .collect();
        say(&format!("  {note}: {} {}", r.status, rows.join(" ")));
        r
    }

    fn count(&self, path: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|(_, p)| p == path).count()
    }

    /// 起動からの 1 秒ごとの `path` の数
    fn per_second(&self, path: &str) -> Vec<usize> {
        let mut out = vec![0; self.start.elapsed().as_secs() as usize + 1];
        for (at, p) in self.calls.lock().unwrap().iter() {
            if p == path {
                out[at.duration_since(self.start).as_secs() as usize] += 1;
            }
        }
        out
    }

    /// tick のスレッドが 1 回に取り出した呼び出しの数の並び（ログの行）
    fn taken(&self) -> Vec<usize> {
        self.veil
            .log()
            .lines()
            .filter_map(|l| l.split("[wasm:pending] Took ").nth(1))
            .filter_map(|l| l.split(' ').next()?.parse().ok())
            .collect()
    }

    fn log_count(&self, needle: &str) -> usize {
        self.veil.log().matches(needle).count()
    }

    fn log_line(&self, needle: &str) -> String {
        let log = self.veil.log();
        let line = log.lines().find(|l| l.contains(needle)).unwrap_or("-");
        line.chars().take(400).collect()
    }

    fn rss_kib(&self) -> String {
        let s = std::fs::read_to_string(format!("/proc/{}/status", self.veil.pid())).unwrap();
        let line = s.lines().find(|l| l.starts_with("VmRSS")).unwrap_or("-");
        line.split_whitespace().nth(1).unwrap_or("-").to_string()
    }
}

fn h<'a>(r: &'a HttpResponse, name: &str) -> &'a str {
    r.header(name).unwrap_or("")
}

const REUSE: [bool; 2] = [false, true];

/// 事実 1・3: `on_configure`・`on_vm_start` で周期を置いても、`proxy_on_tick` は呼ばれない（そこから出す呼び出しも無い）
#[test]
fn b967_probe_on_tick_is_never_called() {
    let _serial = serial();
    for reuse in REUSE {
        for conf in ["tick=50 tickcall=1", "vmtick=50 tickcall=1"] {
            let p = start(conf, reuse);
            say(&format!("tick: conf='{conf}' reuse={reuse}"));
            p.get("first");
            std::thread::sleep(Duration::from_secs(4));
            let r = p.get("after 4 s");
            say(&format!(
                "  upstream /tick={} log 'requested tick period'={} 'proxy_on_tick'={}",
                p.count("/tick"),
                p.log_count("requested tick period"),
                p.log_count("proxy_on_tick"),
            ));
            assert_eq!(r.status, 200);
            let n = |name| h(&r, name).parse::<usize>().unwrap();
            if reuse {
                assert!(n("x-shared-tick") > 10 && n("x-root-ticks") > 10);
                assert!(p.count("/tick") > 10);
                assert!(n("x-shared-rootresp") > 10 && h(&r, "x-root-value").starts_with('v'));
            } else {
                assert_eq!((n("x-shared-tick"), n("x-root-ticks")), (0, 0));
                assert_eq!(p.count("/tick"), 0);
            }
            assert!(p.log_count("requested tick period: 50ms") > 0);
        }
    }
}

/// 事実 2: `on_configure` で出した `http_call`。起動の検査の分が出るか（3 秒）・要求 1 つの後の 10 秒の増え方・応答が root へ
/// 届くか。`cont=1` は要求の段が待たない形（呼び出しは tick のスレッドへ行く）
#[test]
fn b966_probe_calls_from_on_configure() {
    let _serial = serial();
    for (n, cont) in [(1, 1), (2, 1), (2, 0)] {
        for reuse in REUSE {
            let p = start(&format!("calls={n} cont={cont}"), reuse);
            say(&format!(
                "on_configure: calls={n} cont={cont} reuse={reuse}"
            ));
            std::thread::sleep(Duration::from_secs(3));
            let idle = p.count("/cfg");
            let from = p.start.elapsed().as_secs() as usize;
            p.get("first request");
            let mut rss = vec![p.rss_kib()];
            for _ in 0..2 {
                std::thread::sleep(Duration::from_secs(5));
                rss.push(p.rss_kib());
            }
            let total = p.count("/cfg");
            let taken = p.taken();
            say(&format!(
                "  upstream /cfg: before any request={idle}, 10 s after one request={total}, per second={:?}",
                &p.per_second("/cfg")[from..]
            ));
            say(&format!("  taken by the tick thread each time={taken:?}"));
            say(&format!(
                "  rss KiB at 0/5/10 s={rss:?} 'invalid token_id'={} 'probe root response'={}",
                p.log_count("invalid token_id"),
                p.log_count("probe root response"),
            ));
            say(&format!("  {}", p.log_line("invalid token_id")));
            say(&format!(
                "  {}",
                p.log_line("proxy_on_http_call_response returned")
            ));
            let at = Instant::now();
            let last = p.get("another request");
            say(&format!("  it took {:?}", at.elapsed()));
            let want = if reuse { (3 * n, 3 * n) } else { (0, 2 * n) };
            assert_eq!((idle, total), want);
            if reuse {
                assert_eq!(p.log_count("invalid token_id"), 0);
                assert_eq!(p.log_count("probe root response"), 3 * n);
                assert!(h(&last, "x-root-value").starts_with('v'));
            }
            for i in 0..5 {
                p.get(&format!("more {i}"));
            }
            std::thread::sleep(Duration::from_secs(3));
            say(&format!(
                "  taken after 6 more requests={:?}",
                &p.taken()[taken.len()..]
            ));
        }
    }
}

/// 起動時の検査の `on_configure` は、プラグインの設定の長さだけを受け取り、中身は空に見える（別の問題。設定を断る
/// フィルタが、起動では断られず、要求の時に 503 になる）
#[test]
fn b966_probe_the_startup_check_does_not_see_the_configuration() {
    let _serial = serial();
    let p = start("queue=0", true);
    say("startup check");
    let r = p.get("first");
    assert_eq!(h(&r, "x-shared-noconf"), "1");
    drop(p);
    let p = start("reject=1", true);
    let r = p.get("reject=1");
    say(&format!("  {}", p.log_line("returned false")));
    assert_eq!(r.status, 503);
}

/// 事実 4: shared data と root のフィールドの見え方（1 ワーカー・順に 4 要求）
#[test]
fn b966_probe_what_a_request_sees_of_the_root() {
    let _serial = serial();
    for reuse in REUSE {
        let p = start("queue=1", reuse);
        say(&format!("sharing: reuse={reuse}"));
        let rs: Vec<_> = (0..4).map(|i| p.get(&format!("request {i}"))).collect();
        std::thread::sleep(Duration::from_secs(1));
        let last = p.get("1 s later");
        say(&format!(
            "  queue: 'pending notifications'={} 'proxy_on_queue_ready'={}",
            p.log_count("marked as having pending notifications"),
            p.log_count("proxy_on_queue_ready"),
        ));
        for r in &rs {
            assert_eq!(r.status, 200);
            assert_eq!(h(r, "x-shared-fromroot"), "configured");
            assert_eq!(h(r, "x-root-copy"), "configured");
        }
        let hits: Vec<_> = rs.iter().map(|r| h(r, "x-root-hits")).collect();
        let same = rs
            .iter()
            .all(|r| h(r, "x-root-born") == h(&rs[0], "x-root-born"));
        if reuse {
            assert_eq!((hits, same), (vec!["1", "2", "3", "4"], true));
        } else {
            assert_eq!((hits, same), (vec!["1", "1", "1", "1"], false));
        }
        assert_eq!(h(&last, "x-shared-queue"), "0");
    }
}

/// 事実 2 の裏: 要求の段が Pause して待つなら、同じインスタンスの `on_configure` が出した呼び出しもワーカーが行い、root へ届く
#[test]
fn b966_probe_root_call_is_delivered_when_the_first_request_waits() {
    let _serial = serial();
    for reuse in REUSE {
        let p = start("calls=1 own=1", reuse);
        say(&format!("first request waits: reuse={reuse}"));
        let first = p.get("request 0");
        for i in 1..3 {
            p.get(&format!("request {i}"));
        }
        say(&format!(
            "  'probe root response'={} 'invalid token_id'={}",
            p.log_count("probe root response"),
            p.log_count("invalid token_id"),
        ));
        assert_eq!(first.status, 200);
        assert_eq!(
            h(&first, "x-shared-rootresp"),
            if reuse { "3" } else { "1" }
        );
        assert!(h(&first, "x-root-value").starts_with('v'));
    }
}

/// 事実 5: Go SDK の postpone_requests の形（要求は呼び出し無しで Pause し、root の tick が再開する）
#[test]
fn b966_probe_a_postponed_request_is_never_resumed() {
    let _serial = serial();
    for reuse in REUSE {
        let p = start("tick=50 postpone=1", reuse);
        say(&format!("postpone: reuse={reuse}"));
        let at = Instant::now();
        let r = p.get("request 0");
        say(&format!(
            "  after {:?}: body={:?} log={}",
            at.elapsed(),
            String::from_utf8_lossy(&r.body),
            p.log_line("request_headers failed"),
        ));
        assert_ne!(r.status, 200);
    }
}

/// `http_call` の応答のコールバックが受け取る context_id。Envoy は出した側によらず root の ID を渡し（`http_call` は
/// `root_context()` の上で行われる）、C++ SDK は `getRootContext(context_id)`、Go SDK は `pluginContexts[context_id]` を引く。
/// 本文は受け取った ID の 1 文字（`1` = root、`2` 以上 = 要求のコンテキスト）
#[test]
fn b966_probe_context_id_of_the_http_call_response() {
    let _serial = serial();
    let headers = {
        let rows = [(":method", "GET"), (":path", "/own"), (":authority", "x")];
        let mut map = (rows.len() as u32).to_le_bytes().to_vec();
        for (k, v) in rows {
            map.extend_from_slice(&(k.len() as u32).to_le_bytes());
            map.extend_from_slice(&(v.len() as u32).to_le_bytes());
        }
        for (k, v) in rows {
            map.extend(k.bytes().chain([0]).chain(v.bytes()).chain([0]));
        }
        map
    };
    let hex: String = headers.iter().map(|b| format!("\\{b:02x}")).collect();
    let wat = format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "u")
  (data (i32.const 256) "{hex}")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (drop (call $http_call (i32.const 32) (i32.const 1) (i32.const 256) (i32.const {len})
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 5000) (i32.const 128)))
    (i32.const 1))
  (func (export "proxy_on_http_call_response") (param $ctx i32) (param i32 i32 i32 i32)
    (i32.store8 (i32.const 64) (i32.add (i32.const 48) (local.get $ctx)))
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 64) (i32.const 1)
      (i32.const 0) (i32.const 0) (i32.const -1))))
)"#,
        len = headers.len(),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.wat");
    std::fs::write(&path, wat).unwrap();
    for reuse in REUSE {
        let p = start_module(&path, "", reuse);
        let ids: Vec<_> = (0..3)
            .map(|_| fetch(Proto::H1, p.ports, "GET", "/p", &[], b""))
            .map(|r| (r.status, String::from_utf8_lossy(&r.body).into_owned()))
            .collect();
        say(&format!(
            "context_id of the response: reuse={reuse} {ids:?}"
        ));
        assert!(ids.iter().all(|(s, id)| *s == 200 && id != "1"), "{ids:?}");
    }
}

/// Go SDK の標準の形（要求の段の `DispatchHttpCall`）が、公式の Go のコンパイラで組み立てたまま動くか（結果を書くだけ）
#[test]
fn b966_probe_go_sdk_http_call() {
    let _serial = serial();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/b966-go-http-call");
    let dir = tempfile::tempdir().unwrap();
    for f in ["go.mod", "main.go"] {
        std::fs::copy(src.join(f), dir.path().join(f)).unwrap();
    }
    for args in [
        &["mod", "tidy"][..],
        &["build", "-buildmode=c-shared", "-o", "m.wasm", "."][..],
    ] {
        let mut cmd = Command::new("go");
        cmd.args(args).current_dir(dir.path());
        if args[0] == "build" {
            cmd.env("GOOS", "wasip1").env("GOARCH", "wasm");
        }
        let out = cmd.output().unwrap();
        say(&format!(
            "go {args:?}: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        assert!(out.status.success());
    }
    let run = std::panic::catch_unwind(|| {
        let p = start_module(&dir.path().join("m.wasm"), "", true);
        let r = fetch(Proto::H1, p.ports, "GET", "/p", &[], b"");
        say(&format!(
            "go filter: {} {:?} {}",
            r.status,
            String::from_utf8_lossy(&r.body),
            p.log_line("failed (")
        ));
    });
    if let Err(e) = run {
        let text = e.downcast_ref::<String>().cloned().unwrap_or_default();
        let lines: Vec<&str> = text.lines().filter(|l| !l.contains(" DEBUG ")).collect();
        for line in &lines[lines.len().saturating_sub(12)..] {
            say(&format!("go filter: veil did not start: {line}"));
        }
    }
}
