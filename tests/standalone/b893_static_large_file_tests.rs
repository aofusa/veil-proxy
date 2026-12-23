//! B-893: HTTP/2・HTTP/3 の静的配信は、本体のキャッシュに入らない大きさのファイルを丸ごとメモリへ読む。
//!
//! 再現と数字（直しは F-408 = 塊で読んで送る）。`assert!` は直した後の上限。HTTP/2 は直した（F-408 の第 1 段）。HTTP/3 の
//! 3 本は第 2 段まで赤なので `#[ignore]` にしてある（緑の守りは `b893_cacheable_file_is_served_while_budget_is_held`）。
//!
//! - 1 つの要求でのメモリの増え: 300 MiB の疎なファイルを 1 本求め、最初の 1 MiB だけ受けて窓を返さない。
//! - 枠（256 MiB）を持たれた時のほかのクライアント: A が 4 MiB を 64 本求めて読まない（または 1 秒に 1 回だけ少し
//!   窓を返す）間、B が 4 MiB を 1 本ずつ求める。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use veil::http2::hpack::HpackDecoder;

pub(super) const MIB: usize = 1024 * 1024;
/// 1 つの要求でのメモリの増えの上限（F-408 の後）
const RSS_GROWTH_LIMIT: u64 = 16 * MIB as u64;
/// 1 つの要求で求めるファイルの大きさ
const HUGE: u64 = 300 * MIB as u64;
/// A が持つ本数（4 MiB × 64 = 256 MiB）
const HELD: usize = 64;
/// B を求め続ける上限
const WATCH: Duration = Duration::from_secs(120);

/// メモリと時間を測るので 1 つずつ回す
pub(super) fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn note(line: String) {
    let backend = if cfg!(feature = "epoll") {
        "epoll"
    } else {
        "default backend"
    };
    let _ = writeln!(std::io::stderr().lock(), "B893 [{backend}] {line}");
}

/// `/proc/<pid>/status` の `VmRSS`・`VmHWM`（バイト）
pub(super) fn rss(pid: i32) -> (u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let get = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap()
            * 1024
    };
    (get("VmRSS:"), get("VmHWM:"))
}

fn spawn_server(dir: &Path) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    // 疎なファイル（ディスクを使わない）。tempdir ごと消える
    for (name, len) in [
        ("huge.bin", HUGE),
        ("four.bin", 4 * MIB as u64),
        ("one.bin", MIB as u64),
    ] {
        std::fs::File::create(www.join(name))
            .unwrap()
            .set_len(len)
            .unwrap();
    }
    let ports = Ports::alloc();
    // どの期限がストリームを打ち切ったかを debug のログの行で見る
    let mut config =
        listeners_toml(ports, &cert, &key).replace("level = \"warn\"", "level = \"debug\"");
    // 本体のキャッシュは既定で無効。有効にすると 1 MiB 以下（one.bin）だけがキャッシュに入る
    config.push_str(&format!(
        r#"
[static_file_cache]
enabled = true
[[route]]
[route.conditions]
path = "/file/*"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www),
    ));
    (spawn_config(dir, ports, &config), ports)
}

// ===================== 素の HTTP/2 のクライアント（B-863 の試験の部品） =====================

pub(super) struct H2<S> {
    io: S,
    buf: Vec<u8>,
    hpack: HpackDecoder,
    tls: bool,
}

pub(super) struct Frame {
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) stream: u32,
    pub(super) payload: Vec<u8>,
}

pub(super) fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

pub(super) trait Io: Read + Write {}
impl<T: Read + Write> Io for T {}

/// h2（TLS）か h2c で接続し、SETTINGS（ストリームの窓 `stream_window`・接続の窓 `conn_window`）を送る
pub(super) fn h2_open(
    ports: Ports,
    tls: bool,
    stream_window: u32,
    conn_window: u32,
) -> H2<Box<dyn Io>> {
    let port = if tls { ports.tls } else { ports.clear };
    let sock: TcpStream = connect_local(port, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    sock.set_nodelay(true).unwrap();
    let io: Box<dyn Io> = if tls {
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(tls_client_config(b"h2")), name).unwrap();
        Box::new(rustls::StreamOwned::new(conn, sock))
    } else {
        Box::new(sock)
    };
    let mut c = H2 {
        io,
        buf: Vec::new(),
        hpack: HpackDecoder::new(4096),
        tls,
    };
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    let mut settings = vec![0, 4];
    settings.extend_from_slice(&stream_window.to_be_bytes());
    frame(&mut hello, 4, 0, 0, &settings);
    if conn_window > 65535 {
        frame(&mut hello, 8, 0, 0, &(conn_window - 65535).to_be_bytes());
    }
    c.send(&hello);
    c
}

impl<S: Read + Write> H2<S> {
    pub(super) fn send(&mut self, bytes: &[u8]) {
        self.io.write_all(bytes).unwrap();
        self.io.flush().unwrap();
    }

    pub(super) fn get(&mut self, stream: u32, path: &str) {
        // HPACK: `:method: GET`・`:scheme`・`:path`・`:authority: localhost`
        let scheme = if self.tls { 0x87 } else { 0x86 };
        let mut block = vec![0x82, scheme, 0x04, path.len() as u8];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(b"\x01\x09localhost");
        let mut out = Vec::new();
        frame(&mut out, 1, 0x5, stream, &block);
        self.send(&out);
    }

    /// 次のフレーム。100 ms 届かなければ `Ok(None)`、閉じたら `Err`
    pub(super) fn next(&mut self) -> std::io::Result<Option<Frame>> {
        loop {
            if self.buf.len() >= 9 {
                let len = u32::from_be_bytes([0, self.buf[0], self.buf[1], self.buf[2]]) as usize;
                if self.buf.len() >= 9 + len {
                    let h = &self.buf[..9];
                    let f = Frame {
                        kind: h[3],
                        flags: h[4],
                        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]),
                        payload: self.buf[9..9 + len].to_vec(),
                    };
                    self.buf.drain(..9 + len);
                    // SETTINGS と PING には返事をする
                    if (f.kind == 4 || f.kind == 6) && f.flags & 1 == 0 {
                        let mut out = Vec::new();
                        let echo: &[u8] = if f.kind == 6 { &f.payload } else { b"" };
                        frame(&mut out, f.kind, 1, 0, echo);
                        self.send(&out);
                    }
                    return Ok(Some(f));
                }
            }
            let mut tmp = [0u8; 65536];
            match self.io.read(&mut tmp) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// HEADERS のブロックの `:status`（動的テーブルを保つので、全部の HEADERS を順に通す）
    pub(super) fn status(&mut self, block: &[u8]) -> u16 {
        self.hpack
            .decode(block)
            .unwrap()
            .iter()
            .find(|h| h.name.as_ref() == b":status")
            .and_then(|h| std::str::from_utf8(&h.value).ok()?.parse().ok())
            .unwrap()
    }
}

// ===================== 1. 1 つの要求でのメモリの増え =====================

/// RSS の 4 点（バイト）
struct Growth {
    before: (u64, u64),
    at_headers: (u64, u64),
    after_5s: (u64, u64),
}

impl Growth {
    fn check(&self, label: &str) {
        let mib = |v: u64| v as f64 / MIB as f64;
        note(format!(
            "{label}: VmRSS before={:.1} headers={:.1} +5s={:.1} MiB; VmHWM before={:.1} after={:.1} MiB (file 300 MiB)",
            mib(self.before.0),
            mib(self.at_headers.0),
            mib(self.after_5s.0),
            mib(self.before.1),
            mib(self.after_5s.1),
        ));
        let growth = self
            .at_headers
            .0
            .max(self.after_5s.0)
            .saturating_sub(self.before.0);
        assert!(
            growth <= RSS_GROWTH_LIMIT,
            "{label}: one request for a 300 MiB file grew VmRSS by {:.1} MiB (limit 16 MiB)",
            mib(growth)
        );
    }
}

fn h2_memory(label: &str, tls: bool) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let mut c = h2_open(ports, tls, MIB as u32, MIB as u32);
    let settle = Instant::now() + Duration::from_millis(500);
    while Instant::now() < settle {
        c.next().unwrap();
    }
    let before = rss(veil.pid());
    c.get(1, "/file/huge.bin");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(
            Instant::now() < deadline,
            "no response headers\n{}",
            veil.log()
        );
        if let Some(f) = c.next().unwrap().filter(|f| f.kind == 1) {
            assert_eq!(c.status(&f.payload), 200, "{}", veil.log());
            break;
        }
    }
    let at_headers = rss(veil.pid());
    let mut got = 0usize;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if let Some(f) = c.next().unwrap().filter(|f| f.kind == 0) {
            got += f.payload.len();
        }
    }
    let after_5s = rss(veil.pid());
    note(format!(
        "{label}: received {got} bytes of body, then stopped"
    ));
    assert!(got <= MIB, "{got}");
    Growth {
        before,
        at_headers,
        after_5s,
    }
    .check(label);
}

#[test]
fn b893_h2_tls_single_request_for_large_file_keeps_memory_bounded() {
    h2_memory("h2(tls) single 300MiB", true);
}

#[test]
fn b893_h2c_single_request_for_large_file_keeps_memory_bounded() {
    h2_memory("h2c single 300MiB", false);
}

// ===================== 2. 枠を持たれた時のほかのクライアント =====================

/// A の側で数えたもの
#[derive(Default)]
struct Holder {
    /// 応答が来たストリーム（HTTP/2 のみ）
    ok_headers: AtomicUsize,
    resets: AtomicUsize,
    /// 最初にリセットを受けた時刻（A が求めてからのミリ秒。0 は無し）
    first_reset_ms: AtomicU64,
    closed_ms: AtomicU64,
    stop: AtomicBool,
}

impl Holder {
    fn reset(&self, since: Instant) {
        self.resets.fetch_add(1, Ordering::SeqCst);
        let _ = self.first_reset_ms.compare_exchange(
            0,
            since.elapsed().as_millis() as u64,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

/// B の 1 本を `WATCH` の間、200 になるまで 1 秒おきに求め、結果と veil のログの数字を出して「最初から 200」を確かめる
fn poll_b(
    label: &str,
    proto: Proto,
    ports: Ports,
    veil: &VeilProcess,
    holder: &Holder,
    since: Instant,
) {
    let mut statuses: Vec<(u64, u16)> = Vec::new();
    let mut ok_at = None;
    while since.elapsed() < WATCH {
        let round = Instant::now();
        let status = match try_fetch(proto, ports, "/file/four.bin") {
            Ok(r) => {
                if r.status == 200 {
                    assert_eq!(r.body.len(), 4 * MIB);
                }
                r.status
            }
            Err(e) => {
                note(format!("{label}: B failed: {e}"));
                0
            }
        };
        statuses.push((since.elapsed().as_secs(), status));
        if status == 200 {
            ok_at = Some(since.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_secs(1).saturating_sub(round.elapsed()));
    }
    let log = veil.log();
    let count = |s: &str| log.matches(s).count();
    let refused = statuses.iter().filter(|s| s.1 == 503).count();
    let held = match ok_at {
        Some(t) => format!("B got 200 after {:.1} s", t.as_secs_f64()),
        None => format!("still no 200 after {} s", WATCH.as_secs()),
    };
    note(format!(
        "{label}: {held}; polls={} 503={refused} first={:?} last={:?}; A: ok_headers={} resets={} first_reset_ms={} closed_ms={}; veil log: h2_send_stall={} h3_send_stall={}",
        statuses.len(),
        statuses.first(),
        statuses.last(),
        holder.ok_headers.load(Ordering::SeqCst),
        holder.resets.load(Ordering::SeqCst),
        holder.first_reset_ms.load(Ordering::SeqCst),
        holder.closed_ms.load(Ordering::SeqCst),
        count("[HTTP/2] Response stalled by flow control"),
        count("[HTTP/3] Response stalled by flow control"),
    ));
    assert!(
        statuses.iter().all(|s| s.1 == 200),
        "{label}: another client was refused while A held the responses: {held}, {refused} x 503"
    );
}

/// HTTP/2 の A: 64 本を求める。`trickle` なら 1 秒に 1 回、接続の窓だけを 1 KiB 返す
fn h2_hold(ports: Ports, trickle: bool, holder: &Holder, since: Instant) {
    // ストリームの窓は 1 MiB、接続の窓は既定の 65535 のまま
    let mut c = h2_open(ports, true, MIB as u32, 65535);
    for i in 0..HELD as u32 {
        c.get(1 + 2 * i, "/file/four.bin");
    }
    let mut last = Instant::now();
    while !holder.stop.load(Ordering::SeqCst) {
        match c.next() {
            Ok(Some(f)) => match f.kind {
                1 => {
                    if c.status(&f.payload) == 200 {
                        holder.ok_headers.fetch_add(1, Ordering::SeqCst);
                    }
                }
                3 => holder.reset(since),
                7 => break,
                _ => {}
            },
            Ok(None) => {}
            Err(_) => break,
        }
        if trickle && last.elapsed() >= Duration::from_secs(1) {
            last = Instant::now();
            let mut out = Vec::new();
            frame(&mut out, 8, 0, 0, &1024u32.to_be_bytes());
            c.send(&out);
        }
    }
    if !holder.stop.load(Ordering::SeqCst) {
        holder
            .closed_ms
            .store(since.elapsed().as_millis() as u64, Ordering::SeqCst);
    }
}

/// `hold` を別のスレッドで走らせ、`ready` を待ってから B を求め続ける
fn scenario(
    label: &str,
    proto: Proto,
    hold: impl FnOnce(Ports, &Holder, Instant) + Send + 'static,
    ready: impl Fn(&Holder, Duration) -> bool,
) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let holder = Arc::new(Holder::default());
    let since = Instant::now();
    let a = {
        let holder = holder.clone();
        std::thread::spawn(move || hold(ports, &holder, since))
    };
    while !ready(&holder, since.elapsed()) {
        assert!(
            since.elapsed() < Duration::from_secs(30) && !a.is_finished(),
            "A did not get ready\n{}",
            veil.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let before = rss(veil.pid());
    note(format!(
        "{label}: A is holding, VmRSS={:.1} MiB",
        before.0 as f64 / MIB as f64
    ));
    // B の失敗は A を止めてから伝える
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll_b(label, proto, ports, &veil, &holder, since)
    }));
    holder.stop.store(true, Ordering::SeqCst);
    let joined = a.join();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    joined.unwrap();
}

fn h2_scenario(label: &str, trickle: bool) {
    scenario(
        label,
        Proto::H2Tls,
        move |ports, holder, since| h2_hold(ports, trickle, holder, since),
        |holder, _| holder.ok_headers.load(Ordering::SeqCst) == HELD,
    );
}

#[test]
fn b893_h2_non_reading_client_does_not_block_other_clients() {
    h2_scenario("h2 A=no-read", false);
}

#[test]
fn b893_h2_slow_reading_client_does_not_block_other_clients() {
    h2_scenario("h2 A=1KiB/s connection window", true);
}

// ===================== 緑の守り =====================

/// 本体のキャッシュに入る大きさ（1 MiB）は、枠が埋まっていても配る
#[cfg(feature = "cache")]
#[test]
fn b893_cacheable_file_is_served_while_budget_is_held() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let holder = Arc::new(Holder::default());
    let since = Instant::now();
    let a = {
        let holder = holder.clone();
        std::thread::spawn(move || h2_hold(ports, false, &holder, since))
    };
    while holder.ok_headers.load(Ordering::SeqCst) < HELD {
        assert!(since.elapsed() < Duration::from_secs(20), "{}", veil.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut protos = vec![Proto::H2Tls, Proto::H2c];
    if cfg!(feature = "http3") {
        protos.push(Proto::H3);
    }
    for proto in protos {
        let r = try_fetch(proto, ports, "/file/one.bin");
        let got = r.as_ref().map(|r| (r.status, r.body.len()));
        holder.stop.store(got != Ok((200, MIB)), Ordering::SeqCst);
        assert_eq!(got, Ok((200, MIB)), "{proto:?}\n{}", veil.log());
    }
    holder.stop.store(true, Ordering::SeqCst);
    a.join().unwrap();
}

// ===================== 3. HTTP/3 =====================

#[cfg(feature = "http3")]
mod h3_cases {
    use super::*;
    use bytes::Bytes;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn transport(stream_window: u32, conn_window: u32) -> quinn::TransportConfig {
        let mut t = quinn::TransportConfig::default();
        t.stream_receive_window(stream_window.into());
        t.receive_window(conn_window.into());
        t.keep_alive_interval(Some(Duration::from_secs(5)));
        t
    }

    #[test]
    #[ignore = "F-408 の第 2 段（HTTP/3）で緑にする"]
    fn b893_h3_single_request_for_large_file_keeps_memory_bounded() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let (veil, ports) = spawn_server(dir.path());
        let pid = veil.pid();
        let growth = runtime().block_on(async {
            let run = async {
                let (_endpoint, mut send) =
                    h3_connect_with(ports.tls, transport(MIB as u32, MIB as u32))
                        .await
                        .unwrap();
                tokio::time::sleep(Duration::from_millis(500)).await;
                let before = rss(pid);
                let req = h3_request(ports.tls, "GET", "/file/huge.bin", &[]);
                let mut stream = send.send_request(req).await.unwrap();
                stream.finish().await.unwrap();
                let resp = stream.recv_response().await.unwrap();
                assert_eq!(resp.status().as_u16(), 200);
                let at_headers = rss(pid);
                // 本文は読まない（QUIC の受信の窓 1 MiB まで届いて止まる）
                tokio::time::sleep(Duration::from_secs(5)).await;
                Growth {
                    before,
                    at_headers,
                    after_5s: rss(pid),
                }
            };
            tokio::time::timeout(Duration::from_secs(60), run)
                .await
                .expect("timed out")
        });
        growth.check("h3 single 300MiB");
    }

    /// `:method: GET`・`:scheme: https`・`:authority`・`:path` の HEADERS フレーム（QPACK は静的テーブルだけ）
    fn headers_frame(port: u16, path: &str) -> Vec<u8> {
        let authority = format!("localhost:{port}");
        let mut block = vec![0x00, 0x00, 0xd1, 0xd7, 0x50, authority.len() as u8];
        block.extend_from_slice(authority.as_bytes());
        block.extend_from_slice(&[0x51, path.len() as u8]);
        block.extend_from_slice(path.as_bytes());
        assert!(block.len() < 64);
        let mut out = vec![0x01, block.len() as u8];
        out.extend_from_slice(&block);
        out
    }

    /// HTTP/3 の A: 64 本を求める（h3 の層を通さず、ストリームを直に読む）。`trickle` なら 1 秒に 1 回だけ 8 KiB
    /// 以上を読む
    fn h3_hold(ports: Ports, trickle: bool, holder: &Holder, since: Instant) {
        runtime().block_on(async {
            // 接続の窓は 64 KiB
            let (_endpoint, conn, _send) =
                h3_connect_raw(ports.tls, transport(MIB as u32, 64 * 1024))
                    .await
                    .unwrap();
            let mut streams = Vec::new();
            for _ in 0..HELD {
                let (mut tx, rx) = conn.open_bi().await.unwrap();
                tx.write_chunk(Bytes::from(headers_frame(ports.tls, "/file/four.bin")))
                    .await
                    .unwrap();
                tx.finish().unwrap();
                streams.push((rx, false));
            }
            holder.ok_headers.store(HELD, Ordering::SeqCst);
            let mut buf = vec![0u8; 16 * 1024];
            while !holder.stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Some(e) = conn.close_reason() {
                    note(format!("h3 A: connection closed: {e}"));
                    holder
                        .closed_ms
                        .store(since.elapsed().as_millis() as u64, Ordering::SeqCst);
                    return;
                }
                if !trickle {
                    continue;
                }
                let mut read = 0usize;
                for (rx, done) in streams.iter_mut() {
                    if read >= 8 * 1024 || holder.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if *done {
                        continue;
                    }
                    match tokio::time::timeout(Duration::from_millis(5), rx.read(&mut buf)).await {
                        Ok(Ok(Some(n))) => read += n,
                        Ok(Ok(None)) => *done = true,
                        Ok(Err(_)) => {
                            *done = true;
                            holder.reset(since);
                        }
                        Err(_) => {}
                    }
                }
            }
        });
    }

    fn h3_scenario(label: &str, trickle: bool) {
        scenario(
            label,
            Proto::H3,
            move |ports, holder, since| h3_hold(ports, trickle, holder, since),
            // 応答の見出しは接続の窓を待つので、求めてから 3 秒を待つ
            |holder, elapsed| {
                holder.ok_headers.load(Ordering::SeqCst) == HELD
                    && elapsed >= Duration::from_secs(3)
            },
        );
    }

    #[test]
    #[ignore = "F-408 の第 2 段（HTTP/3）で緑にする"]
    fn b893_h3_non_reading_client_does_not_block_other_clients() {
        h3_scenario("h3 A=no-read", false);
    }

    #[test]
    #[ignore = "F-408 の第 2 段（HTTP/3）で緑にする"]
    fn b893_h3_slow_reading_client_does_not_block_other_clients() {
        h3_scenario("h3 A=read 8KiB/s", true);
    }
}
