//! B-774: L4 の TLS 終端の中継で、片側だけが続けて送るときに 2 回目以降が待たされないこと。
//!
//! 上流と下流のどちらか一方だけが間を置いて 5 回送り、毎回、送ってから [`MAX_LATENCY`] の中に相手へ届くことを
//! 確かめる。`idle_timeout` は既定（600 秒）のままで、待たされる中継は読み取りの期限（[`READ_DEADLINE`]）で失敗する。
//! 同じ上流を TLS 無しの L4（splice の経路）へつないだ試験は、治具の側の対照。

#![cfg(feature = "l4-proxy")]

use super::standalone::parity::tls_client_config;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const MESSAGES: usize = 5;
const GAP: Duration = Duration::from_millis(200);
/// 1 件が届くまでの上限（送りの間隔の 25 倍。負荷の高いランナーでも超えない余裕）
const MAX_LATENCY: Duration = Duration::from_secs(5);
/// 読み取りの期限（これを超えたら届かないとみなす）
const READ_DEADLINE: Duration = Duration::from_secs(10);
/// 1 件の長さ: `番号2桁:送った時刻(ms)12桁\n`
const RECORD: usize = 16;

fn record(base: Instant, i: usize) -> String {
    format!("{i:02}:{:012}\n", base.elapsed().as_millis())
}

/// 1 件を読み、送ってから届くまでの時間を返す
fn read_record(r: &mut impl Read, base: Instant, i: usize) -> Result<Duration, String> {
    let mut buf = [0u8; RECORD];
    let started = Instant::now();
    r.read_exact(&mut buf).map_err(|e| {
        format!(
            "message {i}: not received after {:?}: {e}",
            started.elapsed()
        )
    })?;
    let now = base.elapsed();
    let text = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
    let (n, sent) = text.trim_end().split_once(':').ok_or("bad record")?;
    if n.parse::<usize>() != Ok(i) {
        return Err(format!("message {i}: got {text:?}"));
    }
    let sent = Duration::from_millis(sent.parse().map_err(|_| "bad time")?);
    Ok(now.saturating_sub(sent))
}

#[derive(Clone, Copy)]
enum Upstream {
    /// 接続を受けたら、間を置いて送る（相手のデータを待たない）
    Stream,
    /// 1 件を受け取ってから、間を置いて送る
    StreamAfterRequest,
    /// 送らず、受け取った件ごとの遅れを知らせる
    Sink,
}

fn spawn_upstream(
    kind: Upstream,
    base: Instant,
) -> (u16, mpsc::Receiver<Result<Duration, String>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; RECORD];
                if matches!(kind, Upstream::Sink) {
                    c.set_read_timeout(Some(READ_DEADLINE)).unwrap();
                    // 起動の待ちの接続（何も送らずに閉じる）は数えない
                    if !matches!(c.peek(&mut buf), Ok(n) if n > 0) {
                        return;
                    }
                    for i in 0..MESSAGES {
                        let got = read_record(&mut c, base, i);
                        let failed = got.is_err();
                        if tx.send(got).is_err() || failed {
                            break;
                        }
                    }
                } else {
                    if matches!(kind, Upstream::StreamAfterRequest)
                        && c.read_exact(&mut buf).is_err()
                    {
                        return;
                    }
                    for i in 0..MESSAGES {
                        std::thread::sleep(GAP);
                        if c.write_all(record(base, i).as_bytes()).is_err() {
                            return;
                        }
                    }
                }
                // veil が閉じるまで開けておく（上流の EOF で中継が終わらないように）
                c.set_read_timeout(None).unwrap();
                while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
            });
        }
    });
    (port, rx)
}

struct Relay {
    veil: VeilProcess,
    l4: u16,
    _dir: tempfile::TempDir,
}

fn spawn_relay(tls_mode: &str, upstream: u16) -> Relay {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (https, l4) = (free_port(), free_port());
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{https}"
threads = 1
[logging]
level = "debug"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"

[[l4]]
name = "relay"
listen = "127.0.0.1:{l4}"
tls = "{tls_mode}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{upstream}"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let veil = VeilProcess::spawn(&path, &[], &[]);
    assert!(
        wait_for_port(https, Duration::from_secs(30)) && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    Relay {
        veil,
        l4,
        _dir: dir,
    }
}

fn tcp_client(port: u16) -> TcpStream {
    let c = connect_local(port, Duration::from_secs(5)).unwrap();
    c.set_read_timeout(Some(READ_DEADLINE)).unwrap();
    c
}

/// ハンドシェイクまで済ませた TLS のクライアント
fn tls_client(port: u16) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut config = tls_client_config(b"http/1.1");
    config.alpn_protocols.clear();
    let mut conn = rustls::ClientConnection::new(
        Arc::new(config),
        rustls::pki_types::ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut sock = tcp_client(port);
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).unwrap();
    }
    rustls::StreamOwned::new(conn, sock)
}

fn check(scenario: &str, results: Vec<Result<Duration, String>>, log: &str) {
    eprintln!("b774 {scenario}: {results:?}");
    let ok = results.len() == MESSAGES
        && results
            .iter()
            .all(|r| matches!(r, Ok(d) if *d <= MAX_LATENCY));
    assert!(ok, "b774 {scenario}: {results:?}\n{log}");
}

/// クライアントの側で読む（最初の失敗で打ち切る）
fn read_all(c: &mut impl Read, base: Instant) -> Vec<Result<Duration, String>> {
    let mut out = Vec::new();
    for i in 0..MESSAGES {
        let got = read_record(c, base, i);
        let failed = got.is_err();
        out.push(got);
        if failed {
            break;
        }
    }
    out
}

/// 対照: TLS 無しの L4 では、上流だけが送っても届く
#[test]
fn b774_control_plain_l4_upstream_only() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::Stream, base);
    let relay = spawn_relay("none", up);
    let mut c = tcp_client(relay.l4);
    let got = read_all(&mut c, base);
    check("plain upstream only", got, &relay.veil.log());
}

/// A: クライアントは握手の後に黙り、上流だけが送る
#[test]
fn b774_tls_upstream_only_after_handshake() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::Stream, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    let got = read_all(&mut c, base);
    check("A (upstream only)", got, &relay.veil.log());
}

/// A': クライアントが 1 回送った後に黙り、上流が続けて送る
#[test]
fn b774_tls_upstream_stream_after_one_request() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::StreamAfterRequest, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    c.write_all(record(base, 0).as_bytes()).unwrap();
    let got = read_all(&mut c, base);
    check("A' (one request, then upstream)", got, &relay.veil.log());
}

/// B: 上流は黙り、クライアントだけが続けて送る
#[test]
fn b774_tls_client_only_stream() {
    let base = Instant::now();
    let (up, rx) = spawn_upstream(Upstream::Sink, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    for i in 0..MESSAGES {
        std::thread::sleep(GAP);
        c.write_all(record(base, i).as_bytes()).unwrap();
    }
    let mut got = Vec::new();
    for i in 0..MESSAGES {
        let r = rx
            .recv_timeout(READ_DEADLINE + Duration::from_secs(2))
            .unwrap_or_else(|e| Err(format!("message {i}: nothing reported: {e}")));
        let failed = r.is_err();
        got.push(r);
        if failed {
            break;
        }
    }
    check("B (client only)", got, &relay.veil.log());
}

/// C: クライアントが 1 回送って close_notify で半クローズした後、上流が続けて送る
#[test]
fn b774_tls_half_close_then_upstream_stream() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::StreamAfterRequest, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    c.write_all(record(base, 0).as_bytes()).unwrap();
    c.conn.send_close_notify();
    c.flush().unwrap();
    let got = read_all(&mut c, base);
    check("C (close_notify, then upstream)", got, &relay.veil.log());
}
