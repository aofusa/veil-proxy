//! ライブラリの L4 の TCP のハンドラ（`App::l4_tcp`）の停止（SIGTERM）の試験。
//!
//! `[[l4]]` の中継と同じく、停止では受理を止め、開いている接続を `[server] graceful_shutdown_timeout_secs` まで待つ
//! （tests/standalone/l4_shutdown_tests.rs の中継の試験と対になる）。サーバはプロセスで 1 回しか起動できないので、
//! 場面ごとにこの試験の実行ファイルを子プロセスとして起動し、子の中で `App::run` を呼ぶ（`child_entry`。環境変数で
//! 場面を受け取ったときだけ動く）。
//!
//! `cargo test --test l4_handler_shutdown --features full,l4-handler`（reactor は `full,epoll,l4-handler`）。
//! `l4-handler` の無いビルドでは空になる。
// B-518: 以前は L4 のスレッドを join せず、ハンドラの接続も停止の 1 秒ほど後に切れた
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![cfg(all(feature = "l4-handler", unix))]
#![allow(clippy::disallowed_methods)]

use std::future::Future;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use veil::api::l4::{L4Connection, L4Error};
use veil::api::{App, Config, Request};

/// 子プロセスに場面（`graceful_shutdown_timeout_secs` の秒数）を渡す環境変数
const SCENARIO: &str = "VEIL_L4_HANDLER_SHUTDOWN_TIMEOUT";
/// 子プロセスの HTTP の待ち受け
const HTTP_PORT: &str = "VEIL_L4_HANDLER_SHUTDOWN_HTTP";
/// 子プロセスの L4 の待ち受け
const L4_PORT: &str = "VEIL_L4_HANDLER_SHUTDOWN_L4";
/// 子プロセスが結果を書く行の印
const RESULT: &str = "l4-handler-shutdown-result: ";

fn env_port(name: &str) -> u16 {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set"))
        .parse()
        .expect("port number")
}

/// 相手が閉じるまで、届いたデータをそのまま返すハンドラ
fn echo(conn: &mut L4Connection) -> Pin<Box<dyn Future<Output = Result<(), L4Error>> + '_>> {
    Box::pin(async move {
        let mut buf = [0u8; 1024];
        loop {
            let n = conn.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            conn.write_all(&buf[..n]).await?;
        }
    })
}

/// 子プロセスの入口。親が `SCENARIO` を渡したときだけ動く（普段の `cargo test` では何もしない）。
#[test]
fn child_entry() {
    let Ok(timeout_secs) = std::env::var(SCENARIO) else {
        return;
    };
    let config = Config::new()
        .builder()
        .listen_cleartext(&format!("127.0.0.1:{}", env_port(HTTP_PORT)))
        .threads(2)
        .set("access_log.enabled = false")
        .expect("override")
        .set(&format!(
            "server.graceful_shutdown_timeout_secs = {timeout_secs}"
        ))
        .expect("override")
        .build();
    let result = App::new()
        .config(config)
        .without_macro_routes()
        .get("/ping", |_req: Request| async { "pong" })
        .l4_tcp("echo", &format!("127.0.0.1:{}", env_port(L4_PORT)), echo)
        .run();
    let line = match &result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("err: {e}"),
    };
    println!("{RESULT}{line}");
    let _ = std::io::stdout().flush();
    // サーバが作ったスレッド（ログ・ハンドラのプール・設定の監視）を待たずに終わる
    std::process::exit(0);
}

/// 空いているポート（tests/library_startup.rs と同じ考え: 一時ポートの範囲より下から、プロセス番号で決めた起点で探す）
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const LO: u32 = 20000;
    const SIZE: u32 = 12000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = std::process::id()
        .wrapping_mul(2_654_435_761)
        .wrapping_add(7919)
        % SIZE;
    for _ in 0..SIZE {
        let port = (LO + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % SIZE) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in {LO}..{}", LO + SIZE);
}

/// 起動した子プロセス（Drop で残っていれば殺す）
struct ChildServer {
    child: Option<Child>,
    out_path: std::path::PathBuf,
}

impl ChildServer {
    fn spawn(timeout_secs: u64, http: u16, l4: u16, dir: &std::path::Path) -> Self {
        let out_path = dir.join(format!("child-{l4}.out"));
        let out = std::fs::File::create(&out_path).expect("create output file");
        let err = out.try_clone().expect("clone output file");
        let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
        cmd.args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
            .env(SCENARIO, timeout_secs.to_string())
            .env(HTTP_PORT, http.to_string())
            .env(L4_PORT, l4.to_string())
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
        ChildServer {
            child: Some(cmd.spawn().expect("spawn the test executable")),
            out_path,
        }
    }

    fn output(&self) -> String {
        std::fs::read_to_string(&self.out_path).unwrap_or_default()
    }

    fn sigterm(&self) {
        let pid = self.child.as_ref().expect("running").id() as libc::pid_t;
        // SAFETY: 試験が起動した子プロセスへシグナルを送るだけ
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }

    fn running(&mut self) -> bool {
        matches!(self.child.as_mut().map(|c| c.try_wait()), Some(Ok(None)))
    }

    /// 終わるまで待ち（最大 `wait`）、`RESULT` の行を返す
    fn wait_result(&mut self, wait: Duration) -> String {
        let mut child = self.child.take().expect("running");
        let deadline = Instant::now() + wait;
        let status = loop {
            if let Some(st) = child.try_wait().expect("wait for the child") {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the server did not stop within {wait:?}\n{}", self.output());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let output = self.output();
        assert!(status.success(), "the child exited with {status}\n{output}");
        output
            .lines()
            .find_map(|l| l.strip_prefix(RESULT))
            .unwrap_or_else(|| panic!("no result line\n{output}"))
            .to_string()
    }
}

impl Drop for ChildServer {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// `port` へ接続できるまで待ち、1 回往復できる接続を返す
fn open_echo(port: u16, server: &ChildServer) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut c = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("connect: {e}\n{}", server.output()),
        }
    };
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    echo_round(&mut c, "hello").unwrap_or_else(|e| panic!("{e}\n{}", server.output()));
    c
}

fn echo_round(c: &mut TcpStream, msg: &str) -> std::io::Result<()> {
    c.write_all(msg.as_bytes())?;
    let mut got = vec![0u8; msg.len()];
    c.read_exact(&mut got)?;
    if got != msg.as_bytes() {
        return Err(std::io::Error::other("echo mismatch"));
    }
    Ok(())
}

/// SIGTERM の後もハンドラの接続は往復し続け、サーバは止まらない。接続を閉じるとすぐ `App::run` が `Ok` で戻る
#[test]
fn l4_handler_connections_are_drained_on_sigterm() {
    let dir = tempfile::tempdir().expect("tempdir");
    let l4 = free_port();
    let mut server = ChildServer::spawn(30, free_port(), l4, dir.path());
    let mut conns: Vec<TcpStream> = (0..3).map(|_| open_echo(l4, &server)).collect();

    server.sigterm();
    let signalled = Instant::now();
    let mut round = 0;
    while signalled.elapsed() < Duration::from_secs(3) {
        for (i, c) in conns.iter_mut().enumerate() {
            echo_round(c, &format!("ping-{i}-{round}")).unwrap_or_else(|e| {
                panic!(
                    "connection {i} stopped {:?} after SIGTERM: {e}\n{}",
                    signalled.elapsed(),
                    server.output()
                )
            });
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        server.running(),
        "the server stopped while L4 handler connections were open\n{}",
        server.output()
    );

    drop(conns);
    let closed = Instant::now();
    let result = server.wait_result(Duration::from_secs(20));
    let took = closed.elapsed();
    println!("l4 handler: run returned {result:?} {took:?} after the clients closed");
    assert_eq!(result, "ok", "{}", server.output());
    assert!(
        took < Duration::from_secs(5),
        "run returned {took:?} after the clients closed\n{}",
        server.output()
    );
}

/// 閉じない接続は `graceful_shutdown_timeout_secs` の期限で閉じ、`App::run` は `Ok` で戻る
#[test]
fn l4_handler_connections_are_closed_at_the_deadline() {
    const TIMEOUT_SECS: u64 = 3;
    let dir = tempfile::tempdir().expect("tempdir");
    let l4 = free_port();
    let mut server = ChildServer::spawn(TIMEOUT_SECS, free_port(), l4, dir.path());
    let mut conns: Vec<TcpStream> = (0..2).map(|_| open_echo(l4, &server)).collect();

    server.sigterm();
    let signalled = Instant::now();
    let result = server.wait_result(Duration::from_secs(30));
    let took = signalled.elapsed();
    println!(
        "l4 handler: run returned {result:?} {took:?} after SIGTERM (deadline {TIMEOUT_SECS}s)"
    );
    assert_eq!(result, "ok", "{}", server.output());
    assert!(
        took >= Duration::from_millis(TIMEOUT_SECS * 1000 - 500)
            && took <= Duration::from_secs(TIMEOUT_SECS + 3),
        "run returned {took:?} after SIGTERM (deadline {TIMEOUT_SECS}s)"
    );
    for (i, c) in conns.iter_mut().enumerate() {
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 8];
        match c.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("connection {i}: unexpected {n} bytes"),
            Err(e) => assert!(
                !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
                "connection {i} is still open: {e}"
            ),
        }
    }
}
