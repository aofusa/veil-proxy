//! B-598: HTTP/1.0 の要求への応答に `Transfer-Encoding` を付けない（RFC 9112 6.1）。長さの分かる応答は `Content-Length`、
//! 分からない応答は接続の終わりで本文の終わりを示す。続ける HTTP/1.0 の接続の応答には `Connection: keep-alive` が付き、
//! `100 Continue` は返さず、`Transfer-Encoding` の付いた HTTP/1.0 の要求の後は閉じる。HTTP/1.1 の要求への応答は変わらない。
// 理由付き allow: 試験の上流・クライアントの同期 I/O（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::b1354_h2_upstream_progressive_tests::{spawn_upstream as spawn_h2_upstream, Gate};
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);
/// 「何も届かない」を見る間
const SILENT: Duration = Duration::from_millis(500);

/// 塊に分けて送る本文（64 KiB の読み取りを何度もまたぐ大きさ）
fn big() -> Vec<u8> {
    (0..300_000u32).map(|i| b'a' + (i % 23) as u8).collect()
}

/// 塊の大きさ（読み取りの区切りと合わない値）
const CHUNK: usize = 7001;

/// ディスクから読む断片（256 KiB）の境を、塊・大きさの行・改行がいろいろな位置でまたぐ大きさ
const MIXED: [usize; 4] = [1, 7001, 65_536, 300_001];
/// 応答 1 つの本文の大きさ（読まないクライアントの分がソケットのバッファに収まらない）
const HUGE: usize = 24 * 1024 * 1024;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| b'a' + (i % 23) as u8).collect()
}

/// `mode` の応答の本文と、それを分ける塊の大きさの繰り返し
fn spilled(mode: &str) -> Option<(Vec<u8>, &'static [usize])> {
    match mode {
        "tiny" => Some((pattern(100_000), &[1])),
        "mixed" => Some((pattern(1_500_000), &MIXED)),
        "huge" => Some((pattern(HUGE), &[65_521])),
        _ => None,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 要求を 1 つ読む（本文は `Content-Length` か chunked の終わりまで）。戻り値は要求の見出し
fn read_request<S: Read>(s: &mut S, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = find(buf, b"\r\n\r\n") {
            break i + 4;
        }
        match s.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    buf.drain(..end);
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let chunked = head.contains("\r\ntransfer-encoding: chunked");
    loop {
        if chunked {
            if let Some(i) = find(buf, b"0\r\n\r\n") {
                buf.drain(..i + 5);
                return Some(head);
            }
        } else if buf.len() >= length {
            buf.drain(..length);
            return Some(head);
        }
        match s.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}

/// HTTP/1.1 の上流の 1 接続。要求の `x-mode` の形の応答を返す
fn serve<S: Read + Write>(s: &mut S) -> std::io::Result<()> {
    let mut buf = Vec::new();
    while let Some(request) = read_request(s, &mut buf) {
        let mode = request
            .lines()
            .find_map(|l| l.strip_prefix("x-mode:"))
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let head_request = request.starts_with("head ");
        let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n";
        match mode.as_str() {
            // 2 回に分けて書く。終わりの塊に拡張とトレーラーを付ける
            "chunked" | "coded" => {
                let te = if mode == "coded" {
                    "gzip, chunked"
                } else {
                    "chunked"
                };
                let mut out = format!("{ok}Transfer-Encoding: {te}\r\n\r\n").into_bytes();
                if !head_request {
                    out.extend_from_slice(b"5\r\nhello\r\n");
                    s.write_all(&out)?;
                    s.flush()?;
                    std::thread::sleep(Duration::from_millis(50));
                    out = b"6;ext=1\r\n world\r\n0\r\nX-Trailer: v\r\n\r\n".to_vec();
                }
                s.write_all(&out)?;
            }
            "big" | "text" => {
                let kind = if mode == "text" {
                    "text/plain"
                } else {
                    "application/octet-stream"
                };
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nTransfer-Encoding: chunked\r\n\r\n"
                )
                .into_bytes();
                for part in big().chunks(CHUNK) {
                    out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
                    out.extend_from_slice(part);
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(b"0\r\n\r\n");
                s.write_all(&out)?;
            }
            // いろいろな大きさの塊。大きさの行に拡張、終わりの塊の後ろにトレーラーを付ける
            "tiny" | "mixed" | "huge" => {
                let (body, sizes) = spilled(&mode).unwrap();
                let mut out = format!("{ok}Transfer-Encoding: chunked\r\n\r\n").into_bytes();
                let mut rest = body.as_slice();
                for size in sizes.iter().cycle() {
                    let (part, tail) = rest.split_at(rest.len().min(*size));
                    if part.is_empty() {
                        break;
                    }
                    let extension = if *size > 1 { ";ext=1" } else { "" };
                    out.extend_from_slice(format!("{:x}{extension}\r\n", part.len()).as_bytes());
                    out.extend_from_slice(part);
                    out.extend_from_slice(b"\r\n");
                    rest = tail;
                }
                out.extend_from_slice(b"0\r\nX-Trailer: v\r\n\r\n");
                s.write_all(&out)?;
            }
            // 塊の途中で閉じる
            "cut" => {
                let out = format!("{ok}Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n wo");
                s.write_all(out.as_bytes())?;
                s.flush()?;
                return Ok(());
            }
            // 長さなし・接続の終わりまで
            "close-big" => {
                s.write_all(format!("{ok}\r\n").as_bytes())?;
                s.write_all(&big())?;
                s.flush()?;
                return Ok(());
            }
            "close" => {
                let out = format!("{ok}\r\nhello world");
                s.write_all(out.as_bytes())?;
                s.flush()?;
                return Ok(());
            }
            _ => {
                let body = if head_request { "" } else { "hello world" };
                let out = format!("{ok}Content-Length: 11\r\n\r\n{body}");
                s.write_all(out.as_bytes())?;
            }
        }
        s.flush()?;
    }
    Ok(())
}

fn spawn_h1_upstream(tls: Option<Arc<rustls::ServerConfig>>, conns: Arc<AtomicUsize>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut s in incoming.flatten() {
            conns.fetch_add(1, Ordering::SeqCst);
            let tls = tls.clone();
            std::thread::spawn(move || {
                let _ = match tls {
                    None => serve(&mut s),
                    Some(config) => {
                        let conn = rustls::ServerConnection::new(config).unwrap();
                        let mut s = rustls::StreamOwned::new(conn, s);
                        let r = serve(&mut s);
                        s.conn.send_close_notify();
                        let _ = s.flush();
                        r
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
    conns: Arc<AtomicUsize>,
}

/// HTTP/1.1 の上流: `/plain`・`/https`・`/full`（`buffering = "full"`）・`/adaptive`・`/zip`（圧縮）。HTTP/2 の上流:
/// `/h2c`・`/h2`（TLS、`http2 = "on"`）
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let gate = Arc::new(Gate::default());
    let conns = Arc::new(AtomicUsize::new(0));
    let clear = spawn_h1_upstream(None, conns.clone());
    let (server, ca) = upstream_tls_server_config(dir.path());
    let https = spawn_h1_upstream(Some(server), conns.clone());
    let h2c = spawn_h2_upstream(None, gate.clone());
    let (server, h2_ca) = upstream_tls_server_config(dir.path());
    let mut server = (*server).clone();
    server.alpn_protocols = vec![b"h2".to_vec()];
    let h2 = spawn_h2_upstream(Some(Arc::new(server)), gate.clone());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let plain = format!("http://127.0.0.1:{clear}/");
    for (path, url, extra) in [
        ("/plain", plain.clone(), String::new()),
        (
            "/https",
            format!("https://127.0.0.1:{https}/"),
            format!("tls_ca = \"{}\"\n", tp(&ca)),
        ),
        (
            "/full",
            plain.clone(),
            "[route.buffering]\nmode = \"full\"\n".to_string(),
        ),
        // 溜める本文がディスクへ溢れる形
        (
            "/disk",
            plain.clone(),
            format!(
                "[route.buffering]\nmode = \"full\"\nmax_memory_buffer = 1024\ndisk_buffer_path = \"{}\"\n",
                tp(&dir.path().join("spill"))
            ),
        ),
        (
            "/disk-split",
            plain.clone(),
            format!(
                "[route.buffering]\nmode = \"full\"\nmax_memory_buffer = 1024\nbuffer_headers = false\n\
                 disk_buffer_path = \"{}\"\n",
                tp(&dir.path().join("spill-split"))
            ),
        ),
        (
            "/full-split",
            plain.clone(),
            "[route.buffering]\nmode = \"full\"\nbuffer_headers = false\n".to_string(),
        ),
        // 溜める上限を超える形
        (
            "/small-split",
            plain.clone(),
            "[route.buffering]\nmode = \"full\"\nbuffer_headers = false\nmax_memory_buffer = 1024\n"
                .to_string(),
        ),
        (
            "/adaptive",
            plain.clone(),
            "[route.buffering]\nmode = \"adaptive\"\n".to_string(),
        ),
        (
            "/zip",
            plain.clone(),
            "[route.compression]\nenabled = true\n".to_string(),
        ),
        (
            "/h2c",
            format!("http://127.0.0.1:{h2c}/"),
            "use_h2c = true\n".to_string(),
        ),
        (
            "/h2",
            format!("https://127.0.0.1:{h2}/"),
            format!("http2 = \"on\"\ntls_ca = \"{}\"\n", tp(&h2_ca)),
        ),
    ] {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Proxy\"\n\
             url = \"{url}\"\n{extra}"
        ));
    }
    // 2 回の失敗で開くサーキットブレーカーの付いた上流
    config.push_str(&format!(
        "[prometheus]\nenabled = true\n[upstreams.\"b598\"]\nservers = [\"http://127.0.0.1:{clear}\"]\n\
         circuit_breaker = {{ enabled = true, failure_threshold = 2, failure_window_secs = 60, \
         open_duration_secs = 120 }}\n\
         [[route]]\n[route.conditions]\npath = \"/guarded\"\n[route.action]\ntype = \"Proxy\"\n\
         upstream = \"b598\"\n"
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        gate,
        conns,
    }
}

/// 1 つの応答の見出し（小文字）と本文
struct Response {
    head: String,
    body: Vec<u8>,
    /// 本文が接続の終わりで終わった
    until_close: bool,
}

impl Response {
    fn has(&self, line: &str) -> bool {
        self.head.lines().any(|l| l == line)
    }
}

/// 生のソケットのクライアント
struct Client<'a> {
    env: &'a Env,
    s: TcpStream,
    buf: Vec<u8>,
}

impl<'a> Client<'a> {
    fn connect(env: &'a Env) -> Self {
        let s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        Self {
            env,
            s,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, data: &[u8]) {
        self.s.write_all(data).unwrap();
    }

    fn request(&mut self, method: &str, path: &str, version: &str, mode: &str, extra: &str) {
        let request = format!(
            "{method} {path} HTTP/{version}\r\nHost: localhost\r\nx-mode: {mode}\r\n{extra}\r\n"
        );
        self.send(request.as_bytes());
    }

    fn fail(&self, what: &str) -> ! {
        panic!(
            "{what}: {:?}\n{}",
            String::from_utf8_lossy(&self.buf[..self.buf.len().min(600)]),
            self.env.veil.log()
        )
    }

    /// 1 回読む。閉じていれば偽
    fn read(&mut self) -> bool {
        let mut chunk = [0u8; 16384];
        match self.s.read(&mut chunk) {
            Ok(0) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
            Err(e) => {
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ),
                    "{e}\n{}",
                    self.env.veil.log()
                );
                true
            }
        }
    }

    fn until(&mut self, needle: &[u8]) {
        let deadline = Instant::now() + WAIT;
        while find(&self.buf, needle).is_none() {
            if !self.read() || Instant::now() >= deadline {
                self.fail(&format!(
                    "{:?} did not arrive",
                    String::from_utf8_lossy(needle)
                ));
            }
        }
    }

    fn head(&mut self) -> String {
        self.until(b"\r\n\r\n");
        let end = find(&self.buf, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&self.buf[..end]).to_ascii_lowercase();
        self.buf.drain(..end + 4);
        head
    }

    /// 接続が閉じるまで読む
    fn read_to_close(&mut self) -> Vec<u8> {
        let deadline = Instant::now() + WAIT;
        while self.read() {
            if Instant::now() >= deadline {
                self.fail("the connection was not closed");
            }
        }
        std::mem::take(&mut self.buf)
    }

    /// 1 つの応答。`Content-Length` があればその長さ、chunked なら終わりの塊まで（枠のまま）、どちらも無ければ接続の終わり
    /// まで
    fn response(&mut self, head_request: bool) -> Response {
        let head = self.head();
        let length: Option<usize> = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map(|v| v.trim().parse().unwrap());
        let chunked = head.lines().any(|l| l == "transfer-encoding: chunked");
        let mut until_close = false;
        let body = if head_request {
            Vec::new()
        } else if let Some(n) = length {
            let deadline = Instant::now() + WAIT;
            while self.buf.len() < n {
                if !self.read() || Instant::now() >= deadline {
                    self.fail("the body is short");
                }
            }
            self.buf.drain(..n).collect()
        } else if chunked {
            // 終わりの塊の後ろにはトレーラーがあり得る
            self.until(b"\r\n0\r\n");
            while !self.buf.ends_with(b"\r\n\r\n") {
                assert!(self.read(), "closed inside the trailers");
            }
            std::mem::take(&mut self.buf)
        } else {
            until_close = true;
            self.read_to_close()
        };
        Response {
            head,
            body,
            until_close,
        }
    }

    fn assert_closed(&mut self) {
        let rest = self.read_to_close();
        assert!(rest.is_empty(), "{} bytes after the response", rest.len());
    }

    /// [`SILENT`] の間、何も届かず、閉じもしない
    fn assert_silent(&mut self) {
        let deadline = Instant::now() + SILENT;
        while Instant::now() < deadline {
            if !self.read() || !self.buf.is_empty() {
                self.fail("something arrived, or the connection closed");
            }
        }
    }
}

const KEEP: &str = "Connection: keep-alive\r\n";

/// 長さの分からない応答: `Transfer-Encoding` が無く、本文は塊の行が混ざらず、`Connection: close` が付いて閉じる
fn assert_close_delimited(env: &Env, path: &str, mode: &str, want: &[u8]) {
    for extra in ["", KEEP] {
        let what = format!("{path} {mode} {extra:?}");
        let mut c = Client::connect(env);
        c.request("GET", path, "1.0", mode, extra);
        let r = c.response(false);
        assert!(r.head.starts_with("http/1.1 200"), "{what}: {}", r.head);
        assert!(!r.head.contains("transfer-encoding"), "{what}: {}", r.head);
        assert!(!r.head.contains("content-length"), "{what}: {}", r.head);
        assert!(r.has("connection: close"), "{what}: {}", r.head);
        assert!(!r.head.contains("keep-alive"), "{what}: {}", r.head);
        assert!(r.until_close, "{what}");
        assert_eq!(r.body.len(), want.len(), "{what}");
        assert!(r.body == want, "{what}: the body differs");
    }
}

#[test]
fn b598_http10_chunked_upstream_is_sent_without_chunk_framing() {
    let env = env();
    let big = big();
    for path in ["/plain", "/https", "/adaptive"] {
        assert_close_delimited(&env, path, "chunked", b"hello world");
        assert_close_delimited(&env, path, "big", &big);
    }
}

#[test]
fn b598_http10_upstream_without_a_length_ends_with_close() {
    let env = env();
    for path in ["/plain", "/https"] {
        assert_close_delimited(&env, path, "close", b"hello world");
    }
}

/// TLS のクライアントの 1 要求。戻り値は、届いたバイト列と終わり方（close_notify で終われば真、無しに切れたら偽）
fn tls_get(env: &Env, path: &str, version: &str, mode: &str) -> (Vec<u8>, bool) {
    let mut sock = connect_local(env.ports.tls, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(WAIT)).unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).unwrap();
    }
    let mut tls = rustls::StreamOwned::new(conn, sock);
    let request = format!("GET {path} HTTP/{version}\r\nHost: localhost\r\nx-mode: {mode}\r\n\r\n");
    tls.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let clean = match tls.read_to_end(&mut raw) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => false,
        Err(e) => panic!("{path} {mode}: {e}\n{}", env.veil.log()),
    };
    (raw, clean)
}

/// TLS のクライアント: 上流が塊の途中で切れた応答には close_notify を送らない（本文の終わりを接続の終わりで示すので、
/// 送ると完結して見える）。終わりまで届いた応答には送る
#[test]
fn b598_http10_tls_cut_response_ends_without_close_notify() {
    let env = env();
    for path in ["/plain", "/https", "/adaptive"] {
        for (mode, want, complete) in [
            ("chunked", &b"\r\n\r\nhello world"[..], true),
            ("cut", b"\r\n\r\nhello wo", false),
        ] {
            let (raw, clean) = tls_get(&env, path, "1.0", mode);
            assert!(
                raw.starts_with(b"HTTP/1.1 200") && raw.ends_with(want),
                "{path} {mode}: {:?}",
                String::from_utf8_lossy(&raw)
            );
            assert_eq!(clean, complete, "{path} {mode}\n{}", env.veil.log());
        }
    }
}

/// 長さの分かる応答は、続ける接続では `Connection: keep-alive` を付けて次の要求を受ける
#[test]
fn b598_http10_keep_alive_responses_with_a_length_keep_the_connection() {
    let env = env();
    for (path, mode) in [
        ("/plain", "length"),
        ("/https", "length"),
        ("/adaptive", "length"),
        ("/full", "length"),
        ("/full", "chunked"),
        ("/full", "big"),
        ("/disk", "big"),
        ("/zip", "length"),
    ] {
        let want = if mode == "big" {
            big()
        } else {
            b"hello world".to_vec()
        };
        let mut c = Client::connect(&env);
        for i in 0..2 {
            let what = format!("{path} {mode} request {i}");
            c.request("GET", path, "1.0", mode, KEEP);
            let r = c.response(false);
            assert!(r.head.starts_with("http/1.1 200"), "{what}: {}", r.head);
            assert!(!r.head.contains("transfer-encoding"), "{what}: {}", r.head);
            assert!(r.has("connection: keep-alive"), "{what}: {}", r.head);
            assert!(!r.until_close, "{what}: {}", r.head);
            assert!(r.body == want, "{what}: {} bytes", r.body.len());
        }
        // keep-alive を頼まない HTTP/1.0 は、応答の後に閉じる
        let mut c = Client::connect(&env);
        c.request("GET", path, "1.0", mode, "");
        let r = c.response(false);
        assert!(r.has("connection: close"), "{path} {mode}: {}", r.head);
        assert!(r.body == want, "{path} {mode}");
        c.assert_closed();
    }
}

/// 溜めた chunked の本文（ディスクへ溢れた分・メモリの分、見出しを一緒に送るかの両方）は、塊の境がどこに在っても 1 バイトも
/// 違わずに届き、接続は続けられる
#[test]
fn b598_http10_buffered_chunked_bodies_arrive_unchanged() {
    let env = env();
    for path in ["/disk", "/disk-split", "/full", "/full-split"] {
        let mut c = Client::connect(&env);
        for mode in ["tiny", "mixed", "chunked"] {
            let want = spilled(mode).map_or(b"hello world".to_vec(), |(body, _)| body);
            c.request("GET", path, "1.0", mode, KEEP);
            let r = c.response(false);
            assert!(
                r.head.starts_with("http/1.1 200"),
                "{path} {mode}: {}",
                r.head
            );
            assert!(
                !r.until_close && r.has("connection: keep-alive"),
                "{path} {mode}: {}",
                r.head
            );
            assert!(
                !r.head.contains("transfer-encoding"),
                "{path} {mode}: {}",
                r.head
            );
            assert_eq!(r.body.len(), want.len(), "{path} {mode}");
            assert!(r.body == want, "{path} {mode}: the body differs");
        }
        // 上流が塊の途中で切れた本文は、何も書く前に分かるので 502
        c.request("GET", path, "1.0", "cut", "");
        let head = c.head();
        assert!(head.starts_with("http/1.1 502"), "{path}: {head}");
    }
}

/// `buffer_headers = false` で溜める上限を超えた応答: 本文の終わりを接続の終わりで示す組（HTTP/1.0 の要求・上流が接続を
/// 閉じて終える応答）は、見出しを書く前に 507。HTTP/1.1 の要求への chunked の応答は、見出しの後に終わりの塊を送らずに閉じる
#[test]
fn b598_over_the_buffer_limit_is_a_507_when_the_body_would_end_with_close() {
    let env = env();
    for (version, mode) in [("1.0", "big"), ("1.0", "close-big"), ("1.1", "close-big")] {
        let mut c = Client::connect(&env);
        c.request("GET", "/small-split", version, mode, KEEP);
        let r = c.response(false);
        let what = format!("HTTP/{version} {mode}: {}", r.head);
        assert!(r.head.starts_with("http/1.1 507"), "{what}");
        assert!(r.has("connection: close"), "{what}");
        c.assert_closed();
    }
    let mut c = Client::connect(&env);
    c.request("GET", "/small-split", "1.1", "big", "");
    let head = c.head();
    assert!(
        head.starts_with("http/1.1 200") && head.contains("\r\ntransfer-encoding: chunked"),
        "{head}"
    );
    c.assert_closed();
    // 上限に収まる応答は今までどおり
    for version in ["1.0", "1.1"] {
        let mut c = Client::connect(&env);
        c.request("GET", "/small-split", version, "length", "");
        let r = c.response(false);
        assert!(r.head.starts_with("http/1.1 200"), "{}", r.head);
        assert_eq!(r.body, b"hello world", "HTTP/{version}");
    }
}

/// ディスクへ溢れた chunked の応答を読まない HTTP/1.0 のクライアントのために持つメモリは、本文の大きさに比例しない
#[cfg(target_os = "linux")]
#[test]
fn b598_http10_spilled_response_memory_is_bounded() {
    use super::b893_static_large_file_tests::rss;
    const CLIENTS: usize = 6;
    /// 増えの上限（本文の合計は 144 MiB。1 本が持つのは 256 KiB の断片 1 つで、残りはアロケータが返さない分などの余裕）
    const LIMIT: u64 = 48 * 1024 * 1024;
    let env = env();
    let pid = env.veil.pid();
    let mut c = Client::connect(&env);
    c.request("GET", "/disk", "1.0", "mixed", "");
    assert_eq!(c.response(false).body.len(), 1_500_000);
    let before = rss(pid).0;
    let mut clients: Vec<Client> = (0..CLIENTS)
        .map(|_| {
            let mut c = Client::connect(&env);
            c.request("GET", "/disk", "1.0", "huge", "");
            c
        })
        .collect();
    // 見出しが届いた = 本文を溜め終わり、送り始めた。先は読まない
    let deadline = Instant::now() + 6 * WAIT;
    for c in &mut clients {
        while find(&c.buf, b"\r\n\r\n").is_none() {
            if !c.read() || Instant::now() >= deadline {
                c.fail("no response head");
            }
        }
    }
    // 溜める間の確保が返るのを待つ（書き込みの期限〈60 秒〉より短い。期限が切れると、比例して持っていても減る）
    let start = Instant::now();
    let grown = loop {
        let grown = rss(pid).0.saturating_sub(before);
        if grown < LIMIT || start.elapsed() > Duration::from_secs(30) {
            break grown;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
    let _ = writeln!(
        std::io::stderr().lock(),
        "B598 MEASURE: clients={CLIENTS} body_mib={} rss_growth_mib={:.1} after_secs={:.1} epoll={}",
        HUGE / (1024 * 1024),
        mib(grown),
        start.elapsed().as_secs_f64(),
        cfg!(feature = "epoll")
    );
    assert!(
        grown < LIMIT,
        "VmRSS grew by {:.1} MiB for {CLIENTS} clients",
        mib(grown)
    );
    // 止まっていた応答は、読み始めれば最後まで届く
    let want = pattern(HUGE);
    for c in &mut clients {
        let head = c.head();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(c.read_to_close() == want, "the body differs");
    }
}

/// 圧縮して返す応答（本文の全体を集める）も長さが付く
#[test]
fn b598_http10_compressed_response_has_a_length() {
    let env = env();
    let mut c = Client::connect(&env);
    for i in 0..2 {
        c.request(
            "GET",
            "/zip",
            "1.0",
            "text",
            "Connection: keep-alive\r\nAccept-Encoding: zstd\r\n",
        );
        let r = c.response(false);
        assert!(r.has("content-encoding: zstd"), "{i}: {}", r.head);
        assert!(!r.head.contains("transfer-encoding"), "{i}: {}", r.head);
        assert!(r.has("connection: keep-alive"), "{i}: {}", r.head);
        let mut plain = Vec::new();
        zstd::stream::copy_decode(r.body.as_slice(), &mut plain).unwrap();
        assert!(plain == big(), "{i}: {} bytes", plain.len());
    }
    let mut c = Client::connect(&env);
    c.request("GET", "/zip", "1.0", "text", "Accept-Encoding: zstd\r\n");
    let r = c.response(false);
    assert!(r.has("connection: close"), "{}", r.head);
    assert!(!r.head.contains("transfer-encoding"), "{}", r.head);
    c.assert_closed();
}

/// HEAD の応答は本文が無いので続けられる（`Transfer-Encoding` は付けない）
#[test]
fn b598_http10_head_of_a_chunked_response_keeps_the_connection() {
    let env = env();
    for path in ["/plain", "/https", "/full"] {
        let mut c = Client::connect(&env);
        for i in 0..2 {
            c.request("HEAD", path, "1.0", "chunked", KEEP);
            let r = c.response(true);
            assert!(r.head.starts_with("http/1.1 200"), "{path} {i}: {}", r.head);
            assert!(!r.head.contains("transfer-encoding"), "{path}: {}", r.head);
            assert!(r.has("connection: keep-alive"), "{path}: {}", r.head);
        }
    }
}

/// 区切りを解いた後も上流の接続はプールへ戻る
#[test]
fn b598_http10_dechunked_relay_keeps_the_upstream_connection() {
    let env = env();
    for _ in 0..3 {
        let mut c = Client::connect(&env);
        c.request("GET", "/plain", "1.0", "chunked", "");
        assert_eq!(c.response(false).body, b"hello world");
    }
    assert_eq!(env.conns.load(Ordering::SeqCst), 1, "{}", env.veil.log());
}

/// HTTP/2 の上流の長さの無い応答: 上流が待っている間に最初の分が届き、枠を付けずに接続の終わりで終わる
#[test]
fn b598_http10_h2_upstream_response_is_close_delimited_and_progressive() {
    let env = env();
    for path in ["/h2c", "/h2"] {
        for extra in ["", KEEP] {
            let mut c = Client::connect(&env);
            c.request("GET", path, "1.0", "sse", extra);
            c.until(b"data: 1\n\n");
            let head = c.head();
            assert!(!head.contains("transfer-encoding"), "{path}: {head}");
            assert!(!head.contains("content-length"), "{path}: {head}");
            assert!(head.contains("\r\nconnection: close"), "{path}: {head}");
            env.gate.open();
            let body = c.read_to_close();
            assert_eq!(
                String::from_utf8_lossy(&body),
                "data: 1\n\ndata: 2\n\n",
                "{path}"
            );
        }
    }
}

/// HTTP/1.0 の要求の `Expect: 100-continue` には `100 Continue` を返さない
#[test]
fn b598_http10_expect_continue_is_ignored() {
    let env = env();
    for (path, framing, body) in [
        ("/plain", "Content-Length: 5\r\n", &b"hello"[..]),
        ("/full", "Content-Length: 5\r\n", b"hello"),
        (
            "/h2c",
            "Transfer-Encoding: chunked\r\n",
            b"5\r\nhello\r\n0\r\n\r\n",
        ),
    ] {
        let mut c = Client::connect(&env);
        let extra = format!("{framing}Expect: 100-continue\r\n");
        c.request("POST", path, "1.0", "one", &extra);
        c.assert_silent();
        c.send(body);
        let r = c.response(false);
        assert!(r.head.starts_with("http/1.1 200"), "{path}: {}", r.head);
    }
}

/// `Transfer-Encoding` の付いた HTTP/1.0 の要求は、keep-alive を頼まれても応答の後に閉じる
#[test]
fn b598_http10_request_with_transfer_encoding_closes() {
    let env = env();
    for path in ["/plain", "/https", "/full"] {
        let mut c = Client::connect(&env);
        let extra = "Connection: keep-alive\r\nTransfer-Encoding: chunked\r\n";
        c.request("POST", path, "1.0", "length", extra);
        c.send(b"5\r\nhello\r\n0\r\n\r\n");
        let r = c.response(false);
        assert!(r.head.starts_with("http/1.1 200"), "{path}: {}", r.head);
        assert!(r.has("connection: close"), "{path}: {}", r.head);
        assert_eq!(r.body, b"hello world", "{path}");
        c.assert_closed();
    }
}

/// chunked 以外の転送符号は HTTP/1.0 のクライアントへ伝えられないので 502
#[test]
fn b598_http10_other_transfer_coding_from_the_upstream_is_a_502() {
    let env = env();
    for path in ["/plain", "/https", "/adaptive", "/full"] {
        let mut c = Client::connect(&env);
        c.request("GET", path, "1.0", "coded", "");
        let head = c.head();
        assert!(head.starts_with("http/1.1 502"), "{path}: {head}");
    }
}

/// その 502 は、上流が正しく返した応答を veil が伝えられないだけなので、上流の失敗に数えない（サーキットブレーカーが
/// 開かない）
#[test]
fn b598_http10_uncarriable_responses_do_not_open_the_circuit_breaker() {
    let env = env();
    for i in 0..3 {
        let mut c = Client::connect(&env);
        c.request("GET", "/guarded", "1.0", "coded", "");
        let head = c.head();
        assert!(head.starts_with("http/1.1 502"), "{i}: {head}");
        c.assert_closed();
    }
    let mut c = Client::connect(&env);
    c.request("GET", "/guarded", "1.1", "length", "");
    let r = c.response(false);
    assert!(
        r.head.starts_with("http/1.1 200"),
        "{}\n{}",
        r.head,
        env.veil.log()
    );
    assert_eq!(r.body, b"hello world");
    // サーバが 1 台だけの上流は、開いていても選ばれるので、開いた回数で見る
    let metrics = http1_get(env.ports.clear, "/__metrics").unwrap().text();
    let opened = "veil_circuit_breaker_open_total{upstream=\"b598\"}";
    assert!(!metrics.contains(opened), "the breaker opened\n{metrics}");
    let state = "veil_circuit_breaker_state{upstream=\"b598\"} 0";
    assert!(metrics.contains(state), "{state} missing\n{metrics}");
}

/// HTTP/1.1 の要求への応答は変わらない
#[test]
fn b598_http11_responses_keep_chunk_framing_and_100_continue() {
    let env = env();
    for path in ["/plain", "/https", "/adaptive"] {
        let mut c = Client::connect(&env);
        for i in 0..2 {
            c.request("GET", path, "1.1", "chunked", "");
            let r = c.response(false);
            assert!(
                r.has("transfer-encoding: chunked"),
                "{path} {i}: {}",
                r.head
            );
            assert!(!r.head.contains("connection: close"), "{path}: {}", r.head);
            assert_eq!(
                String::from_utf8_lossy(&r.body),
                "5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: v\r\n\r\n",
                "{path}"
            );
        }
    }
    let mut c = Client::connect(&env);
    c.request(
        "POST",
        "/plain",
        "1.1",
        "length",
        "Content-Length: 5\r\nExpect: 100-continue\r\n",
    );
    assert!(c.head().starts_with("http/1.1 100"));
    c.send(b"hello");
    assert_eq!(c.response(false).body, b"hello world");
    for path in ["/h2c", "/h2"] {
        let mut c = Client::connect(&env);
        c.request("GET", path, "1.1", "sse", "Connection: close\r\n");
        c.until(b"data: 1\n\n");
        env.gate.open();
        let head = c.head();
        assert!(
            head.contains("\r\ntransfer-encoding: chunked"),
            "{path}: {head}"
        );
        assert_eq!(
            String::from_utf8_lossy(&c.read_to_close()),
            "9\r\ndata: 1\n\n\r\n9\r\ndata: 2\n\n\r\n0\r\n\r\n",
            "{path}"
        );
    }
}
