//! B-1363: HTTP/2 の上流の応答を流す道の、下流への書き方。
//!
//! HTTP/1.1 の下流へは、もう届いている上流の断片をまとめて 1 回で書き、chunked の塊はその書きで閉じる。まとめても、中身・
//! トレーラー・切れた応答の見え方・宣言した長さの扱いは変わらない事を見る。HTTP/2 の下流の動きは変わらない事も見る。
//!
//! 区切りを厳密に決めたい試験は、フレームを直接書く偽の上流を使う（続きは試験の合図〔[`Gate`]〕まで送らないので、合図の後の
//! 1 回の書き込みが上流の 1 回の書き込み）。大きい応答は `b1353_` の試験の台を使う。
// 理由付き allow: 試験の上流・クライアントの同期 I/O（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::b1353_h2_upstream_get_tests::{self as b1353, KIB, MIB, T};
use super::h2_raw_client::{frame, Io};
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use veil::http2::hpack::HpackDecoder;

/// クライアントが待つ期限。ここまでに届かなければ、上流が続きを送るのを待っている
const WAIT: Duration = Duration::from_secs(10);
/// `over` の応答が約束する長さ（上流はこれより多く送る）
const DECLARED: usize = T + 16 * KIB + 20 * KIB;

/// 上流が続きを送る合図
#[derive(Default)]
struct Gate {
    opened: Mutex<usize>,
    cv: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.opened.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let opened = self.opened.lock().unwrap();
        let (mut opened, _) = self
            .cv
            .wait_timeout_while(opened, 3 * WAIT, |n| *n == 0)
            .unwrap();
        *opened = opened.saturating_sub(1);
    }
}

/// 応答の HEADERS（`status` が真なら `:status: 200`）。名前も値も索引に入れない（どれも 127 バイト未満）
fn headers_frame(out: &mut Vec<u8>, stream: u32, end: bool, status: bool, fields: &[(&str, &str)]) {
    let mut block = if status { vec![0x88] } else { Vec::new() };
    for (name, value) in fields {
        block.push(0);
        for part in [name, value] {
            block.push(part.len() as u8);
            block.extend_from_slice(part.as_bytes());
        }
    }
    frame(out, 1, if end { 0x5 } else { 0x4 }, stream, &block);
}

fn data_frame(out: &mut Vec<u8>, stream: u32, end: bool, data: &[u8]) {
    frame(out, 0, u8::from(end), stream, data);
}

fn send<I: Write>(io: &mut I, out: &[u8]) -> std::io::Result<()> {
    io.write_all(out)?;
    io.flush()
}

/// (種類, フラグ, ストリーム, 中身)
fn read_frame<I: Read>(io: &mut I) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
    let mut h = [0u8; 9];
    io.read_exact(&mut h)?;
    let mut payload = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
    io.read_exact(&mut payload)?;
    let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
    Ok((h[3], h[4], stream, payload))
}

/// `burst` の本文（合図の後に 1 回の書き込みで送る 8 フレーム）
fn burst_frames() -> Vec<Vec<u8>> {
    (0..8u8).map(|i| vec![b'0' + i; KIB]).collect()
}

/// `over` の本文の、合図の前の分（16 KiB × 17 フレーム）と後の分（8 KiB × 4 フレーム。3 個目で宣言を超える）
fn over_frames() -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    (
        (0..17u8).map(|i| vec![i; 16 * KIB]).collect(),
        (0..4u8).map(|i| vec![100 + i; 8 * KIB]).collect(),
    )
}

/// 要求の `x-mode` の応答を返す。`Vec` に積んだ分は 1 回の書き込みで送る
fn respond<I: Read + Write>(
    io: &mut I,
    stream: u32,
    mode: &str,
    gate: &Gate,
) -> std::io::Result<()> {
    let bytes = ("content-type", "application/octet-stream");
    let mut out = Vec::new();
    match mode {
        "sse" => {
            let sse = ("content-type", "text/event-stream");
            headers_frame(&mut out, stream, false, true, &[sse]);
            data_frame(&mut out, stream, false, b"data: 1\n\n");
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, true, b"data: 2\n\n");
        }
        // 長さを付けず、最初の塊を送って待つ。合図の後の分は 1 回の書き込み
        "burst" | "trailers" | "reset" => {
            headers_frame(&mut out, stream, false, true, &[bytes]);
            data_frame(&mut out, stream, false, b"first");
            send(io, &out)?;
            gate.wait();
            out.clear();
            let frames = burst_frames();
            let used = if mode == "burst" { frames.len() } else { 3 };
            for (i, part) in frames[..used].iter().enumerate() {
                let end = mode == "burst" && i + 1 == used;
                data_frame(&mut out, stream, end, part);
            }
            if mode == "trailers" {
                headers_frame(&mut out, stream, true, false, &[("x-checksum", "abc123")]);
            } else if mode == "reset" {
                frame(&mut out, 3, 0, stream, &2u32.to_be_bytes());
            }
        }
        // 長さを約束し、集める上限を超える分を送って待つ。合図の後の 1 回の書き込みは、約束より多い
        "over" => {
            let declared = DECLARED.to_string();
            let fields = [bytes, ("content-length", declared.as_str())];
            headers_frame(&mut out, stream, false, true, &fields);
            let (before, after) = over_frames();
            for part in &before[..16] {
                data_frame(&mut out, stream, false, part);
            }
            send(io, &out)?;
            // 16 フレームでストリームのウィンドウを使い切るので、返されるのを待つ
            loop {
                let (kind, _, of, _) = read_frame(io)?;
                if kind == 8 && of == stream {
                    break;
                }
            }
            out.clear();
            data_frame(&mut out, stream, false, &before[16]);
            send(io, &out)?;
            gate.wait();
            out.clear();
            for (i, part) in after.iter().enumerate() {
                data_frame(&mut out, stream, i + 1 == after.len(), part);
            }
        }
        _ => {
            headers_frame(&mut out, stream, false, true, &[bytes]);
            data_frame(&mut out, stream, true, b"small");
        }
    }
    send(io, &out)
}

/// 偽の上流の 1 接続（本文の無い要求だけを受ける）
fn serve(s: &mut TcpStream, gate: &Gate) -> std::io::Result<()> {
    let mut preface = [0u8; 24];
    s.read_exact(&mut preface)?;
    let mut out = Vec::new();
    frame(&mut out, 4, 0, 0, b"");
    send(s, &out)?;
    let mut hpack = HpackDecoder::new(4096);
    loop {
        let (kind, flags, stream, payload) = read_frame(s)?;
        match kind {
            // SETTINGS・PING の返事
            4 | 6 if flags & 1 == 0 => {
                let mut out = Vec::new();
                let echo: &[u8] = if kind == 6 { &payload } else { b"" };
                frame(&mut out, kind, 1, 0, echo);
                send(s, &out)?;
            }
            1 => {
                let fields = hpack.decode(&payload).unwrap();
                let mode = fields
                    .iter()
                    .find(|f| f.name.as_ref() == b"x-mode")
                    .map(|f| String::from_utf8_lossy(&f.value).into_owned())
                    .unwrap_or_default();
                respond(s, stream, &mode, gate)?;
            }
            _ => {}
        }
    }
}

struct Env {
    _dir: tempfile::TempDir,
    veil: VeilProcess,
    ports: Ports,
    gate: Arc<Gate>,
}

/// 素の h2c の上流への `/h2c` だけのルート
fn env() -> Env {
    env_with(false)
}

/// [`env`] の、TLS の待ち受けで kTLS を使う版（`ktls`）。kTLS を使えなければ接続を断る
fn env_with(ktls: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let gate = Arc::new(Gate::default());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    let upstream_gate = gate.clone();
    std::thread::spawn(move || {
        for mut s in incoming.flatten() {
            let gate = upstream_gate.clone();
            std::thread::spawn(move || {
                let _ = serve(&mut s, &gate);
            });
        }
    });
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    if ktls {
        config = config.replace(
            "ktls_enabled = false",
            "ktls_enabled = true\nktls_fallback_enabled = false",
        );
    }
    config.push_str(&format!(
        "[[route]]\n[route.conditions]\npath = \"/h2c\"\n[route.action]\ntype = \"Proxy\"\n\
         url = \"http://127.0.0.1:{port}/\"\nuse_h2c = true\n"
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        gate,
    }
}

/// HTTP/1.1 のクライアント（平文か TLS）と、そこまでに届いた生のバイト列
struct H1<'a> {
    veil: &'a VeilProcess,
    io: Box<dyn Io>,
    raw: Vec<u8>,
}

impl<'a> H1<'a> {
    /// `tls` なら `ports.tls` へ rustls でつなぐ（どちらの書き込みの道も通る）。`extra` は見出しの追加の行
    fn get(ports: Ports, veil: &'a VeilProcess, tls: bool, extra: &str) -> Self {
        let port = if tls { ports.tls } else { ports.clear };
        let mut sock = connect_local(port, Duration::from_secs(5)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let request =
            format!("GET /h2c HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\r\n");
        let mut io: Box<dyn Io> = if tls {
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let mut conn =
                rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name)
                    .unwrap();
            while conn.is_handshaking() {
                conn.complete_io(&mut sock).unwrap();
            }
            sock.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            Box::new(rustls::StreamOwned::new(conn, sock))
        } else {
            sock.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            Box::new(sock)
        };
        io.write_all(request.as_bytes()).unwrap();
        io.flush().unwrap();
        Self {
            veil,
            io,
            raw: Vec::new(),
        }
    }

    /// 1 回読む。閉じていれば偽（TLS の close_notify の無い切断も閉じた扱い）
    fn read(&mut self) -> bool {
        let mut chunk = vec![0u8; 64 * KIB];
        match self.io.read(&mut chunk) {
            Ok(0) => false,
            Ok(n) => {
                self.raw.extend_from_slice(&chunk[..n]);
                true
            }
            Err(e) => matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    }

    /// `done` が真になるまで読む
    fn until(&mut self, what: &str, done: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(&self.raw) {
            assert!(
                self.read() && Instant::now() < deadline,
                "{what} did not arrive: {} bytes, ending {:?}\n{}",
                self.raw.len(),
                String::from_utf8_lossy(&self.raw[self.raw.len().saturating_sub(64)..]),
                self.veil.log()
            );
        }
    }

    fn until_close(&mut self) {
        let deadline = Instant::now() + WAIT;
        while self.read() {
            assert!(Instant::now() < deadline, "the response did not end");
        }
    }

    /// (小文字にした見出し, 本文。chunked なら枠のまま)
    fn split(&self) -> (String, &[u8]) {
        let end = self
            .raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no response head in {} bytes", self.raw.len()));
        (
            String::from_utf8_lossy(&self.raw[..end]).to_ascii_lowercase(),
            &self.raw[end + 4..],
        )
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// chunked の本文を解いた物
struct Chunked {
    body: Vec<u8>,
    /// 大きさ 0 でない塊の数
    chunks: usize,
    /// 最後の塊より後ろ（トレーラーの行と空行）
    trailer_part: String,
}

/// 塊の形を厳密に解く。最後の塊まで届いていなければ・形が崩れていれば `Err`
fn dechunk(mut raw: &[u8]) -> Result<Chunked, String> {
    let (mut body, mut chunks) = (Vec::new(), 0);
    loop {
        let line = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("no chunk size line")?;
        let size = std::str::from_utf8(&raw[..line])
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .ok_or("a bad chunk size line")?;
        raw = &raw[line + 2..];
        if size == 0 {
            let trailer_part = String::from_utf8_lossy(raw).into_owned();
            if trailer_part != "\r\n" && !trailer_part.ends_with("\r\n\r\n") {
                return Err(format!("the last chunk is not finished: {trailer_part:?}"));
            }
            return Ok(Chunked {
                body,
                chunks,
                trailer_part,
            });
        }
        if raw.len() < size + 2 || &raw[size..size + 2] != b"\r\n" {
            return Err(format!("a chunk of {size} bytes is cut off or not closed"));
        }
        body.extend_from_slice(&raw[..size]);
        chunks += 1;
        raw = &raw[size + 2..];
    }
}

/// 最初の塊を受けたら合図し、閉じるまで読んで chunked の本文を解く
fn burst_exchange<'a>(env: &'a Env, tls: bool, mode: &str) -> (H1<'a>, Result<Chunked, String>) {
    let mut r = H1::get(env.ports, &env.veil, tls, &format!("x-mode: {mode}\r\n"));
    r.until("the first chunk", |raw| contains(raw, b"first"));
    env.gate.open();
    r.until_close();
    let (head, body) = r.split();
    assert!(
        head.contains("\r\ntransfer-encoding: chunked"),
        "tls={tls} {mode}: {head}"
    );
    let decoded = dechunk(body);
    (r, decoded)
}

fn burst_body(used: usize) -> Vec<u8> {
    [b"first".to_vec(), burst_frames()[..used].concat()].concat()
}

/// 上流を待つ間、塊の終わりの改行まで届いている（次の塊まで持ち越さない）
#[test]
fn b1363_h1_a_chunk_is_closed_before_the_upstream_sends_more() {
    let env = env();
    for tls in [false, true] {
        let mut r = H1::get(env.ports, &env.veil, tls, "x-mode: sse\r\n");
        r.until("the closed first event", |raw| {
            raw.ends_with(b"data: 1\n\n\r\n")
        });
        env.gate.open();
        r.until_close();
        assert_eq!(
            String::from_utf8_lossy(r.split().1),
            "9\r\ndata: 1\n\n\r\n9\r\ndata: 2\n\n\r\n0\r\n\r\n",
            "tls={tls}"
        );
    }
}

/// 上流が 1 回の書き込みで送った 8 個の DATA は、上流のフレームより少ない塊にまとめて書く
#[test]
fn b1363_h1_frames_sent_at_once_are_written_as_fewer_chunks() {
    let env = env();
    for tls in [false, true] {
        let (_, decoded) = burst_exchange(&env, tls, "burst");
        let decoded = decoded.unwrap_or_else(|e| panic!("tls={tls}: {e}\n{}", env.veil.log()));
        assert!(decoded.body == burst_body(8), "tls={tls}: the body differs");
        // 上流の DATA は「first」と 8 個の 9 個
        assert!(
            decoded.chunks < 9,
            "tls={tls}: {} chunks for 9 upstream DATA frames",
            decoded.chunks
        );
        assert_eq!(decoded.trailer_part, "\r\n", "tls={tls}");
    }
}

/// データと同じ書き込みで届いたトレーラーは、本文の後ろに残る
#[test]
fn b1363_h1_trailers_sent_with_the_data_are_kept() {
    let env = env();
    for tls in [false, true] {
        let (_, decoded) = burst_exchange(&env, tls, "trailers");
        let decoded = decoded.unwrap_or_else(|e| panic!("tls={tls}: {e}\n{}", env.veil.log()));
        assert!(decoded.body == burst_body(3), "tls={tls}: the body differs");
        // 「first」は合図の前に、残りは後に届くので、塊は 2 つ以上
        assert!(decoded.chunks >= 2, "tls={tls}: {} chunks", decoded.chunks);
        assert_eq!(
            decoded.trailer_part, "x-checksum: abc123\r\n\r\n",
            "tls={tls}"
        );
    }
}

/// データと同じ書き込みで届いたリセットは、切れた応答のまま（正常な終わりに見せない）
#[test]
fn b1363_h1_a_reset_sent_with_the_data_does_not_look_complete() {
    let env = env();
    for tls in [false, true] {
        let (r, decoded) = burst_exchange(&env, tls, "reset");
        assert!(decoded.is_err(), "tls={tls}: a complete response");
        assert!(!r.raw.ends_with(b"0\r\n\r\n"), "tls={tls}");
    }
}

/// 約束した長さを超える分は、まとめの途中からでも書かない（B-414）
#[test]
fn b1363_h1_bytes_beyond_the_declared_length_are_not_written() {
    let env = env();
    let (before, after) = over_frames();
    // 約束の中に収まるのは、合図の後の 4 個のうち最初の 2 個まで
    let expected = [before.concat(), after[..2].concat()].concat();
    for tls in [false, true] {
        let mut r = H1::get(env.ports, &env.veil, tls, "x-mode: over\r\n");
        let first = before.concat().len();
        r.until("the part before the signal", |raw| {
            raw.windows(4)
                .position(|w| w == b"\r\n\r\n")
                .is_some_and(|i| raw.len() - (i + 4) >= first)
        });
        env.gate.open();
        r.until_close();
        let (head, body) = r.split();
        assert!(
            head.contains(&format!("\r\ncontent-length: {DECLARED}")),
            "tls={tls}: {head}"
        );
        assert!(
            body.len() == expected.len() && body == expected,
            "tls={tls}: {} body bytes (declared {DECLARED}, expected {})",
            body.len(),
            expected.len()
        );
    }
}

/// 1 MiB の応答が、長さの有る・無い・トレーラー付きのどれも 1 バイトも違わずに届く
#[test]
fn b1363_h1_large_responses_arrive_unchanged() {
    let env = b1353::env();
    const LEN: usize = MIB;
    for tls in [false, true] {
        for flags in ["l", "", "T"] {
            let case = format!("tls={tls} flags={flags:?}");
            let extra = format!("x-len: {LEN}\r\nx-flags: {flags}\r\n");
            let mut r = H1::get(env.ports, &env.veil, tls, &extra);
            r.until_close();
            let (head, body) = r.split();
            assert!(head.starts_with("http/1.1 200"), "{case}: {head}");
            if flags == "l" {
                assert!(
                    head.contains(&format!("\r\ncontent-length: {LEN}")),
                    "{case}: {head}"
                );
                b1353::check_body(body, LEN).unwrap_or_else(|e| panic!("{case}: {e}"));
                continue;
            }
            assert!(
                head.contains("\r\ntransfer-encoding: chunked"),
                "{case}: {head}"
            );
            let decoded =
                dechunk(body).unwrap_or_else(|e| panic!("{case}: {e}\n{}", env.veil.log()));
            b1353::check_body(&decoded.body, LEN).unwrap_or_else(|e| panic!("{case}: {e}"));
            if flags == "T" {
                assert!(
                    decoded.trailer_part.contains("x-checksum: abc123\r\n"),
                    "{case}: {:?}",
                    decoded.trailer_part
                );
            } else {
                assert_eq!(decoded.trailer_part, "\r\n", "{case}");
            }
        }
    }
}

/// 読んだ暗号文を残すソケット（TLS の記録の長さを見る）
struct Tap {
    sock: TcpStream,
    seen: Arc<Mutex<Vec<u8>>>,
}

impl Read for Tap {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.sock.read(buf)?;
        self.seen.lock().unwrap().extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

impl Write for Tap {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.sock.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

/// TLS の記録の中身の長さ（記録の頭の 5 バイトより後ろ）
fn record_lengths(mut raw: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    while raw.len() >= 5 {
        let len = usize::from(u16::from_be_bytes([raw[3], raw[4]]));
        out.push(len);
        raw = raw.get(5 + len..).unwrap_or_default();
    }
    out
}

/// kTLS の送信（束を 1 回の SENDMSG で送る）でも、塊はその書きで閉じる。区切りごとには書かないので、塊の終わりの改行
/// だけの TLS の記録は出ない
fn ktls_a_chunk_is_closed_in_one_write(env: &Env) {
    let mut sock = connect_local(env.ports.tls, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut tap = Tap {
        sock,
        seen: seen.clone(),
    };
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut tap).unwrap();
    }
    assert_eq!(
        conn.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    tap.sock
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut io = rustls::StreamOwned::new(conn, tap);
    io.write_all(
        b"GET /h2c HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-mode: sse\r\n\r\n",
    )
    .unwrap();
    io.flush().unwrap();
    let mut r = H1 {
        veil: &env.veil,
        io: Box::new(io),
        raw: Vec::new(),
    };
    r.until("the closed first event", |raw| {
        raw.ends_with(b"data: 1\n\n\r\n")
    });
    env.gate.open();
    r.until_close();
    assert_eq!(
        String::from_utf8_lossy(r.split().1),
        "9\r\ndata: 1\n\n\r\n9\r\ndata: 2\n\n\r\n0\r\n\r\n"
    );
    // TLS 1.3 の 2 バイトの平文の記録は 19 バイト（型 1 + タグ 16）。close_notify の 1 つだけ
    let lengths = record_lengths(&seen.lock().unwrap());
    let short = lengths.iter().filter(|&&n| n == 19).count();
    assert!(
        short <= 1,
        "{short} records of 2 bytes of plaintext: {lengths:?}"
    );
}

/// kTLS の送信で、読み始めを遅らせて部分書きになる大きい応答も、1 バイトも欠けず、chunked の枠が正しい
fn ktls_slow_reader_gets_everything() {
    let env = b1353::env_with(true);
    const LEN: usize = 16 * MIB;
    for flags in ["", "l"] {
        let extra = format!("x-len: {LEN}\r\nx-flags: {flags}\r\n");
        let mut r = H1::get(env.ports, &env.veil, true, &extra);
        std::thread::sleep(Duration::from_secs(1));
        let deadline = Instant::now() + 6 * WAIT;
        while r.read() {
            assert!(
                Instant::now() < deadline,
                "flags={flags:?}: {} bytes",
                r.raw.len()
            );
        }
        let (head, body) = r.split();
        assert!(head.starts_with("http/1.1 200"), "flags={flags:?}: {head}");
        if flags == "l" {
            b1353::check_body(body, LEN).unwrap_or_else(|e| panic!("flags={flags:?}: {e}"));
        } else {
            let decoded = dechunk(body).unwrap_or_else(|e| panic!("{e}\n{}", env.veil.log()));
            b1353::check_body(&decoded.body, LEN).unwrap_or_else(|e| panic!("{e}"));
        }
    }
}

/// kTLS の待ち受けでも、塊はその書きで閉じ、届いている断片はまとめ、遅い読み手にも本文が欠けずに届く
#[test]
fn b1363_ktls_h1_batches_are_closed_coalesced_and_complete() {
    if !ktls_case_runs() {
        return;
    }
    let env = env_with(true);
    ktls_a_chunk_is_closed_in_one_write(&env);
    let (_, decoded) = burst_exchange(&env, true, "burst");
    let decoded = decoded.unwrap_or_else(|e| panic!("{e}\n{}", env.veil.log()));
    assert!(decoded.body == burst_body(8), "the body differs");
    assert!(decoded.chunks < 9, "{} chunks", decoded.chunks);
    ktls_slow_reader_gets_everything();
}

/// HTTP/2 の下流は、大きい応答も途中で切れた応答も今までどおり
#[test]
fn b1363_h2_downstream_responses_are_unchanged() {
    let env = b1353::env();
    for flags in ["l", ""] {
        for proto in [Proto::H2Tls, Proto::H2c] {
            let case = format!("{proto:?} flags={flags:?}");
            let r = b1353::get(&env, proto, "/h2c", MIB, flags);
            assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
            b1353::check_body(&r.body, MIB).unwrap_or_else(|e| panic!("{case}: {e}"));
        }
    }
    let r = b1353::h2_get(&env, "/h2c", MIB, "xl");
    assert_eq!(r.status, 200);
    assert!(r.end.is_err(), "ended after {} bytes", r.received);
    assert!(r.received <= MIB / 2, "{}", r.received);
}
