//! プロトコル間の機能の差（B-266〜B-277・F-285〜F-287）の回帰試験に使うクライアント。
//!
//! 同じ要求を HTTP/1.1（平文）・h2c・HTTP/2（TLS）・HTTP/3 で送り、応答を同じ形（[`HttpResponse`]）で返す。
//! HTTP/2・HTTP/3 のヘッダの名前は小文字（`HttpResponse::header` は大文字小文字を区別しない）。

use super::*;
#[cfg(feature = "http3")]
use bytes::Buf;
use bytes::Bytes;
use std::sync::Arc;

/// クライアントのプロトコル
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    H1,
    H2c,
    H2Tls,
    H3,
}

/// 試す全プロトコル（HTTP/3 は `http3` feature のときだけ）
pub fn all_protos() -> Vec<Proto> {
    #[allow(unused_mut)]
    let mut v = vec![Proto::H1, Proto::H2c, Proto::H2Tls];
    #[cfg(feature = "http3")]
    v.push(Proto::H3);
    v
}

/// 平文（HTTP/1.1・h2c）と TLS（HTTP/2・HTTP/3）のポート
#[derive(Clone, Copy, Debug)]
pub struct Ports {
    pub clear: u16,
    pub tls: u16,
}

impl Ports {
    /// 空いているポートを 2 つ取る
    pub fn alloc() -> Self {
        Self {
            clear: free_port(),
            tls: free_port(),
        }
    }
}

/// HTTP/1.1・h2c・HTTP/2（TLS）・HTTP/3 を受ける `[server]`・`[tls]`・`[http3]` の設定
pub fn listeners_toml(ports: Ports, cert: &Path, key: &Path) -> String {
    format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "{level}"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
"#,
        level = std::env::var("PARITY_LOG").unwrap_or_else(|_| "warn".to_string()),
        tls = ports.tls,
        clear = ports.clear,
        cert = tp(cert),
        key = tp(key),
    )
}

/// [`spawn_config`] が平文のポートの開くのを待つ上限。開いた所で待ちは終わるので、長くしても起動の速い機械では遅くならない。
/// Proxy-Wasm のモジュールを読む構成は起動が遅い（NetBSD・OpenBSD は常に Pulley で、gRPC のフィルタ 1 本の読み込みで
/// 30 秒を超えた。B-637）
#[cfg(feature = "wasm")]
const STARTUP: Duration = WASM_STARTUP;
#[cfg(not(feature = "wasm"))]
const STARTUP: Duration = Duration::from_secs(30);

/// アクセスログの JSON の 1 行から、数の項目 `key` の値を読む（`"key":123`。前方一致で `:5` と `:50` を取り違えない。B-619）
pub fn access_log_u64(line: &str, key: &str) -> Option<u64> {
    let digits = line.split(&format!("\"{key}\":")).nth(1)?;
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// アクセスログ `log` の `"path":"<path>"` の行
pub fn access_log_lines(log: &Path, path: &str) -> Vec<String> {
    let needle = format!("\"path\":\"{path}\"");
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&needle))
        .map(str::to_string)
        .collect()
}

/// 設定を書いて起動し、平文のポートが開くまで待つ
pub fn spawn_config(dir: &Path, ports: Ports, config: &str) -> VeilProcess {
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(ports.clear, STARTUP) && wait_for_port(ports.tls, Duration::from_secs(10)),
        "{}",
        veil.log()
    );
    veil
}

/// `proto` で 1 要求を送って応答を返す（HEAD と 304 の `body` は、ヘッダの後ろに実際に届いたもの）
pub fn fetch(
    proto: Proto,
    ports: Ports,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let authority = match proto {
        Proto::H1 => "localhost".to_string(),
        Proto::H2c => format!("localhost:{}", ports.clear),
        Proto::H2Tls | Proto::H3 => format!("localhost:{}", ports.tls),
    };
    fetch_as(proto, ports, &authority, method, path, headers, body)
}

/// [`fetch`] と同じだが、`Host`（HTTP/1.1）・`:authority`（HTTP/2・HTTP/3）を `authority` にする（プロトコルを
/// またいで同じ URL にする。キャッシュのキーはホストを含む）
pub fn fetch_as(
    proto: Proto,
    ports: Ports,
    authority: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let r = match proto {
        Proto::H1 => {
            h1_fetch(ports.clear, authority, method, path, headers, body).map_err(|e| e.to_string())
        }
        Proto::H2c | Proto::H2Tls => block_on_timeout(h2_fetch(
            proto == Proto::H2Tls,
            if proto == Proto::H2Tls {
                ports.tls
            } else {
                ports.clear
            },
            authority.to_string(),
            method.to_string(),
            path.to_string(),
            owned(headers),
            Bytes::copy_from_slice(body),
        )),
        Proto::H3 => h3_fetch(ports.tls, authority, method, path, headers, body),
    };
    r.unwrap_or_else(|e| {
        report_emfile("fetch", &e);
        panic!("{proto:?} {method} {path}: {e}")
    })
}

/// `proto` で GET を送り、本文に `needle` が届いた時点で（応答の終わりを待たずに）返す。
/// HTTP/1.1 の `body` はヘッダの後ろの生のバイト（chunked なら枠のまま）。`wait` 以内に届かなければ `Err`
pub fn fetch_until(
    proto: Proto,
    ports: Ports,
    path: &str,
    headers: &[(&str, &str)],
    needle: &[u8],
    wait: Duration,
) -> Result<HttpResponse, String> {
    let has = |b: &[u8]| b.windows(needle.len()).any(|w| w == needle);
    match proto {
        Proto::H1 => {
            let mut s = connect(ports.clear).map_err(|e| e.to_string())?;
            let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
            for (n, v) in headers {
                req.push_str(&format!("{n}: {v}\r\n"));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
            let deadline = Instant::now() + wait;
            let mut buf = Vec::new();
            let mut tmp = [0u8; 16384];
            loop {
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if has(&buf[end + 4..]) {
                        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                        let mut lines = head.split("\r\n");
                        let status = lines
                            .next()
                            .and_then(|l| l.split(' ').nth(1))
                            .and_then(|c| c.parse().ok())
                            .ok_or_else(|| format!("bad status line: {head:?}"))?;
                        let headers = lines
                            .filter_map(|l| l.split_once(':'))
                            .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
                            .collect();
                        return Ok(HttpResponse {
                            status,
                            headers,
                            body: buf[end + 4..].to_vec(),
                        });
                    }
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(format!(
                        "timed out; got {:?}",
                        String::from_utf8_lossy(&buf)
                    ));
                }
                let _ = s.set_read_timeout(Some(left));
                match s.read(&mut tmp) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                    Ok(_) => {
                        return Err(format!("closed; got {:?}", String::from_utf8_lossy(&buf)));
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        Proto::H2c | Proto::H2Tls => {
            let tls = proto == Proto::H2Tls;
            let port = if tls { ports.tls } else { ports.clear };
            let req = h2_request(tls, port, "GET", path, &owned(headers));
            let needle = needle.to_vec();
            block_on_timeout(async move {
                tokio::time::timeout(wait, async move {
                    let mut client = h2_connect(tls, port).await?;
                    let (resp, _send) =
                        client.send_request(req, true).map_err(|e| e.to_string())?;
                    let resp = resp.await.map_err(|e| e.to_string())?;
                    let mut r = HttpResponse {
                        status: resp.status().as_u16(),
                        headers: header_pairs(resp.headers()),
                        body: Vec::new(),
                    };
                    let mut body = resp.into_body();
                    while let Some(chunk) = body.data().await {
                        let chunk = chunk.map_err(|e| e.to_string())?;
                        let _ = body.flow_control().release_capacity(chunk.len());
                        r.body.extend_from_slice(&chunk);
                        if r.body.windows(needle.len()).any(|w| w == needle.as_slice()) {
                            return Ok(r);
                        }
                    }
                    Err("stream ended before the needle".to_string())
                })
                .await
                .map_err(|_| "timed out".to_string())?
            })
        }
        #[cfg(feature = "http3")]
        Proto::H3 => {
            let req = h3_request(ports.tls, "GET", path, headers);
            let port = ports.tls;
            let needle = needle.to_vec();
            block_on_timeout(async move {
                tokio::time::timeout(wait, async move {
                    let (_endpoint, mut send) = h3_connect(port).await?;
                    let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
                    stream.finish().await.map_err(|e| e.to_string())?;
                    let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
                    let mut r = HttpResponse {
                        status: resp.status().as_u16(),
                        headers: header_pairs(resp.headers()),
                        body: Vec::new(),
                    };
                    while let Some(mut chunk) =
                        stream.recv_data().await.map_err(|e| e.to_string())?
                    {
                        let n = chunk.remaining();
                        r.body.extend_from_slice(&chunk.copy_to_bytes(n));
                        if r.body.windows(needle.len()).any(|w| w == needle.as_slice()) {
                            return Ok(r);
                        }
                    }
                    Err("stream ended before the needle".to_string())
                })
                .await
                .map_err(|_| "timed out".to_string())?
            })
        }
        #[cfg(not(feature = "http3"))]
        Proto::H3 => Err("http3 feature is disabled".to_string()),
    }
}

/// [`fetch`] と同じだが、送受信の失敗（リセット・切断）を `Err` で返す（HTTP/2・HTTP/3 のみ）
pub fn try_fetch(proto: Proto, ports: Ports, path: &str) -> Result<HttpResponse, String> {
    match proto {
        Proto::H1 => Err("try_fetch does not support HTTP/1.1".to_string()),
        Proto::H2c | Proto::H2Tls => {
            let port = if proto == Proto::H2Tls {
                ports.tls
            } else {
                ports.clear
            };
            block_on_timeout(h2_fetch(
                proto == Proto::H2Tls,
                port,
                format!("localhost:{port}"),
                "GET".to_string(),
                path.to_string(),
                Vec::new(),
                Bytes::new(),
            ))
        }
        Proto::H3 => h3_fetch(
            ports.tls,
            &format!("localhost:{}", ports.tls),
            "GET",
            path,
            &[],
            b"",
        ),
    }
}

fn header_pairs(h: &http::HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .map(|(n, v)| {
            (
                n.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn owned(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect()
}

fn block_on_timeout<T>(
    f: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let rt = ok_or_report(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        "build the client runtime",
    );
    rt.block_on(async move {
        tokio::time::timeout(Duration::from_secs(15), f)
            .await
            .map_err(|_| "timed out".to_string())?
    })
}

fn h1_fetch(
    port: u16,
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<HttpResponse> {
    let mut s = connect_local(port, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())?;
    s.write_all(body)?;
    let mut raw = Vec::new();
    // 閉じ方（RST）によらず読めた分で解析する
    let _ = s.read_to_end(&mut raw);
    let mut r = parse_http1_response(&raw)?;
    if method == "HEAD" || r.status == 304 {
        let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        r.body = raw[end..].to_vec();
    }
    Ok(r)
}

/// rustls のクライアント設定（証明書は検証しない）
pub fn tls_client_config(alpn: &[u8]) -> rustls::ClientConfig {
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut c = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    c.alpn_protocols = vec![alpn.to_vec()];
    c
}

/// HTTP/2 の接続を張る（TLS なら ALPN h2）。接続の駆動は spawn する
pub async fn h2_connect(tls: bool, port: u16) -> Result<h2::client::SendRequest<Bytes>, String> {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    if tls {
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(b"h2")));
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let io = connector
            .connect(name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let (client, conn) = h2::client::handshake(io).await.map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(client)
    } else {
        let (client, conn) = h2::client::handshake(tcp)
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(client)
    }
}

/// [`h2_connect`] と同じ接続と、その接続の PING の送り口（駆動を spawn する前に取る。B-626 の見直し 5: 送った HEADERS を
/// veil が処理したことを PING の往復で確かめる）
pub async fn h2_connect_with_ping(
    tls: bool,
    port: u16,
) -> Result<(h2::client::SendRequest<Bytes>, h2::PingPong), String> {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    if tls {
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(b"h2")));
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let io = connector
            .connect(name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let (client, mut conn) = h2::client::handshake(io).await.map_err(|e| e.to_string())?;
        let ping = conn
            .ping_pong()
            .ok_or("the PING handle was already taken")?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok((client, ping))
    } else {
        let (client, mut conn) = h2::client::handshake(tcp)
            .await
            .map_err(|e| e.to_string())?;
        let ping = conn
            .ping_pong()
            .ok_or("the PING handle was already taken")?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok((client, ping))
    }
}

/// HTTP/2 の要求（ヘッダだけ）を作る
pub fn h2_request(
    tls: bool,
    port: u16,
    method: &str,
    path: &str,
    headers: &[(String, String)],
) -> http::Request<()> {
    let scheme = if tls { "https" } else { "http" };
    let mut b = http::Request::builder()
        .method(method)
        .uri(format!("{scheme}://localhost:{port}{path}"));
    for (n, v) in headers {
        b = b.header(n.as_str(), v.as_str());
    }
    b.body(()).unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn h2_fetch(
    tls: bool,
    port: u16,
    authority: String,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Bytes,
) -> Result<HttpResponse, String> {
    let mut client = h2_connect(tls, port).await?;
    let scheme = if tls { "https" } else { "http" };
    let mut b = http::Request::builder()
        .method(method.as_str())
        .uri(format!("{scheme}://{authority}{path}"));
    for (n, v) in &headers {
        b = b.header(n.as_str(), v.as_str());
    }
    let req = b.body(()).unwrap();
    let (resp, mut send) = client
        .send_request(req, body.is_empty())
        .map_err(|e| e.to_string())?;
    if !body.is_empty() {
        send.send_data(body, true).map_err(|e| e.to_string())?;
    }
    let resp = resp.await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .map(|(n, v)| {
            (
                n.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let mut body = resp.into_body();
    let mut out = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let _ = body.flow_control().release_capacity(chunk.len());
        out.extend_from_slice(&chunk);
    }
    Ok(HttpResponse {
        status,
        headers,
        body: out,
    })
}

/// HTTP/3 の接続を張る（quinn + h3）。接続の駆動は spawn する。`Endpoint` は接続より長く持つこと
#[cfg(feature = "http3")]
pub async fn h3_connect(
    port: u16,
) -> Result<
    (
        quinn::Endpoint,
        h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    ),
    String,
> {
    h3_connect_with(port, quinn::TransportConfig::default()).await
}

/// [`h3_connect`] の QUIC の設定を変えたもの（PING の間隔・受信のウィンドウ等）
#[cfg(feature = "http3")]
pub async fn h3_connect_with(
    port: u16,
    transport: quinn::TransportConfig,
) -> Result<
    (
        quinn::Endpoint,
        h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    ),
    String,
> {
    let (endpoint, _conn, send) = h3_connect_raw(port, transport).await?;
    Ok((endpoint, send))
}

/// [`h3_connect_with`] に QUIC の接続も添えたもの（h3 の層を通さずにストリームを開き、フレームを直に書く試験に使う。
/// h3 のクライアントも作るので、制御ストリーム・SETTINGS は普通の接続と同じ）
#[cfg(feature = "http3")]
pub async fn h3_connect_raw(
    port: u16,
    transport: quinn::TransportConfig,
) -> Result<
    (
        quinn::Endpoint,
        quinn::Connection,
        h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    ),
    String,
> {
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls_client_config(b"h3"))
        .map_err(|e| e.to_string())?;
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).map_err(|e| e.to_string())?;
    let mut client = quinn::ClientConfig::new(Arc::new(quic));
    client.transport_config(Arc::new(transport));
    endpoint.set_default_client_config(client);
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let conn = endpoint
        .connect(addr, "localhost")
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = driver.wait_idle().await;
    });
    Ok((endpoint, conn, send))
}

/// HTTP/3 の要求（ヘッダだけ）を作る
#[cfg(feature = "http3")]
pub fn h3_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> http::Request<()> {
    let mut b = http::Request::builder()
        .method(method)
        .uri(format!("https://localhost:{port}{path}"));
    for (n, v) in headers {
        b = b.header(*n, *v);
    }
    b.body(()).unwrap()
}

#[cfg(feature = "http3")]
fn h3_fetch(
    port: u16,
    authority: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResponse, String> {
    let mut b = http::Request::builder()
        .method(method)
        .uri(format!("https://{authority}{path}"));
    for (n, v) in headers {
        b = b.header(*n, *v);
    }
    let req = b.body(()).unwrap();
    let body = Bytes::copy_from_slice(body);
    block_on_timeout(async move {
        let (_endpoint, mut send) = h3_connect(port).await?;
        let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
        if !body.is_empty() {
            stream.send_data(body).await.map_err(|e| e.to_string())?;
        }
        stream.finish().await.map_err(|e| e.to_string())?;
        let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let mut out = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.map_err(|e| e.to_string())? {
            let n = chunk.remaining();
            out.extend_from_slice(&chunk.copy_to_bytes(n));
        }
        Ok(HttpResponse {
            status,
            headers,
            body: out,
        })
    })
}

#[cfg(not(feature = "http3"))]
fn h3_fetch(
    _port: u16,
    _authority: &str,
    _method: &str,
    _path: &str,
    _headers: &[(&str, &str)],
    _body: &[u8],
) -> Result<HttpResponse, String> {
    Err("http3 feature is disabled".to_string())
}

/// 上流（HTTP/1.1）が受けた要求 1 つ。`complete` は本文の終わり（Content-Length 分・chunked の終端）まで届いたか
#[derive(Clone, Debug)]
pub struct UpstreamSeen {
    pub head: String,
    pub body: Vec<u8>,
    pub complete: bool,
    /// 要求が届いた接続の順番（上流が受け付けた順に 0 から。プールの再利用を見る）
    pub conn: usize,
}

/// 受けた要求を記録する HTTP/1.1 の上流。`respond` が (ステータス, 追加のヘッダ行, 本文) を返す。
/// 本文の終わりまで届いた要求にだけ応答し、途中で切れたものは `complete = false` で記録する
pub fn spawn_recording_upstream(
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
) -> (u16, Arc<std::sync::Mutex<Vec<UpstreamSeen>>>) {
    spawn_recording_upstream_observed(respond, |_| {})
}

/// [`spawn_recording_upstream`] と同じだが、要求の見出しが届いた時点で（本文を待たずに）`on_head(見出し)` を呼ぶ
/// （試験が「veil が見出しを上流へ送り、本文の転送に入った」ことを待つのに使う。B-626）
pub fn spawn_recording_upstream_observed(
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    on_head: impl Fn(&str) + Send + Sync + 'static,
) -> (u16, Arc<std::sync::Mutex<Vec<UpstreamSeen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let respond = Arc::new(respond);
    let on_head = Arc::new(on_head);
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for (conn, s) in incoming.enumerate() {
            let Ok(mut s) = s else { continue };
            let seen = seen2.clone();
            let respond = respond.clone();
            let on_head = on_head.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
                serve_recorded(&mut s, conn, &seen, &*respond, &*on_head);
            });
        }
    });
    (port, seen)
}

/// [`spawn_recording_upstream`] の TLS の上流（自己署名の証明書。ALPN は無し＝HTTP/1.1）。3 つ目の戻り値は証明書の
/// PEM のパス（veil の Proxy のルートの `tls_ca` に渡す）
pub fn spawn_recording_tls_upstream(
    dir: &Path,
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
) -> (u16, Arc<std::sync::Mutex<Vec<UpstreamSeen>>>, PathBuf) {
    spawn_recording_tls_upstream_observed(dir, respond, |_| {})
}

/// [`spawn_recording_tls_upstream`] と同じだが、要求の見出しが届いた時点で `on_head(見出し)` を呼ぶ
/// （[`spawn_recording_upstream_observed`] の TLS 版。B-626）
pub fn spawn_recording_tls_upstream_observed(
    dir: &Path,
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    on_head: impl Fn(&str) + Send + Sync + 'static,
) -> (u16, Arc<std::sync::Mutex<Vec<UpstreamSeen>>>, PathBuf) {
    spawn_tls_upstream(dir, respond, on_head, None)
}

/// TLS の上流がアイドルの接続にすること（B-661）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsIdleAction {
    /// close_notify を送って閉じる（アイドル・見出しの期限で閉じる上流。Go の `tls.Conn.Close` 等）
    CloseNotify,
    /// 頼まれていない応答（408 と `Connection: close`）を書き、接続は開けたままにする
    Unsolicited408,
    /// アイドルを待たずに、応答の最後のレコードのすぐ後ろに close_notify を送る（1 回の書き込みで、veil の 1 回の読み取りに
    /// 両方が入る）。TCP は開けたままにし、その後にその接続へ届いた要求は記録だけして、応えずに閉じる
    CloseNotifyWithResponse,
}

/// [`spawn_recording_tls_upstream`] と同じだが、応答を返した後 `idle` の間に次の要求の最初のバイトが届かなければ、その
/// 接続で `action` をする（B-661。[`TlsIdleAction::CloseNotifyWithResponse`] は応答と一緒にする）。4 つ目の戻り値は
/// `action` をした回数（試験はこれを待ってから次の要求を送る）
pub fn spawn_recording_tls_upstream_idle(
    dir: &Path,
    idle: Duration,
    action: TlsIdleAction,
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
) -> (
    u16,
    Arc<std::sync::Mutex<Vec<UpstreamSeen>>>,
    PathBuf,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (port, seen, ca) =
        spawn_tls_upstream(dir, respond, |_| {}, Some((idle, action, fired.clone())));
    (port, seen, ca, fired)
}

type IdleSpec = (Duration, TlsIdleAction, Arc<std::sync::atomic::AtomicUsize>);

fn spawn_tls_upstream(
    dir: &Path,
    respond: impl Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    on_head: impl Fn(&str) + Send + Sync + 'static,
    idle: Option<IdleSpec>,
) -> (u16, Arc<std::sync::Mutex<Vec<UpstreamSeen>>>, PathBuf) {
    let (config, ca) = upstream_tls_server_config(dir);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let respond = Arc::new(respond);
    let on_head = Arc::new(on_head);
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for (conn_no, s) in incoming.enumerate() {
            let Ok(s) = s else { continue };
            let seen = seen2.clone();
            let respond = respond.clone();
            let on_head = on_head.clone();
            let config = config.clone();
            let idle = idle.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(UPSTREAM_READ_TIMEOUT));
                let Ok(conn) = rustls::ServerConnection::new(config) else {
                    return;
                };
                let tls = rustls::StreamOwned::new(conn, s);
                match idle {
                    None => {
                        let mut tls = tls;
                        serve_recorded(&mut tls, conn_no, &seen, &*respond, &*on_head);
                    }
                    Some((idle, action, fired)) => {
                        let mut tls = IdleTls {
                            tls,
                            idle,
                            action,
                            fired,
                            waiting: false,
                            notified: false,
                        };
                        serve_recorded(&mut tls, conn_no, &seen, &*respond, &*on_head);
                    }
                }
            });
        }
    });
    (port, seen, ca)
}

/// 記録する上流の読み取りの期限（届かなければ接続を終える）
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// アイドルの接続で `action` をする TLS の上流の接続（B-661）。応答を書いた後、次の要求の最初のバイトを待つ読み取り
/// だけを `idle` で区切り、届かなければ `action` をする
struct IdleTls {
    tls: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    idle: Duration,
    action: TlsIdleAction,
    fired: Arc<std::sync::atomic::AtomicUsize>,
    /// 応答を書いてから、次の要求のバイトをまだ受けていない
    waiting: bool,
    /// 応答と一緒に close_notify を送った（[`TlsIdleAction::CloseNotifyWithResponse`]）
    notified: bool,
}

impl Read for IdleTls {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.waiting || self.action == TlsIdleAction::CloseNotifyWithResponse {
            return self.tls.read(buf);
        }
        self.tls.sock.set_read_timeout(Some(self.idle))?;
        let r = self.tls.read(buf);
        self.tls
            .sock
            .set_read_timeout(Some(UPSTREAM_READ_TIMEOUT))?;
        self.waiting = false;
        match r {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                match self.action {
                    TlsIdleAction::CloseNotify => {
                        self.tls.conn.send_close_notify();
                        let _ = self.tls.flush();
                        let _ = self.tls.sock.shutdown(std::net::Shutdown::Write);
                        self.fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // 接続を終える（`serve_recorded` は 0 で戻り、ソケットを閉じる）
                        Ok(0)
                    }
                    TlsIdleAction::Unsolicited408 => {
                        self.tls.write_all(
                            b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        )?;
                        self.tls.flush()?;
                        self.fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // 開けたまま、次の要求を待つ
                        self.tls.read(buf)
                    }
                    TlsIdleAction::CloseNotifyWithResponse => {
                        unreachable!("handled before waiting")
                    }
                }
            }
            r => r,
        }
    }
}

impl Write for IdleTls {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.waiting = true;
        if self.action != TlsIdleAction::CloseNotifyWithResponse {
            return self.tls.write(buf);
        }
        if self.notified {
            // close_notify の後に届いた要求には応えない（`serve_recorded` は書けずに戻り、ソケットを閉じる）
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        // 応答（`serve_recorded` は 1 回で渡す）を暗号化し、close_notify と一緒に 1 回で書く
        let n = self.tls.conn.writer().write(buf)?;
        self.tls.conn.send_close_notify();
        while self.tls.conn.wants_write() {
            self.tls.conn.write_tls(&mut self.tls.sock)?;
        }
        self.notified = true;
        self.fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tls.flush()
    }
}

/// 上流の TLS の設定（自己署名の証明書。ALPN は無し＝HTTP/1.1）と、証明書の PEM のパス（veil の Proxy のルートの
/// `tls_ca` に渡す）
pub fn upstream_tls_server_config(dir: &Path) -> (Arc<rustls::ServerConfig>, PathBuf) {
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    // 1 つの試験が上流を複数作っても、それぞれの証明書を別のファイルに置く
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ca = dir.join(format!("upstream-ca-{n}.pem"));
    std::fs::write(&ca, cert.pem()).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        signing_key.serialize_der(),
    ));
    let config = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap(),
    );
    (config, ca)
}

/// 1 つの接続（受け付けた順番 `conn`）で要求を読んで記録し、本文の終わりまで届いた要求に `respond` の応答を返す
/// （途中で切れたら記録して終える。見出しが揃う前に閉じた接続は何も記録しない）。見出しが届いた時点で `on_head` を呼ぶ
fn serve_recorded<S: Read + Write>(
    s: &mut S,
    conn: usize,
    seen: &std::sync::Mutex<Vec<UpstreamSeen>>,
    respond: &(dyn Fn(&str) -> (u16, String, Vec<u8>) + Send + Sync),
    on_head: &(dyn Fn(&str) + Send + Sync),
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16384];
    loop {
        // ヘッダ
        let end = loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            match s.read(&mut tmp) {
                Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                _ => return,
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end);
        on_head(&head);
        let lower = head.to_ascii_lowercase();
        let chunked = lower.contains("transfer-encoding: chunked");
        let cl: usize = lower
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        // 本文
        let mut body = Vec::new();
        let mut chunks = ChunkedBody::default();
        let complete = loop {
            if chunked {
                if chunks.advance(&buf) {
                    body = std::mem::take(&mut chunks.body);
                    buf.drain(..chunks.at);
                    break true;
                }
            } else if buf.len() >= cl {
                body = buf.drain(..cl).collect();
                break true;
            }
            match s.read(&mut tmp) {
                Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                _ => break false,
            }
        };
        let done = UpstreamSeen {
            head: head.clone(),
            body,
            complete,
            conn,
        };
        seen.lock().unwrap().push(done);
        if !complete {
            return;
        }
        let (status, extra, rbody) = respond(&head);
        let mut resp = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{extra}\r\n",
            rbody.len()
        )
        .into_bytes();
        resp.extend_from_slice(&rbody);
        if s.write_all(&resp).is_err() || s.flush().is_err() {
            return;
        }
    }
}

/// 届いた分だけ解き進める chunked の本文（B-1104）。読むたびに最初から解き直すと、費用が本文の長さの 2 乗になり、大きい本文では
/// 上流が veil より遅くなる（8 MiB を 2 KiB ずつ読むと、Linux の実行機で 8 秒）
#[derive(Default)]
struct ChunkedBody {
    body: Vec<u8>,
    /// 解き終えた所（塊の切れ目）
    at: usize,
}

impl ChunkedBody {
    /// `data`（本文の始まりから、今までに届いた全部）の続きを解く。終端まで揃えば真（`at` が消費したバイト数）
    fn advance(&mut self, data: &[u8]) -> bool {
        while let Some(size) = self.next_chunk(data) {
            if size == 0 {
                return true;
            }
        }
        false
    }

    /// 次の塊が揃っていれば、進めて、その大きさ
    fn next_chunk(&mut self, data: &[u8]) -> Option<usize> {
        let line_end = data[self.at..].windows(2).position(|w| w == b"\r\n")? + self.at;
        let size_str = std::str::from_utf8(&data[self.at..line_end]).ok()?;
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        // 終端の塊の後は、トレーラーは無い前提（空行で終わる）
        let end = line_end + 2 + size;
        if data.get(end..end + 2)? != b"\r\n" {
            return None;
        }
        self.body.extend_from_slice(&data[line_end + 2..end]);
        self.at = end + 2;
        Some(size)
    }
}

/// どこで切れて届いても同じ本文になり、解き終えた所は読み直さない（B-1104）
#[test]
fn b1104_chunked_body_is_decoded_once() {
    let wire = b"5\r\nhello\r\nA;x=1\r\n0123\r\n6789\r\n0\r\n\r\nNEXT";
    let end = wire.len() - 4;
    for step in 1..=wire.len() {
        let mut chunks = ChunkedBody::default();
        let mut seen = Vec::new();
        let mut done = false;
        for part in wire.chunks(step) {
            seen.extend_from_slice(part);
            done = done || chunks.advance(&seen);
            assert_eq!(done, seen.len() >= end, "{step} bytes at a time");
            // 解き終えた所を壊しておく: 読み直せば、本文が変わるか、進めなくなる
            seen[..chunks.at].fill(b'!');
        }
        assert_eq!(chunks.at, end);
        assert_eq!(chunks.body, b"hello0123\r\n6789", "{step} bytes at a time");
    }
}

/// h2c の上流が受けた要求 1 つ（`complete` は END_STREAM まで届いたか）
#[derive(Clone, Debug)]
pub struct H2UpstreamSeen {
    pub path: String,
    pub body_len: usize,
    pub complete: bool,
    /// 受けた要求のヘッダ（名前は小文字）
    pub headers: Vec<(String, String)>,
}

/// 受けた要求を記録する h2c の上流（本文の終わりまで届いたものに 200 を返す）
pub fn spawn_recording_h2c_upstream() -> (u16, Arc<std::sync::Mutex<Vec<H2UpstreamSeen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let ended = stop_at_test_end(&l);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            loop {
                let Ok((tcp, _)) = l.accept().await else {
                    continue;
                };
                if ended.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        let seen = seen.clone();
                        tokio::spawn(async move {
                            let path = req.uri().path().to_string();
                            let headers = header_pairs(req.headers());
                            let mut body = req.into_body();
                            let mut len = 0;
                            let complete = loop {
                                match body.data().await {
                                    Some(Ok(c)) => {
                                        len += c.len();
                                        let _ = body.flow_control().release_capacity(c.len());
                                    }
                                    Some(Err(_)) => break false,
                                    None => break true,
                                }
                            };
                            seen.lock().unwrap().push(H2UpstreamSeen {
                                path,
                                body_len: len,
                                complete,
                                headers,
                            });
                            if complete {
                                let resp = http::Response::builder().status(200).body(()).unwrap();
                                let _ = respond.send_response(resp, true);
                            }
                        });
                    }
                });
            }
        });
    });
    (port, seen)
}
