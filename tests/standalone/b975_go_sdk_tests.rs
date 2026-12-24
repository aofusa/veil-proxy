//! B-975: 公式の Go（`GOOS=wasip1`）で組んだ、Go の SDK のフィルタ（`tests/fixtures/b975-go-sdk-filter`）を試験の中で組み立てて
//! 動かす。以前は、Go のランタイムが使う WASI の関数が veil に無く、読み込めなかった（veil が起動しない）。
//!
//! - 読み込めて、要求の段・応答の段が動き、プラグインの設定を読める
//! - `http_call` の応答のコールバックが届く（B-973。Go の SDK は、1 つ目の引数が root の ID でないと panic する）
//! - 待つ関数（`time.Sleep` → `poll_oneoff`・`sched_yield`）はワーカーを止めず、CPU の上限で打ち切られる

use super::b966_root_callbacks_tests::{module_toml, upstream};
use super::standalone::parity::*;
use super::standalone::*;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 組み立てに使う Go の版（SDK は 1.24 以降が要る）
const GO: &str = "go1.26.12";

/// フィルタを 1 回だけ組み立てる。環境変数 `CI` が在るときは Go の版を [`GO`] に固定し（無ければ `go` が取って来る）、
/// 組めなければ試験を落とす。無いときは手元の `go` だけを使い、組めなければ理由を標準エラーへ 1 行出して `None`
/// （呼んだ試験は飛ばす）
fn filter() -> Option<&'static Path> {
    static WASM: OnceLock<Result<(tempfile::TempDir, PathBuf), String>> = OnceLock::new();
    let built = WASM.get_or_init(|| {
        let ci = std::env::var_os("CI").is_some();
        let dir = tempfile::tempdir().unwrap();
        let wasm = dir.path().join("filter.wasm");
        let mut cmd = Command::new("go");
        cmd.args(["build", "-buildmode=c-shared", "-o"])
            .arg(&wasm)
            .arg(".")
            .current_dir(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/b975-go-sdk-filter"),
            )
            .env("GOOS", "wasip1")
            .env("GOARCH", "wasm")
            .env("GOWORK", "off")
            .env("GOFLAGS", "-mod=readonly")
            .env("GOTOOLCHAIN", if ci { GO } else { "local" });
        let failure = match cmd.output() {
            Ok(out) if out.status.success() => return Ok((dir, wasm)),
            Ok(out) => format!("{}: {}", out.status, String::from_utf8_lossy(&out.stderr)),
            Err(e) => e.to_string(),
        };
        assert!(!ci, "{cmd:?}: {failure}");
        Err(failure.lines().next().unwrap_or_default().to_string())
    });
    match built {
        Ok((_, wasm)) => Some(wasm),
        Err(why) => {
            // `eprintln!` は libtest が取り込むので、標準エラーへ直接書く
            let _ = writeln!(
                std::io::stderr(),
                "skipped: cannot build tests/fixtures/b975-go-sdk-filter with go ({why})"
            );
            None
        }
    }
}

struct Server {
    veil: VeilProcess,
    ports: Ports,
    _dir: tempfile::TempDir,
}

impl Server {
    /// Go のフィルタ 1 つの veil を起こす。`up` は上流 `u` のポート
    fn start(wasm: &Path, conf: &str, reuse: bool, up: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let config = module_toml(dir.path(), ports, wasm, conf, reuse, up).replace(
            "allow_logging = true",
            "allow_logging = true\nallow_response_headers_read = true\nallow_response_headers_write = true",
        );
        let veil = spawn_config(dir.path(), ports, &config);
        Self {
            veil,
            ports,
            _dir: dir,
        }
    }

    fn get(&self, proto: Proto, mode: &str) -> HttpResponse {
        fetch(proto, self.ports, "GET", "/p", &[("x-mode", mode)], b"")
    }

    /// 応答のステータス・本文と、フィルタが付けたプラグインの設定
    #[track_caller]
    fn check(&self, proto: Proto, mode: &str, status: u16, body: &str) {
        let r = self.get(proto, mode);
        assert_eq!(
            (r.status, r.text().as_str(), r.header("x-go-config")),
            (status, body, Some("the config")),
            "{proto:?} {mode}\n{}",
            self.veil.log()
        );
    }
}

/// 読み込めて、要求の段・応答の段が動き、設定を読める。ゴルーチンとごみ集めが動き、標準出力はログへ出て、ホストの引数・
/// 環境変数・ファイルは見えない
#[test]
fn b975_a_go_sdk_filter_runs() {
    let Some(wasm) = filter() else { return };
    let (up, _calls) = upstream(None);
    for reuse in [false, true] {
        let s = Server::start(wasm, "the config", reuse, up);
        // 2 巡目は、使い回すモジュールでは同じインスタンスの 2 つ目からの要求
        for proto in all_protos().into_iter().chain(all_protos()) {
            s.check(proto, "pass", 200, "the module did not answer");
            s.check(proto, "gc", 201, "goroutine 42");
            s.check(proto, "stdio", 201, "args=0 env=0 file=true");
            s.check(proto, "sleep-short", 201, "slept true");
        }
        let log = s.veil.log();
        assert!(!log.contains("panic"), "{log}");
    }
}

/// 要求の段の `DispatchHttpCall` の応答がコールバックへ届き、要求に答える・要求を再開する
#[test]
fn b975_a_go_sdk_filter_receives_http_call_responses() {
    let Some(wasm) = filter() else { return };
    let (up, _calls) = upstream(None);
    for reuse in [false, true] {
        let s = Server::start(wasm, "the config", reuse, up);
        for proto in all_protos().into_iter().chain(all_protos()) {
            let r = s.get(proto, "call-reply");
            assert_eq!(r.status, 201, "{proto:?} {reuse}\n{}", s.veil.log());
            assert!(
                r.text().starts_with("answered by the callback: v"),
                "{proto:?} {reuse}: {}",
                r.text()
            );
            assert_eq!(r.header("x-go-config"), Some("the config"));
            s.check(proto, "call-resume", 200, "the module did not answer");
        }
        let log = s.veil.log();
        assert!(!log.contains("panic"), "{log}");
    }
}

/// `http_call` の応答を、CPU の上限（100 ms）より長く待っても、フィルタは打ち切られない（待つ間ゲストは走っていない）
#[test]
fn b975_waiting_for_an_http_call_does_not_use_the_cpu_budget() {
    let Some(wasm) = filter() else { return };
    let gate = Arc::new(Mutex::new(()));
    let (up, calls) = upstream(Some(("/own", gate.clone())));
    let s = Server::start(wasm, "the config", true, up);
    let held = gate.lock().unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| s.get(Proto::H1, "call-reply"));
        assert!(
            wait_until(Duration::from_secs(30), || !calls
                .lock()
                .unwrap()
                .is_empty()),
            "{}",
            s.veil.log()
        );
        std::thread::sleep(Duration::from_secs(2));
        drop(held);
        let r = waiting.join().unwrap();
        assert_eq!(
            (r.status, r.text().as_str()),
            (201, "answered by the callback: v1"),
            "{}",
            s.veil.log()
        );
    });
}

/// 1 時間の `time.Sleep` は、ワーカーを止めずに CPU の上限で打ち切られ、次の要求は通る
#[test]
fn b975_a_long_sleep_is_cut_by_the_cpu_budget() {
    let Some(wasm) = filter() else { return };
    let (up, _calls) = upstream(None);
    let s = Server::start(wasm, "the config", true, up);
    let started = Instant::now();
    let r = s.get(Proto::H1, "sleep-long");
    assert_eq!(r.status, 503, "{}\n{}", r.text(), s.veil.log());
    assert!(started.elapsed() < Duration::from_secs(20));
    s.check(Proto::H1, "pass", 200, "the module did not answer");
}

/// 設定を断る Go のフィルタは、起動を拒否する（起動時の検査が、設定の中身を Go の SDK に見せている）
#[test]
fn b975_a_go_sdk_filter_can_reject_its_configuration() {
    let Some(wasm) = filter() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (up, _calls) = upstream(None);
    let config = module_toml(dir.path(), Ports::alloc(), wasm, "reject", true, up);
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let mut veil = VeilProcess::spawn(&path, &[], &[]);
    let status = veil.wait_exit(WASM_STARTUP);
    let log = veil.log();
    let status = status.unwrap_or_else(|| panic!("veil must not start\n{log}"));
    assert!(!status.success(), "{status}\n{log}");
    assert!(log.contains("proxy_on_configure returned false"), "{log}");
}

fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "PROBE {line}");
}

/// import の節を読む（module.name の並び）
fn imports(wasm: &[u8]) -> Vec<String> {
    fn leb(b: &[u8], at: &mut usize) -> usize {
        let (mut v, mut shift) = (0usize, 0);
        loop {
            let x = b[*at];
            *at += 1;
            v |= ((x & 0x7f) as usize) << shift;
            if x & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    let mut at = 8;
    while at < wasm.len() {
        let id = wasm[at];
        at += 1;
        let len = leb(wasm, &mut at);
        if id != 2 {
            at += len;
            continue;
        }
        let mut out = Vec::new();
        for _ in 0..leb(wasm, &mut at) {
            let mut text = || {
                let n = leb(wasm, &mut at);
                at += n;
                String::from_utf8_lossy(&wasm[at - n..at]).into_owned()
            };
            let name = format!("{}.{}", text(), text());
            assert_eq!(wasm[at], 0, "only functions");
            at += 1;
            leb(wasm, &mut at);
            out.push(name);
        }
        return out;
    }
    Vec::new()
}

#[test]
fn b975_probe_imports() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/b975-go-sdk-filter");
    for cmd in [&["go", "version"][..], &["tinygo", "version"]] {
        match Command::new(cmd[0])
            .args(&cmd[1..])
            .env("GOTOOLCHAIN", "local")
            .output()
        {
            Ok(o) => say(&format!(
                "{cmd:?} {}",
                String::from_utf8_lossy(&o.stdout).trim()
            )),
            Err(e) => say(&format!("{cmd:?} {e}")),
        }
    }
    for go in ["go1.24.13", GO, "go1.27.5"] {
        let dir = tempfile::tempdir().unwrap();
        for f in ["go.mod", "go.sum", "main.go"] {
            std::fs::copy(src.join(f), dir.path().join(f)).unwrap();
        }
        let out = Command::new("go")
            .args(["build", "-buildmode=c-shared", "-o", "m.wasm", "."])
            .current_dir(dir.path())
            .env("GOOS", "wasip1")
            .env("GOARCH", "wasm")
            .env("GOTOOLCHAIN", go)
            .output()
            .unwrap();
        if !out.status.success() {
            say(&format!(
                "{go}: {}",
                String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
            ));
            continue;
        }
        let bytes = std::fs::read(dir.path().join("m.wasm")).unwrap();
        let mut names = imports(&bytes);
        names.sort();
        say(&format!(
            "{go}: {} bytes, imports: {}",
            bytes.len(),
            names.join(" ")
        ));
        let (up, _calls) = upstream(None);
        for reuse in [false, true] {
            let started = Instant::now();
            let run = std::panic::catch_unwind(|| {
                let s = Server::start(&dir.path().join("m.wasm"), "the config", reuse, up);
                say(&format!(
                    "{go} reuse={reuse}: started in {:?}",
                    started.elapsed()
                ));
                for mode in [
                    "pass",
                    "gc",
                    "stdio",
                    "sleep-short",
                    "call-reply",
                    "call-resume",
                    "sleep-long",
                    "pass",
                ] {
                    let t = Instant::now();
                    let r = s.get(Proto::H1, mode);
                    say(&format!(
                        "{go} reuse={reuse} {mode}: {} {:?} {:?} {:?}",
                        r.status,
                        r.text(),
                        r.header("x-go-config"),
                        t.elapsed()
                    ));
                }
                for line in s
                    .veil
                    .log()
                    .lines()
                    .filter(|l| {
                        l.contains("[wasm:")
                            || l.contains("wasm")
                            || l.contains("panic")
                            || l.contains("goroutine")
                    })
                    .take(60)
                {
                    say(&format!("log {line}"));
                }
            });
            if let Err(e) = run {
                let text = e.downcast_ref::<String>().cloned().unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(25)..] {
                    say(&format!("{go} failed: {line}"));
                }
            }
        }
        if go == GO {
            let out = Command::new("go")
                .args(["mod", "tidy"])
                .current_dir(dir.path())
                .env("GOTOOLCHAIN", go)
                .output()
                .unwrap();
            say(&format!("tidy {}", out.status));
            for f in ["go.mod", "go.sum"] {
                for line in std::fs::read_to_string(dir.path().join(f)).unwrap().lines() {
                    say(&format!("{f}: {line}"));
                }
            }
        }
    }
}
