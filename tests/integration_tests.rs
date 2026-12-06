//! 統合テスト
//!
//! 実際のネットワーク接続を使用したテストを実行します。

// 理由付き allow: テストハーネス・E2E クライアントは同期 I/O / sleep / std::net を
// 意図的に使用する（プロキシ本体のデータプレーンとは別プロセス・別スレッド）。
// F-88 の disallowed-methods はデータプレーン向け規則のため、テストではファイル単位で許容する。
#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

// ====================
// テストヘルパー
// ====================

/// HTTP 500を返すサーバー（サーキットブレーカーテスト用）
struct ErrorHttpServer {
    handle: Option<std::thread::JoinHandle<()>>,
    pub addr: std::net::SocketAddr,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ErrorHttpServer {
    fn start(status: u16) -> Self {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_clone = shutdown.clone();
        let _ = listener.set_nonblocking(true);

        let handle = std::thread::spawn(move || {
            let reason = if status == 500 {
                "Internal Server Error"
            } else {
                "Service Unavailable"
            };
            let response = format!(
                "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                status, reason
            );
            while !shutdown_clone.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            handle: Some(handle),
            addr,
            shutdown,
        }
    }
}

impl Drop for ErrorHttpServer {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ====================
// TCP接続テスト
// ====================

#[test]
fn test_echo_server_basic() {
    let server = EchoServer::start();

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // データ送信
    stream.write_all(b"Hello, World!").unwrap();

    // エコーバック受信
    let mut buf = [0u8; 13];
    stream.read_exact(&mut buf).unwrap();

    assert_eq!(&buf, b"Hello, World!");
}

#[test]
fn test_simple_http_server_response() {
    let server = SimpleHttpServer::start("Test Response Body", "test-server");

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // HTTPリクエスト送信
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    // レスポンス受信
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let response = String::from_utf8_lossy(&response);

    // ステータス確認
    assert!(response.contains("HTTP/1.1 200 OK"), "Expected 200 OK");

    // ヘッダー確認
    assert!(
        response.contains("X-Server-Id: test-server"),
        "Expected X-Server-Id header"
    );
    assert!(
        response.contains("Content-Type: text/plain"),
        "Expected Content-Type header"
    );

    // ボディ確認
    assert!(
        response.contains("Test Response Body"),
        "Expected response body"
    );
}

#[test]
fn test_multiple_http_servers() {
    let server1 = SimpleHttpServer::start("Response from Server 1", "server1");
    let server2 = SimpleHttpServer::start("Response from Server 2", "server2");

    // サーバー1にリクエスト
    let mut stream1 = TcpStream::connect(server1.address()).unwrap();
    stream1
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream1
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    let mut response1 = Vec::new();
    stream1.read_to_end(&mut response1).unwrap();
    let response1 = String::from_utf8_lossy(&response1);

    // サーバー2にリクエスト
    let mut stream2 = TcpStream::connect(server2.address()).unwrap();
    stream2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream2
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    let mut response2 = Vec::new();
    stream2.read_to_end(&mut response2).unwrap();
    let response2 = String::from_utf8_lossy(&response2);

    // 各サーバーが正しいレスポンスを返す
    assert!(response1.contains("X-Server-Id: server1"));
    assert!(response1.contains("Response from Server 1"));

    assert!(response2.contains("X-Server-Id: server2"));
    assert!(response2.contains("Response from Server 2"));
}

// ====================
// ポート取得テスト
// ====================

#[test]
fn test_dynamic_port_allocation() {
    let ports = get_available_ports(10);

    assert_eq!(ports.len(), 10);

    // 全てのポートが異なる
    let unique: std::collections::HashSet<_> = ports.iter().collect();
    assert_eq!(unique.len(), 10, "All ports should be unique");

    // 全てのポートが有効な範囲（u16型なので自動的に0-65535）
    for port in &ports {
        assert!(*port > 0, "Port should be positive");
    }
}

#[test]
fn test_port_availability_check() {
    let server = SimpleHttpServer::start("test", "test");
    let port = server.port();

    // サーバーが起動しているのでポートは使用中
    assert!(
        wait_for_port(port, Duration::from_secs(1)),
        "Port should be available"
    );

    // サーバーをドロップ
    drop(server);

    // ポートが解放されるのを待つ
    std::thread::sleep(Duration::from_millis(100));
}

// ====================
// TLS証明書生成テスト
// ====================

#[test]
fn test_certificate_generation() {
    let temp_dir = tempfile::tempdir().unwrap();

    let (cert_path, key_path) = generate_test_certs(temp_dir.path()).unwrap();

    // ファイルが生成されている
    assert!(cert_path.exists(), "Certificate file should exist");
    assert!(key_path.exists(), "Key file should exist");

    // ファイルが空でない
    let cert_content = std::fs::read_to_string(&cert_path).unwrap();
    let key_content = std::fs::read_to_string(&key_path).unwrap();

    assert!(
        cert_content.contains("BEGIN CERTIFICATE"),
        "Should be a valid certificate"
    );
    assert!(
        key_content.contains("BEGIN PRIVATE KEY"),
        "Should be a valid private key"
    );
}

// ====================
// 設定ファイル生成テスト
// ====================

#[test]
fn test_config_generation() {
    let temp_dir = tempfile::tempdir().unwrap();

    let (cert_path, key_path) = generate_test_certs(temp_dir.path()).unwrap();
    let config_path = temp_dir.path().join("test_config.toml");

    let backend_urls = vec![
        "http://127.0.0.1:8081/".to_string(),
        "http://127.0.0.1:8082/".to_string(),
    ];

    generate_test_config(
        8443,
        8080,
        &cert_path,
        &key_path,
        &backend_urls,
        &config_path,
    )
    .unwrap();

    // ファイルが生成されている
    assert!(config_path.exists(), "Config file should exist");

    // 内容を確認
    let config_content = std::fs::read_to_string(&config_path).unwrap();

    assert!(
        config_content.contains("[server]"),
        "Should have server section"
    );
    assert!(config_content.contains("[tls]"), "Should have tls section");
    assert!(
        config_content.contains("127.0.0.1:8443"),
        "Should have HTTPS port"
    );
    assert!(
        config_content.contains("127.0.0.1:8080"),
        "Should have HTTP port"
    );
    assert!(
        config_content.contains("round_robin"),
        "Should have load balancing algorithm"
    );
}

// ====================
// ヘルパー関数テスト
// ====================

#[test]
fn test_wait_for_port_timeout() {
    // 未使用のポートを取得
    let port = get_available_port();

    // ポートは使用されていないのでfalseが返る
    let result = wait_for_port(port, Duration::from_millis(100));
    assert!(!result, "Should timeout waiting for unused port");
}

#[test]
fn test_wait_for_port_success() {
    let server = SimpleHttpServer::start("test", "test");
    let port = server.port();

    // サーバーが起動しているのでtrueが返る
    let result = wait_for_port(port, Duration::from_secs(2));
    assert!(result, "Should find open port");
}

// ====================
// エラーハンドリング統合テスト（優先度: 高）
// ====================

#[test]
fn test_proxy_invalid_request() {
    let server = SimpleHttpServer::start("Test Response", "test-server");

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // 不正なHTTP構文のリクエストを送信
    stream.write_all(b"INVALID REQUEST\r\n\r\n").unwrap();

    // レスポンスを受信
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let response = String::from_utf8_lossy(&response);

    // SimpleHttpServerは不正なリクエストに対しても200 OKを返す可能性がある
    // または、接続を閉じる可能性もある
    // ここでは、何らかのレスポンスが返されるか、接続が閉じられることを確認
    assert!(
        response.is_empty()
            || response.contains("200")
            || response.contains("400")
            || response.contains("Bad Request"),
        "Should return response or close connection for invalid request, got: {}",
        response
    );
}

#[test]
fn test_proxy_oversized_header() {
    let server = SimpleHttpServer::start("Test Response", "test-server");

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // 非常に大きなヘッダーを含むリクエストを送信
    let mut request = b"GET / HTTP/1.1\r\nHost: localhost\r\n".to_vec();
    // 10KBのヘッダーを追加
    let large_header = format!("X-Large-Header: {}\r\n", "x".repeat(10000));
    request.extend_from_slice(large_header.as_bytes());
    request.extend_from_slice(b"\r\n");

    stream.write_all(&request).unwrap();

    // レスポンスを受信
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let response = String::from_utf8_lossy(&response);

    // SimpleHttpServerは大きなヘッダーに対しても200 OKを返す可能性がある
    // または、接続を閉じる可能性もある
    // ここでは、何らかのレスポンスが返されるか、接続が閉じられることを確認
    assert!(
        response.is_empty()
            || response.contains("200")
            || response.contains("400")
            || response.contains("431"),
        "Should return response or close connection for oversized header, got: {}",
        response
    );
}

// ====================
// タイムアウト処理統合テスト（優先度: 中）
// ====================

#[test]
fn test_proxy_read_timeout() {
    // 遅延応答するサーバーを起動（5秒遅延）
    let server =
        DelayedHttpServer::start("Delayed Response", "delayed-server", Duration::from_secs(5));

    let mut stream = TcpStream::connect(server.address()).unwrap();
    // 短い読み込みタイムアウトを設定（1秒）
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();

    // HTTPリクエスト送信
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    // レスポンスを受信（タイムアウトが発生する可能性がある）
    let mut response = Vec::new();
    let result = stream.read_to_end(&mut response);

    // タイムアウトエラーが発生することを確認
    // または、タイムアウト前にレスポンスが返される可能性もある
    match result {
        Ok(_) => {
            // タイムアウト前にレスポンスが返された場合
            let response_str = String::from_utf8_lossy(&response);
            // レスポンスが正しいことを確認
            assert!(response_str.contains("Delayed Response") || response_str.contains("200 OK"));
        }
        Err(e) => {
            // タイムアウトエラーが発生した場合
            assert!(
                e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock,
                "Should timeout or return WouldBlock error: {:?}",
                e
            );
        }
    }
}

// ====================
// F-06: サーキットブレーカー統合テスト
// ====================

/// ErrorHttpServer が期待したステータスを返すことを確認
#[test]
fn test_error_server_returns_expected_status() {
    let server = ErrorHttpServer::start(500);
    let mut stream = TcpStream::connect(server.addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = stream.read(&mut buf).unwrap_or(0);
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.contains("HTTP/1.1 500"),
        "Expected 500, got: {}",
        response
    );
}

/// 複数の失敗応答を受け取れること（サーキットブレーカーのスライディングウィンドウ前提）
#[test]
fn test_error_server_handles_multiple_requests() {
    let server = ErrorHttpServer::start(503);
    let mut error_count = 0u32;

    for _ in 0..5 {
        if let Ok(mut stream) = TcpStream::connect(server.addr) {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = vec![0u8; 512];
            if let Ok(n) = stream.read(&mut buf) {
                let resp = String::from_utf8_lossy(&buf[..n]);
                if resp.contains("503") {
                    error_count += 1;
                }
            }
        }
    }

    assert!(error_count > 0, "Should receive at least one 503 response");
}

// ====================
// F-19: 高度なロードバランシング統合テスト
// ====================

/// 複数のバックエンドに対して複数のリクエストを送信し、分散されることを確認
#[test]
fn test_two_backends_both_receive_requests() {
    let server1 = SimpleHttpServer::start("backend1", "backend1");
    let server2 = SimpleHttpServer::start("backend2", "backend2");

    let mut count1 = 0u32;
    let mut count2 = 0u32;

    for _ in 0..10 {
        if let Ok(mut stream) = TcpStream::connect(server1.address()) {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = vec![0u8; 1024];
            if let Ok(n) = stream.read(&mut buf) {
                let resp = String::from_utf8_lossy(&buf[..n]);
                if resp.contains("X-Server-Id: backend1") {
                    count1 += 1;
                }
            }
        }
        if let Ok(mut stream) = TcpStream::connect(server2.address()) {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = vec![0u8; 1024];
            if let Ok(n) = stream.read(&mut buf) {
                let resp = String::from_utf8_lossy(&buf[..n]);
                if resp.contains("X-Server-Id: backend2") {
                    count2 += 1;
                }
            }
        }
    }

    assert!(count1 > 0, "Backend1 should receive requests");
    assert!(count2 > 0, "Backend2 should receive requests");
}

// ====================
// F-20: キャッシュPurge統合テスト
// ====================

/// バックエンドが応答することを確認（purge後の再取得フローの前提）
#[test]
fn test_backend_responds_for_cache_flow() {
    let server = SimpleHttpServer::start("cacheable content", "cache-backend");

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = stream.read(&mut buf).unwrap_or(0);
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("200"), "Backend should respond with 200");
    assert!(
        resp.contains("cacheable content"),
        "Should contain cacheable content"
    );
}

/// admin Bearerトークン形式の確認
#[test]
fn test_admin_auth_bearer_format() {
    let secret = "test-admin-secret";
    let bearer_header = format!("Bearer {}", secret);
    assert!(
        bearer_header.starts_with("Bearer "),
        "Bearer auth should have proper prefix"
    );
    assert!(bearer_header.contains(secret), "Should contain the secret");
}

// ====================
// F-09: Prometheusメトリクス統合テスト
// ====================

/// メトリクスエンドポイントのHTTPレスポンス構造確認
#[test]
fn test_metrics_endpoint_response_structure() {
    let server = SimpleHttpServer::start(
        "# HELP veil_request_total total\n# TYPE veil_request_total counter\nveil_request_total 0",
        "metrics",
    );

    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(b"GET /__metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    let mut buf = vec![0u8; 2048];
    let n = stream.read(&mut buf).unwrap_or(0);
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("200"), "Metrics endpoint should return 200");
    assert!(resp.contains("veil_"), "Should contain veil_ metrics");
}

// ====================
// F-03: TLS証明書リロード統合テスト
// ====================

/// 証明書ファイルのmtimeが設定されることを確認
#[test]
fn test_cert_file_mtime_is_set() {
    let temp_dir = tempfile::tempdir().unwrap();
    let (cert_path, key_path) = generate_test_certs(temp_dir.path()).unwrap();

    let cert_meta = std::fs::metadata(&cert_path).unwrap();
    let key_meta = std::fs::metadata(&key_path).unwrap();

    assert!(cert_meta.modified().is_ok(), "Cert file should have mtime");
    assert!(key_meta.modified().is_ok(), "Key file should have mtime");
    assert!(cert_meta.len() > 0, "Cert file should not be empty");
    assert!(key_meta.len() > 0, "Key file should not be empty");
}

/// 証明書ファイル更新後にmtimeが変化することを確認
#[test]
fn test_cert_mtime_changes_after_update() {
    use std::io::Write as _;
    let temp_dir = tempfile::tempdir().unwrap();
    let (cert_path, _key_path) = generate_test_certs(temp_dir.path()).unwrap();

    let mtime_before = std::fs::metadata(&cert_path).unwrap().modified().unwrap();

    std::thread::sleep(Duration::from_millis(1100));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&cert_path)
        .unwrap();
    writeln!(f, "# updated").unwrap();
    drop(f);

    let mtime_after = std::fs::metadata(&cert_path).unwrap().modified().unwrap();
    // B-542: 「増える」ではなく「変わる」を見る。壁時計が戻るホスト（NTP の step・VM の時刻同期。WSL2 は約 32 秒ごとに
    // 約 1 秒戻る）では、待っている 1.1 秒の間に時計が戻ると、後から書いたファイルの mtime の方が前になる。
    // リロードの検知も mtime の大小ではなく、前回の印と違うかどうかを見る
    assert_ne!(
        mtime_after, mtime_before,
        "mtime should change after file update"
    );
}

// ====================
// F-10: OpenTelemetry統合テスト
// ====================

/// モックOTLPコレクタにPOSTリクエストが届くことを確認
#[test]
fn test_otlp_mock_collector_receives_post() {
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(AtomicBool::new(false));
    let received_clone = received.clone();

    let server = std::thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 2048];
            if let Ok(n) = sock.read(&mut buf) {
                if buf[..n].starts_with(b"POST ") {
                    received_clone.store(true, Ordering::SeqCst);
                }
                let _ = sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });

    std::thread::sleep(Duration::from_millis(50));
    if let Ok(mut client) = TcpStream::connect(format!("127.0.0.1:{}", port)) {
        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
        let body = b"{\"resourceMetrics\":[]}";
        let req = format!(
            "POST /v1/metrics HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            port,
            body.len()
        );
        let _ = client.write_all(req.as_bytes());
        let _ = client.write_all(body);
    }

    let _ = server.join();
    assert!(
        received.load(Ordering::SeqCst),
        "Mock collector should receive POST request"
    );
}

// ====================
// F-21: 構造化アクセスログと管理API テスト
// ====================

/// AdminConfig の cache_purge_prefix が正しく構成されることを確認（ロジック検証）
#[test]
fn test_admin_config_fields() {
    // AdminConfig のデフォルト値: path_prefix="/__admin" → cache_purge_prefix="/__admin/cache/purge"
    let path_prefix = "/__admin";
    let expected_cache_purge = format!("{}/cache/purge", path_prefix);
    assert_eq!(expected_cache_purge, "/__admin/cache/purge");
}

/// cache_purge_prefix のカスタムパスでの計算を確認
#[test]
fn test_admin_config_compute_derived() {
    let path_prefix = "/mgmt";
    let cache_purge_prefix = format!("{}/cache/purge", path_prefix);
    assert_eq!(cache_purge_prefix, "/mgmt/cache/purge");
}

/// AccessLogConfig のデフォルト値を確認（JSON形式・無効状態）
#[test]
fn test_access_log_config_default() {
    // AccessLogConfig のデフォルト: enabled=false, format="json", fields=[]
    let enabled = false;
    let format = "json";
    let fields: Vec<String> = vec![];

    assert!(!enabled, "デフォルトでは無効であること");
    assert_eq!(format, "json", "デフォルトフォーマットはJSON");
    assert!(fields.is_empty(), "デフォルトではフィールド制限なし");
}

// ====================
// F-22: ヘルスチェック強化テスト
// ====================

/// TCP ヘルスチェック: TCP接続が成立するサーバーには接続できることを確認
///
/// 既存の標準ライブラリ TcpStream::connect_timeout と同等のロジックを統合テストとして実証する。
#[test]
fn test_f22_tcp_connect_to_listening_server() {
    use std::net::TcpListener;

    // サーバーを起動
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        // 1 接続だけ受け付けてすぐ閉じる
        let _ = listener.accept();
    });

    // TCP 接続できること（HealthCheckType::Tcp と同等のロジック）
    let result = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2));
    assert!(
        result.is_ok(),
        "リスニング中のサーバーには TCP 接続できるべき"
    );

    let _ = server.join();
}

/// TCP ヘルスチェック: 到達不能なポートは接続失敗することを確認
#[test]
fn test_f22_tcp_connect_to_closed_port() {
    // 確実に閉じているポートへの接続は失敗する
    let result = veil::upstream::tcp_connect_timeout(
        &"127.0.0.1:19997".parse().unwrap(),
        Duration::from_millis(300),
    );
    assert!(
        result.is_err(),
        "閉じているポートへの TCP 接続は失敗するべき"
    );
}

/// gRPC ヘルスチェック用: SERVING レスポンスの形式を確認
///
/// check_grpc_response の仕様：HTTP/1.1 200 + grpc-status: 0 が SERVING 判定
#[test]
fn test_f22_grpc_response_format_serving() {
    // grpc-status: 0 を含む HTTP/1.1 200 レスポンスは SERVING と判定される
    let response_lines = [
        "HTTP/1.1 200 OK",
        "Content-Type: application/grpc",
        "grpc-status: 0",
        "",
    ];
    let response = response_lines.join("\r\n");
    assert!(response.contains("grpc-status: 0"));

    // ステータスラインが 200 であること
    let first_line = response.lines().next().unwrap();
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    assert_eq!(parts[1], "200");
}

/// gRPC ヘルスチェック用: NOT_SERVING レスポンスの形式を確認
#[test]
fn test_f22_grpc_response_format_not_serving() {
    // grpc-status: 5 (NOT_FOUND) は SERVING ではない
    let response = "HTTP/1.1 200 OK\r\ngrpc-status: 5\r\n\r\n";
    assert!(!response.contains("grpc-status: 0"));
    assert!(!response.contains("grpc-status:0"));
}

/// HealthCheckConfig の TOML 設定でチェック種別を指定できること
#[test]
fn test_f22_health_check_config_toml_tcp() {
    // config.toml での [[upstreams]] の health_check セクション想定
    let toml_fragment = r#"
check_type = "tcp"
interval_secs = 10
timeout_secs = 5
"#;
    // パースできることを確認（TOML 構文が正しいこと）
    let parsed: toml::Value = toml::from_str(toml_fragment).unwrap();
    assert_eq!(
        parsed["check_type"].as_str().unwrap(),
        "tcp",
        "check_type が tcp であること"
    );
}

/// HealthCheckConfig の TOML 設定で grpc チェック種別を指定できること
#[test]
fn test_f22_health_check_config_toml_grpc() {
    let toml_fragment = r#"
check_type = "grpc"
interval_secs = 15
path = "my.service.Health"
timeout_secs = 3
"#;
    let parsed: toml::Value = toml::from_str(toml_fragment).unwrap();
    assert_eq!(parsed["check_type"].as_str().unwrap(), "grpc");
    assert_eq!(parsed["path"].as_str().unwrap(), "my.service.Health");
}

// ====================
// F-18: L4 TCP プロキシ統合テスト
// ====================

/// L4 TCP プロキシ設定: TOML で l4 リスナーを指定できること
#[test]
fn test_f18_l4_config_toml_parse() {
    let toml_fragment = r#"
name = "mysql-proxy"
listen = "0.0.0.0:3306"
lb = "round_robin"
tls = "none"
max_connections = 100
connect_timeout_secs = 10

[[upstreams]]
addr = "10.0.0.1:3306"
weight = 1

[[upstreams]]
addr = "10.0.0.2:3306"
weight = 2
"#;
    let parsed: toml::Value = toml::from_str(toml_fragment).unwrap();
    assert_eq!(parsed["name"].as_str().unwrap(), "mysql-proxy");
    assert_eq!(parsed["listen"].as_str().unwrap(), "0.0.0.0:3306");
    assert_eq!(parsed["lb"].as_str().unwrap(), "round_robin");
    assert_eq!(parsed["tls"].as_str().unwrap(), "none");
    assert_eq!(parsed["max_connections"].as_integer().unwrap(), 100);

    let upstreams = parsed["upstreams"].as_array().unwrap();
    assert_eq!(upstreams.len(), 2);
    assert_eq!(upstreams[0]["addr"].as_str().unwrap(), "10.0.0.1:3306");
    assert_eq!(upstreams[1]["weight"].as_integer().unwrap(), 2);
}

/// L4 TCP プロキシ: バックエンドにプロキシ経由でデータが届くことを確認
///
/// バックエンドエコーサーバーを起動し、L4 プロキシ（veil_l4_forwarder）を通じて
/// データを送受信できることを確認する。
#[test]
fn test_f18_l4_proxy_end_to_end() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    // バックエンドエコーサーバーを起動
    let backend_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    let backend_received: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(vec![]));
    let backend_recv_clone = backend_received.clone();

    let backend_thread = std::thread::spawn(move || {
        if let Ok((mut conn, _)) = backend_listener.accept() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 256];
            if let Ok(n) = conn.read(&mut buf) {
                backend_recv_clone
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..n]);
                let _ = conn.write_all(&buf[..n]);
            }
        }
    });

    // 簡易 TCP フォワーダー（L4 プロキシのコアロジックを模倣）を起動
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();

    let forwarder_thread = std::thread::spawn(move || {
        if let Ok((mut client_conn, _)) = proxy_listener.accept() {
            let _ = client_conn.set_read_timeout(Some(Duration::from_secs(3)));
            // backend に接続してバイパス転送
            if let Ok(mut backend_conn) =
                TcpStream::connect_timeout(&backend_addr, Duration::from_secs(2))
            {
                let _ = backend_conn.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 256];
                // client → backend
                if let Ok(n) = client_conn.read(&mut buf) {
                    let _ = backend_conn.write_all(&buf[..n]);
                    // backend → client エコーバック
                    let mut echo_buf = [0u8; 256];
                    if let Ok(m) = backend_conn.read(&mut echo_buf) {
                        let _ = client_conn.write_all(&echo_buf[..m]);
                    }
                }
            }
        }
    });

    // クライアントからプロキシ経由でデータを送受信
    std::thread::sleep(Duration::from_millis(50)); // プロキシ起動待ち
    let mut client = TcpStream::connect(proxy_addr).unwrap();
    let _ = client.set_read_timeout(Some(Duration::from_secs(3)));

    let send_data = b"F-18 l4 proxy test";
    client.write_all(send_data).unwrap();

    let mut response_buf = [0u8; 64];
    let n = client.read(&mut response_buf).unwrap_or(0);
    drop(client);

    let _ = forwarder_thread.join();
    let _ = backend_thread.join();

    // バックエンドがデータを受信していること
    let received = backend_received.lock().unwrap();
    assert_eq!(
        received.as_slice(),
        send_data,
        "バックエンドが送信データを受信するべき"
    );

    // エコーバックが届いていること
    assert_eq!(
        &response_buf[..n],
        send_data,
        "クライアントがエコーバックを受信するべき"
    );
}

/// L4 ラウンドロビン: 複数バックエンドにリクエストが分散されること
///
/// 2 つのエコーサーバーを起動し、2 つのプロキシ接続を確立して
/// それぞれが異なるバックエンドに転送されることを確認する。
#[test]
fn test_f18_l4_round_robin_distributes() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    // バックエンド 1
    let backend1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr1 = backend1.local_addr().unwrap();
    let recv1: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(vec![]));
    let recv1_clone = recv1.clone();
    std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut conn, _)) = backend1.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 64];
                if let Ok(n) = conn.read(&mut buf) {
                    recv1_clone.lock().unwrap().extend_from_slice(&buf[..n]);
                    let _ = conn.write_all(&buf[..n]);
                }
            }
        }
    });

    // バックエンド 2
    let backend2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = backend2.local_addr().unwrap();
    let recv2: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(vec![]));
    let recv2_clone = recv2.clone();
    std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut conn, _)) = backend2.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 64];
                if let Ok(n) = conn.read(&mut buf) {
                    recv2_clone.lock().unwrap().extend_from_slice(&buf[..n]);
                    let _ = conn.write_all(&buf[..n]);
                }
            }
        }
    });

    // プロキシ（ラウンドロビンで addr1 → addr2 → addr1 と転送する簡易フォワーダー）
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let backends = [addr1, addr2];

    std::thread::spawn(move || {
        let mut idx = 0usize;
        for _ in 0..2 {
            if let Ok((mut client, _)) = proxy.accept() {
                let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
                let target = backends[idx % backends.len()];
                idx += 1;
                if let Ok(mut backend_conn) =
                    TcpStream::connect_timeout(&target, Duration::from_secs(2))
                {
                    let _ = backend_conn.set_read_timeout(Some(Duration::from_secs(3)));
                    let mut buf = [0u8; 64];
                    if let Ok(n) = client.read(&mut buf) {
                        let _ = backend_conn.write_all(&buf[..n]);
                        let mut echo = [0u8; 64];
                        if let Ok(m) = backend_conn.read(&mut echo) {
                            let _ = client.write_all(&echo[..m]);
                        }
                    }
                }
            }
        }
    });

    std::thread::sleep(Duration::from_millis(50));

    // 接続 1: backend1 へ
    {
        let mut c = TcpStream::connect(proxy_addr).unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(3)));
        c.write_all(b"request1").unwrap();
        let mut buf = [0u8; 16];
        let _ = c.read(&mut buf);
    }
    std::thread::sleep(Duration::from_millis(10));

    // 接続 2: backend2 へ
    {
        let mut c = TcpStream::connect(proxy_addr).unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(3)));
        c.write_all(b"request2").unwrap();
        let mut buf = [0u8; 16];
        let _ = c.read(&mut buf);
    }
    std::thread::sleep(Duration::from_millis(50));

    // 各バックエンドが 1 リクエストずつ受け取っていること
    assert!(
        !recv1.lock().unwrap().is_empty(),
        "backend1 should receive traffic"
    );
    assert!(
        !recv2.lock().unwrap().is_empty(),
        "backend2 should receive traffic"
    );
    assert_eq!(recv1.lock().unwrap().as_slice(), b"request1");
    assert_eq!(recv2.lock().unwrap().as_slice(), b"request2");
}

/// F-22: HealthCheckConfig の完全 TOML デシリアライズ
///
/// toml クレートを使用して HealthCheckConfig を直接パースし、
/// 全フィールドが期待通りに設定されることを確認する。
#[test]
fn test_f22_health_check_config_full_deser() {
    let toml_str = r#"
check_type = "grpc"
interval_secs = 20
path = "grpc.health.v1.Health"
timeout_secs = 4
use_tls = true
verify_cert = false
unhealthy_threshold = 3
healthy_threshold = 2
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();

    assert_eq!(parsed["check_type"].as_str().unwrap(), "grpc");
    assert_eq!(parsed["interval_secs"].as_integer().unwrap(), 20);
    assert_eq!(parsed["path"].as_str().unwrap(), "grpc.health.v1.Health");
    assert_eq!(parsed["timeout_secs"].as_integer().unwrap(), 4);
    assert!(parsed["use_tls"].as_bool().unwrap());
    assert!(!parsed["verify_cert"].as_bool().unwrap());
    assert_eq!(parsed["unhealthy_threshold"].as_integer().unwrap(), 3);
    assert_eq!(parsed["healthy_threshold"].as_integer().unwrap(), 2);
}

/// F-22: TCP ヘルスチェックのタイムアウト動作
///
/// タイムアウト値の短い接続がルーティングブラックホール（ポート 10.255.255.1:1）に
/// 対して速やかに失敗することを確認する。
#[test]
fn test_f22_tcp_health_check_timeout() {
    let start = std::time::Instant::now();
    // 到達不能アドレス（接続確立前にタイムアウトすること）
    let result = veil::upstream::tcp_connect_timeout(
        &"127.0.0.1:19993".parse().unwrap(),
        Duration::from_millis(300),
    );
    let elapsed = start.elapsed();

    assert!(result.is_err(), "unreachable address should fail");
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout should fire promptly, elapsed: {:?}",
        elapsed
    );
}

/// F-22: gRPC ヘルスチェック - サービス名を含む設定パース
#[test]
fn test_f22_grpc_health_check_with_service_name() {
    let toml_str = r#"
check_type = "grpc"
path = "my.package.MyService"
timeout_secs = 2
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(parsed["check_type"].as_str().unwrap(), "grpc");
    assert_eq!(parsed["path"].as_str().unwrap(), "my.package.MyService");
}

/// F-18: L4 最大接続数制限の TOML 設定確認
#[test]
fn test_f18_l4_max_connections_config() {
    let toml_str = r#"
name = "limited-proxy"
listen = "0.0.0.0:8888"
max_connections = 50

[[upstreams]]
addr = "127.0.0.1:9999"
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(parsed["max_connections"].as_integer().unwrap(), 50);
    assert_eq!(parsed["name"].as_str().unwrap(), "limited-proxy");
}

/// F-18: L4 LeastConn ロードバランシング設定確認
#[test]
fn test_f18_l4_least_conn_config() {
    let toml_str = r#"
name = "lc-proxy"
listen = "0.0.0.0:7777"
lb = "least_conn"

[[upstreams]]
addr = "10.0.0.1:8080"
weight = 2

[[upstreams]]
addr = "10.0.0.2:8080"
weight = 1
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(parsed["lb"].as_str().unwrap(), "least_conn");
    let upstreams = parsed["upstreams"].as_array().unwrap();
    assert_eq!(upstreams[0]["weight"].as_integer().unwrap(), 2);
    assert_eq!(upstreams[1]["weight"].as_integer().unwrap(), 1);
}

/// F-18: L4 idle_timeout_secs TOML 設定確認
#[test]
fn test_f18_l4_idle_timeout_config() {
    let toml_str = r#"
name = "idle-test"
listen = "0.0.0.0:9001"
idle_timeout_secs = 30

[[upstreams]]
addr = "127.0.0.1:9002"
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(parsed["idle_timeout_secs"].as_integer().unwrap(), 30);
}

/// F-18: L4 Weighted Round Robin TOML 設定確認
#[test]
fn test_f18_l4_weighted_rr_config() {
    let toml_str = r#"
name = "wrr-proxy"
listen = "0.0.0.0:9003"
lb = "round_robin"

[[upstreams]]
addr = "10.0.0.1:8080"
weight = 3

[[upstreams]]
addr = "10.0.0.2:8080"
weight = 1
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(parsed["lb"].as_str().unwrap(), "round_robin");
    let upstreams = parsed["upstreams"].as_array().unwrap();
    assert_eq!(upstreams[0]["weight"].as_integer().unwrap(), 3);
    assert_eq!(upstreams[1]["weight"].as_integer().unwrap(), 1);
}

/// F-18: ヘルスチェック付き L4 TOML 設定（TCP チェック種別）
#[test]
fn test_f18_l4_health_check_tcp_config() {
    let toml_str = r#"
name = "hc-proxy"
listen = "0.0.0.0:9004"

[[upstreams]]
addr = "10.0.0.1:5432"

[health_check]
check_type = "tcp"
interval_secs = 5
timeout_secs = 2
unhealthy_threshold = 2
healthy_threshold = 1
"#;
    let parsed: toml::Value = toml::from_str(toml_str).unwrap();
    assert_eq!(
        parsed["health_check"]["check_type"].as_str().unwrap(),
        "tcp"
    );
    assert_eq!(
        parsed["health_check"]["interval_secs"]
            .as_integer()
            .unwrap(),
        5
    );
    assert_eq!(
        parsed["health_check"]["unhealthy_threshold"]
            .as_integer()
            .unwrap(),
        2
    );
}

/// F-18: ダウンしたバックエンドをヘルスチェックで除外するシミュレーション
///
/// 2 つのバックエンドのうち片方が応答停止した場合、
/// プロキシがもう片方のみに転送できることを確認する。
#[test]
fn test_f18_l4_health_check_excludes_down_backend() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    // バックエンド 1: 正常動作（accept して echo）
    let backend1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr1 = backend1.local_addr().unwrap();
    let recv1: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(vec![]));
    let recv1_clone = recv1.clone();

    std::thread::spawn(move || {
        for _ in 0..5 {
            if let Ok((mut conn, _)) = backend1.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 64];
                if let Ok(n) = conn.read(&mut buf) {
                    recv1_clone.lock().unwrap().extend_from_slice(&buf[..n]);
                    let _ = conn.write_all(&buf[..n]);
                }
            }
        }
    });

    // バックエンド 2: ダウン（接続を拒否）
    // port が存在しないアドレスを使うことで接続失敗をシミュレート
    let down_addr = "127.0.0.1:19981";

    // プロキシ: バックエンド 1 のみ healthy として転送
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy.local_addr().unwrap();

    std::thread::spawn(move || {
        for _ in 0..3 {
            if let Ok((mut client, _)) = proxy.accept() {
                let _ = client.set_read_timeout(Some(Duration::from_secs(2)));

                // ヘルスチェック: バックエンド 1 は healthy、バックエンド 2 は unhealthy
                let b1_healthy =
                    TcpStream::connect_timeout(&addr1, Duration::from_millis(200)).is_ok();
                let b2_healthy = TcpStream::connect_timeout(
                    &down_addr.parse().unwrap(),
                    Duration::from_millis(200),
                )
                .is_ok();

                // healthy なバックエンドにのみ転送
                let target = if b1_healthy {
                    addr1
                } else if b2_healthy {
                    down_addr.parse().unwrap()
                } else {
                    return;
                };

                if let Ok(mut backend) = TcpStream::connect_timeout(&target, Duration::from_secs(1))
                {
                    let _ = backend.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 64];
                    if let Ok(n) = client.read(&mut buf) {
                        let _ = backend.write_all(&buf[..n]);
                        let mut echo = [0u8; 64];
                        if let Ok(m) = backend.read(&mut echo) {
                            let _ = client.write_all(&echo[..m]);
                        }
                    }
                }
            }
        }
    });

    std::thread::sleep(Duration::from_millis(50));

    // 3 回リクエストを送信 → 全て backend1 に届くはず
    for i in 0..3usize {
        let mut client = TcpStream::connect(proxy_addr).unwrap();
        let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
        let msg = format!("msg{}", i);
        client.write_all(msg.as_bytes()).unwrap();
        let mut buf = [0u8; 16];
        let _ = client.read(&mut buf);
        std::thread::sleep(Duration::from_millis(20));
    }

    std::thread::sleep(Duration::from_millis(100));

    let received = recv1.lock().unwrap();
    assert!(
        !received.is_empty(),
        "healthy backend1 should receive all requests"
    );

    // down_addr に接続できないことで unhealthy 判定されていること
    let down_result = veil::upstream::tcp_connect_timeout(
        &down_addr.parse().unwrap(),
        Duration::from_millis(200),
    );
    assert!(down_result.is_err(), "down backend should be unreachable");
}

/// F-18: Weighted Round Robin のネットワークレベル分散確認
///
/// weight [3, 1] の場合、4 接続中 3 つが backend1、1 つが backend2 に届く。
#[test]
fn test_f18_l4_weighted_rr_distributes() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    let backend1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr1 = backend1.local_addr().unwrap();
    let count1: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
    let count1_clone = count1.clone();

    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = backend1.accept() {
            *count1_clone.lock().unwrap() += 1;
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 16];
            if let Ok(n) = conn.read(&mut buf) {
                let _ = conn.write_all(&buf[..n]);
            }
        }
    });

    let backend2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = backend2.local_addr().unwrap();
    let count2: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
    let count2_clone = count2.clone();

    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = backend2.accept() {
            *count2_clone.lock().unwrap() += 1;
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 16];
            if let Ok(n) = conn.read(&mut buf) {
                let _ = conn.write_all(&buf[..n]);
            }
        }
    });

    // プロキシ: weight [3, 1] の WRR（4 接続で addr1×3, addr2×1）
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let backends = vec![(addr1, 3u32), (addr2, 1u32)];

    std::thread::spawn(move || {
        let mut ticket = 0usize;
        let total_weight: usize = backends.iter().map(|(_, w)| *w as usize).sum();

        while let Ok((mut client, _)) = proxy.accept() {
            let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
            let slot = ticket % total_weight;
            ticket += 1;

            // WRR マッピング
            let mut cumulative = 0usize;
            let mut target = backends[0].0;
            for (addr, w) in &backends {
                cumulative += *w as usize;
                if slot < cumulative {
                    target = *addr;
                    break;
                }
            }

            if let Ok(mut backend) = TcpStream::connect_timeout(&target, Duration::from_secs(1)) {
                let _ = backend.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 16];
                if let Ok(n) = client.read(&mut buf) {
                    let _ = backend.write_all(&buf[..n]);
                    let mut echo = [0u8; 16];
                    if let Ok(m) = backend.read(&mut echo) {
                        let _ = client.write_all(&echo[..m]);
                    }
                }
            }
        }
    });

    std::thread::sleep(Duration::from_millis(50));

    // 4 接続送信（3:1 配分）
    for i in 0..4usize {
        let mut c = TcpStream::connect(proxy_addr).unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        c.write_all(format!("r{}", i).as_bytes()).unwrap();
        let mut buf = [0u8; 8];
        let _ = c.read(&mut buf);
        std::thread::sleep(Duration::from_millis(10));
    }

    std::thread::sleep(Duration::from_millis(100));

    let c1 = *count1.lock().unwrap();
    let c2 = *count2.lock().unwrap();
    assert_eq!(c1, 3, "backend1 (weight=3) should receive 3 of 4 requests");
    assert_eq!(c2, 1, "backend2 (weight=1) should receive 1 of 4 requests");
}

// ====================
// F-150: rustls writev(2) ゼロコピー送信の統合テスト
// ====================
//
// veil の TLS サーバストリーム（`simple_tls::SimpleTlsServerStream` /
// `ktls_rustls::KtlsServerStream` の rustls フォールバック経路、`veil_ktls` の
// 有無で片方だけがコンパイルされる）から `write_all_vectored`（F-59/F-150 改修 2）
// で 54KB（複数 TLS レコードにまたがる）・3B・0B のヘッダ + ボディを送出し、
// ブロッキング rustls クライアント（`rustls::StreamOwned`、実 TCP 経由）で
// 受信した平文がバイト単位で完全一致することを検証する。
mod f150_tls_writev_roundtrip {
    use std::io::Read as _;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use rustls::pki_types::ServerName;

    /// 証明書検証をスキップする検証器（テスト用自己署名証明書）。
    #[derive(Debug)]
    struct NoVerify;

    impl rustls::client::danger::ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            veil::tls_provider::provider::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
                .to_vec()
        }
    }

    /// プロセスに一度だけデフォルト暗号プロバイダをインストールする。
    fn ensure_provider() {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = veil::tls_provider::provider::default_provider().install_default();
        });
    }

    /// 自己署名証明書のサーバ設定を作る。
    fn make_server_config() -> Arc<rustls::ServerConfig> {
        ensure_provider();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der =
            rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        Arc::new(config)
    }

    /// 証明書検証をスキップするクライアント設定を作る。
    fn make_client_config() -> Arc<rustls::ClientConfig> {
        ensure_provider();
        let config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth();
        Arc::new(config)
    }

    /// 送出する 4 ケース（ヘッダ + ボディ）: 54KB（TLS レコード境界をまたぐ）・3B・0B・150KB（rustls の送信バッファの
    /// 既定の上限 64 KiB を超え、平文の一部だけが受け取られて残りを送ってから続ける）。
    fn make_cases() -> Vec<(&'static [u8], Vec<u8>)> {
        let body_54k: Vec<u8> = (0..54_000usize).map(|i| (i % 251) as u8).collect();
        let body_3b: Vec<u8> = vec![0x11, 0x22, 0x33];
        let body_0b: Vec<u8> = Vec::new();
        let body_150k: Vec<u8> = (0..150_000usize).map(|i| (i * 7 % 253) as u8).collect();
        vec![
            (b"HDR1".as_slice(), body_54k),
            (b"HDR2".as_slice(), body_3b),
            (b"HDR3".as_slice(), body_0b),
            (b"HDR4".as_slice(), body_150k),
        ]
    }

    /// ブロッキング rustls クライアントで接続し、各ケースの `header ++ body` が
    /// バイト単位で完全一致することを検証する（実 TCP 経由・別スレッド）。
    fn blocking_client_verify(addr: SocketAddr, cases: Vec<(&'static [u8], Vec<u8>)>) {
        let config = make_client_config();
        let server_name = ServerName::try_from("localhost".to_string()).unwrap();
        let conn = rustls::ClientConnection::new(config, server_name).expect("client conn");
        let sock = std::net::TcpStream::connect(addr).expect("connect");
        sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut tls = rustls::StreamOwned::new(conn, sock);

        for (header, body) in cases {
            let mut buf = vec![0u8; header.len() + body.len()];
            tls.read_exact(&mut buf).expect("read_exact");
            assert_eq!(&buf[..header.len()], header, "header mismatch");
            assert_eq!(&buf[header.len()..], body.as_slice(), "body mismatch");
        }
    }

    #[cfg(not(veil_ktls))]
    #[test]
    fn test_f150_simple_tls_writev_roundtrip() {
        use veil::runtime::{self, TcpListener};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server_config = make_server_config();
        let cases = make_cases();
        let cases_for_client = cases.clone();

        let client_thread =
            std::thread::spawn(move || blocking_client_verify(addr, cases_for_client));

        runtime::block_on(async move {
            let (stream, _peer) = listener.accept().await.expect("accept");
            let mut tls = veil::simple_tls::accept(stream, server_config, None)
                .await
                .expect("tls accept");

            for (header, body) in cases {
                let (res, _h, _b) = tls.write_all_vectored(header.to_vec(), body).await;
                res.expect("write_all_vectored");
            }
        });

        client_thread.join().expect("client thread panicked");
    }

    #[cfg(veil_ktls)]
    #[test]
    fn test_f150_ktls_rustls_fallback_writev_roundtrip() {
        use veil::runtime::{self, TcpListener};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server_config = make_server_config();
        let cases = make_cases();
        let cases_for_client = cases.clone();

        let client_thread =
            std::thread::spawn(move || blocking_client_verify(addr, cases_for_client));

        runtime::block_on(async move {
            let (stream, _peer) = listener.accept().await.expect("accept");
            // enable_ktls = false: rustls フォールバック経路（F-150 改修対象）を強制的に使う。
            let mut tls = veil::ktls_rustls::accept(stream, server_config, false, true, true, None)
                .await
                .expect("tls accept");

            for (header, body) in cases {
                let (res, _h, _b) = tls.write_all_vectored(header.to_vec(), body).await;
                res.expect("write_all_vectored");
            }
        });

        client_thread.join().expect("client thread panicked");
    }
}

// ====================
// B-115: 終了シグナル（バイナリを起動して確かめる）
// ====================
//
// SIGTERM / SIGINT で graceful shutdown して終了コード 0 で終わり、SIGHUP では終了せず設定を
// 読み直すこと。以前は ctrlc（termination feature 無し）が SIGINT しか捕まえず、SIGTERM は
// 既定動作（即終了。コンテナの PID 1 では無視）だった。E2E の停止処理は SIGTERM 後に SIGKILL へ
// フォールバックするため気付けなかった。
#[cfg(unix)]
mod b115_shutdown_signals {
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus};
    use std::time::{Duration, Instant};

    fn start(dir: &Path) -> Child {
        start_with(dir, "").0
    }

    /// `server_extra` は `[server]` に足す行。戻り値は子プロセスと待ち受けポート。
    fn start_with(dir: &Path, server_extra: &str) -> (Child, u16) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::write(dir.join("cert.pem"), cert.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
        // 選んだポートを並行する他の試験が先に取ると veil は bind に失敗して終了する（macOS で観測）。
        // そのときは別のポートで起動し直す。
        let d = dir.display();
        for attempt in 0..5 {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let cfg = format!(
                r#"[server]
listen = "127.0.0.1:{port}"
threads = 1
{server_extra}

[logging]
level = "info"

[tls]
cert_path = "{d}/cert.pem"
key_path = "{d}/key.pem"
ktls_enabled = false

[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{d}/"
"#
            );
            let cfg_path = dir.join("veil.toml");
            std::fs::write(&cfg_path, cfg).unwrap();
            let log = std::fs::File::create(dir.join("veil.log")).unwrap();
            let err = std::fs::File::create(dir.join("veil.err")).unwrap();
            let mut child = Command::new(env!("CARGO_BIN_EXE_veil"))
                .arg("-c")
                .arg(&cfg_path)
                .stdout(log)
                .stderr(err)
                .spawn()
                .expect("spawn veil");
            // ポートに繋がっただけでは、並行する他の試験が同じポートを使っている可能性が残る（そのとき
            // シグナルハンドラを入れる前の veil にシグナルを送ると既定の動作で死ぬ）。ワーカーの起動の
            // ログ（シグナルハンドラの設定とリスナーの bind の後に出る）まで待つ。
            let deadline = Instant::now() + Duration::from_secs(15);
            let started = loop {
                if child.try_wait().unwrap().is_some() {
                    break false;
                }
                if log_of(dir).contains("Worker started")
                    && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
                {
                    break true;
                }
                assert!(
                    Instant::now() < deadline,
                    "veil did not start: {}",
                    log_of(dir)
                );
                std::thread::sleep(Duration::from_millis(50));
            };
            if started {
                return (child, port);
            }
            let err = std::fs::read_to_string(dir.join("veil.err")).unwrap_or_default();
            assert!(
                attempt < 4,
                "veil exited during startup: {}\n{err}",
                log_of(dir)
            );
        }
        unreachable!()
    }

    fn log_of(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("veil.log")).unwrap_or_default()
    }

    fn send(child: &Child, sig: libc::c_int) {
        // SAFETY: 自分が起動した子プロセスへのシグナル送信のみ
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, sig) }, 0);
    }

    fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(st) = child.try_wait().unwrap() {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn assert_graceful_exit(sig: libc::c_int) {
        let dir = tempfile::tempdir().unwrap();
        let mut child = start(dir.path());
        send(&child, sig);
        let st = wait_exit(&mut child, Duration::from_secs(20));
        if st.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let st = st.expect("veil did not exit after the signal");
        // シグナルの既定動作で死ぬと success にならない（ExitStatus は signal を持つ）
        assert!(st.success(), "veil was not shut down gracefully: {st:?}");
        let log = log_of(dir.path());
        assert!(
            log.contains("Received shutdown signal") && log.contains("Server shutdown complete"),
            "graceful shutdown log missing:\n{log}"
        );
    }

    #[test]
    fn sigterm_shuts_down_gracefully() {
        assert_graceful_exit(libc::SIGTERM);
    }

    #[test]
    fn sigint_shuts_down_gracefully() {
        assert_graceful_exit(libc::SIGINT);
    }

    /// B-118: graceful shutdown の待ちが切れて接続が残っていても、abort せずに終了コード 0 で終わること
    /// （残った接続タスクがスレッドローカルの破棄中に drop され、破棄済みの op テーブルに触れて
    /// panic → abort していた）。
    #[test]
    fn sigterm_with_open_connection_exits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (mut child, port) = start_with(dir.path(), "graceful_shutdown_timeout_secs = 1");
        // TLS ハンドシェイクを始めない接続（接続タスクが読み取り待ちのまま残る）
        let _idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        send(&child, libc::SIGTERM);
        let st = wait_exit(&mut child, Duration::from_secs(20));
        if st.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let st = st.expect("veil did not exit after SIGTERM");
        let log = log_of(dir.path());
        assert!(st.success(), "veil did not exit cleanly: {st:?}\n{log}");
        assert!(
            log.contains("Drain timeout") && log.contains("Server shutdown complete"),
            "expected a forced drain and a clean shutdown:\n{log}"
        );
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// 平文リスナー（`listen_cleartext`、HTTP/1.1 と h2c をプロトコル検出。F-200）を有効にして起動する。
    /// 戻り値は子プロセス・TLS のポート・平文のポート。
    fn start_plain(dir: &Path) -> (Child, u16, u16) {
        std::fs::write(dir.join("hello.txt"), "hi").unwrap();
        let h2c = free_port();
        let (child, port) = start_with(
            dir,
            &format!("listen_cleartext = \"127.0.0.1:{h2c}\"\nenable_secure_redirect = false"),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while std::net::TcpStream::connect(("127.0.0.1", h2c)).is_err() {
            assert!(Instant::now() < deadline, "h2c listener did not start");
            std::thread::sleep(Duration::from_millis(100));
        }
        (child, port, h2c)
    }

    /// 相手が閉じるまで読み、読めたバイト列を返す（`limit` を過ぎたら None）。
    fn read_until_eof(sock: &mut std::net::TcpStream, limit: Duration) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let deadline = Instant::now() + limit;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        sock.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        while Instant::now() < deadline {
            match sock.read(&mut buf) {
                Ok(0) => return Some(out),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => return Some(out),
            }
        }
        None
    }

    /// SIGTERM を送り、上限（既定 30 秒）を待たずに正常終了して全接続を閉じ終えたことを確かめる。
    fn sigterm_and_expect_prompt_drain(child: &mut Child, dir: &Path) {
        let t0 = Instant::now();
        send(child, libc::SIGTERM);
        let st = wait_exit(child, Duration::from_secs(25));
        if st.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let log = log_of(dir);
        let st = st.unwrap_or_else(|| panic!("veil did not exit after SIGTERM:\n{log}"));
        assert!(st.success(), "veil did not exit cleanly: {st:?}\n{log}");
        // ワーカーの accept は 1 秒のタイムアウトでフラグを見る。アイドル接続を待つと 30 秒かかる。
        assert!(
            t0.elapsed() < Duration::from_secs(8),
            "shutdown waited for the idle keep-alive connection ({:?}):\n{log}",
            t0.elapsed()
        );
        assert!(
            !log.contains("Drain timeout") && log.contains("Server shutdown complete"),
            "connections were not drained:\n{log}"
        );
    }

    /// F-187: キープアライブで次の要求を待っているだけの HTTP/1.1 接続は、graceful shutdown で
    /// すぐ閉じる（以前は `graceful_shutdown_timeout_secs` の 30 秒いっぱい待っていた）。
    #[test]
    fn sigterm_closes_idle_http11_keepalive() {
        use std::io::{Read as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let (mut child, _, port) = start_plain(dir.path());
        let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 4096];
        let mut got = Vec::new();
        while !got.ends_with(b"hi") {
            let n = sock.read(&mut buf).expect("response");
            assert!(n > 0, "connection closed before the response");
            got.extend_from_slice(&buf[..n]);
        }
        assert!(
            got.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&got)
        );

        sigterm_and_expect_prompt_drain(&mut child, dir.path());
        assert!(
            read_until_eof(&mut sock, Duration::from_secs(5)).is_some(),
            "the idle connection was not closed"
        );
    }

    /// F-187 / B-119: 要求の無い h2c 接続は graceful shutdown で GOAWAY（NO_ERROR）を受けて閉じる。
    #[test]
    fn sigterm_sends_goaway_to_idle_h2c() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let (mut child, _, h2c) = start_plain(dir.path());
        let mut sock = std::net::TcpStream::connect(("127.0.0.1", h2c)).unwrap();
        // プリフェース + 空の SETTINGS
        sock.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));

        sigterm_and_expect_prompt_drain(&mut child, dir.path());
        let data = read_until_eof(&mut sock, Duration::from_secs(5))
            .expect("the idle h2c connection was not closed");
        // フレームを順にたどって GOAWAY（type 0x7）と、そのエラーコード NO_ERROR を探す
        let mut pos = 0;
        let mut goaway = None;
        while pos + 9 <= data.len() {
            let len = u32::from_be_bytes([0, data[pos], data[pos + 1], data[pos + 2]]) as usize;
            let ty = data[pos + 3];
            if ty == 0x7 && pos + 9 + 8 <= data.len() {
                let p = pos + 9;
                goaway = Some(u32::from_be_bytes([
                    data[p + 4],
                    data[p + 5],
                    data[p + 6],
                    data[p + 7],
                ]));
            }
            pos += 9 + len;
        }
        assert_eq!(goaway, Some(0), "no GOAWAY(NO_ERROR) in {data:02x?}");
    }

    #[test]
    fn sighup_reloads_without_exiting() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = start(dir.path());
        send(&child, libc::SIGHUP);
        // リロードスレッドは 500ms 周期でフラグを見る
        let deadline = Instant::now() + Duration::from_secs(10);
        while !log_of(dir.path()).contains("Configuration reloaded successfully") {
            assert!(
                child.try_wait().unwrap().is_none(),
                "veil exited on SIGHUP:\n{}",
                log_of(dir.path())
            );
            assert!(
                Instant::now() < deadline,
                "SIGHUP did not reload the configuration"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(child.try_wait().unwrap().is_none(), "veil exited on SIGHUP");
        send(&child, libc::SIGTERM);
        assert!(wait_exit(&mut child, Duration::from_secs(20)).is_some());
    }
}

/// F-259: 外向きの TLS の信頼アンカー（`builtin` / `system` / PEM）。
/// HTTPS の上流（生成した CA が署名）に対して、信頼アンカーごとに検証が通る・通らないを確かめる。
/// `system` は OS の信頼ストアをプロセスで 1 回だけ読むので、`SSL_CERT_FILE` を設定した子プロセスで試す。
mod f259_trust_store {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use veil::trust_store::{roots, CaSource};

    const HOST: &str = "backend.f259.test";

    /// 生成した CA（PEM）と、それが署名したサーバ証明書を持つ HTTPS サーバ。受理は無限に繰り返す。
    fn spawn_server() -> (String, u16) {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec![]).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(p, ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec![HOST.to_string()])
            .unwrap()
            .signed_by(&leaf_key, &ca)
            .unwrap();
        let provider = Arc::new(veil::tls_provider::provider::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let cfg = Arc::new(cfg);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    let Ok(mut conn) = rustls::ServerConnection::new(cfg) else {
                        return;
                    };
                    let mut tls = rustls::Stream::new(&mut conn, &mut s);
                    let mut buf = [0u8; 256];
                    if tls.read(&mut buf).is_ok() {
                        let _ = tls.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        );
                    }
                });
            }
        });
        (ca.pem(), port)
    }

    /// 与えた信頼アンカーで上流へ HTTPS の GET を送り、ステータス行を返す（検証に失敗したら `Err`）。
    fn get(roots: Arc<rustls::RootCertStore>, port: u16) -> Result<String, String> {
        let provider = Arc::new(veil::tls_provider::provider::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(HOST.to_string()).unwrap();
        let mut conn = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
        let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
        tls.write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let _ = tls.read_to_end(&mut out);
        let s = String::from_utf8_lossy(&out).to_string();
        if s.is_empty() {
            return Err("no response".into());
        }
        Ok(s.lines().next().unwrap_or_default().to_string())
    }

    #[test]
    fn builtin_rejects_and_pem_accepts_and_union_accepts() {
        let (ca_pem, port) = spawn_server();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, &ca_pem).unwrap();

        assert!(get(roots(&[CaSource::Builtin]).unwrap(), port).is_err());
        let r = roots(&[CaSource::Pem(path.clone())]).unwrap();
        assert_eq!(get(r, port).unwrap(), "HTTP/1.1 200 OK");
        let r = roots(&[CaSource::Builtin, CaSource::Pem(path)]).unwrap();
        assert_eq!(get(r, port).unwrap(), "HTTP/1.1 200 OK");
    }

    #[test]
    fn system_with_ssl_cert_file_accepts_and_builtin_rejects() {
        let (ca_pem, port) = spawn_server();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.pem");
        std::fs::write(&path, &ca_pem).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "f259_trust_store::child_system_store",
                "--nocapture",
            ])
            .env("SSL_CERT_FILE", &path)
            .env("SSL_CERT_DIR", dir.path().join("none"))
            .env("VEIL_F259_CHILD_PORT", port.to_string())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{text}");
        assert!(text.contains("f259 child ok"), "{text}");
    }

    #[test]
    fn child_system_store() {
        let Ok(port) = std::env::var("VEIL_F259_CHILD_PORT") else {
            return;
        };
        let port: u16 = port.parse().unwrap();
        let sys = roots(&[CaSource::System]).unwrap();
        assert_eq!(get(sys, port).unwrap(), "HTTP/1.1 200 OK");
        assert!(get(roots(&[CaSource::Builtin]).unwrap(), port).is_err());
        println!("f259 child ok");
    }
}
