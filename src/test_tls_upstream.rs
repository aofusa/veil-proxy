//! close_notify の有無を選べる、TLS の上流の代わり（B-775 の単体試験。メッシュの中継・API のクライアント・Proxy-Wasm の `http_call` で使う）

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// 接続を `n` 本まで順に受け、TLS の握手をして要求の見出しを読み、`reply` を書いて送る側を閉じる。`close_notify` が偽なら
/// close_notify を送らずに FIN だけを送る（切り詰め）。相手が閉じるまで読み捨ててから捨てる（未読を残して RST にしない）
pub(crate) fn upstream(
    n: usize,
    reply: &'static [u8],
    close_notify: bool,
) -> (SocketAddr, rustls::pki_types::CertificateDer<'static>) {
    upstream_named("localhost", n, reply, close_notify)
}

/// [`upstream`] の、証明書の名前（DNS 名）を選べる版
pub(crate) fn upstream_named(
    name: &str,
    n: usize,
    reply: &'static [u8],
    close_notify: bool,
) -> (SocketAddr, rustls::pki_types::CertificateDer<'static>) {
    let ck = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let cert = ck.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        ck.signing_key.serialize_der(),
    ));
    let cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            crate::tls_provider::provider::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap(),
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            let mut conn = rustls::ServerConnection::new(cfg.clone()).unwrap();
            while conn.is_handshaking() {
                if conn.complete_io(&mut sock).is_err() {
                    return;
                }
            }
            // 握手の最後の読み取りに要求が入っていることがあるので、読む前に復号済みの平文を見る
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                while let Ok(n @ 1..) = conn.reader().read(&mut buf) {
                    req.extend_from_slice(&buf[..n]);
                }
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                while conn.wants_write() {
                    conn.write_tls(&mut sock).unwrap();
                }
                if !matches!(conn.read_tls(&mut sock), Ok(1..)) {
                    return;
                }
                conn.process_new_packets().unwrap();
            }
            conn.writer().write_all(reply).unwrap();
            if close_notify {
                conn.send_close_notify();
            }
            let mut out = Vec::new();
            while conn.wants_write() {
                conn.write_tls(&mut out).unwrap();
            }
            let _ = sock.write_all(&out);
            let _ = sock.shutdown(Shutdown::Write);
            while matches!(sock.read(&mut buf), Ok(1..)) {}
        }
    });
    (addr, cert)
}
