//! 素の HTTP/2 のクライアント（B-863 の試験の部品）と、時間・メモリを測る試験の共有の道具。
//!
//! `b893_static_large_file_tests`（Linux だけ）と `f408_h2_static_streaming_tests`（全 unix）が使う。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;
use veil::http2::hpack::HpackDecoder;

pub(super) const MIB: usize = 1024 * 1024;

/// メモリと時間を測るので 1 つずつ回す
pub(super) fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn note(line: String) {
    let backend = if cfg!(feature = "epoll") {
        "epoll"
    } else {
        "default backend"
    };
    let _ = writeln!(std::io::stderr().lock(), "B893 [{backend}] {line}");
}

// ===================== 素の HTTP/2 のクライアント（B-863 の試験の部品） =====================

pub(super) struct H2<S> {
    io: S,
    buf: Vec<u8>,
    hpack: HpackDecoder,
    tls: bool,
}

pub(super) struct Frame {
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) stream: u32,
    pub(super) payload: Vec<u8>,
}

pub(super) fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

pub(super) trait Io: Read + Write {}
impl<T: Read + Write> Io for T {}

/// h2（TLS）か h2c で接続し、SETTINGS（ストリームの窓 `stream_window`・接続の窓 `conn_window`）を送る
pub(super) fn h2_open(
    ports: Ports,
    tls: bool,
    stream_window: u32,
    conn_window: u32,
) -> H2<Box<dyn Io>> {
    let port = if tls { ports.tls } else { ports.clear };
    let mut sock: TcpStream = connect_local(port, Duration::from_secs(5)).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    sock.set_nodelay(true).unwrap();
    let io: Box<dyn Io> = if tls {
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut conn =
            rustls::ClientConnection::new(Arc::new(tls_client_config(b"h2")), name).unwrap();
        // B-1248: 握手は先に終える。上の 100 ms の読みの期限のまま最初の `send` に握手を進めさせると、サーバの返事が
        // 100 ms より遅いだけで `WouldBlock` になって落ちる
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut sock).unwrap();
        }
        sock.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        Box::new(rustls::StreamOwned::new(conn, sock))
    } else {
        Box::new(sock)
    };
    let mut c = H2 {
        io,
        buf: Vec::new(),
        hpack: HpackDecoder::new(4096),
        tls,
    };
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    let mut settings = vec![0, 4];
    settings.extend_from_slice(&stream_window.to_be_bytes());
    frame(&mut hello, 4, 0, 0, &settings);
    if conn_window > 65535 {
        frame(&mut hello, 8, 0, 0, &(conn_window - 65535).to_be_bytes());
    }
    c.send(&hello);
    c
}

impl<S: Read + Write> H2<S> {
    pub(super) fn send(&mut self, bytes: &[u8]) {
        self.io.write_all(bytes).unwrap();
        self.io.flush().unwrap();
    }

    pub(super) fn get(&mut self, stream: u32, path: &str) {
        self.get_with(stream, path, b"");
    }

    /// `extra` は、後ろに足す HPACK の表現
    pub(super) fn get_with(&mut self, stream: u32, path: &str, extra: &[u8]) {
        // HPACK: `:method: GET`・`:scheme`・`:path`・`:authority: localhost`
        let scheme = if self.tls { 0x87 } else { 0x86 };
        let mut block = vec![0x82, scheme, 0x04, path.len() as u8];
        block.extend_from_slice(path.as_bytes());
        block.extend_from_slice(b"\x01\x09localhost");
        block.extend_from_slice(extra);
        let mut out = Vec::new();
        frame(&mut out, 1, 0x5, stream, &block);
        self.send(&out);
    }

    /// 次のフレーム。100 ms 届かなければ `Ok(None)`、閉じたら `Err`
    pub(super) fn next(&mut self) -> std::io::Result<Option<Frame>> {
        loop {
            if self.buf.len() >= 9 {
                let len = u32::from_be_bytes([0, self.buf[0], self.buf[1], self.buf[2]]) as usize;
                if self.buf.len() >= 9 + len {
                    let h = &self.buf[..9];
                    let f = Frame {
                        kind: h[3],
                        flags: h[4],
                        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]),
                        payload: self.buf[9..9 + len].to_vec(),
                    };
                    self.buf.drain(..9 + len);
                    // SETTINGS と PING には返事をする
                    if (f.kind == 4 || f.kind == 6) && f.flags & 1 == 0 {
                        let mut out = Vec::new();
                        let echo: &[u8] = if f.kind == 6 { &f.payload } else { b"" };
                        frame(&mut out, f.kind, 1, 0, echo);
                        self.send(&out);
                    }
                    return Ok(Some(f));
                }
            }
            let mut tmp = [0u8; 65536];
            match self.io.read(&mut tmp) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// HEADERS のブロックの (名前, 値)（動的テーブルを保つので、全部の HEADERS を順に通す）。使うのは b1354_ だけ
    #[cfg(all(feature = "compression", feature = "grpc"))]
    pub(super) fn fields(&mut self, block: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let headers = self.hpack.decode(block).unwrap();
        headers
            .iter()
            .map(|h| (h.name.to_vec(), h.value.to_vec()))
            .collect()
    }

    /// HEADERS のブロックの `:status`（動的テーブルを保つので、全部の HEADERS を順に通す）
    pub(super) fn status(&mut self, block: &[u8]) -> u16 {
        self.head(block).0
    }

    /// [`H2::status`] と、`content-encoding` が在るか
    pub(super) fn head(&mut self, block: &[u8]) -> (u16, bool) {
        let headers = self.hpack.decode(block).unwrap();
        let status = headers
            .iter()
            .find(|h| h.name.as_ref() == b":status")
            .and_then(|h| std::str::from_utf8(&h.value).ok()?.parse().ok())
            .unwrap();
        let encoded = headers
            .iter()
            .any(|h| h.name.as_ref() == b"content-encoding");
        (status, encoded)
    }
}
