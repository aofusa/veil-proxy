//! B-911: 要求の本文を上流へ送っている途中で、上流が早い応答（413）を返す・切断したとき、次の書き込みの失敗を待たずに
//! 気づくこと。
//!
//! クライアントは見出しと本文の 1 塊だけを送って止まる。偽の上流はその塊を**読み切ってから**応答するので、閉じても RST で
//! なく FIN になり（どの OS でも）、veil の書き込みは失敗しない。気づかなければ、本文の期限（30 秒）で切られる。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 最初に送る本文の量（HTTP/2 の 1 フレームに入る）
const FIRST: usize = 16 * 1024;
/// 続きを送る筋書きで、後から送る本文の量
const REST: usize = 48 * 1024;
/// 早い応答が届くまでの上限
const SOON: Duration = Duration::from_secs(5);
/// クライアントが諦めるまで（本文の期限の 30 秒より短い）
const GIVE_UP: Duration = Duration::from_secs(12);

/// 本文の最初の塊を読み切った後の、偽の上流の動き
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    /// 413 を書いて閉じる（FIN）
    Fin,
    /// `connection: close` の無い 413 を書き、閉じず、読まない
    Stall,
    /// 応答せずに閉じる（FIN）
    Gone,
    /// 100・103 を書き、しばらくして 413 を書いて止まる
    InterimThenEarly,
    /// 100・103 を書いて本文の残りを待ち、読み切ったら受けた量を 200 で返す
    InterimThenBody,
}

impl Act {
    const ALL: [(Act, &'static str); 5] = [
        (Act::Fin, "fin"),
        (Act::Stall, "stall"),
        (Act::Gone, "gone"),
        (Act::InterimThenEarly, "interimearly"),
        (Act::InterimThenBody, "interimbody"),
    ];

    fn name(self) -> &'static str {
        Act::ALL.iter().find(|a| a.0 == self).unwrap().1
    }
}

#[derive(Clone, Copy, Debug)]
struct Kind {
    name: &'static str,
    h2: bool,
    client_tls: bool,
    upstream_tls: bool,
    chunked: bool,
    route_extra: &'static str,
    headers: &'static str,
}

const PLAIN: Kind = Kind {
    name: "h1 -> http (splice)",
    h2: false,
    client_tls: false,
    upstream_tls: false,
    chunked: false,
    route_extra: "",
    headers: "",
};

fn kinds() -> Vec<Kind> {
    vec![
        Kind {
            name: "h2 -> http",
            h2: true,
            client_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h2 -> https",
            h2: true,
            client_tls: true,
            upstream_tls: true,
            ..PLAIN
        },
        PLAIN,
        Kind {
            name: "h1 -> http (compression, userspace)",
            route_extra: "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 100",
            headers: "Accept-Encoding: gzip\r\n",
            ..PLAIN
        },
        Kind {
            name: "h1 chunked -> http",
            chunked: true,
            ..PLAIN
        },
        Kind {
            name: "h1 chunked -> http (buffering=full)",
            chunked: true,
            route_extra: "[route.buffering]\nmode = \"full\"",
            ..PLAIN
        },
        Kind {
            name: "h1 tls -> http",
            client_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h1 -> https",
            upstream_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h1 tls chunked -> https",
            client_tls: true,
            upstream_tls: true,
            chunked: true,
            ..PLAIN
        },
    ]
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// 本文を `want` バイト（chunked は中身の量）ちょうど読む。`end` なら終端のチャンクまで読む
fn read_body(s: &mut dyn ReadWrite, chunked: bool, want: usize, end: bool) -> std::io::Result<()> {
    if !chunked {
        return s.read_exact(&mut vec![0u8; want]);
    }
    let mut got = 0;
    while got < want || end {
        let mut line = Vec::new();
        let mut one = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            s.read_exact(&mut one)?;
            line.push(one[0]);
        }
        let text = String::from_utf8_lossy(&line);
        let size = usize::from_str_radix(text.trim(), 16)
            .map_err(|_| std::io::Error::other(format!("chunk size {text:?}")))?;
        s.read_exact(&mut vec![0u8; size + 2])?;
        got += size;
        if size == 0 {
            break;
        }
    }
    if got == want {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("body of {got} bytes")))
    }
}

/// パス `…/case<N>x-<動き>` の要求を受ける上流（GET は 200）
fn serve(s: &mut dyn ReadWrite, hits: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut one)?;
        head.push(one[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    hits.lock().unwrap().push(path.clone());
    let mut send =
        |s: &mut dyn ReadWrite, text: &str| s.write_all(text.as_bytes()).and_then(|()| s.flush());
    if head.starts_with("GET ") {
        return send(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        );
    }
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    read_body(s, chunked, FIRST, false)?;
    let act = Act::ALL
        .iter()
        .find(|a| path.ends_with(&format!("-{}", a.1)))
        .map(|a| a.0)
        .ok_or_else(|| std::io::Error::other("unknown act"))?;
    let interim =
        "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n";
    match act {
        Act::Fin => send(
            s,
            "HTTP/1.1 413 Early\r\nContent-Length: 5\r\nConnection: close\r\n\r\nearly",
        ),
        Act::Gone => Ok(()),
        Act::Stall | Act::InterimThenEarly => {
            if act == Act::InterimThenEarly {
                send(s, interim)?;
                std::thread::sleep(Duration::from_millis(300));
            }
            send(s, "HTTP/1.1 413 Early\r\nContent-Length: 5\r\n\r\nearly")?;
            std::thread::sleep(Duration::from_secs(60));
            Ok(())
        }
        Act::InterimThenBody => {
            send(s, interim)?;
            read_body(s, chunked, REST, true)?;
            send(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfull",
            )
        }
    }
}

fn spawn_upstream(tls: Option<Arc<rustls::ServerConfig>>, hits: Arc<Mutex<Vec<String>>>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
            let (tls, hits) = (tls.clone(), hits.clone());
            std::thread::spawn(move || {
                let _ = match tls {
                    Some(config) => {
                        let Ok(c) = rustls::ServerConnection::new(config) else {
                            return;
                        };
                        let mut s = rustls::StreamOwned::new(c, s);
                        let r = serve(&mut s, &hits);
                        s.conn.send_close_notify();
                        let _ = s.flush();
                        r
                    }
                    None => serve(&mut s, &hits),
                };
            });
        }
    });
    port
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// HTTP/1.1 で本文の最初の塊を送って応答を待つ。`rest` なら 500 ミリ秒の後に残りを送る
async fn h1_post(
    kind: Kind,
    ports: Ports,
    path: String,
    rest: bool,
) -> Result<(u16, String), String> {
    let port = if kind.client_tls {
        ports.tls
    } else {
        ports.clear
    };
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let io: Box<dyn Io> = if kind.client_tls {
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(b"http/1.1")));
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        Box::new(
            connector
                .connect(name, tcp)
                .await
                .map_err(|e| e.to_string())?,
        )
    } else {
        Box::new(tcp)
    };
    let (mut rd, mut wr) = tokio::io::split(io);
    let framing = if kind.chunked {
        "Transfer-Encoding: chunked".to_string()
    } else {
        format!("Content-Length: {}", FIRST + REST)
    };
    let frame = |len: usize| {
        let mut out = Vec::with_capacity(len + 16);
        if kind.chunked {
            out.extend_from_slice(format!("{len:x}\r\n").as_bytes());
        }
        out.resize(out.len() + len, b'a');
        if kind.chunked {
            out.extend_from_slice(b"\r\n");
        }
        out
    };
    let mut first = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{}{framing}\r\n\r\n",
        kind.headers
    )
    .into_bytes();
    first.extend_from_slice(&frame(FIRST));
    wr.write_all(&first).await.map_err(|e| e.to_string())?;
    wr.flush().await.map_err(|e| e.to_string())?;
    if rest {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut tail = frame(REST);
        if kind.chunked {
            tail.extend_from_slice(b"0\r\n\r\n");
        }
        wr.write_all(&tail).await.map_err(|e| e.to_string())?;
        wr.flush().await.map_err(|e| e.to_string())?;
    }
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + len {
                let status = head
                    .split(' ')
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let body = String::from_utf8_lossy(&raw[end + 4..end + 4 + len]).into_owned();
                return Ok((status, body));
            }
        }
        match rd.read(&mut tmp).await {
            Ok(0) => return Err(format!("EOF after {} bytes", raw.len())),
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(format!("{e} after {} bytes", raw.len())),
        }
    }
}

/// [`h1_post`] の HTTP/2（TLS）の版
async fn h2_post(ports: Ports, path: String, rest: bool) -> Result<(u16, String), String> {
    let client = h2_connect(true, ports.tls).await?;
    let req = h2_request(true, ports.tls, "POST", &path, &[]);
    let mut client = client.ready().await.map_err(|e| e.to_string())?;
    let (response, mut stream) = client.send_request(req, false).map_err(|e| e.to_string())?;
    stream
        .send_data(Bytes::from(vec![b'a'; FIRST]), false)
        .map_err(|e| e.to_string())?;
    if rest {
        tokio::time::sleep(Duration::from_millis(500)).await;
        stream
            .send_data(Bytes::from(vec![b'a'; REST]), true)
            .map_err(|e| e.to_string())?;
    }
    let response = response.await.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut got = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| format!("status {status}, body: {e}"))?;
        let _ = body.flow_control().release_capacity(chunk.len());
        got.extend_from_slice(&chunk);
    }
    drop(stream);
    Ok((status, String::from_utf8_lossy(&got).into_owned()))
}

type Outcome = (Result<(u16, String), String>, Duration);

/// 経路 × 上流の動きの全部の行を並べて流し、表にする。1 行でも期待と違えば表を出して落ちる
fn run_matrix(kinds: &[Kind], acts: &[Act], ktls: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let up = spawn_upstream(None, hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_upstream(Some(tls_config), hits.clone());
    let rows: Vec<(Kind, Act)> = kinds
        .iter()
        .flat_map(|k| acts.iter().map(move |a| (*k, *a)))
        .collect();

    let mut listeners = listeners_toml(ports, &cert, &key);
    if ktls {
        listeners = listeners.replace(
            "ktls_enabled = false",
            "ktls_enabled = true\nktls_fallback_enabled = false",
        );
    }
    let mut config = format!("{listeners}\n[prometheus]\nenabled = true\n");
    for (i, (kind, _)) in rows.iter().enumerate() {
        let server = if kind.upstream_tls {
            format!(
                "servers = [\"https://127.0.0.1:{tls_up}\"]\ntls_ca = \"{}\"",
                tp(&ca)
            )
        } else {
            format!("servers = [\"http://127.0.0.1:{up}\"]")
        };
        config.push_str(&format!(
            r#"
[upstreams."b911u{i}"]
{server}
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 60, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/u{i}/*"
[route.action]
type = "Proxy"
upstream = "b911u{i}"
[route.security]
max_request_body_size = 268435456
max_chunked_body_size = 268435456
{extra}
"#,
            extra = kind.route_extra,
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results: Vec<Outcome> = rt.block_on(async {
        let tasks: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, &(kind, act))| {
                let path = format!("/u{i}/case{i}x-{}", act.name());
                let rest = act == Act::InterimThenBody;
                tokio::spawn(async move {
                    let started = Instant::now();
                    let post = async {
                        if kind.h2 {
                            h2_post(ports, path, rest).await
                        } else {
                            h1_post(kind, ports, path, rest).await
                        }
                    };
                    let r = tokio::time::timeout(GIVE_UP, post)
                        .await
                        .unwrap_or_else(|_| Err(format!("no response in {GIVE_UP:?}")));
                    (r, started.elapsed())
                })
            })
            .collect();
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap());
        }
        out
    });
    // 失敗の計数は応答の後
    let opened = |m: &str, i: usize| {
        m.contains(&format!(
            "veil_circuit_breaker_open_total{{upstream=\"b911u{i}\"}}"
        ))
    };
    let mut metrics = String::new();
    wait_until(Duration::from_secs(5), || {
        metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        rows.iter()
            .enumerate()
            .all(|(i, (_, act))| (*act == Act::Gone) == opened(&metrics, i))
    });

    let mut table = String::new();
    let mut bad = 0;
    for (i, ((kind, act), (got, elapsed))) in rows.iter().zip(&results).enumerate() {
        let failed = opened(&metrics, i);
        let seen = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(&format!("case{i}x-")))
            .count();
        let expected = match act {
            Act::Fin | Act::Stall | Act::InterimThenEarly => {
                matches!(got, Ok((413, b)) if b == "early") && !failed
            }
            Act::Gone => matches!(got, Ok((502, _))) && failed,
            Act::InterimThenBody => matches!(got, Ok((200, b)) if b == "full") && !failed,
        };
        // 本文を送り切っていない上流の接続（閉じておらず、もう読まない）を、次の要求に使い回さない
        let next = (*act == Act::Stall).then(|| {
            http1_get(ports.clear, &format!("/u{i}/get"))
                .map(|r| r.status)
                .map_err(|e| e.to_string())
        });
        let ok = expected && *elapsed < SOON && seen == 1 && matches!(next, None | Some(Ok(200)));
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | {} | client={got:?} after {elapsed:?} counted_as_failure={failed} \
             upstream_requests={seen} next={next:?}\n",
            if ok { "ok " } else { "BAD" },
            kind.name,
            act.name(),
        ));
    }
    let _ = writeln!(std::io::stderr().lock(), "b911 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}

/// 早い応答・切断に、クライアントが送るのを止めている間に気づく
#[test]
fn b911_early_response_is_relayed_while_the_client_pauses() {
    run_matrix(
        &kinds(),
        &[Act::Fin, Act::Stall, Act::Gone, Act::InterimThenEarly],
        false,
    );
}

/// 1xx では上りを止めない
#[test]
fn b911_interim_responses_do_not_stop_the_upload() {
    run_matrix(&kinds(), &[Act::InterimThenBody], false);
}

/// kTLS の上流（TLS 1.3 のセッションチケットは制御のレコードとして届く）
#[test]
fn b911_ktls_early_and_interim_responses() {
    if !ktls_case_runs() {
        return;
    }
    let kinds: Vec<Kind> = kinds()
        .into_iter()
        .filter(|k| k.client_tls || k.upstream_tls)
        .collect();
    run_matrix(
        &kinds,
        &[
            Act::Fin,
            Act::Stall,
            Act::InterimThenEarly,
            Act::InterimThenBody,
        ],
        true,
    );
}
