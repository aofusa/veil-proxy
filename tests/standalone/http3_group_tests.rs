//! HTTP/3 のワーカーの UDP ソケット（SO_REUSEPORT のグループ）の数が変わるときの回帰試験。
//!
//! UDP の SO_REUSEPORT は受信のたびに振り分け先を決める（TCP は確立した接続を振り分け直さない）。グループの
//! ソケットの数が変わると、続いている QUIC の接続のパケットが別のワーカーのソケットへ届き、接続を知らない
//! ワーカーに捨てられて、その接続は止まる。
//!
//! - B-524: 停止の猶予の間、先に接続が無くなったワーカーがソケットを閉じない（ほかのワーカーで処理中の要求が
//!   最後まで届く）

#![cfg(all(feature = "http3", unix))]

use super::standalone::*;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 応答の本文を `chunks` 個のチャンク（各 `CHUNK` バイト）に分け、`gap` ずつ空けて送る HTTP/1.1 のバックエンド。
/// 待ち受けのポートを返す（スレッドは試験のプロセスが終わるまで残る）
fn spawn_trickle_backend(chunks: usize, gap: Duration) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(listener);
    std::thread::spawn(move || {
        for conn in incoming {
            let Ok(mut s) = conn else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                );
                let body = [b'x'; CHUNK];
                for _ in 0..chunks {
                    let mut frame = format!("{CHUNK:x}\r\n").into_bytes();
                    frame.extend_from_slice(&body);
                    frame.extend_from_slice(b"\r\n");
                    if s.write_all(&frame).is_err() {
                        return;
                    }
                    std::thread::sleep(gap);
                }
                let _ = s.write_all(b"0\r\n\r\n");
            });
        }
    });
    port
}

const CHUNK: usize = 1024;

/// HTTP/3 で GET し、本文を最後まで読んで長さを返す。最初の本文の断片が届いたら `started` を 1 進める
fn h3_download(
    port: u16,
    path: &str,
    started: Arc<AtomicUsize>,
    limit: Duration,
) -> Result<usize, String> {
    use bytes::Buf;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let path = path.to_string();
    rt.block_on(async move {
        let run = async {
            let _ = veil::tls_provider::provider::default_provider().install_default();
            let mut tls = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth();
            tls.alpn_protocols = vec![b"h3".to_vec()];
            let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .map_err(|e| e.to_string())?;
            let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap())
                .map_err(|e| e.to_string())?;
            endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));
            let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let conn = endpoint
                .connect(addr, "localhost")
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| format!("handshake: {e}"))?;
            let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(conn))
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(async move {
                let _ = driver.wait_idle().await;
            });
            let req = http::Request::builder()
                .method("GET")
                .uri(format!("https://localhost:{port}{path}"))
                .body(())
                .unwrap();
            let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
            stream.finish().await.map_err(|e| e.to_string())?;
            let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
            if resp.status().as_u16() != 200 {
                return Err(format!("status {}", resp.status()));
            }
            let mut total = 0usize;
            while let Some(mut c) = stream
                .recv_data()
                .await
                .map_err(|e| format!("body after {total} bytes: {e}"))?
            {
                if total == 0 {
                    started.fetch_add(1, Ordering::SeqCst);
                }
                let n = c.remaining();
                total += n;
                c.advance(n);
            }
            Ok::<usize, String>(total)
        };
        tokio::time::timeout(limit, run)
            .await
            .map_err(|_| "timed out".to_string())?
    })
}

/// B-524: 停止の猶予の間も、HTTP/3 のワーカーの UDP ソケットのグループを保つ。
///
/// ワーカー 6 本に、ゆっくり流れる応答を受ける接続を 3 本だけ張って SIGTERM を送る。接続の無いワーカーは
/// 以前はすぐに終わってソケットを閉じ、グループの数が変わって、残りのワーカーの接続のパケット（クライアントの
/// ACK）が別のソケットへ届いていた。その接続は応答の途中で止まり、猶予の期限で切られた。処理中の 3 本とも
/// 本文が最後まで届き、その後 veil が 0 で終わること
#[test]
fn b524_http3_graceful_shutdown_keeps_requests_on_other_workers() {
    const CHUNKS: usize = 24;
    const CLIENTS: usize = 3;
    let backend = spawn_trickle_backend(CHUNKS, Duration::from_millis(150));
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (clear, tls) = (free_port(), free_port());
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
threads = 6
graceful_shutdown_timeout_secs = 25
[logging]
level = "info"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
[[route]]
[route.conditions]
path = "/warmup"
[route.action]
type = "Respond"
status = 200
body = "ok"
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{backend}"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(clear, Duration::from_secs(30))
            && wait_for_port(tls, Duration::from_secs(10)),
        "{}",
        veil.log()
    );
    // HTTP/3 が応答するまで待つ。すぐ終わる応答にする（応答の途中でクライアントが消えた接続は、サーバからは遅い
    // クライアントと見分けられず、QUIC のアイドルの期限か停止の猶予の期限まで残る）
    assert!(
        wait_until(Duration::from_secs(20), || h3_get_status(tls, "/warmup")
            .is_ok()),
        "HTTP/3 did not come up\n{}",
        veil.log()
    );

    let started = Arc::new(AtomicUsize::new(0));
    let clients: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let started = started.clone();
            std::thread::spawn(move || h3_download(tls, "/slow", started, Duration::from_secs(40)))
        })
        .collect();
    assert!(
        wait_until(Duration::from_secs(15), || started.load(Ordering::SeqCst)
            == CLIENTS),
        "the downloads did not start ({} of {CLIENTS})\n{}",
        started.load(Ordering::SeqCst),
        veil.log()
    );

    // 応答の途中で停止を始める
    let begun = Instant::now();
    // SAFETY: 試験が起動した子プロセスへシグナルを送るだけ
    unsafe {
        libc::kill(veil.pid(), libc::SIGTERM);
    }
    let results: Vec<_> = clients.into_iter().map(|c| c.join().unwrap()).collect();
    let took = begun.elapsed();
    for (i, r) in results.iter().enumerate() {
        assert_eq!(
            r.as_ref().ok().copied(),
            Some(CHUNKS * CHUNK),
            "download {i} did not complete after SIGTERM: {r:?} (all: {results:?}, {took:?})\n{}",
            veil.log()
        );
    }
    // 応答はバックエンドの速さ（24 × 150ms）で終わる。猶予の期限（25 秒）まで待たされていない
    assert!(
        took < Duration::from_secs(15),
        "the downloads took {took:?} after SIGTERM\n{}",
        veil.log()
    );
    let status = veil.wait_exit(Duration::from_secs(20)).unwrap_or_else(|| {
        panic!(
            "veil did not exit after the requests finished\n{}",
            veil.log()
        )
    });
    assert!(status.success(), "{status:?}\n{}", veil.log());
}
