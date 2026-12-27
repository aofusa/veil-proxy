//! B-966 の第 1 段: root（プラグイン）のコンテキストが出す呼び出しと、root へ届くコールバック。Rust SDK をそのまま使うフィルタ
//! （`tests/fixtures/b966-root-context-filter`）を試験の中で組み立てる。
//!
//! - B-966: `on_configure` で `http_call` を出すモジュールに要求が来ても、上流への呼び出しは、要求の段のために作ったインスタンスの
//!   数 × 件数で止まる（以前は、応答を届けるためのインスタンスの起動がまた呼び出しを出し、倍々に増え続けた）
//! - B-973: `http_call` の応答のコールバックの context_id は root の ID（Go・C++ の SDK は、その ID で root を引く）
//! - B-974: 起動時（とリロード）の検査は、プラグインの設定の中身を見せる。断られた設定では、起動せず、リロードもしない。検査の
//!   間の呼び出しは上流へ出ない。`fail_open` のモジュールは、断っても起動し（`error!` が 1 回）、要求はそのモジュールを飛ばす。
//!   設定を見る前の失敗（`_start` 等）は `fail_open` でも拒否する。`veil -t` は起動と同じ結果を返し、拒否しなかった失敗を
//!   標準エラーへ出す
//! - `instance_reuse = true`（F-425）: root の `http_call`（起動・tick・待たない要求の段）の応答と `on_tick`（B-967）は、要求と
//!   同じインスタンスの root に届き、root が書いた値を要求が読む。起動の呼び出しは、要求を待たずにワーカーごとに 1 回出る
//! - B-971: tick のスレッドを待つ呼び出しは 4096 件まで。出した時に登録する道では、ゲストに失敗を返す

use super::b950_http_call_tests::get_headers;
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// フィルタを 1 回だけ組み立てる。環境変数 `CI` が在るときは wasm32 のターゲットを足してから組み、組めなければ試験を
/// 落とす。無いときはツールチェーンを書き換えず、組めなければ理由を標準エラーへ 1 行出して `None`（呼んだ試験は飛ばす）
fn filter() -> Option<&'static Path> {
    static WASM: OnceLock<Result<(tempfile::TempDir, PathBuf), String>> = OnceLock::new();
    let built = WASM.get_or_init(|| {
        let ci = std::env::var_os("CI").is_some();
        let src =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/b966-root-context-filter");
        let dir = tempfile::tempdir().unwrap();
        let run = |cmd: &mut Command| match cmd.current_dir(&src).output() {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(format!(
                "{cmd:?}: {}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )),
            Err(e) => Err(format!("{cmd:?}: {e}")),
        };
        if ci {
            run(Command::new("rustup").args(["target", "add", "wasm32-unknown-unknown"]))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let cargo = run(Command::new("cargo")
            .args(["build", "--release", "--locked"])
            .args(["--target", "wasm32-unknown-unknown", "--target-dir"])
            .arg(dir.path())
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS"));
        if let Err(e) = cargo {
            assert!(!ci, "{e}");
            // cargo の出力の最初の error の行（無ければ 1 行目）だけを理由にする
            let why = e
                .lines()
                .find(|l| l.starts_with("error"))
                .or_else(|| e.lines().next());
            return Err(why.unwrap_or_default().to_string());
        }
        let wasm = dir
            .path()
            .join("wasm32-unknown-unknown/release/b966_root_context_filter.wasm");
        assert!(wasm.exists());
        Ok((dir, wasm))
    });
    match built {
        Ok((_, wasm)) => Some(wasm),
        Err(why) => {
            // `eprintln!` は libtest が取り込むので、標準エラーへ直接書く
            let _ = writeln!(
                std::io::stderr(),
                "skipped: cannot build tests/fixtures/b966-root-context-filter for wasm32-unknown-unknown ({why})"
            );
            None
        }
    }
}

/// [`module_toml`] の設定のワーカー（TLS・平文・HTTP/3）
const WORKERS: usize = 3;

/// 上流が受けた要求のパス（受けた順）
pub(super) type Calls = Arc<Mutex<Vec<String>>>;

/// すぐ答える上流（本文は `v<通し番号>`）。`hold` のパスは、`hold` のロックが外れるまで答えない
pub(super) fn upstream(hold: Option<(&'static str, Arc<Mutex<()>>)>) -> (u16, Calls) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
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
pub(super) fn module_toml(
    dir: &Path,
    ports: Ports,
    wasm: &Path,
    conf: &str,
    reuse: bool,
    up: u16,
) -> String {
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
fn start(wasm: &Path, conf: &str, reuse: bool) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (up, calls) = upstream(None);
    let conf = format!("up=u {conf}");
    let config = module_toml(dir.path(), ports, wasm, &conf, reuse, up);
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

/// `on_configure` の `http_call` は、要求の段のために作ったインスタンスの数 × 件数だけ上流へ届き、その後は増えない。使い回す
/// モジュールは、要求が来る前にワーカーごとに 1 つ作り、応答は同じ root へ届く
#[test]
fn b966_calls_from_on_configure_do_not_multiply() {
    let shapes = [(1, 1), (2, 1), (2, 0)];
    let Some(wasm) = filter() else { return };
    std::thread::scope(|scope| {
        for (n, cont) in shapes {
            for reuse in [false, true] {
                scope.spawn(move || {
                    let name = format!("calls={n} cont={cont} reuse={reuse}");
                    let s = start(wasm, &format!("calls={n} cont={cont}"), reuse);
                    // 使い回さないモジュールは、要求が来るまで、起動時の検査を含めて 1 件も出ない
                    std::thread::sleep(Duration::from_secs(1));
                    if !reuse {
                        assert_eq!(count(&s.calls, "/cfg"), 0, "{name}");
                    }
                    assert_eq!(s.get().status, 200, "{name}\n{}", s.veil.log());
                    // 使い回さないモジュールは、要求ヘッダの段と on_log の段に 1 つずつインスタンスを作る
                    let want = n * if reuse { WORKERS } else { 2 };
                    assert!(
                        wait_until(Duration::from_secs(20), || count(&s.calls, "/cfg") >= want),
                        "{name}: {} of {want}\n{}",
                        count(&s.calls, "/cfg"),
                        s.veil.log()
                    );
                    // tick のスレッドは約 100 ms ごとに回る（以前はこの間に、1 件なら約 100 件、2 件なら約 8,000 件）
                    std::thread::sleep(Duration::from_secs(10));
                    assert_eq!(count(&s.calls, "/cfg"), want, "{name}\n{}", s.veil.log());
                    let r = s.get();
                    assert_eq!(r.status, 200, "{name}\n{}", s.veil.log());
                    if reuse {
                        // 数えはログの行で見る（フィルタの shared data の数えは、初めの 1 回を 2 つのワーカーが同時に
                        // 書くと 1 つ失う。値の無いキーには CAS が無い）
                        let log = s.veil.log();
                        assert_eq!(log.matches("probe root response").count(), want, "{log}");
                        assert_eq!(h(&r, "x-shared-configure"), (WORKERS + 1).to_string());
                        assert!(h(&r, "x-root-value").starts_with('v'), "{name}");
                    }
                });
            }
        }
    });
}

/// `on_tick` は、使い回すモジュールでは要求と同じインスタンスの root で周期ごとに呼ばれ、そこから出した呼び出しの応答も同じ
/// root へ届く（どちらの値も、要求が root から読む）。使い回さないモジュールでは呼ばれない
#[test]
fn b967_ticks_and_their_calls_reach_the_root_of_the_requests() {
    let Some(wasm) = filter() else { return };
    for conf in ["tick=50 tickcall=1", "vmtick=50 tickcall=1"] {
        let s = start(wasm, conf, true);
        let first = s.get();
        let seen = |r: &HttpResponse| {
            let ticks: u32 = h(r, "x-root-ticks").parse().unwrap_or(0);
            ticks >= 5 && h(r, "x-root-value").starts_with('v')
        };
        assert!(
            wait_until(Duration::from_secs(60), || seen(&s.get())),
            "{conf}: {:?}\n{}",
            s.get(),
            s.veil.log()
        );
        let last = s.get();
        assert_eq!(h(&last, "x-root-born"), h(&first, "x-root-born"), "{conf}");
        assert!(count(&s.calls, "/tick") >= 3, "{conf}");
        assert!(!s.veil.log().contains("plugin (root) context failed"));
    }
    let s = start(wasm, "tick=50 tickcall=1", false);
    assert_eq!(s.get().status, 200);
    std::thread::sleep(Duration::from_secs(1));
    let r = s.get();
    assert_eq!((h(&r, "x-shared-tick"), count(&s.calls, "/tick")), ("0", 0));
}

/// 要求の段が待つなら、使い回さないモジュールでは、同じインスタンスの `on_configure` が出した呼び出しもワーカーが行い、応答は
/// root へ 1 回届く。使い回すモジュールでは、要求の段によらず root へ届く
#[test]
fn b966_a_root_call_is_delivered_while_the_first_request_waits() {
    let Some(wasm) = filter() else { return };
    for reuse in [false, true] {
        let s = start(wasm, "calls=1 own=1", reuse);
        let r = s.get();
        assert_eq!(r.status, 200, "reuse={reuse}\n{}", s.veil.log());
        if reuse {
            let root = || h(&s.get(), "x-root-value").starts_with('v');
            assert!(
                wait_until(Duration::from_secs(60), root),
                "{}",
                s.veil.log()
            );
            continue;
        }
        assert_eq!(h(&r, "x-shared-rootresp"), "1");
        assert!(h(&r, "x-root-value").starts_with('v'));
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
    let Some(wasm) = filter() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (up, _calls) = upstream(None);
    let config = module_toml(dir.path(), Ports::alloc(), wasm, "up=u reject=1", true, up);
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
    let Some(wasm) = filter() else { return };
    let s = start(wasm, "calls=2 cont=1 mark=first", true);
    // 起動の呼び出しは、ワーカーごとに 1 回出る（検査からは出ない）
    let started = || count(&s.calls, "/cfg") == 2 * WORKERS;
    assert!(wait_until(WASM_STARTUP, started), "{}", s.veil.log());
    let write = |conf: &str| {
        let config = module_toml(s.dir.path(), s.ports, wasm, conf, true, s.up);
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
    // リロードの検査は呼び出しを出さない
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(count(&s.calls, "/cfg"), 2 * WORKERS, "{}", s.veil.log());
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

/// `fail_open` のモジュールは、設定を断っても起動・リロードを拒否しない。`error!` は起動・リロードごとに 1 回で、要求は
/// モジュールを飛ばして通る（フィルタの印が付かない）
#[test]
fn b974_a_rejected_configuration_of_a_fail_open_module_is_used() {
    let Some(wasm) = filter() else { return };
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (up, calls) = upstream(None);
    let config = |conf: &str| {
        module_toml(dir.path(), ports, wasm, conf, true, up).replace(
            "instance_reuse = true",
            "instance_reuse = true\nfailure_policy = \"fail_open\"",
        )
    };
    let veil = spawn_config(
        dir.path(),
        ports,
        &config("up=u calls=2 cont=1 mark=first reject=1"),
    );
    let skipped = || veil.log().matches("startup check failed").count();
    let check = || {
        for _ in 0..2 {
            let r = fetch(Proto::H1, ports, "GET", "/p", &[], b"");
            assert_eq!(
                (r.status, r.text().as_str(), r.header("x-mark")),
                (200, "the module did not answer", None),
                "{}",
                veil.log()
            );
        }
    };
    check();
    assert!(
        wait_until(Duration::from_secs(10), || skipped() == 1),
        "{}",
        veil.log()
    );
    let log = veil.log();
    let line = log
        .lines()
        .find(|l| l.contains("startup check failed"))
        .unwrap();
    assert!(
        line.contains("[wasm:m]") && line.contains("proxy_on_configure returned false"),
        "{line}"
    );
    // リロードでも拒否せず、1 回だけ出す（正しい設定を挟んで、断る設定へ戻す）
    let reload = |conf: &str| {
        std::fs::write(dir.path().join("config.toml"), config(conf)).unwrap();
        veil.sighup();
    };
    reload("up=u cont=1 mark=second");
    assert!(
        wait_until(WASM_STARTUP, || h(
            &fetch(Proto::H1, ports, "GET", "/p", &[], b""),
            "x-mark"
        ) == "second"),
        "{}",
        veil.log()
    );
    assert_eq!(skipped(), 1, "{}", veil.log());
    reload("up=u cont=1 mark=third reject=1");
    assert!(
        wait_until(WASM_STARTUP, || skipped() == 2),
        "{}",
        veil.log()
    );
    assert!(
        wait_until(WASM_STARTUP, || fetch(
            Proto::H1,
            ports,
            "GET",
            "/p",
            &[],
            b""
        )
        .header("x-mark")
        .is_none()),
        "{}",
        veil.log()
    );
    check();
    assert_eq!(skipped(), 2, "{}", veil.log());
    assert!(
        !veil.log().contains("Keeping previous configuration"),
        "{}",
        veil.log()
    );
    // 断られた `on_configure` は呼び出しを出していない
    assert_eq!(count(&calls, "/cfg"), 0, "{}", veil.log());
}

/// `veil -t` は起動と同じ結果を返す。`fail_open` のモジュールが設定を断る場合は成功にして、モジュール名・方針・理由の 1 行を
/// 標準エラーへ出す。`fail_closed` は失敗、`_start` がトラップするモジュールは `fail_open` でも失敗
#[test]
fn b974_veil_test_reports_a_skipped_fail_open_module() {
    let dir = tempfile::tempdir().unwrap();
    let rejecting = dir.path().join("reject.wat");
    let broken = dir.path().join("broken.wat");
    std::fs::write(
        &rejecting,
        r#"(module (memory (export "memory") 1)
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 0)))"#,
    )
    .unwrap();
    std::fs::write(
        &broken,
        r#"(module (memory (export "memory") 1) (func (export "_start") unreachable))"#,
    )
    .unwrap();
    let cfg = dir.path().join("config.toml");
    let check = |wat: &Path, policy: &str| {
        let text = format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n\
             [wasm]\nenabled = true\n\
             [[wasm.modules]]\nname = \"checked\"\npath = \"{}\"\nfailure_policy = \"{policy}\"\n",
            tp(wat)
        );
        std::fs::write(&cfg, text).unwrap();
        let out = Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, stdout, stderr) = check(&rejecting, "fail_open");
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("test is successful"), "{stdout}");
    assert!(
        stderr.lines().any(|l| l.contains("[wasm:checked]")
            && l.contains("failure_policy=fail_open")
            && l.contains("proxy_on_configure returned false")),
        "{stderr}"
    );
    // 拒否する失敗
    for (wat, policy, stage) in [
        (&rejecting, "fail_closed", "proxy_on_configure"),
        (&broken, "fail_open", "_start failed"),
    ] {
        let (code, stdout, stderr) = check(wat, policy);
        assert_eq!(code, Some(1), "{policy}: {stdout}{stderr}");
        assert!(
            stderr.contains("'checked'") && stderr.contains(stage),
            "{policy}: {stderr}"
        );
    }
}

/// 上流 `none`（設定に無い）と `u` へ `/hold` を出せる 2 つのモジュール（`m` = `/p`、`flood` = `/flood`）の設定。
///
/// - `m`: 要求の段で `u` へ 1 件出して待たない。その応答（tick のスレッドの中）で、断られるまで `none` へ出し、
///   4096 件の後に INTERNAL_FAILURE（10）で断られたことをログに書く
/// - `flood`: 要求の段で `none` へ 5000 件出して待たない（1 件でも断られたらトラップ）
fn limit_toml(dir: &Path, ports: Ports, up: u16) -> String {
    let (hex, len) = get_headers("/hold");
    let module = |headers: &str, response: &str| {
        format!(
            r#"(module
  (import "env" "proxy_log" (func $log (param i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "u")
  (data (i32.const 40) "none")
  (data (i32.const 64) "b971 refused after 4096 calls")
  (data (i32.const 96) "b971 not refused as expected ")
  (data (i32.const 256) "{hex}")
  (func $send (param $name i32) (param $name_len i32) (result i32)
    (call $http_call (local.get $name) (local.get $name_len) (i32.const 256) (i32.const {len})
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 30000) (i32.const 128)))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $n i32) {headers} (i32.const 0))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32) (param $size i32) (param i32)
    (local $n i32) (local $status i32) {response})
)"#
        )
    };
    let fill = r#"(if (i32.ne (local.get $size) (i32.const 2)) (then (return)))
    (block $refused (loop $next
      (local.set $status (call $send (i32.const 40) (i32.const 4)))
      (br_if $refused (local.get $status))
      (local.set $n (i32.add (local.get $n) (i32.const 1)))
      (br_if $next (i32.lt_u (local.get $n) (i32.const 10000)))))
    (drop (call $log (i32.const 4)
      (select (i32.const 64) (i32.const 96)
        (i32.and (i32.eq (local.get $n) (i32.const 4096)) (i32.eq (local.get $status) (i32.const 10))))
      (i32.const 29)))"#;
    let flood = r#"(loop $next
      (if (call $send (i32.const 40) (i32.const 4)) (then unreachable))
      (local.set $n (i32.add (local.get $n) (i32.const 1)))
      (br_if $next (i32.lt_u (local.get $n) (i32.const 5000))))"#;
    let wasm = dir.join("m.wat");
    let send = "(if (call $send (i32.const 32) (i32.const 1)) (then unreachable))";
    std::fs::write(&wasm, module(send, fill)).unwrap();
    let flood_wasm = dir.join("flood.wat");
    std::fs::write(&flood_wasm, module(flood, "")).unwrap();
    let limits = "allow_logging = true\nmax_http_calls = 100000\nmax_execution_time_ms = 10000";
    let config =
        module_toml(dir, ports, &wasm, "", false, up).replace("allow_logging = true", limits);
    format!(
        r#"{config}
[[wasm.modules]]
name = "flood"
path = "{flood}"
[wasm.modules.capabilities]
allow_http_calls = true
{limits}

[[route]]
modules = ["flood"]
[route.conditions]
path = "/flood"
[route.action]
type = "Respond"
body = "continued"

[prometheus]
enabled = true
"#,
        flood = tp(&flood_wasm),
    )
}

/// 捨てた呼び出しの数（1 件も捨てていなければ系列が無い）
fn dropped(port: u16) -> u64 {
    let metrics = http1_get(port, "/__metrics").unwrap().text();
    metrics
        .lines()
        .find_map(|l| l.strip_prefix("veil_wasm_http_calls_dropped_total "))
        .map_or(0, |v| v.trim().parse().unwrap())
}

/// 出した時に登録する道（ここでは tick のスレッドの応答のコールバック）では、上限を超えた呼び出しは INTERNAL_FAILURE になる
#[test]
fn b971_a_call_over_the_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (up, calls) = upstream(None);
    let config = limit_toml(dir.path(), ports, up);
    let veil = spawn_config(dir.path(), ports, &config);
    assert_eq!(fetch(Proto::H1, ports, "GET", "/p", &[], b"").status, 200);
    let line = || {
        veil.log()
            .lines()
            .find(|l| l.contains("b971 "))
            .map(str::to_string)
    };
    assert!(
        wait_until(Duration::from_secs(30), || line().is_some()),
        "{:?}\n{}",
        calls.lock().unwrap(),
        veil.log()
    );
    let line = line().unwrap();
    assert!(line.contains("b971 refused after 4096 calls"), "{line}");
    assert_eq!(dropped(ports.clear), 1);
}

/// 要求の段の終わりに移す道では、上限を超えた分を捨てて数える（要求は続く）。tick のスレッドが遅い上流を待つ間に溜める
#[test]
fn b971_calls_left_by_a_phase_are_dropped_over_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let gate = Arc::new(Mutex::new(()));
    let held = gate.lock().unwrap();
    let (up, calls) = upstream(Some(("/hold", gate.clone())));
    let config = limit_toml(dir.path(), ports, up);
    let veil = spawn_config(dir.path(), ports, &config);
    assert_eq!(fetch(Proto::H1, ports, "GET", "/p", &[], b"").status, 200);
    // ここから先、tick のスレッドは答えを待っていて、登録を取り出さない
    assert!(
        wait_until(Duration::from_secs(30), || count(&calls, "/hold") == 1),
        "{}",
        veil.log()
    );
    let r = fetch(Proto::H1, ports, "GET", "/flood", &[], b"");
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, "continued"),
        "{}",
        veil.log()
    );
    assert_eq!(dropped(ports.clear), 5000 - 4096, "{}", veil.log());
    // ログの書き出しは非同期で、数より後に見えることがある
    assert!(
        wait_until(Duration::from_secs(10), || veil
            .log()
            .contains("HTTP call dropped: too many calls wait")),
        "{}",
        veil.log()
    );
    drop(held);
}
