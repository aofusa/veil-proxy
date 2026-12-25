//! B-886: HTTP/2 の下流の、要求の本文を流す経路で、上流が本文を読まなくなったとき、上流への書き込みが期限
//! （`WRITE_TIMEOUT` 30 秒。進みが無い時間）で打ち切られること。
//!
//! 偽の上流は受信バッファを小さくし、見出しを読んだ後は本文を読まず、閉じない。行は全部並行して回す（期限が固定の
//! 30 秒なので、1 回だけ待つ）。`slow` の行は、遅くても読み続ける上流への 30 秒を超える送信を切らないことの守り。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 詰まる上流へ送る本文の量（veil の送信バッファと上流の受信バッファの和を超える）
const STALL_BODY: usize = 16 * 1024 * 1024;
/// 遅い上流へ送る本文の量（[`SLOW_RATE`] で 40 秒ほど）
const SLOW_BODY: usize = 8 * 1024 * 1024;
/// 遅い上流が 100 ミリ秒ごとに読む量
const SLOW_RATE: usize = 20 * 1024;
/// 見出しで詰まる行で veil が足す要求ヘッダの値の長さ（veil の送信バッファと上流の受信バッファの和を超える）
const STALL_HEAD: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// 本文を読まず、応答もしない
    Silent,
    /// 413 を書き、接続を閉じずに本文を読まない
    Early,
    /// 少しずつ読み、読み切ったら 200
    Slow,
    /// 要求行の後の見出しを読まず、応答もしない
    Head,
}

/// 上流の接続が veil の側から閉じられたか（ケースの名前 → 結果）
type Closed = Arc<Mutex<HashMap<String, bool>>>;
/// クライアントが応答を受けた印（詰まる上流はここから読み捨てて、接続の終わりを見る）
type Answered = Arc<Mutex<HashMap<String, bool>>>;

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn serve(s: &mut dyn ReadWrite, raw: TcpStream, answered: Answered, closed: Closed) {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    let mut stop_at_line = false;
    while !(head.ends_with(b"\r\n\r\n") || (stop_at_line && head.ends_with(b"\r\n"))) {
        stop_at_line = stop_at_line || head.ends_with(b"-head ");
        match s.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut words = head.split(' ');
    let method = words.next().unwrap_or("");
    let case = words
        .next()
        .and_then(|p| p.rsplit('/').next())
        .unwrap_or("")
        .to_string();
    let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    if method == "GET" {
        let _ = s.write_all(ok.as_bytes()).and_then(|()| s.flush());
        return;
    }
    if case.ends_with("-slow") {
        let mut tail = Vec::new();
        let mut buf = vec![0u8; SLOW_RATE];
        while !tail.ends_with(b"0\r\n\r\n") {
            std::thread::sleep(Duration::from_millis(100));
            let mut got = 0;
            while got < SLOW_RATE && !tail.ends_with(b"0\r\n\r\n") {
                match s.read(&mut buf[..SLOW_RATE - got]) {
                    Ok(n) if n > 0 => {
                        got += n;
                        tail.extend_from_slice(&buf[n.saturating_sub(8)..n]);
                        let drop = tail.len().saturating_sub(8);
                        tail.drain(..drop);
                    }
                    _ => return,
                }
            }
        }
        let _ = s.write_all(ok.as_bytes()).and_then(|()| s.flush());
        return;
    }
    if case.ends_with("-early") {
        let reply = "HTTP/1.1 413 Early\r\nContent-Length: 5\r\n\r\nearly";
        if s.write_all(reply.as_bytes())
            .and_then(|()| s.flush())
            .is_err()
        {
            return;
        }
    }
    let answered_in_time = wait_until(Duration::from_secs(80), || {
        answered.lock().unwrap().contains_key(&case)
    });
    if !answered_in_time {
        return;
    }
    // 届いていた分を読み捨てて、接続の終わり（FIN か RST）まで読めるか
    let _ = raw.set_read_timeout(Some(Duration::from_secs(10)));
    let mut raw = raw;
    let mut buf = vec![0u8; 64 * 1024];
    let end = loop {
        match raw.read(&mut buf) {
            Ok(0) => break true,
            Ok(_) => {}
            Err(e) => break e.kind() == std::io::ErrorKind::ConnectionReset,
        }
    };
    closed.lock().unwrap().insert(case, end);
}

fn spawn_upstream(
    tls: Option<Arc<rustls::ServerConfig>>,
    answered: Answered,
    closed: Closed,
) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    // 受け付けた接続が引き継ぐ。早く詰まらせる
    let size: libc::c_int = 32 * 1024;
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
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(s) = s else { continue };
            let _ = s.set_read_timeout(Some(Duration::from_secs(90)));
            let Ok(raw) = s.try_clone() else { continue };
            let tls = tls.clone();
            let (answered, closed) = (answered.clone(), closed.clone());
            std::thread::spawn(move || match tls {
                Some(config) => {
                    let Ok(c) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut s = rustls::StreamOwned::new(c, s);
                    serve(&mut s, raw, answered, closed);
                }
                None => {
                    let mut s = s;
                    serve(&mut s, raw, answered, closed);
                }
            });
        }
    });
    port
}

struct Row {
    group: usize,
    case: String,
    client_tls: bool,
    upstream_tls: bool,
    mode: Mode,
}

/// 同じ接続で、本文を送っている要求と、後から送る GET を進める。戻り値は（POST の結果, かかった時間, GET の結果）
async fn run_row(
    ports: Ports,
    group: usize,
    case: String,
    client_tls: bool,
    mode: Mode,
    answered: Answered,
) -> (Result<(u16, String), String>, Duration, Result<u16, String>) {
    let port = if client_tls { ports.tls } else { ports.clear };
    let started = Instant::now();
    let client = match h2_connect(client_tls, port).await {
        Ok(c) => c,
        Err(e) => return (Err(e), started.elapsed(), Err("not sent".into())),
    };
    let post = async {
        let req = h2_request(client_tls, port, "POST", &format!("/u{group}/{case}"), &[]);
        let mut c = client.clone().ready().await.map_err(|e| e.to_string())?;
        let (response, mut stream) = c.send_request(req, false).map_err(|e| e.to_string())?;
        let size = if mode == Mode::Slow {
            SLOW_BODY
        } else {
            STALL_BODY
        };
        stream
            .send_data(Bytes::from(vec![b'a'; size]), true)
            .map_err(|e| e.to_string())?;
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
    };
    let post = async {
        let r = tokio::time::timeout(Duration::from_secs(75), post)
            .await
            .unwrap_or_else(|_| Err("no response in 75 s".to_string()));
        let elapsed = started.elapsed();
        answered.lock().unwrap().insert(case.clone(), true);
        (r, elapsed)
    };
    // 詰まった後（5 秒）に同じ接続で GET を送る。見出しで詰まる行のルートは大きいヘッダを足すので、GET は 1 行目の
    // ルートへ送る
    let get_group = if mode == Mode::Head { 0 } else { group };
    let get = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let req = h2_request(client_tls, port, "GET", &format!("/u{get_group}/get"), &[]);
        let fetch = async {
            let mut c = client.clone().ready().await.map_err(|e| e.to_string())?;
            let (response, _) = c.send_request(req, true).map_err(|e| e.to_string())?;
            let response = response.await.map_err(|e| e.to_string())?;
            Ok(response.status().as_u16())
        };
        tokio::time::timeout(Duration::from_secs(10), fetch)
            .await
            .unwrap_or_else(|_| Err("no response in 10 s".to_string()))
    };
    let ((post, elapsed), get) = tokio::join!(post, get);
    (post, elapsed, get)
}

#[test]
fn b886_h2_upload_to_a_stalled_upstream_is_cut_by_the_write_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let answered: Answered = Arc::default();
    let closed: Closed = Arc::default();
    let up = spawn_upstream(None, answered.clone(), closed.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_upstream(Some(tls_config), answered.clone(), closed.clone());

    let mut rows = Vec::new();
    for (client_tls, upstream_tls) in [(true, false), (false, false), (true, true)] {
        for mode in [Mode::Silent, Mode::Early] {
            rows.push((client_tls, upstream_tls, mode));
        }
    }
    rows.push((true, false, Mode::Slow));
    rows.push((true, false, Mode::Head));
    let rows: Vec<Row> = rows
        .into_iter()
        .enumerate()
        .map(|(i, (client_tls, upstream_tls, mode))| Row {
            group: i,
            case: format!(
                "case{i}-{}",
                match mode {
                    Mode::Silent => "silent",
                    Mode::Early => "early",
                    Mode::Slow => "slow",
                    Mode::Head => "head",
                }
            ),
            client_tls,
            upstream_tls,
            mode,
        })
        .collect();

    let mut config = format!(
        "{}\n[prometheus]\nenabled = true\n",
        listeners_toml(ports, &cert, &key)
    );
    for row in &rows {
        let i = row.group;
        let server = if row.upstream_tls {
            format!(
                "servers = [\"https://127.0.0.1:{tls_up}\"]\ntls_ca = \"{}\"",
                tp(&ca)
            )
        } else {
            format!("servers = [\"http://127.0.0.1:{up}\"]")
        };
        config.push_str(&format!(
            r#"
[upstreams."b886u{i}"]
{server}
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 120, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/u{i}/*"
[route.action]
type = "Proxy"
upstream = "b886u{i}"
[route.security]
max_request_body_size = 268435456
"#
        ));
        if row.mode == Mode::Head {
            config.push_str(&format!(
                "add_request_headers = {{ \"x-stall\" = \"{}\" }}\n",
                "a".repeat(STALL_HEAD)
            ));
        }
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results = rt.block_on(async {
        let tasks: Vec<_> = rows
            .iter()
            .map(|r| {
                tokio::spawn(run_row(
                    ports,
                    r.group,
                    r.case.clone(),
                    r.client_tls,
                    r.mode,
                    answered.clone(),
                ))
            })
            .collect();
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap());
        }
        out
    });
    // 詰まる行の上流が、接続の終わりを見終えるのを待つ
    let stalled = rows.iter().filter(|r| r.mode != Mode::Slow).count();
    wait_until(Duration::from_secs(15), || {
        closed.lock().unwrap().len() >= stalled
    });
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();

    let mut table = String::new();
    let mut bad = 0;
    for (row, (post, elapsed, get)) in rows.iter().zip(&results) {
        let opened = metrics.contains(&format!(
            "veil_circuit_breaker_open_total{{upstream=\"b886u{}\"}}",
            row.group
        ));
        let closed = closed.lock().unwrap().get(&row.case).copied();
        let ok = match row.mode {
            Mode::Silent | Mode::Head => {
                matches!(post, Ok((504, _))) && opened && closed == Some(true)
            }
            Mode::Early => {
                matches!(post, Ok((413, b)) if b == "early") && !opened && closed == Some(true)
            }
            Mode::Slow => {
                matches!(post, Ok((200, b)) if b == "ok")
                    && !opened
                    && *elapsed > Duration::from_secs(32)
            }
        };
        // 期限は 30 秒。早すぎる打ち切りと、遅すぎる打ち切りを落とす
        let in_time = match row.mode {
            Mode::Slow => true,
            // B-911 で早い応答はすぐ届く
            Mode::Early => *elapsed < Duration::from_secs(5),
            Mode::Silent | Mode::Head => {
                *elapsed >= Duration::from_secs(29) && *elapsed < Duration::from_secs(45)
            }
        };
        let ok = ok && in_time && *get == Ok(200);
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | client_tls={} upstream_tls={} | post={post:?} after {elapsed:?} | \
             same_connection_get={get:?} counted_as_failure={opened} upstream_closed={closed:?}\n",
            if ok { "ok " } else { "BAD" },
            row.case,
            row.client_tls,
            row.upstream_tls,
        ));
    }
    let _ = writeln!(std::io::stderr().lock(), "b886 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}
