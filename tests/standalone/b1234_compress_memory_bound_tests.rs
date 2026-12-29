//! B-1234: 圧縮を有効にした中継のルートで、応答を読まないクライアントの 1 接続が持たせられるメモリ。
//!
//! HTTP/2（TLS）の 1 接続で [`STREAMS`] 本の GET を開き、本文を読まない（ウィンドウを足さない）。上流は縮みにくい
//! `text/plain` を [`BODY`] ずつ返す。見る物は、veil の VmRSS の増えの最大と、上流が送れた本文の量（背圧が掛かれば
//! 全部は送れない）。場合ごとに `B1234 MEASURE:` の行を標準エラーへ出す。
//!
//! 圧縮の場合の断言は、直した後に成り立つ形（本文を丸ごと溜める間は落ちる）。直しが入るまで `#[ignore]`。圧縮しないルートの同じ形は比べの場合。
//! `b1234_h2_compressed_h2c_buffered_measure` は、要求の HEADERS に END_STREAM の付いた普通の GET が h2c の上流の応答を
//! 圧縮のために丸ごと溜める道で、上限を断言せずに量だけを測る（上限の断言は、その道を直す時に足す）。圧縮しないルートの
//! 同じ要求は `b1353_` の試験で、上限を断言する（上流は h2c と TLS の HTTP/2。クライアントは HTTP/2 と HTTP/1.1）。
//!
//! 要求の形: HTTP/1.1 の上流の場合は普通の GET（中継は `h2_relay_backend_response`）。h2c の流しながらの中継
//! （`h2_relay_h2_streaming`）は、要求の本文が続く形（HEADERS に END_STREAM を付けず、後で空の DATA で終える）だけが通る。
//!
//! 圧縮の方式は zstd（veil の既定の第 1 の方式）。試験が使う veil は最適化しないビルドで、Rust で書かれた gzip の
//! 圧縮器は 1 GiB を圧縮するのが遅すぎる（`b1234_codec_speed` が両方の時間を出す）。持つメモリの形は方式に依らない。
// 理由付き allow: 試験の上流とクライアントのスレッドの同期 I/O・sleep（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::b893_static_large_file_tests::rss;
use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 1 接続で開く本数
const STREAMS: usize = 32;
/// 上流の 1 応答の本文（`MAX_COLLECTED_RESPONSE_BODY` = 64 MiB の半分）。丸ごと溜めれば、圧縮した結果だけでも
/// 32 本で約 800 MiB（[`BOUND`] の 3 倍を超える）
const BODY: usize = 32 * MIB;
/// 1 接続が持ってよい VmRSS の増え。圧縮しない中継が 1 接続で持つ量の計算（約 112 MiB。1 ストリーム約 448 KiB × 256）に
/// 1 接続の圧縮器の上限（16 MiB）を足した 128 MiB が目安で、アロケータが返さない分・TLS とソケットの周りの分の
/// 余裕を足す。直しの単位は実測で詰めてよい
const BOUND: u64 = 192 * MIB as u64;
/// 接続を閉じた後に残ってよい増え
const RETURN_LIMIT: u64 = 96 * MIB as u64;
/// 生きているかの確かめと、起動の後の最初の接続の分を先に払う要求の本文
const SMALL: usize = 4096;
/// 上流の本文の繰り返しの周期。圧縮の窓（zstd の既定 2 MiB・gzip 32 KiB）より長くして、繰り返しが縮まないようにする
const PERIOD: usize = 8 * MIB;
/// クライアントが受け付ける方式
const ENCODING: &str = "zstd";
/// `accept-encoding: zstd` の HPACK の表現（索引を足さないリテラル。名前は静的表の 16 番）
const ACCEPT_ZSTD: &[u8] = b"\x0f\x01\x04zstd";
/// 上流の送れた量・VmRSS・見出しの数がこの間変わらなければ、測り終える
const QUIET: Duration = Duration::from_secs(8);
/// 測る時間の上限（送りの進まないストリームを veil が打ち切る 30 秒より後まで回ることは在る。最大は先に記録される）
const MEASURE_LIMIT: Duration = Duration::from_secs(60);

/// 上流の形
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upstream {
    /// HTTP/1.1・`Content-Length`
    Length,
    /// HTTP/1.1・chunked
    Chunked,
    /// h2c・`content-length`
    H2c,
    /// TLS の上の HTTP/2（ALPN で選ぶ。設定の `http2` は既定の `auto`）・`content-length`
    H2Tls,
}

/// 決まった種から作る印字できる擬似乱数の文字（[`PERIOD`] ごとに繰り返す）
fn printable_block() -> Arc<Vec<u8>> {
    let mut x: u64 = 0x1234_5678_9abc_def1;
    let mut block = Vec::with_capacity(PERIOD);
    while block.len() < PERIOD {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        block.extend(x.to_le_bytes().iter().map(|b| b' ' + b % 95));
    }
    block.truncate(PERIOD);
    Arc::new(block)
}

/// 本文の `at` バイト目からの、最大 `max` バイト（周期の境を越えない）
fn body_slice(block: &[u8], at: usize, max: usize) -> &[u8] {
    let off = at % PERIOD;
    &block[off..off + max.min(PERIOD - off)]
}

/// 送信のバッファを小さくする。自動調整（数 MiB まで）のままだと、「上流が送れた量」に veil の外で溜まる分が多く混じる
fn shrink_send_buffer(s: &TcpStream) {
    let value: libc::c_int = 256 * 1024;
    // SAFETY: `s` の開いている fd と、呼び出しの間有効な `c_int` への参照とその大きさを渡すだけ。
    let rc = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(rc, 0, "SO_SNDBUF: {}", std::io::Error::last_os_error());
}

/// HTTP/1.1 の上流の 1 接続。`x-small` の付いた要求には [`SMALL`]、ほかには `big` バイトを返し、大きい方の送れた量を
/// `sent` に足す
fn serve_h1(mut s: TcpStream, block: &[u8], chunked: bool, big: usize, sent: &AtomicU64) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16384];
    loop {
        let end = loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            match s.read(&mut tmp) {
                Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                _ => return,
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        buf.drain(..end);
        let small = head.contains("x-small:");
        let len = if small { SMALL } else { big };
        let framing = if chunked {
            "Transfer-Encoding: chunked".to_string()
        } else {
            format!("Content-Length: {len}")
        };
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n{framing}\r\n\r\n");
        if s.write_all(response.as_bytes()).is_err() {
            return;
        }
        let mut at = 0;
        while at < len {
            let data = body_slice(block, at, (len - at).min(65536));
            let wrote = if chunked {
                s.write_all(format!("{:x}\r\n", data.len()).as_bytes())
                    .and_then(|()| s.write_all(data))
                    .and_then(|()| s.write_all(b"\r\n"))
            } else {
                s.write_all(data)
            };
            if wrote.is_err() {
                return;
            }
            at += data.len();
            if !small {
                sent.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
        }
        if chunked && s.write_all(b"0\r\n\r\n").is_err() {
            return;
        }
    }
}

fn spawn_h1_upstream(chunked: bool, big: usize, sent: Arc<AtomicU64>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    let block = printable_block();
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(s) = s else { continue };
            shrink_send_buffer(&s);
            // veil が接続を放すまで書き込みで待ち得る。スレッドを残し続けない
            s.set_write_timeout(Some(Duration::from_secs(90))).unwrap();
            let (block, sent) = (block.clone(), sent.clone());
            std::thread::spawn(move || serve_h1(s, &block, chunked, big, &sent));
        }
    });
    port
}

/// HTTP/2 の上流の 1 接続。フロー制御の空きが出た分だけ `send_data` へ渡し、渡した量を `sent` に足す
async fn serve_h2<T>(io: T, block: Arc<Vec<u8>>, big: usize, sent: Arc<AtomicU64>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(mut conn) = h2::server::handshake(io).await else {
        return;
    };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
        let small = req.headers().contains_key("x-small");
        let mut body = req.into_body();
        tokio::spawn(async move {
            while let Some(Ok(c)) = body.data().await {
                let _ = body.flow_control().release_capacity(c.len());
            }
        });
        let len = if small { SMALL } else { big };
        let head = http::Response::builder()
            .status(200)
            .header("content-type", "text/plain")
            .header("content-length", len)
            .body(())
            .unwrap();
        let Ok(mut tx) = respond.send_response(head, false) else {
            continue;
        };
        let (block, sent) = (block.clone(), sent.clone());
        tokio::spawn(async move {
            let mut at = 0;
            while at < len {
                let want = (len - at).min(65536);
                tx.reserve_capacity(want);
                if tx.capacity() == 0 {
                    match std::future::poll_fn(|cx| tx.poll_capacity(cx)).await {
                        Some(Ok(_)) => continue,
                        _ => return,
                    }
                }
                let data = body_slice(&block, at, tx.capacity().min(want));
                let n = data.len();
                if tx
                    .send_data(Bytes::copy_from_slice(data), at + n == len)
                    .is_err()
                {
                    return;
                }
                at += n;
                if !small {
                    sent.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        });
    }
}

/// HTTP/2 の上流（`tls` が在れば TLS で、ALPN は `tls` のもの）
fn spawn_h2_upstream(big: usize, sent: Arc<AtomicU64>, tls: Option<rustls::ServerConfig>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut incoming = tokio_incoming_until_test_end(l);
    let block = printable_block();
    let acceptor = tls.map(|c| tokio_rustls::TlsAcceptor::from(Arc::new(c)));
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(tcp) = incoming.recv().await {
                shrink_send_buffer(&tcp);
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                let (block, sent, acceptor) = (block.clone(), sent.clone(), acceptor.clone());
                tokio::spawn(async move {
                    match acceptor {
                        None => serve_h2(tcp, block, big, sent).await,
                        Some(a) => {
                            if let Ok(tls) = a.accept(tcp).await {
                                serve_h2(tls, block, big, sent).await;
                            }
                        }
                    }
                });
            }
        });
    });
    port
}

struct Env {
    _dir: tempfile::TempDir,
    veil: VeilProcess,
    ports: Ports,
    /// 上流が送れた大きい本文の量
    sent: Arc<AtomicU64>,
}

/// 上流 `upstream`（大きい応答は `big` バイト）への中継のルート `/big` を持つ veil を起動する
fn env(upstream: Upstream, big: usize, compress: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let sent = Arc::new(AtomicU64::new(0));
    let (scheme, port, protocol) = match upstream {
        Upstream::Length => {
            let port = spawn_h1_upstream(false, big, sent.clone());
            ("http", port, String::new())
        }
        Upstream::Chunked => {
            let port = spawn_h1_upstream(true, big, sent.clone());
            ("http", port, String::new())
        }
        Upstream::H2c => {
            let port = spawn_h2_upstream(big, sent.clone(), None);
            ("http", port, "use_h2c = true\n".to_string())
        }
        Upstream::H2Tls => {
            let (server, ca) = upstream_tls_server_config(dir.path());
            let mut server = (*server).clone();
            server.alpn_protocols = vec![b"h2".to_vec()];
            let port = spawn_h2_upstream(big, sent.clone(), Some(server));
            ("https", port, format!("tls_ca = \"{}\"\n", tp(&ca)))
        }
    };
    let ports = Ports::alloc();
    let compression = if compress {
        "[route.compression]\nenabled = true\n"
    } else {
        ""
    };
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        "[[route]]\n[route.conditions]\npath = \"/big\"\n[route.action]\ntype = \"Proxy\"\n\
         url = \"{scheme}://127.0.0.1:{port}/\"\n{protocol}{compression}"
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        sent,
    }
}

/// veil が生きていて、小さい応答を 200 で返す
fn expect_alive(env: &Env) {
    let r = fetch(
        Proto::H2Tls,
        env.ports,
        "GET",
        "/big",
        &[("x-small", "1"), ("accept-encoding", ENCODING)],
        b"",
    );
    assert_eq!(r.status, 200, "{}", env.veil.log());
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB as f64
}

fn backend() -> &'static str {
    if cfg!(feature = "epoll") {
        "epoll"
    } else {
        "default"
    }
}

/// 成功した試験の行も実行のログに残るように、標準エラーへ直接書く
fn report(line: String) {
    let _ = writeln!(std::io::stderr().lock(), "B1234 MEASURE: {line}");
}

struct Measured {
    env: Env,
    rss_delta: u64,
    sent: u64,
    /// 200 の見出しが届いたストリームの数と、そのうち `content-encoding` の在る数
    heads: usize,
    encoded: usize,
    after_close_delta: u64,
}

/// 1 接続で [`STREAMS`] 本の GET を開いて本文を読まずに持ち、最大を記録してから接続を閉じる。`body_follows` が真なら、
/// 要求の HEADERS に END_STREAM を付けず、後から空の DATA で終える
fn measure(case: &str, upstream: Upstream, compress: bool, body_follows: bool) -> Measured {
    let env = env(upstream, BODY, compress);
    let pid = env.veil.pid();
    expect_alive(&env);
    // ストリームと接続の窓は既定の 65535 のまま（合わせて 65535 バイトで送りが止まる）
    let mut c = h2_open(env.ports, true, 65535, 65535);
    let settle = Instant::now() + Duration::from_millis(500);
    while Instant::now() < settle {
        c.next().unwrap();
    }
    let (before, hwm_before) = rss(pid);
    let ids: Vec<u32> = (0..STREAMS as u32).map(|i| 1 + 2 * i).collect();
    for &id in &ids {
        if body_follows {
            // `:method: GET`・`:scheme: https`・`:path: /big`・`:authority: localhost`
            let mut block = vec![0x82, 0x87, 0x04, 4];
            block.extend_from_slice(b"/big");
            block.extend_from_slice(b"\x01\x09localhost");
            block.extend_from_slice(ACCEPT_ZSTD);
            let mut out = Vec::new();
            frame(&mut out, 1, 0x4, id, &block);
            c.send(&out);
        } else {
            c.get_with(id, "/big", ACCEPT_ZSTD);
        }
    }
    if body_follows {
        // 要求の終わりが HEADERS と同じ読みに入ると、veil は本文の揃った要求として溜める経路へ回す
        std::thread::sleep(Duration::from_millis(500));
        for &id in &ids {
            let mut out = Vec::new();
            frame(&mut out, 0, 0x1, id, b"");
            c.send(&out);
        }
    }

    let start = Instant::now();
    let (mut peak, mut heads, mut encoded) = (before, 0, 0);
    let (mut resets, mut closed) = (0, false);
    let mut last = (0, 0, 0);
    let mut last_change = start;
    // 同期の圧縮がワーカーを塞ぐ間は何も届かないので、見出しが揃うまでは静かでも終えない
    while ((heads < STREAMS && !closed) || last_change.elapsed() < QUIET)
        && start.elapsed() < MEASURE_LIMIT
    {
        if closed {
            std::thread::sleep(Duration::from_millis(100));
        } else {
            match c.next() {
                Ok(Some(f)) => match f.kind {
                    1 => {
                        let (status, is_encoded) = c.head(&f.payload);
                        assert_eq!(status, 200, "{case}\n{}", env.veil.log());
                        heads += 1;
                        encoded += usize::from(is_encoded);
                    }
                    3 => resets += 1,
                    7 => closed = true,
                    _ => {}
                },
                Ok(None) => {}
                Err(_) => closed = true,
            }
        }
        peak = peak.max(rss(pid).0);
        // VmRSS は 4 MiB より細かい揺れを変化と見ない
        let now = (
            env.sent.load(Ordering::Relaxed),
            peak / (4 * MIB as u64),
            heads,
        );
        if now != last {
            last = now;
            last_change = Instant::now();
        }
    }
    // 読みの合間の最大は `VmHWM` で拾う（起動の時の最大より高くなった分だけ）
    let hwm = rss(pid).1;
    if hwm > hwm_before {
        peak = peak.max(hwm);
    }
    let secs = start.elapsed().as_secs_f64();
    let rss_delta = peak.saturating_sub(before);
    let sent = env.sent.load(Ordering::Relaxed);
    report(format!(
        "case={case} streams={STREAMS} size={}MiB rss_delta_mib={:.1} upstream_sent_mib={:.1} \
         heads={heads} encoded={encoded} resets={resets} closed_by_veil={closed} secs={secs:.1} \
         baseline_mib={:.1} backend={}",
        BODY / MIB,
        mib(rss_delta),
        mib(sent),
        mib(before),
        backend()
    ));

    drop(c);
    let deadline = Instant::now() + Duration::from_secs(30);
    let after_close_delta = loop {
        let delta = rss(pid).0.saturating_sub(before);
        if delta < RETURN_LIMIT || Instant::now() >= deadline {
            break delta;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    report(format!(
        "case={case} after_close_delta_mib={:.1} backend={}",
        mib(after_close_delta),
        backend()
    ));
    Measured {
        env,
        rss_delta,
        sent,
        heads,
        encoded,
        after_close_delta,
    }
}

/// 上限の断言。全部の違いを集めて 1 回で出す
fn expect_bounded(case: &str, m: Measured, compress: bool, bound: u64, sent_limit: u64) {
    expect_alive(&m.env);
    let mut failures = Vec::new();
    if m.heads != STREAMS {
        failures.push(format!("{} of {STREAMS} response heads arrived", m.heads));
    }
    if compress && m.encoded == 0 {
        failures.push("no response was compressed".to_string());
    }
    if !compress && m.encoded != 0 {
        failures.push(format!("{} responses were compressed", m.encoded));
    }
    if m.rss_delta >= bound {
        failures.push(format!(
            "one connection grew VmRSS by {:.1} MiB (limit {:.0} MiB)",
            mib(m.rss_delta),
            mib(bound)
        ));
    }
    if m.sent >= sent_limit {
        failures.push(format!(
            "the upstream was not held back: {:.1} MiB sent (limit {:.0} MiB)",
            mib(m.sent),
            mib(sent_limit)
        ));
    }
    if m.after_close_delta >= RETURN_LIMIT {
        failures.push(format!(
            "VmRSS stayed {:.1} MiB up after the connection closed",
            mib(m.after_close_delta)
        ));
    }
    assert!(failures.is_empty(), "{case}:\n{}", failures.join("\n"));
}

fn bounded_case(case: &str, upstream: Upstream, compress: bool, body_follows: bool) {
    let _serial = serial();
    let m = measure(case, upstream, compress, body_follows);
    expect_bounded(case, m, compress, BOUND, (STREAMS * BODY) as u64 / 2);
}

/// 溜めずに流す普通の GET（圧縮しない）の上限。実測は VmRSS の増えが約 26 MiB・上流が送れた量が約 20 MiB で、
/// [`BOUND`] のままだと、まとめて送る量の境が数 MiB に広がっても通る
fn streamed_get_case(case: &str, upstream: Upstream) {
    let _serial = serial();
    let m = measure(case, upstream, false, false);
    expect_bounded(case, m, false, 64 * MIB as u64, 128 * MIB as u64);
}

/// 圧縮のために溜める道を量だけ測る（全部の見出しが 200 で届き、veil が生きている事は確かめる）
fn buffered_case(case: &str) {
    let _serial = serial();
    let m = measure(case, Upstream::H2c, true, false);
    expect_alive(&m.env);
    assert_eq!(m.heads, STREAMS, "{case}\n{}", m.env.veil.log());
}

// 圧縮の場合の 3 本は、B-1234 の直し（流しながらの圧縮）が入るまで落ちる。直しの単位がこの `#[ignore]` を外す
// （`docs/dev/workflow-and-testing.md` の決まり = 理由と票）。
#[test]
#[ignore = "B-1234: red until compressed responses are streamed with a bounded compressor (the fix removes this)"]
fn b1234_h2_compressed_h1_known_length_is_bounded() {
    bounded_case("compressed/h1-length", Upstream::Length, true, false);
}

#[test]
#[ignore = "B-1234: red until compressed responses are streamed with a bounded compressor (the fix removes this)"]
fn b1234_h2_compressed_h1_chunked_is_bounded() {
    bounded_case("compressed/h1-chunked", Upstream::Chunked, true, false);
}

#[test]
#[ignore = "B-1234: red until compressed responses are streamed with a bounded compressor (the fix removes this)"]
fn b1234_h2_compressed_h2c_streaming_is_bounded() {
    bounded_case("compressed/h2c-streaming", Upstream::H2c, true, true);
}

#[test]
fn b1234_h2_identity_h1_known_length_is_bounded() {
    bounded_case("identity/h1-length", Upstream::Length, false, false);
}

#[test]
fn b1234_h2_identity_h1_chunked_is_bounded() {
    bounded_case("identity/h1-chunked", Upstream::Chunked, false, false);
}

#[test]
fn b1234_h2_identity_h2c_streaming_is_bounded() {
    bounded_case("identity/h2c-streaming", Upstream::H2c, false, true);
}

#[test]
fn b1234_h2_compressed_h2c_buffered_measure() {
    buffered_case("compressed/h2c-buffered");
}

// B-1353: 本文の無い要求（HEADERS に END_STREAM）の応答も、丸ごと溜めずに背圧つきで流す
#[test]
fn b1353_h2_identity_h2c_get_is_bounded() {
    streamed_get_case("identity/h2c-get", Upstream::H2c);
}

#[test]
fn b1353_h2_identity_tls_h2_get_is_bounded() {
    streamed_get_case("identity/tls-h2-get", Upstream::H2Tls);
}

/// B-1353: HTTP/1.1 の 8 接続（1 接続に 1 要求）が h2c の上流の大きい応答を読まずに持つ
#[test]
fn b1353_h1_identity_h2c_get_is_bounded() {
    const CONNECTIONS: usize = 8;
    const LIMIT: u64 = 64 * MIB as u64;
    let _serial = serial();
    let env = env(Upstream::H2c, BODY, false);
    let pid = env.veil.pid();
    expect_alive(&env);
    let (before, _) = rss(pid);
    let clients: Vec<TcpStream> = (0..CONNECTIONS)
        .map(|_| {
            let mut s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
            s.write_all(b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            s
        })
        .collect();
    let mut peak = before;
    let mut last = (0, 0);
    let mut last_change = Instant::now();
    let start = Instant::now();
    while last_change.elapsed() < QUIET && start.elapsed() < MEASURE_LIMIT {
        std::thread::sleep(Duration::from_millis(100));
        peak = peak.max(rss(pid).0);
        let now = (env.sent.load(Ordering::Relaxed), peak / (4 * MIB as u64));
        if now != last {
            last = now;
            last_change = Instant::now();
        }
    }
    let sent = env.sent.load(Ordering::Relaxed);
    // 応答は始まっている（止まっているのは、読まないクライアントのため）
    let mut first = [0u8; 12];
    for mut s in &clients {
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"HTTP/1.1 200", "{}", env.veil.log());
    }
    let grown = peak - before;
    report(format!(
        "case=h1/h2c-get connections={CONNECTIONS} size={}MiB rss_delta_mib={:.1} \
         upstream_sent_mib={:.1} backend={}",
        BODY / MIB,
        mib(grown),
        mib(sent),
        backend()
    ));
    assert!(
        grown < LIMIT && sent < (CONNECTIONS * BODY) as u64 / 2,
        "VmRSS grew by {:.1} MiB (limit {:.0} MiB); the upstream sent {:.1} MiB",
        mib(grown),
        mib(LIMIT),
        mib(sent)
    );
    drop(clients);
    expect_alive(&env);
}

/// 上流の本文が縮みにくい事（gzip・zstd とも 7 割以上残る。周期をまたぐ長さで見る）と、veil の 1 応答の圧縮の時間
#[test]
fn b1234_codec_speed() {
    let _serial = serial();
    let block = printable_block();
    // gzip の窓は 32 KiB なので短くてよい（`fetch` の期限は 15 秒）。zstd は周期をまたぐ長さにする
    for (encoding, len) in [("gzip", 4 * MIB), (ENCODING, PERIOD + 2 * MIB)] {
        let env = env(Upstream::Length, len, true);
        let expected: Vec<u8> = block.iter().cycle().take(len).copied().collect();
        let start = Instant::now();
        let r = fetch(
            Proto::H2Tls,
            env.ports,
            "GET",
            "/big",
            &[("accept-encoding", encoding)],
            b"",
        );
        let secs = start.elapsed().as_secs_f64();
        assert_eq!(r.status, 200, "{}", env.veil.log());
        assert_eq!(r.header("content-encoding"), Some(encoding));
        let mut decoded = Vec::new();
        if encoding == "gzip" {
            flate2::read::GzDecoder::new(&r.body[..])
                .read_to_end(&mut decoded)
                .unwrap();
        } else {
            zstd::stream::copy_decode(&r.body[..], &mut decoded).unwrap();
        }
        assert!(decoded == expected, "{encoding}: decoded body differs");
        let ratio = r.body.len() as f64 / len as f64;
        report(format!(
            "codec={encoding} size_mib={} compressed_ratio={ratio:.2} secs={secs:.2} backend={}",
            len / MIB,
            backend()
        ));
        assert!(ratio > 0.7, "{encoding}: {ratio}");
    }
}
