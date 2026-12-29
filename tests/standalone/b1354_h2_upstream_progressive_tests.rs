//! B-1354: HTTP/2 の上流（h2c・ALPN で h2 を選ぶ TLS）の、少しずつ届く応答（SSE・gRPC の server streaming）が、
//! 集め終わる前にクライアントへ届く事。長さを約束した応答・1 回で全部届く応答・本文の全体が要るルートは、今までどおり
//! まとめて送る事。
//!
//! 偽の上流はフレームを直接書き、書き込みの区切りを決める。続きは試験の合図（[`Gate`]）まで送らないので、合図の前に
//! クライアントが受けた物は、応答が終わる前に届いた物。
// 理由付き allow: 試験の上流・クライアントの同期 I/O（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::h2_raw_client::{frame, h2_open, Io, H2};
use super::standalone::parity::*;
use super::standalone::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use veil::http2::hpack::HpackDecoder;

/// クライアントが待つ期限。ここまでに届かなければ、上流が続きを送るのを待っている
const WAIT: Duration = Duration::from_secs(10);
/// 「まだ何も届かない」を見る間
const SILENT: Duration = Duration::from_millis(500);
/// 2 つに分けて送る本文の 1 つ分
const PART: usize = 2048;
const MSG1: &[u8] = b"\x00\x00\x00\x00\x05first";
const MSG2: &[u8] = b"\x00\x00\x00\x00\x06second";

/// 上流が続きを送る合図
#[derive(Default)]
pub(super) struct Gate {
    opened: Mutex<usize>,
    cv: Condvar,
    /// 上流が受けた RST_STREAM の数
    resets: std::sync::atomic::AtomicUsize,
}

impl Gate {
    pub(super) fn open(&self) {
        *self.opened.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// 合図を 1 つ受けるまで待つ（クライアントの期限より長い）
    fn wait(&self) {
        let opened = self.opened.lock().unwrap();
        let (mut opened, _) = self
            .cv
            .wait_timeout_while(opened, 3 * WAIT, |n| *n == 0)
            .unwrap();
        *opened = opened.saturating_sub(1);
    }
}

/// 応答の HEADERS。`status` が偽ならトレーラー
fn headers_frame(out: &mut Vec<u8>, stream: u32, end: bool, status: bool, fields: &[(&str, &str)]) {
    // HPACK: `:status: 200` と、索引に入れない名前と値の組（どれも 127 バイト未満）
    let mut block = if status { vec![0x88] } else { Vec::new() };
    literals(&mut block, fields);
    frame(out, 1, if end { 0x5 } else { 0x4 }, stream, &block);
}

fn literals(block: &mut Vec<u8>, fields: &[(&str, &str)]) {
    for (name, value) in fields {
        block.push(0);
        for part in [name, value] {
            block.push(part.len() as u8);
            block.extend_from_slice(part.as_bytes());
        }
    }
}

fn data_frame(out: &mut Vec<u8>, stream: u32, end: bool, data: &[u8]) {
    frame(out, 0, u8::from(end), stream, data);
}

fn send<I: Write>(io: &mut I, out: &[u8]) -> std::io::Result<()> {
    io.write_all(out)?;
    io.flush()
}

/// 要求の `x-mode` の応答を返す。`Vec` に積んだ分は 1 回の書き込みで送る
fn respond<I: Write>(io: &mut I, stream: u32, mode: &str, gate: &Gate) -> std::io::Result<()> {
    let sse = ("content-type", "text/event-stream");
    let bytes = ("content-type", "application/octet-stream");
    let (first, last) = ([b'a'; PART], [b'b'; PART]);
    let mut out = Vec::new();
    match mode {
        "sse" => {
            headers_frame(&mut out, stream, false, true, &[sse]);
            data_frame(&mut out, stream, false, b"data: 1\n\n");
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, true, b"data: 2\n\n");
        }
        "grpc" => {
            let grpc = ("content-type", "application/grpc");
            headers_frame(&mut out, stream, false, true, &[grpc]);
            data_frame(&mut out, stream, false, MSG1);
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, false, MSG2);
            headers_frame(&mut out, stream, true, false, &[("grpc-status", "0")]);
        }
        "head" => {
            headers_frame(&mut out, stream, false, true, &[bytes]);
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, true, b"late");
        }
        // ネイティブの gRPC の失敗の終わり方（`grpc13`）と gRPC-Web の 2 つに分けた本文
        "grpc13" | "grpcweb" => {
            let kind = if mode == "grpc13" {
                "application/grpc"
            } else {
                "application/grpc-web+proto"
            };
            headers_frame(&mut out, stream, false, true, &[("content-type", kind)]);
            data_frame(&mut out, stream, false, MSG1);
            send(io, &out)?;
            gate.wait();
            out.clear();
            if mode == "grpc13" {
                headers_frame(&mut out, stream, true, false, &[("grpc-status", "13")]);
            } else {
                data_frame(&mut out, stream, true, MSG2);
            }
        }
        // 見出しだけを送り、合図の後にストリームをリセットする
        "head-reset" => {
            headers_frame(&mut out, stream, false, true, &[bytes]);
            send(io, &out)?;
            gate.wait();
            out.clear();
            frame(&mut out, 3, 0, stream, &2u32.to_be_bytes());
        }
        // 本文の無い応答の見出し（`no-content` は 204）を END_STREAM 無しで送り、合図の後に空の DATA で終える
        "empty-end" | "no-content" => {
            if mode == "no-content" {
                // HPACK の静的表の 9 番（`:status: 204`）
                frame(&mut out, 1, 0x4, stream, &[0x89]);
            } else {
                headers_frame(&mut out, stream, false, true, &[bytes]);
            }
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, true, b"");
        }
        // `length`: 長さを約束して 2 つに分ける。`plain`: 長さを付けない圧縮の対象の型を 2 つに分ける
        "length" | "plain" => {
            if mode == "length" {
                let total = (2 * PART).to_string();
                let fields = [bytes, ("content-length", total.as_str())];
                headers_frame(&mut out, stream, false, true, &fields);
            } else {
                let plain = ("content-type", "text/plain");
                headers_frame(&mut out, stream, false, true, &[plain]);
            }
            data_frame(&mut out, stream, false, &first);
            send(io, &out)?;
            gate.wait();
            out.clear();
            data_frame(&mut out, stream, true, &last);
        }
        _ => {
            headers_frame(&mut out, stream, false, true, &[bytes]);
            data_frame(&mut out, stream, true, b"small");
        }
    }
    send(io, &out)
}

/// 偽の上流の 1 接続
fn serve<I: Read + Write>(io: &mut I, gate: &Gate) -> std::io::Result<()> {
    let mut preface = [0u8; 24];
    io.read_exact(&mut preface)?;
    let mut out = Vec::new();
    frame(&mut out, 4, 0, 0, b"");
    send(io, &out)?;
    let mut hpack = HpackDecoder::new(4096);
    let mut modes: HashMap<u32, String> = HashMap::new();
    loop {
        let mut h = [0u8; 9];
        io.read_exact(&mut h)?;
        let mut payload = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
        io.read_exact(&mut payload)?;
        let (kind, flags) = (h[3], h[4]);
        let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
        match kind {
            // SETTINGS・PING の返事
            4 | 6 if flags & 1 == 0 => {
                let mut out = Vec::new();
                let echo: &[u8] = if kind == 6 { &payload } else { b"" };
                frame(&mut out, kind, 1, 0, echo);
                send(io, &out)?;
            }
            1 => {
                let fields = hpack.decode(&payload).unwrap();
                let mode = fields
                    .iter()
                    .find(|f| f.name.as_ref() == b"x-mode")
                    .map(|f| String::from_utf8_lossy(&f.value).into_owned())
                    .unwrap_or_default();
                if flags & 1 != 0 {
                    respond(io, stream, &mode, gate)?;
                } else {
                    modes.insert(stream, mode);
                }
            }
            0 if flags & 1 != 0 => {
                if let Some(mode) = modes.remove(&stream) {
                    respond(io, stream, &mode, gate)?;
                }
            }
            3 => {
                gate.resets
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

pub(super) fn spawn_upstream(tls: Option<Arc<rustls::ServerConfig>>, gate: Arc<Gate>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut s in incoming.flatten() {
            let (tls, gate) = (tls.clone(), gate.clone());
            std::thread::spawn(move || {
                let _ = match tls {
                    None => serve(&mut s, &gate),
                    Some(config) => {
                        let conn = rustls::ServerConnection::new(config).unwrap();
                        serve(&mut rustls::StreamOwned::new(conn, s), &gate)
                    }
                };
            });
        }
    });
    port
}

struct Env {
    _dir: tempfile::TempDir,
    veil: VeilProcess,
    ports: Ports,
    gate: Arc<Gate>,
}

/// `/h2c`・`/tls`（上流の形）と、h2c の上流への `/zip`（圧縮）・`/full`（`buffering = "full"`）
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let gate = Arc::new(Gate::default());
    let clear = spawn_upstream(None, gate.clone());
    let (server, ca) = upstream_tls_server_config(dir.path());
    let mut server = (*server).clone();
    server.alpn_protocols = vec![b"h2".to_vec()];
    let tls = spawn_upstream(Some(Arc::new(server)), gate.clone());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let h2c = format!("http://127.0.0.1:{clear}/");
    for (path, url, extra) in [
        ("/h2c", h2c.clone(), "use_h2c = true\n".to_string()),
        (
            "/tls",
            format!("https://127.0.0.1:{tls}/"),
            format!("tls_ca = \"{}\"\n", tp(&ca)),
        ),
        (
            "/zip",
            h2c.clone(),
            "use_h2c = true\n[route.compression]\nenabled = true\n".to_string(),
        ),
        (
            "/full",
            h2c.clone(),
            "use_h2c = true\n[route.buffering]\nmode = \"full\"\n".to_string(),
        ),
    ] {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Proxy\"\n\
             url = \"{url}\"\n{extra}"
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        gate,
    }
}

type Fields = Vec<(Vec<u8>, Vec<u8>)>;

fn value<'a>(fields: &'a Fields, name: &str) -> Option<&'a [u8]> {
    fields
        .iter()
        .find(|(n, _)| n == name.as_bytes())
        .map(|(_, v)| v.as_slice())
}

/// HTTP/2（TLS）のクライアントの 1 ストリームと、そこまでに届いた物
struct H2Resp<'a> {
    env: &'a Env,
    client: H2<Box<dyn Io>>,
    head: Fields,
    body: Vec<u8>,
    trailers: Fields,
    ended: bool,
}

impl<'a> H2Resp<'a> {
    fn open(env: &'a Env) -> Self {
        Self {
            env,
            client: h2_open(env.ports, true, 1 << 20, 1 << 20),
            head: Vec::new(),
            body: Vec::new(),
            trailers: Vec::new(),
            ended: false,
        }
    }

    fn get(env: &'a Env, path: &str, mode: &str) -> Self {
        let mut r = Self::open(env);
        let mut extra = Vec::new();
        literals(&mut extra, &[("x-mode", mode), ("accept-encoding", "zstd")]);
        r.client.get_with(1, path, &extra);
        r
    }

    /// 次の HEADERS か DATA を受ける
    fn step(&mut self, what: &str) {
        let deadline = Instant::now() + WAIT;
        let f = loop {
            match self.client.next().unwrap() {
                Some(f) if f.stream == 1 && matches!(f.kind, 0 | 1 | 3) => break f,
                _ => {}
            }
            assert!(
                Instant::now() < deadline,
                "{what} did not arrive (status {:?}, {} body bytes)\n{}",
                value(&self.head, ":status"),
                self.body.len(),
                self.env.veil.log()
            );
        };
        match f.kind {
            0 => self.body.extend_from_slice(&f.payload),
            1 if self.head.is_empty() => self.head = self.client.fields(&f.payload),
            1 => self.trailers = self.client.fields(&f.payload),
            _ => panic!("{what}: the stream was reset\n{}", self.env.veil.log()),
        }
        self.ended |= f.flags & 1 != 0;
    }

    fn until_head(&mut self) {
        while self.head.is_empty() {
            self.step("the response head");
        }
        assert_eq!(value(&self.head, ":status"), Some(&b"200"[..]));
    }

    fn until_body(&mut self, len: usize) {
        self.until_head();
        while self.body.len() < len {
            assert!(!self.ended, "the response ended early");
            self.step("the first part of the body");
        }
    }

    fn until_end(&mut self) {
        self.until_head();
        while !self.ended {
            self.step("the end of the response");
        }
    }

    /// [`SILENT`] の間、このストリームに何も届かない
    fn assert_silent(&mut self) {
        let deadline = Instant::now() + SILENT;
        while Instant::now() < deadline {
            if let Some(f) = self.client.next().unwrap() {
                assert!(
                    f.stream != 1 || !matches!(f.kind, 0 | 1 | 3),
                    "a frame of type {} arrived before the whole response",
                    f.kind
                );
            }
        }
    }
}

/// HTTP/1.1 のクライアント（平文）と、そこまでに届いた生のバイト列
struct H1Resp<'a> {
    env: &'a Env,
    s: TcpStream,
    raw: Vec<u8>,
}

impl<'a> H1Resp<'a> {
    fn get(env: &'a Env, path: &str, mode: &str) -> Self {
        Self::request(env, "GET", path, mode)
    }

    fn request(env: &'a Env, method: &str, path: &str, mode: &str) -> Self {
        Self::request_as(env, method, path, "1.1", mode)
    }

    fn request_as(env: &'a Env, method: &str, path: &str, version: &str, mode: &str) -> Self {
        let mut s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let request = format!(
            "{method} {path} HTTP/{version}\r\nHost: localhost\r\nConnection: close\r\nx-mode: {mode}\r\n\
             Accept-Encoding: zstd\r\n\r\n"
        );
        s.write_all(request.as_bytes()).unwrap();
        Self {
            env,
            s,
            raw: Vec::new(),
        }
    }

    /// 1 回読む。閉じていれば偽
    fn read(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        match self.s.read(&mut chunk) {
            Ok(0) => false,
            Ok(n) => {
                self.raw.extend_from_slice(&chunk[..n]);
                true
            }
            Err(e) => {
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ),
                    "{e}"
                );
                true
            }
        }
    }

    fn until(&mut self, what: &str, needle: &[u8]) {
        let deadline = Instant::now() + WAIT;
        while !self.raw.windows(needle.len()).any(|w| w == needle) {
            assert!(
                self.read() && Instant::now() < deadline,
                "{what} did not arrive: {:?}\n{}",
                String::from_utf8_lossy(&self.raw),
                self.env.veil.log()
            );
        }
    }

    fn until_close(&mut self) {
        let deadline = Instant::now() + WAIT;
        while self.read() {
            assert!(Instant::now() < deadline, "the response did not end");
        }
    }

    fn assert_silent(&mut self) {
        let deadline = Instant::now() + SILENT;
        while Instant::now() < deadline {
            assert!(self.read(), "closed: {}", self.env.veil.log());
        }
        assert!(
            self.raw.is_empty(),
            "{} bytes arrived before the whole response",
            self.raw.len()
        );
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

/// HTTP/2 の下流の SSE の GET: 上流が待っている間に、見出しと最初のイベントが届く
fn h2_sse_arrives_while_the_upstream_waits(env: &Env, path: &str) {
    let mut r = H2Resp::get(env, path, "sse");
    r.until_body(9);
    assert_eq!(r.body, b"data: 1\n\n", "{path}");
    assert!(!r.ended, "{path}");
    assert_eq!(value(&r.head, "content-encoding"), None, "{path}");
    env.gate.open();
    r.until_end();
    assert_eq!(r.body, b"data: 1\n\ndata: 2\n\n", "{path}");
}

/// h2c の上流の SSE（圧縮を有効にしたルートでも同じ）
#[test]
fn b1354_h2_sse_get_is_delivered_while_the_upstream_waits() {
    let env = env();
    for path in ["/h2c", "/zip"] {
        h2_sse_arrives_while_the_upstream_waits(&env, path);
    }
}

/// TLS の HTTP/2 の上流の SSE
#[test]
fn b1354_h2_sse_get_over_a_tls_h2_upstream_is_delivered_while_the_upstream_waits() {
    let env = env();
    h2_sse_arrives_while_the_upstream_waits(&env, "/tls");
}

/// gRPC の server streaming の形（要求は 1 メッセージで、HEADERS と END_STREAM 付きの DATA が 1 回で届く）
#[test]
fn b1354_h2_grpc_server_stream_is_delivered_while_the_upstream_waits() {
    let env = env();
    for path in ["/h2c", "/tls", "/zip"] {
        let mut r = H2Resp::open(&env);
        // HPACK: `:method: POST`・`:scheme: https`・`:path`・`:authority: localhost`
        let mut block = vec![0x83, 0x87, 0x04, path.len() as u8];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(b"\x01\x09localhost");
        literals(
            &mut block,
            &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("x-mode", "grpc"),
                ("accept-encoding", "zstd"),
            ],
        );
        let mut out = Vec::new();
        frame(&mut out, 1, 0x4, 1, &block);
        data_frame(&mut out, 1, true, b"\x00\x00\x00\x00\x03req");
        r.client.send(&out);

        r.until_body(MSG1.len());
        assert_eq!(r.body, MSG1, "{path}");
        assert!(!r.ended, "{path}");
        env.gate.open();
        r.until_end();
        assert_eq!(r.body, [MSG1, MSG2].concat(), "{path}");
        assert_eq!(value(&r.trailers, "grpc-status"), Some(&b"0"[..]), "{path}");
    }
}

/// HTTP/1.1 の下流から h2c の上流の SSE: chunked で、上流が待っている間に最初のイベントが届く
#[test]
fn b1354_h1_sse_get_over_h2c_is_delivered_while_the_upstream_waits() {
    let env = env();
    for path in ["/h2c", "/zip"] {
        let mut r = H1Resp::get(&env, path, "sse");
        r.until("the first event", b"data: 1\n\n");
        assert!(
            r.split().0.contains("\r\ntransfer-encoding: chunked"),
            "{path}: {}",
            r.split().0
        );
        env.gate.open();
        r.until_close();
        let (_, body) = r.split();
        assert_eq!(
            String::from_utf8_lossy(body),
            "9\r\ndata: 1\n\n\r\n9\r\ndata: 2\n\n\r\n0\r\n\r\n",
            "{path}"
        );
    }
}

/// 上流が HEADERS だけを送って待つ間に、クライアントが見出しを受ける
#[test]
fn b1354_the_response_head_is_delivered_before_any_body() {
    let env = env();
    for path in ["/h2c", "/tls"] {
        let mut r = H2Resp::get(&env, path, "head");
        r.until_head();
        assert!(r.body.is_empty() && !r.ended, "{path}");
        env.gate.open();
        r.until_end();
        assert_eq!(r.body, b"late", "{path}");
    }
    let mut r = H1Resp::get(&env, "/h2c", "head");
    r.until("the response head", b"\r\n\r\n");
    assert!(r.split().1.is_empty());
    env.gate.open();
    r.until_close();
    assert_eq!(
        String::from_utf8_lossy(r.split().1),
        "4\r\nlate\r\n0\r\n\r\n"
    );
}

/// 長さを約束した応答は分かれて届いてもまとめて、1 回で全部届く応答はそのまま送る
#[test]
fn b1354_a_response_with_a_length_or_whole_at_once_is_sent_in_one_piece() {
    let env = env();
    let whole = [[b'a'; PART], [b'b'; PART]].concat();
    for path in ["/h2c", "/tls"] {
        let mut r = H2Resp::get(&env, path, "length");
        r.assert_silent();
        env.gate.open();
        r.until_end();
        assert_eq!(r.body, whole, "{path}");

        let mut r = H2Resp::get(&env, path, "one");
        r.until_end();
        assert_eq!(r.body, b"small", "{path}");
    }
    let mut r = H1Resp::get(&env, "/h2c", "length");
    r.assert_silent();
    env.gate.open();
    r.until_close();
    let (head, body) = r.split();
    assert!(head.contains("\r\ncontent-length: 4096"), "{head}");
    assert!(!head.contains("transfer-encoding"), "{head}");
    assert_eq!(body, whole);

    let mut r = H1Resp::get(&env, "/h2c", "one");
    r.until_close();
    let (head, body) = r.split();
    assert!(head.contains("\r\ncontent-length: 5"), "{head}");
    assert!(!head.contains("transfer-encoding"), "{head}");
    assert_eq!(body, b"small");
}

/// 本文の全体が要るルート（圧縮の対象の型・`buffering = "full"`）は、分かれて届く応答も集めてから送る
#[test]
fn b1354_routes_that_need_the_whole_body_still_collect_it() {
    let env = env();
    let whole = [[b'a'; PART], [b'b'; PART]].concat();
    let decode = |path: &str, encoded: bool, body: &[u8]| {
        assert_eq!(encoded, path == "/zip", "{path}");
        if !encoded {
            return body.to_vec();
        }
        let mut plain = Vec::new();
        zstd::stream::copy_decode(body, &mut plain).unwrap();
        plain
    };
    for path in ["/zip", "/full"] {
        let mut r = H2Resp::get(&env, path, "plain");
        r.assert_silent();
        env.gate.open();
        r.until_end();
        let encoded = value(&r.head, "content-encoding") == Some(b"zstd");
        assert_eq!(decode(path, encoded, &r.body), whole, "{path}");

        let mut r = H1Resp::get(&env, path, "plain");
        r.assert_silent();
        env.gate.open();
        r.until_close();
        let (head, body) = r.split();
        assert!(head.contains("\r\ncontent-length: "), "{path}: {head}");
        let encoded = head.contains("\r\ncontent-encoding: zstd");
        assert_eq!(decode(path, encoded, body), whole, "{path}");
    }
}

/// HTTP/1.1 の下流: ネイティブの gRPC は終わりまで集めて返し、`grpc-status` は応答ヘッダに在る。gRPC-Web（トレーラーを
/// 本文の中に持つ）は、終わりを待たずに届ける
fn h1_native_grpc_is_collected(env: &Env, path: &str) {
    let mut r = H1Resp::get(env, path, "grpc13");
    r.assert_silent();
    env.gate.open();
    r.until_close();
    let (head, body) = r.split();
    assert!(head.contains("\r\ngrpc-status: 13\r\n"), "{path}: {head}");
    assert!(
        head.contains("\r\ncontent-length: 10\r\n"),
        "{path}: {head}"
    );
    assert!(!head.contains("transfer-encoding"), "{path}: {head}");
    assert_eq!(body, MSG1, "{path}");

    let mut r = H1Resp::get(env, path, "grpcweb");
    r.until("the first message", MSG1);
    env.gate.open();
    r.until_close();
    assert!(
        r.split().0.contains("\r\ntransfer-encoding: chunked"),
        "{path}: {}",
        r.split().0
    );
}

#[test]
fn b1354_h1_native_grpc_keeps_grpc_status_in_the_head() {
    h1_native_grpc_is_collected(&env(), "/h2c");
}

/// 本文の無い応答の組（メソッド・上流の動き・ステータス）
const BODYLESS: [(&str, &str, &str); 2] =
    [("HEAD", "empty-end", "200"), ("GET", "no-content", "204")];

/// 上流が、これまでの要求のどれにも RST_STREAM を受けていない
fn assert_no_resets(env: &Env) {
    // 上流は届いた順に読むので、後の要求に答えた時には、前のストリームの RST_STREAM も読み終えている
    H1Resp::get(env, "/h2c", "one").until_close();
    std::thread::sleep(SILENT);
    assert_eq!(
        env.gate.resets.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the upstream received RST_STREAM\n{}",
        env.veil.log()
    );
}

/// 本文の無い応答（HEAD の要求・204）は、上流が END_STREAM を後で送っても終わりまで待って返し、上流のストリームを
/// リセットしない: HTTP/1.1 の下流（h2c の上流）
#[test]
fn b1354_bodyless_responses_to_http1_are_not_returned_before_the_end() {
    let env = env();
    for (method, mode, status) in BODYLESS {
        let mut r = H1Resp::request(&env, method, "/h2c", mode);
        // 終わりを待たずに返すなら、この間に上流のストリームを落とす
        std::thread::sleep(SILENT);
        env.gate.open();
        r.until_close();
        let (head, body) = r.split();
        assert!(
            head.starts_with(&format!("http/1.1 {status}")),
            "{method} {mode}: {head}\n{}",
            env.veil.log()
        );
        assert!(!head.contains("transfer-encoding"), "{mode}: {head}");
        assert!(body.is_empty(), "{mode}");
    }
    assert_no_resets(&env);
}

/// 同じ事: HTTP/2 の下流（h2c と TLS の h2 の上流）。上流が終えるまで、何も届かない
#[test]
fn b1354_bodyless_responses_are_not_returned_before_the_end() {
    let env = env();
    for path in ["/h2c", "/tls"] {
        for (method, mode, status) in BODYLESS {
            let mut r = H2Resp::open(&env);
            // HPACK: `:method`（名前は静的表の 2 番）・`:scheme: https`・`:path`・`:authority: localhost`
            let mut block = vec![0x02, method.len() as u8];
            block.extend_from_slice(method.as_bytes());
            block.extend_from_slice(&[0x87, 0x04, path.len() as u8]);
            block.extend_from_slice(path.as_bytes());
            block.extend_from_slice(b"\x01\x09localhost");
            literals(&mut block, &[("x-mode", mode)]);
            let mut out = Vec::new();
            frame(&mut out, 1, 0x5, 1, &block);
            r.client.send(&out);
            r.assert_silent();
            env.gate.open();
            while r.head.is_empty() || !r.ended {
                r.step("the response");
            }
            assert_eq!(
                value(&r.head, ":status"),
                Some(status.as_bytes()),
                "{path} {method} {mode}"
            );
            assert!(r.body.is_empty(), "{path} {mode}");
        }
    }
    for path in ["/h2c", "/tls"] {
        let mut r = H2Resp::get(&env, path, "one");
        r.until_end();
    }
    assert_no_resets(&env);
}

/// Wasm のルートの台: `/pause`（応答ヘッダの段で上流 `hold` へ `http_call` を出して待つ）・`/pass`（何もしない）
#[cfg(feature = "wasm")]
mod wasm_routes {
    use super::super::b950_http_call_tests::{get_headers, spawn_upstream as spawn_h1_upstream};
    use super::*;

    /// 応答ヘッダの段で `hold` へ `http_call` を出して Pause し、応答が来たら再開するモジュール
    fn pause_module() -> String {
        let (hex, len) = get_headers("/");
        format!(
            r#"(module
  (import "env" "proxy_http_call"
    (func $call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "hold")
  (data (i32.const 256) "{hex}")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (if (call $call (i32.const 32) (i32.const 4) (i32.const 256) (i32.const {len})
        (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 20000) (i32.const 128))
      (then unreachable))
    (i32.const 1))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (drop (call $continue (i32.const 1))))
)"#
        )
    }

    /// 応答ヘッダの段を受けて、何もせずに続けるモジュール
    const PASS: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32) (i32.const 0))
)"#;

    /// モジュールの在るルートでも、HTTP/1.1 の下流のネイティブの gRPC は `grpc-status` が応答ヘッダに在る
    #[test]
    fn b1354_h1_native_grpc_keeps_grpc_status_in_the_head_on_a_wasm_route() {
        h1_native_grpc_is_collected(&wasm_env(), "/pass");
    }

    fn wasm_env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let gate = Arc::new(Gate::default());
        let clear = spawn_upstream(None, gate.clone());
        // veil は応答ヘッダの段でここを呼んで待つ（流す道に入った後）。上流にリセットさせ、届く間を置いて答える
        let signal = gate.clone();
        let hold = spawn_h1_upstream(move |mut s, _| {
            signal.open();
            std::thread::sleep(Duration::from_millis(500));
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        });
        let ports = Ports::alloc();
        let mut config = listeners_toml(ports, &cert, &key);
        config.push_str("\n[wasm]\nenabled = true\n");
        for (name, wat) in [("pause", pause_module()), ("pass", PASS.to_string())] {
            let file = dir.path().join(format!("{name}.wat"));
            std::fs::write(&file, wat).unwrap();
            config.push_str(&format!(
                "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\n[wasm.modules.capabilities]\n\
                 allow_http_calls = true\n",
                tp(&file)
            ));
        }
        config.push_str(&format!(
            "\n[upstreams.\"hold\"]\nservers = [\"http://127.0.0.1:{hold}\"]\n\
             \n[[route]]\nmodules = [\"pause\"]\n[route.conditions]\npath = \"/pause\"\n\
             [route.action]\ntype = \"Proxy\"\nurl = \"http://127.0.0.1:{clear}/\"\nuse_h2c = true\n\
             \n[[route]]\nmodules = [\"pass\"]\n[route.conditions]\npath = \"/pass\"\n\
             [route.action]\ntype = \"Proxy\"\nurl = \"http://127.0.0.1:{clear}/\"\nuse_h2c = true\n"
        ));
        let veil = spawn_config(dir.path(), ports, &config);
        Env {
            _dir: dir,
            veil,
            ports,
            gate,
        }
    }

    /// 応答ヘッダの段で外部の呼び出しを待つ間に上流がストリームをリセットしても、何も書いていないので 502 を返す
    /// （空の応答で閉じない）
    #[test]
    fn b1354_h1_a_reset_before_anything_is_written_is_a_502() {
        let env = wasm_env();
        let mut r = H1Resp::get(&env, "/pause", "head-reset");
        r.until_close();
        assert!(
            r.raw.starts_with(b"HTTP/1.1 502 "),
            "{:?}\n{}",
            String::from_utf8_lossy(&r.raw),
            env.veil.log()
        );
    }

    /// B-598: 応答ヘッダの段で待つ間に、上流が本文を送らずに正常に終わる。HTTP/1.0 のクライアントも見出しを受け取る（空の
    /// 応答で閉じない）。HTTP/1.1 は見出しと終わりの塊
    #[test]
    fn b598_http10_a_response_that_ends_empty_still_has_its_head() {
        let env = wasm_env();
        for (version, framing, body) in [
            ("1.0", "\r\nconnection: close", ""),
            ("1.1", "\r\ntransfer-encoding: chunked", "0\r\n\r\n"),
        ] {
            let mut r = H1Resp::request_as(&env, "GET", "/pause", version, "empty-end");
            r.until_close();
            assert!(
                r.raw.starts_with(b"HTTP/1.1 200 "),
                "HTTP/{version}: {:?}\n{}",
                String::from_utf8_lossy(&r.raw),
                env.veil.log()
            );
            let (head, got) = r.split();
            assert!(head.contains(framing), "HTTP/{version}: {head}");
            assert_eq!(String::from_utf8_lossy(got), body, "HTTP/{version}");
        }
    }
}
