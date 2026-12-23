//! B-851: HTTP/1.1 の上流が、要求の本文の途中で早い応答（413・401）を返して閉じたとき、プロキシの経路がその応答を
//! 中継し、上流の失敗（サーキットブレーカー）に数えないこと。
//!
//! 順序はバッファの大きさに頼らずに固定する: クライアントは見出しと本文の最初の 64 KiB を送り、偽の上流が応答を書いて
//! 閉じた（か送信側を閉じた）印を立てるのを待ってから、残りの 8 MiB を送る。要求ごとに別のグループ
//! （`failure_threshold = 1`）とルートを使うので、ブレーカーが開いたかで「失敗に数えたか」を要求ごとに見る。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 見出しと一緒に送る本文の量
const FIRST: usize = 64 * 1024;
/// 上流が応答を書いた後に送る本文の量
const REST: usize = 8 * 1024 * 1024;

/// 偽の上流の閉じ方
#[derive(Clone, Copy, Debug, PartialEq)]
enum Close {
    /// 応答を書いてすぐ close（未読の本文が在れば RST）
    Rst,
    /// 応答を書き、送信側を閉じ、256 KiB まで読み捨ててから、未読を残して close（nginx の lingering close の形）
    Linger,
    /// 応答を書き、送信側を閉じ、相手が閉じるまで全部読み捨てる
    Drain,
}

impl Close {
    fn name(self) -> &'static str {
        match self {
            Close::Rst => "rst",
            Close::Linger => "linger",
            Close::Drain => "drain",
        }
    }
}

/// 中継の経路
#[derive(Clone, Copy, Debug, PartialEq)]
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
    name: "h1 plain -> http (splice)",
    h2: false,
    client_tls: false,
    upstream_tls: false,
    chunked: false,
    route_extra: "",
    headers: "",
};

type Flags = Arc<Mutex<HashSet<String>>>;
type Hits = Arc<Mutex<Vec<String>>>;

enum Up {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Up {
    fn stream(&mut self) -> &mut dyn ReadWrite {
        match self {
            Up::Plain(s) => s,
            Up::Tls(s) => s.as_mut(),
        }
    }

    fn shutdown_write(&mut self) {
        match self {
            Up::Plain(s) => {
                let _ = s.shutdown(Shutdown::Write);
            }
            Up::Tls(s) => {
                s.conn.send_close_notify();
                let _ = s.flush();
                let _ = s.sock.shutdown(Shutdown::Write);
            }
        }
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// パス `…/case<N>x-<ステータス>-<閉じ方>` の要求に、早い応答を返して閉じる上流
fn serve_early(mut up: Up, flags: Flags, hits: Hits) {
    // 見出しは 1 バイトずつ読む（401 は本文を 1 バイトも読まない）
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match up.stream().read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    hits.lock().unwrap().push(path.clone());
    let Some(token) = path.rsplit('/').next() else {
        return;
    };
    let mut parts = token.split('-');
    let case = parts.next().unwrap_or("").to_string();
    let status: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(500);
    let close = match parts.next() {
        Some("linger") => Close::Linger,
        Some("drain") => Close::Drain,
        _ => Close::Rst,
    };
    let mut tmp = vec![0u8; 4096];
    if status == 413 && !matches!(up.stream().read(&mut tmp), Ok(n) if n > 0) {
        return;
    }
    let reply =
        format!("HTTP/1.1 {status} Early\r\nContent-Length: 5\r\nConnection: close\r\n\r\nearly");
    if up
        .stream()
        .write_all(reply.as_bytes())
        .and_then(|()| up.stream().flush())
        .is_err()
    {
        return;
    }
    match close {
        Close::Rst => {
            drop(up);
            flags.lock().unwrap().insert(case);
        }
        Close::Linger => {
            up.shutdown_write();
            flags.lock().unwrap().insert(case);
            let mut left = 256 * 1024usize;
            while left > 0 {
                match up.stream().read(&mut tmp) {
                    Ok(n) if n > 0 => left = left.saturating_sub(n),
                    _ => break,
                }
            }
        }
        Close::Drain => {
            up.shutdown_write();
            flags.lock().unwrap().insert(case);
            while matches!(up.stream().read(&mut tmp), Ok(n) if n > 0) {}
        }
    }
}

fn spawn_early_upstream(tls: Option<Arc<rustls::ServerConfig>>, flags: Flags, hits: Hits) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { continue };
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            let up = match &tls {
                Some(config) => {
                    let Ok(c) = rustls::ServerConnection::new(config.clone()) else {
                        continue;
                    };
                    Up::Tls(Box::new(rustls::StreamOwned::new(c, s)))
                }
                None => Up::Plain(s),
            };
            let (flags, hits) = (flags.clone(), hits.clone());
            std::thread::spawn(move || serve_early(up, flags, hits));
        }
    });
    port
}

async fn wait_flag(flags: &Flags, case: &str) {
    for _ in 0..3000 {
        if flags.lock().unwrap().contains(case) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// HTTP/1.1 の要求を 1 つ送り、送りと受けを別々に進める。戻り値は（ステータス, 本文）か、応答が読めなかった訳
async fn h1_request(
    kind: Kind,
    ports: Ports,
    path: String,
    case: String,
    flags: Flags,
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
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{}{framing}\r\n\r\n",
        kind.headers
    );
    let writer = tokio::spawn(async move {
        let frame = |len: usize| {
            let mut out = Vec::with_capacity(len + 16);
            if kind.chunked {
                out.extend_from_slice(format!("{len:x}\r\n").as_bytes());
                out.resize(out.len() + len, b'a');
                out.extend_from_slice(b"\r\n");
            } else {
                out.resize(len, b'a');
            }
            out
        };
        let mut first = head.into_bytes();
        first.extend_from_slice(&frame(FIRST));
        if wr.write_all(&first).await.is_err() || wr.flush().await.is_err() {
            return wr;
        }
        wait_flag(&flags, &case).await;
        let block = frame(64 * 1024);
        for _ in 0..REST / (64 * 1024) {
            if wr.write_all(&block).await.is_err() {
                return wr;
            }
        }
        if kind.chunked {
            let _ = wr.write_all(b"0\r\n\r\n").await;
        }
        let _ = wr.flush().await;
        wr
    });
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let result = tokio::time::timeout(Duration::from_secs(45), async {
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
    })
    .await
    .unwrap_or_else(|_| Err("no response in 45 s".to_string()));
    writer.abort();
    result
}

/// HTTP/2（TLS）の要求を 1 つ送る
async fn h2_post(
    ports: Ports,
    path: String,
    case: String,
    flags: Flags,
) -> Result<(u16, String), String> {
    let client = h2_connect(true, ports.tls).await?;
    let req = h2_request(true, ports.tls, "POST", &path, &[]);
    let mut client = client.ready().await.map_err(|e| e.to_string())?;
    let (response, mut stream) = client.send_request(req, false).map_err(|e| e.to_string())?;
    stream
        .send_data(Bytes::from(vec![b'a'; FIRST]), false)
        .map_err(|e| e.to_string())?;
    let sender = tokio::spawn(async move {
        wait_flag(&flags, &case).await;
        // 応答の後に veil がストリームを閉じていれば失敗する（要求の結果には関係ない）
        let _ = stream.send_data(Bytes::from(vec![b'a'; REST]), true);
        stream
    });
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        let response = response.await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        let mut got = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.map_err(|e| format!("status {status}, body: {e}"))?;
            let _ = body.flow_control().release_capacity(chunk.len());
            got.extend_from_slice(&chunk);
        }
        Ok((status, String::from_utf8_lossy(&got).into_owned()))
    })
    .await
    .unwrap_or_else(|_| Err("no response in 45 s".to_string()));
    sender.abort();
    result
}

/// 経路 × (ステータス, 閉じ方) を順に試し、全部の行の表を作る。応答が中継されない・上流の失敗に数えた・上流が 2 回
/// 受けた行があれば、表を出して落ちる
fn run_matrix(kinds: &[Kind], cases: &[(u16, Close)], ktls: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let flags: Flags = Arc::default();
    let hits: Hits = Arc::default();
    let up = spawn_early_upstream(None, flags.clone(), hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_early_upstream(Some(tls_config), flags.clone(), hits.clone());

    let mut listeners = listeners_toml(ports, &cert, &key);
    if ktls {
        listeners = listeners.replace(
            "ktls_enabled = false",
            "ktls_enabled = true\nktls_fallback_enabled = false",
        );
    }
    let mut config = format!("{listeners}\n[prometheus]\nenabled = true\n");
    let mut rows = Vec::new();
    for kind in kinds {
        for &(status, close) in cases {
            let i = rows.len();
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
[upstreams."b851u{i}"]
{server}
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 60, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/u{i}/*"
[route.action]
type = "Proxy"
upstream = "b851u{i}"
[route.security]
max_request_body_size = 268435456
max_chunked_body_size = 268435456
{extra}
"#,
                extra = kind.route_extra,
            ));
            rows.push((*kind, status, close));
        }
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut results = Vec::new();
    for (i, &(kind, status, close)) in rows.iter().enumerate() {
        let case = format!("case{i}x");
        let path = format!("/u{i}/{case}-{status}-{}", close.name());
        let flags = flags.clone();
        let got = rt.block_on(async {
            if kind.h2 {
                h2_post(ports, path, case, flags).await
            } else {
                h1_request(kind, ports, path, case, flags).await
            }
        });
        results.push(got);
    }
    // 中継の結果の記録は応答を書いた後なので、少し待ってから読む
    std::thread::sleep(Duration::from_secs(1));
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    let mut table = String::new();
    let mut bad = 0;
    for (i, ((kind, status, close), got)) in rows.iter().zip(&results).enumerate() {
        let opened = metrics.contains(&format!(
            "veil_circuit_breaker_open_total{{upstream=\"b851u{i}\"}}"
        ));
        let case = format!("case{i}x-");
        let seen = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(&case))
            .count();
        let ok = matches!(got, Ok((s, b)) if s == status && b == "early") && !opened && seen == 1;
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | {status} {} | client={got:?} counted_as_failure={opened} upstream_requests={seen}\n",
            if ok { "ok " } else { "BAD" },
            kind.name,
            close.name(),
        ));
    }
    // 緑の回でも表をログに残す
    let _ = writeln!(std::io::stderr().lock(), "b851 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}

const EARLY: [(u16, Close); 3] = [(413, Close::Rst), (413, Close::Linger), (401, Close::Rst)];

fn h1_kinds() -> Vec<Kind> {
    vec![
        PLAIN,
        Kind {
            name: "h1 plain chunked -> http (userspace)",
            chunked: true,
            ..PLAIN
        },
        Kind {
            name: "h1 plain -> http (compression, userspace)",
            route_extra: "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 100",
            headers: "Accept-Encoding: gzip\r\n",
            ..PLAIN
        },
        Kind {
            name: "h1 plain -> http (buffering=full)",
            route_extra: "[route.buffering]\nmode = \"full\"",
            ..PLAIN
        },
        Kind {
            name: "h1 tls -> http",
            client_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h1 plain -> https",
            upstream_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h1 tls -> https",
            client_tls: true,
            upstream_tls: true,
            ..PLAIN
        },
    ]
}

fn h2_kinds() -> Vec<Kind> {
    vec![
        Kind {
            name: "h2 -> http",
            h2: true,
            client_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h2 -> https(h1)",
            h2: true,
            client_tls: true,
            upstream_tls: true,
            ..PLAIN
        },
    ]
}

#[test]
fn b851_h1_client_gets_the_early_response() {
    run_matrix(&h1_kinds(), &EARLY, false);
}

#[test]
fn b851_h2_client_gets_the_early_response() {
    run_matrix(&h2_kinds(), &EARLY, false);
}

#[test]
fn b851_ktls_gets_the_early_response() {
    if !ktls_case_runs() {
        return;
    }
    let kinds = [
        Kind {
            name: "h1 ktls -> http (splice)",
            client_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h1 ktls -> https (ktls upstream)",
            client_tls: true,
            upstream_tls: true,
            ..PLAIN
        },
        Kind {
            name: "h2 ktls -> https (ktls upstream)",
            h2: true,
            client_tls: true,
            upstream_tls: true,
            ..PLAIN
        },
    ];
    run_matrix(&kinds, &EARLY, true);
}

/// 上流が残りの本文を全部読み捨てる形（書き込みが失敗しない）。退行の守り
#[test]
fn b851_upstream_that_drains_the_body_gets_the_response_relayed() {
    let mut kinds = h1_kinds();
    kinds.extend(h2_kinds());
    run_matrix(&kinds, &[(413, Close::Drain)], false);
}

/// HTTP/2 の上流（h2c）が本文の途中で 413 を返し、残りを読まない（RST_STREAM(NO_ERROR)）形は中継する
#[test]
fn b851_h2c_upstream_early_response_is_relayed() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let flags: Flags = Arc::default();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let up = l.local_addr().unwrap().port();
    let up_flags = flags.clone();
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
                let _ = tcp.set_nodelay(true);
                let flags = up_flags.clone();
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        let flags = flags.clone();
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            let _ = body.data().await;
                            let resp = http::Response::builder()
                                .status(413)
                                .header("content-length", 5)
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let _ = send.send_data(Bytes::from_static(b"early"), true);
                            }
                            drop(body);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            flags.lock().unwrap().insert("case0x".to_string());
                        });
                    }
                });
            }
        });
    });
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b851c"]
servers = [{{ url = "http://127.0.0.1:{up}", use_h2c = true }}]
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 60, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/c/*"
[route.action]
type = "Proxy"
upstream = "b851c"
[route.security]
max_request_body_size = 268435456
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let got = rt.block_on(h2_post(
        ports,
        "/c/early".to_string(),
        "case0x".to_string(),
        flags,
    ));
    assert_eq!(got, Ok((413, "early".to_string())), "{}", veil.log());
    std::thread::sleep(Duration::from_secs(1));
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert!(
        !metrics.contains("veil_circuit_breaker_open_total{upstream=\"b851c\"}"),
        "{metrics}"
    );
}
