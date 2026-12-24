//! B-911: 要求の本文を上流へ送っている途中で、上流が早い応答（413）を返す・切断したとき、次の書き込みの失敗を待たずに
//! 気づくこと。
//!
//! クライアントは見出しと本文の 1 塊だけを送って止まる。偽の上流はその塊を**読み切ってから**応答するので、閉じても RST で
//! なく FIN になり（どの OS でも）、veil の書き込みは失敗しない。気づかなければ、本文の期限（30 秒）で切られる。
//!
//! 速いクライアントと読まない上流の組（`jam`・`jamlate`）では、veil は上流への書き込みで詰まり、本文を待たない。詰まった書き込みの
//! 間に届く応答にも気づくこと（気づかなければ書き込みの期限の 30 秒）。
//!
//! 誤りでない早い応答（2xx・3xx）は上りを止めない: 上流が本文を読み続けるなら、送り切ってから応答を返し、両側の接続を使い回す。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 最初に送る本文の量（HTTP/2 の 1 フレームに入る）
const FIRST: usize = 16 * 1024;
/// 続きを送る筋書きで、後から送る本文の量
const REST: usize = 48 * 1024;
/// 書き込みを詰まらせる筋書きの本文の量（veil の送信バッファと上流の受信バッファの和を超える）
const JAM: usize = 16 * 1024 * 1024;
/// 続きを送るまでの間。veil は 1 秒を超えて待った上りで上流を見る（epoll は直ちに）ので、それより長くする
const PAUSE: Duration = Duration::from_millis(1500);
/// 早い応答が届くまでの上限。全部の行を 1 スレッドのクライアントで並べて流すので、経過には他の行の送る準備（16 MiB の本文）の
/// 待ちも入り、試験の全部を並べて回すと揺れる（Linux の 5 秒では足りなかった。B-1042）。気づかないときは書き込みの期限の
/// 30 秒で、[`GIVE_UP`] まで応答が来ないので、この長さでも見分けられる
const SOON: Duration = Duration::from_secs(10);
/// クライアントが諦めるまで（本文の期限の 30 秒より短い）
const GIVE_UP: Duration = Duration::from_secs(12);

/// probe: 共通の起点からの経過を出す
fn mark(what: &str) {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let ms = EPOCH.get_or_init(Instant::now).elapsed().as_millis();
    let _ = writeln!(std::io::stderr().lock(), "b1042 t={ms}ms {what}");
}

/// 本文の最初の塊を読み切った後の、偽の上流の動き
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    /// 413 を書いて閉じる（FIN）
    Fin,
    /// `connection: close` の無い 413 を書き、閉じず、読まない
    Stall,
    /// `Stall` と同じ。クライアントは止まらずに [`JAM`] を送り、上流の受信バッファは小さい（veil は書き込みで詰まる）
    Jam,
    /// `Jam` で、413 は書き込みが詰まった後（[`PAUSE`] の後）に書く
    JamLate,
    /// 応答せずに閉じる（FIN）
    Gone,
    /// 100・103 を書き、しばらくして 413 を書いて止まる
    InterimThenEarly,
    /// 100・103 を書いて本文の残りを待ち、読み切ったら受けた量を 200 で返す
    InterimThenBody,
    /// `connection: close` の無い 200 をすぐ書き、本文を最後まで読み、同じ接続で次の要求を待つ
    EarlyOk,
    /// 302 で `EarlyOk` と同じ
    EarlyRedirect,
}

impl Act {
    const ALL: [(Act, &'static str); 9] = [
        (Act::Fin, "fin"),
        (Act::Stall, "stall"),
        (Act::Jam, "jam"),
        (Act::JamLate, "jamlate"),
        (Act::Gone, "gone"),
        (Act::InterimThenEarly, "interimearly"),
        (Act::InterimThenBody, "interimbody"),
        (Act::EarlyOk, "earlyok"),
        (Act::EarlyRedirect, "earlyredirect"),
    ];

    fn name(self) -> &'static str {
        Act::ALL.iter().find(|a| a.0 == self).unwrap().1
    }

    /// クライアントが止まらずに送る
    fn jams(self) -> bool {
        matches!(self, Act::Jam | Act::JamLate)
    }

    /// 上りを止めない早い応答のステータス
    fn carried(self) -> Option<u16> {
        match self {
            Act::EarlyOk => Some(200),
            Act::EarlyRedirect => Some(302),
            _ => None,
        }
    }
}

/// 上流が受けた要求
struct Hit {
    /// 上流の接続の番号
    conn: usize,
    path: String,
    /// 読み終えた本文の量
    body: usize,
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

/// パス `…/case<N>x-<動き>` の要求を受ける上流（GET は 200）。真なら同じ接続で次の要求を待つ
fn serve(s: &mut dyn ReadWrite, conn: usize, hits: &Mutex<Vec<Hit>>) -> std::io::Result<bool> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut one)?;
        head.push(one[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    let hit = {
        let mut hits = hits.lock().unwrap();
        hits.push(Hit {
            conn,
            path: path.clone(),
            body: 0,
        });
        hits.len() - 1
    };
    let got = |n: usize| hits.lock().unwrap()[hit].body += n;
    let send =
        |s: &mut dyn ReadWrite, text: &str| s.write_all(text.as_bytes()).and_then(|()| s.flush());
    if head.starts_with("GET ") {
        send(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        )?;
        return Ok(false);
    }
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    read_body(s, chunked, FIRST, false)?;
    got(FIRST);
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
        )?,
        Act::Gone => {}
        Act::Stall | Act::Jam | Act::JamLate | Act::InterimThenEarly => {
            if act == Act::InterimThenEarly {
                send(s, interim)?;
            }
            if matches!(act, Act::InterimThenEarly | Act::JamLate) {
                std::thread::sleep(PAUSE);
            }
            send(s, "HTTP/1.1 413 Early\r\nContent-Length: 5\r\n\r\nearly")?;
            mark(&format!("upstream sent 413 {path}"));
            std::thread::sleep(Duration::from_secs(60));
        }
        Act::InterimThenBody => {
            send(s, interim)?;
            read_body(s, chunked, REST, true)?;
            got(REST);
            send(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfull",
            )?;
        }
        Act::EarlyOk | Act::EarlyRedirect => {
            let status = if act == Act::EarlyOk {
                "200 OK"
            } else {
                "302 Found\r\nLocation: /elsewhere"
            };
            send(
                s,
                &format!("HTTP/1.1 {status}\r\nContent-Length: 5\r\n\r\nearly"),
            )?;
            read_body(s, chunked, REST, true)?;
            got(REST);
            return Ok(true);
        }
    }
    Ok(false)
}

/// 1 つの接続の要求を順に受ける
fn serve_all(s: &mut dyn ReadWrite, conn: usize, hits: &Mutex<Vec<Hit>>) {
    while let Ok(true) = serve(s, conn, hits) {}
}

fn spawn_upstream(
    tls: Option<Arc<rustls::ServerConfig>>,
    small_window: bool,
    hits: Arc<Mutex<Vec<Hit>>>,
) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    if small_window {
        // 受け付けた接続が引き継ぐ
        let size: libc::c_int = 16 * 1024;
        // SAFETY: fd は `l` が開いている。値は呼び出しの間生きる `c_int` で、長さはその型の大きさ
        let rc = unsafe {
            libc::setsockopt(
                l.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "SO_RCVBUF: {}", std::io::Error::last_os_error());
    }
    std::thread::spawn(move || {
        for (conn, s) in l.incoming().enumerate() {
            let Ok(mut s) = s else { continue };
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
            let (tls, hits) = (tls.clone(), hits.clone());
            std::thread::spawn(move || match tls {
                Some(config) => {
                    let Ok(c) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut s = rustls::StreamOwned::new(c, s);
                    serve_all(&mut s, conn, &hits);
                    s.conn.send_close_notify();
                    let _ = s.flush();
                }
                None => serve_all(&mut s, conn, &hits),
            });
        }
    });
    port
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// クライアントが受けた応答のステータスと本文と、同じ接続で続けた GET のステータス
type Reply = (u16, String, Option<u16>);

/// クライアントが本文の最初の塊の後にすること
struct Then {
    /// 残りの本文を 2 つに分け、それぞれ間（[`PAUSE`]・200 ミリ秒）を空けて送る
    rest: bool,
    /// 残りの本文（[`JAM`]）を止まらずに送り、送りながら応答を待つ
    jam: bool,
    /// 応答の後、同じ接続で送る GET のパス
    next: Option<String>,
}

/// `Content-Length` の応答を 1 つ読む
async fn h1_response(rd: &mut (impl AsyncRead + Unpin)) -> Result<(u16, String), String> {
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

/// HTTP/1.1 で本文の最初の塊を送り、`then` の続きをして応答を待つ
async fn h1_post(kind: Kind, ports: Ports, path: String, then: Then) -> Result<Reply, String> {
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
        let rest = if then.jam { JAM } else { REST };
        format!("Content-Length: {}", FIRST + rest)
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
    if then.rest {
        tokio::time::sleep(PAUSE).await;
        wr.write_all(&frame(REST / 2))
            .await
            .map_err(|e| e.to_string())?;
        wr.flush().await.map_err(|e| e.to_string())?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut tail = frame(REST - REST / 2);
        if kind.chunked {
            tail.extend_from_slice(b"0\r\n\r\n");
        }
        wr.write_all(&tail).await.map_err(|e| e.to_string())?;
        wr.flush().await.map_err(|e| e.to_string())?;
    }
    let (status, body) = if then.jam {
        let flood = async {
            // 応答の後に veil が閉じると失敗する
            let before = Instant::now();
            let big = frame(JAM);
            mark(&format!("frame(JAM) took {:?} {path}", before.elapsed()));
            let _ = wr.write_all(&big).await;
            let _ = wr.flush().await;
            std::future::pending::<()>().await;
        };
        tokio::select! {
            r = h1_response(&mut rd) => r?,
            () = flood => unreachable!(),
        }
    } else {
        h1_response(&mut rd).await?
    };
    let mut next = None;
    if let Some(path) = then.next {
        let get = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        wr.write_all(get.as_bytes())
            .await
            .map_err(|e| format!("next request: {e}"))?;
        wr.flush().await.map_err(|e| format!("next request: {e}"))?;
        let r = h1_response(&mut rd).await;
        next = Some(r.map_err(|e| format!("next request: {e}"))?.0);
    }
    Ok((status, body, next))
}

/// [`h1_post`] の HTTP/2（TLS）の版
async fn h2_post(ports: Ports, path: String, then: Then) -> Result<Reply, String> {
    let client = h2_connect(true, ports.tls).await?;
    let req = h2_request(true, ports.tls, "POST", &path, &[]);
    let mut client = client.ready().await.map_err(|e| e.to_string())?;
    let (response, mut stream) = client.send_request(req, false).map_err(|e| e.to_string())?;
    stream
        .send_data(Bytes::from(vec![b'a'; FIRST]), false)
        .map_err(|e| e.to_string())?;
    if then.rest {
        // RST_STREAM が届いていれば `send_data` が失敗する
        tokio::time::sleep(PAUSE).await;
        stream
            .send_data(Bytes::from(vec![b'a'; REST / 2]), false)
            .map_err(|e| e.to_string())?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        stream
            .send_data(Bytes::from(vec![b'a'; REST - REST / 2]), true)
            .map_err(|e| e.to_string())?;
    }
    if then.jam {
        stream
            .send_data(Bytes::from(vec![b'a'; JAM]), true)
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
    let mut next = None;
    if let Some(path) = then.next {
        let req = h2_request(true, ports.tls, "GET", &path, &[]);
        let mut client = client.ready().await.map_err(|e| e.to_string())?;
        let (response, _) = client.send_request(req, true).map_err(|e| e.to_string())?;
        let response = response.await.map_err(|e| format!("next request: {e}"))?;
        next = Some(response.status().as_u16());
    }
    Ok((status, String::from_utf8_lossy(&got).into_owned(), next))
}

type Outcome = (Result<Reply, String>, Duration);

/// 経路 × 上流の動きの全部の行を並べて流し、表にする。1 行でも期待と違えば表を出して落ちる
fn run_matrix(kinds: &[Kind], acts: &[Act], ktls: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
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
    for (i, (kind, act)) in rows.iter().enumerate() {
        // 上流のアドレスは行ごとに分ける（接続のプールはアドレスごとなので、同じにするとほかの行の要求が接続を使う）
        let up = spawn_upstream(
            kind.upstream_tls.then(|| tls_config.clone()),
            act.jams(),
            hits.clone(),
        );
        let server = if kind.upstream_tls {
            format!(
                "servers = [\"https://127.0.0.1:{up}\"]\ntls_ca = \"{}\"",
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
                let then = Then {
                    rest: act == Act::InterimThenBody || act.carried().is_some(),
                    jam: act.jams(),
                    next: act.carried().map(|_| format!("/u{i}/next{i}x")),
                };
                tokio::spawn(async move {
                    let started = Instant::now();
                    let label = path.clone();
                    mark(&format!("client start {label}"));
                    let post = async {
                        if kind.h2 {
                            h2_post(ports, path, then).await
                        } else {
                            h1_post(kind, ports, path, then).await
                        }
                    };
                    let r = tokio::time::timeout(GIVE_UP, post)
                        .await
                        .unwrap_or_else(|_| Err(format!("no response in {GIVE_UP:?}")));
                    mark(&format!("client done {label}"));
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
        // 要求ごとの（上流の接続, 読み終えた本文の量）
        let find = |name: String| -> Vec<(usize, usize)> {
            let hits = hits.lock().unwrap();
            hits.iter()
                .filter(|h| h.path.contains(&name))
                .map(|h| (h.conn, h.body))
                .collect()
        };
        let posts = find(format!("case{i}x-"));
        let nexts = find(format!("next{i}x"));
        let expected = match act {
            Act::Fin | Act::Stall | Act::Jam | Act::JamLate | Act::InterimThenEarly => {
                matches!(got, Ok((413, b, _)) if b == "early") && !failed
            }
            Act::Gone => matches!(got, Ok((502, ..))) && failed,
            Act::InterimThenBody => matches!(got, Ok((200, b, _)) if b == "full") && !failed,
            // 本文は全部届き、クライアントの接続も上流の接続も次の要求に使える（HTTP/2 の下流から本文を流す要求は、上流の
            // 接続を要求ごとに張るので、上流の側は見ない）
            Act::EarlyOk | Act::EarlyRedirect => {
                matches!(got, Ok((status, b, Some(200))) if Some(*status) == act.carried() && b == "early")
                    && !failed
                    && matches!(posts[..], [(_, body)] if body == FIRST + REST)
                    && nexts.len() == 1
                    && (kind.h2 || nexts[0].0 == posts[0].0)
            }
        };
        // 本文を送り切っていない上流の接続（閉じておらず、もう読まない）を、次の要求に使い回さない
        let next = (*act == Act::Stall || act.jams()).then(|| {
            http1_get(ports.clear, &format!("/u{i}/get"))
                .map(|r| r.status)
                .map_err(|e| e.to_string())
        });
        let ok =
            expected && *elapsed < SOON && posts.len() == 1 && matches!(next, None | Some(Ok(200)));
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | {} | client={got:?} after {elapsed:?} counted_as_failure={failed} \
             upstream_requests={posts:?} next_upstream_requests={nexts:?} next={next:?}\n",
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

/// クライアントが送り続け、上流への書き込みが詰まっている間も気づく。早い応答は詰まる前（`Jam`）と後（`JamLate`）
#[test]
fn b911_early_response_is_relayed_while_the_upload_is_jammed() {
    run_matrix(&kinds(), &[Act::Jam, Act::JamLate], false);
}

/// 1xx では上りを止めない
#[test]
fn b911_interim_responses_do_not_stop_the_upload() {
    run_matrix(&kinds(), &[Act::InterimThenBody], false);
}

/// 誤りでない早い応答（2xx）では上りを止めない。上流が本文を読み続けるなら、全部届き、接続も使い回せる
#[test]
fn b911_early_success_does_not_cut_the_upload() {
    run_matrix(&kinds(), &[Act::EarlyOk], false);
}

/// 3xx も同じ
#[test]
fn b911_early_redirect_does_not_cut_the_upload() {
    let kinds: Vec<Kind> = kinds()
        .into_iter()
        .filter(|k| k.name == PLAIN.name || k.name == "h2 -> https")
        .collect();
    assert_eq!(kinds.len(), 2);
    run_matrix(&kinds, &[Act::EarlyRedirect], false);
}

fn tls_kinds() -> Vec<Kind> {
    kinds()
        .into_iter()
        .filter(|k| k.client_tls || k.upstream_tls)
        .collect()
}

/// kTLS の書き込みが詰まっている間も気づく
#[test]
fn b911_ktls_early_response_while_the_upload_is_jammed() {
    if !ktls_case_runs() {
        return;
    }
    run_matrix(&tls_kinds(), &[Act::Jam, Act::JamLate], true);
}

/// kTLS の上流（TLS 1.3 のセッションチケットは制御のレコードとして届く）
#[test]
fn b911_ktls_early_and_interim_responses() {
    if !ktls_case_runs() {
        return;
    }
    run_matrix(
        &tls_kinds(),
        &[
            Act::Fin,
            Act::Stall,
            Act::InterimThenEarly,
            Act::InterimThenBody,
            Act::EarlyOk,
        ],
        true,
    );
}
