//! B-863: HTTP/2 の静的ファイル（File ルート・ユーザー空間の TLS）を 1 本の接続で多数同時に求めても、応答は止まらない。
//!
//! クライアントはサーバの SETTINGS を読み、受けた DATA の分の WINDOW_UPDATE を接続とストリームの両方へ返し、
//! 全部のストリームが END_STREAM か RST_STREAM で終わるまでフレームを数える。コンテンツキャッシュに入らない大きさの
//! ファイルは、丸ごと読む量の上限（256 MiB。4 MiB なら 64 本）を超えた分が 503 になる（止まらない）。

use super::standalone::parity::*;
use super::standalone::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use veil::http2::hpack::HpackDecoder;

const MIB: usize = 1024 * 1024;
/// 求める本数
const TOTAL: usize = 200;
/// これだけ何も届かなければ「止まった」（veil のアイドルの切断 60 秒より短く、遅いランナーより十分に長い）
const STALL: Duration = Duration::from_secs(30);

fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 受けた暗号文のバイト数を数えるソケット
struct Counting(TcpStream, u64);

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1 += n as u64;
        Ok(n)
    }
}

impl Write for Counting {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, Counting>;

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

fn read_frame(s: &mut Tls) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
    let mut h = [0u8; 9];
    s.read_exact(&mut h)?;
    let mut payload = vec![0u8; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
    s.read_exact(&mut payload)?;
    let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
    Ok((h[3], h[4], stream, payload))
}

fn connect_h2(port: u16) -> Tls {
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls), name).unwrap();
    let sock = connect_local(port, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(STALL)).unwrap();
    sock.set_write_timeout(Some(STALL)).unwrap();
    sock.set_nodelay(true).unwrap();
    rustls::StreamOwned::new(conn, Counting(sock, 0))
}

/// クライアントの形
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// 広告された `MAX_CONCURRENT_STREAMS` まで開き、終わった分だけ次を開く
    Honour,
    /// 全部を一度に開く
    AllAtOnce,
    /// B-816 の試験の形: ウィンドウを最大にし、全部を一度に開き、WINDOW_UPDATE を返さない
    HugeWindow,
}

/// 受けたものの数
#[derive(Default, Debug)]
struct Seen {
    advertised_streams: u32,
    /// `:status` ごとのストリームの数
    status: BTreeMap<u16, usize>,
    /// RST_STREAM の誤りコードごとの数
    rst: BTreeMap<u32, usize>,
    /// RST_STREAM で終わったストリームの数（1 本に RST_STREAM が 2 個届いても 1 と数える）
    reset_streams: usize,
    /// (誤りコード, last-stream-id)
    goaway: Option<(u32, u32)>,
    frames: BTreeMap<u8, usize>,
    opened: usize,
    finished: usize,
    data_bytes: usize,
    /// 返した WINDOW_UPDATE の合計（接続, ストリーム）と回数
    returned: (u64, u64, usize),
    /// 最後に受けた (種類, フラグ, ストリーム, 長さ)
    last: (u8, u8, u32, usize),
}

/// `path`（長さ `size`）を `TOTAL` 本求め、全部のストリームが終わるまで読む
fn run(tls: &mut Tls, veil: &VeilProcess, client: Client, path: &str, size: usize) -> Seen {
    let max = i32::MAX as u32;
    let (stream_window, conn_window) = if client == Client::HugeWindow {
        (max, max)
    } else {
        (MIB as u32, 16 * MIB as u32)
    };
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    let mut settings = vec![0, 4];
    settings.extend_from_slice(&stream_window.to_be_bytes());
    frame(&mut hello, 4, 0, 0, &settings);
    frame(&mut hello, 8, 0, 0, &(conn_window - 65535).to_be_bytes());
    tls.write_all(&hello).unwrap();

    let mut seen = Seen::default();
    // サーバの SETTINGS を読んでから開く
    loop {
        let (kind, flags, _, payload) = read_frame(tls).unwrap();
        if kind == 4 && flags & 1 == 0 {
            seen.advertised_streams = payload
                .as_chunks::<6>()
                .0
                .iter()
                .find(|c| c[..2] == [0, 3])
                .map(|c| u32::from_be_bytes([c[2], c[3], c[4], c[5]]))
                .unwrap_or(u32::MAX);
            break;
        }
    }
    let mut ack = Vec::new();
    frame(&mut ack, 4, 1, 0, b"");
    tls.write_all(&ack).unwrap();
    let limit = match client {
        Client::Honour => seen.advertised_streams as usize,
        Client::AllAtOnce | Client::HugeWindow => TOTAL,
    };

    let mut hpack = HpackDecoder::new(4096);
    // ストリーム → (ステータス, 受けた本文の長さ)
    let mut open: BTreeMap<u32, (u16, usize)> = BTreeMap::new();
    let mut next = 1u32;
    let mut out = Vec::new();
    let mut last_at = Instant::now();
    while seen.finished < TOTAL {
        while seen.opened < TOTAL && open.len() < limit {
            // HPACK: `:method: GET`・`:scheme: https`・`:path`・`:authority: localhost`
            let mut block = vec![0x82, 0x87, 0x04, path.len() as u8];
            block.extend_from_slice(path.as_bytes());
            block.extend_from_slice(b"\x01\x09localhost");
            frame(&mut out, 1, 0x5, next, &block);
            open.insert(next, (0, 0));
            next += 2;
            seen.opened += 1;
        }
        if !out.is_empty() {
            tls.write_all(&out).unwrap();
            out.clear();
        }
        let (kind, flags, stream, payload) = read_frame(tls).unwrap_or_else(|e| {
            panic!(
                "stalled or closed ({e}) after {:?} of silence; open={} cipher_bytes={} {seen:?}\n{}",
                last_at.elapsed(),
                open.len(),
                tls.sock.1,
                veil.log()
            )
        });
        last_at = Instant::now();
        seen.last = (kind, flags, stream, payload.len());
        *seen.frames.entry(kind).or_default() += 1;
        let mut ended = false;
        match kind {
            0 => {
                seen.data_bytes += payload.len();
                if let Some(s) = open.get_mut(&stream) {
                    s.1 += payload.len();
                }
                ended = flags & 1 != 0;
                if client != Client::HugeWindow && !payload.is_empty() {
                    let inc = (payload.len() as u32).to_be_bytes();
                    frame(&mut out, 8, 0, 0, &inc);
                    seen.returned.0 += payload.len() as u64;
                    if !ended {
                        frame(&mut out, 8, 0, stream, &inc);
                        seen.returned.1 += payload.len() as u64;
                    }
                    seen.returned.2 += 1;
                }
            }
            1 => {
                assert_eq!(flags & 0x2c, 0x4, "unexpected HEADERS flags {flags:#x}");
                let status = hpack
                    .decode(&payload)
                    .unwrap()
                    .iter()
                    .find(|h| h.name.as_ref() == b":status")
                    .and_then(|h| std::str::from_utf8(&h.value).ok()?.parse().ok())
                    .unwrap();
                *seen.status.entry(status).or_default() += 1;
                open.get_mut(&stream).unwrap().0 = status;
                ended = flags & 1 != 0;
            }
            3 => {
                let code = u32::from_be_bytes(payload[..4].try_into().unwrap());
                *seen.rst.entry(code).or_default() += 1;
                if open.remove(&stream).is_some() {
                    seen.reset_streams += 1;
                    seen.finished += 1;
                }
            }
            4 if flags & 1 == 0 => frame(&mut out, 4, 1, 0, b""),
            6 if flags & 1 == 0 => frame(&mut out, 6, 1, 0, &payload),
            7 => {
                seen.goaway = Some((
                    u32::from_be_bytes(payload[4..8].try_into().unwrap()),
                    u32::from_be_bytes(payload[..4].try_into().unwrap()),
                ));
                panic!(
                    "GOAWAY with {} streams open: {seen:?}\n{}",
                    open.len(),
                    veil.log()
                );
            }
            _ => {}
        }
        if ended {
            let (status, got) = open.remove(&stream).unwrap();
            if status == 200 {
                assert_eq!(got, size, "short body on stream {stream}: {seen:?}");
            }
            seen.finished += 1;
        }
    }
    if !out.is_empty() {
        tls.write_all(&out).unwrap();
    }
    seen
}

fn spawn_server(dir: &std::path::Path, max_streams: Option<u32>) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("one.bin"), vec![b'a'; MIB]).unwrap();
    std::fs::write(www.join("four.bin"), vec![b'f'; 4 * MIB]).unwrap();
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    if let Some(n) = max_streams {
        config.push_str(&format!("\n[http2]\nmax_concurrent_streams = {n}\n"));
    }
    config.push_str(&format!(
        r#"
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

fn report(label: &str, seen: &Seen, cipher: u64, took: Duration) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "B863 {label} [{}]: took {took:?} cipher_bytes={cipher} {seen:?}",
        if cfg!(feature = "epoll") {
            "epoll"
        } else {
            "default backend"
        },
    );
}

fn scenario(
    label: &str,
    max_streams: Option<u32>,
    client: Client,
    path: &str,
    size: usize,
) -> Seen {
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path(), max_streams);
    let mut tls = connect_h2(ports.tls);
    let start = Instant::now();
    let seen = run(&mut tls, &veil, client, path, size);
    report(label, &seen, tls.sock.1, start.elapsed());
    assert_eq!(seen.finished, TOTAL);
    seen
}

fn count(m: &BTreeMap<u16, usize>, k: u16) -> usize {
    m.get(&k).copied().unwrap_or(0)
}

/// 上限を守るクライアント（上限 100）: 全部のストリームが応答で終わる
#[test]
fn b863_h2_honouring_the_stream_limit_finishes_all_4mib_requests() {
    let _serial = serial();
    let seen = scenario(
        "honour/100/4MiB",
        Some(100),
        Client::Honour,
        "/file/four.bin",
        4 * MIB,
    );
    assert!(seen.rst.is_empty(), "{seen:?}");
    assert_eq!(
        count(&seen.status, 200) + count(&seen.status, 503),
        TOTAL,
        "{seen:?}"
    );
    assert!(count(&seen.status, 200) >= 64, "{seen:?}");
}

/// 上限を守らないクライアント（上限 100）: 超えた分は REFUSED_STREAM で断られる
#[test]
fn b863_h2_streams_over_the_limit_are_refused() {
    let _serial = serial();
    let seen = scenario(
        "all-at-once/100/4MiB",
        Some(100),
        Client::AllAtOnce,
        "/file/four.bin",
        4 * MIB,
    );
    assert_eq!(seen.advertised_streams, 100, "{seen:?}");
    let over = TOTAL - 100;
    assert_eq!(seen.reset_streams, over, "{seen:?}");
    assert_eq!(
        seen.rst.keys().copied().collect::<Vec<_>>(),
        [7],
        "{seen:?}"
    );
}

/// 上限が 200 本を超える設定で一度に開く: 64 本が 200、残りは 503（丸ごと読む量の上限）
#[test]
fn b863_h2_requests_over_the_read_budget_get_503_not_a_stall() {
    let _serial = serial();
    let seen = scenario(
        "all-at-once/512/4MiB",
        Some(512),
        Client::AllAtOnce,
        "/file/four.bin",
        4 * MIB,
    );
    assert!(seen.rst.is_empty(), "{seen:?}");
    assert_eq!(count(&seen.status, 200), 64, "{seen:?}");
    assert_eq!(count(&seen.status, 503), TOTAL - 64, "{seen:?}");
}

/// コンテンツキャッシュに入る大きさ（1 MiB）は読む量の上限に数えない
#[test]
fn b863_h2_cacheable_1mib_files_are_all_served() {
    let _serial = serial();
    let seen = scenario(
        "all-at-once/512/1MiB",
        Some(512),
        Client::AllAtOnce,
        "/file/one.bin",
        MIB,
    );
    assert_eq!(count(&seen.status, 200), TOTAL, "{seen:?}");
}

/// B-816 の試験の形: 全部のストリームが終わった後の接続は、アイドルの期限（60 秒）で GOAWAY(NO_ERROR) を受けて閉じる
#[test]
fn b863_h2_finished_connection_is_closed_with_goaway_after_idle_timeout() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path(), Some(512));
    let mut tls = connect_h2(ports.tls);
    let start = Instant::now();
    let seen = run(
        &mut tls,
        &veil,
        Client::HugeWindow,
        "/file/four.bin",
        4 * MIB,
    );
    let all_ended = Instant::now();
    report("huge-window/512/4MiB", &seen, tls.sock.1, start.elapsed());
    tls.sock
        .0
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let mut goaway = None;
    loop {
        match read_frame(&mut tls) {
            Ok((7, _, _, payload)) => {
                goaway = Some(u32::from_be_bytes(payload[4..8].try_into().unwrap()));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let idle = all_ended.elapsed();
    let _ = writeln!(
        std::io::stderr().lock(),
        "B863 idle close: after {idle:?} goaway={goaway:?} cipher_bytes={}",
        tls.sock.1
    );
    assert_eq!(goaway, Some(0), "{}", veil.log());
    assert!(idle >= Duration::from_secs(50), "closed after {idle:?}");
}
