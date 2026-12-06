//! ライブラリの起動の結果（`App::run`・`veil::serve`・`veil::serve_blocking`）を呼び出し元へ返す試験。
//!
//! 起動はプロセスで共有する状態（ログ・ハンドラの登録表・停止の印）を使い、同じプロセスで 2 回は起動できないので、
//! 場面ごとにこの試験の実行ファイルを子プロセスとして起動し、子の中で `run` を呼ぶ（`child_entry`。環境変数で場面を
//! 受け取ったときだけ動く）。
//!
//! `cargo test --test library_startup --features full,handler`（reactor は `full,epoll,handler`）。`handler` の無い
//! ビルドでは空になる。
// B-517: 起動に失敗しても `Ok(())` が返っていた（ポートが使用中・証明書が読めない等）
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![cfg(feature = "handler")]
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use veil::api::{App, Config, Request};

/// 子プロセスに場面を渡す環境変数
const SCENARIO: &str = "VEIL_LIBRARY_STARTUP_SCENARIO";
/// 子プロセスが使うポート
const PORT: &str = "VEIL_LIBRARY_STARTUP_PORT";
/// 2 つ目のポート（TLS の場面の平文の待ち受け。既定の 127.0.0.1:8080 を開かないため）
const PORT2: &str = "VEIL_LIBRARY_STARTUP_PORT2";
/// 子プロセスが結果を書く行の印
const RESULT: &str = "library-startup-result: ";
/// 成功の場面で子プロセスが受けた応答の行の印
const RESPONSE: &str = "library-startup-response: ";
/// 子プロセスが終わるまでの上限（起動の失敗はすぐ返る。超えたら戻らなかったものとして落とす）
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);
/// 起動の失敗が「すぐ」返ったとみなす上限（子プロセスの起動・乱数の初期化・ログの初期化を含む）
const PROMPT: Duration = Duration::from_secs(20);

fn config(port: u16) -> Config {
    Config::new()
        .builder()
        .listen_cleartext(&format!("127.0.0.1:{port}"))
        .threads(1)
        .set("access_log.enabled = false")
        .expect("override")
        .build()
}

fn app(port: u16) -> App {
    App::new()
        .config(config(port))
        .without_macro_routes()
        .get("/ping", |_req: Request| async { "pong" })
}

fn env_port(name: &str) -> u16 {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set"))
        .parse()
        .expect("port number")
}

/// 子プロセスの入口。親が `SCENARIO` を渡したときだけ動く（普段の `cargo test` では何もしない）。
#[test]
fn child_entry() {
    let Ok(scenario) = std::env::var(SCENARIO) else {
        return;
    };
    let port = env_port(PORT);
    let result = match scenario.as_str() {
        "app_run" => app(port).run(),
        "serve" => veil::api::block_on(veil::serve(config(port))),
        "broken_tls" => {
            // 中身の壊れた PEM。ライブラリが起動の前に行う設定の検査（ファイルの有無まで）は通り、起動の途中の設定の
            // 読み込み（TLS の設定の組み立て）で失敗する
            std::fs::write(
                "cert.pem",
                "-----BEGIN CERTIFICATE-----\nnot base64 !!\n-----END CERTIFICATE-----\n",
            )
            .expect("write cert.pem");
            std::fs::write(
                "key.pem",
                "-----BEGIN PRIVATE KEY-----\nnot base64 !!\n-----END PRIVATE KEY-----\n",
            )
            .expect("write key.pem");
            let config = config(env_port(PORT2))
                .builder()
                .listen(&format!("127.0.0.1:{port}"))
                .tls("cert.pem", "key.pem")
                .build();
            veil::serve_blocking(config)
        }
        "start_stop" => {
            std::thread::spawn(move || {
                let line = request_ping(port);
                println!("{RESPONSE}{line}");
                veil::shutdown();
            });
            app(port).run()
        }
        other => panic!("unknown scenario {other}"),
    };
    let line = match &result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("err: {e}"),
    };
    println!("{RESULT}{line}");
    let _ = std::io::stdout().flush();
    // サーバが作ったスレッド（ログ・ハンドラのプール・設定の監視）を待たずに終わる
    std::process::exit(0);
}

/// 待ち受けが開くまで待ってから `GET /ping` を送り、応答の状態行と本文を 1 行にして返す。
fn request_ping(port: u16) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return format!("connect failed: {e}"),
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    if let Err(e) =
        stream.write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    {
        return format!("write failed: {e}");
    }
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response);
    let status = text.lines().next().unwrap_or("").to_string();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    format!("{status} | {body}")
}

/// 子プロセスの結果
struct ChildRun {
    /// `RESULT` の行（`ok` か `err: <文>`）
    result: String,
    /// 子プロセスの標準出力と標準エラー
    output: String,
    /// 起動から終了までの時間
    elapsed: Duration,
}

/// この実行ファイルを `child_entry` だけ走らせる子プロセスとして起動し、終わるまで待つ。
fn run_child(scenario: &str, port: u16, port2: u16, dir: &Path) -> ChildRun {
    let out_path = dir.join(format!("{scenario}-{port}.out"));
    let out = std::fs::File::create(&out_path).expect("create output file");
    let err = out.try_clone().expect("clone output file");
    let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
    cmd.args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
        .env(SCENARIO, scenario)
        .env(PORT, port.to_string())
        .env(PORT2, port2.to_string())
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // 試験を回す環境の上書きを子プロセスへ持ち込まない
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("VEIL_OVERRIDE_") {
            cmd.env_remove(key);
        }
    }
    let started = Instant::now();
    let mut child = cmd.spawn().expect("spawn the test executable");
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for the child") {
            break status;
        }
        if started.elapsed() > CHILD_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "scenario {scenario}: run did not return within {CHILD_TIMEOUT:?}; output:\n{}",
                std::fs::read_to_string(&out_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let elapsed = started.elapsed();
    let output = std::fs::read_to_string(&out_path).unwrap_or_default();
    assert!(
        status.success(),
        "scenario {scenario}: the child exited with {status}; output:\n{output}"
    );
    let result = output
        .lines()
        .find_map(|l| l.strip_prefix(RESULT))
        .unwrap_or_else(|| panic!("scenario {scenario}: no result line; output:\n{output}"))
        .to_string();
    ChildRun {
        result,
        output,
        elapsed,
    }
}

/// 空いているポート。カーネルが外向きの接続・`bind(0)` に配る一時ポートの範囲（Linux の既定は 32768 から）より下の
/// 20000〜31999 から、プロセス番号で決めた起点で探す（閉じてから子プロセスが bind するまでの間に、並列の試験の接続に
/// 取られないように。同じ考えは tests/standalone/mod.rs の `free_port`）。
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const LO: u32 = 20000;
    const SIZE: u32 = 12000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = std::process::id().wrapping_mul(2_654_435_761) % SIZE;
    for _ in 0..SIZE {
        let port = (LO + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % SIZE) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in {LO}..{}", LO + SIZE);
}

/// 起動の途中で止まったことを示す `Err` が、すぐに返ったこと
fn assert_startup_failed(run: &ChildRun, scenario: &str, reason_in_output: &str) {
    assert!(
        run.result.starts_with("err: ") && run.result.contains("failed to start"),
        "scenario {scenario}: want a startup error, got {:?}; output:\n{}",
        run.result,
        run.output
    );
    assert!(
        run.output.contains(reason_in_output),
        "scenario {scenario}: the reason {reason_in_output:?} is not in the output:\n{}",
        run.output
    );
    assert!(
        run.elapsed < PROMPT,
        "scenario {scenario}: the error came after {:?}",
        run.elapsed
    );
    println!(
        "scenario {scenario}: {} after {:?}",
        run.result, run.elapsed
    );
}

/// ポートが使用中（SO_REUSEPORT の無い別のソケットが持っている）なら、`App::run` は `Err` を返す
#[test]
fn app_run_returns_err_when_port_is_in_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let holder = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = holder.local_addr().expect("local_addr").port();
    let run = run_child("app_run", port, free_port(), dir.path());
    drop(holder);
    assert_startup_failed(&run, "app_run", "Bind error");
}

/// `veil::serve` も同じ
#[test]
fn serve_returns_err_when_port_is_in_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let holder = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = holder.local_addr().expect("local_addr").port();
    let run = run_child("serve", port, free_port(), dir.path());
    drop(holder);
    assert_startup_failed(&run, "serve", "Bind error");
}

/// 起動前の検査を通り、起動の途中の読み込みで失敗する設定（壊れた証明書）でも `veil::serve_blocking` は `Err` を返す
#[test]
fn serve_blocking_returns_err_when_config_fails_to_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("broken_tls", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "broken_tls", "Config load error");
}

/// 起動して止めたサーバは今までどおり `Ok(())` を返す
#[test]
fn app_run_returns_ok_after_start_and_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("start_stop", free_port(), free_port(), dir.path());
    assert_eq!(
        run.result, "ok",
        "a server that started and stopped must return Ok; output:\n{}",
        run.output
    );
    let response = run
        .output
        .lines()
        .find_map(|l| l.strip_prefix(RESPONSE))
        .unwrap_or_else(|| panic!("no response line; output:\n{}", run.output));
    assert!(
        response.starts_with("HTTP/1.1 200") && response.ends_with("pong"),
        "unexpected response {response:?}; output:\n{}",
        run.output
    );
    println!(
        "start_stop: {response} -> {} after {:?}",
        run.result, run.elapsed
    );
}
