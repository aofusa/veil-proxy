//! B-926: HTTP/2 の受信の接続ウィンドウは、設定の `connection_window_size` まで補充する（既定の 65,535 を基準にしない）。
//!
//! 素の HTTP/2 のクライアント（h2c）で接続のウィンドウの数倍の本文を上げ、veil が返す接続の `WINDOW_UPDATE` を数える。

use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use std::time::{Duration, Instant};

/// `[http2]` の接続とストリームの受信ウィンドウ
const WINDOW: u32 = 1024 * 1024;
const BODY: usize = 4 * MIB;

#[test]
fn b926_h2_upload_connection_window_update_uses_the_configured_window() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    let config = format!(
        r#"{listeners}
[http2]
initial_window_size = {WINDOW}
connection_window_size = {WINDOW}

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let mut c = h2_open(ports, false, 65535, 65535);

    // `:method: POST`・`:scheme: http`・`:path: /up`・`:authority: localhost`・`content-length`
    let mut block = vec![0x83, 0x86, 0x04, 3];
    block.extend_from_slice(b"/up");
    block.extend_from_slice(b"\x01\x09localhost");
    let length = BODY.to_string();
    block.extend_from_slice(&[0x0f, 0x0d, length.len() as u8]);
    block.extend_from_slice(length.as_bytes());
    let mut out = Vec::new();
    frame(&mut out, 1, 0x4, 1, &block);
    c.send(&out);

    let chunk = vec![b'u'; 16384];
    let mut remaining = BODY;
    let mut conn_credit: i64 = 65535;
    let mut stream_credit: i64 = 65535;
    // veil の SETTINGS を読むまで本文を送らない
    let mut settings_seen = false;
    let mut conn_updates: Vec<u32> = Vec::new();
    let mut status = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        while settings_seen && remaining > 0 {
            let n = chunk
                .len()
                .min(remaining)
                .min(conn_credit.max(0) as usize)
                .min(stream_credit.max(0) as usize);
            if n == 0 {
                break;
            }
            remaining -= n;
            conn_credit -= n as i64;
            stream_credit -= n as i64;
            let mut out = Vec::new();
            frame(&mut out, 0, u8::from(remaining == 0), 1, &chunk[..n]);
            c.send(&out);
        }
        assert!(
            Instant::now() < deadline,
            "timed out with {remaining} bytes left; conn updates {conn_updates:?}\n{}",
            veil.log()
        );
        let f = match c.next() {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(e) => panic!("closed: {e}\n{}", veil.log()),
        };
        match f.kind {
            4 if f.flags & 1 == 0 => {
                for s in f.payload.as_chunks::<6>().0 {
                    if u16::from_be_bytes([s[0], s[1]]) == 4 {
                        let v = u32::from_be_bytes([s[2], s[3], s[4], s[5]]);
                        stream_credit += i64::from(v) - 65535;
                    }
                }
                settings_seen = true;
            }
            8 => {
                let inc = u32::from_be_bytes(f.payload[..4].try_into().unwrap());
                if f.stream == 0 {
                    conn_credit += i64::from(inc);
                    conn_updates.push(inc);
                } else {
                    stream_credit += i64::from(inc);
                }
            }
            1 => {
                status = c.status(&f.payload);
                if f.flags & 1 != 0 {
                    break;
                }
            }
            0 if f.flags & 1 != 0 => break,
            3 | 7 => panic!("frame {} {:?}\n{}", f.kind, f.payload, veil.log()),
            _ => {}
        }
    }
    assert_eq!(status, 200, "{}", veil.log());
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].complete);
        assert_eq!(seen[0].body.len(), BODY);
    }

    // 最初の 1 つは、接続の開始時に 65,535 から設定の値まで広げる分
    assert_eq!(conn_updates.first(), Some(&(WINDOW - 65535)));
    let replenished = &conn_updates[1..];
    let total: u64 = replenished.iter().map(|&n| u64::from(n)).sum();
    let largest = replenished.iter().copied().max().unwrap_or(0);
    assert!(
        largest > 64 * 1024,
        "connection WINDOW_UPDATE stays at the protocol default: largest {largest}, total {total}, \
         count {}",
        replenished.len()
    );
}
