//! B-941: 本体（メッシュでない）の CONNECT の扱い。下流（HTTP/1.1・HTTP/2。平文・TLS）× 上流（HTTP/1.1・HTTP/2）で、`:path` の在る
//! CONNECT・素の CONNECT・拡張 CONNECT への応答と、上流へ届く要求の形を見る（HTTP/3 の下流は `src/http3_server` の単体）。

use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use veil::http2::hpack::HpackDecoder;

/// 上流が受けた要求の（形, 接続の番号）。形は HTTP/1.1 なら要求の行、HTTP/2 なら擬似ヘッダを `, ` でつないだもの
type Seen = Arc<Mutex<Vec<(String, usize)>>>;

/// CONNECT の応答の後に、同じ接続へ書く「次の応答」に見えるバイト列（トンネルの中身の代わり）
const STALE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nstale";

fn read_until(s: &mut TcpStream, buf: &mut Vec<u8>, done: impl Fn(&[u8]) -> bool) -> bool {
    let mut tmp = [0u8; 4096];
    while !done(buf) {
        match s.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return false,
        }
    }
    true
}

/// HTTP/1.1 の接続: CONNECT には長さの無い 200（トンネルの成立）と、少し後に [`STALE`]、ほかには本文 `ok` の 200
fn serve_h1(mut s: TcpStream, mut buf: Vec<u8>, conn: usize, seen: &Seen) {
    let end = |b: &[u8]| b.windows(4).position(|w| w == b"\r\n\r\n");
    while read_until(&mut s, &mut buf, |b| end(b).is_some()) {
        let head: Vec<u8> = buf.drain(..end(&buf).unwrap() + 4).collect();
        let head = String::from_utf8_lossy(&head).into_owned();
        let line = head.lines().next().unwrap_or("").to_string();
        let connect = line.starts_with("CONNECT ");
        seen.lock().unwrap().push((line, conn));
        let sent = if connect {
            s.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .and_then(|()| {
                    std::thread::sleep(Duration::from_millis(300));
                    s.write_all(STALE)
                })
        } else {
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        };
        if sent.is_err() {
            return;
        }
    }
}

/// h2c の接続（前置きの後）: どの要求にも HEADERS だけの 200
fn serve_h2(mut s: TcpStream, mut buf: Vec<u8>, conn: usize, seen: &Seen) {
    let mut hpack = HpackDecoder::new(4096);
    let mut out = Vec::new();
    frame(&mut out, 4, 0, 0, b"");
    if s.write_all(&out).is_err() {
        return;
    }
    let len = |b: &[u8]| 9 + u32::from_be_bytes([0, b[0], b[1], b[2]]) as usize;
    while read_until(&mut s, &mut buf, |b| b.len() >= 9 && b.len() >= len(b)) {
        let f: Vec<u8> = buf.drain(..len(&buf)).collect();
        let mut out = Vec::new();
        match (f[3], f[4]) {
            (4, 0) => frame(&mut out, 4, 1, 0, b""),
            (1, _) => {
                let fields = hpack.decode(&f[9..]).unwrap();
                let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                let pseudo: Vec<String> = fields
                    .iter()
                    .filter(|h| h.name.starts_with(b":"))
                    .map(|h| format!("{}={}", text(&h.name), text(&h.value)))
                    .collect();
                seen.lock().unwrap().push((pseudo.join(", "), conn));
                let id = u32::from_be_bytes([f[5], f[6], f[7], f[8]]);
                // `:status: 200`（END_HEADERS・END_STREAM）
                frame(&mut out, 1, 0x5, id, &[0x88]);
            }
            _ => {}
        }
        if !out.is_empty() && s.write_all(&out).is_err() {
            return;
        }
    }
}

/// HTTP/1.1 と h2c のどちらも受けて、届いた要求を記録する上流
fn spawn_upstream(seen: Seen) -> u16 {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for (conn, s) in incoming.enumerate() {
            let Ok(mut s) = s else { continue };
            let seen = seen.clone();
            std::thread::spawn(move || {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let mut buf = Vec::new();
                if !read_until(&mut s, &mut buf, |b| b.len() >= PREFACE.len()) {
                    return;
                }
                if buf.starts_with(PREFACE) {
                    buf.drain(..PREFACE.len());
                    serve_h2(s, buf, conn, &seen);
                } else {
                    serve_h1(s, buf, conn, &seen);
                }
            });
        }
    });
    port
}

/// HTTP/1.1 の要求を 1 つ送り、閉じるか `wait` だけ何も届かなくなるまで読む
fn h1(ports: Ports, tls: bool, req: &str, wait: Duration) -> Vec<u8> {
    let port = if tls { ports.tls } else { ports.clear };
    let s = connect_local(port, Duration::from_secs(10)).unwrap();
    s.set_read_timeout(Some(wait)).unwrap();
    let mut s: Box<dyn Io> = if tls {
        let c = rustls::ClientConnection::new(
            Arc::new(tls_client_config(b"http/1.1")),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        Box::new(rustls::StreamOwned::new(c, s))
    } else {
        Box::new(s)
    };
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    while let Ok(n) = s.read(&mut tmp) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    out
}

/// HTTP/2 の要求（ヘッダだけ。END_STREAM 付き）を 1 つ送った結果: 応答のステータスか、RST_STREAM のコード
fn h2(ports: Ports, tls: bool, fields: &[(&str, &str)]) -> Result<u16, u32> {
    let mut c = h2_open(ports, tls, 65535, 65535);
    // HPACK: 索引に入れないリテラル（名前もリテラル）
    let mut block = Vec::new();
    for (n, v) in fields {
        block.extend_from_slice(&[0, n.len() as u8]);
        block.extend_from_slice(n.as_bytes());
        block.push(v.len() as u8);
        block.extend_from_slice(v.as_bytes());
    }
    let mut out = Vec::new();
    frame(&mut out, 1, 0x5, 1, &block);
    c.send(&out);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let Some(f) = c.next().unwrap() else { continue };
        match f.kind {
            1 => return Ok(c.status(&f.payload)),
            3 => return Err(u32::from_be_bytes(f.payload[..4].try_into().unwrap())),
            7 => panic!("GOAWAY: {:?}", f.payload),
            _ => {}
        }
    }
    panic!("no response");
}

fn status_of(raw: &[u8]) -> u16 {
    std::str::from_utf8(raw.get(9..12).unwrap_or(b""))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn setup(dir: &std::path::Path) -> (Ports, VeilProcess, Seen) {
    let (cert, key) = write_self_signed(dir);
    let ports = Ports::alloc();
    let seen: Seen = Arc::default();
    let up = spawn_upstream(seen.clone());
    let config = format!(
        r#"{listeners}
[http2]
enable_connect_protocol = true

[upstreams."b941h1"]
servers = ["http://127.0.0.1:{up}"]

[upstreams."b941h2"]
servers = [{{ url = "http://127.0.0.1:{up}", use_h2c = true }}]

[[route]]
[route.conditions]
path = "/h1/*"
[route.action]
type = "Proxy"
upstream = "b941h1"

[[route]]
[route.conditions]
path = "/h2/*"
[route.action]
type = "Proxy"
upstream = "b941h2"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir, ports, &config);
    (ports, veil, seen)
}

/// `from` 番目より後に上流へ届いた要求の形
fn seen_of(seen: &Seen, from: usize) -> Vec<String> {
    seen.lock().unwrap()[from..]
        .iter()
        .map(|(l, _)| l.clone())
        .collect()
}

#[test]
fn b941_connect_forms_on_the_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil, seen) = setup(dir.path());
    let mut table = String::new();
    let mut rows: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut row = |name: String, result: String, from: usize| {
        let got = seen_of(&seen, from);
        table.push_str(&format!("{name} | {result} | {got:?}\n"));
        rows.push((name, result, got));
    };
    for tls in [false, true] {
        let scheme = if tls { "https" } else { "http" };
        for up in ["h1", "h2"] {
            for (name, target) in [
                ("origin", format!("/{up}/x")),
                ("absolute", format!("http://internal:22/{up}/x")),
                ("authority", "internal:22".to_string()),
                ("no-route", "/other/x".to_string()),
            ] {
                let from = seen.lock().unwrap().len();
                let raw = h1(
                    ports,
                    tls,
                    &format!("CONNECT {target} HTTP/1.1\r\nHost: internal:22\r\n\r\n"),
                    Duration::from_millis(1500),
                );
                let r = format!("{} {:?}", status_of(&raw), String::from_utf8_lossy(&raw));
                row(format!("h1 tls={tls} up={up} {name}"), r, from);
            }
            let path = format!("/{up}/x");
            let m = (":method", "CONNECT");
            let s = (":scheme", scheme);
            let p = (":path", path.as_str());
            let a = (":authority", "internal:22");
            for (name, fields) in [
                ("path", vec![m, s, p, a]),
                ("path-no-authority", vec![m, s, p]),
                ("plain", vec![m, a]),
                (
                    "extended",
                    vec![
                        m,
                        (":protocol", "websocket"),
                        s,
                        p,
                        a,
                        ("sec-websocket-version", "13"),
                    ],
                ),
                (
                    "extended-other",
                    vec![m, (":protocol", "connect-udp"), s, p, a],
                ),
            ] {
                let from = seen.lock().unwrap().len();
                let r = format!("{:?}", h2(ports, tls, &fields));
                row(format!("h2 tls={tls} up={up} {name}"), r, from);
            }
        }
    }
    let _ = writeln!(std::io::stderr().lock(), "b941 table:\n{table}");
    for (name, result, got) in &rows {
        let at = format!("{name}\n{table}\nlog:\n{}", veil.log());
        let form = name.rsplit(' ').next().unwrap();
        match form {
            // HTTP/1.1: 要求先の形によらず、ルートを選ぶ前に 400（以前はパスで選んだルートの上流へ CONNECT のまま届いた）
            "origin" | "absolute" | "authority" | "no-route" => {
                assert!(result.starts_with("400 "), "{at}");
                assert!(got.is_empty(), "{at}");
            }
            // HTTP/2: ストリームの PROTOCOL_ERROR（以前は HTTP/1.1 と同じく上流へ届いた）
            "path" | "path-no-authority" => {
                assert_eq!(result, "Err(1)", "{at}");
                assert!(got.is_empty(), "{at}");
            }
            "plain" => {
                assert_eq!(result, "Err(1)", "{at}");
                assert!(got.is_empty(), "{at}");
            }
            // 拡張 CONNECT は、HTTP/2 の上流でも HTTP/1.1 のアップグレード（GET とパス）で中継する
            "extended" => {
                assert_eq!(got.len(), 1, "{at}");
                assert!(got[0].starts_with("GET /"), "{at}");
                assert!(got[0].contains("/x HTTP/1.1"), "{at}");
            }
            "extended-other" => {
                assert_eq!(result, "Ok(501)", "{at}");
                assert!(got.is_empty(), "{at}");
            }
            _ => unreachable!(),
        }
    }
}

/// 断った HTTP/1.1 の CONNECT の後ろに続くバイト列（トンネルの中身のつもりの要求）は処理せずに接続を閉じ、別の接続の要求は続く
/// （直す前は、上流の長さの無い 200 を「閉じるまでの本文」として、トンネルのバイト列ごとクライアントへ返した）
#[test]
fn b941_bytes_after_a_refused_http1_connect_are_not_served() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, veil, seen) = setup(dir.path());
    for tls in [false, true] {
        let from = seen.lock().unwrap().len();
        let next = "GET /h1/next HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let raw = h1(
            ports,
            tls,
            &format!("CONNECT /h1/x HTTP/1.1\r\nHost: localhost\r\n\r\n{next}"),
            Duration::from_secs(3),
        );
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert_eq!(status_of(&raw), 400, "tls={tls} {text}\n{}", veil.log());
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "tls={tls} {text}");
        assert!(
            text.to_ascii_lowercase().contains("connection: close"),
            "{text}"
        );
        assert!(seen_of(&seen, from).is_empty(), "tls={tls}");
        let raw = h1(ports, tls, next, Duration::from_secs(3));
        assert_eq!(status_of(&raw), 200, "tls={tls}");
        assert_eq!(seen_of(&seen, from), ["GET /next HTTP/1.1"], "tls={tls}");
    }
}
