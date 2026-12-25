//! B-518: 停止（SIGTERM）のとき、`[[l4]]` のスレッドを join し、開いている TCP の接続を `graceful_shutdown_timeout_secs`
//! まで待つ。
//!
//! 以前は L4 のスレッドの `JoinHandle` を捨てていて、HTTP のワーカーが終わるとプロセスごと終わった（L4 の接続を 6 本
//! 張ったまま SIGTERM を送ると、0.4〜0.5 秒で終了コード 0 で終わり、接続はその場で切れた）。

#![cfg(all(feature = "l4-proxy", unix))]

use super::standalone::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// 届いたデータをそのまま返す TCP の上流（接続ごとに 1 スレッド。相手が閉じたら閉じる）
fn spawn_tcp_echo() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut c in incoming.flatten() {
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 || c.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// 届いたデータグラムをそのまま返す UDP の上流
fn spawn_udp_echo() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = s.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while let Ok((n, peer)) = s.recv_from(&mut buf) {
            let _ = s.send_to(&buf[..n], peer);
        }
    });
    port
}

/// 要求を読んだら知らせ、応答を返さずに接続を持ち続ける HTTP の上流（処理中の要求を作る）
fn spawn_holding_backend() -> (u16, mpsc::Receiver<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut c in incoming.flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                if matches!(c.read(&mut buf), Ok(n) if n > 0) {
                    let _ = tx.send(());
                }
                // 応答を返さずに持つ（veil が閉じるまで）
                let _ = c.read(&mut buf);
            });
        }
    });
    (port, rx)
}

/// `[[l4]]` の TCP の中継へ接続し、1 回往復できることを確かめる
fn open_relayed(port: u16, tag: &str) -> TcpStream {
    let mut c = connect_local(port, Duration::from_secs(5)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    echo_round(&mut c, tag).unwrap_or_else(|e| panic!("{tag}: {e}"));
    c
}

/// 1 回往復する（書いたものと同じものが返る）
fn echo_round(c: &mut TcpStream, msg: &str) -> std::io::Result<()> {
    c.write_all(msg.as_bytes())?;
    let mut got = vec![0u8; msg.len()];
    c.read_exact(&mut got)?;
    if got != msg.as_bytes() {
        return Err(std::io::Error::other(format!(
            "echo mismatch: sent {msg:?}, got {:?}",
            String::from_utf8_lossy(&got)
        )));
    }
    Ok(())
}

/// 接続が閉じられていること（読むと EOF かリセット。待ちの上限で切れたら閉じられていない）
fn assert_closed(c: &mut TcpStream, what: &str) {
    c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = [0u8; 16];
    match c.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!("{what}: unexpected {n} bytes"),
        Err(e) => assert!(
            !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "{what}: the connection is still open ({e})"
        ),
    }
}

fn sigterm(veil: &VeilProcess) {
    // SAFETY: 試験が起動した子プロセスへシグナルを送るだけ
    unsafe {
        libc::kill(veil.pid(), libc::SIGTERM);
    }
}

/// HTTP の平文のリスナー（設定に 1 本は要る）と `[[l4]]` を持つ設定を書く
fn write_config(
    dir: &tempfile::TempDir,
    http: u16,
    timeout_secs: u64,
    rest: &str,
) -> std::path::PathBuf {
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{http}"
enable_secure_redirect = false
threads = 2
graceful_shutdown_timeout_secs = {timeout_secs}
[logging]
level = "info"
{rest}
"#
    );
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    path
}

const RESPOND_ROUTE: &str = r#"
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#;

/// (a) SIGTERM の後も、開いている `[[l4]]` の TCP の接続は往復し続け、veil は終わらない。新しい接続は断る。
/// クライアントが接続を閉じると、すぐに終了コード 0 で終わる。
#[test]
fn b518_l4_sigterm_waits_for_open_connections() {
    const CONNS: usize = 6;
    let echo = spawn_tcp_echo();
    let (http, l4) = (free_port(), free_port());
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(
        &dir,
        http,
        30,
        &format!(
            r#"{RESPOND_ROUTE}
[[l4]]
name = "tcp-echo"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo}"
"#
        ),
    );
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(http, Duration::from_secs(30)) && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let mut conns: Vec<TcpStream> = (0..CONNS)
        .map(|i| open_relayed(l4, &format!("hello-{i}")))
        .collect();

    sigterm(&veil);
    let signalled = Instant::now();
    // 3 秒の間（HTTP のワーカーは接続が無いのですぐ終わる）、全部の接続が往復し続ける
    let mut round = 0;
    while signalled.elapsed() < Duration::from_secs(3) {
        for (i, c) in conns.iter_mut().enumerate() {
            echo_round(c, &format!("ping-{i}-{round}")).unwrap_or_else(|e| {
                panic!(
                    "connection {i} stopped working {:?} after SIGTERM: {e}\n{}",
                    signalled.elapsed(),
                    veil.log()
                )
            });
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        veil.wait_exit(Duration::ZERO).is_none(),
        "veil exited while L4 connections were open\n{}",
        veil.log()
    );
    // 停止の後は受理しない（リスナーを閉じるので、新しい接続は断られる）
    assert!(
        wait_until(Duration::from_secs(5), || connect_once(
            l4,
            Duration::from_millis(300)
        )
        .is_err()),
        "the L4 listener still accepts after SIGTERM\n{}",
        veil.log()
    );
    // 張ってある接続はまだ使える
    for (i, c) in conns.iter_mut().enumerate() {
        echo_round(c, &format!("last-{i}")).unwrap_or_else(|e| panic!("connection {i}: {e}"));
    }

    drop(conns);
    let closed = Instant::now();
    let status = veil.wait_exit(Duration::from_secs(20)).unwrap_or_else(|| {
        panic!(
            "veil did not exit after the L4 connections closed\n{}",
            veil.log()
        )
    });
    let took = closed.elapsed();
    eprintln!(
        "b518 (a): exit {:?} after the clients closed ({:?} after SIGTERM)",
        took,
        signalled.elapsed()
    );
    assert!(status.success(), "{status:?}\n{}", veil.log());
    assert!(
        took < Duration::from_secs(5),
        "veil took {took:?} to exit after the L4 connections closed\n{}",
        veil.log()
    );
    let log = veil.log();
    for worker in 0..2 {
        let draining = format!("[L4:tcp-echo Worker {worker}] Draining {CONNS} active connections");
        let stopped = format!("[L4:tcp-echo Worker {worker}] stopped");
        assert!(log.contains(&draining), "missing {draining:?}\n{log}");
        assert!(log.contains(&stopped), "missing {stopped:?}\n{log}");
    }
    assert!(log.contains("Server shutdown complete"), "{log}");
}

/// (b) 閉じない接続は、`graceful_shutdown_timeout_secs` の期限で閉じて終了コード 0 で終わる。HTTP の処理中の要求と
/// 同じ期限で終わる（HTTP の待ちの後にもう 1 回まるごと待たない）。
#[test]
fn b518_l4_drain_deadline_closes_remaining_connections() {
    const TIMEOUT_SECS: u64 = 4;
    let echo = spawn_tcp_echo();
    let (backend, request_seen) = spawn_holding_backend();
    let (http, l4) = (free_port(), free_port());
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(
        &dir,
        http,
        TIMEOUT_SECS,
        &format!(
            r#"
[[route]]
[route.conditions]
path = "/hold"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{backend}"
{RESPOND_ROUTE}
[[l4]]
name = "tcp-hold"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo}"
"#
        ),
    );
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(http, Duration::from_secs(30)) && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let mut conns: Vec<TcpStream> = (0..3)
        .map(|i| open_relayed(l4, &format!("hold-{i}")))
        .collect();
    // 応答の返らない HTTP の要求を 1 本（HTTP のワーカーも期限まで待つ）
    let mut req = connect_local(http, Duration::from_secs(5)).unwrap();
    req.write_all(b"GET /hold HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    request_seen
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("the request did not reach the backend\n{}", veil.log()));

    sigterm(&veil);
    let signalled = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        veil.wait_exit(Duration::ZERO).is_none(),
        "veil exited before the deadline\n{}",
        veil.log()
    );
    for (i, c) in conns.iter_mut().enumerate() {
        echo_round(c, &format!("during-{i}"))
            .unwrap_or_else(|e| panic!("connection {i} during the drain: {e}\n{}", veil.log()));
    }
    let status = veil
        .wait_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("veil did not exit after the deadline\n{}", veil.log()));
    let took = signalled.elapsed();
    eprintln!(
        "b518 (b): exit {took:?} after SIGTERM (graceful_shutdown_timeout_secs = {TIMEOUT_SECS})"
    );
    assert!(status.success(), "{status:?}\n{}", veil.log());
    // 期限は最初に停止を始めたワーカーの時刻（SIGTERM の後）から数える。受理の待ちの区切り（1 秒）と後始末で少し延びる。
    // HTTP の待ちの後に L4 がもう 1 回待つと 2 × 4 秒を超える
    assert!(
        took >= Duration::from_millis(TIMEOUT_SECS * 1000 - 500)
            && took <= Duration::from_secs(TIMEOUT_SECS + 3),
        "veil exited {took:?} after SIGTERM (deadline {TIMEOUT_SECS}s)\n{}",
        veil.log()
    );
    for (i, c) in conns.iter_mut().enumerate() {
        assert_closed(c, &format!("L4 connection {i}"));
    }
    assert_closed(&mut req, "HTTP request");
    let log = veil.log();
    assert!(
        log.contains("[L4:tcp-hold Worker 0] Drain timeout after 4s")
            || log.contains("[L4:tcp-hold Worker 1] Drain timeout after 4s"),
        "{log}"
    );
    assert!(log.contains("Server shutdown complete"), "{log}");
}

/// (c) 接続の無い `[[l4]]`（TCP・UDP）は、SIGTERM ですぐに終了コード 0 で終わる。L4 のスレッドは join され、
/// その「stopped」はサーバの終わりのログより前に出る（以前は出る前にプロセスが終わっていた）。
#[test]
fn b518_l4_without_connections_exits_promptly() {
    let tcp_echo = spawn_tcp_echo();
    let udp_echo = spawn_udp_echo();
    let (http, l4) = (free_port(), free_port());
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(
        &dir,
        http,
        30,
        &format!(
            r#"{RESPOND_ROUTE}
[[l4]]
name = "tcp"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{tcp_echo}"

[[l4]]
name = "udp"
listen = "127.0.0.1:{l4}"
protocol = "udp"
  [[l4.upstreams]]
  addr = "127.0.0.1:{udp_echo}"
"#
        ),
    );
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(http, Duration::from_secs(30)) && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    // TCP の接続を 1 本使って閉じる。UDP は 1 往復（セッションは表に残るが、停止はセッションを待たない）
    drop(open_relayed(l4, "once"));
    let u = UdpSocket::bind("127.0.0.1:0").unwrap();
    u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    u.send_to(b"dgram", ("127.0.0.1", l4)).unwrap();
    let mut got = [0u8; 16];
    let (n, _) = u
        .recv_from(&mut got)
        .unwrap_or_else(|e| panic!("UDP: {e}\n{}", veil.log()));
    assert_eq!(&got[..n], b"dgram");
    // 閉じた TCP の接続の中継が終わるのを待つ
    std::thread::sleep(Duration::from_millis(500));

    sigterm(&veil);
    let signalled = Instant::now();
    let status = veil
        .wait_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("veil did not exit\n{}", veil.log()));
    let took = signalled.elapsed();
    eprintln!("b518 (c): exit {took:?} after SIGTERM");
    assert!(status.success(), "{status:?}\n{}", veil.log());
    // 受理の待ちの区切り（1 秒）で停止に気づく。接続は無いので待たない
    assert!(
        took < Duration::from_secs(5),
        "veil took {took:?} to exit without connections\n{}",
        veil.log()
    );
    let log = veil.log();
    let complete = log
        .find("Server shutdown complete")
        .unwrap_or_else(|| panic!("no shutdown completion\n{log}"));
    for line in [
        "[L4:tcp Worker 0] stopped",
        "[L4:tcp Worker 1] stopped",
        "[L4:udp] UDP listener shutting down",
    ] {
        let at = log
            .find(line)
            .unwrap_or_else(|| panic!("missing {line:?}\n{log}"));
        assert!(at < complete, "{line:?} after the completion\n{log}");
    }
}
