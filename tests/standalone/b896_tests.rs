//! B-896: 頼んでいない 101 を返す上流の応答を、HTTP/1.1 の下流へ最終の応答として中継せず、その上流の接続を使い回さないこと。
//!
//! 偽の上流は `101` の後ろに本物の `200` を書く。直す前は、101 がクライアントへ返り、上流の接続がプールへ戻って、後ろの 200 が
//! 次の要求（別のクライアントでも）の応答として届く。中継の 4 経路（splice・圧縮の転送・HTTPS の上流・溜める経路）を
//! それぞれ通し、どの経路を通ったかは 502 の警告の文で確かめる。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 上流が受けた要求の（パス, 接続の番号）
type Hits = Arc<Mutex<Vec<(String, usize)>>>;

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

const SWITCHING: &str = "HTTP/1.1 101 Switching Protocols\r\n\r\n";
const CONTINUE: &str = "HTTP/1.1 100 Continue\r\n\r\n";

fn body_of(token: &str) -> String {
    format!("[{token}]").repeat(100)
}

/// 見出しを 1 つ読む（小文字にする）
fn read_head(s: &mut dyn ReadWrite) -> Option<String> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&head).to_ascii_lowercase())
}

fn serve(mut up: Box<dyn ReadWrite>, conn: usize, hits: Hits) {
    let send = |up: &mut Box<dyn ReadWrite>, data: &[u8]| {
        up.write_all(data).and_then(|()| up.flush()).is_ok()
    };
    // 101 の後の本物の応答。直す前は、この前に同じ接続が次の要求へ使われる（それが見えるように長めに空ける）
    let late = || std::thread::sleep(Duration::from_millis(300));
    while let Some(head) = read_head(&mut *up) {
        let Some(path) = head.split(' ').nth(1) else {
            return;
        };
        hits.lock().unwrap().push((path.to_string(), conn));
        let token = path.rsplit('/').next().unwrap_or("").to_string();
        let body = body_of(&token);
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let sent = match token.split('-').next().unwrap_or("") {
            "ok" => send(&mut up, ok.as_bytes()),
            "switch" => {
                send(&mut up, SWITCHING.as_bytes()) && {
                    late();
                    send(&mut up, ok.as_bytes())
                }
            }
            "contswitch" => {
                send(&mut up, CONTINUE.as_bytes()) && {
                    std::thread::sleep(Duration::from_millis(50));
                    send(&mut up, SWITCHING.as_bytes()) && {
                        late();
                        send(&mut up, ok.as_bytes())
                    }
                }
            }
            "onewrite" => send(&mut up, format!("{SWITCHING}{ok}").as_bytes()),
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

/// HTTP/1.1 の下流の接続（平文か TLS）
fn client(ports: Ports, tls: bool) -> Box<dyn ReadWrite> {
    let port = if tls { ports.tls } else { ports.clear };
    let s = connect_local(port, Duration::from_secs(10)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    if tls {
        let c = rustls::ClientConnection::new(
            Arc::new(tls_client_config(b"http/1.1")),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        Box::new(rustls::StreamOwned::new(c, s))
    } else {
        Box::new(s)
    }
}

/// 要求を 1 つ送り、（状態, 本文, 接続を閉じると言われたか）を読む
fn get(s: &mut dyn ReadWrite, path: &str) -> Result<(u16, String, bool), String> {
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .and_then(|()| s.flush())
        .map_err(|e| e.to_string())?;
    let head = read_head(s).ok_or("no response head")?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|v| v.parse::<u16>().ok())
        .ok_or("bad status line")?;
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).map_err(|e| e.to_string())?;
    let close = head.contains("connection: close");
    Ok((status, String::from_utf8_lossy(&body).into_owned(), close))
}

/// 頼んでいない 101 は 502 で、その上流の接続は次の要求（同じクライアントの接続の次の要求・別のクライアントの接続）に使わない
#[test]
fn b896_unrequested_101_is_502_and_the_connection_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let hits: Hits = Arc::default();
    let up = spawn_upstream(None, hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_upstream(Some(tls_config), hits.clone());
    let config = format!(
        r#"{listeners}
[upstreams."b896p"]
servers = ["http://127.0.0.1:{up}"]

[upstreams."b896s"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"

[[route]]
[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
upstream = "b896p"

[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
upstream = "b896s"

[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "Proxy"
upstream = "b896p"
[route.buffering]
mode = "full"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);

    // （経路の警告の文に入る名前, ルート, 下流が TLS か）
    const PATHS: [(&str, &str, bool); 4] = [
        // 平文の下流 → 平文の上流は splice（kTLS の無いビルドでは圧縮の転送の経路）
        ("splice", "p", false),
        // TLS の下流（kTLS なし）→ 平文の上流は圧縮の転送の経路
        ("compress", "p", true),
        ("https", "s", false),
        ("buffered", "f", false),
    ];
    let mut table = String::new();
    let mut bad = 0;
    for (name, route, tls) in PATHS {
        for scenario in ["switch", "contswitch", "onewrite"] {
            let first = format!("/{route}/{scenario}-{name}");
            let same = format!("/{route}/ok-same{scenario}{name}");
            let other = format!("/{route}/ok-other{scenario}{name}");
            let mut a = client(ports, tls);
            let got_first = get(&mut *a, &first);
            // 502 の後に閉じると言われたら、同じ接続は使えないので張り直す
            if matches!(got_first, Ok((_, _, true))) {
                a = client(ports, tls);
            }
            let got_same = get(&mut *a, &same);
            let got_other = get(&mut *client(ports, tls), &other);
            let conn_of = |path: &str| {
                let token = path.rsplit('/').next();
                let hits = hits.lock().unwrap();
                hits.iter()
                    .find(|(p, _)| p.rsplit('/').next() == token)
                    .map(|(_, c)| *c)
            };
            let switched = conn_of(&first);
            for (path, got) in [
                (&first, &got_first),
                (&same, &got_same),
                (&other, &got_other),
            ] {
                let conn = conn_of(path);
                let ok = if path == &first {
                    matches!(got, Ok((502, _, _)))
                } else {
                    let token = path.rsplit('/').next().unwrap_or("");
                    matches!(got, Ok((200, b, _)) if *b == body_of(token)) && conn != switched
                };
                bad += usize::from(!ok);
                let got = got
                    .as_ref()
                    .map(|(s, b, _)| (*s, b.len(), b.chars().take(24).collect::<String>()));
                table.push_str(&format!(
                    "{} | {name} | {path} | client={got:?} upstream_conn={conn:?}\n",
                    if ok { "ok " } else { "BAD" },
                ));
            }
        }
    }
    let _ = writeln!(std::io::stderr().lock(), "b896 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
    // 各行が狙った経路を通ったこと（kTLS の無いビルドには splice の経路が無い）
    for (name, _, _) in PATHS {
        if name == "splice" && !cfg!(all(target_os = "linux", feature = "ktls")) {
            continue;
        }
        let needle = format!("({name} relay)");
        assert!(
            wait_until(Duration::from_secs(5), || veil.log().contains(&needle)),
            "no warning from the {name} relay\n{}",
            veil.log()
        );
    }
}
