//! B-901: HTTP/3 の下流 → HTTP/1.1 の上流の中継で、黙った・読まない上流に対して期限（固定の 30 秒）が効き、進んでいる
//! 中継は切れず、クライアントが去ると上流の接続が閉じること。
//!
//! 偽の上流は要求の見出しを読み、指定の所で黙り、接続を開いたまま相手が閉じるのを待つ（閉じられた時刻をパスごとに
//! 記録する）。期限は `[route]` で変えられないので、veil の既定の 30 秒のまま測る。HTTP/3 のクライアントは PING を 5 秒
//! ごとに送る（QUIC のアイドルの期限で接続が閉じるのと区別する。ブラウザも応答を待つ間は PING を送る）。
//!
//! 各場合の秒数と受けた物は、緑の回でも標準エラーへ `b901 ...` の行で出す。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::{Buf, Bytes};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// クライアントが応答（か打ち切り）を待つ上限
const CLIENT_WAIT: Duration = Duration::from_secs(90);
/// 期限（30 秒）で切れたと認める上限
const DEADLINE_OK: Duration = Duration::from_secs(45);
/// クライアントが去ってから上流の接続が閉じるまでの上限（その場で打ち切るので実測は数ミリ秒。混んだ機械の停止の
/// 分を見る）
const CANCEL_OK: Duration = Duration::from_secs(3);
/// 読まない上流へ送る本文（ループバックの TCP のバッファに収まらない量）
const STUCK_BODY: usize = 32 * 1024 * 1024;

/// 上流が見たもの（パス → 要求が届いた時刻・veil が接続を閉じた時刻）
#[derive(Default)]
struct Seen {
    arrived: HashMap<String, Instant>,
    closed: HashMap<String, Instant>,
}
type Shared = Arc<Mutex<Seen>>;

/// 要求を読み、パスが `/half` で終わるなら見出しと本文の半分を返し、黙って相手が閉じるのを待つ
fn serve_silent<S: Read + Write>(mut s: S, seen: Shared) {
    let mut head = Vec::new();
    let mut tmp = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut tmp) {
            Ok(n) if n > 0 => head.extend_from_slice(&tmp[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    seen.lock()
        .unwrap()
        .arrived
        .insert(path.clone(), Instant::now());
    if path.ends_with("/half")
        && s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
            .and_then(|()| s.flush())
            .is_err()
    {
        return;
    }
    // 見出しを 3 秒ごとに 1 バイトずつ、終わらせずに送り続ける
    if path.ends_with("/trickle") {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nX-Slow: ");
        let start = Instant::now();
        while start.elapsed() < CLIENT_WAIT {
            std::thread::sleep(Duration::from_secs(3));
            if s.write_all(b"a").and_then(|()| s.flush()).is_err() {
                break;
            }
        }
    }
    // 見出しだけを読んで本文を読まない。クライアントが期限の応答を受けた後で読み始める（相手が閉じていれば、残りの後に
    // EOF か誤りになる）
    if path.ends_with("/stuck") {
        std::thread::sleep(DEADLINE_OK);
    }
    // 要求の本文の終わりを待たずに、終わらない応答を流し続ける（書けなくなるまで）
    if path.ends_with("/endless") {
        let mut chunk = b"400\r\n".to_vec();
        chunk.resize(chunk.len() + 1024, b'd');
        chunk.extend_from_slice(b"\r\n");
        let mut ok = s
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .is_ok();
        while ok {
            ok = s.write_all(&chunk).and_then(|()| s.flush()).is_ok();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    // 本文を終わりまで受けてから応える
    if path.ends_with("/upload") {
        let mut body = Vec::new();
        let start = Instant::now();
        while !body.ends_with(b"0\r\n\r\n") && start.elapsed() < CLIENT_WAIT {
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => {}
            }
        }
        let _ = s
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .and_then(|()| s.flush());
    }
    // 途切れずに少しずつ送る応答: 5 秒ごとに 8 回（合計 40 秒。読みの間隔は期限より短い）
    if path.ends_with("/steady") {
        if s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n")
            .is_err()
        {
            return;
        }
        for _ in 0..8 {
            std::thread::sleep(Duration::from_secs(5));
            if s.write_all(b"hello").and_then(|()| s.flush()).is_err() {
                break;
            }
        }
    }
    // 読みの期限（ソケットに設定した 500 ms）ごとに回り、相手が閉じる（EOF・誤り）まで待つ
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(150) {
        match s.read(&mut tmp) {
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
    seen.lock().unwrap().closed.insert(path, Instant::now());
}

fn spawn_silent_upstream(tls: Option<Arc<rustls::ServerConfig>>, seen: Shared) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(s) = s else { continue };
            // 黙る上流の意味には要らない期限（スレッドを残さないためだけ）。500 ms は、8 本を同時に始める試験で、
            // 重いゲストの上で要求の見出し・握手が間に合わず、台が接続を閉じて veil が 502 を返した（B-1007）。
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let (tls, seen) = (tls.clone(), seen.clone());
            std::thread::spawn(move || match tls {
                Some(config) => {
                    if let Ok(c) = rustls::ServerConnection::new(config) {
                        serve_silent(rustls::StreamOwned::new(c, s), seen);
                    }
                }
                None => serve_silent(s, seen),
            });
        }
    });
    port
}

struct Env {
    ports: Ports,
    veil: VeilProcess,
    seen: Shared,
    _dir: tempfile::TempDir,
}

/// ルート: `/plain/*`（平文の上流）・`/tls/*`（HTTPS の上流）・`/buf/*`（平文の上流、`buffering = "full"`）。
/// ルートの接頭辞は外して中継されるので、上流の URL に同じ接頭辞を付け、上流でもクライアントと同じパスで記録する
fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let seen: Shared = Arc::default();
    let up = spawn_silent_upstream(None, seen.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_silent_upstream(Some(tls_config), seen.clone());
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        r#"
[upstreams."plain"]
servers = ["http://127.0.0.1:{up}/plain"]
[upstreams."tls"]
servers = ["https://127.0.0.1:{tls_up}/tls"]
tls_ca = "{ca}"
[upstreams."buf"]
servers = ["http://127.0.0.1:{up}/buf"]
"#,
        ca = tp(&ca),
    ));
    for (prefix, upstream, extra) in [
        ("plain", "plain", ""),
        ("tls", "tls", ""),
        ("buf", "buf", "[route.buffering]\nmode = \"full\""),
    ] {
        // 本文の上限と受信の期限は、上流の期限の試験に掛からない値にする
        config.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "/{prefix}/*"
[route.action]
type = "Proxy"
upstream = "{upstream}"
[route.security]
max_request_body_size = 67108864
client_body_timeout_secs = 60
{extra}
"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    Env {
        ports,
        veil,
        seen,
        _dir: dir,
    }
}

fn report(line: String) {
    let _ = writeln!(std::io::stderr().lock(), "b901 {line}");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// `path` の上流の接続が閉じられるまで（`since` から数える）最大 `wait` 待つ
async fn upstream_closed(
    seen: &Shared,
    path: &str,
    since: Instant,
    wait: Duration,
) -> Option<Duration> {
    let end = Instant::now() + wait;
    loop {
        if let Some(t) = seen.lock().unwrap().closed.get(path) {
            return Some(t.saturating_duration_since(since));
        }
        if Instant::now() >= end {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn arrived(seen: &Shared, path: &str) {
    for _ in 0..1000 {
        if seen.lock().unwrap().arrived.contains_key(path) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the upstream did not receive {path}");
}

/// PING を 5 秒ごとに送る HTTP/3 の接続
async fn h3_keepalive(
    port: u16,
) -> (
    quinn::Endpoint,
    quinn::Connection,
    h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
) {
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    h3_connect_raw(port, transport).await.expect("h3 connect")
}

/// 応答の見出しと本文を終わりまで（か失敗まで）読み、起きたことを文にする
async fn h3_outcome(
    send: &mut h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    port: u16,
    path: &str,
) -> (String, Option<u16>, bool, Duration) {
    let start = Instant::now();
    let mut status = None;
    let mut failed = false;
    let result = tokio::time::timeout(CLIENT_WAIT, async {
        let mut stream = send
            .send_request(h3_request(port, "GET", path, &[]))
            .await
            .map_err(|e| format!("send_request: {e}"))?;
        stream.finish().await.map_err(|e| format!("finish: {e}"))?;
        let resp = stream
            .recv_response()
            .await
            .map_err(|e| format!("recv_response: {e}"))?;
        status = Some(resp.status().as_u16());
        let mut got = 0;
        while let Some(chunk) = stream
            .recv_data()
            .await
            .map_err(|e| format!("recv_data after {got} bytes: {e}"))?
        {
            got += chunk.remaining();
        }
        Ok::<_, String>(format!("complete body of {got} bytes"))
    })
    .await;
    let elapsed = start.elapsed();
    let text = match result {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            failed = true;
            e
        }
        Err(_) => "nothing more within the client wait".to_string(),
    };
    (
        format!("status={status:?}, {text}, after {elapsed:.1?}"),
        status,
        failed,
        elapsed,
    )
}

/// `paths` を並行に HTTP/3 で要求し、クライアントが受けた物と、上流の接続が閉じられた時刻を測る。
/// 期限で切れなかった場合は、クライアントの接続を閉じた後にも上流の接続を 20 秒待つ
fn run_silent(paths: &[&'static str]) -> Vec<(&'static str, String, Option<u16>, bool, Duration)> {
    let env = start();
    let port = env.ports.tls;
    let out = runtime().block_on(async {
        let cases = paths.iter().map(|&path| {
            let seen = env.seen.clone();
            async move {
                let (endpoint, conn, mut send) = h3_keepalive(port).await;
                let started = Instant::now();
                let (text, status, failed, elapsed) = h3_outcome(&mut send, port, path).await;
                let before = upstream_closed(&seen, path, started, Duration::from_secs(5)).await;
                let text = match before {
                    Some(t) => format!("{text}; upstream connection closed after {t:.1?}"),
                    None => {
                        conn.close(0u32.into(), b"done");
                        let since = Instant::now();
                        match upstream_closed(&seen, path, since, Duration::from_secs(20)).await {
                            Some(t) => format!(
                                "{text}; upstream connection closed {t:.1?} after the client closed"
                            ),
                            None => format!(
                                "{text}; upstream connection still open 20 s after the client closed"
                            ),
                        }
                    }
                };
                drop(endpoint);
                report(format!("h3 {path}: {text}"));
                (path, text, status, failed, elapsed)
            }
        });
        futures::future::join_all(cases).await
    });
    out
}

fn assert_504(results: Vec<(&'static str, String, Option<u16>, bool, Duration)>) {
    let bad: Vec<String> = results
        .iter()
        .filter(|(_, _, status, _, elapsed)| *status != Some(504) || *elapsed > DEADLINE_OK)
        .map(|(path, text, ..)| format!("{path}: {text}"))
        .collect();
    assert!(
        bad.is_empty(),
        "expected 504 around the 30 s upstream deadline:\n{}",
        bad.join("\n")
    );
}

/// (a) 黙った上流（平文・流す経路）
#[test]
fn b901_h3_silent_plain_upstream_gets_504() {
    assert_504(run_silent(&["/plain/silent"]));
}

/// (a) 黙った上流（HTTPS、ユーザー空間の TLS）
#[test]
fn b901_h3_silent_tls_upstream_gets_504() {
    assert_504(run_silent(&["/tls/silent"]));
}

/// 見出しを 1 バイトずつ送る上流: 見出しの全体が期限の内にそろわなければ 504（流す経路・溜める経路）
#[test]
fn b901_h3_trickled_response_head_gets_504() {
    assert_504(run_silent(&["/plain/trickle", "/buf/trickle"]));
}

/// (a) 黙った上流（溜める経路）
#[test]
fn b901_h3_silent_upstream_buffered_route_gets_504() {
    assert_504(run_silent(&["/buf/silent"]));
}

/// (b) 見出しと本文の半分の後で黙る上流（平文・HTTPS）: ストリームは期限で打ち切られる
#[test]
fn b901_h3_stalled_response_body_is_reset() {
    let results = run_silent(&["/plain/half", "/tls/half"]);
    let bad: Vec<String> = results
        .iter()
        .filter(|(_, _, status, failed, elapsed)| {
            *status != Some(200) || !*failed || *elapsed > DEADLINE_OK
        })
        .map(|(path, text, ..)| format!("{path}: {text}"))
        .collect();
    assert!(
        bad.is_empty(),
        "expected the stream to be reset around the 30 s deadline:\n{}",
        bad.join("\n")
    );
}

/// 期限より長くかかるが途切れない応答は、HTTP/1.1・HTTP/2 と同じく最後まで届く（期限が全体に掛かっていないこと）
#[test]
fn b901_h3_steady_response_longer_than_deadline_completes() {
    let results = run_silent(&["/plain/steady"]);
    let (_, text, status, failed, _) = &results[0];
    assert!(*status == Some(200) && !failed, "{text}");
}

/// (c) 応答を待つ間（5 秒後）にクライアントがストリームを取り消す・接続を閉じると、上流の接続も閉じる
#[test]
fn b901_h3_client_cancel_closes_the_upstream_connection() {
    let env = start();
    let port = env.ports.tls;
    let results = runtime().block_on(async {
        let cases = [
            ("/plain/cancel-stream", false),
            ("/tls/cancel-stream", false),
            ("/buf/cancel-stream", false),
            ("/plain/close-conn", true),
            ("/tls/close-conn", true),
        ]
        .into_iter()
        .map(|(path, close_conn)| {
            let seen = env.seen.clone();
            async move {
                let (endpoint, conn, mut send) = h3_keepalive(port).await;
                let mut stream = send
                    .send_request(h3_request(port, "GET", path, &[]))
                    .await
                    .expect("send_request");
                stream.finish().await.expect("finish");
                arrived(&seen, path).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                if close_conn {
                    conn.close(0u32.into(), b"gone");
                } else {
                    stream.stop_sending(h3::error::Code::H3_REQUEST_CANCELLED);
                    stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
                }
                let since = Instant::now();
                // 応答の期限（30 秒）で閉じる場合も見分けられる長さを待つ
                let closed = upstream_closed(&seen, path, since, Duration::from_secs(60)).await;
                report(format!(
                    "h3 {path}: upstream connection closed after the cancel: {closed:.1?}"
                ));
                drop((endpoint, conn, send, stream));
                (path, closed)
            }
        });
        futures::future::join_all(cases).await
    });
    let bad: Vec<_> = results
        .iter()
        .filter(|(_, closed)| !closed.is_some_and(|t| t < CANCEL_OK))
        .collect();
    assert!(
        bad.is_empty(),
        "upstream connections not closed within {CANCEL_OK:?} after the client went away: {bad:?}"
    );
    // 取り消しは相手が要求ごとに起こせるので、上流の失敗として記録しない（ログの書き出しを待ってから見る）
    std::thread::sleep(Duration::from_secs(2));
    let log = env.veil.log();
    assert!(
        !log.contains("backend proxy error"),
        "a cancelled request was logged as a backend error:\n{log}"
    );
}

/// 要求の本文を開けたまま、流れている応答だけを STOP_SENDING で断ったクライアント（PING は続ける）: 要求の全体の取り消しとして
/// 扱い、上流の接続はその場で閉じ、クライアントにも本文を止めてもらう。以前は、読まれない応答のチャネルが満杯のまま期限も
/// 数えず、上流の接続が QUIC の接続の終わりまで残った
#[test]
fn b901_h3_stop_sending_with_an_open_body_closes_the_upstream_connection() {
    let env = start();
    let port = env.ports.tls;
    let results = runtime().block_on(async {
        let cases = ["/plain/endless", "/tls/endless"].map(|path| {
            let seen = env.seen.clone();
            async move {
                let (endpoint, conn, mut send) = h3_keepalive(port).await;
                let mut stream = send
                    .send_request(h3_request(port, "POST", path, &[]))
                    .await
                    .expect("send_request");
                stream
                    .send_data(Bytes::from_static(b"part of the body"))
                    .await
                    .expect("send_data");
                let resp = stream.recv_response().await.expect("recv_response");
                assert_eq!(resp.status().as_u16(), 200);
                let (mut tx, mut rx) = stream.split();
                assert!(rx.recv_data().await.expect("recv_data").is_some());
                // 受信側だけを落とす（quinn が STOP_SENDING を送る。h3-quinn の `stop_sending` は読みが待っている間は panic する）
                drop(rx);
                let since = Instant::now();
                let closed = upstream_closed(&seen, path, since, Duration::from_secs(60)).await;
                // 本文の側も止められている（送り続けると断られる）
                let refused = tokio::time::timeout(Duration::from_secs(5), async {
                    while tx.send_data(Bytes::from_static(b"more")).await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .is_ok();
                report(format!(
                    "h3 {path}: upstream connection closed after STOP_SENDING alone: {closed:.1?}; \
                     upload refused: {refused}"
                ));
                drop((endpoint, conn, send, tx));
                (path, closed, refused)
            }
        });
        futures::future::join_all(cases).await
    });
    let bad: Vec<_> = results
        .iter()
        .filter(|(_, closed, refused)| !closed.is_some_and(|t| t < CANCEL_OK) || !refused)
        .collect();
    assert!(
        bad.is_empty(),
        "(path, upstream connection closed after, upload refused): {bad:?}\nlog:\n{}",
        env.veil.log()
    );
}

/// HTTP/2 の上流が見たこと（要求のパスごとに、接続の番号と、ストリームが取り消された時刻）
type H2Seen = Arc<Mutex<HashMap<String, (usize, Option<Instant>)>>>;

/// h2c の偽の上流: `/ok` にはすぐ応え、ほかの要求は応えずに取り消しを待つ
fn spawn_silent_h2c_upstream(seen: H2Seen) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    let ended = stop_at_test_end(&l);
    std::thread::spawn(move || {
        runtime().block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            let mut n = 0;
            while let Ok((tcp, _)) = l.accept().await {
                if ended.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                n += 1;
                let (seen, conn_no) = (seen.clone(), n);
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        let path = req.uri().path().to_string();
                        seen.lock().unwrap().insert(path.clone(), (conn_no, None));
                        if path.ends_with("/ok") {
                            let _ = respond.send_response(http::Response::new(()), true);
                            continue;
                        }
                        let seen = seen.clone();
                        tokio::spawn(async move {
                            let _ = futures::future::poll_fn(|cx| respond.poll_reset(cx)).await;
                            if let Some(e) = seen.lock().unwrap().get_mut(&path) {
                                e.1 = Some(Instant::now());
                            }
                            drop(req);
                        });
                    }
                });
            }
        });
    });
    port
}

/// HTTP/2 の上流: 応答を待つ間にクライアントが取り消すと、上流のストリームだけがその場で取り消され、多重化した接続は次の要求に
/// 使える（流す経路・溜める経路）
#[test]
fn b901_h3_cancel_resets_the_h2_upstream_stream_and_keeps_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let seen: H2Seen = Arc::default();
    let up = spawn_silent_h2c_upstream(seen.clone());
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        "\n[upstreams.\"h2\"]\nservers = [\"http://127.0.0.1:{up}\"]\n"
    ));
    for (prefix, extra) in [
        ("stream", ""),
        ("buf", "[route.buffering]\nmode = \"full\"\n"),
    ] {
        config.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "/{prefix}/*"
[route.action]
type = "Proxy"
upstream = "h2"
use_h2c = true
{extra}"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let results = runtime().block_on(async {
        let (endpoint, conn, mut send) = h3_keepalive(ports.tls).await;
        let mut out = Vec::new();
        for prefix in ["stream", "buf"] {
            let req = h3_request(ports.tls, "GET", &format!("/{prefix}/wait-{prefix}"), &[]);
            let mut stream = send.send_request(req).await.expect("send_request");
            stream.finish().await.expect("finish");
            // ルートの接頭辞は外して中継される
            let path = format!("/wait-{prefix}");
            let find = |reset: bool| {
                let seen = seen.lock().unwrap();
                seen.get(&path).copied().filter(|e| !reset || e.1.is_some())
            };
            for _ in 0..500 {
                if find(false).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(find(false).is_some(), "the upstream did not receive {path}");
            stream.stop_sending(h3::error::Code::H3_REQUEST_CANCELLED);
            let since = Instant::now();
            while find(true).is_none() && since.elapsed() < Duration::from_secs(40) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let (conn_no, reset) = find(false).unwrap();
            let reset = reset.map(|t| t.saturating_duration_since(since));
            // 同じ上流の接続で次の要求が通る
            let (text, status, ..) =
                h3_outcome(&mut send, ports.tls, &format!("/{prefix}/ok")).await;
            let next = seen.lock().unwrap().remove("/ok").map(|e| e.0);
            report(format!(
                "h3 {path} (h2c upstream): stream reset after {reset:.1?}; next request: {text}, \
                 upstream connection {conn_no} then {next:?}"
            ));
            out.push((prefix, reset, status, next == Some(conn_no)));
        }
        drop((endpoint, conn));
        out
    });
    let bad: Vec<_> = results
        .iter()
        .filter(|(_, reset, status, same)| {
            !reset.is_some_and(|t| t < CANCEL_OK) || *status != Some(200) || !same
        })
        .collect();
    assert!(
        bad.is_empty(),
        "(route, upstream stream reset after, next status, same upstream connection): {bad:?}\n\
         log:\n{}",
        veil.log()
    );
}

/// 害の大きさ: 1 本の接続で 80 本の要求を黙った上流へ送り、接続を閉じた後に veil の fd が戻る（Linux）
#[cfg(target_os = "linux")]
#[test]
fn b901_h3_cancelled_requests_do_not_keep_fds() {
    const N: usize = 80;
    let env = start();
    let port = env.ports.tls;
    let pid = env.veil.pid();
    let fds = || {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .map(|d| d.count())
            .unwrap_or(0)
    };
    let (before, during, after) = runtime().block_on(async {
        let (endpoint, conn, mut send) = h3_keepalive(port).await;
        let before = fds();
        let mut streams = Vec::new();
        for i in 0..N {
            let path = format!("/plain/fd{i}");
            let mut s = send
                .send_request(h3_request(port, "GET", &path, &[]))
                .await
                .expect("send_request");
            s.finish().await.expect("finish");
            streams.push(s);
        }
        for i in 0..N {
            arrived(&env.seen, &format!("/plain/fd{i}")).await;
        }
        let during = fds();
        conn.close(0u32.into(), b"gone");
        tokio::time::sleep(Duration::from_secs(10)).await;
        let after = fds();
        drop((endpoint, send, streams));
        (before, during, after)
    });
    // ロックは断言の前に放す（落ちたときに上流のスレッドが毒された Mutex で続けて落ちないように）
    let closed = env.seen.lock().unwrap().closed.len();
    report(format!(
        "fds: before={before} with {N} requests={during} 10 s after the client closed={after}; \
         upstream connections closed={closed}/{N}"
    ));
    assert!(
        after <= before + 5,
        "veil keeps {} fds 10 s after the client closed (before={before}, during={during})",
        after - before
    );
    assert_eq!(closed, N, "upstream connections closed");
}

/// クライアントの要求の本文を送りながら応答を待つ（`chunks` は (送る前に待つ時間, 大きさ)）
async fn h3_upload(
    port: u16,
    path: &str,
    chunks: Vec<(Duration, usize)>,
) -> (Option<u16>, Duration) {
    let (_endpoint, _conn, mut send) = h3_keepalive(port).await;
    let start = Instant::now();
    let stream = send
        .send_request(h3_request(port, "POST", path, &[]))
        .await
        .expect("send_request");
    let (mut tx, mut rx) = stream.split();
    let upload = async {
        for (wait, len) in chunks {
            tokio::time::sleep(wait).await;
            if tx.send_data(Bytes::from(vec![b'u'; len])).await.is_err() {
                // 応答の後に受け取りを止められた
                return;
            }
        }
        let _ = tx.finish().await;
    };
    let respond = async {
        match tokio::time::timeout(CLIENT_WAIT, rx.recv_response()).await {
            Ok(Ok(r)) => (Some(r.status().as_u16()), start.elapsed()),
            Ok(Err(e)) => {
                report(format!("h3 {path}: recv_response: {e}"));
                (None, start.elapsed())
            }
            Err(_) => (None, start.elapsed()),
        }
    };
    let mut upload = std::pin::pin!(upload);
    let mut respond = std::pin::pin!(respond);
    let out = tokio::select! {
        out = &mut respond => out,
        () = &mut upload => respond.await,
    };
    report(format!("h3 {path}: {out:?}"));
    out
}

/// 要求の本文を読まない上流（平文・HTTPS）: 書き込みが期限の間 1 バイトも進まなければ 504 で、上流の接続も閉じる
#[test]
fn b901_h3_upload_to_upstream_that_does_not_read_gets_504() {
    let env = start();
    let port = env.ports.tls;
    let results = runtime().block_on(async {
        let cases = ["/plain/stuck", "/tls/stuck"].map(|path| {
            let seen = env.seen.clone();
            async move {
                let chunks = vec![(Duration::ZERO, 256 * 1024); STUCK_BODY / (256 * 1024)];
                let (status, elapsed) = h3_upload(port, path, chunks).await;
                let closed = upstream_closed(&seen, path, Instant::now(), DEADLINE_OK).await;
                (path, status, elapsed, closed.is_some())
            }
        });
        futures::future::join_all(cases).await
    });
    let bad: Vec<_> = results
        .iter()
        .filter(|(_, status, elapsed, closed)| {
            *status != Some(504) || *elapsed > DEADLINE_OK || !closed
        })
        .collect();
    assert!(
        bad.is_empty(),
        "(path, status, elapsed, upstream connection closed): {bad:?}\nlog:\n{}",
        env.veil.log()
    );
}

/// クライアントが要求の本文の途中で上流の期限より長く黙っても（本文の受信の期限の内）、上流のせいにして切らない
#[test]
fn b901_h3_client_pause_in_the_upload_is_not_an_upstream_timeout() {
    let env = start();
    let chunks = vec![(Duration::ZERO, 5), (Duration::from_secs(36), 5)];
    let (status, elapsed) = runtime().block_on(h3_upload(env.ports.tls, "/plain/upload", chunks));
    assert_eq!(
        status,
        Some(200),
        "after {elapsed:?}\nlog:\n{}",
        env.veil.log()
    );
}

/// 比べる相手: 同じ黙った上流へ HTTP/1.1（平文）と HTTP/2（TLS）の下流から送ると、期限で 504 か打ち切りになる
#[test]
fn b901_h1_h2_silent_upstream_is_cut_off() {
    let env = start();
    let ports = env.ports;
    let results = runtime().block_on(async {
        let mut cases = Vec::new();
        for (prefix, kind) in [
            ("plain", "silent"),
            ("tls", "silent"),
            ("plain", "half"),
            ("tls", "half"),
        ] {
            for h2 in [false, true] {
                // 上流の記録はパスをキーにするので、下流ごとにパスを分ける
                let path = format!("/{prefix}/{}/{kind}", if h2 { "h2" } else { "h1" });
                cases.push(async move {
                    let start = Instant::now();
                    let out = if h2 {
                        h2_outcome(ports.tls, &path).await
                    } else {
                        h1_outcome(ports.clear, &path).await
                    };
                    let elapsed = start.elapsed();
                    report(format!(
                        "{} {path}: {out:?} after {elapsed:.1?}",
                        if h2 { "h2" } else { "h1" }
                    ));
                    (path, out, elapsed)
                });
            }
        }
        futures::future::join_all(cases).await
    });
    let bad: Vec<_> = results
        .iter()
        .filter(|(path, out, elapsed)| {
            let ok = if path.ends_with("/half") {
                // 本文の途中: 接続を閉じる・ストリームを打ち切る（完結した応答にしない）
                out.0 == Some(200) && !out.1
            } else {
                out.0 == Some(504)
            };
            !ok || *elapsed > DEADLINE_OK
        })
        .collect();
    assert!(bad.is_empty(), "{bad:?}\nlog:\n{}", env.veil.log());
}

/// HTTP/1.1: (ステータス, 本文が完結したか)
async fn h1_outcome(port: u16, path: &str) -> (Option<u16>, bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    s.write_all(req.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut status = None;
    let complete = tokio::time::timeout(CLIENT_WAIT, async {
        loop {
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                status = head.split(' ').nth(1).and_then(|s| s.parse().ok());
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + len {
                    return true;
                }
            }
            match s.read(&mut tmp).await {
                Ok(n) if n > 0 => raw.extend_from_slice(&tmp[..n]),
                _ => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    (status, complete)
}

/// HTTP/2: (ステータス, 本文が完結したか)
async fn h2_outcome(port: u16, path: &str) -> (Option<u16>, bool) {
    let mut client = h2_connect(true, port).await.expect("h2 connect");
    let req = h2_request(true, port, "GET", path, &[]);
    let (resp, _send) = client.send_request(req, true).expect("send_request");
    let mut status = None;
    let complete = tokio::time::timeout(CLIENT_WAIT, async {
        let Ok(resp) = resp.await else { return false };
        status = Some(resp.status().as_u16());
        let mut body = resp.into_body();
        while let Some(chunk) = body.data().await {
            let Ok(chunk) = chunk else { return false };
            let _ = body.flow_control().release_capacity(chunk.len());
        }
        true
    })
    .await
    .unwrap_or(false);
    (status, complete)
}
