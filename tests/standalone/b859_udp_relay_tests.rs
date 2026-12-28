//! B-859: L4 の UDP の中継で、1 つの送り手が途切れずに送る間、同じリスナーの別のセッションが進むこと。
//!
//! UDP のリスナーは 1 本のスレッドで、受信の輪とすべてのセッションの返りの輪を回す（HTTP のワーカーとは別のスレッド）。
//! そのため待たされる側の B は、同じリスナーの別のクライアント。A が上り・下りのそれぞれで送り続ける間、B の 1 往復の
//! 所要時間を測る。UDP は取りこぼすので、B は返りが来るまで [`RESEND`] ごとに送り直し、断言は B の待ちだけにする。

use super::standalone::*;
use std::collections::HashSet;
use std::io::Write;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A が送り続ける時間
const SEND_FOR: Duration = Duration::from_secs(4);
/// B の 1 往復の上限。譲らなければ B は A の送信が終わるまで（約 [`SEND_FOR`]）待つ。譲れば数 ms だが、debug のビルドと
/// CI の揺れ、満ちた受信バッファでの取りこぼし（送り直し）の分の余裕を置き、待たされた時の値の半分より短くする
const STALL: Duration = Duration::from_secs(1);
/// B の送り直しの間隔
const RESEND: Duration = Duration::from_millis(2);
/// 下りで最初の 1 個が A へ中継されるまでの上限。UDP は取りこぼし、VM のゲストは数秒止まることがあるので長く取る
const FIRST_RELAY: Duration = Duration::from_secs(20);
/// 下りで A が最初の 1 個を待つ間の、`D` の送り直しの間隔
const FIRST_RESEND: Duration = Duration::from_millis(20);
/// 送り手のスレッドの数。veil はデータグラムごとに受信と送信の 2 回のシステムコールを打つので、送り手を veil より速くする
const SENDERS: usize = 3;

/// 試験は 1 本ずつ回す（並べると互いの送信が B の所要時間に乗る）
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 接続済みの `sock` へ、[`SEND_FOR`] の間、[`SENDERS`] 本のスレッドから送り続ける
fn flood(sock: &UdpSocket, to: Option<std::net::SocketAddr>) {
    std::thread::scope(|scope| {
        for _ in 0..SENDERS {
            scope.spawn(|| {
                let payload = [b'U'; 16];
                let start = Instant::now();
                while start.elapsed() < SEND_FOR {
                    // 送信バッファの不足などの失敗は取りこぼしと同じ
                    let _ = match to {
                        Some(addr) => sock.send_to(&payload, addr),
                        None => sock.send(&payload),
                    };
                }
            });
        }
    });
}

/// 先頭の 1 バイトで役を選ぶ上流: `E` = 折り返す、`D` = 送り元へ送り続ける（送り元ごとに 1 回だけ。送り直された `D` で
/// 負荷を増やさず、延ばさない）、ほか = 読み捨てる
fn upstream(stop: Arc<AtomicBool>) -> u16 {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let port = sock.local_addr().unwrap().port();
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        let mut flooding = HashSet::new();
        while !stop.load(Ordering::SeqCst) {
            let Ok((n, peer)) = sock.recv_from(&mut buf) else {
                continue;
            };
            match buf[..n].first() {
                Some(b'E') => {
                    let _ = sock.send_to(&buf[..n], peer);
                }
                Some(b'D') if flooding.insert(peer) && stop.load(Ordering::SeqCst) => {
                    let sock = sock.clone();
                    std::thread::spawn(move || flood(&sock, Some(peer)));
                }
                _ => {}
            }
        }
    });
    port
}

fn client(port: u16) -> UdpSocket {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(("127.0.0.1", port)).unwrap();
    sock
}

/// B の 1 往復。返りが来るまで送り直し、`limit` を過ぎたら `false`
fn ping(sock: &UdpSocket, seq: u64, limit: Duration) -> bool {
    let mut msg = [b'E'; 9];
    msg[1..].copy_from_slice(&seq.to_le_bytes());
    let mut got = [0u8; 64];
    let start = Instant::now();
    while start.elapsed() < limit {
        let _ = sock.send(&msg);
        // 前の往復の送り直しの返りは捨てる
        while let Ok(n) = sock.recv(&mut got) {
            if got[..n] == msg {
                return true;
            }
            if start.elapsed() >= limit {
                break;
            }
        }
    }
    false
}

fn median_max(mut v: Vec<Duration>) -> (Duration, Duration, usize) {
    v.sort();
    match v.len() {
        0 => (Duration::ZERO, Duration::ZERO, 0),
        n => (v[n / 2], v[n - 1], n),
    }
}

fn backend() -> &'static str {
    if cfg!(feature = "epoll") {
        "epoll"
    } else {
        "default backend"
    }
}

fn relay(label: &str, up: bool) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let stop_upstream = Arc::new(AtomicBool::new(false));
    let echo = upstream(stop_upstream.clone());
    let (http, l4) = (free_port(), free_port());
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{http}"
enable_secure_redirect = false
threads = 1
graceful_shutdown_timeout_secs = 0
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/ping"
[route.action]
type = "Respond"
status = 200
body = "pong"
[[l4]]
name = "relay"
listen = "127.0.0.1:{l4}"
protocol = "udp"
idle_timeout_secs = 30
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo}"
"#
        ),
    )
    .unwrap();
    let veil = VeilProcess::spawn(&config, &[], &[]);
    assert!(
        wait_for_port(http, Duration::from_secs(30)),
        "{}",
        veil.log()
    );

    let b = client(l4);
    b.set_read_timeout(Some(RESEND)).unwrap();
    assert!(ping(&b, 0, Duration::from_secs(30)), "{}", veil.log());

    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let prober = std::thread::spawn(move || {
        let mut samples = Vec::new();
        let mut seq = 0u64;
        while !stopped.load(Ordering::SeqCst) {
            seq += 1;
            let at = Instant::now();
            let ok = ping(&b, seq, Duration::from_secs(20));
            samples.push((at, at.elapsed(), ok));
            std::thread::sleep(Duration::from_millis(50));
        }
        samples
    });
    let base_from = Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    let base_to = Instant::now();

    let a = client(l4);
    let start = Instant::now();
    if up {
        flood(&a, None);
    } else {
        // 返りが来はじめるまで送り直してから、上流が送り終えるまで待つ（A はその後は読まない）
        a.set_read_timeout(Some(FIRST_RESEND)).unwrap();
        let mut got = [0u8; 64];
        let mut sent = 0u32;
        let relayed = loop {
            // 送りの失敗は取りこぼしと同じ
            let _ = a.send(b"D");
            sent += 1;
            if a.recv(&mut got).is_ok() {
                break true;
            }
            if start.elapsed() >= FIRST_RELAY {
                break false;
            }
        };
        let waited = start.elapsed();
        assert!(
            relayed,
            "nothing was relayed in {waited:?} ({sent} requests sent): {}",
            veil.log()
        );
        let _ = writeln!(
            std::io::stderr().lock(),
            "B859 {label} [{}]: first relayed datagram after {waited:?}, {sent} requests sent",
            backend(),
        );
        std::thread::sleep(SEND_FOR);
    }
    let end = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    let samples = prober.join().unwrap();
    stop_upstream.store(true, Ordering::SeqCst);

    let base = samples
        .iter()
        .filter(|(at, d, _)| *at >= base_from && *at + *d <= base_to)
        .map(|s| s.1)
        .collect();
    let during = samples
        .iter()
        .filter(|(at, d, _)| *at < end && *at + *d > start)
        .map(|s| s.1)
        .collect();
    let (base_med, base_max, base_n) = median_max(base);
    let (med, max, n) = median_max(during);
    // libtest が捕まえないように標準エラーへ直接書く（緑の実行でも値が残る）
    let _ = writeln!(
        std::io::stderr().lock(),
        "B859 {label} [{}]: B without A: median {base_med:?} max {base_max:?} n={base_n}; \
         B during A: median {med:?} max {max:?} n={n}",
        backend(),
    );
    assert!(
        samples.iter().all(|s| s.2),
        "B got no reply\n{}",
        veil.log()
    );
    assert!(
        max < STALL,
        "{label}: another session on the same listener waited {max:?} while A was sending \
         (median {med:?}, n={n}; without A: median {base_med:?} max {base_max:?})"
    );
}

#[test]
fn b859_l4_udp_upload_does_not_starve_other_sessions() {
    relay("l4udp/upload", true);
}

#[test]
fn b859_l4_udp_download_does_not_starve_other_sessions() {
    relay("l4udp/download", false);
}
