//! 制御プレーン用の小さなブロッキング HTTP/1.1 クライアント（VDS・ACME が専用スレッドで使う）。
//!
//! データプレーン（ワーカーのイベントループ）からは呼ばない。名前解決・接続・読み書きはすべて
//! ブロッキングで、呼び出し元の専用スレッドだけを止める（理由付きで clippy の禁止メソッドを許可）。
//! https は rustls（`[tls_client] ca` の信頼アンカー + 任意の追加 CA、任意の mTLS クライアント証明書）。
//!
//! F-345: 要求を送るスレッドは Landlock でファイルを何も開けない（`security::landlock_deny_files_current_thread`）。
//! 名前解決は offload のプール（Landlock の中）で行い、TLS の設定（証明書・鍵のファイルを読む）は呼び出し側が
//! ファイルを開けるスレッドで作って [`HttpClient::with_tls_config`] へ渡す。

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

/// 解析済みの URL。
#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// パス + クエリ（`/` で始まる）。
    pub path: String,
}

/// `http(s)://host[:port][/path]` を解析する。
///
/// B-397: 空白・制御文字（CR・LF を含む）の入った URL は断る。パスはそのまま要求行に書くので、ACME の
/// サーバが返した URL（JSON の `\r\n`・Location の裸の LF）で任意の行を足した要求を任意の宛先へ送れた。
pub fn parse_url(url: &str) -> Result<Url, String> {
    if url.bytes().any(|b| b <= b' ' || b == 0x7F) {
        return Err(format!(
            "URL contains whitespace or control characters ({})",
            url.escape_debug()
        ));
    }
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("URL must start with http:// or https:// ({})", url));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']').ok_or("invalid IPv6 host")?;
        (
            stripped[..end].to_string(),
            stripped[end + 1..]
                .strip_prefix(':')
                .map(|p| p.parse::<u16>()),
        )
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p.parse::<u16>())),
            None => (authority.to_string(), None),
        }
    };
    let port = match port {
        Some(Ok(p)) => p,
        Some(Err(_)) => return Err(format!("invalid port in URL ({})", url)),
        None if tls => 443,
        None => 80,
    };
    if host.is_empty() {
        return Err(format!("missing host in URL ({})", url));
    }
    Ok(Url {
        tls,
        host,
        port,
        path,
    })
}

/// TLS の設定（追加 CA・mTLS）。
#[derive(Debug, Clone, Default)]
pub struct TlsOptions {
    pub ca_cert: Option<String>,
    pub client_cert: Option<String>,
    pub client_key: Option<String>,
}

// 理由付き allow: 制御プレーン用の専用スレッドでのみ実行するファイル読み込み（データプレーン外）。
#[allow(clippy::disallowed_methods)]
pub fn read_file(path: &str) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// rustls のクライアント設定を作る。
pub fn client_config(opts: &TlsOptions) -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    // 既定は `[tls_client] ca`（組み込み・OS・PEM）。追加の CA はその上に足す
    let mut roots = (*crate::trust_store::default_roots()).clone();
    if let Some(ca) = opts.ca_cert.as_deref().filter(|s| !s.is_empty()) {
        let pem = read_file(ca).map_err(|e| format!("CA certificate {}: {}", ca, e))?;
        for c in CertificateDer::pem_slice_iter(&pem) {
            let c = c.map_err(|e| {
                format!(
                    "CA certificate {}: {}",
                    ca,
                    crate::tls_reload::pem_error_text(&e)
                )
            })?;
            roots
                .add(c)
                .map_err(|e| format!("CA certificate {}: {}", ca, e))?;
        }
    }
    let provider = Arc::new(crate::tls_provider::provider::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
    let cfg = match (
        opts.client_cert.as_deref().filter(|s| !s.is_empty()),
        opts.client_key.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(c), Some(k)) => {
            let cert_pem = read_file(c).map_err(|e| format!("client certificate {}: {}", c, e))?;
            let key_pem = read_file(k).map_err(|e| format!("client key {}: {}", k, e))?;
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
                .collect::<Result<_, _>>()
                .map_err(|e| {
                    format!(
                        "client certificate {}: {}",
                        c,
                        crate::tls_reload::pem_error_text(&e)
                    )
                })?;
            let key = PrivateKeyDer::from_pem_slice(&key_pem).map_err(|e| {
                format!(
                    "client key {}: {}",
                    k,
                    crate::tls_reload::pem_error_text(&e)
                )
            })?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("client certificate: {}", e))?
        }
        _ => builder.with_no_client_auth(),
    };
    Ok(Arc::new(cfg))
}

/// 応答。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// ブロッキング HTTP/1.1 クライアント（1 リクエスト 1 接続、`Connection: close`）。
pub struct HttpClient {
    tls: Arc<rustls::ClientConfig>,
    /// 読み取りのタイムアウト（長輪詢の保留時間より長くする）。
    pub io_timeout: Duration,
    pub user_agent: String,
}

impl HttpClient {
    pub fn new(tls: &TlsOptions, io_timeout: Duration) -> Result<HttpClient, String> {
        Ok(Self::with_tls_config(client_config(tls)?, io_timeout))
    }

    /// 作っておいた TLS の設定で作る（ファイルを読まない。F-345）。
    pub fn with_tls_config(tls: Arc<rustls::ClientConfig>, io_timeout: Duration) -> HttpClient {
        HttpClient {
            tls,
            io_timeout,
            user_agent: format!("veil/{}", env!("CARGO_PKG_VERSION")),
        }
    }

    // 理由付き allow: 制御プレーン用の専用スレッドでのみ実行するブロッキングな接続。
    #[allow(clippy::disallowed_methods)]
    fn connect(&self, url: &Url) -> Result<Box<dyn Stream>, String> {
        let addrs = resolve(&url.host, url.port)?;
        let mut last = String::from("no address");
        for a in addrs {
            // NetBSD では拒否された接続でも connect_timeout が Ok を返し、エラーは SO_ERROR に残る
            // （B-91・upstream::tcp_connect_timeout と同じ）。確かめないと次のアドレスを試さない。
            let connected = std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5))
                .and_then(|s| match s.take_error()? {
                    Some(e) => Err(e),
                    None => Ok(s),
                });
            match connected {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(self.io_timeout));
                    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
                    let _ = s.set_nodelay(true);
                    if url.tls {
                        let name = rustls::pki_types::ServerName::try_from(url.host.clone())
                            .map_err(|e| e.to_string())?;
                        let conn = rustls::ClientConnection::new(self.tls.clone(), name)
                            .map_err(|e| e.to_string())?;
                        return Ok(Box::new(rustls::StreamOwned::new(conn, s)));
                    }
                    return Ok(Box::new(s));
                }
                Err(e) => last = format!("connect {}: {}", a, e),
            }
        }
        Err(last)
    }

    /// リクエストを送り、応答をまとめて読む（本文が `limit` を超えたらエラー）。
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        limit: usize,
    ) -> Result<HttpResponse, String> {
        let u = parse_url(url)?;
        let mut s = self.connect(&u)?;
        let host = if u.host.contains(':') {
            format!("[{}]:{}", u.host, u.port)
        } else {
            format!("{}:{}", u.host, u.port)
        };
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n",
            method, u.path, host, self.user_agent
        );
        if !body.is_empty() || method == "POST" || method == "PUT" {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (n, v) in headers {
            // B-397: ヘッダの名前・値にも CR・LF・NUL を通さない
            if n.bytes()
                .chain(v.bytes())
                .any(|b| matches!(b, b'\r' | b'\n' | 0))
            {
                return Err(format!("invalid request header {}", n.escape_debug()));
            }
            req.push_str(n);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes())
            .map_err(|e| format!("write: {}", e))?;
        s.write_all(body).map_err(|e| format!("write: {}", e))?;
        s.flush().map_err(|e| format!("write: {}", e))?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > limit + 64 * 1024 {
                        return Err(format!("response exceeds the limit ({} bytes)", limit));
                    }
                }
                // TLS の close_notify 無しの切断は、ヘッダを読めていれば受け入れる
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
                Err(e) => return Err(format!("read: {}", e)),
            }
        }
        parse_response(&raw, limit, method == "HEAD")
    }
}

/// 名前を引く。IP の文字列はその場で、名前は offload のプールのスレッドで引く（F-345）。
///
/// 呼び出し元の VDS・ACME のスレッドは Landlock でファイルを何も開けないので、名前解決の読むファイル
/// （`/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf`）は、Landlock の中で動くプールが読む（データプレーンの
/// 上流の名前・gRPC の VDS と同じ。`landlock_read_paths` に要る）。
// 理由付き allow: プールのスレッドで行うブロッキングな名前解決（データプレーン外）。
#[allow(clippy::disallowed_methods)]
fn resolve(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::ToSocketAddrs;
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    let name = host.to_string();
    crate::runtime::offload::run_on_fs_pool(move || {
        (name.as_str(), port)
            .to_socket_addrs()
            .map(|a| a.collect::<Vec<_>>())
    })
    .ok_or_else(|| format!("resolve {}: the lookup did not finish", host))?
    .map_err(|e| format!("resolve {}: {}", host, e))
}

/// HTTP/1.1 の応答を解析する（Content-Length / chunked / close 区切り）。
pub fn parse_response(raw: &[u8], limit: usize, head: bool) -> Result<HttpResponse, String> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed response (no header terminator)")?;
    let text = std::str::from_utf8(&raw[..head_end]).map_err(|_| "non-UTF-8 response header")?;
    let mut lines = text.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("malformed status line")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    if head || status == 204 || status == 304 {
        return Ok(HttpResponse {
            status,
            headers,
            body: Vec::new(),
        });
    }
    let chunked = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok());
    let rest = &raw[head_end + 4..];
    let body = if chunked {
        decode_chunked(rest).ok_or("malformed chunked response body")?
    } else if let Some(n) = length {
        rest.get(..n).ok_or("truncated response body")?.to_vec()
    } else {
        rest.to_vec()
    };
    if body.len() > limit {
        return Err(format!("response exceeds the limit ({} bytes)", limit));
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

/// chunked 本文を復号する（拡張・トレーラーは読み捨てる）。
fn decode_chunked(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&data[..line_end]).ok()?;
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_urls() {
        let u = parse_url("http://cp:18000").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (false, "cp", 18000, "/")
        );
        let u = parse_url("https://acme.example/dir?x=1").unwrap();
        assert_eq!((u.tls, u.port, u.path.as_str()), (true, 443, "/dir?x=1"));
        let u = parse_url("http://[::1]:9/a").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 9));
        assert!(parse_url("ftp://x").is_err());
        // B-397: 空白・制御文字は断る（要求行へ任意の行を足せない）
        assert!(parse_url("http://127.0.0.1:6379/x HTTP/1.1\r\nSET k v\r\n").is_err());
        assert!(parse_url("https://acme.example/a\nb").is_err());
        assert!(parse_url("https://acme.example/a\tb").is_err());
        assert!(parse_url("https://acme.example/a\u{7f}").is_err());
        assert!(parse_url("http://x:bad").is_err());
    }

    #[test]
    fn parse_responses() {
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-A: b\r\n\r\nok",
            10,
            false,
        )
        .unwrap();
        assert_eq!(
            (r.status, r.body.as_slice(), r.header("x-a")),
            (200, &b"ok"[..], Some("b"))
        );
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            10,
            false,
        )
        .unwrap();
        assert_eq!(r.body, b"ok");
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nReplay-Nonce: n\r\nContent-Length: 9\r\n\r\n",
            10,
            true,
        )
        .unwrap();
        assert_eq!(r.header("replay-nonce"), Some("n"));
        assert!(parse_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n0123456789012345678",
            10,
            false
        )
        .is_err());
    }
}
