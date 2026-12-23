//! B-884: HTTP/1.1 の上流の 1xx（100 Continue・103 Early Hints）を、HTTP/2 の下流へ最終の応答として中継しないこと。
//!
//! 偽の上流は要求を読み切ってから、パスの末尾の筋書きに沿って 1xx と応答を書き、接続を開いたまま次の要求を待つ
//! （プールで使い回される）。本文に筋書きと要求の番号を入れ、前の要求の応答が届く取り違えも見分ける。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Hits = Arc<Mutex<Vec<String>>>;

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n";
const CONTINUE: &str = "HTTP/1.1 100 Continue\r\n\r\n";

/// 応答の本文（複数回の読みにまたがる大きさ）
fn body_of(token: &str) -> String {
    format!("[{token}]").repeat(4000)
}

/// 見出しを読み、本文を区切りどおりに読み切って、要求のパスを返す
fn read_request(up: &mut dyn ReadWrite) -> Option<String> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match up.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    if head.contains("transfer-encoding: chunked") {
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
    head.split(' ').nth(1).map(str::to_string)
}

fn serve(mut up: Box<dyn ReadWrite>, hits: Hits) {
    let send = |up: &mut Box<dyn ReadWrite>, data: &[u8]| {
        up.write_all(data).and_then(|()| up.flush()).is_ok()
    };
    let pause = || std::thread::sleep(Duration::from_millis(50));
    while let Some(path) = read_request(&mut *up) {
        hits.lock().unwrap().push(path.clone());
        let token = path.rsplit('/').next().unwrap_or("").to_string();
        let scenario = token.split('-').next().unwrap_or("");
        let body = body_of(&token);
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let sent = match scenario {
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
    std::thread::spawn(move || {
        for s in l.incoming() {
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
            std::thread::spawn(move || serve(up, hits));
        }
    });
    port
}

/// HTTP/2（TLS）の要求を 1 つ送る。`body` が在れば HEADERS に END_STREAM を付けずに本文を送る
async fn h2_send_one(port: u16, path: &str, body: bool) -> Result<(u16, String), String> {
    let client = h2_connect(true, port).await?;
    let method = if body { "POST" } else { "GET" };
    let req = h2_request(true, port, method, path, &[]);
    let mut client = client.ready().await.map_err(|e| e.to_string())?;
    let (response, mut stream) = client.send_request(req, !body).map_err(|e| e.to_string())?;
    if body {
        stream
            .send_data(Bytes::from_static(b"request body"), true)
            .map_err(|e| e.to_string())?;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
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

/// HTTP/2 の下流 → HTTP/1.1 の上流（平文・TLS、本文なし・流す本文・溜める本文）で、1xx の後の最終の応答が届く。
/// 1xx の後に上流が閉じる・1xx が上限を超えて続く場合は 502
#[test]
fn b884_h2_client_gets_the_final_response_after_interim_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let hits: Hits = Arc::default();
    let up = spawn_upstream(None, hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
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
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // （経路の名前, ルート, 本文を送るか）
    const KINDS: [(&str, &str, bool); 5] = [
        ("GET -> http", "p", false),
        ("GET -> https", "s", false),
        ("POST streaming -> http", "p", true),
        ("POST streaming -> https", "s", true),
        ("POST buffering=full -> http", "f", true),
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
        let got = rt.block_on(h2_send_one(ports.tls, &path, body));
        let seen = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with(&format!("/{token}")))
            .count();
        let ok = match &got {
            Ok((200, b)) => expect_ok && *b == body_of(&token),
            Ok((502, _)) => !expect_ok,
            _ => false,
        };
        // 同じ筋書きの名前を経路ごとに使い分けているので、上流が受けた要求は 1 件（再送しない）
        let ok = ok && seen == 1;
        bad += usize::from(!ok);
        let short = got.map(|(s, b)| (s, b.len(), b.chars().take(24).collect::<String>()));
        table.push_str(&format!(
            "{} | {name} | {token} | client={short:?} upstream_requests={seen}\n",
            if ok { "ok " } else { "BAD" },
        ));
    }
    // 緑の回でも表をログに残す
    let _ = writeln!(std::io::stderr().lock(), "b884 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}
