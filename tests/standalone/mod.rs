//! 自己完結型 E2E の共通ハーネス（veil プロセスの起動・停止、平文 HTTP/1.1 クライアント）。
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub mod parity;

/// cargo がビルドした veil バイナリ。
pub fn veil_bin() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_veil"));
    #[cfg(target_os = "netbsd")]
    allow_mprotect_once(&bin);
    bin
}

/// NetBSD は PaX MPROTECT がシステム全体で有効で、veil の WASM（wasmtime）の起動が EACCES で失敗する（B-60）。
/// E2E（`tests/e2e_setup.sh`）と同じくバイナリに `paxctl +m` を掛ける（自己完結型 E2E は掛けておらず、WASM を使う試験が
/// 落ちていた。B-365）。最初の 1 回だけ働く。
#[cfg(target_os = "netbsd")]
fn allow_mprotect_once(bin: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(
        || match Command::new("/usr/sbin/paxctl").arg("+m").arg(bin).status() {
            Ok(s) if s.success() => {}
            r => eprintln!(
                "paxctl +m {} failed ({:?}); tests that run WASM modules may fail",
                bin.display(),
                r
            ),
        },
    );
}

/// 設定（TOML の基本文字列）に埋め込むパス。Windows の `\\` はエスケープとして読まれるので `/` にする。
pub fn tp(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// この試験のプロセスの fd の上限（ソフト）をハードの上限まで上げる。
///
/// OpenBSD は ssh の root でもソフトの上限が 128 で、並列の試験の接続・ランタイム・一時ファイルで足りなくなる（B-359）。
/// 最初の 1 回だけ働く。上げられないときはそのまま続ける（macOS はハードが無制限でも `OPEN_MAX` を超える値を拒否する）。
#[cfg(unix)]
fn raise_nofile_limit() {
    static RAISED: std::sync::Once = std::sync::Once::new();
    RAISED.call_once(|| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: 有効な rlimit のポインタを渡すだけ。プロセス全体の値を上げても他のスレッドの動作は変わらない
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0
                && limit.rlim_cur < limit.rlim_max
            {
                limit.rlim_cur = limit.rlim_max.min(65536);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
    });
}

#[cfg(not(unix))]
fn raise_nofile_limit() {}

/// TCP と UDP の両方で空いているポートを 1 つ返す（bind して即解放）。
///
/// HTTP/3 は TLS と同じ番号の UDP で待ち受ける。Windows では Hyper-V などが UDP だけ予約する範囲があり
/// （`netsh int ipv4 show excludedportrange protocol=udp`）、TCP で空いていても UDP の bind が `WSAEACCES` で失敗する（B-352）。
///
/// このプロセスで一度返した番号は返さない。Windows の `bind(0)` は閉じたばかりの番号をまた返すことがあり、1 つの試験の
/// 平文と TLS のポートが同じ番号になって設定の検査で落ちた（B-403）。並列に走る別の試験との衝突も避けられる。
///
/// TCP で取った番号が UDP で使えなければ、逆に UDP で取った番号を TCP でも試す（B-537）。Windows の `bind(0)` は
/// プロトコルごとに番号を 1 つずつ順に配り、そのプロトコルの除外の範囲は飛ばす。TCP から取るだけだと、TCP の配る番号が
/// UDP だけの除外の範囲（600 番続くこともある）に入っている間は何回試しても UDP で使えなかった。
pub fn free_port() -> u16 {
    static GIVEN: std::sync::Mutex<std::collections::BTreeSet<u16>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    raise_nofile_limit();
    let take = |port: u16| GIVEN.lock().unwrap_or_else(|e| e.into_inner()).insert(port);
    // 同じ番号を次の周回で引かないように、失敗したものは持ったままにする
    let mut rejected = Vec::new();
    for _ in 0..64 {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() && take(port) {
            return port;
        }
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        if TcpListener::bind(("127.0.0.1", port)).is_ok() && take(port) {
            return port;
        }
        rejected.push((tcp, udp));
    }
    panic!("no port is free for both TCP and UDP");
}

/// 自己署名証明書（localhost / 127.0.0.1）を書き出す。
pub fn write_self_signed(dir: &Path) -> (PathBuf, PathBuf) {
    write_self_signed_named(dir, "cert.pem", "key.pem", "localhost")
}

/// 自己署名証明書を任意のファイル名・CN で書き出す。
pub fn write_self_signed_named(
    dir: &Path,
    cert_name: &str,
    key_name: &str,
    cn: &str,
) -> (PathBuf, PathBuf) {
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
        cn.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .unwrap();
    let cert_path = dir.join(cert_name);
    let key_path = dir.join(key_name);
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    (cert_path, key_path)
}

/// テスト用に起動した veil プロセス。Drop で SIGTERM → 待機（猶予後 SIGKILL）。
pub struct VeilProcess {
    child: Option<Child>,
    log_path: PathBuf,
    _log_dir: tempfile::TempDir,
}

impl VeilProcess {
    /// `-c <config>` で起動する。`env` は追加の環境変数、`args` は追加の引数。
    pub fn spawn(config: &Path, env: &[(&str, &str)], args: &[&str]) -> Self {
        Self::spawn_with(veil_bin().as_path(), config, env, args)
    }

    /// 任意の実行ファイル（ライブラリのサンプル等）を `-c` 無しで起動する場合にも使える汎用版。
    pub fn spawn_with(bin: &Path, config: &Path, env: &[(&str, &str)], args: &[&str]) -> Self {
        raise_nofile_limit();
        let log_dir = tempfile::tempdir().unwrap();
        let log_path = log_dir.path().join("veil.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(bin);
        if !config.as_os_str().is_empty() {
            cmd.arg("-c").arg(config);
        }
        cmd.args(args)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("failed to spawn veil");
        VeilProcess {
            child: Some(child),
            log_path,
            _log_dir: log_dir,
        }
    }

    #[cfg(unix)]
    pub fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    /// 標準出力・標準エラーの内容（失敗時の診断用）。
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    #[cfg(unix)]
    pub fn sighup(&self) {
        unsafe {
            libc::kill(self.pid(), libc::SIGHUP);
        }
    }

    /// シグナルを送らずに、プロセスが自分で終わるのを待つ（最大 `wait`）。終わっていれば終了コードを返す
    /// （起動の失敗で終わることを確かめる試験用。終わらなければ None で、プロセスはそのまま残る）。
    pub fn wait_exit(&mut self, wait: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(Some(st)) = self.child.as_mut()?.try_wait() {
                // 回収済みの pid へ Drop がシグナルを送らないようにする
                self.child = None;
                return Some(st);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGTERM を送り、終了を待つ（最大 `wait`）。終了コードを返す（タイムアウトなら None）。
    pub fn terminate(&mut self, wait: Duration) -> Option<std::process::ExitStatus> {
        let mut child = self.child.take()?;
        #[cfg(unix)]
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        // Windows にシグナルは無い（終了待ちの代わりに即終了させる）
        #[cfg(windows)]
        let _ = child.kill();
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(Some(st)) = child.try_wait() {
                return Some(st);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for VeilProcess {
    fn drop(&mut self) {
        let _ = self.terminate(Duration::from_secs(10));
    }
}

/// `127.0.0.1:port` へ接続する。NetBSD では拒否された接続でも std の `connect_timeout` が `Ok` を
/// 返してエラーを `SO_ERROR` に残すので（B-91）、`take_error` まで確かめる。
///
/// Windows では確かめない（B-532）。std の `connect_timeout` は拒否を誤りで返し（`select` の例外の集合を見る）、
/// 非ブロッキングの connect の後の `getsockopt(SO_ERROR)` は半分ほどがスケジューラの刻み（約 15 ms）戻らない
/// （300 本続けて張ると約 2.7 秒かかり、B-497 の試験の 500 ms の上限を超えた）。
pub fn connect_local(port: u16, timeout: Duration) -> std::io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&format!("127.0.0.1:{}", port).parse().unwrap(), timeout)?;
    if cfg!(windows) {
        return Ok(s);
    }
    match s.take_error()? {
        Some(e) => Err(e),
        None => Ok(s),
    }
}

/// Proxy-Wasm のモジュールを読む veil の起動を待つ上限。debug ビルドの veil は wasm を最適化していない Cranelift で
/// コンパイルするので、`tests/fixtures/wasm/baseline_filter.wasm` は 1 本で 5〜7 秒、同時に 3 本で 22 秒かかった（4 CPU で
/// 負荷 4〜5。リリースビルドは 0.2 秒）。試験は並列に走るので 30 秒では足りないことがある（2026-11-26 に b186・b188・b189 が
/// 起動待ちで落ちた）
#[cfg(feature = "wasm")]
pub const WASM_STARTUP: Duration = Duration::from_secs(120);

/// `port` に接続できるようになるまで待つ。
pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    wait_until(timeout, || {
        connect_local(port, Duration::from_millis(200)).is_ok()
    })
}

/// 条件が真になるまで 100ms 間隔で待つ。
pub fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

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

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 平文 HTTP/1.1 の GET（`Connection: close`）。
pub fn http1_get(port: u16, path: &str) -> std::io::Result<HttpResponse> {
    http1_request(port, "GET", path, &[], b"")
}

/// 平文 HTTP/1.1 の任意リクエスト（`Connection: close`、本文は Content-Length 付き）。
pub fn http1_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<HttpResponse> {
    let mut s = connect_local(port, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        method,
        path,
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())?;
    s.write_all(body)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    parse_http1_response(&raw)
}

/// HTTP/1.1 応答（Content-Length / chunked / close 区切り）を解析する。
pub fn parse_http1_response(raw: &[u8]) -> std::io::Result<HttpResponse> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("no header terminator"))?;
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| bad("non-utf8 head"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| bad("empty"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    let rest = &raw[head_end + 4..];
    let chunked = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        decode_chunked(rest).ok_or_else(|| bad("bad chunked body"))?
    } else if let Some(cl) = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
    {
        rest[..cl.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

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

/// TLS ハンドシェイクしてサーバ証明書（DER の先頭 1 枚）を返す（検証しない）。
/// 使うのは unix 専用の試験（シンボリックリンクの付け替え）だけ。
#[cfg(unix)]
pub fn tls_peer_cert(port: u16, sni: &str) -> std::io::Result<Vec<u8>> {
    use std::sync::Arc;
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(sni.to_string())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut sock = connect_local(port, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut sock)?;
    }
    conn.peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref().to_vec())
        .ok_or_else(|| std::io::Error::other("no peer certificate"))
}

/// 証明書を検証しない（自己署名の試験用）
#[derive(Debug)]
pub struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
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
    }
}

/// TLS で ALPN に `alpn` を出してハンドシェイクし、HTTP/1.1 の GET（`Connection: close`）を送る（F-260）。
/// (ネゴシエートした ALPN, 応答)。ALPN で h2 が選ばれたら HTTP/1.1 は送らず応答は `None`。
pub fn tls_alpn_get(
    port: u16,
    alpn: &[&[u8]],
    path: &str,
) -> std::io::Result<(Option<Vec<u8>>, Option<HttpResponse>)> {
    use std::sync::Arc;
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let name = rustls::pki_types::ServerName::try_from("localhost".to_string())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let sock = connect_local(port, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    let negotiated = tls.conn.alpn_protocol().map(|p| p.to_vec());
    if negotiated.as_deref() == Some(b"h2") {
        return Ok((negotiated, None));
    }
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    // close_notify なしで閉じられても読めた分で解析する
    let _ = tls.read_to_end(&mut raw);
    Ok((negotiated, Some(parse_http1_response(&raw)?)))
}

/// HTTP/3 で GET してステータスを返す（quinn + h3、証明書は検証しない。F-260）。
#[cfg(feature = "http3")]
pub fn h3_get_status(port: u16, path: &str) -> Result<u16, String> {
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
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
                .map_err(|e| e.to_string())?;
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
            Ok::<u16, String>(resp.status().as_u16())
        };
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(|_| "HTTP/3 request timed out".to_string())?
    })
}

/// h2c（prior knowledge）で GET し、(status, body) を返す（h2 クレート + tokio のテスト専用クライアント）。
pub fn h2c_get(port: u16, path: &str) -> (u16, Vec<u8>) {
    let (status, _, body) = h2c_get_with_headers(port, path);
    (status, body)
}

/// h2c で `body_len` バイトの本文を POST して応答のステータスを返す（`timeout` を過ぎたら None）。
/// 本文は相手の流量制御ウィンドウに従って送る（ウィンドウが補充されなければ止まる）。
pub fn h2c_post(port: u16, path: &str, body_len: usize, timeout: Duration) -> Option<u16> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let run = async {
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let (mut client, conn) = h2::client::handshake(tcp).await.expect("h2c handshake");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = http::Request::builder()
                .method("POST")
                .uri(format!("http://localhost:{}{}", port, path))
                .body(())
                .unwrap();
            let (resp, mut send) = client.send_request(req, false).expect("send");
            let resp = tokio::spawn(resp);
            let chunk = bytes::Bytes::from(vec![b'x'; 16 * 1024]);
            let mut left = body_len;
            while left > 0 {
                send.reserve_capacity(left.min(chunk.len()));
                let cap = match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                    Some(Ok(n)) => n,
                    // 応答が先に来てストリームが閉じた
                    _ => break,
                };
                let n = cap.min(left);
                if send.send_data(chunk.slice(..n), n == left).is_err() {
                    break;
                }
                left -= n;
            }
            let resp = resp.await.expect("join").expect("response");
            resp.status().as_u16()
        };
        tokio::time::timeout(timeout, run).await.ok()
    })
}

/// `h2c_get` の応答ヘッダ付き版。(status, ヘッダ（名前は小文字）, body)。
pub fn h2c_get_with_headers(port: u16, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let (mut client, conn) = h2::client::handshake(tcp).await.expect("h2c handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .method("GET")
            .uri(format!("http://localhost:{}{}", port, path))
            .body(())
            .unwrap();
        let (resp, _) = client.send_request(req, true).expect("send");
        let resp = resp.await.expect("response");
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
            let chunk = chunk.expect("data");
            let _ = body.flow_control().release_capacity(chunk.len());
            out.extend_from_slice(&chunk);
        }
        (status, headers, out)
    })
}
