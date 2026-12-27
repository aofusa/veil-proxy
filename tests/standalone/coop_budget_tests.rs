//! B-816: ユーザー空間の TLS の HTTP/2 で、相手が途切れずに送る間、同じワーカーのほかの接続が進むこと。
//!
//! 接続 A に大量のレコード・フレームを届け（送る側は veil の受信より速い）、その間、同じリスナーの別の接続 B
//! （HTTP/1.1 の小さな GET）の 1 本ごとの所要時間を測る。ワーカーはリスナーごとに 1 本。
//!
//! B-879: 遅いホストでも試験の準備や送信が veil の期限（本文・応答の待ち 30 秒など）と競らないように、
//! - 読み捨てられるフレームを流す筋書きは、フレームを 16 KiB のレコードに詰め、送りながら暗号化して、数でなく時間
//!   （[`FLOOD_FOR`]）で止める
//! - レコードの数が要点の筋書きは、先に暗号化する。要求の見出しと本文の間に暗号化の時間が挟まるので、試験の veil の
//!   本文の期限を長くする
//!
//! - サーバの側の輪（`proxy/h2.rs`）: クライアントが、溜める経路のルートへ大きな本文を送り続ける／無視されるフレーム
//!   （未知の種別）を送り続ける
//! - 上流のアクター（`http2/upstream_mux.rs`）: TLS の HTTP/2 の上流が、応答の途中で未知の種別のフレームを送り続ける
//!
//! B-857: L4 の平文の中継（Linux の `splice`）は [`l4_relay`]

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// TLS のレコード 1 つ（フレーム 1 つ）の中身の大きさ
const PAYLOAD: usize = 32;
/// 先に暗号化して送り続ける筋書きのレコードの数
const RECORDS: usize = 3_000_000;
/// B の 1 本がこれを超えて待たされたら、ワーカーが譲っていない（譲らなければ、B は A の送信の間ずっと = [`MIN_FLOOD`] より
/// 長く待つ）。譲っていても、実行器がイベントを見るのはタスクの poll 61 回ごとなので、debug のビルドでは B が 0.3〜0.6 秒
/// 待つ
const STALL: Duration = Duration::from_secs(2);
/// 送り続ける時間がこれより短いと、待たされないことを確かめたことにならない
const MIN_FLOOD: Duration = Duration::from_millis(2500);

/// B-908: 大きな応答を遅れずに読む相手へ送る間の、B の待ちの上限（中央値・1 本の最大）。debug のビルドと GitHub のランナーで、
/// 譲っていれば中央値 0.6〜6 ms・最大 16 ms まで。io_uring で完了の刈り取りを `SUBMIT_INTERVAL` に任せると、中央値も最大も
/// 260 ms〜1 秒になる。ほかの OS は [`STALL`] のまま（直したのは io_uring だけで、NetBSD の VM では譲っていても 1 本の最大が
/// 0.5 秒になる）
const DOWNLOAD_MEDIAN: Duration = if cfg!(target_os = "linux") {
    Duration::from_millis(30)
} else {
    STALL
};
const DOWNLOAD_MAX: Duration = if cfg!(target_os = "linux") {
    Duration::from_millis(150)
} else {
    STALL
};

/// 読み捨てられるフレームを送りながら暗号化して流す時間（[`MIN_FLOOD`] より長く、その半分が [`STALL`] より長い）
const FLOOD_FOR: Duration = Duration::from_secs(6);

/// `B816` の行に添える送り手の側の値（試験は 1 本ずつなので 1 つでよい）
static NOTE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn note(text: String) {
    *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = text;
}

/// このファイルの試験は 1 本ずつ回す（どれも数百 MB〜数 GB を流すので、並べると互いの遅れが B の所要時間に乗る）
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

/// `one` を 1 レコードずつ [`RECORDS`] 回暗号化して、暗号文を返す（送る時に暗号化の時間が掛からない）
fn encrypt_records<D>(conn: &mut rustls::ConnectionCommon<D>, one: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RECORDS * (one.len() + 22));
    for _ in 0..RECORDS {
        conn.writer().write_all(one).unwrap();
        while conn.wants_write() {
            conn.write_tls(&mut out).unwrap();
        }
    }
    out
}

/// 未知の種別の小さいフレームを 16 KiB の TLS のレコードに詰め、送りながら暗号化して [`FLOOD_FOR`] の間流す
/// （受けた側は読み捨てる。前もって暗号化しないので、遅いホストでも送らない時間ができない）
fn flood_ignored_frames<D>(
    conn: &mut rustls::ConnectionCommon<D>,
    sock: &mut TcpStream,
) -> std::io::Result<()> {
    let mut one = Vec::new();
    frame(&mut one, 0xfa, 0, 0, &[b'x'; PAYLOAD]);
    let per_record = 16 * 1024 / one.len();
    let record = one.repeat(per_record);
    let mut records = 0;
    let start = Instant::now();
    while start.elapsed() < FLOOD_FOR {
        conn.writer().write_all(&record)?;
        while conn.wants_write() {
            conn.write_tls(sock)?;
        }
        records += 1;
    }
    note(format!(
        "encrypted while sending: {records} records, {} frames",
        records * per_record
    ));
    Ok(())
}

/// 届くものを読み捨てる（相手の書き込みが止まらないように）。veil が接続を閉じたら終わる
fn drain(mut sock: TcpStream, done: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
        let mut buf = vec![0u8; 65536];
        while !done.load(Ordering::SeqCst) {
            match sock.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    })
}

/// 送り続けた区間
struct Window {
    start: Instant,
    end: Instant,
    result: std::io::Result<()>,
}

/// B の接続。ワーカーはリスナーごとに別のスレッドなので、B は A と同じリスナーへつなぐ
#[derive(Clone, Copy)]
enum ProbeOn {
    /// 平文のリスナー（要求のたびにつなぐ）
    Clear(u16),
    /// TLS のリスナー（HTTP/1.1 の keep-alive の接続 1 本を使い回す。ハンドシェイクは A の前に済ませる）
    Tls(u16),
    /// `[[l4]]` のリスナー（折り返しの上流への接続 1 本を使い回す。接続は A の前に済ませる）
    #[cfg(all(target_os = "linux", feature = "l4-proxy"))]
    L4(u16),
}

/// TLS の HTTP/1.1 の接続
fn tls_h1(port: u16) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls), name).unwrap();
    let sock = connect_local(port, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    sock.set_nodelay(true).unwrap();
    rustls::StreamOwned::new(conn, sock)
}

/// `GET /ping` を送り、本文の `pong` まで読む（接続は開いたまま）
fn tls_ping(s: &mut (impl Read + Write)) -> std::io::Result<u16> {
    s.write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    s.flush()?;
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while !got.ends_with(b"pong") {
        let n = s.read(&mut buf)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&buf[..n]);
    }
    Ok(if got.starts_with(b"HTTP/1.1 200") {
        200
    } else {
        0
    })
}

/// B を 50 ms おきに送り、(送り始め, 所要時間, ステータス) を記録する
fn probe(
    on: ProbeOn,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<(Instant, Duration, u16)>> {
    let mut keep = match on {
        ProbeOn::Tls(port) => {
            let mut s = tls_h1(port);
            assert_eq!(tls_ping(&mut s).unwrap(), 200);
            Some(s)
        }
        _ => None,
    };
    #[cfg(all(target_os = "linux", feature = "l4-proxy"))]
    let mut l4 = match on {
        ProbeOn::L4(port) => Some(l4_relay::echo_conn(port)),
        _ => None,
    };
    std::thread::spawn(move || {
        let mut samples = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            let at = Instant::now();
            let status = match (&mut keep, on) {
                (Some(s), _) => tls_ping(s).unwrap_or(0),
                (None, ProbeOn::Clear(port) | ProbeOn::Tls(port)) => {
                    http1_get(port, "/ping").map(|r| r.status).unwrap_or(0)
                }
                #[cfg(all(target_os = "linux", feature = "l4-proxy"))]
                (None, ProbeOn::L4(_)) => l4.as_mut().map_or(0, l4_relay::echo_ping),
            };
            samples.push((at, at.elapsed(), status));
            std::thread::sleep(Duration::from_millis(50));
        }
        samples
    })
}

fn median_max(mut v: Vec<Duration>) -> (Duration, Duration, usize) {
    v.sort();
    match v.len() {
        0 => (Duration::ZERO, Duration::ZERO, 0),
        n => (v[n / 2], v[n - 1], n),
    }
}

/// B の所要時間を A の無い時と A の送信中とで並べて出し、送信中に [`STALL`] を超えて待たされたら落とす。`flood` は
/// A を始めて、送り続けた区間を返す。戻り値は B の中央値（A の無い時・A の送信中）
fn measure(
    label: &str,
    veil: &VeilProcess,
    on: ProbeOn,
    flood: impl FnOnce() -> Window,
) -> (Duration, Duration) {
    measure_within(STALL, label, veil, on, flood)
}

/// [`measure`] と同じで、B の 1 本の上限を `stall` にする
fn measure_within(
    stall: Duration,
    label: &str,
    veil: &VeilProcess,
    on: ProbeOn,
    flood: impl FnOnce() -> Window,
) -> (Duration, Duration) {
    let stop = Arc::new(AtomicBool::new(false));
    let prober = probe(on, stop.clone());
    let base_from = Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    let base_to = Instant::now();
    let w = flood();
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    let samples = prober.join().unwrap();

    let base = samples
        .iter()
        .filter(|(at, d, _)| *at >= base_from && *at + *d <= base_to)
        .map(|s| s.1)
        .collect();
    let during = samples
        .iter()
        .filter(|(at, d, _)| *at < w.end && *at + *d > w.start)
        .map(|s| s.1)
        .collect();
    let (base_med, base_max, base_n) = median_max(base);
    let (med, max, n) = median_max(during);
    let flood_time = w.end - w.start;
    let note = std::mem::take(&mut *NOTE.lock().unwrap_or_else(|e| e.into_inner()));
    // libtest が捕まえないように標準エラーへ直接書く（緑の実行でも値が残る）
    let _ = writeln!(
        std::io::stderr().lock(),
        "B816 {label} [{}]: flood {flood_time:?} ({:?}); B without A: median {base_med:?} max {base_max:?} n={base_n}; \
         B during A: median {med:?} max {max:?} n={n}; {note}",
        if cfg!(feature = "epoll") { "epoll" } else { "default backend" },
        w.result.as_ref().map_err(|e| e.to_string()),
    );
    assert!(
        samples.iter().all(|s| s.2 == 200),
        "B failed: {:?}\n{}",
        samples.iter().map(|s| s.2).collect::<Vec<_>>(),
        veil.log()
    );
    assert!(w.result.is_ok(), "A: {:?}\n{}", w.result, veil.log());
    assert!(
        flood_time >= MIN_FLOOD,
        "{label}: the flood was too short to judge: {flood_time:?}"
    );
    // 天井は送り続けた時間の半分（A の無い時の B が遅いランナーで、上限が送信の時間を超えて退行を見逃さないように）
    assert!(
        max < stall.max(base_max * 10).min(flood_time / 2),
        "{label}: another connection on the same worker waited {max:?} while A was sending \
         (median {med:?}, n={n}; without A: median {base_med:?} max {base_max:?}; flood {flood_time:?})"
    );
    (base_med, med)
}

const PING_ROUTE: &str = r#"
[[route]]
[route.conditions]
path = "/ping"
[route.action]
type = "Respond"
status = 200
body = "pong"
"#;

/// 大きな応答のダウンロードの 1 本の本文の長さ
const BIG: usize = 4 * 1024 * 1024;

/// ALPN を `alpn` にして TLS のハンドシェイクを済ませる
fn tls_connect(port: u16, alpn: &[u8]) -> (rustls::ClientConnection, TcpStream) {
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut conn = rustls::ClientConnection::new(Arc::new(tls), name).unwrap();
    let mut sock = connect_local(port, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).unwrap();
    }
    assert_eq!(conn.alpn_protocol(), Some(alpn));
    (conn, sock)
}

/// 平文を暗号化して送る
fn send_tls(conn: &mut rustls::ClientConnection, sock: &mut TcpStream, plain: &[u8]) {
    for chunk in plain.chunks(16 * 1024) {
        conn.writer().write_all(chunk).unwrap();
        while conn.wants_write() {
            conn.write_tls(sock).unwrap();
        }
    }
}

/// `/ping` と、大きな本文を受ける・返すルートの設定を作って veil を起動する。`upstream` は `/up` の上流（平文の HTTP/1.1）
fn spawn_server(dir: &std::path::Path, upstream: Option<u16>) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("big.bin"), vec![b'f'; BIG]).unwrap();
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str("\n[http2]\nmax_concurrent_streams = 512\n");
    config.push_str(PING_ROUTE);
    config.push_str(&format!(
        r#"
[[route]]
[route.conditions]
path = "/sink"
[route.action]
type = "Respond"
status = 200
body = "sink"
[route.security]
max_request_body_size = 1000000000
# B-879: 見出しを送った後の、本文の暗号化の時間（遅いホストで 30 秒超）を本文の期限に掛けない
client_body_timeout_secs = 600

[[route]]
[route.conditions]
path = "/big"
[route.action]
type = "Respond"
status = 200
body = "{big}"

[[route]]
[route.conditions]
path = "/file/*"
[route.action]
type = "File"
path = "{www}"
"#,
        big = "b".repeat(BIG),
        www = tp(&www),
    ));
    if let Some(port) = upstream {
        config.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "/up"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}"
[route.security]
max_request_body_size = 1000000000
client_body_timeout_secs = 600
"#
        ));
    }
    (spawn_config(dir, ports, &config), ports)
}

/// 本文を読み捨てる平文の上流（`total` バイト届いたら応答する）
fn discard_upstream(total: usize) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(listener);
    std::thread::spawn(move || {
        for sock in incoming {
            let Ok(mut sock) = sock else { continue };
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                let mut got = 0;
                while got < total {
                    match sock.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got += n,
                    }
                }
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                std::thread::sleep(Duration::from_secs(30));
            });
        }
    });
    port
}

/// A が送り続けるもの（サーバの側）
#[derive(Clone, Copy)]
enum Upload {
    /// HTTP/2 の DATA（ストリーム 1 の要求の本文）
    H2Body,
    /// HTTP/2 の未知の種別のフレーム（受けた側は読み捨てる）
    H2Ignored,
    /// HTTP/1.1 の要求の本文（応える側が読み捨てる）
    H1Sink,
    /// HTTP/1.1 の要求の本文（上流へ中継する）
    H1Proxy,
}

/// サーバの側: A = TLS のクライアントが途切れずに送る
fn server_side(label: &str, kind: Upload) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let total = RECORDS * PAYLOAD;
    let upstream = matches!(kind, Upload::H1Proxy).then(|| discard_upstream(total));
    let (veil, ports) = spawn_server(dir.path(), upstream);
    let h2 = matches!(kind, Upload::H2Body | Upload::H2Ignored);
    let (mut conn, mut sock) = tls_connect(ports.tls, if h2 { b"h2" } else { b"http/1.1" });

    let mut hello = Vec::new();
    let mut one = Vec::new();
    if h2 {
        hello.extend_from_slice(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        frame(&mut hello, 4, 0, 0, b"");
        frame(&mut hello, 4, 1, 0, b"");
    }
    match kind {
        Upload::H2Body => {
            // HPACK: `:method: POST`・`:scheme: https`・`:path: /sink`・`:authority: localhost`
            frame(
                &mut hello,
                1,
                0x4,
                1,
                b"\x83\x87\x04\x05/sink\x01\x09localhost",
            );
            frame(&mut one, 0, 0, 1, &[b'x'; PAYLOAD]);
        }
        Upload::H2Ignored => {}
        Upload::H1Sink | Upload::H1Proxy => {
            let path = if matches!(kind, Upload::H1Sink) {
                "/sink"
            } else {
                "/up"
            };
            hello = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {total}\r\n\r\n"
            )
            .into_bytes();
            one = vec![b'x'; PAYLOAD];
        }
    }
    send_tls(&mut conn, &mut sock, &hello);
    // 読み捨てられるフレームは送りながら暗号化する（`one` は空のまま）。ほかはレコードの数が要点なので先に暗号化する
    let cipher = (!matches!(kind, Upload::H2Ignored)).then(|| {
        let at = Instant::now();
        let cipher = encrypt_records(&mut conn, &one);
        note(format!(
            "encrypted before sending in {:?}: {RECORDS} records",
            at.elapsed()
        ));
        cipher
    });
    let done = Arc::new(AtomicBool::new(false));
    let reader = drain(sock.try_clone().unwrap(), done);

    measure(label, &veil, ProbeOn::Tls(ports.tls), || {
        let start = Instant::now();
        let result = match &cipher {
            Some(cipher) => sock.write_all(cipher),
            None => flood_ignored_frames(&mut conn, &mut sock),
        };
        // 書き終えた時刻は veil が読み終えた時刻ではない（Windows のループバックは書いた全部をすぐ受け取る）。送る向きを
        // 閉じ、veil が最後まで読んで接続を閉じるまでを区間にする
        let _ = sock.shutdown(std::net::Shutdown::Write);
        reader.join().unwrap();
        Window {
            start,
            end: Instant::now(),
            result,
        }
    });
}

#[test]
fn b816_server_loop_large_request_body_does_not_starve_the_worker() {
    server_side("server/body", Upload::H2Body);
}

#[test]
fn b816_server_loop_ignored_frames_do_not_starve_the_worker() {
    server_side("server/ignored", Upload::H2Ignored);
}

#[test]
fn b816_h1_upload_discarded_does_not_starve_the_worker() {
    server_side("h1/upload-sink", Upload::H1Sink);
}

#[test]
fn b816_h1_upload_relayed_does_not_starve_the_worker() {
    server_side("h1/upload-proxy", Upload::H1Proxy);
}

/// ダウンロードの向き: A = 大きな応答を `per_round` 本ずつ `rounds` 回要求し、届く暗号文を復号せずに読み捨てる
/// （veil の暗号化より速い）。次の回の要求は、前の回の本文の分が届いてから送る。B の待ちは [`DOWNLOAD_MEDIAN`]・
/// [`DOWNLOAD_MAX`] まで
fn download(
    label: &str,
    path: &str,
    h2: bool,
    per_round: usize,
    rounds: usize,
) -> (Duration, Duration) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn_server(dir.path(), None);
    let (mut conn, mut sock) = tls_connect(ports.tls, if h2 { b"h2" } else { b"http/1.1" });
    // ストリームと接続のウィンドウを最大にする（応答がフロー制御で止まらないように）
    let max = i32::MAX as u32;
    if h2 {
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        let mut settings = vec![0, 4];
        settings.extend_from_slice(&max.to_be_bytes());
        frame(&mut hello, 4, 0, 0, &settings);
        // 接続のウィンドウは 64 MiB 小さくする。受けた量は暗号文の長さで数える（TLS と枠の分だけ多い）ので、下で返す量が
        // 受けた本文より少し多く、veil がまだ送っていない分まで返すと最大を超えて FLOW_CONTROL_ERROR になる（F-408）
        frame(
            &mut hello,
            8,
            0,
            0,
            &(max - 65535 - (64 << 20)).to_be_bytes(),
        );
        frame(&mut hello, 4, 1, 0, b"");
        send_tls(&mut conn, &mut sock, &hello);
    }
    let mut reader = sock.try_clone().unwrap();
    let flood = || {
        let start = Instant::now();
        let mut buf = vec![0u8; 256 * 1024];
        let mut got = 0;
        let mut result = Ok(());
        let mut stream = 1u32;
        for round in 0..rounds {
            let mut out = Vec::new();
            if h2 && round > 0 {
                // 前の回で使った分を接続のウィンドウへ返す
                frame(&mut out, 8, 0, 0, &((per_round * BIG) as u32).to_be_bytes());
            }
            for _ in 0..per_round {
                if h2 {
                    // HPACK: `:method: GET`・`:scheme: https`・`:path`・`:authority: localhost`
                    let mut block = vec![0x82, 0x87, 0x04, path.len() as u8];
                    block.extend_from_slice(path.as_bytes());
                    block.extend_from_slice(b"\x01\x09localhost");
                    frame(&mut out, 1, 0x5, stream, &block);
                    stream += 2;
                } else {
                    out.extend_from_slice(
                        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
                    );
                }
            }
            send_tls(&mut conn, &mut sock, &out);
            let expected = (round + 1) * per_round * BIG;
            while got < expected && result.is_ok() {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        result = Err(std::io::Error::other(format!(
                            "EOF after {got} of {expected} bytes (round {round})"
                        )))
                    }
                    Ok(n) => got += n,
                    Err(e) => {
                        result = Err(std::io::Error::other(format!(
                            "{e} after {got} of {expected} bytes (round {round})"
                        )))
                    }
                }
            }
            if result.is_err() {
                break;
            }
        }
        Window {
            start,
            end: Instant::now(),
            result,
        }
    };
    let on = ProbeOn::Tls(ports.tls);
    let (alone, during) = measure_within(DOWNLOAD_MAX, label, &veil, on, flood);
    // A の無い時の B が遅いホストでは、その分だけ緩める
    assert!(
        during < DOWNLOAD_MEDIAN.max(alone * 20),
        "{label}: another connection waited {during:?} at the median (without A: {alone:?})"
    );
    (alone, during)
}

#[test]
fn b816_download_h1_memory_does_not_starve_the_worker() {
    download("download/h1", "/big", false, 200, 14);
}

#[test]
fn b816_download_h1_file_does_not_starve_the_worker() {
    download("download/h1-file", "/file/big.bin", false, 200, 14);
}

#[test]
fn b816_download_h2_memory_does_not_starve_the_worker() {
    download("download/h2", "/big", true, 200, 14);
}

#[test]
fn b816_download_h2_file_does_not_starve_the_worker() {
    // 1 回に 32 本まで（以前は丸ごと読む量の上限 256 MiB = 64 本を超えた分が 503 になった。B-863。今は塊で送る。F-408）
    let (alone, during) = download("download/h2-file", "/file/big.bin", true, 32, 60);
    // 譲っていれば、A が無い時の 2〜15 倍で済む。io_uring で、完了の刈り取りを `SUBMIT_INTERVAL` に任せると 35〜170 倍
    // （ストリームのタスクの poll も数に入るので、ほかの 3 つより短く、[`DOWNLOAD_MEDIAN`] を超えないことがある）
    assert!(
        !cfg!(target_os = "linux") || during < alone * 50,
        "another connection waited {during:?} at the median (without A: {alone:?})"
    );
}

/// TLS の HTTP/2 の上流。要求の HEADERS を受けたら、応答の HEADERS、[`FLOOD_FOR`] の間の未知の種別のフレーム、
/// END_STREAM の DATA を送る。送り続けた区間を `tx` へ返す
fn flooding_upstream(config: Arc<rustls::ServerConfig>, tx: mpsc::Sender<Window>) -> u16 {
    fn next(s: &mut impl Read) -> std::io::Result<u8> {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)?;
        let mut payload = vec![0u8; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
        s.read_exact(&mut payload)?;
        Ok(h[3])
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(listener);
    std::thread::spawn(move || {
        for sock in incoming {
            let Ok(sock) = sock else { continue };
            let (config, tx) = (config.clone(), tx.clone());
            std::thread::spawn(move || -> std::io::Result<()> {
                sock.set_read_timeout(Some(Duration::from_secs(60)))?;
                sock.set_write_timeout(Some(Duration::from_secs(60)))?;
                let conn = rustls::ServerConnection::new(config).unwrap();
                let mut s = rustls::StreamOwned::new(conn, sock);
                s.read_exact(&mut [0u8; 24])?;
                let mut out = Vec::new();
                frame(&mut out, 4, 0, 0, b"");
                frame(&mut out, 4, 1, 0, b"");
                s.write_all(&out)?;
                s.flush()?;
                while next(&mut s)? != 1 {}
                out.clear();
                // HPACK: `:status: 200`
                frame(&mut out, 1, 0x4, 1, b"\x88");
                s.write_all(&out)?;
                s.flush()?;
                let done = Arc::new(AtomicBool::new(false));
                drain(s.sock.try_clone()?, done.clone());
                let start = Instant::now();
                let result = flood_ignored_frames(&mut s.conn, &mut s.sock).and_then(|()| {
                    out.clear();
                    frame(&mut out, 0, 1, 1, b"ok");
                    s.conn.writer().write_all(&out)?;
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut s.sock)?;
                    }
                    Ok(())
                });
                let _ = tx.send(Window {
                    start,
                    end: Instant::now(),
                    result,
                });
                // veil が読み終えて応答を返すまで、接続を閉じない
                std::thread::sleep(Duration::from_secs(30));
                done.store(true, Ordering::SeqCst);
                Ok(())
            });
        }
    });
    port
}

#[test]
fn b816_upstream_actor_ignored_frames_do_not_starve_the_worker() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (tls, ca) = upstream_tls_server_config(dir.path());
    let mut tls = (*tls).clone();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let (tx, rx) = mpsc::channel();
    let upstream = flooding_upstream(Arc::new(tls), tx);
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        r#"
[upstreams."flood"]
servers = [{{ url = "https://127.0.0.1:{upstream}", http2 = "on" }}]
tls_ca = "{ca}"
"#,
        ca = tp(&ca),
    ));
    config.push_str(PING_ROUTE);
    config.push_str(
        r#"
[[route]]
[route.conditions]
path = "/up"
[route.action]
type = "Proxy"
upstream = "flood"
"#,
    );
    let veil = spawn_config(dir.path(), ports, &config);

    let mut raw = Vec::new();
    measure(
        "upstream/ignored",
        &veil,
        ProbeOn::Clear(ports.clear),
        || {
            let mut s = connect_local(ports.clear, Duration::from_secs(5)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
            s.write_all(b"GET /up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let w = rx.recv_timeout(Duration::from_secs(120)).unwrap();
            // 上流が書き終えた時刻ではなく、veil が読み終えて応答を返し終えた時刻までを区間にする（上と同じ）
            s.read_to_end(&mut raw).unwrap();
            Window {
                end: Instant::now(),
                ..w
            }
        },
    );
    // 応答が最後まで届いたこと（途中で切られれば、最後の DATA の `ok` も正しい終わりも来ない）
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let expected = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        "2\r\nok\r\n0\r\n\r\n"
    } else {
        "ok"
    };
    assert!(
        head.starts_with("HTTP/1.1 200") && body == expected,
        "{text}\n{}",
        veil.log()
    );
}

/// B-908: 溜めた大きな要求の本文を TLS の HTTP/2 の上流へ送る間、上流のアクターの譲りが空振りしない（譲った poll の中で
/// WINDOW_UPDATE を読んで書き直さない）こと。上流は遅れずに読み、ウィンドウを細かく返すので、アクターには待つ所が無い。
///
/// 本文は `buffering = "full"` で veil が溜め切ってから送る。上流は、[`BODIES`] 本の要求の見出しが揃うまで接続のウィンドウを
/// 広げないので、全部の本文が 1 本の接続に続けて流れる。溜める量が大きいので Linux だけ
#[cfg(target_os = "linux")]
mod h2_upload {
    use super::*;

    const BODIES: usize = 12;
    const BODY: usize = 64 * 1024 * 1024;
    /// 上流が知らせる接続のウィンドウ（veil が 1 度に積む量の上限）
    const WINDOW: u32 = 8 * 1024 * 1024;
    /// 上流がこれだけ読むごとにウィンドウを返す（譲りの間隔の 2 MiB より細かい = 譲るたびに読むものが在る）
    const CREDIT: u32 = 256 * 1024;

    type Upstream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

    /// フレームを 1 つ読み、(種別, フラグ, ストリーム, 中身) を返す
    fn next(s: &mut impl Read) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)?;
        let mut payload = vec![0u8; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
        s.read_exact(&mut payload)?;
        let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
        Ok((h[3], h[4], stream, payload))
    }

    /// h2c で [`BODY`] バイトを POST し、200 なら真。veil の受信のウィンドウは本文より大きい設定なので、流量制御を待たずに
    /// 送り切る（待つと、溜める段だけで 30 秒掛かった）
    fn post(port: u16) -> std::io::Result<bool> {
        let mut s = connect_local(port, Duration::from_secs(5))?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        s.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        frame(&mut out, 4, 0, 0, b"");
        s.write_all(&out)?;
        // SETTINGS（ストリームのウィンドウ）の後の、接続のウィンドウの WINDOW_UPDATE まで読む
        while next(&mut s)?.0 != 8 {}
        out.clear();
        frame(&mut out, 4, 1, 0, b"");
        // HPACK: `:method: POST`・`:scheme: http`・`:path: /up`・`:authority: localhost`
        let block = b"\x83\x86\x04\x03/up\x01\x09localhost";
        frame(&mut out, 1, 0x4, 1, block);
        s.write_all(&out)?;
        const FRAME: usize = 16 * 1024;
        const BATCH: usize = 64;
        out.clear();
        for _ in 0..BATCH {
            frame(&mut out, 0, 0, 1, &[b'x'; FRAME]);
        }
        for _ in 0..BODY / (BATCH * FRAME) {
            s.write_all(&out)?;
        }
        out.clear();
        frame(&mut out, 0, 1, 1, b"");
        s.write_all(&out)?;
        loop {
            let (kind, _, _, payload) = next(&mut s)?;
            if kind == 1 {
                // HPACK: `:status: 200`
                return Ok(payload.first() == Some(&0x88));
            }
        }
    }

    fn send(s: &mut Upstream, plain: &[u8]) -> std::io::Result<()> {
        s.conn.writer().write_all(plain)?;
        while s.conn.wants_write() {
            s.conn.write_tls(&mut s.sock)?;
        }
        Ok(())
    }

    /// 本文の無い要求にはすぐ 200 を返す。本文のある要求は [`BODIES`] 本の見出しが揃ってから本文を受け取り（veil の暗号化より
    /// 速いように、復号せずに暗号文の長さで数える）、全部に 200 を返して接続を閉じる
    fn serve(sock: TcpStream, config: Arc<rustls::ServerConfig>) -> std::io::Result<()> {
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        sock.set_write_timeout(Some(Duration::from_secs(60)))?;
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut s = rustls::StreamOwned::new(conn, sock);
        s.read_exact(&mut [0u8; 24])?;
        let mut out = Vec::new();
        // SETTINGS_INITIAL_WINDOW_SIZE を最大にする（止めるのは接続のウィンドウだけ）
        let mut settings = vec![0, 4];
        settings.extend_from_slice(&(i32::MAX as u32).to_be_bytes());
        frame(&mut out, 4, 0, 0, &settings);
        frame(&mut out, 4, 1, 0, b"");
        send(&mut s, &out)?;
        let accepted = Instant::now();
        let (mut waiting, mut heads) = (Vec::new(), Vec::new());
        while waiting.len() < BODIES {
            let (kind, flags, stream, _) = next(&mut s)?;
            if kind != 1 {
                continue;
            }
            if flags & 1 == 0 {
                waiting.push(stream);
                heads.push(accepted.elapsed().as_millis());
                continue;
            }
            out.clear();
            // HPACK: `:status: 200`
            frame(&mut out, 1, 0x5, stream, b"\x88");
            send(&mut s, &out)?;
        }
        out.clear();
        frame(&mut out, 8, 0, 0, &WINDOW.to_be_bytes());
        send(&mut s, &out)?;
        s.sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        // 最初のウィンドウ（65,535 バイト）の分は、上で読んでいるかもしれない
        let total = BODIES * BODY - 65_535;
        let mut buf = vec![0u8; CREDIT as usize];
        let (mut got, mut owed) = (0, 0);
        let (granted, mut last, mut gap) = (Instant::now(), Instant::now(), Duration::ZERO);
        loop {
            match s.sock.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    gap = gap.max(last.elapsed());
                    last = Instant::now();
                    got += n;
                    owed += n as u32;
                    if owed >= CREDIT {
                        out.clear();
                        frame(&mut out, 8, 0, 0, &owed.to_be_bytes());
                        send(&mut s, &out)?;
                        owed = 0;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if got >= total {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        // 落ちた時に、どの段で時間が掛かったかを見る
        let _ = writeln!(
            std::io::stderr().lock(),
            "B816 upstream/upload: heads at {heads:?} ms; {got} bytes in {:?}, longest gap {gap:?}",
            last - granted
        );
        out.clear();
        for stream in waiting {
            frame(&mut out, 1, 0x5, stream, b"\x88");
        }
        send(&mut s, &out)
    }

    #[test]
    fn b816_h2_upstream_upload_does_not_starve_the_worker() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let (tls, ca) = upstream_tls_server_config(dir.path());
        let mut tls = (*tls).clone();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        let tls = Arc::new(tls);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = listener.local_addr().unwrap().port();
        let incoming = incoming_until_test_end(listener);
        std::thread::spawn(move || {
            for sock in incoming.flatten() {
                let tls = tls.clone();
                std::thread::spawn(move || serve(sock, tls));
            }
        });
        let ports = Ports::alloc();
        let mut config = listeners_toml(ports, &cert, &key);
        config.push_str(&format!(
            r#"
[upstreams."sink"]
servers = [{{ url = "https://127.0.0.1:{upstream}", http2 = "on" }}]
tls_ca = "{ca}"
[http2]
initial_window_size = {window}
connection_window_size = {window}
{PING_ROUTE}
[[route]]
[route.conditions]
path = "/up"
[route.action]
type = "Proxy"
upstream = "sink"
[route.security]
max_request_body_size = 1000000000
client_body_timeout_secs = 600
[route.buffering]
mode = "full"
"#,
            ca = tp(&ca),
            window = 2 * BODY,
        ));
        let veil = spawn_config(dir.path(), ports, &config);
        let on = ProbeOn::Clear(ports.clear);
        measure_within(DOWNLOAD_MAX, "upstream/upload", &veil, on, || {
            let start = Instant::now();
            let mut result = Ok(());
            let mut rounds = 0;
            while result.is_ok() && start.elapsed() < MIN_FLOOD + Duration::from_millis(500) {
                rounds += 1;
                // 先に接続を 1 本作る（同時に始めると、要求ごとに別の接続になる）
                let warm = h2c_get(ports.clear, "/up").0;
                let warmed = start.elapsed();
                let posts: Vec<_> = (0..BODIES)
                    .map(|_| std::thread::spawn(move || post(ports.clear)))
                    .collect();
                let got: Vec<_> = posts.into_iter().map(|t| t.join().unwrap()).collect();
                if warm != 200 || !got.iter().all(|r| matches!(r, Ok(true))) {
                    result = Err(std::io::Error::other(format!("{warm} {got:?}")));
                }
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "B816 upstream/upload: round {rounds} warmed at {warmed:?}, ended at {:?}",
                    start.elapsed()
                );
                // 上流が閉じたことを veil が見て、次の回が新しい接続を使うように
                std::thread::sleep(Duration::from_millis(100));
            }
            note(format!(
                "{rounds} rounds of {BODIES} bodies of {BODY} bytes"
            ));
            Window {
                start,
                end: Instant::now(),
                result,
            }
        });
    }
}

/// B-857: L4 の平文の TCP の中継（`splice`）で、A が途切れずに送る間、同じワーカー（同じ `[[l4]]` のリスナー）の
/// 別の接続 B の小さな往復が進むこと。上り = クライアントが送り上流が読み捨てる、下り = 上流が送りクライアントが読み捨てる。
/// 送り手は `sendfile`、受け手は `MSG_TRUNC` で、どちらも中身をコピーしない（中継より速くないと、中継が相手を待って譲る）
#[cfg(all(target_os = "linux", feature = "l4-proxy"))]
mod l4_relay {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A が送り続ける時間
    const SEND_FOR: Duration = Duration::from_secs(4);
    const CHUNK: usize = 1024 * 1024;
    /// B の 1 本の上限。TLS の筋書きの [`STALL`] より短い: 中継は 1 MiB ごとに譲れば B は数 ms で返る。譲らない時の
    /// 待ちは、相手が偶然途切れるまで（測定で 0.6〜3 秒）と揺れる
    const L4_STALL: Duration = Duration::from_millis(250);

    /// [`SEND_FOR`] の間、`sock` へ送り続ける
    fn flood(sock: &TcpStream) -> std::io::Result<()> {
        // SAFETY: 名前は NUL 終端。返った fd はこの関数だけが持つ
        let file = unsafe {
            let fd = libc::memfd_create(c"b857".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        let mut file = std::fs::File::from(file);
        file.write_all(&vec![b'x'; CHUNK])?;
        sock.set_write_timeout(Some(Duration::from_secs(60)))?;
        let start = Instant::now();
        while start.elapsed() < SEND_FOR {
            let mut off: libc::off_t = 0;
            // SAFETY: 両方の fd は生きていて、off はこの呼び出しの間だけ貸す
            let n = unsafe { libc::sendfile(sock.as_raw_fd(), file.as_raw_fd(), &mut off, CHUNK) };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// EOF まで読み捨てて、バイト数を返す
    fn discard(sock: &TcpStream) -> std::io::Result<u64> {
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut buf = vec![0u8; CHUNK];
        let mut got = 0u64;
        loop {
            // SAFETY: buf は CHUNK バイト。`MSG_TRUNC` の TCP はカーネルの中で捨てる
            let n = unsafe {
                libc::recv(
                    sock.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_TRUNC,
                )
            };
            match n {
                0 => return Ok(got),
                n if n > 0 => got += n as u64,
                _ => return Err(std::io::Error::last_os_error()),
            }
        }
    }

    /// 最初の 1 バイトで役を選ぶ上流: `E` = 折り返す、`U` = 読み捨てる、`D` = 送り続けて閉じる
    fn upstream() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let incoming = incoming_until_test_end(listener);
        std::thread::spawn(move || {
            for mut sock in incoming.flatten() {
                std::thread::spawn(move || -> std::io::Result<()> {
                    let mut mode = [0u8; 1];
                    sock.read_exact(&mut mode)?;
                    match mode[0] {
                        b'U' => {
                            discard(&sock)?;
                        }
                        b'D' => flood(&sock)?,
                        _ => {
                            let mut buf = [0u8; 8];
                            loop {
                                sock.read_exact(&mut buf)?;
                                sock.write_all(&buf)?;
                            }
                        }
                    }
                    Ok(())
                });
            }
        });
        port
    }

    fn open(port: u16, mode: u8) -> TcpStream {
        let mut s = connect_local(port, Duration::from_secs(5)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s.set_nodelay(true).unwrap();
        s.write_all(&[mode]).unwrap();
        s
    }

    /// B の接続（1 往復できることを確かめて返す）
    pub(super) fn echo_conn(port: u16) -> TcpStream {
        let mut s = open(port, b'E');
        assert_eq!(echo_ping(&mut s), 200);
        s
    }

    /// 1 往復する。返ってくれば 200
    pub(super) fn echo_ping(s: &mut TcpStream) -> u16 {
        let mut got = [0u8; 8];
        let ok = s.write_all(b"pingpong").is_ok() && s.read_exact(&mut got).is_ok();
        if ok && &got == b"pingpong" {
            200
        } else {
            0
        }
    }

    fn relay(label: &str, up: bool) {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let echo = upstream();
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
{PING_ROUTE}
[[l4]]
name = "relay"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo}"
"#
            ),
        )
        .unwrap();
        let veil = VeilProcess::spawn(&config, &[], &[]);
        assert!(
            wait_for_port(http, Duration::from_secs(30))
                && wait_for_port(l4, Duration::from_secs(30)),
            "{}",
            veil.log()
        );
        measure_within(L4_STALL, label, &veil, ProbeOn::L4(l4), || {
            let a = open(l4, if up { b'U' } else { b'D' });
            let start = Instant::now();
            let result = if up {
                // veil が最後まで読んで上流が閉じ、こちらへ EOF が届くまでを区間にする
                flood(&a)
                    .and_then(|()| a.shutdown(std::net::Shutdown::Write))
                    .and_then(|()| discard(&a).map(drop))
            } else {
                discard(&a).and_then(|n| {
                    let _ = writeln!(std::io::stderr().lock(), "B857 {label}: {n} bytes");
                    match n {
                        0 => Err(std::io::Error::other("nothing was relayed")),
                        _ => Ok(()),
                    }
                })
            };
            Window {
                start,
                end: Instant::now(),
                result,
            }
        });
    }

    /// F-400 の試験の 1 方向の大きさ（両端のソケットのバッファの合計より大きく、中継の書く側が `EAGAIN` になる）
    const SLOW_BYTES: usize = 48 * CHUNK;

    /// 位置で決まるバイト（周期 251。塊の抜け・重複・入れ替わりが分かる）
    fn pattern(pos: usize) -> u8 {
        (pos % 251) as u8
    }

    fn send_pattern(mut sock: &TcpStream) -> std::io::Result<()> {
        sock.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut buf = vec![0u8; CHUNK];
        for base in (0..SLOW_BYTES).step_by(CHUNK) {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = pattern(base + i);
            }
            sock.write_all(&buf)?;
        }
        sock.shutdown(std::net::Shutdown::Write)
    }

    /// しばらく読まずに中継を詰まらせてから EOF まで読み、長さと中身を確かめる
    fn read_pattern_slowly(mut sock: &TcpStream) {
        sock.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let mut buf = vec![0u8; CHUNK];
        let mut got = 0usize;
        loop {
            let n = sock.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            let bad = (0..n).find(|&i| buf[i] != pattern(got + i));
            assert_eq!(bad, None, "corrupted near offset {got}");
            got += n;
        }
        assert_eq!(got, SLOW_BYTES);
    }

    /// F-400: 受け手が読まない間に送り手が大きく送っても（中継の書く側が `writable()` を待つ）、後で読み切ると
    /// バイト数と中身が合う。上りと下りの両方
    #[test]
    fn f400_l4_slow_receiver_relays_everything() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = listener.local_addr().unwrap().port();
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
{PING_ROUTE}
[[l4]]
name = "relay"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{upstream}"
"#
            ),
        )
        .unwrap();
        let veil = VeilProcess::spawn(&config, &[], &[]);
        assert!(wait_for_port(l4, Duration::from_secs(30)), "{}", veil.log());
        // 起動の確かめの接続も上流へ中継されるので、1 バイト目で本番の接続を選ぶ
        let incoming = incoming_until_test_end(listener);
        let server = std::thread::spawn(move || {
            for mut sock in incoming.flatten() {
                sock.set_read_timeout(Some(Duration::from_secs(60)))
                    .unwrap();
                let mut mode = [0u8; 1];
                if sock.read_exact(&mut mode).is_ok() {
                    let down = sock.try_clone().unwrap();
                    let sender = std::thread::spawn(move || send_pattern(&down));
                    read_pattern_slowly(&sock);
                    sender.join().unwrap().unwrap();
                    return;
                }
            }
        });
        let client = open(l4, b'S');
        let up = client.try_clone().unwrap();
        let sender = std::thread::spawn(move || send_pattern(&up));
        read_pattern_slowly(&client);
        sender.join().unwrap().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn b857_l4_upload_does_not_starve_the_worker() {
        relay("l4/upload", true);
    }

    #[test]
    fn b857_l4_download_does_not_starve_the_worker() {
        relay("l4/download", false);
    }
}
