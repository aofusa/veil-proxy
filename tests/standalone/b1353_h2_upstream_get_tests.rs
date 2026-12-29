//! B-1353: 本文の無い要求（普通の GET）への、HTTP/2 の上流（h2c・ALPN で h2 を選ぶ TLS）の応答の届き方。
//!
//! 決まった量（[`T`]）の内で終わる応答は 1 回でまとめて、超える応答は流しながら送る。どちらでも中身・見出し・トレーラーが
//! 同じに届く事、64 MiB を超える応答が最後まで届く事、途中で切れた応答が完結して見えない事、本文の全体が要るルート
//! （`buffering = "full"`・圧縮の対象の応答）は溜めてから送る事を見る。持つメモリの上限は
//! `b1234_compress_memory_bound_tests` の `b1353_` の試験で見る。
// 理由付き allow: 試験のクライアントの同期 I/O（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
/// 流し始める境（`upstream_mux::RELAY_THRESHOLD`）
const T: usize = 256 * KIB;
/// 本文の繰り返しの周期（フレーム・チャネル・境の大きさの倍数にしない）
const PERIOD: usize = MIB + 7;

fn block() -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut block = Vec::with_capacity(PERIOD + 8);
    while block.len() < PERIOD {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        block.extend_from_slice(&x.to_le_bytes());
    }
    block.truncate(PERIOD);
    block
}

/// `body` が、上流の送る `len` バイトの本文と同じか（違えば、違いの場所）
fn check_body(body: &[u8], len: usize) -> Result<(), String> {
    if body.len() != len {
        return Err(format!("{} of {len} body bytes arrived", body.len()));
    }
    let block = block();
    for (i, part) in body.chunks(PERIOD).enumerate() {
        if part != &block[..part.len()] {
            return Err(format!("the body differs in block {i}"));
        }
    }
    Ok(())
}

/// 上流の 1 接続。要求の `x-len` の長さの本文を返す。`x-flags` の字: `l` = `content-length` を付ける、`t` = トレーラーを
/// 付ける、`p` = `text/plain`（無ければ圧縮の対象でない型）、`x` = 半分を送ってリセットする
async fn serve<I>(io: I, block: Arc<Vec<u8>>, seen: Arc<AtomicUsize>)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(mut conn) = h2::server::handshake(io).await else {
        return;
    };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
        seen.fetch_add(1, Ordering::Relaxed);
        let header = |name: &str| {
            let value = req.headers().get(name).and_then(|v| v.to_str().ok());
            value.unwrap_or("").to_string()
        };
        let len: usize = header("x-len").parse().unwrap_or(0);
        let flags = header("x-flags");
        let block = block.clone();
        tokio::spawn(async move {
            let mut head = http::Response::builder().status(200).header(
                "content-type",
                if flags.contains('p') {
                    "text/plain"
                } else {
                    "application/octet-stream"
                },
            );
            head = head.header("x-from", "upstream");
            if flags.contains('l') {
                head = head.header("content-length", len);
            }
            let trailers = flags.contains('t');
            let end = len == 0 && !trailers;
            let Ok(mut tx) = respond.send_response(head.body(()).unwrap(), end) else {
                return;
            };
            let stop = if flags.contains('x') { len / 2 } else { len };
            let mut at = 0;
            while at < stop {
                let off = at % PERIOD;
                let want = (stop - at).min(PERIOD - off).min(64 * KIB);
                tx.reserve_capacity(want);
                if tx.capacity() == 0 {
                    match std::future::poll_fn(|cx| tx.poll_capacity(cx)).await {
                        Some(Ok(_)) => continue,
                        _ => return,
                    }
                }
                let n = want.min(tx.capacity());
                let data = Bytes::copy_from_slice(&block[off..off + n]);
                at += n;
                if tx.send_data(data, at == len && !trailers).is_err() {
                    return;
                }
            }
            if flags.contains('x') {
                // 送った分が veil に届いてからリセットする（h2 はリセットで送る前のデータを捨てる）
                tokio::time::sleep(Duration::from_millis(500)).await;
                tx.send_reset(h2::Reason::INTERNAL_ERROR);
            } else if trailers {
                let mut t = http::HeaderMap::new();
                t.insert("grpc-status", "0".parse().unwrap());
                t.insert("grpc-message", "done".parse().unwrap());
                let _ = tx.send_trailers(t);
            }
        });
    }
}

fn spawn_upstream(tls: Option<rustls::ServerConfig>, seen: Arc<AtomicUsize>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut incoming = tokio_incoming_until_test_end(l);
    let acceptor = tls.map(|c| tokio_rustls::TlsAcceptor::from(Arc::new(c)));
    let block = Arc::new(block());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(tcp) = incoming.recv().await {
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                let (acceptor, block, seen) = (acceptor.clone(), block.clone(), seen.clone());
                tokio::spawn(async move {
                    match acceptor {
                        None => serve(tcp, block, seen).await,
                        Some(a) => {
                            if let Ok(tls) = a.accept(tcp).await {
                                serve(tls, block, seen).await;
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
    /// 上流に届いた要求の数
    seen: Arc<AtomicUsize>,
}

/// `/h2c`・`/tls`（上流の形）と、h2c の上流への `/zip`（圧縮）・`/full`（`buffering = "full"`）・`/cache-1`〜`/cache-3`
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let seen = Arc::new(AtomicUsize::new(0));
    let clear = spawn_upstream(None, seen.clone());
    let (server, ca) = upstream_tls_server_config(dir.path());
    let mut server = (*server).clone();
    server.alpn_protocols = vec![b"h2".to_vec()];
    let tls = spawn_upstream(Some(server), seen.clone());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let h2c = |extra: &str| {
        (
            format!("http://127.0.0.1:{clear}/"),
            format!("use_h2c = true\n{extra}"),
        )
    };
    let cache = "[route.cache]\nenabled = true\nmethods = [\"GET\"]\ncacheable_statuses = [200]\n";
    let routes = [
        ("/h2c", h2c("")),
        (
            "/tls",
            (
                format!("https://127.0.0.1:{tls}/"),
                format!("tls_ca = \"{}\"\n", tp(&ca)),
            ),
        ),
        ("/zip", h2c("[route.compression]\nenabled = true\n")),
        ("/full", h2c("[route.buffering]\nmode = \"full\"\n")),
        ("/cache-1", h2c(cache)),
        ("/cache-2", h2c(cache)),
        ("/cache-3", h2c(cache)),
    ];
    for (path, (url, extra)) in routes {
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
        seen,
    }
}

fn get(env: &Env, proto: Proto, path: &str, len: usize, flags: &str) -> HttpResponse {
    let len = len.to_string();
    let headers = [
        ("x-len", len.as_str()),
        ("x-flags", flags),
        ("accept-encoding", "zstd"),
    ];
    fetch(proto, env.ports, "GET", path, &headers, b"")
}

/// HTTP/2 の応答の見出しの後の、届いた本文の長さ・トレーラー・終わり方（`Err` はリセットなどの誤り）
struct H2Tail {
    status: u16,
    received: usize,
    trailers: Option<http::HeaderMap>,
    end: Result<(), String>,
}

fn h2_get(env: &Env, path: &str, len: usize, flags: &str) -> H2Tail {
    let ports = env.ports;
    let request = h2_request(
        true,
        ports.tls,
        "GET",
        path,
        &[
            ("x-len".to_string(), len.to_string()),
            ("x-flags".to_string(), flags.to_string()),
            ("accept-encoding".to_string(), "zstd".to_string()),
        ],
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = async move {
        let mut client = h2_connect(true, ports.tls).await.unwrap();
        let (response, _) = client.send_request(request, true).unwrap();
        let response = response.await.unwrap();
        let status = response.status().as_u16();
        let mut body = response.into_body();
        let mut received = 0;
        let mut end = Ok(());
        while let Some(chunk) = body.data().await {
            match chunk {
                Ok(c) => {
                    received += c.len();
                    let _ = body.flow_control().release_capacity(c.len());
                }
                Err(e) => {
                    end = Err(e.to_string());
                    break;
                }
            }
        }
        let trailers = match &end {
            Ok(()) => body.trailers().await.unwrap(),
            Err(_) => None,
        };
        H2Tail {
            status,
            received,
            trailers,
            end,
        }
    };
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(15), run).await })
        .unwrap_or_else(|_| panic!("GET {path} timed out\n{}", env.veil.log()))
}

/// HTTP/1.1 の応答を、接続が閉じるまで生のまま読む
fn h1_raw(env: &Env, path: &str, len: usize, flags: &str) -> Vec<u8> {
    let mut s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-len: {len}\r\n\
             x-flags: {flags}\r\n\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let mut raw = Vec::new();
    // 途中で切る接続は RST で終わることがある
    let _ = s.read_to_end(&mut raw);
    raw
}

/// 境の前後の応答が、見出し・長さ・中身とも変わらずに届く
#[test]
fn b1353_responses_around_the_threshold_arrive_unchanged() {
    let env = env();
    for path in ["/h2c", "/tls"] {
        for len in [0, KIB, T - 1, T, T + 1, 3 * T] {
            for flags in ["l", ""] {
                for proto in [Proto::H2Tls, Proto::H2c, Proto::H1] {
                    // `http2 = "auto"` のルートは、HTTP/1.1 の要求には h2 を申し出ない（この上流は h2 だけを話す）
                    if (proto, path) == (Proto::H1, "/tls") {
                        continue;
                    }
                    let case = format!("{proto:?} {path} len={len} flags={flags:?}");
                    let r = get(&env, proto, path, len, flags);
                    assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
                    check_body(&r.body, len).unwrap_or_else(|e| panic!("{case}: {e}"));
                    assert_eq!(r.header("x-from"), Some("upstream"), "{case}");
                    let declared = r.header("content-length").map(str::to_string);
                    if flags == "l" {
                        assert_eq!(declared, Some(len.to_string()), "{case}");
                    } else if proto != Proto::H1 {
                        assert_eq!(declared, None, "{case}");
                    }
                }
            }
        }
    }
}

/// 64 MiB を超える応答が最後まで届く（以前は、溜める上限を超えて 502 になった）
#[test]
fn b1353_responses_over_64_mib_arrive_whole() {
    const LEN: usize = 80 * MIB;
    let env = env();
    for (proto, path, flags) in [
        (Proto::H2Tls, "/h2c", "l"),
        (Proto::H2Tls, "/h2c", ""),
        (Proto::H2c, "/tls", "l"),
        (Proto::H1, "/h2c", "l"),
        (Proto::H1, "/h2c", ""),
    ] {
        let case = format!("{proto:?} {path} flags={flags:?}");
        let r = get(&env, proto, path, LEN, flags);
        assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
        check_body(&r.body, LEN).unwrap_or_else(|e| panic!("{case}: {e}"));
    }
}

/// トレーラーは、まとめて送る応答でも、流す応答でも届く
#[cfg(feature = "grpc")]
#[test]
fn b1353_trailers_arrive_on_both_paths() {
    let env = env();
    for path in ["/h2c", "/tls"] {
        for len in [KIB, T + 1, 4 * T] {
            let case = format!("{path} len={len}");
            let r = h2_get(&env, path, len, "t");
            assert_eq!((r.status, r.received), (200, len), "{case}");
            assert_eq!(r.end, Ok(()), "{case}");
            let trailers = r.trailers.unwrap_or_else(|| panic!("{case}: no trailers"));
            assert_eq!(trailers["grpc-status"], "0", "{case}");
            assert_eq!(trailers["grpc-message"], "done", "{case}");
        }
    }
    // HTTP/1.1 のクライアントへは、流す応答のトレーラーを chunked のトレーラー部で送る
    let raw = h1_raw(&env, "/h2c", 4 * T, "t");
    let tail = String::from_utf8_lossy(&raw[raw.len().saturating_sub(64)..]).into_owned();
    assert!(
        tail.ends_with("\r\n0\r\ngrpc-status: 0\r\ngrpc-message: done\r\n\r\n"),
        "{tail:?}"
    );
}

/// 流し始めた後に上流が切った応答は、完結して見えない
#[test]
fn b1353_a_response_cut_off_by_the_upstream_does_not_look_complete() {
    const LEN: usize = 4 * T;
    let env = env();
    for path in ["/h2c", "/tls"] {
        for flags in ["xl", "x"] {
            let case = format!("{path} flags={flags}");
            let r = h2_get(&env, path, LEN, flags);
            assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
            assert!(r.end.is_err(), "{case}: ended after {} bytes", r.received);
            assert!(r.received <= LEN / 2, "{case}: {}", r.received);
        }
    }
    for flags in ["xl", "x"] {
        let raw = h1_raw(&env, "/h2c", LEN, flags);
        assert!(raw.starts_with(b"HTTP/1.1 200"), "{flags}");
        assert!(!raw.ends_with(b"0\r\n\r\n"), "{flags}: a complete response");
        assert!(raw.len() < LEN * 3 / 4, "{flags}: {}", raw.len());
    }
}

/// 本文の全体が要るルートは、終わりまで受けてから送る: 途中で切れた応答は 502。圧縮の対象でない応答は流す
#[test]
fn b1353_routes_that_need_the_whole_body_still_collect_it() {
    const LEN: usize = 4 * T;
    let env = env();
    for (path, flags, status) in [
        ("/full", "xp", 502),
        ("/zip", "xp", 502),
        ("/zip", "x", 200),
        ("/h2c", "xp", 200),
    ] {
        let case = format!("{path} flags={flags}");
        let r = h2_get(&env, path, LEN, flags);
        assert_eq!(r.status, status, "{case}\n{}", env.veil.log());
        assert_eq!(r.end.is_err(), status == 200, "{case}");
        let raw = h1_raw_zstd(&env, path, LEN, flags);
        let expected = format!("HTTP/1.1 {status} ");
        assert!(raw.starts_with(expected.as_bytes()), "HTTP/1.1 {case}");
    }
    for proto in [Proto::H2Tls, Proto::H1] {
        let r = get(&env, proto, "/full", LEN, "");
        assert_eq!(r.status, 200, "{proto:?}\n{}", env.veil.log());
        check_body(&r.body, LEN).unwrap_or_else(|e| panic!("{proto:?} /full: {e}"));
        let r = get(&env, proto, "/zip", LEN, "p");
        assert_eq!(r.header("content-encoding"), Some("zstd"), "{proto:?}");
        let mut plain = Vec::new();
        zstd::stream::copy_decode(&r.body[..], &mut plain).unwrap();
        check_body(&plain, LEN).unwrap_or_else(|e| panic!("{proto:?} /zip: {e}"));
        let r = get(&env, proto, "/zip", LEN, "");
        assert_eq!(r.header("content-encoding"), None, "{proto:?}");
        check_body(&r.body, LEN).unwrap_or_else(|e| panic!("{proto:?} /zip identity: {e}"));
    }
}

/// [`h1_raw`] に `Accept-Encoding: zstd` を付けたもの（`x-flags` の後ろの行として足す）
fn h1_raw_zstd(env: &Env, path: &str, len: usize, flags: &str) -> Vec<u8> {
    h1_raw(env, path, len, &format!("{flags}\r\nAccept-Encoding: zstd"))
}

/// キャッシュは、流す応答も取り込みの上限（10 MiB）まで保存する。上限を超えたら、保存だけをやめて全部を届ける
#[cfg(feature = "cache")]
#[test]
fn b1353_streamed_responses_are_cached_up_to_the_capture_limit() {
    for proto in [Proto::H2Tls, Proto::H1] {
        let env = env();
        for (path, len, upstream_requests) in [
            ("/cache-1", KIB, 1),
            ("/cache-2", 4 * T, 1),
            ("/cache-3", 11 * MIB, 2),
        ] {
            let case = format!("{proto:?} {path} len={len}");
            let before = env.seen.load(Ordering::Relaxed);
            for round in 0..2 {
                let r = get(&env, proto, path, len, "l");
                assert_eq!(r.status, 200, "{case} round {round}\n{}", env.veil.log());
                check_body(&r.body, len).unwrap_or_else(|e| panic!("{case} round {round}: {e}"));
            }
            let requests = env.seen.load(Ordering::Relaxed) - before;
            assert_eq!(requests, upstream_requests, "{case}");
        }
        // 途中で切れた応答は保存しない
        let before = env.seen.load(Ordering::Relaxed);
        for _ in 0..2 {
            let _ = h1_raw(&env, "/cache-3", 4 * T, "xl");
        }
        assert_eq!(env.seen.load(Ordering::Relaxed) - before, 2);
    }
}
