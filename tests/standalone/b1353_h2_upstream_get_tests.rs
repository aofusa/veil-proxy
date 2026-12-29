//! B-1353: 本文の無い要求（普通の GET）への、HTTP/2 の上流（h2c・ALPN で h2 を選ぶ TLS）の応答の届き方。
//!
//! 決まった量（[`T`]）の内で終わる応答は 1 回でまとめて、超える応答は流しながら送る。どちらでも中身・見出し・トレーラーが
//! 同じに届く事、64 MiB を超える応答が最後まで届く事、途中で切れた応答が完結して見えない事、本文の全体が要るルート
//! （`buffering = "full"`・圧縮の対象の応答）は溜めてから送る事を見る。持つメモリの上限は
//! `b1234_compress_memory_bound_tests` の `b1353_` の試験で見る。
//!
//! ほかに、壊れた上流（見出しの前の本文・宣言と違う長さ）・HTTP/1.1 へ送るトレーラーの欄・本文を送らない応答・流す道の
//! Wasm の段と stale-if-error・読まずに切った後の上流の接続を見る。
// 理由付き allow: 試験のクライアントの同期 I/O（テストだけ。データプレーン非経由）。
#![allow(clippy::disallowed_methods)]

#[cfg(target_os = "linux")]
use super::b893_static_large_file_tests::rss;
use super::h2_raw_client::{frame, h2_open};
use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const KIB: usize = 1024;
pub(super) const MIB: usize = 1024 * KIB;
/// 流し始める境（`upstream_mux::RELAY_THRESHOLD`）
pub(super) const T: usize = 256 * KIB;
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
pub(super) fn check_body(body: &[u8], len: usize) -> Result<(), String> {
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

/// 偽の上流と試験のクライアントが共有する数え
#[derive(Default)]
struct Seen {
    /// 上流に届いた要求の数
    requests: AtomicUsize,
    /// 上流が受けた接続の数
    conns: AtomicUsize,
    /// 上流が送った（フロー制御の空きに渡した）本文の量
    sent: AtomicUsize,
    /// クライアントが応答の見出しを受けた回数（`x` の上流が切る合図）
    heads: AtomicUsize,
    /// 送り終える前に veil が捨てた応答の数
    dropped: AtomicUsize,
}

/// 上流の 1 接続。要求の `x-len` の長さの本文を返す。`x-flags` の字: `l` = `content-length` を付ける、`t` = gRPC の
/// トレーラーを付ける、`T` = 枠・認証などの欄を混ぜたトレーラーを付ける、`p` = `text/plain`（無ければ圧縮の対象で
/// ない型）、`m` = `cache-control: max-age=1`、`x` = 半分を送り、クライアントが見出しを受けたらリセットする、`X` = 半分を
/// 送ってすぐリセットする。`x-status` はステータス、`x-decl` は本文の長さと無関係に宣言する `content-length`（`,` で
/// 区切った数だけ行にする）。`s` = 半分を送り、ストリームを開いたまま送るのをやめる
async fn serve<I>(io: I, block: Arc<Vec<u8>>, seen: Arc<Seen>)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(mut conn) = h2::server::handshake(io).await else {
        return;
    };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
        seen.requests.fetch_add(1, Ordering::Relaxed);
        // この要求より後にクライアントが見出しを受けた事を、`x` の合図にする
        let cut = seen.heads.load(Ordering::SeqCst);
        let header = |name: &str| {
            let value = req.headers().get(name).and_then(|v| v.to_str().ok());
            value.unwrap_or("").to_string()
        };
        let len: usize = header("x-len").parse().unwrap_or(0);
        let flags = header("x-flags");
        let status: u16 = header("x-status").parse().unwrap_or(200);
        let declared = header("x-decl");
        let (block, seen) = (block.clone(), seen.clone());
        tokio::spawn(async move {
            let mut head = http::Response::builder().status(status).header(
                "content-type",
                if flags.contains('p') {
                    "text/plain"
                } else {
                    "application/octet-stream"
                },
            );
            head = head.header("x-from", "upstream");
            if !declared.is_empty() {
                for value in declared.split(',') {
                    head = head.header("content-length", value);
                }
            } else if flags.contains('l') {
                head = head.header("content-length", len);
            }
            if flags.contains('m') {
                head = head.header("cache-control", "max-age=1");
            }
            let trailers = flags.contains('t') || flags.contains('T');
            let end = len == 0 && !trailers;
            let Ok(mut tx) = respond.send_response(head.body(()).unwrap(), end) else {
                return;
            };
            let cut_off = flags.contains('x') || flags.contains('X');
            let stall = flags.contains('s');
            let stop = if cut_off || stall { len / 2 } else { len };
            let mut at = 0;
            while at < stop {
                let off = at % PERIOD;
                let want = (stop - at).min(PERIOD - off).min(64 * KIB);
                tx.reserve_capacity(want);
                if tx.capacity() == 0 {
                    match std::future::poll_fn(|cx| tx.poll_capacity(cx)).await {
                        Some(Ok(_)) => continue,
                        _ => {
                            seen.dropped.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                    }
                }
                let n = want.min(tx.capacity());
                let data = Bytes::copy_from_slice(&block[off..off + n]);
                at += n;
                if tx.send_data(data, at == len && !trailers).is_err() {
                    return;
                }
                seen.sent.fetch_add(n, Ordering::Relaxed);
            }
            if stall {
                // 試験のクライアントが止まりを見分けるより長く持つ（`tx` を捨てるとリセットになる）
                tokio::time::sleep(Duration::from_secs(60)).await;
            } else if cut_off {
                // `x`: クライアントが見出しを受ける（veil が本文を受けて流し始めた）まで待つ。h2 はリセットで送る前の
                // データを捨てるので、時間でなく合図で切る。`X` は待たない（半分はストリームの受信ウィンドウより大きいので、
                // 送り終えた時点で veil は見出しと本文の先を受けている）
                let deadline = Instant::now() + Duration::from_secs(10);
                while flags.contains('x')
                    && seen.heads.load(Ordering::SeqCst) == cut
                    && Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                tx.send_reset(h2::Reason::INTERNAL_ERROR);
            } else if flags.contains('T') {
                let mut t = http::HeaderMap::new();
                for (name, value) in [
                    ("x-checksum", "abc123"),
                    ("x-secret", "hidden"),
                    ("content-length", "1"),
                    ("content-type", "text/html"),
                    ("set-cookie", "a=b"),
                    ("cache-control", "no-store"),
                    ("authorization", "Basic eDp5"),
                    ("location", "http://elsewhere/"),
                ] {
                    t.insert(name, value.parse().unwrap());
                }
                let _ = tx.send_trailers(t);
            } else if trailers {
                let mut t = http::HeaderMap::new();
                t.insert("grpc-status", "0".parse().unwrap());
                t.insert("grpc-message", "done".parse().unwrap());
                let _ = tx.send_trailers(t);
            }
        });
    }
}

fn spawn_upstream(tls: Option<rustls::ServerConfig>, seen: Arc<Seen>) -> u16 {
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
                seen.conns.fetch_add(1, Ordering::Relaxed);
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

/// HEADERS より前の本文の数（16 KiB ずつ。合わせて [`T`] の 2 倍）
const HEADLESS_FRAMES: usize = 32;

/// HEADERS を送らずに DATA だけを返す上流の 1 接続（h2 クレートでは作れないので、フレームを直接書く）
fn serve_headless(s: &mut TcpStream) -> std::io::Result<()> {
    let mut preface = [0u8; 24];
    s.read_exact(&mut preface)?;
    let mut out = Vec::new();
    frame(&mut out, 4, 0, 0, b"");
    s.write_all(&out)?;
    loop {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)?;
        let mut payload = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
        s.read_exact(&mut payload)?;
        let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
        match h[3] {
            4 if h[4] & 1 == 0 => {
                let mut out = Vec::new();
                frame(&mut out, 4, 1, 0, b"");
                s.write_all(&out)?;
            }
            1 => {
                for i in 0..HEADLESS_FRAMES {
                    let mut out = Vec::new();
                    let end = u8::from(i + 1 == HEADLESS_FRAMES);
                    frame(&mut out, 0, end, stream, &[b'x'; 16 * KIB]);
                    s.write_all(&out)?;
                    // veil が受け取る前に、ストリームのウィンドウを超えて積み上げない
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            _ => {}
        }
    }
}

fn spawn_headless_upstream() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut s in incoming.flatten() {
            std::thread::spawn(move || {
                let _ = serve_headless(&mut s);
            });
        }
    });
    port
}

pub(super) struct Env {
    _dir: tempfile::TempDir,
    pub(super) veil: VeilProcess,
    pub(super) ports: Ports,
    seen: Arc<Seen>,
}

/// パス `path` の中継のルート（`extra` は `[route.action]` の残りの行と、後ろの表）
fn push_route(config: &mut String, head: &str, path: &str, url: &str, extra: &str) {
    config.push_str(&format!(
        "[[route]]\n{head}[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Proxy\"\n\
         url = \"{url}\"\n{extra}"
    ));
}

/// `/h2c`・`/tls`（上流の形）と、h2c の上流への `/zip`（圧縮）・`/full`（`buffering = "full"`）・`/cache-1`〜`/cache-3`・
/// `/sie-h2`・`/sie-h1`（stale-if-error）、`X-Secret` を消す `/strip`・`/strip-tls`（`http2 = "on"`）、見出しの無い上流の
/// `/raw`
pub(super) fn env() -> Env {
    env_with(false)
}

/// [`env`] の、TLS の待ち受けで kTLS を使う版（`ktls`）。kTLS を使えなければ接続を断る
pub(super) fn env_with(ktls: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let seen = Arc::new(Seen::default());
    let clear = spawn_upstream(None, seen.clone());
    let (server, ca) = upstream_tls_server_config(dir.path());
    let mut server = (*server).clone();
    server.alpn_protocols = vec![b"h2".to_vec()];
    let tls = spawn_upstream(Some(server), seen.clone());
    let headless = spawn_headless_upstream();
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    if ktls {
        config = config.replace(
            "ktls_enabled = false",
            "ktls_enabled = true\nktls_fallback_enabled = false",
        );
    }
    let h2c = |extra: &str| {
        (
            format!("http://127.0.0.1:{clear}/"),
            format!("use_h2c = true\n{extra}"),
        )
    };
    let cache = "[route.cache]\nenabled = true\nmethods = [\"GET\"]\ncacheable_statuses = [200]\n";
    let sie = format!("{cache}stale_if_error = true\n");
    let strip = "[route.security]\nremove_response_headers = [\"X-Secret\"]\n";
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
        ("/sie-h2", h2c(&sie)),
        ("/sie-h1", h2c(&sie)),
        ("/strip", h2c(strip)),
        (
            "/strip-tls",
            (
                format!("https://127.0.0.1:{tls}/"),
                format!("http2 = \"on\"\ntls_ca = \"{}\"\n{strip}", tp(&ca)),
            ),
        ),
        (
            "/raw",
            (
                format!("http://127.0.0.1:{headless}/"),
                "use_h2c = true\n".to_string(),
            ),
        ),
    ];
    for (path, (url, extra)) in routes {
        push_route(&mut config, "", path, &url, &extra);
    }
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        seen,
    }
}

/// 応答の見出しの段で、ローカルレスポンス（本文 `local`）を返すモジュール
#[cfg(feature = "wasm")]
const LOCAL_RESPONSE: &str = r#"
(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "local")
  (global $bump (mut i32) (i32.const 1024))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 16) (i32.const 5)
                     (i32.const 0) (i32.const 0) (i32.const 0)))
    (i32.const 1)))
"#;

/// h2c の上流への `/wasm`（応答の見出しを足す `header_filter`）・`/wasm-local`（[`LOCAL_RESPONSE`]）
#[cfg(feature = "wasm")]
fn wasm_env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let seen = Arc::new(Seen::default());
    let clear = spawn_upstream(None, seen.clone());
    // 生成される .cwasm を作業ツリーに残さないよう一時ディレクトリへ写す
    let header_filter = dir.path().join("header_filter.wasm");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wasm/header_filter.wasm"),
        &header_filter,
    )
    .unwrap();
    let local = dir.path().join("local.wat");
    std::fs::write(&local, LOCAL_RESPONSE).unwrap();
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        r#"
[wasm]
enabled = true

[[wasm.modules]]
name = "header_filter"
path = "{header_filter}"
[wasm.modules.capabilities]
allow_logging = true
allow_request_headers_read = true
allow_request_headers_write = true
allow_response_headers_read = true
allow_response_headers_write = true

[[wasm.modules]]
name = "local_response"
path = "{local}"
[wasm.modules.capabilities]
allow_send_local_response = true
"#,
        header_filter = tp(&header_filter),
        local = tp(&local),
    ));
    for (path, module) in [
        ("/wasm", "header_filter"),
        ("/wasm-local", "local_response"),
    ] {
        push_route(
            &mut config,
            &format!("modules = [\"{module}\"]\n"),
            path,
            &format!("http://127.0.0.1:{clear}/"),
            "use_h2c = true\n",
        );
    }
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        _dir: dir,
        veil,
        ports,
        seen,
    }
}

pub(super) fn get(env: &Env, proto: Proto, path: &str, len: usize, flags: &str) -> HttpResponse {
    let len = len.to_string();
    let headers = [
        ("x-len", len.as_str()),
        ("x-flags", flags),
        ("accept-encoding", "zstd"),
    ];
    fetch(proto, env.ports, "GET", path, &headers, b"")
}

/// 大きい本文の取得で、次の進み（接続・見出し・本文の断片）を待つ上限
const STALL: Duration = Duration::from_secs(15);
/// 大きい本文の取得の全体の上限（終わらない試験にしないための緩い値）
const LARGE_LIMIT: Duration = Duration::from_secs(600);

/// `f` の完了を `stall` の間だけ待つ。`received` / `len` は、止まった場所を失敗の文に書くため
async fn progress<T, E: std::fmt::Display>(
    f: impl std::future::Future<Output = Result<T, E>>,
    stall: Duration,
    received: usize,
    len: usize,
) -> Result<T, String> {
    match tokio::time::timeout(stall, f).await {
        Ok(r) => r.map_err(|e| format!("{e} after {received} of {len} bytes")),
        Err(_) => Err(format!(
            "stalled: no data for {} s after {received} of {len} bytes",
            stall.as_secs()
        )),
    }
}

/// HTTP/2 の GET。期限は全体の秒数でなく、進みが無い時間（`stall`）で見る。全体は [`LARGE_LIMIT`] まで
fn h2_get_by_progress(
    env: &Env,
    tls: bool,
    path: &str,
    len: usize,
    flags: &str,
    stall: Duration,
) -> Result<HttpResponse, String> {
    let port = if tls { env.ports.tls } else { env.ports.clear };
    let request = h2_request(
        tls,
        port,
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
    let mut received = Vec::new();
    let run = async {
        let mut client = progress(h2_connect(tls, port), stall, 0, len).await?;
        let (response, _) = client
            .send_request(request, true)
            .map_err(|e| e.to_string())?;
        let response = progress(response, stall, 0, len).await?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let mut body = response.into_body();
        loop {
            let next = async { body.data().await.transpose() };
            let Some(chunk) = progress(next, stall, received.len(), len).await? else {
                break;
            };
            let _ = body.flow_control().release_capacity(chunk.len());
            received.extend_from_slice(&chunk);
        }
        Ok::<_, String>((status, headers))
    };
    let done = rt.block_on(async { tokio::time::timeout(LARGE_LIMIT, run).await });
    match done {
        Ok(r) => r.map(|(status, headers)| HttpResponse {
            status,
            headers,
            body: received,
        }),
        Err(_) => Err(format!(
            "too slow: {} of {len} bytes in {} s",
            received.len(),
            LARGE_LIMIT.as_secs()
        )),
    }
}

/// [`get`] の大きい本文の版。HTTP/2 は進みが無い時間で期限を見る（HTTP/1.1 の [`get`] は、もともと読み 1 回ごとの期限）
fn get_large(env: &Env, proto: Proto, path: &str, len: usize, flags: &str) -> HttpResponse {
    match proto {
        Proto::H2c | Proto::H2Tls => {
            h2_get_by_progress(env, proto == Proto::H2Tls, path, len, flags, STALL)
                .unwrap_or_else(|e| panic!("{proto:?} GET {path}: {e}\n{}", env.veil.log()))
        }
        Proto::H1 | Proto::H3 => get(env, proto, path, len, flags),
    }
}

/// HTTP/2 の応答の見出しの後の、届いた本文の長さ・トレーラー・終わり方（`Err` はリセットなどの誤り）
pub(super) struct H2Tail {
    pub(super) status: u16,
    pub(super) received: usize,
    trailers: Option<http::HeaderMap>,
    pub(super) end: Result<(), String>,
}

pub(super) fn h2_get(env: &Env, path: &str, len: usize, flags: &str) -> H2Tail {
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
    let seen = env.seen.clone();
    let run = async move {
        let mut client = h2_connect(true, ports.tls).await.unwrap();
        let (response, _) = client.send_request(request, true).unwrap();
        let response = response.await.unwrap();
        seen.heads.fetch_add(1, Ordering::SeqCst);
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

/// HTTP/1.1 で `request`（見出しの終わりまで）を送り、接続が閉じるまで生のまま読む。戻りの真偽値は「veil が閉じた」
/// （読みの期限で打ち切ったら偽）。応答の見出しが届いたら、上流の `x` に合図する
fn h1_exchange(env: &Env, request: &str) -> (Vec<u8>, bool) {
    let mut s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * KIB];
    let mut signalled = false;
    let closed = loop {
        match s.read(&mut chunk) {
            Ok(0) => break true,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            // 途中で切る接続は RST で終わることがある
            Err(e) => {
                break !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            }
        }
        if !signalled && raw.windows(4).any(|w| w == b"\r\n\r\n") {
            env.seen.heads.fetch_add(1, Ordering::SeqCst);
            signalled = true;
        }
    };
    (raw, closed)
}

/// HTTP/1.1 の応答を、接続が閉じるまで生のまま読む
fn h1_raw(env: &Env, path: &str, len: usize, flags: &str) -> Vec<u8> {
    h1_exchange(
        env,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-len: {len}\r\n\
             x-flags: {flags}\r\n\r\n"
        ),
    )
    .0
}

/// 生の応答を、見出し（文字列）と本文（chunked なら枠のまま）に分ける
fn split_h1(raw: &[u8]) -> (String, &[u8]) {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response head in {} bytes", raw.len()));
    (
        String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase(),
        &raw[end + 4..],
    )
}

/// 生の応答の終わりの `n` バイト
fn tail(raw: &[u8], n: usize) -> String {
    String::from_utf8_lossy(&raw[raw.len().saturating_sub(n)..]).into_owned()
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
        let r = get_large(&env, proto, path, LEN, flags);
        assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
        check_body(&r.body, LEN).unwrap_or_else(|e| panic!("{case}: {e}"));
    }
}

/// 大きい本文の取得の期限（[`get_large`]）は、本文の途中で止まった応答を失敗にする
#[test]
fn b1353_the_large_body_fetch_reports_a_stalled_response() {
    const LEN: usize = 4 * T;
    let env = env();
    let stall = Duration::from_secs(5);
    let error = match h2_get_by_progress(&env, true, "/h2c", LEN, "s", stall) {
        Ok(r) => panic!("the response completed with {} bytes", r.body.len()),
        Err(e) => e,
    };
    assert!(
        error.starts_with("stalled: no data for 5 s after ")
            && error.ends_with(&format!(" of {LEN} bytes")),
        "{error}\n{}",
        env.veil.log()
    );
    assert!(
        !error.contains("after 0 of"),
        "no body arrived before the stall: {error}\n{}",
        env.veil.log()
    );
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
    let tail = tail(&raw, 64);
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
    // 溜めるルートはクライアントへ見出しが出ないので、上流は合図を待たずに切る（`X`）
    for (path, flags, status) in [
        ("/full", "Xp", 502),
        ("/zip", "Xp", 502),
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
            let before = env.seen.requests.load(Ordering::Relaxed);
            for round in 0..2 {
                let r = get(&env, proto, path, len, "l");
                assert_eq!(r.status, 200, "{case} round {round}\n{}", env.veil.log());
                check_body(&r.body, len).unwrap_or_else(|e| panic!("{case} round {round}: {e}"));
            }
            let requests = env.seen.requests.load(Ordering::Relaxed) - before;
            assert_eq!(requests, upstream_requests, "{case}");
        }
        // 途中で切れた応答は保存しない
        let before = env.seen.requests.load(Ordering::Relaxed);
        for _ in 0..2 {
            let _ = h1_raw(&env, "/cache-3", 4 * T, "xl");
        }
        assert_eq!(env.seen.requests.load(Ordering::Relaxed) - before, 2);
    }
}

/// HEADERS より前に本文を送る上流の応答は、ステータス 0 でなく 502
#[test]
fn b1353_data_before_the_upstream_head_is_a_502() {
    let env = env();
    for proto in [Proto::H2Tls, Proto::H1] {
        let r = get(&env, proto, "/raw", 0, "");
        assert_eq!(r.status, 502, "{proto:?}\n{}", env.veil.log());
    }
}

/// HTTP/1.1 へ流すトレーラーは、枠・認証などの欄と `remove_response_headers` の名前を除く（h2c と、`http2 = "on"` の
/// TLS の上流）
#[test]
fn b1353_h1_trailers_drop_framing_credentials_and_configured_names() {
    let env = env();
    for path in ["/strip", "/strip-tls"] {
        let raw = h1_raw(&env, path, 4 * T, "T");
        let (head, _) = split_h1(&raw);
        assert!(
            head.starts_with("http/1.1 200") && head.contains("transfer-encoding: chunked"),
            "{path}: {head}\n{}",
            env.veil.log()
        );
        let tail = tail(&raw, 256);
        let last = tail.rsplit_once("\r\n0\r\n").map(|(_, t)| t);
        assert_eq!(last, Some("x-checksum: abc123\r\n\r\n"), "{path}");
    }
}

/// 宣言（`content-length`）と本文の長さが違う上流の、流す大きさの応答を HTTP/1.1 へ: 宣言を超えて書かず、正常な終わりに
/// 見せずに閉じる。食い違う 2 行は 502
#[test]
fn b1353_a_wrong_upstream_length_never_looks_complete_over_http1() {
    let env = env();
    let request = |len: usize, declared: &str| {
        format!(
            "GET /h2c HTTP/1.1\r\nHost: localhost\r\nx-len: {len}\r\nx-decl: {declared}\r\n\r\n"
        )
    };
    for (len, declared) in [(4 * T, 2 * T + 1), (2 * T, 4 * T)] {
        let case = format!("len={len} declared={declared}");
        let (raw, closed) = h1_exchange(&env, &request(len, &declared.to_string()));
        let (head, body) = split_h1(&raw);
        assert!(
            head.starts_with("http/1.1 200")
                && head.contains(&format!("content-length: {declared}")),
            "{case}: {head}\n{}",
            env.veil.log()
        );
        assert!(
            body.len() < declared && body.len() <= len,
            "{case}: {} body bytes",
            body.len()
        );
        assert!(closed, "{case}: the connection stayed open");
    }
    let declared = format!("{},{}", 4 * T, 4 * T + 1);
    let (raw, _) = h1_exchange(&env, &request(4 * T, &declared));
    assert!(
        raw.starts_with(b"HTTP/1.1 502"),
        "{:?}\n{}",
        tail(&raw[..raw.len().min(64)], 64),
        env.veil.log()
    );
}

/// HEAD の要求・204・304 に本文を付ける上流: クライアントへ本文を出さず、集めもしない（上流の本文は、集める上限の
/// 64 MiB より大きいので、集めれば 502 になる）。204・304 は HTTP/1.1 で見る
#[test]
fn b1353_head_and_bodyless_statuses_do_not_collect_the_upstream_body() {
    const LEN: usize = 80 * MIB;
    let env = env();
    let len = LEN.to_string();
    let headers = [
        ("x-len", len.as_str()),
        ("x-flags", "p"),
        ("accept-encoding", "zstd"),
    ];
    for proto in [Proto::H2Tls, Proto::H1] {
        for path in ["/h2c", "/zip", "/full"] {
            let case = format!("{proto:?} HEAD {path}");
            let r = fetch(proto, env.ports, "HEAD", path, &headers, b"");
            assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
            assert!(r.body.is_empty(), "{case}: {} bytes", r.body.len());
        }
    }
    for status in [204, 304] {
        for path in ["/h2c", "/zip", "/full"] {
            let case = format!("{status} {path}");
            let (raw, _) = h1_exchange(
                &env,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-len: {len}\r\n\
                     x-flags: p\r\nx-status: {status}\r\nAccept-Encoding: zstd\r\n\r\n"
                ),
            );
            let (head, body) = split_h1(&raw);
            assert!(
                head.starts_with(&format!("http/1.1 {status}")),
                "{case}: {head}\n{}",
                env.veil.log()
            );
            assert!(body.is_empty(), "{case}: {} bytes", body.len());
        }
    }
}

/// 上流の 502・504 の大きい本文の代わりに、期限の切れた応答を返す（stale-if-error。流す道）
#[cfg(feature = "cache")]
#[test]
fn b1353_stale_if_error_replaces_a_large_gateway_error_from_the_upstream() {
    let env = env();
    let cases = [(Proto::H2Tls, "/sie-h2"), (Proto::H1, "/sie-h1")];
    let request = |proto, path, headers: &[(&str, &str)]| {
        fetch_as(proto, env.ports, "localhost", "GET", path, headers, b"")
    };
    let small = KIB.to_string();
    let large = (4 * T).to_string();
    for (proto, path) in cases {
        let r = request(proto, path, &[("x-len", &small), ("x-flags", "m")]);
        assert_eq!(r.status, 200, "{proto:?}\n{}", env.veil.log());
    }
    // 期限は 1 秒
    std::thread::sleep(Duration::from_millis(1300));
    for (proto, path) in cases {
        for status in ["502", "504"] {
            let case = format!("{proto:?} upstream {status}");
            let r = request(proto, path, &[("x-len", &large), ("x-status", status)]);
            assert_eq!(r.status, 200, "{case}\n{}", env.veil.log());
            assert_eq!(r.header("x-cache"), Some("STALE"), "{case}");
            check_body(&r.body, KIB).unwrap_or_else(|e| panic!("{case}: {e}"));
        }
    }
}

/// 流す道の Wasm の応答ヘッダの段: 大きい応答にも見出しの書き換えが掛かり、ローカルレスポンスなら上流の本文は出ない。
/// HTTP/1.1 へのトレーラーは、モジュールのあるルートでは送らない
#[cfg(feature = "wasm")]
#[test]
fn b1353_wasm_header_stage_applies_to_streamed_responses() {
    let env = wasm_env();
    for proto in [Proto::H2Tls, Proto::H1] {
        let r = get(&env, proto, "/wasm", 4 * T, "");
        assert_eq!(r.status, 200, "{proto:?}\n{}", env.veil.log());
        assert_eq!(r.header("x-veil-processed"), Some("true"), "{proto:?}");
        check_body(&r.body, 4 * T).unwrap_or_else(|e| panic!("{proto:?}: {e}"));
        let r = get(&env, proto, "/wasm-local", 4 * T, "");
        assert_eq!(r.status, 200, "{proto:?}\n{}", env.veil.log());
        assert_eq!(r.text(), "local", "{proto:?}");
    }
    let raw = h1_raw(&env, "/wasm", 4 * T, "T");
    let (head, _) = split_h1(&raw);
    assert!(
        head.contains("x-veil-processed: true") && head.contains("transfer-encoding: chunked"),
        "{head}\n{}",
        env.veil.log()
    );
    let tail = tail(&raw, 256);
    let last = tail.rsplit_once("\r\n0\r\n").map(|(_, t)| t);
    assert_eq!(last, Some("\r\n"), "trailers on a route with a filter");
}

/// B-598: 続けると頼んだ HTTP/1.0 の要求への長さの無い応答を、応答ヘッダの段のローカル応答に替えたら、見出しの
/// `Connection: keep-alive` のとおり接続を続ける（同じ接続の次の要求が通る）。頼まない要求の後は閉じる
#[cfg(feature = "wasm")]
#[test]
fn b598_http10_local_response_keeps_the_connection_it_promised() {
    let env = wasm_env();
    let mut s = connect_local(env.ports.clear, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    for (i, connection) in ["keep-alive", "keep-alive", "close"].iter().enumerate() {
        let request = format!(
            "GET /wasm-local HTTP/1.0\r\nHost: localhost\r\nConnection: {connection}\r\nx-len: {}\r\n\r\n",
            4 * T
        );
        s.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        while !raw.ends_with(b"\r\n\r\nlocal") {
            let n = s.read(&mut chunk).unwrap_or(0);
            assert!(
                n > 0,
                "request {i}: closed or stalled after {:?}\n{}",
                String::from_utf8_lossy(&raw),
                env.veil.log()
            );
            raw.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
        assert!(
            head.starts_with("http/1.1 200")
                && head.contains(&format!("\r\nconnection: {connection}\r\n")),
            "request {i}: {head}"
        );
    }
    assert_eq!(s.read(&mut [0u8; 16]).unwrap(), 0, "the connection is open");
}

/// `:name: value` の HPACK の表現（索引を足さないリテラル。名前・値とも 127 バイト未満）
fn literal(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(0);
    for part in [name, value] {
        out.push(part.len() as u8);
        out.extend_from_slice(part.as_bytes());
    }
}

/// HTTP/2 の 1 接続で `/h2c` の大きい応答を 32 本開き、veil が流し始めて上流が 1 本あたり [`T`] 以上送ってから、読まずに
/// 全部を RST_STREAM して接続を閉じる
fn open_unread_responses_and_reset(env: &Env) {
    const STREAMS: u32 = 32;
    let before = env.seen.sent.load(Ordering::Relaxed);
    let mut c = h2_open(env.ports, true, 65535, 65535);
    let mut extra = Vec::new();
    literal(&mut extra, "x-len", &(8 * MIB).to_string());
    let ids: Vec<u32> = (0..STREAMS).map(|i| 1 + 2 * i).collect();
    for &id in &ids {
        c.get_with(id, "/h2c", &extra);
    }
    let start = Instant::now();
    let mut heads = 0;
    while heads < STREAMS || env.seen.sent.load(Ordering::Relaxed) - before < STREAMS as usize * T {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{heads} response heads, {} bytes sent by the upstream\n{}",
            env.seen.sent.load(Ordering::Relaxed) - before,
            env.veil.log()
        );
        if let Some(f) = c.next().unwrap() {
            if f.kind == 1 {
                assert_eq!(c.status(&f.payload), 200, "{}", env.veil.log());
                heads += 1;
            }
        }
    }
    let mut out = Vec::new();
    for &id in &ids {
        // RST_STREAM(CANCEL)
        frame(&mut out, 3, 0, id, &8u32.to_be_bytes());
    }
    c.send(&out);
}

/// 大きい応答を読まずに切る事を、流れた量が上流の接続のウィンドウ（4 MiB）を大きく超えるまで繰り返しても、同じ上流の
/// 接続で普通の GET が最後まで届き、veil のメモリは積み上がらない
#[test]
fn b1353_resetting_unread_responses_leaves_the_upstream_connection_usable() {
    const ROUNDS: usize = 4;
    let env = env();
    // 1 回目の後からの増えの上限（Linux だけ）。実測は、切って 2 秒後の VmRSS がどの回も約 52 MiB（始めの約 49 MiB から
    // +3 MiB、回によるゆれは約 4 MiB）。1 本あたり 256 KiB が返らなければ、残りの 3 回で 24 MiB 増えて超える
    #[cfg(target_os = "linux")]
    const GROWTH_LIMIT: u64 = 16 * MIB as u64;
    #[cfg(target_os = "linux")]
    let mut after = Vec::new();
    // 上流の接続を 1 本張ってプールに入れる（空のプールへ同時に来た要求は、1 件ずつ接続を張る）
    let r = get(&env, Proto::H2Tls, "/h2c", KIB, "l");
    assert_eq!(r.status, 200, "{}", env.veil.log());
    for _ in 0..ROUNDS {
        open_unread_responses_and_reset(&env);
        #[cfg(target_os = "linux")]
        {
            // 上流のストリームの取り消しと、接続の後始末を待つ
            std::thread::sleep(Duration::from_secs(2));
            after.push(rss(env.veil.pid()).0);
        }
    }
    let flowed = env.seen.sent.load(Ordering::Relaxed);
    assert!(flowed >= ROUNDS * 32 * T, "{flowed} bytes flowed");
    let r = get(&env, Proto::H2Tls, "/h2c", 8 * MIB, "l");
    assert_eq!(r.status, 200, "{}", env.veil.log());
    check_body(&r.body, 8 * MIB).unwrap_or_else(|e| panic!("after the resets: {e}"));
    assert_eq!(
        env.seen.conns.load(Ordering::Relaxed),
        1,
        "veil opened another upstream connection\n{}",
        env.veil.log()
    );
    #[cfg(target_os = "linux")]
    {
        let mib = |b: u64| b as f64 / MIB as f64;
        let values: Vec<String> = after.iter().map(|b| format!("{:.1}", mib(*b))).collect();
        let grown = after[ROUNDS - 1].saturating_sub(after[0]);
        let _ = writeln!(
            std::io::stderr().lock(),
            "B1353 MEASURE: rss_mib_after_each_round=[{}] growth_after_first_mib={:.1} \
             upstream_sent_mib={:.1} epoll={}",
            values.join(", "),
            mib(grown),
            mib(flowed as u64),
            cfg!(feature = "epoll")
        );
        assert!(
            grown < GROWTH_LIMIT,
            "VmRSS grew by {:.1} MiB after the first round: {values:?}",
            mib(grown)
        );
    }
}

/// B-598: TLS の HTTP/1.0 のクライアントが、長さの無い大きい応答の見出しだけを読んで止まる。veil の書き込みの期限（30 秒）が
/// 切れて捨てた応答は、close_notify の無い終わり（切り詰め）に見える事（本文の終わりを接続の終わりで示すので、
/// close_notify が届くと、途中までの本文が完結して見える）
fn a_write_timeout_is_not_a_clean_end(path: &str) {
    const LEN: usize = 64 * MIB;
    let env = env();
    let mut sock = connect_local(env.ports.tls, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).unwrap();
    }
    let mut tls = rustls::StreamOwned::new(conn, sock);
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: keep-alive\r\nx-len: {LEN}\r\n\r\n"
    );
    tls.write_all(request.as_bytes()).unwrap();
    let mut chunk = vec![0u8; 64 * KIB];
    let mut raw = Vec::new();
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tls.read(&mut chunk).unwrap();
        assert!(n > 0, "closed before the head\n{}", env.veil.log());
        raw.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    assert!(
        head.starts_with("http/1.1 200") && head.contains("\r\nconnection: close"),
        "{path}: {head}"
    );
    // 期限が切れると、veil は上流のストリームを捨てる。閉じる前に close_notify を書ける空きができるよう、すぐに読む
    let start = Instant::now();
    while env.seen.dropped.load(Ordering::SeqCst) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "{path}: veil still holds the response\n{}",
            env.veil.log()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let mut got = raw.len();
    let end = loop {
        match tls.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => got += n,
            Err(e) => break Err(e.kind()),
        }
    };
    assert!(got < LEN, "{path}: {got} bytes arrived");
    assert_eq!(
        end,
        Err(std::io::ErrorKind::UnexpectedEof),
        "{path}: a cut response ended with close_notify after {got} bytes\n{}",
        env.veil.log()
    );
}

/// h2c の上流
#[test]
fn b598_http10_tls_write_timeout_over_h2c_is_seen_as_a_cut() {
    a_write_timeout_is_not_a_clean_end("/h2c");
}

/// TLS の HTTP/2 の上流（`http2 = "on"`）
#[test]
fn b598_http10_tls_write_timeout_over_a_tls_h2_upstream_is_seen_as_a_cut() {
    a_write_timeout_is_not_a_clean_end("/strip-tls");
}
