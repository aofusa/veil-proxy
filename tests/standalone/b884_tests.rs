//! B-884: HTTP/1.1 の上流の 1xx（100 Continue・103 Early Hints）を、HTTP/2 の下流へ最終の応答として中継しないこと。
//!
//! 偽の上流は要求を読み切ってから、パスの末尾の筋書きに沿って 1xx と応答を書き、接続を開いたまま次の要求を待つ
//! （プールで使い回される）。本文に筋書きと要求の番号を入れ、前の要求の応答が届く取り違えも見分ける。
//!
//! 本文を流す経路の行は、DATA を 2 つに分け、1 つ目で上流へ見出しが届いたのを確かめてから 2 つ目（END_STREAM）を送る
//! （1 つの DATA + END_STREAM は溜める経路へ回る。F-298）。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 上流が受けた要求
struct Hit {
    /// 上流の接続の番号（accept の順）
    conn: usize,
    path: String,
    chunked: bool,
}

type Hits = Arc<Mutex<Vec<Hit>>>;

/// 上流が受けた要求がクライアントの `path` の要求か（上流へのパスはルートの接頭辞が落ちるので、末尾で見る。末尾は要求ごとに違う）
fn is_for(hit: &Hit, path: &str) -> bool {
    hit.path.rsplit('/').next() == path.rsplit('/').next()
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n";
const SWITCHING: &str = "HTTP/1.1 101 Switching Protocols\r\n\r\n";
const CONTINUE: &str = "HTTP/1.1 100 Continue\r\n\r\n";

/// 応答の本文（複数回の読みにまたがる大きさ）
fn body_of(token: &str) -> String {
    format!("[{token}]").repeat(4000)
}

/// 見出しを読んで記録し、本文を区切りどおりに読み切って、要求のパスを返す
fn read_request(up: &mut dyn ReadWrite, conn: usize, hits: &Hits) -> Option<String> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match up.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let path = head.split(' ').nth(1)?.to_string();
    let chunked = head.contains("transfer-encoding: chunked");
    hits.lock().unwrap().push(Hit {
        conn,
        path: path.clone(),
        chunked,
    });
    if chunked {
        let mut body = Vec::new();
        while !body.ends_with(b"0\r\n\r\n") {
            match up.read(&mut one) {
                Ok(1) => body.push(one[0]),
                _ => return None,
            }
        }
    } else if let Some(len) = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        let mut body = vec![0u8; len];
        up.read_exact(&mut body).ok()?;
    }
    Some(path)
}

fn serve(mut up: Box<dyn ReadWrite>, conn: usize, hits: Hits) {
    let send = |up: &mut Box<dyn ReadWrite>, data: &[u8]| {
        up.write_all(data).and_then(|()| up.flush()).is_ok()
    };
    let pause = || std::thread::sleep(Duration::from_millis(50));
    while let Some(path) = read_request(&mut *up, conn, &hits) {
        let token = path.rsplit('/').next().unwrap_or("").to_string();
        let scenario = token.split('-').next().unwrap_or("");
        let body = body_of(&token);
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        // 101 の後の本物の応答。直す前は、この前に同じ接続が次の要求へ使われる（それが見えるように長めに空ける）
        let late = || std::thread::sleep(Duration::from_millis(300));
        let sent = match scenario {
            "ok" => send(&mut up, ok.as_bytes()),
            "switch" => {
                send(&mut up, SWITCHING.as_bytes()) && {
                    late();
                    send(&mut up, ok.as_bytes())
                }
            }
            "contswitch" => {
                send(&mut up, CONTINUE.as_bytes()) && {
                    pause();
                    send(&mut up, SWITCHING.as_bytes()) && {
                        late();
                        send(&mut up, ok.as_bytes())
                    }
                }
            }
            "onewrite" => send(&mut up, format!("{EARLY_HINTS}{ok}").as_bytes()),
            "split" => {
                send(&mut up, EARLY_HINTS.as_bytes()) && {
                    pause();
                    send(&mut up, ok.as_bytes())
                }
            }
            "continue" => {
                send(&mut up, CONTINUE.as_bytes()) && {
                    pause();
                    send(&mut up, ok.as_bytes())
                }
            }
            "two" => {
                send(&mut up, CONTINUE.as_bytes()) && {
                    pause();
                    send(&mut up, EARLY_HINTS.as_bytes()) && {
                        pause();
                        send(&mut up, ok.as_bytes())
                    }
                }
            }
            "chunked" => send(
                &mut up,
                format!(
                    "{EARLY_HINTS}HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            ),
            "close" => {
                send(&mut up, EARLY_HINTS.as_bytes());
                return;
            }
            // 1xx だけを上限を超えて送り続け、接続は開いたままにする
            "flood" => {
                let one = format!(
                    "HTTP/1.1 103 Early Hints\r\nX-Pad: {}\r\n\r\n",
                    "p".repeat(1000)
                );
                send(&mut up, one.repeat(128).as_bytes());
                std::thread::sleep(Duration::from_secs(60));
                return;
            }
            _ => return,
        };
        if !sent {
            return;
        }
    }
}

fn spawn_upstream(tls: Option<Arc<rustls::ServerConfig>>, hits: Hits) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        // 平文と TLS の上流で接続の番号が重ならないように、ポートを上の桁にする
        let mut conn = usize::from(port) << 32;
        for s in incoming {
            let Ok(s) = s else { continue };
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
            let up: Box<dyn ReadWrite> = match &tls {
                Some(config) => {
                    let Ok(c) = rustls::ServerConnection::new(config.clone()) else {
                        continue;
                    };
                    Box::new(rustls::StreamOwned::new(c, s))
                }
                None => Box::new(s),
            };
            let hits = hits.clone();
            conn += 1;
            std::thread::spawn(move || serve(up, conn, hits));
        }
    });
    port
}

/// 本文の送り方
#[derive(Clone, Copy, PartialEq)]
enum Body {
    None,
    /// 1 つの DATA + END_STREAM（溜める経路）
    Whole,
    /// 2 つの DATA（流す経路。上流に見出しが届いてから 2 つ目を送る）
    Split,
}

/// HTTP/2（TLS）の接続 `client` の次のストリームで要求を 1 つ送る
async fn h2_send_one(
    client: h2::client::SendRequest<Bytes>,
    port: u16,
    path: &str,
    body: Body,
    hits: &Hits,
) -> Result<(u16, String), String> {
    let method = if body == Body::None { "GET" } else { "POST" };
    let req = h2_request(true, port, method, path, &[]);
    let mut client = client.ready().await.map_err(|e| e.to_string())?;
    let (response, mut stream) = client
        .send_request(req, body == Body::None)
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(Duration::from_secs(45), async {
        if body != Body::None {
            stream
                .send_data(Bytes::from_static(b"request "), false)
                .and_then(|()| {
                    if body == Body::Whole {
                        stream.send_data(Bytes::from_static(b"body"), true)
                    } else {
                        Ok(())
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        if body == Body::Split {
            while !hits.lock().unwrap().iter().any(|h| is_for(h, path)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            stream
                .send_data(Bytes::from_static(b"body"), true)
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
        Ok((status, String::from_utf8_lossy(&got).into_owned()))
    })
    .await
    .unwrap_or_else(|_| Err("no response in 45 s".to_string()))
}

/// 表に出す形（本文は長さと先頭だけ）
fn short(got: &Result<(u16, String), String>) -> Result<(u16, usize, String), String> {
    got.as_ref()
        .map(|(s, b)| (*s, b.len(), b.chars().take(24).collect()))
        .map_err(Clone::clone)
}

/// 平文と TLS の偽の上流、ルート `/p/*`（http）・`/s/*`（https）・`/f/*`（http、`buffering = "full"`）の veil
fn start(dir: &std::path::Path) -> (Ports, Hits, VeilProcess) {
    let (cert, key) = write_self_signed(dir);
    let ports = Ports::alloc();
    let hits: Hits = Arc::default();
    let up = spawn_upstream(None, hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir);
    let tls_up = spawn_upstream(Some(tls_config), hits.clone());
    let config = format!(
        r#"{listeners}
[upstreams."b884p"]
servers = ["http://127.0.0.1:{up}"]

[upstreams."b884s"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"

[[route]]
[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
upstream = "b884p"

[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
upstream = "b884s"

[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "Proxy"
upstream = "b884p"
[route.buffering]
mode = "full"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir, ports, &config);
    (ports, hits, veil)
}

/// HTTP/2 の下流 → HTTP/1.1 の上流（平文・TLS、本文なし・流す本文・溜める本文）で、1xx の後の最終の応答が届く。
/// 1xx の後に上流が閉じる・1xx が上限を超えて続く場合は 502
#[test]
fn b884_h2_client_gets_the_final_response_after_interim_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, hits, veil) = start(dir.path());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // （経路の名前, ルート, 本文の送り方）
    const KINDS: [(&str, &str, Body); 5] = [
        ("GET -> http", "p", Body::None),
        ("GET -> https", "s", Body::None),
        ("POST streaming -> http", "p", Body::Split),
        ("POST streaming -> https", "s", Body::Split),
        ("POST buffering=full -> http", "f", Body::Whole),
    ];
    let mut rows = Vec::new();
    for (i, kind) in KINDS.iter().enumerate() {
        for scenario in ["onewrite", "split", "continue", "two", "chunked", "close"] {
            rows.push((*kind, format!("{scenario}-{i}"), scenario != "close"));
        }
    }
    rows.push((KINDS[0], "flood-0".to_string(), false));
    rows.push((KINDS[2], "flood-2".to_string(), false));

    let mut table = String::new();
    let mut bad = 0;
    for ((name, route, body), token, expect_ok) in rows {
        let path = format!("/{route}/{token}");
        let got = rt.block_on(async {
            let client = h2_connect(true, ports.tls).await?;
            h2_send_one(client, ports.tls, &path, body, &hits).await
        });
        // 流す経路は chunked で、溜める経路は長さを付けて上流へ送る
        let (seen, chunked) = {
            let hits = hits.lock().unwrap();
            let mine = hits.iter().filter(|h| is_for(h, &path));
            (mine.clone().count(), mine.clone().any(|h| h.chunked))
        };
        let ok = match &got {
            Ok((200, b)) => expect_ok && *b == body_of(&token),
            Ok((502, _)) => !expect_ok,
            _ => false,
        };
        // 同じ筋書きの名前を経路ごとに使い分けているので、上流が受けた要求は 1 件（再送しない）
        let ok = ok && seen == 1 && chunked == (body == Body::Split);
        bad += usize::from(!ok);
        let got = short(&got);
        table.push_str(&format!(
            "{} | {name} | {token} | client={got:?} upstream_requests={seen} chunked={chunked}\n",
            if ok { "ok " } else { "BAD" },
        ));
    }
    // 緑の回でも表をログに残す
    let _ = writeln!(std::io::stderr().lock(), "b884 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}

/// 頼んでいない 101 を返す上流（本物の 200 は後の書き込み）は 502 で、その接続は次の要求に使わない。
/// 次の要求（同じ HTTP/2 の接続の次のストリームと、別の接続）は自分の応答を受ける
#[test]
fn b884_unrequested_101_is_502_and_the_connection_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let (ports, hits, veil) = start(dir.path());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut table = String::new();
    let mut bad = 0;
    for (route, scenario) in [("p", "switch"), ("s", "switch"), ("p", "contswitch")] {
        let first = format!("/{route}/{scenario}-{route}");
        let same = format!("/{route}/ok-same{scenario}{route}");
        let other = format!("/{route}/ok-other{scenario}{route}");
        let got = rt.block_on(async {
            let client = h2_connect(true, ports.tls).await?;
            let mut got = Vec::new();
            for path in [&first, &same] {
                got.push(h2_send_one(client.clone(), ports.tls, path, Body::None, &hits).await);
            }
            let client = h2_connect(true, ports.tls).await?;
            got.push(h2_send_one(client, ports.tls, &other, Body::None, &hits).await);
            Ok::<_, String>(got)
        });
        let got = got.unwrap_or_else(|e| panic!("{e}\n{}", veil.log()));
        let conn_of = |path: &str| {
            let hits = hits.lock().unwrap();
            hits.iter().find(|h| is_for(h, path)).map(|h| h.conn)
        };
        let switched = conn_of(&first);
        for (path, got) in [&first, &same, &other].into_iter().zip(&got) {
            let conn = conn_of(path);
            let ok = if path == &first {
                matches!(got, Ok((502, _)))
            } else {
                let token = path.rsplit('/').next().unwrap_or("");
                matches!(got, Ok((200, b)) if *b == body_of(token)) && conn != switched
            };
            bad += usize::from(!ok);
            table.push_str(&format!(
                "{} | {path} | client={:?} upstream_conn={conn:?}\n",
                if ok { "ok " } else { "BAD" },
                short(got),
            ));
        }
    }
    let _ = writeln!(std::io::stderr().lock(), "b884 101 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}
