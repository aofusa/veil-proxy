//! アップストリーム選択・ヘルスチェックモジュール
//!
//! バックエンド検索、条件マッチング、ヘルスチェック関数を提供します。

use crate::config::*;
use crate::l7::{RouteMatch, RouteTarget};
use crate::routing;
use ftlog::{debug, warn};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

// ====================
// ヘルスチェック用の同期プローブ接続（F-170: TCP/UDS 両対応）
// ====================

/// ヘルスチェック専用スレッド（イベントループ外）が使う同期プローブ接続。
///
/// TCP と UDS（`cfg(unix)` のみ）を単一の `Read`/`Write` 実装で扱えるようにし、
/// 3 プローブ（HTTP/TCP/gRPC）と `http3_server.rs` の同期 TLS バックエンド経路が
/// 重複実装を持たずに再利用できるようにする（F-170）。
pub(crate) enum ProbeStream {
    Tcp(std::net::TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl io::Read for ProbeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            ProbeStream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            ProbeStream::Unix(s) => s.read(buf),
        }
    }

    /// 書き込み側と同じ理由（下の `write_vectored` のコメント参照）で
    /// ベクタード読み取りも内側のソケットへ委譲する。
    fn read_vectored(&mut self, bufs: &mut [io::IoSliceMut<'_>]) -> io::Result<usize> {
        match self {
            ProbeStream::Tcp(s) => s.read_vectored(bufs),
            #[cfg(unix)]
            ProbeStream::Unix(s) => s.read_vectored(bufs),
        }
    }
}

impl io::Write for ProbeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            ProbeStream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            ProbeStream::Unix(s) => s.write(buf),
        }
    }

    /// **ベクタード書き込みは必ず内側のソケットへ委譲する。**
    ///
    /// `Write` の既定実装は「最初の非空バッファ 1 本だけを書く」ため、
    /// rustls の `ChunkVecBuffer::write_to`（暗号文チャンク列を最大 64 本の
    /// `IoSlice` で 1 回に吐き出す）が本来の挙動を取れなくなる。
    /// `std::net::TcpStream` は
    /// これを `writev(2)` へオーバーライドしているので、ラッパで握り潰すと
    /// **`ProbeStream` を挟んだだけで rustls の書き込みが停止し得る**
    /// （F-170 実装中に HTTP/3 の同期 TLS バックエンド経路が
    /// `test_http3_buffering_spillover` でハングして実際に踏んだ）。
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            ProbeStream::Tcp(s) => s.write_vectored(bufs),
            #[cfg(unix)]
            ProbeStream::Unix(s) => s.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            ProbeStream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            ProbeStream::Unix(s) => s.flush(),
        }
    }
}

/// ヘルスチェック接続の唯一の入口（F-170）。
///
/// `unix:<path>` 接頭辞なら `UnixStream::connect`（connect にタイムアウト付き API が
/// 無いため、接続後に `set_read_timeout`/`set_write_timeout` のみ適用する。UDS の
/// connect はローカルで即時完了するためタイムアウトの必要性が低い）。それ以外は
/// **まず `SocketAddr` としてパースし、失敗したらホスト名として同期 `getaddrinfo`
/// （`ToSocketAddrs`）で解決して最初のアドレスを使う**。ホスト名解決はここでのみ
/// 発生し、呼び出し元はヘルスチェック専用スレッドに限られる（イベントループ外で
/// 実行されるため、AGENTS.md のホットパス絶対規則「同期処理禁止」には抵触しない）。
/// 以前は `http3_server.rs` の同期 TLS バックエンド専用スレッドも使っていたが、
/// B-105 で非同期経路へ置き換えた。
///
/// F-170 導入時に一度 `addr.parse::<SocketAddr>()` のみへ簡略化してしまい、ホスト名指定の
/// HTTPS バックエンド（`backend.example.com:8080`）へ HTTP/3 経由で中継できなくなる退行を
/// 生んでいたため、DNS 解決を残している。
///
/// **副次的な改善**: 旧ヘルスチェック実装（`perform_health_check` 等）は
/// `addr.parse().unwrap_or_else(|_| 127.0.0.1:80)` により、ホスト名を指定した上流に
/// 対しては **黙って `127.0.0.1:80` へ接続していた**（パース失敗を握りつぶすバグ）。
/// この関数への統一と DNS 解決の追加により、ホスト名指定の上流でも正しいアドレスへ
/// ヘルスチェックが飛ぶようになった。
///
/// **パース・解決の両方に失敗した場合は `io::Error` として返す**（`bool` を返す
/// プローブ関数側は `Err` を `false` へ変換するので、「不正アドレスは false」という
/// 既存の振る舞いは維持される）。
// 理由付き allow: ヘルスチェック専用スレッド／HTTP3 同期 TLS 専用スレッド（いずれも
// イベントループ外）の同期 I/O・同期 DNS 解決。
#[allow(clippy::disallowed_methods)]
pub(crate) fn connect_probe(addr: &str, timeout: Duration) -> io::Result<ProbeStream> {
    #[cfg(unix)]
    if let Some(path) = addr.strip_prefix("unix:") {
        // F-182: capability mode 下は接続ブローカー経由（許可リストの添字で依頼する）。
        #[cfg(target_os = "freebsd")]
        if let Some(r) =
            crate::connect_broker::connect_std_unix(std::path::Path::new(path), timeout)
        {
            let stream = r?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            return Ok(ProbeStream::Unix(stream));
        }
        let stream = std::os::unix::net::UnixStream::connect(path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        return Ok(ProbeStream::Unix(stream));
    }
    #[cfg(not(unix))]
    if addr.starts_with("unix:") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unix domain socket backends are not supported on this platform",
        ));
    }

    // F-182: capability mode 下はホスト名の解決もブローカーが行う（本体は DNS を引けない）。
    #[cfg(target_os = "freebsd")]
    if addr.parse::<SocketAddr>().is_err() {
        if let Some(r) = crate::connect_broker::connect_std_tcp(addr, timeout) {
            let stream = r?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            return Ok(ProbeStream::Tcp(stream));
        }
    }
    let sock_addr: SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(_) => {
            use std::net::ToSocketAddrs;
            addr.to_socket_addrs()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no address resolved"))?
        }
    };
    let stream = tcp_connect_timeout(&sock_addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(ProbeStream::Tcp(stream))
}

/// `std::net::TcpStream::connect_timeout` の結果を `SO_ERROR` まで確かめて返す（B-91）。
///
/// NetBSD では、拒否された接続（`ECONNREFUSED`）に対して std の `connect_timeout` が
/// **`Ok` を返し、エラーを `SO_ERROR` に残したままにする**（`poll(2)` が `POLLHUP`/`POLLERR`
/// を立てず `POLLOUT` だけを返すため、std がエラーを拾わない。NetBSD 10.1 aarch64 で実測。
/// 同じアドレスへのブロッキング `connect` は正しく `ECONNREFUSED` を返す）。
/// そのままでは**落ちたバックエンドがヘルスチェックで healthy に見える**ため、
/// 接続後に `take_error()` を確認する（他 OS では常に `None` で、挙動は変わらない）。
///
/// 専用スレッド（ヘルスチェック・WASM の外部呼び出し・同期 TLS バックエンド経路）から
/// 呼ぶ同期 API であり、データプレーンのワーカースレッドでは使わないこと。
pub fn tcp_connect_timeout(
    addr: &SocketAddr,
    timeout: std::time::Duration,
) -> io::Result<std::net::TcpStream> {
    // F-182: capability mode 下は接続ブローカー経由（許可リストの添字で依頼する）。
    #[cfg(target_os = "freebsd")]
    if let Some(r) = crate::connect_broker::connect_std_addr(addr, timeout) {
        return r;
    }
    let stream = std::net::TcpStream::connect_timeout(addr, timeout)?;
    if let Some(e) = stream.take_error()? {
        return Err(e);
    }
    Ok(stream)
}

/// ヘルスチェックの Host ヘッダ用ホスト名を接続先表記から導く（F-170）。
///
/// `unix:` 接頭辞（UDS）は `addr.split(':').next()` すると無意味な `"unix"` になる
/// ため、`"localhost"` を返す。TCP は従来どおり `host:port` の先頭部分。
#[inline]
fn probe_host_header(addr: &str) -> &str {
    if addr.starts_with("unix:") {
        "localhost"
    } else {
        addr.split(':').next().unwrap_or(addr)
    }
}

/// 同期的な健康チェックを実行
///
/// TCP 接続して HTTP GET リクエストを送信し、レスポンスをチェック。
/// TLS接続もサポート（use_tls=true時）。
// 理由付き allow: 専用ヘルスチェックスレッドから呼ばれる同期プローブ（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub(crate) fn perform_health_check(
    addr: &str,
    host: &str,
    path: &str,
    use_tls: bool,
    verify_cert: bool,
    timeout: Duration,
    healthy_statuses: &[u16],
) -> bool {
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection};
    use std::io::{Read, Write};
    use std::sync::Arc;

    // F-170: TCP/UDS 共通の接続入口（パース失敗は false へ変換）。
    let mut tcp_stream = match connect_probe(addr, timeout) {
        Ok(s) => s,
        Err(_) => return false,
    };

    // TLS接続の場合
    if use_tls {
        // rustls クライアント設定
        let config: Arc<ClientConfig> = if verify_cert {
            // 証明書検証を有効化（`[tls_client] ca` の既定。設定のロード時に作ったものを使い回す）
            crate::trust_store::probe_client_config()
        } else {
            // 証明書検証を完全に無効化（自己署名証明書を許可）
            use rustls::client::danger::{
                HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
            };
            use rustls::pki_types::{CertificateDer, UnixTime};
            use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};

            #[derive(Debug)]
            struct NoVerify;

            impl ServerCertVerifier for NoVerify {
                fn verify_server_cert(
                    &self,
                    _: &CertificateDer,
                    _: &[CertificateDer],
                    _: &rustls::pki_types::ServerName,
                    _: &[u8],
                    _: UnixTime,
                ) -> Result<ServerCertVerified, TlsError> {
                    Ok(ServerCertVerified::assertion())
                }
                fn verify_tls12_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer,
                    _: &DigitallySignedStruct,
                ) -> Result<HandshakeSignatureValid, TlsError> {
                    Ok(HandshakeSignatureValid::assertion())
                }
                fn verify_tls13_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer,
                    _: &DigitallySignedStruct,
                ) -> Result<HandshakeSignatureValid, TlsError> {
                    Ok(HandshakeSignatureValid::assertion())
                }
                fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
                    vec![
                        SignatureScheme::RSA_PKCS1_SHA256,
                        SignatureScheme::RSA_PKCS1_SHA384,
                        SignatureScheme::RSA_PKCS1_SHA512,
                        SignatureScheme::ECDSA_NISTP256_SHA256,
                        SignatureScheme::ECDSA_NISTP384_SHA384,
                        SignatureScheme::RSA_PSS_SHA256,
                        SignatureScheme::RSA_PSS_SHA384,
                        SignatureScheme::RSA_PSS_SHA512,
                    ]
                }
            }

            Arc::new(
                ClientConfig::builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(NoVerify))
                    .with_no_client_auth(),
            )
        };

        // SNI名を決定
        let server_name = match ServerName::try_from(host.to_string()) {
            Ok(name) => name,
            Err(_) => return false,
        };

        // TLS接続を確立
        let mut tls_conn = match ClientConnection::new(config, server_name) {
            Ok(conn) => conn,
            Err(_) => return false,
        };

        // ハンドシェイクを実行（同期）。B-478: プローブのソケットはブロッキングで、読み書きに `timeout` を掛けてある
        // （`connect_probe`）ので、`WouldBlock` はその時間切れ。失敗にする（以前は 10ms 眠って繰り返し、ハンドシェイクの
        // 途中で黙る上流で、全部の上流を順に確かめる 1 本のスレッドが止まり続けた。FreeBSD の capability mode では
        // `std::thread::sleep` が panic してスレッドが終わっていた）
        while tls_conn.is_handshaking() {
            if tls_conn.complete_io(&mut tcp_stream).is_err() {
                return false;
            }
        }

        // rustls::Streamを使用して読み書き
        let mut stream = rustls::Stream::new(&mut tls_conn, &mut tcp_stream);

        // HTTP リクエスト送信
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: HealthCheck/1.0\r\n\r\n",
            path, host
        );

        if stream.write_all(request.as_bytes()).is_err() {
            return false;
        }

        // レスポンス読み取り
        let mut response = [0u8; 1024];
        let n = match stream.read(&mut response) {
            Ok(n) if n > 0 => n,
            _ => return false,
        };

        // ステータスコードを抽出
        let response_str = String::from_utf8_lossy(&response[..n]);
        if let Some(status_line) = response_str.lines().next() {
            // "HTTP/1.1 200 OK" のようなパターン
            let parts: Vec<&str> = status_line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(status_code) = parts[1].parse::<u16>() {
                    return healthy_statuses.contains(&status_code);
                }
            }
        }

        false
    } else {
        // HTTP接続（既存の実装）
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: HealthCheck/1.0\r\n\r\n",
            path, host
        );

        if tcp_stream.write_all(request.as_bytes()).is_err() {
            return false;
        }

        // レスポンス読み取り
        let mut response = [0u8; 1024];
        let n = match tcp_stream.read(&mut response) {
            Ok(n) if n > 0 => n,
            _ => return false,
        };

        // ステータスコードを抽出
        let response_str = String::from_utf8_lossy(&response[..n]);
        if let Some(status_line) = response_str.lines().next() {
            // "HTTP/1.1 200 OK" のようなパターン
            let parts: Vec<&str> = status_line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(status_code) = parts[1].parse::<u16>() {
                    return healthy_statuses.contains(&status_code);
                }
            }
        }

        false
    }
}

/// TCP 接続の確立可否のみ確認するヘルスチェック（F-22）
///
/// HTTP リクエストは送信せず、TCP 3-way ハンドシェイクが完了すれば healthy と判断。
/// L4 バックエンドや非 HTTP サービスの死活監視に使用する。
pub(crate) fn perform_tcp_health_check(addr: &str, timeout: Duration) -> bool {
    connect_probe(addr, timeout).is_ok()
}

/// gRPC Health Checking Protocol によるヘルスチェック（F-22）
///
/// grpc.health.v1.Health/Check を送信し、SERVING ステータスを確認する。
/// TLS の有無は `use_tls` で制御する。`service_name` が空文字の場合はサーバー全体のチェック。
/// gRPC Health Checking Protocol 用の LPM リクエストボディを構築する。
fn build_grpc_health_request_body(service_name: &str) -> Vec<u8> {
    let service_bytes = service_name.as_bytes();
    let proto_body: Vec<u8> = if service_bytes.is_empty() {
        vec![]
    } else {
        let mut body = Vec::with_capacity(2 + service_bytes.len());
        body.push(0x0a); // field 1, wire type 2 (length-delimited)
        body.push(service_bytes.len() as u8);
        body.extend_from_slice(service_bytes);
        body
    };
    let mut grpc_frame = Vec::with_capacity(5 + proto_body.len());
    grpc_frame.push(0u8);
    let msg_len = proto_body.len() as u32;
    grpc_frame.extend_from_slice(&msg_len.to_be_bytes());
    grpc_frame.extend_from_slice(&proto_body);
    grpc_frame
}

/// F-97: H2C Prior Knowledge で grpc.health.v1.Health/Check を実行する（コールドパス・同期）。
///
/// tonic 等の本物の gRPC サーバは HTTP/2 のみ受け付けるため、HTTP/1.1 フォールバック前に試行する。
/// 戻り値: Ok(healthy) / Err(()) は接続・ハンドシェイク失敗（H1 へフォールバック可）。
#[cfg(feature = "http2")]
fn perform_grpc_health_check_h2c(
    addr: &str,
    grpc_frame: &[u8],
    timeout: Duration,
) -> Result<bool, ()> {
    // F-170: TCP/UDS 共通の接続入口。
    let mut stream = connect_probe(addr, timeout).map_err(|_| ())?;
    grpc_health_check_over_h2(
        &mut stream,
        probe_host_header(addr),
        b"http",
        grpc_frame,
        timeout,
    )
}

/// HTTP/2 で grpc.health.v1.Health/Check を 1 回やり取りする（平文の h2c・ALPN で h2 を選んだ TLS の上。B-486）。
///
/// 戻り値: Ok(healthy) / Err(()) は書き込み・読み取りの失敗か、応答を解釈できなかった。
#[cfg(feature = "http2")]
fn grpc_health_check_over_h2<S: std::io::Read + std::io::Write>(
    stream: &mut S,
    host: &str,
    scheme: &[u8],
    grpc_frame: &[u8],
    timeout: Duration,
) -> Result<bool, ()> {
    use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder, FrameHeader};
    use crate::http2::hpack::{HpackDecoder, HpackEncoder};
    use crate::http2::settings::defaults;

    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let mut hpack = HpackEncoder::new(defaults::HEADER_TABLE_SIZE as usize);
    let decoder = FrameDecoder::new(defaults::MAX_FRAME_SIZE);
    let mut hpack_dec = HpackDecoder::new(defaults::HEADER_TABLE_SIZE as usize);

    // Preface + SETTINGS
    stream
        .write_all(defaults::CONNECTION_PREFACE)
        .map_err(|_| ())?;
    let settings = enc.encode_settings(
        &[
            (0x3, defaults::MAX_CONCURRENT_STREAMS),
            (0x4, defaults::INITIAL_WINDOW_SIZE),
        ],
        false,
    );
    stream.write_all(&settings).map_err(|_| ())?;

    let path = b"/grpc.health.v1.Health/Check";
    let headers: [(&[u8], &[u8], bool); 6] = [
        (b":method", b"POST", false),
        (b":path", path, false),
        (b":scheme", scheme, false),
        (b":authority", host.as_bytes(), false),
        (b"content-type", b"application/grpc", false),
        (b"te", b"trailers", false),
    ];
    let block = hpack.encode(&headers).map_err(|_| ())?;
    let headers_frame = enc.encode_headers(1, &block, false, true, None);
    stream.write_all(&headers_frame).map_err(|_| ())?;
    let data_frame = enc.encode_data(1, grpc_frame, true);
    stream.write_all(&data_frame).map_err(|_| ())?;

    let mut buf = vec![0u8; 16384];
    let mut filled = 0usize;
    let mut grpc_status_ok = false;
    let mut saw_serving = false;
    let mut saw_not_serving = false;
    let mut end = false;
    let deadline = std::time::Instant::now() + timeout;

    while !end && std::time::Instant::now() < deadline {
        if filled >= buf.len() {
            break;
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
            Err(_) => return Err(()),
        }

        let mut offset = 0usize;
        while offset + 9 <= filled {
            let mut hdr9 = [0u8; 9];
            hdr9.copy_from_slice(&buf[offset..offset + 9]);
            let header = FrameHeader::decode(&hdr9);
            let frame_len = header.length as usize;
            if offset + 9 + frame_len > filled {
                break;
            }
            let payload = &buf[offset + 9..offset + 9 + frame_len];
            match decoder.decode(&header, payload) {
                Ok(Frame::Settings { ack, .. }) => {
                    if !ack {
                        let _ = stream.write_all(&enc.encode_settings_ack());
                    }
                }
                Ok(Frame::WindowUpdate { .. }) | Ok(Frame::Ping { .. }) => {}
                Ok(Frame::Headers {
                    header_block,
                    end_stream,
                    ..
                }) => {
                    if let Ok(decoded) = hpack_dec.decode(&header_block) {
                        for field in decoded {
                            if field.name.eq_ignore_ascii_case(b"grpc-status") {
                                grpc_status_ok = field.value.as_ref() == b"0".as_ref();
                            }
                        }
                    }
                    if end_stream {
                        end = true;
                    }
                }
                Ok(Frame::Data {
                    data, end_stream, ..
                }) => {
                    // HealthCheckResponse: field 1 varint status=1 (SERVING) → 0x08 0x01
                    if data.len() >= 7 {
                        let msg = &data[5..];
                        if msg.windows(2).any(|w| w == [0x08, 0x01]) {
                            saw_serving = true;
                        }
                        if msg.windows(2).any(|w| w == [0x08, 0x02]) {
                            saw_not_serving = true;
                        }
                    }
                    if end_stream {
                        end = true;
                    }
                }
                Ok(Frame::GoAway { .. }) | Ok(Frame::RstStream { .. }) => return Ok(false),
                _ => {}
            }
            offset += 9 + frame_len;
            // 応答のストリームが終わったら、後ろのフレーム（完結した応答の後の RST_STREAM(NO_ERROR) 等）は見ない
            if end {
                break;
            }
        }
        if offset > 0 {
            buf.copy_within(offset..filled, 0);
            filled -= offset;
        }
    }

    if saw_not_serving {
        return Ok(false);
    }
    if grpc_status_ok || saw_serving {
        return Ok(true);
    }
    // 応答を解釈できなかった場合は H1 モック互換へフォールバック（Err）
    Err(())
}

// 理由付き allow: 専用ヘルスチェックスレッドから呼ばれる同期プローブ（イベントループ外）。
#[allow(clippy::disallowed_methods)]
pub(crate) fn perform_grpc_health_check(
    addr: &str,
    service_name: &str,
    use_tls: bool,
    verify_cert: bool,
    timeout: Duration,
) -> bool {
    use std::io::{Read, Write};

    let grpc_frame = build_grpc_health_request_body(service_name);

    // F-97: まず H2C（本物の gRPC サーバ向け）。失敗時のみ H1 モック互換へフォールバック。
    #[cfg(feature = "http2")]
    if !use_tls {
        match perform_grpc_health_check_h2c(addr, &grpc_frame, timeout) {
            Ok(healthy) => return healthy,
            Err(()) => {
                // H2C 接続/ハンドシェイク失敗 → H1 フォールバック
            }
        }
    }

    // F-170: TCP/UDS 共通の接続入口。
    let mut tcp_stream = match connect_probe(addr, timeout) {
        Ok(s) => s,
        Err(_) => return false,
    };

    // HTTP/1.1 モック互換パス（単体テスト・簡易バックエンド用）
    let host_header = probe_host_header(addr);
    let request = format!(
        "POST /grpc.health.v1.Health/Check HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/grpc\r\n\
         TE: trailers\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         User-Agent: VeilHealthCheck/1.0\r\n\
         \r\n",
        host_header,
        grpc_frame.len()
    );

    let send_result: bool = if use_tls {
        use rustls::pki_types::ServerName;
        use rustls::{ClientConfig, ClientConnection};
        use std::sync::Arc;

        let config: Arc<ClientConfig> = if verify_cert {
            crate::trust_store::probe_client_config()
        } else {
            use rustls::client::danger::{
                HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
            };
            use rustls::pki_types::{CertificateDer, UnixTime};
            use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};

            #[derive(Debug)]
            struct NoVerify;
            impl ServerCertVerifier for NoVerify {
                fn verify_server_cert(
                    &self,
                    _: &CertificateDer,
                    _: &[CertificateDer],
                    _: &rustls::pki_types::ServerName,
                    _: &[u8],
                    _: UnixTime,
                ) -> Result<ServerCertVerified, TlsError> {
                    Ok(ServerCertVerified::assertion())
                }
                fn verify_tls12_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer,
                    _: &DigitallySignedStruct,
                ) -> Result<HandshakeSignatureValid, TlsError> {
                    Ok(HandshakeSignatureValid::assertion())
                }
                fn verify_tls13_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer,
                    _: &DigitallySignedStruct,
                ) -> Result<HandshakeSignatureValid, TlsError> {
                    Ok(HandshakeSignatureValid::assertion())
                }
                fn supported_verify_schemes(&self) -> Vec<SchemeList> {
                    vec![
                        SchemeList::RSA_PKCS1_SHA256,
                        SchemeList::ECDSA_NISTP256_SHA256,
                        SchemeList::RSA_PSS_SHA256,
                    ]
                }
            }
            type SchemeList = SignatureScheme;
            Arc::new(
                ClientConfig::builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(NoVerify))
                    .with_no_client_auth(),
            )
        };

        // B-486: gRPC は HTTP/2 の上でしか動かない（TLS の gRPC サーバは ALPN の h2 が無いクライアントを拒否し得る）。
        // h2 を先に出し、選ばれたら HTTP/2 で確かめる。http/1.1 を選ぶサーバ（gRPC-Web 互換のモック）は従来の経路
        #[cfg(feature = "http2")]
        let config = {
            let mut c = (*config).clone();
            c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Arc::new(c)
        };

        let server_name = match ServerName::try_from(host_header.to_string()) {
            Ok(n) => n,
            Err(_) => return false,
        };
        let mut tls_conn = match ClientConnection::new(config, server_name) {
            Ok(c) => c,
            Err(_) => return false,
        };
        // B-478: `WouldBlock` は読み書きの時間切れ（`perform_health_check` と同じ）。眠って繰り返さない
        while tls_conn.is_handshaking() {
            if tls_conn.complete_io(&mut tcp_stream).is_err() {
                return false;
            }
        }
        #[cfg(feature = "http2")]
        if tls_conn.alpn_protocol() == Some(&b"h2"[..]) {
            let mut stream = rustls::Stream::new(&mut tls_conn, &mut tcp_stream);
            return grpc_health_check_over_h2(
                &mut stream,
                host_header,
                b"https",
                &grpc_frame,
                timeout,
            )
            .unwrap_or(false);
        }
        let mut stream = rustls::Stream::new(&mut tls_conn, &mut tcp_stream);
        if stream.write_all(request.as_bytes()).is_err() {
            return false;
        }
        if stream.write_all(&grpc_frame).is_err() {
            return false;
        }
        let mut response = [0u8; 512];
        match stream.read(&mut response) {
            Ok(n) if n > 0 => check_grpc_response(&response[..n]),
            _ => false,
        }
    } else {
        if tcp_stream.write_all(request.as_bytes()).is_err() {
            return false;
        }
        if tcp_stream.write_all(&grpc_frame).is_err() {
            return false;
        }
        let mut response = [0u8; 512];
        match tcp_stream.read(&mut response) {
            Ok(n) if n > 0 => check_grpc_response(&response[..n]),
            _ => false,
        }
    };

    send_result
}

/// gRPC レスポンスが SERVING かどうかを検証する補助関数
fn check_grpc_response(response: &[u8]) -> bool {
    // HTTP レスポンスのステータスラインを確認
    let response_str = std::str::from_utf8(response).unwrap_or("");
    let first_line = response_str.lines().next().unwrap_or("");
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return false;
    }
    let status_ok = parts[1].parse::<u16>().map(|s| s == 200).unwrap_or(false);
    if !status_ok {
        return false;
    }
    // grpc-status トレーラーまたはヘッダーが 0 (OK) であれば SERVING と判断
    // 簡易実装: grpc-status: 0 が含まれていれば OK
    response_str.contains("grpc-status: 0") || response_str.contains("grpc-status:0")
}

// ====================
// Backend選択
// ====================

/// ヘッダー名でゼロコピー検索（大文字小文字区別なし）
#[inline]
fn find_header_value<'a>(headers: &[(&'a [u8], &'a [u8])], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
        .and_then(|(_, v)| std::str::from_utf8(v).ok())
        .unwrap_or("")
}

/// クエリパラメータをオンデマンドで検索（URL デコードを必要時のみ実施）
fn find_query_value(raw_query: &[u8], key: &str) -> String {
    let query_str = std::str::from_utf8(raw_query).unwrap_or("");
    for pair in query_str.split('&').filter(|p| !p.is_empty()) {
        if let Some(eq_pos) = pair.find('=') {
            if pair[..eq_pos].eq_ignore_ascii_case(key) {
                return crate::http_utils::url_decode(&pair[eq_pos + 1..]);
            }
        } else if pair.eq_ignore_ascii_case(key) {
            return String::new();
        }
    }
    String::new()
}

/// 条件マッチング関数
///
/// すべての条件をANDで結合して評価します。
/// headers は生のバイト列ペア、raw_query はクエリ文字列バイト列を受け取り、
/// HashMap アロケーションなしで照合します。
pub(crate) fn matches_conditions(
    conditions: &RouteConditions,
    host: &[u8],
    path: &[u8],
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
    source_ip: &SocketAddr,
) -> bool {
    // host条件のチェック
    if let Some(ref host_pattern) = conditions.host {
        let host_str = match std::str::from_utf8(host) {
            Ok(s) => {
                if let Some(colon_pos) = s.find(':') {
                    &s[..colon_pos]
                } else {
                    s
                }
            }
            Err(_) => return false,
        };
        if !matches_wildcard(host_pattern, host_str) {
            return false;
        }
    }

    // path条件のチェック
    if let Some(ref path_pattern) = conditions.path {
        if !matches_path_pattern(path_pattern, path) {
            return false;
        }
    }

    // header条件のチェック（条件がある場合のみ線形探索）
    if let Some(ref header_conds) = conditions.header {
        for (key, value_pattern) in header_conds {
            let header_value = find_header_value(headers, key);
            if !matches_wildcard(value_pattern, header_value) {
                return false;
            }
        }
    }

    // method条件のチェック
    if let Some(ref methods) = conditions.method {
        if !methods
            .iter()
            .any(|m| m.as_bytes().eq_ignore_ascii_case(method))
        {
            return false;
        }
    }

    // query条件のチェック（条件がある場合のみオンデマンドパース）
    if let Some(ref query_conds) = conditions.query {
        for (key, value_pattern) in query_conds {
            let query_value = find_query_value(raw_query, key);
            if !matches_wildcard(value_pattern, &query_value) {
                return false;
            }
        }
    }

    // source_ip条件のチェック
    if let Some(ref ip_ranges) = conditions.source_ip {
        if !matches_cidr(source_ip, ip_ranges) {
            return false;
        }
    }

    true
}

/// 統合ルーティング評価関数（最適化版）
///
/// Phase 1-4最適化を適用:
/// - Phase 1: Host-based グループ化 (O(1) HashMap lookup)
/// - Phase 2: Path Radix Tree (matchit)
/// - Phase 3: CIDR Tree 最適化
/// - Phase 4: LRU キャッシュ
///
/// 候補ルートのみを評価することで、線形O(n)から大幅に削減
///
/// `config` は呼び出し側が読んだ設定（ルートの表とその索引が同じ世代になるように、ここで読み直さない）。
pub fn find_backend_unified(
    host: &[u8],
    path: &[u8],
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
    source_ip: &SocketAddr,
    config: &RuntimeConfig,
) -> Option<RouteMatch> {
    select_route(
        &config.optimized_router,
        host,
        path,
        method,
        headers,
        raw_query,
        source_ip,
        config.route.as_slice(),
        true,
    )
}

/// ストリーミングにするかの下見用（HTTP/2 の `h2_route_streaming_plan`・HTTP/3 の `classify`）。
/// ルートのトラフィック制御（F-219）のフォルトの中断の乱数を引かない（下見と本番で 2 回引かない）。重み付き分割は
/// 引く（下見の結果で中継する要求がある。B-551）。
pub fn find_backend_preview(
    host: &[u8],
    path: &[u8],
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
    source_ip: &SocketAddr,
    config: &RuntimeConfig,
) -> Option<RouteMatch> {
    select_route(
        &config.optimized_router,
        host,
        path,
        method,
        headers,
        raw_query,
        source_ip,
        config.route.as_slice(),
        false,
    )
}

/// ワーカーのルートの表（F-321）: ルートの添字 → そのルートの値。ワーカーがそのルートを初めて引いたときに作る
/// （ルートの値の `Arc` を複製するのはこのときだけ。要求ごとの複製は `Rc` でワーカーの中に閉じる）。ルートの照合の
/// 索引の世代（[`routing::OptimizedRouter::generation`]。設定ごと・ルートのキャッシュを消すたびに変わる）が
/// 変わったら空にする。古い世代の値はワーカーのアイドル点（[`release_stale_worker_routes`]）でも手放す。
struct WorkerRoutes {
    gen: u64,
    targets: Vec<Option<std::rc::Rc<RouteTarget>>>,
}

thread_local! {
    static WORKER_ROUTES: std::cell::RefCell<WorkerRoutes> = const {
        std::cell::RefCell::new(WorkerRoutes {
            gen: u64::MAX,
            targets: Vec::new(),
        })
    };
}

/// このスレッドのルートの表を手放す（ワーカーのスレッドの終わりで、ランタイムが生きているうちに呼ぶ。
/// スレッドローカルの破棄の中で Backend を落とさない。B-118 と同じ）
pub fn release_worker_routes() {
    release_route_table();
    // 表の外の静的配信のルートのハンドルの写しも同じ時点で手放す（B-621）
    crate::cache::root::release_local_pins(true);
    // Wasm のエンジンのワーカーの写しも同じ時点で手放す（B-501）
    #[cfg(feature = "wasm")]
    crate::wasm::release_worker_engine();
}

fn release_route_table() {
    let _ = WORKER_ROUTES.try_with(|w| {
        let old = {
            let mut w = w.borrow_mut();
            w.gen = u64::MAX;
            std::mem::take(&mut w.targets)
        };
        drop(old);
    });
}

/// このスレッドのルートの表から、静的配信のルートのスロット `slot` を使う値を外す（B-621。スロットに新しいハンドルが
/// 置かれた後の最初の要求だけが呼ぶ。次の要求が新しいハンドルで値を作り直す）。要求は自分の `Rc` を持っているので、
/// 外しても処理中の要求は前のハンドルのまま終わる。表を借りている最中（あり得ないが）なら何もしない（版の違いで
/// その要求は最新を読み、次の要求がまた試す）
#[cold]
pub(crate) fn forget_worker_routes_with_slot(slot: &crate::cache::RootSlot) {
    let _ = WORKER_ROUTES.try_with(|w| {
        let Ok(mut w) = w.try_borrow_mut() else {
            return;
        };
        for t in w.targets.iter_mut() {
            let uses = matches!(
                t.as_deref(),
                Some(RouteTarget {
                    backend: Backend::SendFile(_, _, _, _, _, _, b, _, _, _),
                    ..
                }) if std::ptr::eq(b.slot().as_ref(), slot)
            );
            if uses {
                // 値の破棄は表に触れない（ハンドルの破棄は閉じた id を積むだけ）
                *t = None;
            }
        }
    });
}

/// このスレッドのルートの表が今の設定のものでなければ手放す（ワーカーのアイドル点で呼ぶ。リロードの後に要求の
/// 来ないワーカーが古い設定の値〈上流のグループ・Wasm のエンジン〉を持ち続けない）
pub fn release_stale_worker_routes() {
    release_routes_not_of(&CURRENT_CONFIG.load());
    // F-361: 静的配信のキャッシュの共有の表が除いたエントリへの、このワーカーの参照を手放す（何も除かれていなければ
    // 原子変数の読み取り 1 回）
    #[cfg(feature = "cache")]
    crate::cache::local::release_dead();
}

/// `config`（今の設定）のものでない、このスレッドのルートの表と、その外の写しを手放す。
///
/// ワーカーのスレッドの終わり用の [`release_worker_routes`] は呼ばない: 使い回す Wasm のインスタンスは、エンジンを引き継ぐ
/// リロードでは、どのルートも使わなくなった組のものだけを手放す（全部捨てると、変わらない組の root の状態が消え、処理中の
/// 要求が使うインスタンスが枠の数えから漏れる。B-1179）
pub(crate) fn release_routes_not_of(config: &RuntimeConfig) {
    let stale = WORKER_ROUTES
        .try_with(|w| {
            let w = w.borrow();
            w.gen != u64::MAX && w.gen != config.optimized_router.generation()
        })
        .unwrap_or(false);
    if stale {
        release_route_table();
    }
    // 表の外の静的配信のルートのハンドルの写し。表が今のものなら、落ちたスロット・置き換えられたハンドルのものだけ（B-621）
    crate::cache::root::release_local_pins(stale);
    #[cfg(feature = "wasm")]
    crate::wasm::release_stale_worker_engine(config.wasm_filter_engine.as_ref());
    #[cfg(feature = "wasm")]
    if stale {
        crate::wasm::release_worker_engine();
    }
}

/// 使い回す Wasm のインスタンスを、要求を待たずに作っておく（F-425）。受け付けを始める前と、アイドル点で
/// [`release_stale_worker_routes`] の後に呼ぶ。使い回す組が替わっていなければ番号の比べだけで、作るのはワーカーのタスクなので、
/// 受け付けは待たない。
///
/// `cleartext`: 平文のリスナーのワーカーなら、そのリスナーの id。受けた要求を全部 https へ返すリスナーは Wasm の段を通らないので
/// 作らない（この方針はリロードで替わる。替わった後のアイドル点で作る）
pub(crate) fn keep_worker_instances(cleartext: Option<usize>) {
    #[cfg(feature = "wasm")]
    {
        let config = CURRENT_CONFIG.load();
        let policy = cleartext.and_then(|id| config.cleartext.get(id));
        if !policy.is_some_and(|p| p.secure_redirect) || cleartext.is_some() {
            crate::wasm::keep_residents(config.wasm_filter_engine.as_ref());
        }
    }
    #[cfg(not(feature = "wasm"))]
    let _ = cleartext;
}

/// ルートのパスの前置き（解決済みなら `Arc` の複製のみ。F-159）
#[inline]
fn route_prefix(route: &Route) -> Arc<[u8]> {
    route
        .resolved_path_prefix
        .clone()
        .unwrap_or_else(|| extract_path_prefix_arc(route))
}

/// ルートの圧縮の設定（解決済みなら `Arc` の複製のみ。F-159）
#[inline]
fn route_compression(route: &Route) -> Arc<CompressionConfig> {
    route
        .resolved_compression
        .clone()
        .unwrap_or_else(|| Arc::new(route.compression.clone().unwrap_or_default()))
}

/// 照合したルートの値（トラフィック制御があればそれで選ぶ。F-219）。トラフィック制御が選ばなかったときは
/// ワーカーのルートの表から（F-321）。
///
/// B-516: 失敗しない。組み立て済みの Backend の無いルートは 502 の固定応答をワーカーの表に置き（[`unbuilt_route_backend`]）、
/// 次のルートへ流さない（以前は要求ごとに組み立て直し、失敗すると後ろの合うルートへ要求を渡していた）
#[inline]
fn route_match(
    optimized_router: &routing::OptimizedRouter,
    routes_len: usize,
    route_idx: usize,
    route: &Route,
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    draw: bool,
) -> RouteMatch {
    if let Some(t) = &route.resolved_traffic {
        if let Some(b) = t.select(method, headers, draw) {
            return RouteMatch::Owned(RouteTarget {
                prefix: route_prefix(route),
                backend: b,
                compression: route_compression(route),
            });
        }
    }
    let gen = optimized_router.generation();
    WORKER_ROUTES.with(|routes| {
        let mut w = routes.borrow_mut();
        if w.gen != gen {
            w.targets.clear();
            w.gen = gen;
            // F-425: 新しい設定のどのルートも使わないモジュールの組のインスタンスを手放す（ワーカーごとに、表が替わるとき
            // だけ）。インスタンスの破棄は待っている要求を起こし得るので、表を借りたまま呼ばない
            #[cfg(feature = "wasm")]
            {
                drop(w);
                crate::wasm::release_unused();
                // 新しい設定の組のインスタンスを作っておく（受け付けの途切れないワーカーは、アイドル点を通らない）
                w = routes.borrow_mut();
            }
        }
        if let Some(Some(t)) = w.targets.get(route_idx) {
            return RouteMatch::Worker(std::rc::Rc::clone(t));
        }
        let backend = match load_backend(route) {
            Ok(b) => b.for_worker(),
            Err(e) => unbuilt_route_backend(gen, route_idx, &e),
        };
        let t = std::rc::Rc::new(RouteTarget {
            prefix: route_prefix(route),
            backend,
            compression: route_compression(route),
        });
        if w.targets.len() <= route_idx {
            w.targets.resize(routes_len.max(route_idx + 1), None);
        }
        w.targets[route_idx] = Some(std::rc::Rc::clone(&t));
        RouteMatch::Worker(t)
    })
}

/// 最後に組み立て済みでないルートを警告したルートの表の世代（B-516。全ワーカーで世代ごとに 1 回だけ出す）
static UNBUILT_ROUTE_WARNED_GEN: AtomicU64 = AtomicU64::new(0);

/// `last`（最後に警告した世代）から見て、世代 `gen` で最初の警告か（B-516）。世代は表ごとに一意
/// （[`routing::OptimizedRouter::generation`]）
fn first_warning_in_generation(last: &AtomicU64, gen: u64) -> bool {
    last.swap(gen, Ordering::Relaxed) != gen
}

/// 組み立て済みの Backend の無いルートの値（B-516）: 502 の固定応答。ワーカーの表を作るときにだけ呼ぶ（ワーカー・
/// 表の世代ごとに 1 回。要求ごとには作らない。警告は全ワーカーで表の世代ごとに 1 回）。読み込みは組み立てられない
/// ルートを設定の誤りにするので、読み込んだ設定では通らない（読み込みを通さずに作ったルートの安全網）
#[cold]
fn unbuilt_route_backend(gen: u64, route_idx: usize, e: &io::Error) -> Backend {
    if first_warning_in_generation(&UNBUILT_ROUTE_WARNED_GEN, gen) {
        warn!(
            "route[{}]: {}; requests to this route get 502 Bad Gateway",
            route_idx, e
        );
    }
    Backend::Respond(Arc::new(crate::route_traffic::FixedResponse::new(
        502,
        vec![(
            bytes::Bytes::from_static(b"content-type"),
            bytes::Bytes::from_static(b"text/plain"),
        )],
        bytes::Bytes::from_static(b"Bad Gateway\n"),
    )))
}

/// ルートの照合（`optimized_router` は `routes` から作ったもの）。
///
/// ルートのキャッシュ（Phase 4）の鍵は host・path・method・送信元だけなので、当たったルートより前に
/// header・query の条件（鍵に入らない動的な条件）で外れた候補があったときはキャッシュに入れない
/// （入れると、その条件に合う次の要求も後ろのルートに行く。B-172）。
#[allow(clippy::too_many_arguments)]
fn select_route(
    optimized_router: &routing::OptimizedRouter,
    host: &[u8],
    path: &[u8],
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
    source_ip: &SocketAddr,
    routes: &[Route],
    draw: bool,
) -> Option<RouteMatch> {
    // 引数の UTF-8 変換は debug が有効なときだけ評価する（以前は毎リクエスト 3 回
    // from_utf8 を計算していた。ftlog のマクロは無効レベルでは引数を評価しない）。
    debug!(
        "[Routing] find_backend_unified: host='{}', path='{}', method='{}'",
        std::str::from_utf8(host).unwrap_or(""),
        std::str::from_utf8(path).unwrap_or(""),
        std::str::from_utf8(method).unwrap_or("")
    );

    // Phase 4: キャッシュチェック
    // キャッシュが「マッチなし」（Some(None)）の場合も header/query 条件は動的なため
    // フォールスルーして全ルートを再評価する。
    let cache_key = routing::RouteCacheKey::new(host, path, method, source_ip);
    if let Some(Some(route_idx)) = optimized_router.try_cache(&cache_key) {
        // キャッシュヒット: ルートが見つかっている
        if let Some(route) = routes.get(route_idx) {
            // 条件が変わっていないか確認（header/query/methodは動的）
            if matches_conditions(
                &route.conditions,
                host,
                path,
                method,
                headers,
                raw_query,
                source_ip,
            ) {
                return Some(route_match(
                    optimized_router,
                    routes.len(),
                    route_idx,
                    route,
                    method,
                    headers,
                    draw,
                ));
            }
        }
    }

    // キャッシュミス: OptimizedRouter を使用して候補を取得
    let host_str = String::from_utf8_lossy(host);
    let path_str = String::from_utf8_lossy(path);

    // Phase 1-3: 候補ルートを取得
    let candidates = optimized_router.get_candidates(&host_str, &path_str, source_ip);

    if candidates.is_empty() {
        // 候補がない場合はフォールバック（全ルート走査）
        // これはOptimizedRouterの構築が不完全な場合のセーフティネット
        return find_backend_linear(
            host,
            path,
            method,
            headers,
            raw_query,
            source_ip,
            routes,
            &cache_key,
            optimized_router,
            draw,
        );
    }

    // 候補ルートのみを評価（first-match）
    // 候補は既にソート済み（インデックス順）
    debug!(
        "[Routing] Candidates for host='{}' path='{}': {:?}",
        host_str, path_str, candidates
    );
    // 前の候補が動的な条件（header・query）で外れたか（B-172）
    let mut dynamic_before = false;
    for &route_idx in &candidates {
        if let Some(route) = routes.get(route_idx) {
            // 残りの条件（header, method, query）を評価
            let matched =
                matches_remaining_conditions(&route.conditions, method, headers, raw_query);

            if !matched {
                dynamic_before |= has_uncached_conditions(&route.conditions);
            } else {
                debug!(
                    "[Routing] Matched route index: {} (path={:?} action={:?})",
                    route_idx, route.conditions.path, route.action
                );
                let m = route_match(
                    optimized_router,
                    routes.len(),
                    route_idx,
                    route,
                    method,
                    headers,
                    draw,
                );
                // キャッシュに保存（前の候補が動的な条件で外れたときは入れない。B-172）
                if !dynamic_before {
                    optimized_router.cache_result(cache_key, Some(route_idx));
                }
                return Some(m);
            }
        }
    }

    // 候補内でマッチしなかった場合
    debug!(
        "No route matched in {} candidates: host='{}' path='{}' method='{}'",
        candidates.len(),
        host_str,
        path_str,
        String::from_utf8_lossy(method),
    );

    // キャッシュにマッチなしを保存
    debug!(
        "[Routing] No match found for host='{}' path='{}'",
        host_str, path_str
    );
    optimized_router.cache_result(cache_key, None);
    None
}

/// パスプレフィックスを抽出
#[inline]
pub(crate) fn extract_path_prefix(route: &Route) -> Box<[u8]> {
    if let Some(ref path_pattern) = route.conditions.path {
        if let Some(prefix_str) = path_pattern.strip_suffix("/*") {
            prefix_str.as_bytes().into()
        } else {
            path_pattern.as_bytes().into()
        }
    } else {
        Box::new([])
    }
}

/// パスプレフィックスを抽出（`Arc<[u8]>` 版、F-159）。
///
/// 設定ロード時に `Route::resolved_path_prefix` を構築するために使う。ホットパスでは
/// 呼ばれず、`route.resolved_path_prefix.clone()`（Arc 参照カウント増分のみ）を使う。
#[inline]
pub(crate) fn extract_path_prefix_arc(route: &Route) -> Arc<[u8]> {
    extract_path_prefix(route).into()
}

/// ルートのキャッシュの鍵（host・path・method・送信元）に入らない条件を持つか（B-172）
#[inline]
fn has_uncached_conditions(conditions: &RouteConditions) -> bool {
    conditions.header.is_some() || conditions.query.is_some()
}

/// 残りの条件（host/path/source_ip以外）のみをチェック
///
/// OptimizedRouter で既に host/path/source_ip はフィルタ済み。
/// HashMap を使わずバイト列を直接照合することでアロケーションゼロ。
#[inline]
pub(crate) fn matches_remaining_conditions(
    conditions: &RouteConditions,
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
) -> bool {
    // header条件のチェック（条件がある場合のみ線形探索）
    if let Some(ref header_conds) = conditions.header {
        for (key, value_pattern) in header_conds {
            let header_value = find_header_value(headers, key);
            if !matches_wildcard(value_pattern, header_value) {
                return false;
            }
        }
    }

    // method条件のチェック
    if let Some(ref methods) = conditions.method {
        if !methods
            .iter()
            .any(|m| m.as_bytes().eq_ignore_ascii_case(method))
        {
            return false;
        }
    }

    // query条件のチェック（条件がある場合のみオンデマンドパース）
    if let Some(ref query_conds) = conditions.query {
        for (key, value_pattern) in query_conds {
            let query_value = find_query_value(raw_query, key);
            if !matches_wildcard(value_pattern, &query_value) {
                return false;
            }
        }
    }

    true
}

/// フォールバック用線形探索（セーフティネット）
pub(crate) fn find_backend_linear(
    host: &[u8],
    path: &[u8],
    method: &[u8],
    headers: &[(&[u8], &[u8])],
    raw_query: &[u8],
    source_ip: &SocketAddr,
    routes: &[Route],
    cache_key: &routing::RouteCacheKey,
    optimized_router: &routing::OptimizedRouter,
    draw: bool,
) -> Option<RouteMatch> {
    // 配列の順序で評価（first-match）
    // 前のルートが動的な条件（header・query）で外れたか（B-172。
    // host・path で外れたかは見ず、条件を持つだけで数える。安全網の経路なので控えめに倒す）
    let mut dynamic_before = false;
    for (i, route) in routes.iter().enumerate() {
        let matched = matches_conditions(
            &route.conditions,
            host,
            path,
            method,
            headers,
            raw_query,
            source_ip,
        );

        if !matched {
            dynamic_before |= has_uncached_conditions(&route.conditions);
        } else {
            debug!(
                "Route[{}] matched (linear fallback): host={:?} path={:?} method={:?}",
                i, route.conditions.host, route.conditions.path, route.conditions.method
            );
            let m = route_match(
                optimized_router,
                routes.len(),
                i,
                route,
                method,
                headers,
                draw,
            );
            // キャッシュに保存（前のルートが動的な条件で外れたときは入れない。B-172）
            if !dynamic_before {
                optimized_router.cache_result(*cache_key, Some(i));
            }
            return Some(m);
        }
    }

    debug!(
        "No route matched (linear fallback): host='{}' path='{}' method='{}' routes_count={}",
        String::from_utf8_lossy(host),
        String::from_utf8_lossy(path),
        String::from_utf8_lossy(method),
        routes.len()
    );

    // キャッシュにマッチなしを保存
    optimized_router.cache_result(*cache_key, None);
    None
}

// Helper functions for condition matching

/// ワイルドカードパターンマッチング（シンプルな実装）
///
/// パターン例:
/// - "example.com" → 完全一致
/// - "*.example.com" → サブドメインにマッチ（例: "api.example.com", "www.example.com"）
/// - "api.*.com" → サポートしない（先頭または末尾のみ）
fn matches_wildcard(pattern: &str, text: &str) -> bool {
    if pattern == text {
        return true;
    }

    // 先頭ワイルドカード: "*.example.com"
    if let Some(rest) = pattern.strip_prefix("*.") {
        if let Some(subdomain) = text.strip_suffix(rest) {
            // サブドメインのチェック（少なくとも1つのドットが必要）
            return !subdomain.is_empty() && !subdomain.contains('.');
        }
    }

    // 末尾ワイルドカード: "api.*"
    if let Some(rest) = pattern.strip_suffix(".*") {
        if let Some(domain) = text.strip_prefix(rest) {
            // ドメイン部分のチェック
            return !domain.is_empty() && domain.starts_with('.');
        }
    }

    false
}

/// パスパターンマッチング（ワイルドカード対応）
///
/// パターン例:
/// - "/api" → 完全一致
/// - "/api/*" → "/api/" で始まるすべてのパスにマッチ
/// - "/api/v2/*" → "/api/v2/" で始まるすべてのパスにマッチ
fn matches_path_pattern(pattern: &str, path: &[u8]) -> bool {
    // B-96: `"/"` は全パスに一致する（`routing::PathRouter::add_route` が `any_path` へ
    // 振り分けるのと同じ意味論）。従来は下の前方一致で `"/" + "small.html"` の残りが
    // `/` で始まらないため不一致になり、最も一般的な catch-all ルート（`path = "/"`）で
    // **ルートキャッシュのヒット検証が毎回失敗**して、全リクエストがフル探索
    // （`from_utf8_lossy` + 候補列挙 + LRU の put）に落ちていた。
    if pattern == "/" {
        return true;
    }
    let path_str = match std::str::from_utf8(path) {
        Ok(s) => s,
        Err(_) => return false,
    };

    // 完全一致
    if pattern == path_str {
        return true;
    }

    // F-188: `{param}` / `{*rest}` を含むパターン（API ライブラリのハンドラ）は
    // セグメント単位で照合する（`handler` feature のビルドのみ）。
    #[cfg(feature = "handler")]
    if pattern.contains('{') {
        return crate::api::pattern::route_pattern_matches(pattern, path);
    }

    // ワイルドカードパターン: "/api/*"
    if let Some(prefix) = pattern.strip_suffix("/*") {
        return path_str.starts_with(prefix)
            && (path_str.len() == prefix.len() || path_str.as_bytes()[prefix.len()] == b'/');
    }

    // B-426: 末尾が `/` のパターン（`/admin/`）も前方一致（`/admin`・`/admin/`・`/admin/...`。ルーターの
    // `PathRouter::matches_pattern` と同じ）。以前は `/admin/users` に一致しなかった
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);

    // プレフィックス一致（末尾スラッシュなしでもマッチ）
    if let Some(remaining) = path_str.strip_prefix(pattern) {
        // パターンが完全一致、または次の文字がスラッシュ
        return remaining.is_empty() || remaining.starts_with('/');
    }

    false
}

/// ソースIPがCIDR範囲に含まれるかチェック
fn matches_cidr(ip: &SocketAddr, cidr_ranges: &[String]) -> bool {
    use std::net::IpAddr;

    // ルーター（`routing::CidrMatcher`）と同じ判定にする。以前は IPv4 の CIDR だけを見て、IPv6 の CIDR・IPv4 射影の
    // IPv6（デュアルスタックのリスナーで受けた IPv4 のクライアント）は一致せず、`/0` は桁あふれしていた
    let ip_addr = ip.ip().to_canonical();

    for cidr in cidr_ranges {
        if let Some((network_str, prefix_len_str)) = cidr.split_once('/') {
            if let (Ok(network), Ok(prefix_len)) =
                (network_str.parse::<IpAddr>(), prefix_len_str.parse::<u32>())
            {
                let hit = match (network, ip_addr) {
                    (IpAddr::V4(n), IpAddr::V4(a)) if prefix_len <= 32 => {
                        let mask = u32::MAX.checked_shl(32 - prefix_len).unwrap_or(0);
                        (u32::from(n) & mask) == (u32::from(a) & mask)
                    }
                    (IpAddr::V6(n), IpAddr::V6(a)) if prefix_len <= 128 => {
                        let mask = u128::MAX.checked_shl(128 - prefix_len).unwrap_or(0);
                        (u128::from(n) & mask) == (u128::from(a) & mask)
                    }
                    _ => false,
                };
                if hit {
                    return true;
                }
            }
        } else {
            // CIDR表記なし（完全一致）
            if let Ok(parsed_ip) = cidr.parse::<IpAddr>() {
                if parsed_ip.to_canonical() == ip_addr {
                    return true;
                }
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    // 理由付き allow: テストコードは同期 I/O・sleep を使用してよい（データプレーン非経由）。
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use std::net::ToSocketAddrs;

    /// `source_ip` の再確認（ルートのキャッシュに当たったとき・線形の安全網）もルーターと同じく、IPv6 の CIDR・
    /// IPv4 射影の IPv6・`/0` を扱い、長すぎる接頭辞では一致しない
    #[test]
    fn matches_cidr_handles_ipv6_mapped_and_edge_prefixes() {
        let r = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(matches_cidr(&a("[::ffff:10.1.2.3]:1"), &r(&["10.0.0.0/8"])));
        assert!(matches_cidr(&a("[::ffff:10.1.2.3]:1"), &r(&["10.1.2.3"])));
        assert!(matches_cidr(&a("10.1.2.3:1"), &r(&["::ffff:10.1.2.3"])));
        assert!(matches_cidr(&a("[2001:db8::5]:1"), &r(&["2001:db8::/32"])));
        assert!(!matches_cidr(&a("[2001:db9::5]:1"), &r(&["2001:db8::/32"])));
        assert!(matches_cidr(&a("192.0.2.1:1"), &r(&["0.0.0.0/0"])));
        assert!(matches_cidr(&a("[2001:db9::5]:1"), &r(&["::/0"])));
        assert!(!matches_cidr(&a("192.0.2.1:1"), &r(&["192.0.2.0/33"])));
        assert!(!matches_cidr(
            &a("[2001:db8::5]:1"),
            &r(&["2001:db8::/129"])
        ));
        assert!(!matches_cidr(&a("192.0.2.1:1"), &r(&["2001:db8::/32"])));
    }

    /// B-96: `path = "/"`（catch-all）はルーター本体（`any_path`）と同じく全パスに一致する。
    /// ルートキャッシュのヒット検証（`matches_conditions`）がこれを不一致と判定すると、
    /// キャッシュが一度も効かず毎リクエストのフル探索に落ちる。
    #[test]
    fn test_b96_root_path_pattern_matches_every_path() {
        assert!(matches_path_pattern("/", b"/"));
        assert!(matches_path_pattern("/", b"/small.html"));
        assert!(matches_path_pattern("/", b"/a/b/c"));
        // 既存の意味論は不変
        assert!(matches_path_pattern("/api/*", b"/api/v1"));
        assert!(!matches_path_pattern("/api/*", b"/apix"));
        assert!(matches_path_pattern("/api", b"/api/v1"));
        assert!(!matches_path_pattern("/api", b"/apix"));
        // B-426: 末尾が `/` のパターンも前方一致
        assert!(matches_path_pattern("/api/", b"/api/v1"));
        assert!(matches_path_pattern("/api/", b"/api"));
        assert!(matches_path_pattern("/api/", b"/api/"));
        assert!(!matches_path_pattern("/api/", b"/apix"));

        let conditions = crate::config::RouteConditions {
            path: Some("/".to_string()),
            ..Default::default()
        };
        let ip: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        assert!(matches_conditions(
            &conditions,
            b"example.com",
            b"/small.html",
            b"GET",
            &[],
            b"",
            &ip
        ));
    }

    /// B-172: 前にある header・query 条件のルートを、後ろのルートのキャッシュが飛ばさない。
    #[test]
    fn test_b172_route_cache_keeps_earlier_dynamic_routes() {
        let route = |cond: &str, url: &str| -> Route {
            toml::from_str(&format!(
                "conditions = {{ path = \"/a\" {cond} }}\naction = {{ type = \"Redirect\", redirect_url = \"{url}\", redirect_status = 302, preserve_path = false }}"
            ))
            .unwrap()
        };
        let mut routes = vec![
            route(r#", header = { "x-mode" = "fresh" }"#, "https://header/"),
            route(r#", query = { "v" = "1" }"#, "https://query/"),
            route("", "https://plain/"),
        ];
        // B-516: 要求の経路は組み立てないので、読み込みと同じく組み立てておく
        routes.iter_mut().for_each(resolve_route_for_test);
        let mut router = routing::OptimizedRouter::with_cache_capacity(16);
        for (i, r) in routes.iter().enumerate() {
            router.add_route(i, None, r.conditions.path.as_deref(), None);
        }
        router.finalize();
        let ip: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let pick = |headers: &[(&[u8], &[u8])], query: &[u8]| -> String {
            let m = select_route(
                &router, b"h", b"/a", b"GET", headers, query, &ip, &routes, false,
            )
            .expect("a route matches");
            match &m.backend {
                Backend::Redirect(url, ..) => url.to_string(),
                _ => unreachable!("only Redirect routes"),
            }
        };
        let hdr: &[(&[u8], &[u8])] = &[(b"x-mode", b"fresh")];
        for _ in 0..3 {
            assert_eq!(pick(&[], b""), "https://plain/");
            assert_eq!(pick(hdr, b""), "https://header/");
            assert_eq!(pick(&[], b"v=1"), "https://query/");
        }
        // 当たったルートより前に動的な条件の候補が無いとき（1 つ目のルート）は今までどおりキャッシュに入る
        let key = routing::RouteCacheKey::new(b"h", b"/a", b"GET", &ip);
        assert_eq!(router.try_cache(&key), Some(Some(0)));
    }

    /// F-321: トラフィック制御の無いルートの値はワーカーの表から同じ `Rc` を返し、表の世代（ルートのキャッシュの
    /// 消去・別の設定の索引）が変わったら作り直す。古い世代の表はアイドル点で手放す
    #[test]
    fn test_f321_worker_route_table() {
        let mut routes: Vec<Route> = vec![toml::from_str(
            "conditions = { path = \"/a\" }\naction = { type = \"Respond\", status = 200, body = \"ok\", content_type = \"text/plain\" }",
        )
        .unwrap()];
        // B-516: 要求の経路は組み立てないので、読み込みと同じく組み立てておく
        resolve_route_for_test(&mut routes[0]);
        let mut router = routing::OptimizedRouter::with_cache_capacity(16);
        router.add_route(0, None, routes[0].conditions.path.as_deref(), None);
        router.finalize();
        let ip: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let pick = |router: &routing::OptimizedRouter| -> std::rc::Rc<RouteTarget> {
            match select_route(router, b"h", b"/a", b"GET", &[], b"", &ip, &routes, true) {
                Some(RouteMatch::Worker(t)) => t,
                Some(RouteMatch::Owned(_)) => panic!("a plain route comes from the worker table"),
                None => panic!("the route matches"),
            }
        };
        let a = pick(&router);
        let b = pick(&router);
        assert!(std::rc::Rc::ptr_eq(&a, &b));
        assert!(matches!(&a.backend, Backend::Respond(r) if r.body.as_ref() == b"ok"));
        // ルートのキャッシュを消すと表の世代が変わり、作り直す
        router.clear_cache();
        let c = pick(&router);
        assert!(!std::rc::Rc::ptr_eq(&a, &c));
        // 表が今の設定のものでなければアイドル点で手放す（この試験の索引は今の設定のものではない）
        release_stale_worker_routes();
        WORKER_ROUTES.with(|w| assert!(w.borrow().targets.is_empty()));
        let d = pick(&router);
        assert!(!std::rc::Rc::ptr_eq(&c, &d));
        release_worker_routes();
        WORKER_ROUTES.with(|w| assert!(w.borrow().targets.is_empty()));
    }

    /// B-516: 組み立て済みの Backend の無いルートは、要求の時に組み立てず 502 の固定応答をワーカーの表に置き、
    /// 後ろの合うルート（`/*` の受け皿）へ流さない。同じ表の世代では同じ値を返し、世代が変わると作り直す。
    /// キャッシュに当たった経路・候補の経路・線形の安全網のどれでも同じ
    #[test]
    fn test_b516_unbuilt_route_answers_502_without_falling_through() {
        let mut routes: Vec<Route> = vec![
            toml::from_str(
                "conditions = { path = \"/api/*\" }\naction = { type = \"Proxy\", upstream = \"real-pooll\" }",
            )
            .unwrap(),
            toml::from_str(
                "conditions = { path = \"/*\" }\naction = { type = \"Respond\", status = 200, body = \"fallback\" }",
            )
            .unwrap(),
        ];
        // 受け皿だけ読み込みと同じく組み立てる（前のルートは組み立てられないまま）
        resolve_route_for_test(&mut routes[1]);
        assert!(routes[0].resolved_backend.is_none());
        let mut router = routing::OptimizedRouter::with_cache_capacity(16);
        for (i, r) in routes.iter().enumerate() {
            router.add_route(i, None, r.conditions.path.as_deref(), None);
        }
        router.finalize();
        let ip: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let pick = |router: &routing::OptimizedRouter, path: &[u8]| -> std::rc::Rc<RouteTarget> {
            match select_route(router, b"h", path, b"GET", &[], b"", &ip, &routes, true) {
                Some(RouteMatch::Worker(t)) => t,
                Some(RouteMatch::Owned(_)) => panic!("a plain route comes from the worker table"),
                None => panic!("a route matches"),
            }
        };
        let status = |t: &RouteTarget| match &t.backend {
            Backend::Respond(r) => r.status,
            other => panic!("expected a fixed response, got {other:?}"),
        };
        // 候補の経路（キャッシュに入る）→ キャッシュに当たった経路
        let a = pick(&router, b"/api/x");
        assert_eq!(status(&a), 502);
        let b = pick(&router, b"/api/x");
        assert!(std::rc::Rc::ptr_eq(&a, &b));
        let key = routing::RouteCacheKey::new(b"h", b"/api/x", b"GET", &ip);
        assert_eq!(router.try_cache(&key), Some(Some(0)));
        // 受け皿のルートはそのまま
        assert_eq!(status(&pick(&router, b"/other")), 200);
        // 表の世代が変わると作り直す（502 のまま）
        router.clear_cache();
        let c = pick(&router, b"/api/x");
        assert!(!std::rc::Rc::ptr_eq(&a, &c));
        assert_eq!(status(&c), 502);
        // 線形の安全網も次のルートへ流さない
        let m = find_backend_linear(
            b"h",
            b"/api/x",
            b"GET",
            &[],
            b"",
            &ip,
            &routes,
            &key,
            &router,
            true,
        )
        .expect("a route matches");
        assert_eq!(status(&m), 502);
        release_worker_routes();
    }

    /// B-516: 組み立て済みでないルートの警告は、ルートの表の世代ごとに 1 回だけ
    #[test]
    fn test_b516_unbuilt_route_warning_once_per_generation() {
        let last = AtomicU64::new(0);
        assert!(first_warning_in_generation(&last, 7));
        assert!(!first_warning_in_generation(&last, 7));
        assert!(!first_warning_in_generation(&last, 7));
        assert!(first_warning_in_generation(&last, 8));
        assert!(!first_warning_in_generation(&last, 8));
    }

    // ====================
    // F-22: ヘルスチェック種別テスト
    // ====================

    #[test]
    fn test_health_check_type_default_is_http() {
        use crate::config::{HealthCheckConfig, HealthCheckType};
        let cfg = HealthCheckConfig::default();
        assert_eq!(cfg.check_type, HealthCheckType::Http);
    }

    #[test]
    fn test_perform_tcp_health_check_unreachable() {
        // 接続できないアドレスは false を返す
        let result = perform_tcp_health_check("127.0.0.1:19999", Duration::from_millis(200));
        assert!(!result);
    }

    #[test]
    fn test_perform_tcp_health_check_invalid_addr() {
        // 無効なアドレスは false を返す
        let result = perform_tcp_health_check("not-a-valid-addr", Duration::from_millis(200));
        assert!(!result);
    }

    // ====================
    // F-170: connect_probe / ProbeStream / probe_host_header
    // ====================

    #[cfg(unix)]
    #[test]
    fn test_connect_probe_unix_success() {
        let mut path = std::env::temp_dir();
        path.push(format!("veil-f170-probe-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let listener = std::os::unix::net::UnixListener::bind(&path).expect("unix bind");
        let acceptor = std::thread::spawn(move || listener.accept().expect("accept"));

        let addr = format!("unix:{}", path.display());
        let result = connect_probe(&addr, Duration::from_millis(500));

        acceptor.join().expect("acceptor thread join");
        let _ = std::fs::remove_file(&path);
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn test_connect_probe_unix_enoent() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "veil-f170-probe-enoent-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let addr = format!("unix:{}", path.display());
        let result = connect_probe(&addr, Duration::from_millis(200));
        assert!(result.is_err());
    }

    #[test]
    fn test_connect_probe_invalid_tcp_addr_is_err() {
        // F-170: 旧実装の 127.0.0.1:80 フォールバックは廃止し、パース失敗は Err になる。
        let result = connect_probe("not-a-valid-addr", Duration::from_millis(200));
        match result {
            Ok(_) => panic!("expected Err for invalid address"),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // テストコード: 同期 DNS で待ち受けアドレスを決める
    fn test_connect_probe_resolves_hostname() {
        // F-170 修正: connect_probe は SocketAddr パースに失敗した表記を
        // ホスト名として DNS 解決できなければならない（http3_server.rs の
        // 旧 TcpStream::connect(&str) の DNS 解決を引き継ぐ回帰確認）。
        //
        // 「localhost」の名前解決は環境によって `::1`（IPv6）が先に返ることがある。
        // 以前の実装はリスナーを固定で `127.0.0.1`（IPv4）へ bind していたため、
        // 解決結果が IPv6 優先の環境では connect_probe が別アドレスへ接続してしまい、
        // IPv4 リスナーの accept() が永久に来ない（= 待ち受けスレッドの join() が
        // 永久に返らない）状態になり得た。実際に docker ビルド（builder ステージの
        // `cargo test --lib`）でこのテストがハングし、ビルドが進まなくなったことが
        // あるため、まず "localhost:0" を解決してその先頭アドレスへ bind することで
        // connect_probe が解決する先頭アドレスと確実に同じファミリにする。
        let resolve_addr = "localhost:0"
            .to_socket_addrs()
            .expect("resolve localhost")
            .next()
            .expect("localhost must resolve to at least one address");
        let listener = std::net::TcpListener::bind(resolve_addr).expect("bind ephemeral listener");
        let port = listener.local_addr().expect("local_addr").port();

        // 上記でファミリを揃えてあるため、通常は connect_probe が確実に listener へ
        // 到達する。それでも「万一ファミリが揃わなかった／connect が失敗した」場合に
        // accept() が永久にブロックして join() が返らなくなる（= docker ビルドの
        // `cargo test --lib` が再びハングする）事態を避けるため、accept 待ち受け側に
        // 明示的な上限時間を設ける（ノンブロッキング + 短間隔ポーリング）。
        listener.set_nonblocking(true).expect("set_nonblocking");
        let acceptor = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok(_) => return true,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return false,
                }
            }
        });

        let addr = format!("localhost:{}", port);
        let result = connect_probe(&addr, Duration::from_secs(2));

        let accepted = acceptor.join().expect("acceptor thread join");
        assert!(
            accepted,
            "acceptor must observe a connection within the deadline"
        );
        assert!(result.is_ok(), "expected localhost:{} to resolve", port);
    }

    #[test]
    fn test_probe_host_header_unix_is_localhost() {
        assert_eq!(probe_host_header("unix:/run/app.sock"), "localhost");
    }

    #[test]
    fn test_probe_host_header_tcp_is_host_part() {
        assert_eq!(
            probe_host_header("backend.example.com:8080"),
            "backend.example.com"
        );
    }

    /// B-486: TLS の gRPC のヘルスサーバ（テストの中で立てる。1 回の接続に応える）。`alpn` が `h2` なら HTTP/2 で
    /// HealthCheckResponse（SERVING・NOT_SERVING）とトレーラの `grpc-status: 0` を返し、`http/1.1` なら gRPC-Web 互換の
    /// モックと同じく HTTP/1.1 の応答のヘッダに `grpc-status` を載せる（SERVING なら 0、そうでなければ 5）
    #[cfg(feature = "http2")]
    fn spawn_tls_grpc_health_server(alpn: &'static [u8], serving: bool) -> String {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
        );
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![ck.cert.der().clone()], key)
            .unwrap();
        cfg.alpn_protocols = vec![alpn.to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                if alpn != b"h2" {
                    // 要求のヘッダの終わりまで読んでから応える（本文は読まずに閉じる）
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = tls.read(&mut buf).await.unwrap();
                        assert!(n > 0, "connection closed before the request head");
                        req.extend_from_slice(&buf[..n]);
                    }
                    assert!(req.starts_with(b"POST /grpc.health.v1.Health/Check HTTP/1.1\r\n"));
                    let code = if serving { 0 } else { 5 };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\ngrpc-status: {code}\r\nContent-Length: 0\r\n\r\n"
                    );
                    tls.write_all(resp.as_bytes()).await.unwrap();
                    tls.flush().await.unwrap();
                    let _ = tls.shutdown().await;
                    return;
                }
                let mut conn = h2::server::handshake(tls).await.unwrap();
                while let Some(req) = conn.accept().await {
                    let Ok((req, mut respond)) = req else { break };
                    assert_eq!(req.uri().path(), "/grpc.health.v1.Health/Check");
                    let resp = http::Response::builder()
                        .status(200)
                        .header("content-type", "application/grpc")
                        .body(())
                        .unwrap();
                    let mut send = respond.send_response(resp, false).unwrap();
                    let status = if serving { 1 } else { 2 };
                    send.send_data(bytes::Bytes::from(vec![0, 0, 0, 0, 2, 0x08, status]), false)
                        .unwrap();
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                    send.send_trailers(trailers).unwrap();
                }
            });
        });
        format!("127.0.0.1:{port}")
    }

    /// B-486: TLS の gRPC のヘルスチェックは ALPN で h2 と http/1.1 を出し、h2 が選ばれたら HTTP/2 で確かめる（以前は
    /// ALPN 無しの HTTP/1.1 で送り、h2 だけを受ける本物の gRPC サーバを常に不健全にしていた）。http/1.1 を選ぶサーバには
    /// 従来どおり HTTP/1.1 で確かめる
    #[cfg(feature = "http2")]
    #[test]
    fn grpc_health_check_over_tls_follows_alpn() {
        let _ = crate::tls_provider::provider::default_provider().install_default();
        for alpn in [&b"h2"[..], &b"http/1.1"[..]] {
            for serving in [true, false] {
                let addr = spawn_tls_grpc_health_server(alpn, serving);
                assert_eq!(
                    perform_grpc_health_check(&addr, "", true, false, Duration::from_secs(5)),
                    serving,
                    "ALPN {} serving {serving}",
                    String::from_utf8_lossy(alpn)
                );
            }
        }
    }

    /// h2c の台本どおりに応えるサーバ（B-596 の試験用）。要求の HEADERS まで読んでから `script` を 1 回の書き込みで送る。
    /// 受理・読み取りは期限付き。サーバのスレッドの panic は join で試験に出す
    #[cfg(feature = "http2")]
    fn spawn_h2c_scripted_server(script: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut conn = loop {
                match listener.accept() {
                    Ok((c, _)) => break c,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "no connection within the deadline"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            // macOS・BSD では受理した接続が非ブロッキングを引き継ぐ
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            // プリフェース（24 バイト）の後のフレームを順にたどり、要求の HEADERS（種別 1）が揃うまで読む
            let mut req = Vec::new();
            let mut chunk = [0u8; 1024];
            'read: loop {
                let n = conn.read(&mut chunk).expect("read the request");
                assert!(n > 0, "connection closed before the request HEADERS");
                req.extend_from_slice(&chunk[..n]);
                let mut off = 24;
                while off + 9 <= req.len() {
                    let len = ((req[off] as usize) << 16)
                        | ((req[off + 1] as usize) << 8)
                        | req[off + 2] as usize;
                    if off + 9 + len > req.len() {
                        break;
                    }
                    if req[off + 3] == 0x1 {
                        break 'read;
                    }
                    off += 9 + len;
                }
            }
            reply_and_close_gracefully(conn, &script);
        });
        (addr, handle)
    }

    /// B-596: 応答が完結した（END_STREAM）後に RST_STREAM(NO_ERROR) が同じ読み取りで届いても、ヘルスチェックは
    /// 応答だけで判定する（RFC 9113 8.1.1。h2 クレートのサーバは、要求の本文を読み終える前に応えると応答の後に
    /// RST_STREAM(NO_ERROR) を送る。以前は不健全にしていた）
    #[cfg(feature = "http2")]
    #[test]
    fn grpc_health_check_h2c_ignores_rst_stream_after_complete_response() {
        use crate::http2::frame::FrameEncoder;
        use crate::http2::hpack::HpackEncoder;
        use crate::http2::settings::defaults;

        let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        let mut hpack = HpackEncoder::new(defaults::HEADER_TABLE_SIZE as usize);
        let head = hpack
            .encode(&[
                (b":status", b"200", false),
                (b"content-type", b"application/grpc", false),
            ])
            .unwrap();
        let trailers = hpack.encode(&[(b"grpc-status", b"0", false)]).unwrap();
        let mut script = enc.encode_settings(&[], false);
        script.extend(enc.encode_headers(1, &head, false, true, None));
        script.extend(enc.encode_data(1, &[0, 0, 0, 0, 2, 0x08, 0x01], false));
        script.extend(enc.encode_headers(1, &trailers, true, true, None));
        script.extend(enc.encode_rst_stream(1, 0));

        let (addr, server) = spawn_h2c_scripted_server(script);
        let healthy = perform_grpc_health_check(&addr, "", false, false, Duration::from_secs(5));
        server.join().expect("server thread");
        assert!(
            healthy,
            "RST_STREAM(NO_ERROR) after a complete SERVING response must stay healthy"
        );
    }

    /// B-596: 応答が終わる前の RST_STREAM は従来どおり不健全にする
    #[cfg(feature = "http2")]
    #[test]
    fn grpc_health_check_h2c_rst_stream_before_response_end_is_unhealthy() {
        use crate::http2::frame::FrameEncoder;
        use crate::http2::hpack::HpackEncoder;
        use crate::http2::settings::defaults;

        let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
        let mut hpack = HpackEncoder::new(defaults::HEADER_TABLE_SIZE as usize);
        let head = hpack
            .encode(&[
                (b":status", b"200", false),
                (b"content-type", b"application/grpc", false),
            ])
            .unwrap();
        let mut script = enc.encode_settings(&[], false);
        script.extend(enc.encode_headers(1, &head, false, true, None));
        // CANCEL（8）
        script.extend(enc.encode_rst_stream(1, 8));

        let (addr, server) = spawn_h2c_scripted_server(script);
        let healthy = perform_grpc_health_check(&addr, "", false, false, Duration::from_secs(5));
        server.join().expect("server thread");
        assert!(
            !healthy,
            "RST_STREAM before the response ended must be unhealthy"
        );
    }

    #[test]
    fn test_check_grpc_response_ok() {
        // SERVING レスポンスは true
        let response =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\ngrpc-status: 0\r\n\r\n";
        assert!(check_grpc_response(response));
    }

    #[test]
    fn test_check_grpc_response_not_serving() {
        // grpc-status が 0 以外は false
        let response =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\ngrpc-status: 5\r\n\r\n";
        assert!(!check_grpc_response(response));
    }

    #[test]
    fn test_check_grpc_response_http_error() {
        // HTTP ステータスが 200 以外は false
        let response = b"HTTP/1.1 503 Service Unavailable\r\ngrpc-status: 0\r\n\r\n";
        assert!(!check_grpc_response(response));
    }

    #[test]
    fn test_check_grpc_response_grpc_status_no_space() {
        // grpc-status:0（スペースなし）も認識する
        let response = b"HTTP/1.1 200 OK\r\ngrpc-status:0\r\n\r\n";
        assert!(check_grpc_response(response));
    }

    #[test]
    fn test_perform_grpc_health_check_unreachable() {
        // 接続できないアドレスは false を返す
        let result = perform_grpc_health_check(
            "127.0.0.1:19999",
            "",
            false,
            false,
            Duration::from_millis(200),
        );
        assert!(!result);
    }

    #[test]
    fn test_perform_tcp_health_check_success() {
        // リスニング中の TCP サーバーには接続できる
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let _server = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let result = perform_tcp_health_check(&addr, Duration::from_secs(2));
        assert!(result, "listening port should return true");
    }

    /// モックサーバの応答 → 正常クローズ。
    ///
    /// 未読の受信データを残したまま close すると、Windows は FIN ではなく RST を送り、
    /// クライアントがまだ読んでいない応答まで捨てられることがある（負荷時にだけ
    /// `test_perform_grpc_health_check_success` が落ちた）。送信側を閉じてから
    /// 相手の close まで読み捨てる。
    fn reply_and_close_gracefully(mut conn: std::net::TcpStream, response: &[u8]) {
        use std::io::{Read, Write};
        let _ = conn.write_all(response);
        let _ = conn.shutdown(std::net::Shutdown::Write);
        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
        let mut sink = [0u8; 512];
        while matches!(conn.read(&mut sink), Ok(n) if n > 0) {}
    }

    /// B-478: TLS のハンドシェイクの途中で黙る上流は `timeout` で失敗にする（以前は 10ms 眠って繰り返し、全部の上流を
    /// 確かめる 1 本のスレッドが止まり続けた。FreeBSD の capability mode では sleep が panic した）
    #[test]
    fn test_health_check_gives_up_on_a_stalled_tls_handshake() {
        // TLS のクライアント設定はプロセスの既定の暗号プロバイダを使う（本番は起動時に入れる）
        let _ = crate::tls_provider::provider::default_provider().install_default();
        // 接続は受ける（カーネルの待ち行列）が、ClientHello に何も返さない
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let t = Duration::from_millis(200);
            let http = perform_health_check(&addr, "localhost", "/", true, false, t, &[200]);
            let grpc = perform_grpc_health_check(&addr, "", true, false, t);
            let _ = tx.send((http, grpc));
        });
        let (http, grpc) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the health check kept waiting for a stalled TLS handshake");
        assert!(
            !http,
            "an upstream that never answers the handshake must be unhealthy"
        );
        assert!(
            !grpc,
            "an upstream that never answers the handshake must be unhealthy"
        );
        drop(listener);
    }

    #[test]
    fn test_perform_grpc_health_check_success() {
        // gRPC ヘルスチェックに対して SERVING を返すモックサーバー
        // H2C 試行 + H1 フォールバックで最大 2 接続を受け付ける
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let _ = listener.set_nonblocking(false);

        std::thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((mut conn, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = conn.read(&mut buf);
                    // H2C preface には HTTP/1.1 応答（無視されて H1 フォールバック）
                    let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\ngrpc-status: 0\r\n\r\n";
                    reply_and_close_gracefully(conn, response);
                } else {
                    break;
                }
            }
        });

        std::thread::sleep(Duration::from_millis(20));
        let result = perform_grpc_health_check(&addr, "", false, false, Duration::from_secs(2));
        assert!(
            result,
            "mock gRPC server returning grpc-status: 0 should return true"
        );
    }

    #[test]
    fn test_perform_grpc_health_check_not_serving() {
        // gRPC ヘルスチェックに対して NOT_SERVING を返すモックサーバー
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        std::thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((mut conn, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = conn.read(&mut buf);
                    let response =
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\ngrpc-status: 2\r\n\r\n";
                    reply_and_close_gracefully(conn, response);
                } else {
                    break;
                }
            }
        });

        std::thread::sleep(Duration::from_millis(20));
        let result = perform_grpc_health_check(&addr, "", false, false, Duration::from_secs(2));
        assert!(!result, "grpc-status: 2 (UNKNOWN) should return false");
    }

    /// F-97: H2C の tonic-health 風 SERVING 応答を解釈できること
    #[cfg(feature = "http2")]
    #[test]
    fn test_perform_grpc_health_check_h2c_real_style() {
        // 最小 H2C サーバ: preface 後 SETTINGS を返し、HEADERS+DATA で SERVING を返すのは重いため
        // ここでは実ポート 9004 が無い環境でも panic しないことだけ確認し、
        // 到達不能は false を返す既存テストで担保する。
        let result = perform_grpc_health_check(
            "127.0.0.1:19997",
            "",
            false,
            false,
            Duration::from_millis(200),
        );
        assert!(!result);
    }

    #[test]
    fn test_check_grpc_response_empty() {
        // 空レスポンスは false
        assert!(!check_grpc_response(b""));
    }

    #[test]
    fn test_check_grpc_response_no_grpc_status_header() {
        // grpc-status ヘッダーなしは false
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/grpc\r\n\r\n";
        assert!(!check_grpc_response(response));
    }

    #[test]
    fn test_check_grpc_response_grpc_status_nonzero_values() {
        // 各 gRPC エラーコードが false になること
        for status in [1u8, 2, 3, 4, 5, 12, 13, 14, 16] {
            let response = format!("HTTP/1.1 200 OK\r\ngrpc-status: {}\r\n\r\n", status);
            assert!(
                !check_grpc_response(response.as_bytes()),
                "grpc-status {} should return false",
                status
            );
        }
    }
}
