//! B-893: HTTP/2・HTTP/3 の静的配信は、本体のキャッシュに入らない大きさのファイルを丸ごとメモリへ読んでいた。
//!
//! 再現と数字（直しは F-408 = 塊で読んで送る）。`assert!` は直した後の上限。
//!
//! - 1 つの要求でのメモリの増え: 300 MiB の疎なファイルを 1 本求め、最初の 1 MiB だけ受けて窓を返さない。
//! - 枠（256 MiB）を持たれた時のほかのクライアント: A が 4 MiB を 64 本求めて読まない（または 1 秒に 1 回だけ少し
//!   窓を返す）間、B が 4 MiB を 1 本ずつ求める。

use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 1 つの要求でのメモリの増えの上限（F-408 の後）
const RSS_GROWTH_LIMIT: u64 = 16 * MIB as u64;
/// 1 つの要求で求めるファイルの大きさ
const HUGE: u64 = 300 * MIB as u64;
/// A が持つ本数（4 MiB × 64 = 256 MiB）
const HELD: usize = 64;
/// 丸ごと読む一番大きいファイル（B-932）
const BAND: usize = 256 * 1024;
/// 帯の大きさの応答を 275 MiB 抱えられた時の、メモリの増えの上限（B-932）。枠は `threads = 1` の 3 つのワーカー（TLS・平文・
/// HTTP/3）で分けて 85 MiB ずつ。分けなければ 1 つのワーカーが 256 MiB まで抱える
const BAND_GROWTH_LIMIT: u64 = 200 * MIB as u64;
/// B を求め続ける上限
const WATCH: Duration = Duration::from_secs(120);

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
        ("huge.txt", HUGE),
        ("four.bin", 4 * MIB as u64),
        ("one.bin", MIB as u64),
        ("band.bin", BAND as u64),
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
[[route]]
[route.conditions]
path = "/nocache/*"
[route.action]
type = "File"
path = "{www}"
[route.static_file_cache]
enabled = false
[[route]]
[route.conditions]
path = "/never/*"
[route.action]
type = "File"
path = "{www}"
[route.static_file_cache]
enabled = true
max_file_size_bytes = 1073741824
[[route]]
[route.conditions]
path = "/full/*"
[route.action]
type = "File"
path = "{www}"
[route.open_file_cache]
enabled = true
[route.static_file_cache]
enabled = true
max_total_bytes = 1048576
[[route]]
[route.conditions]
path = "/gz/*"
[route.action]
type = "File"
path = "{www}"
[route.compression]
enabled = true
"#,
        www = tp(&www),
    ));
    (spawn_config(dir, ports, &config), ports)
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

/// `path` を 1 本求め、最初の 1 MiB だけ受けて窓を返さない。`extra` は要求に足す HPACK の表現
fn h2_memory(label: &str, tls: bool, path: &str, extra: &[u8]) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let mut c = h2_open(ports, tls, MIB as u32, MIB as u32);
    let settle = Instant::now() + Duration::from_millis(500);
    while Instant::now() < settle {
        c.next().unwrap();
    }
    let before = rss(veil.pid());
    c.get_with(1, path, extra);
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
    h2_memory("h2(tls) single 300MiB", true, "/file/huge.bin", b"");
}

#[test]
fn b893_h2c_single_request_for_large_file_keeps_memory_bounded() {
    h2_memory("h2c single 300MiB", false, "/file/huge.bin", b"");
}

/// F-408: `max_file_size_bytes`（1 GiB）には収まるが、キャッシュの合計の上限（既定の 64 MiB）より大きいファイルは、キャッシュに
/// 入ることがない。要求ごとに丸ごと読まない
#[test]
fn b893_h2_file_the_cache_can_never_hold_keeps_memory_bounded() {
    h2_memory("h2(tls) never cached", true, "/never/huge.bin", b"");
}

/// F-408: 圧縮の対象の型でも、大きいファイルは丸ごと読まない（圧縮せずに塊で送る）
#[cfg(feature = "compression")]
#[test]
fn b893_h2_compressible_large_file_keeps_memory_bounded() {
    // 静的テーブルの 16 番 = `accept-encoding: gzip, deflate`
    h2_memory("h2(tls) compressible", true, "/gz/huge.txt", b"\x90");
}

/// `b893_h2_file_the_cache_can_never_hold_keeps_memory_bounded` の HTTP/1.1（ユーザー空間の TLS。本体のキャッシュを使う道）
#[test]
fn b893_h1_file_the_cache_can_never_hold_keeps_memory_bounded() {
    use std::io::{Read, Write};
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let sock = connect_local(ports.tls, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn =
        rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
    let mut c = rustls::StreamOwned::new(conn, sock);
    while c.conn.is_handshaking() {
        c.conn.complete_io(&mut c.sock).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let before = rss(veil.pid());
    c.write_all(b"GET /never/huge.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut head = vec![0u8; 12];
    c.read_exact(&mut head).unwrap();
    assert_eq!(&head, b"HTTP/1.1 200", "{}", veil.log());
    let at_headers = rss(veil.pid());
    // 本文は読まない
    std::thread::sleep(Duration::from_secs(5));
    Growth {
        before,
        at_headers,
        after_5s: rss(veil.pid()),
    }
    .check("h1(tls) never cached");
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

/// B-932: 丸ごと読む大きさ（256 KiB）の応答を、枠（256 MiB）の分より多く抱えて読まないクライアントが居ても、別の接続の
/// 同じ大きさ・大きいファイルは 503 にならずに届く（枠が尽きたら塊で送る）
#[test]
fn b893_b932_held_midsize_responses_do_not_block_other_clients() {
    /// 5 接続 × 220 本 × 256 KiB = 275 MiB
    const CONNS: usize = 5;
    const STREAMS: usize = 220;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    let before = rss(veil.pid()).0;
    // ストリームの窓は 1 MiB、接続の窓は既定の 65535 のまま（どの応答も途中で止まる）
    let mut held: Vec<_> = (0..CONNS)
        .map(|_| h2_open(ports, true, MIB as u32, 65535))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(25);
    for c in &mut held {
        for i in 0..STREAMS as u32 {
            c.get(1 + 2 * i, "/nocache/band.bin");
        }
        let mut heads = 0;
        while heads < STREAMS {
            assert!(Instant::now() < deadline, "{heads} heads\n{}", veil.log());
            let Some(f) = c.next().unwrap() else { continue };
            match f.kind {
                1 => {
                    assert_eq!(c.status(&f.payload), 200, "{}", veil.log());
                    heads += 1;
                }
                3 => panic!("reset\n{}", veil.log()),
                _ => {}
            }
        }
    }
    let growth = rss(veil.pid()).0.saturating_sub(before);
    note(format!(
        "B-932 {} held responses of 256 KiB: VmRSS before={:.1} growth={:.1} MiB",
        CONNS * STREAMS,
        before as f64 / MIB as f64,
        growth as f64 / MIB as f64
    ));
    assert!(
        growth <= BAND_GROWTH_LIMIT,
        "held 256 KiB responses grew VmRSS by {growth} bytes (limit {BAND_GROWTH_LIMIT})"
    );
    fetch_midsize_and_large(ports, &veil);
}

/// 帯の大きさ・大きいファイルが、どのプロトコルでも 503 にならずに届く
fn fetch_midsize_and_large(ports: Ports, veil: &VeilProcess) {
    let mut protos = vec![Proto::H2Tls, Proto::H2c];
    if cfg!(feature = "http3") {
        protos.push(Proto::H3);
    }
    for proto in protos {
        for (name, len) in [("band.bin", BAND), ("four.bin", 4 * MIB)] {
            let r = try_fetch(proto, ports, &format!("/nocache/{name}"));
            let got = r.as_ref().map(|r| (r.status, r.body.len()));
            assert_eq!(got, Ok((200, len)), "{proto:?} {name}\n{}", veil.log());
        }
    }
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
    fn b893_h3_single_request_for_large_file_keeps_memory_bounded() {
        h3_memory("h3 single 300MiB", "/file/huge.bin", &[]);
    }

    /// HTTP/2 と同じ（キャッシュの合計の上限より大きいファイル）
    #[test]
    fn b893_h3_file_the_cache_can_never_hold_keeps_memory_bounded() {
        h3_memory("h3 never cached", "/never/huge.bin", &[]);
    }

    /// HTTP/2 と同じ（圧縮の対象の型）
    #[cfg(feature = "compression")]
    #[test]
    fn b893_h3_compressible_large_file_keeps_memory_bounded() {
        let ae = [("accept-encoding", "gzip")];
        h3_memory("h3 compressible", "/gz/huge.txt", &ae);
    }

    fn h3_memory(label: &str, path: &str, headers: &[(&str, &str)]) {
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
                let req = h3_request(ports.tls, "GET", path, headers);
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
        growth.check(label);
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

    /// B-932: HTTP/3 でも、丸ごと読む大きさ（256 KiB）の応答を抱えて少しずつしか読まないクライアントが持てるのは、ワーカーの
    /// 枠（HTTP/3 のワーカーも本数に数えて 85 MiB。数えなければ 128 MiB）まで。別の接続の応答は届く
    #[test]
    fn b893_h3_held_midsize_responses_do_not_block_other_clients() {
        /// 10 接続 × 90 本 × 256 KiB = 225 MiB
        const CONNS: usize = 10;
        const STREAMS: usize = 90;
        const GROWTH_LIMIT: u64 = 120 * MIB as u64;
        /// 丸ごと読む道を通って本当に抱えたとみなす増え
        const HELD_GROWTH: u64 = 60 * MIB as u64;
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let (veil, ports) = spawn_server(dir.path());
        let before = rss(veil.pid()).0;
        // 試験が `/proc`・ほかのクライアントを見ている間も ACK を返す
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut held = rt.block_on(async {
            let mut held = Vec::new();
            for _ in 0..CONNS {
                let (endpoint, conn, send) =
                    h3_connect_raw(ports.tls, transport(MIB as u32, 64 * 1024))
                        .await
                        .unwrap();
                let mut streams = Vec::new();
                for _ in 0..STREAMS {
                    let (mut tx, rx) = conn.open_bi().await.unwrap();
                    tx.write_chunk(Bytes::from(headers_frame(ports.tls, "/nocache/band.bin")))
                        .await
                        .unwrap();
                    tx.finish().unwrap();
                    streams.push(rx);
                }
                held.push((endpoint, conn, send, streams));
            }
            held
        });
        // 少しずつ読む（どの接続も先頭の 1 本から 4 KiB ずつ）。抱えるのを待ってから、もう 4 秒の間、上限を見る
        let since = Instant::now();
        let mut held_at = None;
        let (mut peak, mut got) = (0u64, 0);
        while held_at.is_none_or(|at: Instant| at.elapsed() < Duration::from_secs(4)) {
            if held_at.is_none() && peak.saturating_sub(before) >= HELD_GROWTH {
                held_at = Some(Instant::now());
            }
            assert!(
                held_at.is_some() || since.elapsed() < Duration::from_secs(60),
                "only {} bytes are held\n{}",
                peak.saturating_sub(before),
                veil.log()
            );
            rt.block_on(async {
                for (_, _, _, streams) in &mut held {
                    let mut buf = [0u8; 4096];
                    let read = streams[0].read(&mut buf);
                    if let Ok(Ok(Some(n))) =
                        tokio::time::timeout(Duration::from_millis(20), read).await
                    {
                        got += n;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
            peak = peak.max(rss(veil.pid()).0);
        }
        let growth = peak.saturating_sub(before);
        note(format!(
            "B-932 h3 {} held responses of 256 KiB: VmRSS before={:.1} growth={:.1} MiB, read {got} bytes",
            CONNS * STREAMS,
            before as f64 / MIB as f64,
            growth as f64 / MIB as f64
        ));
        assert!(got > 0, "nothing arrived\n{}", veil.log());
        assert!(
            growth <= GROWTH_LIMIT,
            "held 256 KiB responses grew VmRSS by {growth} bytes (limit {GROWTH_LIMIT})"
        );
        fetch_midsize_and_large(ports, &veil);
        for (_, conn, _, _) in &held {
            assert!(conn.close_reason().is_none(), "{:?}", conn.close_reason());
        }
    }

    #[test]
    fn b893_h3_non_reading_client_does_not_block_other_clients() {
        h3_scenario("h3 A=no-read", false);
    }

    #[test]
    fn b893_h3_slow_reading_client_does_not_block_other_clients() {
        h3_scenario("h3 A=read 8KiB/s", true);
    }
}

/// 測るだけ: 本体のキャッシュに入る大きさの応答を、読まないクライアントが抱えた時の増え
fn probe_hold(label: &str, path: &str, first: Option<&str>) {
    const CONNS: usize = 2;
    const STREAMS: usize = 200;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path());
    if let Some(p) = first {
        let r = try_fetch(Proto::H2Tls, ports, p).unwrap();
        assert_eq!(r.status, 200);
    }
    let before = rss(veil.pid()).0;
    let mut held: Vec<_> = (0..CONNS)
        .map(|_| h2_open(ports, true, 2 * MIB as u32, 65535))
        .collect();
    for c in &mut held {
        for i in 0..STREAMS as u32 {
            c.get(1 + 2 * i, path);
        }
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut heads = 0;
        while heads < STREAMS {
            assert!(Instant::now() < deadline, "{heads} heads");
            let Some(f) = c.next().unwrap() else { continue };
            if f.kind == 1 {
                assert_eq!(c.status(&f.payload), 200);
                heads += 1;
            }
        }
    }
    let growth = rss(veil.pid()).0.saturating_sub(before) / MIB as u64;
    note(format!(
        "PROBE {label}: 400 held 1 MiB responses grew VmRSS by {growth} MiB"
    ));
    assert!(growth < 100, "PROBE {label}: {growth} MiB");
}

#[test]
fn probe_hold_cacheable_without_open_file_cache() {
    probe_hold("no open_file_cache", "/file/one.bin", None);
}

#[test]
fn probe_hold_cacheable_with_a_full_cache() {
    probe_hold("full cache", "/full/one.bin", Some("/full/band.bin"));
}
