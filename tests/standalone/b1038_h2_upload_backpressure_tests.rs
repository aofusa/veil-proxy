//! B-1038: HTTP/2 の要求の本文は、上流が読んだ分より、ストリームの受信ウィンドウの分までしか先に受け取らない。
//!
//! 素の HTTP/2 のクライアント（h2c・`[http2]` は既定の値）で、少しずつしか読まない上流へ大きい本文を上げ、クライアントが
//! 送れた量と上流が読んだ量の差を見る。上流が止まっている間も、同じ接続のほかの要求の本文は最後まで進む。

// 理由付き allow: 遅い上流のスレッドの sleep（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const SLOW_BODY: usize = 48 * MIB;
const FAST_BODY: usize = 8 * MIB;
/// `[http2] initial_window_size` の既定
const STREAM_WINDOW: usize = MIB;
/// veil の外で溜まる分（veil から上流へのソケットのバッファ。受信の側は [`shrink_buffers`] で小さくし、送信の側は Linux の自動調整の
/// 上限が 4 MiB）とチャネルの分の余裕。溜まりの分のクレジットまで返すと、この試験の形で 16 MiB を超える
const SOCKET_BUFFERS: usize = 6 * MIB;
/// 上流が最初に少しずつ読む量（最大 [`TRICKLE_CHUNK`] を読むごとに 5 ms 休む）
const TRICKLE: usize = 8 * MIB;
const TRICKLE_CHUNK: usize = 64 * 1024;

fn byte(at: usize) -> u8 {
    (at % 251) as u8
}

/// 受信バッファと MSS を小さくする。ループバックの既定（MSS 64 KiB・送信バッファ 2.6 MB から）では、上流が少しずつ読んでも、
/// veil の書き込みは 1 MB 近い固まりで進み、溜まりの分のクレジットまで返す誤りがほとんど見えない（受け継ぐのは accept した側）
fn shrink_buffers(l: &TcpListener) {
    for (level, name, value) in [
        (libc::SOL_SOCKET, libc::SO_RCVBUF, 64 * 1024),
        (libc::IPPROTO_TCP, libc::TCP_MAXSEG, 1400),
    ] {
        let value: libc::c_int = value;
        // SAFETY: `l` の開いている fd と、呼び出しの間有効な `c_int` への参照とその大きさを渡すだけ。
        let rc = unsafe {
            libc::setsockopt(
                l.as_raw_fd(),
                level,
                name,
                std::ptr::from_ref(&value).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            // 効かない OS では、溜まりの上限を見る力が弱くなるだけ
            note(format!(
                "B1038 socket option {name}: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
}

/// 本文の最初の [`TRICKLE`] を少しずつ読んで止まり、`gate` に合図が来たら残りを読む上流（1 要求だけ）。読んだ量を `read` に
/// 記す。戻り値は受けた本文の長さと、中身が [`byte`] の並びか
fn spawn_gated_upstream(
    gate: mpsc::Receiver<()>,
    read: Arc<AtomicUsize>,
) -> (u16, mpsc::Receiver<(usize, bool)>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    shrink_buffers(&l);
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut r = BufReader::with_capacity(4096, s);
        let mut length = None;
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let line = line.trim_end().to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(v) = line.strip_prefix("content-length:") {
                length = Some(v.trim().parse::<usize>().unwrap());
            }
        }
        let (mut at, mut same) = (0, true);
        let mut opened = false;
        let mut take = |r: &mut BufReader<_>, n: usize| {
            for start in (0..n).step_by(TRICKLE_CHUNK) {
                if at < TRICKLE {
                    std::thread::sleep(Duration::from_millis(5));
                } else if !opened {
                    gate.recv().unwrap();
                    opened = true;
                }
                let mut buf = vec![0u8; TRICKLE_CHUNK.min(n - start)];
                Read::read_exact(r, &mut buf).unwrap();
                same &= buf.iter().enumerate().all(|(i, &b)| b == byte(at + i));
                at += buf.len();
                read.store(at, Ordering::Relaxed);
            }
        };
        match length {
            Some(total) => take(&mut r, total),
            None => loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let n = usize::from_str_radix(line.trim_end(), 16).unwrap();
                if n > 0 {
                    take(&mut r, n);
                }
                r.read_line(&mut line).unwrap();
                if n == 0 {
                    break;
                }
            },
        }
        let _ = tx.send((at, same));
        r.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
    });
    (port, rx)
}

struct Uploads<S> {
    c: H2<S>,
    conn_credit: usize,
    credit: HashMap<u32, usize>,
    sent: HashMap<u32, usize>,
    status: HashMap<u32, u16>,
    /// ストリームごとの WINDOW_UPDATE の数（0 = 接続）
    updates: HashMap<u32, usize>,
}

impl<S: Read + Write> Uploads<S> {
    fn open(&mut self, stream: u32, path: &str, length: usize) {
        // `:method: POST`・`:scheme: http`・`:path`・`:authority: localhost`・`content-length`
        let mut block = vec![0x83, 0x86, 0x04, path.len() as u8];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(b"\x01\x09localhost");
        let length = length.to_string();
        block.extend_from_slice(&[0x0f, 0x0d, length.len() as u8]);
        block.extend_from_slice(length.as_bytes());
        let mut out = Vec::new();
        frame(&mut out, 1, 0x4, stream, &block);
        self.c.send(&out);
        self.credit.insert(stream, STREAM_WINDOW);
        self.sent.insert(stream, 0);
    }

    /// ウィンドウの分だけ送る
    fn send_window(&mut self, stream: u32, body: usize) {
        loop {
            let at = self.sent[&stream];
            let n = (body - at)
                .min(16384)
                .min(self.conn_credit)
                .min(self.credit[&stream]);
            if n == 0 {
                return;
            }
            let data: Vec<u8> = (at..at + n).map(byte).collect();
            let mut out = Vec::new();
            frame(&mut out, 0, u8::from(at + n == body), stream, &data);
            self.c.send(&out);
            self.conn_credit -= n;
            *self.credit.get_mut(&stream).unwrap() -= n;
            self.sent.insert(stream, at + n);
        }
    }

    /// 次のフレームを読む。100 ms 届かなければ偽
    fn step(&mut self, veil: &VeilProcess) -> bool {
        let f = match self.c.next() {
            Ok(Some(f)) => f,
            Ok(None) => return false,
            Err(e) => panic!("closed: {e}\n{}", veil.log()),
        };
        match f.kind {
            8 => {
                let inc = u32::from_be_bytes(f.payload[..4].try_into().unwrap()) as usize;
                *self.updates.entry(f.stream).or_default() += 1;
                if f.stream == 0 {
                    self.conn_credit += inc;
                } else {
                    *self.credit.get_mut(&f.stream).unwrap() += inc;
                }
            }
            1 => {
                let status = self.c.status(&f.payload);
                self.status.insert(f.stream, status);
            }
            3 | 7 => panic!("frame {} {:?}\n{}", f.kind, f.payload, veil.log()),
            _ => {}
        }
        true
    }

    fn finish(&mut self, stream: u32, body: usize, veil: &VeilProcess) {
        let deadline = Instant::now() + Duration::from_secs(25);
        while !self.status.contains_key(&stream) {
            assert!(
                Instant::now() < deadline,
                "stream {stream} stopped at {} of {body} bytes (connection credit {}, stream credit {})\n{}",
                self.sent[&stream],
                self.conn_credit,
                self.credit[&stream],
                veil.log()
            );
            self.send_window(stream, body);
            self.step(veil);
        }
        assert_eq!(self.status[&stream], 200, "{}", veil.log());
        assert_eq!(self.sent[&stream], body);
    }
}

#[test]
fn b1038_h2_upload_to_a_slow_upstream_is_bounded_by_the_window() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (open_gate, gate) = mpsc::channel();
    let read = Arc::new(AtomicUsize::new(0));
    let (slow, slow_seen) = spawn_gated_upstream(gate, read.clone());
    let (fast, fast_seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    let mut config = listeners_toml(ports, &cert, &key);
    for (path, port) in [("/slow", slow), ("/fast", fast)] {
        config.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "{path}"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/"
[route.security]
max_request_body_size = 100000000
"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let mut u = Uploads {
        c: h2_open(ports, false, 65535, 65535),
        conn_credit: 65535,
        credit: HashMap::new(),
        sent: HashMap::new(),
        status: HashMap::new(),
        updates: HashMap::new(),
    };
    // veil の SETTINGS と、接続のウィンドウを設定の値まで広げる WINDOW_UPDATE
    while !u.updates.contains_key(&0) {
        u.step(&veil);
    }
    u.updates.clear();

    // 上流が読んだ量より、クライアントがどれだけ先に送れるか（上流が止まり、0.5 秒クレジットが戻らなくなるまで）
    u.open(1, "/slow", SLOW_BODY);
    let (mut quiet, mut ahead) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while (quiet < 5 || read.load(Ordering::Relaxed) < TRICKLE) && Instant::now() < deadline {
        u.send_window(1, SLOW_BODY);
        ahead = ahead.max(u.sent[&1].saturating_sub(read.load(Ordering::Relaxed)));
        quiet = if u.step(&veil) { 0 } else { quiet + 1 };
    }
    note(format!("B1038 at most {ahead} bytes ahead of the upstream"));
    assert!(
        ahead <= STREAM_WINDOW + SOCKET_BUFFERS,
        "veil accepted {ahead} bytes that the upstream had not read"
    );

    // その間も、ほかの要求の本文は最後まで進む
    u.open(3, "/fast", FAST_BODY);
    u.finish(3, FAST_BODY, &veil);
    {
        let seen = fast_seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].complete);
        assert_eq!(seen[0].body.len(), FAST_BODY);
    }

    // 上流が読み始めれば、残りも流れる
    open_gate.send(()).unwrap();
    u.finish(1, SLOW_BODY, &veil);
    assert_eq!(
        slow_seen.recv_timeout(Duration::from_secs(10)).unwrap(),
        (SLOW_BODY, true),
        "(length, same bytes) at the upstream"
    );
    note(format!("B1038 WINDOW_UPDATE frames {:?}", u.updates));
    for (stream, body) in [(1, SLOW_BODY), (3, FAST_BODY)] {
        let n = u.updates.get(&stream).copied().unwrap_or(0);
        assert!(
            n <= body / (STREAM_WINDOW / 2),
            "stream {stream}: {n} WINDOW_UPDATE frames for {body} bytes"
        );
    }
}

/// probe: 受けた分だけを読み進める上流（溜めない・解き直さない）。`size` バイト読むごとに `pause` 休む
fn b1104_linear_upstream(size: usize, pause: Duration, shrink: bool) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    if shrink {
        shrink_buffers(&l);
    }
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut r = BufReader::with_capacity(size.min(4096), s);
        let mut line = String::new();
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            if line.trim_end().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; size];
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            let mut left = usize::from_str_radix(line.trim_end(), 16).unwrap();
            let last = left == 0;
            while left > 0 {
                let n = left.min(size);
                r.read_exact(&mut buf[..n]).unwrap();
                left -= n;
                if !pause.is_zero() {
                    std::thread::sleep(pause);
                }
            }
            line.clear();
            r.read_line(&mut line).unwrap();
            if last {
                break;
            }
        }
        r.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        std::thread::sleep(Duration::from_secs(30));
    });
    port
}

#[test]
fn b1104_probe_sections() {
    let _serial = serial();
    let ms = Duration::from_millis;
    for sweep in ["1000", "5000"] {
        for kind in ["rec16k", "rec2k", "lin16k", "lin2k", "lin16k-2ms-small"] {
            let start = Instant::now();
            let dir = tempfile::tempdir().unwrap();
            let (cert, key) = write_self_signed(dir.path());
            let ports = Ports::alloc();
            let (open_gate, gate) = mpsc::channel();
            let read = Arc::new(AtomicUsize::new(0));
            let (slow, slow_seen) = spawn_gated_upstream(gate, read.clone());
            B1104_READ.store(
                if kind == "rec2k" { 2048 } else { 16384 },
                Ordering::Relaxed,
            );
            B1104_READS.store(0, Ordering::Relaxed);
            B1104_DECODE_US.store(0, Ordering::Relaxed);
            let fast = match kind {
                "lin16k" => b1104_linear_upstream(16384, ms(0), false),
                "lin2k" => b1104_linear_upstream(2048, ms(0), false),
                "lin16k-2ms-small" => b1104_linear_upstream(16384, ms(2), true),
                _ => spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec())).0,
            };
            let mut config = listeners_toml(ports, &cert, &key);
            for (path, port) in [("/slow", slow), ("/fast", fast)] {
                config.push_str(&format!(
                    r#"
[[route]]
[route.conditions]
path = "{path}"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/"
[route.security]
max_request_body_size = 100000000
"#
                ));
            }
            let cfg_path = dir.path().join("config.toml");
            std::fs::write(&cfg_path, &config).unwrap();
            let mut veil = VeilProcess::spawn(&cfg_path, &[("B1104_SWEEP_MS", sweep)], &[]);
            assert!(
                wait_for_port(ports.clear, Duration::from_secs(30)),
                "{}",
                veil.log()
            );
            let mut u = Uploads {
                c: h2_open(ports, false, 65535, 65535),
                conn_credit: 65535,
                credit: HashMap::new(),
                sent: HashMap::new(),
                status: HashMap::new(),
                updates: HashMap::new(),
            };
            while !u.updates.contains_key(&0) {
                u.step(&veil);
            }
            u.updates.clear();
            let up = start.elapsed();
            u.open(1, "/slow", SLOW_BODY);
            let mut quiet = 0;
            while quiet < 5 || read.load(Ordering::Relaxed) < TRICKLE {
                u.send_window(1, SLOW_BODY);
                quiet = if u.step(&veil) { 0 } else { quiet + 1 };
                assert!(start.elapsed() < Duration::from_secs(60));
            }
            let stopped = start.elapsed();
            u.open(3, "/fast", FAST_BODY);
            let gap = u.b1104_finish(3, FAST_BODY, &veil);
            let fast_done = start.elapsed();
            open_gate.send(()).unwrap();
            let gap1 = u.b1104_finish(1, SLOW_BODY, &veil);
            assert_eq!(
                slow_seen.recv_timeout(Duration::from_secs(10)).unwrap(),
                (SLOW_BODY, true)
            );
            let rest = start.elapsed();
            drop(u.c);
            std::thread::sleep(ms(100));
            let log = veil.log();
            let stop = Instant::now();
            let _ = veil.terminate(Duration::from_secs(10));
            note(format!(
                "B1104 sweep={sweep} {kind}: up {:.2} stop {:.2} FAST {:.3} rest {:.3} term {:.2} | gap fast {gap:?} slow {gap1:?} | reads {} decode {} ms | updates {:?}",
                up.as_secs_f64(),
                (stopped - up).as_secs_f64(),
                (fast_done - stopped).as_secs_f64(),
                (rest - fast_done).as_secs_f64(),
                stop.elapsed().as_secs_f64(),
                B1104_READS.load(Ordering::Relaxed),
                B1104_DECODE_US.load(Ordering::Relaxed) / 1000,
                u.updates
            ));
            for l in log.lines().filter(|l| l.contains("B1104")) {
                note(format!("  {l}"));
            }
        }
    }
}

impl<S: Read + Write> Uploads<S> {
    /// probe: 最後まで送り、フレームの届かなかった最大の間隔を返す
    fn b1104_finish(&mut self, stream: u32, body: usize, veil: &VeilProcess) -> Duration {
        let (start, mut last, mut gap) = (Instant::now(), Instant::now(), Duration::ZERO);
        while !self.status.contains_key(&stream) {
            assert!(
                start.elapsed() < Duration::from_secs(100),
                "stream {stream} stopped at {}\n{}",
                self.sent[&stream],
                veil.log()
            );
            self.send_window(stream, body);
            if self.step(veil) {
                gap = gap.max(last.elapsed());
                last = Instant::now();
            }
        }
        gap
    }
}
