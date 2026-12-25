//! B-885・B-928: HTTP/2 の下流の、要求の本文を溜めてから送る経路（`buffering = "full"`）の上流への書き込み。
//!
//! - B-885: 上流が本文の途中で早い応答（413・401）を返して閉じた（か、開いたまま読まない）とき、502 にせず応答を中継し、
//!   上流の失敗に数えない。応答が無ければ 502 で、失敗に数える
//! - B-928: 上流が本文を読まないとき、進みの無い時間 30 秒で打ち切って 504。遅くても読み続ける上流への送信は切らない
//!
//! 偽の上流は受信バッファを小さくする。行ごとに別のグループ（`failure_threshold = 1`）を使う。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 早い応答の行の本文の量（veil の送信バッファと上流の受信バッファの和を超える）
const EARLY_BODY: usize = 8 * 1024 * 1024;
/// 詰まる上流へ送る本文の量
const STALL_BODY: usize = 16 * 1024 * 1024;
/// 遅い上流へ送る本文の量（[`SLOW_RATE`] で 40 秒ほど）
const SLOW_BODY: usize = 8 * 1024 * 1024;
/// 遅い上流が 100 ミリ秒ごとに読む量
const SLOW_RATE: usize = 20 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// 本文を少し読み、413 を書いて RST で閉じる
    Rst413,
    /// 本文を読まずに 401 を書いて RST で閉じる
    Rst401,
    /// 413 を書き、接続を閉じずに本文を読まない
    Stall413,
    /// 本文を少し読み、応答せずに RST で閉じる（502 で、上流の失敗に数える）
    SilentRst,
    /// 本文を読まず、応答もしない
    Silent,
    /// 少しずつ読み、読み切ったら 200
    Slow,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Rst413 => "rst413",
            Mode::Rst401 => "rst401",
            Mode::Stall413 => "stall413",
            Mode::SilentRst => "silentrst",
            Mode::Silent => "silent",
            Mode::Slow => "slow",
        }
    }

    fn body(self) -> usize {
        match self {
            Mode::Silent => STALL_BODY,
            Mode::Slow => SLOW_BODY,
            _ => EARLY_BODY,
        }
    }

    /// 上流が、veil の側から閉じられたかを見る行
    fn waits_for_close(self) -> bool {
        matches!(self, Mode::Stall413 | Mode::Silent)
    }
}

/// クライアントが応答を受けた行
type Answered = Arc<Mutex<HashSet<String>>>;
/// 上流の接続が veil の側から閉じられた行
type Closed = Arc<Mutex<HashSet<String>>>;

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// この後の close で RST を出す（`SO_LINGER` を有効にして待ち時間 0）
fn reset_on_close(sock: &TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: fd は借用中の `sock` が開いている。値は呼び出しの間生きる `libc::linger` で、長さはその型の大きさ
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&linger as *const libc::linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        )
    };
    assert_eq!(rc, 0, "SO_LINGER: {}", std::io::Error::last_os_error());
}

fn serve(s: &mut dyn ReadWrite, raw: TcpStream, answered: Answered, closed: Closed) {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let case = head
        .split(' ')
        .nth(1)
        .and_then(|p| p.rsplit('/').next())
        .unwrap_or("")
        .to_string();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mode = case.rsplit('-').next().unwrap_or("");
    let mut tmp = vec![0u8; 4096];
    if matches!(mode, "rst413" | "silentrst") && !matches!(s.read(&mut tmp), Ok(n) if n > 0) {
        return;
    }
    let early = match mode {
        "rst413" | "stall413" => Some(413),
        "rst401" => Some(401),
        _ => None,
    };
    if let Some(status) = early {
        let connection = if mode == "stall413" {
            ""
        } else {
            "Connection: close\r\n"
        };
        let reply =
            format!("HTTP/1.1 {status} Early\r\nContent-Length: 5\r\n{connection}\r\nearly");
        if s.write_all(reply.as_bytes())
            .and_then(|()| s.flush())
            .is_err()
        {
            return;
        }
    }
    match mode {
        "rst413" | "rst401" | "silentrst" => reset_on_close(&raw),
        "slow" => {
            let mut left = length;
            let mut buf = vec![0u8; SLOW_RATE];
            while left > 0 {
                std::thread::sleep(Duration::from_millis(100));
                let mut got = 0;
                while got < SLOW_RATE && left > 0 {
                    match s.read(&mut buf[..(SLOW_RATE - got).min(left)]) {
                        Ok(n) if n > 0 => {
                            got += n;
                            left -= n;
                        }
                        _ => return,
                    }
                }
            }
            let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            let _ = s.write_all(ok.as_bytes()).and_then(|()| s.flush());
        }
        _ => {
            if !wait_until(Duration::from_secs(80), || {
                answered.lock().unwrap().contains(&case)
            }) {
                return;
            }
            // 届いていた分を読み捨てて、接続の終わり（FIN か RST）まで読めるか
            let _ = raw.set_read_timeout(Some(Duration::from_secs(10)));
            let mut raw = raw;
            let mut buf = vec![0u8; 64 * 1024];
            let ended = loop {
                match raw.read(&mut buf) {
                    Ok(0) => break true,
                    Ok(_) => {}
                    Err(e) => break e.kind() == std::io::ErrorKind::ConnectionReset,
                }
            };
            if ended {
                closed.lock().unwrap().insert(case);
            }
        }
    }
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
            // 早い応答を、TLS の握手の後の送信の ACK を待たせずに出す（`SO_LINGER` 0 の close は未送信のデータを捨てる）
            let _ = s.set_nodelay(true);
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

#[derive(Clone, Copy)]
struct Row {
    client_tls: bool,
    upstream_tls: bool,
    mode: Mode,
}

/// (下流が TLS か, 上流が TLS か)
const PATHS: [(bool, bool); 4] = [(true, false), (false, false), (true, true), (false, true)];

fn case_name(i: usize, row: Row) -> String {
    format!("case{i}-{}", row.mode.name())
}

/// HTTP/2 の下流から本文を 1 つ送り、応答を読む
async fn post(
    ports: Ports,
    i: usize,
    row: Row,
    limit: Duration,
    answered: Answered,
) -> (Result<(u16, String), String>, Duration) {
    let started = Instant::now();
    let case = case_name(i, row);
    let port = if row.client_tls {
        ports.tls
    } else {
        ports.clear
    };
    let send = async {
        let client = h2_connect(row.client_tls, port).await?;
        let req = h2_request(row.client_tls, port, "POST", &format!("/u{i}/{case}"), &[]);
        let mut client = client.ready().await.map_err(|e| e.to_string())?;
        let (response, mut stream) = client.send_request(req, false).map_err(|e| e.to_string())?;
        stream
            .send_data(Bytes::from(vec![b'a'; row.mode.body()]), true)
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
    let result = tokio::time::timeout(limit, send)
        .await
        .unwrap_or_else(|_| Err(format!("no response in {limit:?}")));
    let elapsed = started.elapsed();
    answered.lock().unwrap().insert(case);
    (result, elapsed)
}

/// 行ごとに別のグループとルート `/u<i>/*`（`buffering = "full"`）を持つ veil と偽の上流を起こして、要求を送り、行を
/// 検査する。`concurrent` は行を並行して送る（期限の行）
fn run(rows: &[Row], concurrent: bool, limit: Duration) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let answered: Answered = Arc::default();
    let closed: Closed = Arc::default();
    let up = spawn_upstream(None, answered.clone(), closed.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_upstream(Some(tls_config), answered.clone(), closed.clone());

    let mut config = format!(
        "{}\n[prometheus]\nenabled = true\n",
        listeners_toml(ports, &cert, &key)
    );
    for (i, row) in rows.iter().enumerate() {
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
[upstreams."b885u{i}"]
{server}
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 120, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/u{i}/*"
[route.action]
type = "Proxy"
upstream = "b885u{i}"
[route.security]
max_request_body_size = 268435456
[route.buffering]
mode = "full"
"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results = rt.block_on(async {
        let mut out = Vec::new();
        if concurrent {
            let tasks: Vec<_> = rows
                .iter()
                .enumerate()
                .map(|(i, &row)| tokio::spawn(post(ports, i, row, limit, answered.clone())))
                .collect();
            for t in tasks {
                out.push(t.await.unwrap());
            }
        } else {
            for (i, &row) in rows.iter().enumerate() {
                out.push(post(ports, i, row, limit, answered.clone()).await);
            }
        }
        out
    });
    // 詰まる行の上流が、接続の終わりを見終えるのと、結果の記録（応答を書いた後）を待つ
    let waiting = rows.iter().filter(|r| r.mode.waits_for_close()).count();
    wait_until(Duration::from_secs(15), || {
        closed.lock().unwrap().len() >= waiting
    });
    let opened = |metrics: &str, i: usize| {
        metrics.contains(&format!(
            "veil_circuit_breaker_open_total{{upstream=\"b885u{i}\"}}"
        ))
    };
    let failing = |mode: Mode| matches!(mode, Mode::SilentRst | Mode::Silent);
    let mut metrics = String::new();
    wait_until(Duration::from_secs(30), || {
        metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        let recorded: f64 = metrics
            .lines()
            .filter(|l| {
                l.starts_with("veil_proxy_http_requests_total{") && l.contains("method=\"POST\"")
            })
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum();
        recorded as usize >= rows.len()
            && rows
                .iter()
                .enumerate()
                .all(|(i, r)| opened(&metrics, i) == failing(r.mode))
    });

    let mut table = String::new();
    let mut bad = 0;
    for (i, (row, (got, elapsed))) in rows.iter().zip(&results).enumerate() {
        let opened = opened(&metrics, i);
        let upstream_closed = closed.lock().unwrap().contains(&case_name(i, *row));
        let answer =
            |status: u16, body: &str| matches!(got, Ok((s, b)) if *s == status && b == body);
        let ok = match row.mode {
            Mode::Rst413 => answer(413, "early"),
            Mode::Rst401 => answer(401, "early"),
            // 期限（30 秒）を待たずに、書いている間に気づく
            Mode::Stall413 => answer(413, "early") && *elapsed < Duration::from_secs(25),
            Mode::SilentRst => matches!(got, Ok((502, _))),
            // 期限は 30 秒（本文の受信の分を足す）
            Mode::Silent => {
                matches!(got, Ok((504, _)))
                    && *elapsed >= Duration::from_secs(29)
                    && *elapsed < Duration::from_secs(60)
            }
            Mode::Slow => answer(200, "ok") && *elapsed > Duration::from_secs(32),
        };
        let ok =
            ok && opened == failing(row.mode) && (!row.mode.waits_for_close() || upstream_closed);
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | client_tls={} upstream_tls={} | post={got:?} after {elapsed:?} | \
             counted_as_failure={opened} upstream_closed={upstream_closed}\n",
            if ok { "ok " } else { "BAD" },
            row.mode.name(),
            row.client_tls,
            row.upstream_tls,
        ));
    }
    let _ = writeln!(std::io::stderr().lock(), "b885 table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}

#[test]
fn b885_h2_buffered_upload_relays_an_early_upstream_response() {
    let mut rows = Vec::new();
    for (client_tls, upstream_tls) in PATHS {
        for mode in [Mode::Rst413, Mode::Rst401, Mode::Stall413, Mode::SilentRst] {
            rows.push(Row {
                client_tls,
                upstream_tls,
                mode,
            });
        }
    }
    run(&rows, false, Duration::from_secs(60));
}

#[test]
fn b928_h2_buffered_upload_to_a_stalled_upstream_is_cut_by_the_write_deadline() {
    let mut rows: Vec<Row> = PATHS
        .iter()
        .map(|&(client_tls, upstream_tls)| Row {
            client_tls,
            upstream_tls,
            mode: Mode::Silent,
        })
        .collect();
    for upstream_tls in [false, true] {
        rows.push(Row {
            client_tls: true,
            upstream_tls,
            mode: Mode::Slow,
        });
    }
    run(&rows, true, Duration::from_secs(90));
}
