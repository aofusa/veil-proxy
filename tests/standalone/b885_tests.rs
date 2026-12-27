//! B-885・B-928: HTTP/2 の下流の、要求の本文を溜めてから送る経路（`buffering = "full"`）の上流への書き込み。
//!
//! - B-885: 上流が本文の途中で早い応答（413・401）を返して閉じた（か、開いたまま読まない）とき、502 にせず応答を中継し、
//!   上流の失敗に数えない。応答が無ければ 502 で、失敗に数える
//! - B-928: 上流が本文を読まないとき、進みの無い時間 30 秒で打ち切って 504。遅くても読み続ける上流への送信は切らない
//!
//! - プールの接続: 送り直すのは、書き切る前に切られた冪等の要求だけ（全部の本文を新しい接続へ 1 回）。POST と、
//!   期限で打ち切った要求は送り直さない。書き切れなかった要求への応答はキャッシュへ置かない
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

/// 要求の頭を読んで（小文字にした）メソッド・パスの末尾の区切り・`content-length` を返す
fn read_head(s: &mut dyn ReadWrite) -> Option<(String, String, usize)> {
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut one) {
            Ok(1) => head.push(one[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let mut line = head.split(' ');
    let method = line.next().unwrap_or("").to_string();
    let case = line
        .next()
        .and_then(|p| p.rsplit('/').next())
        .unwrap_or("")
        .to_string();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    Some((method, case, length))
}

fn serve(s: &mut dyn ReadWrite, raw: TcpStream, answered: Answered, closed: Closed) {
    let Some((_, case, length)) = read_head(s) else {
        return;
    };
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
        _ => hold_until_closed(raw, case, answered, closed),
    }
}

/// クライアントが応答を受けるまで開いたまま読まずに置き、その後で veil の側から閉じられたかを見る
fn hold_until_closed(mut raw: TcpStream, case: String, answered: Answered, closed: Closed) {
    if !wait_until(Duration::from_secs(80), || {
        answered.lock().unwrap().contains(&case)
    }) {
        return;
    }
    // 届いていた分を読み捨てて、接続の終わり（FIN か RST）まで読めるか
    let _ = raw.set_read_timeout(Some(Duration::from_secs(10)));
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

fn spawn_upstream(
    tls: Option<Arc<rustls::ServerConfig>>,
    answered: Answered,
    closed: Closed,
) -> u16 {
    spawn_fake(tls, move |s, raw, _| {
        serve(s, raw, answered.clone(), closed.clone())
    })
}

/// 受信バッファの小さい偽の上流。`handle` は接続ごとのスレッドで呼ぶ（第 3 引数は受け付けた順の番号）
fn spawn_fake<F>(tls: Option<Arc<rustls::ServerConfig>>, handle: F) -> u16
where
    F: Fn(&mut dyn ReadWrite, TcpStream, usize) + Send + Sync + 'static,
{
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
    let handle = Arc::new(handle);
    std::thread::spawn(move || {
        for (conn, s) in incoming.enumerate() {
            let Ok(s) = s else { continue };
            // 早い応答を、TLS の握手の後の送信の ACK を待たせずに出す（`SO_LINGER` 0 の close は未送信のデータを捨てる）
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_secs(90)));
            let Ok(raw) = s.try_clone() else { continue };
            let tls = tls.clone();
            let handle = handle.clone();
            std::thread::spawn(move || match tls {
                Some(config) => {
                    let Ok(c) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut s = rustls::StreamOwned::new(c, s);
                    handle(&mut s, raw, conn);
                }
                None => {
                    let mut s = s;
                    handle(&mut s, raw, conn);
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

/// HTTP/2 の下流から要求を 1 つ送り（本文は `body` バイト。0 なら見出しで終える）、応答を読む
async fn send(
    client_tls: bool,
    ports: Ports,
    method: &str,
    path: &str,
    body: usize,
    limit: Duration,
) -> (Result<(u16, String), String>, Duration) {
    let started = Instant::now();
    let port = if client_tls { ports.tls } else { ports.clear };
    let exchange = async {
        let client = h2_connect(client_tls, port).await?;
        let req = h2_request(client_tls, port, method, path, &[]);
        let mut client = client.ready().await.map_err(|e| e.to_string())?;
        let (response, mut stream) = client
            .send_request(req, body == 0)
            .map_err(|e| e.to_string())?;
        if body > 0 {
            stream
                .send_data(Bytes::from(vec![b'a'; body]), true)
                .map_err(|e| e.to_string())?;
        }
        let response = response.await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let mut response_body = response.into_body();
        let mut got = Vec::new();
        while let Some(chunk) = response_body.data().await {
            let chunk = chunk.map_err(|e| format!("status {status}, body: {e}"))?;
            let _ = response_body.flow_control().release_capacity(chunk.len());
            got.extend_from_slice(&chunk);
        }
        drop(stream);
        Ok((status, String::from_utf8_lossy(&got).into_owned()))
    };
    let result = tokio::time::timeout(limit, exchange)
        .await
        .unwrap_or_else(|_| Err(format!("no response in {limit:?}")));
    (result, started.elapsed())
}

/// 行の要求（POST）を送り、応答を受けたことを偽の上流へ知らせる
async fn post(
    ports: Ports,
    i: usize,
    row: Row,
    limit: Duration,
    answered: Answered,
) -> (Result<(u16, String), String>, Duration) {
    let case = case_name(i, row);
    let path = format!("/u{i}/{case}");
    let out = send(row.client_tls, ports, "POST", &path, row.mode.body(), limit).await;
    answered.lock().unwrap().insert(case);
    out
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

/// プールの接続の行の、偽の上流の動き（最初の接続で、先の要求には 200 を返してから、本文つきの要求に当たる）
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pooled {
    /// PUT: 本文を少し読んで RST。次の接続は全部読んで 200
    ResetPut,
    /// POST: 同じ上流の動き。送り直さない
    ResetPost,
    /// PUT: 本文を読まず、応答もしない
    StallPut,
    /// PUT: 413 を書き、接続を閉じずに本文を読まない
    Early413Put,
}

impl Pooled {
    fn name(self) -> &'static str {
        match self {
            Pooled::ResetPut => "resetput",
            Pooled::ResetPost => "resetpost",
            Pooled::StallPut => "stallput",
            Pooled::Early413Put => "early413put",
        }
    }

    fn method(self) -> &'static str {
        match self {
            Pooled::ResetPost => "POST",
            _ => "PUT",
        }
    }

    fn body(self) -> usize {
        match self {
            Pooled::StallPut => STALL_BODY,
            _ => EARLY_BODY,
        }
    }
}

/// プールの行の偽の上流が受けたもの
#[derive(Default, Clone)]
struct Seen {
    connections: usize,
    /// (接続の番号, メソッド, 読み切った本文のバイト数〈読まなかった要求は 0〉)
    requests: Vec<(usize, String, usize)>,
}

fn serve_pooled(
    s: &mut dyn ReadWrite,
    raw: TcpStream,
    conn: usize,
    mode: Pooled,
    seen: &Mutex<Seen>,
    answered: Answered,
    closed: Closed,
) {
    seen.lock().unwrap().connections += 1;
    loop {
        let Some((method, case, length)) = read_head(s) else {
            return;
        };
        let index = {
            let mut seen = seen.lock().unwrap();
            seen.requests.push((conn, method.to_ascii_uppercase(), 0));
            seen.requests.len() - 1
        };
        if case == "warm" {
            let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            if s.write_all(ok.as_bytes()).and_then(|()| s.flush()).is_err() {
                return;
            }
            continue;
        }
        match mode {
            Pooled::ResetPut | Pooled::ResetPost if conn == 0 => {
                let mut tmp = [0u8; 4096];
                let _ = s.read(&mut tmp);
                reset_on_close(&raw);
            }
            Pooled::ResetPut | Pooled::ResetPost => {
                let mut tmp = vec![0u8; 64 * 1024];
                let (mut left, mut got) = (length, 0);
                while left > 0 {
                    match s.read(&mut tmp[..left.min(64 * 1024)]) {
                        Ok(n) if n > 0 => {
                            left -= n;
                            got += tmp[..n].iter().filter(|&&b| b == b'a').count();
                        }
                        _ => break,
                    }
                }
                seen.lock().unwrap().requests[index].2 = got;
                let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = s.write_all(ok.as_bytes()).and_then(|()| s.flush());
            }
            Pooled::StallPut => hold_until_closed(raw, case, answered, closed),
            Pooled::Early413Put => {
                let reply = "HTTP/1.1 413 Early\r\nContent-Length: 5\r\n\r\nearly";
                if s.write_all(reply.as_bytes())
                    .and_then(|()| s.flush())
                    .is_ok()
                {
                    hold_until_closed(raw, case, answered, closed);
                }
            }
        }
        return;
    }
}

/// 行ごとに、偽の上流・グループ・ルート `/p<i>/*`（`buffering = "full"`）を持つ veil を起こす。各行は、先に GET を
/// 1 つ通して上流の接続をプールへ戻してから、本文の大きい要求を送る。行は並行して走らせる（上流が別なのでプールも別）
fn run_pooled(rows: &[(Pooled, bool)]) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let answered: Answered = Arc::default();
    let closed: Closed = Arc::default();
    let (tls_config, ca) = upstream_tls_server_config(dir.path());

    let mut config = format!(
        "{}\n[prometheus]\nenabled = true\n",
        listeners_toml(ports, &cert, &key)
    );
    let mut states = Vec::new();
    for (i, &(mode, upstream_tls)) in rows.iter().enumerate() {
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let (st, answered, closed) = (seen.clone(), answered.clone(), closed.clone());
        let up = spawn_fake(
            upstream_tls.then(|| tls_config.clone()),
            move |s, raw, conn| {
                serve_pooled(s, raw, conn, mode, &st, answered.clone(), closed.clone())
            },
        );
        states.push(seen);
        let server = if upstream_tls {
            format!(
                "servers = [\"https://127.0.0.1:{up}\"]\ntls_ca = \"{}\"",
                tp(&ca)
            )
        } else {
            format!("servers = [\"http://127.0.0.1:{up}\"]")
        };
        config.push_str(&format!(
            r#"
[upstreams."b885p{i}"]
{server}
circuit_breaker = {{ enabled = true, failure_threshold = 1, failure_window_secs = 120, open_duration_secs = 120 }}

[[route]]
[route.conditions]
path = "/p{i}/*"
[route.action]
type = "Proxy"
upstream = "b885p{i}"
[route.security]
max_request_body_size = 268435456
[route.buffering]
mode = "full"
"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let case = |i: usize, mode: Pooled| format!("case{i}-{}", mode.name());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results = rt.block_on(async {
        let tasks: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, &(mode, upstream_tls))| {
                let answered = answered.clone();
                let case = case(i, mode);
                tokio::spawn(async move {
                    let client_tls = !upstream_tls;
                    let limit = Duration::from_secs(90);
                    let warm_path = format!("/p{i}/warm");
                    let (warm, _) = send(client_tls, ports, "GET", &warm_path, 0, limit).await;
                    let path = format!("/p{i}/{case}");
                    let (got, elapsed) =
                        send(client_tls, ports, mode.method(), &path, mode.body(), limit).await;
                    answered.lock().unwrap().insert(case);
                    (warm, got, elapsed)
                })
            })
            .collect();
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap());
        }
        out
    });
    let holds = |mode: Pooled| matches!(mode, Pooled::StallPut | Pooled::Early413Put);
    let waiting = rows.iter().filter(|r| holds(r.0)).count();
    wait_until(Duration::from_secs(15), || {
        closed.lock().unwrap().len() >= waiting
    });
    let failing = |mode: Pooled| matches!(mode, Pooled::ResetPost | Pooled::StallPut);
    let opened = |metrics: &str, i: usize| {
        metrics.contains(&format!(
            "veil_circuit_breaker_open_total{{upstream=\"b885p{i}\"}}"
        ))
    };
    let mut metrics = String::new();
    wait_until(Duration::from_secs(30), || {
        metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        let recorded: f64 = metrics
            .lines()
            .filter(|l| {
                l.starts_with("veil_proxy_http_requests_total{")
                    && (l.contains("method=\"PUT\"") || l.contains("method=\"POST\""))
            })
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum();
        recorded as usize >= rows.len()
            && rows
                .iter()
                .enumerate()
                .all(|(i, r)| opened(&metrics, i) == failing(r.0))
    });

    let mut table = String::new();
    let mut bad = 0;
    for (i, (&(mode, upstream_tls), (warm, got, elapsed))) in rows.iter().zip(&results).enumerate()
    {
        let seen = states[i].lock().unwrap().clone();
        let opened = opened(&metrics, i);
        let upstream_closed = closed.lock().unwrap().contains(&case(i, mode));
        let answer =
            |status: u16, body: &str| matches!(got, Ok((s, b)) if *s == status && b == body);
        // 本文の大きい要求が、先の GET と同じ接続（番号 0 = プールの接続）に届いた
        let first = [(0, "GET".to_string(), 0), (0, mode.method().to_string(), 0)];
        let after_deadline =
            *elapsed >= Duration::from_secs(29) && *elapsed < Duration::from_secs(60);
        let ok = match mode {
            // 新しい接続へ、全部の本文が 1 回だけ届く
            Pooled::ResetPut => {
                let mut want = first.to_vec();
                want.push((1, "PUT".to_string(), mode.body()));
                answer(200, "ok") && seen.connections == 2 && seen.requests == want
            }
            Pooled::ResetPost => {
                matches!(got, Ok((502, _))) && seen.connections == 1 && seen.requests == first
            }
            Pooled::StallPut => {
                matches!(got, Ok((504, _)))
                    && after_deadline
                    && seen.connections == 1
                    && seen.requests == first
            }
            // 送り直せる要求は書いている間に見張らないので、早い応答は期限の後に中継する
            Pooled::Early413Put => {
                answer(413, "early")
                    && after_deadline
                    && seen.connections == 1
                    && seen.requests == first
            }
        };
        let ok = ok
            && matches!(warm, Ok((200, b)) if b == "ok")
            && opened == failing(mode)
            && (!holds(mode) || upstream_closed);
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {} | upstream_tls={upstream_tls} | warm={warm:?} got={got:?} after {elapsed:?} | \
             connections={} requests={:?} counted_as_failure={opened} upstream_closed={upstream_closed}\n",
            if ok { "ok " } else { "BAD" },
            mode.name(),
            seen.connections,
            seen.requests,
        ));
    }
    let _ = writeln!(std::io::stderr().lock(), "b885 pooled table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}

/// プールの接続で書いている間に上流が RST: 冪等の PUT は新しい接続へ全部の本文を 1 回だけ送り直し、POST は
/// 送り直さず 502
#[test]
fn b885_h2_buffered_upload_on_a_pooled_connection_resends_a_reset_put_once_and_never_a_post() {
    let mut rows = Vec::new();
    for upstream_tls in [false, true] {
        rows.push((Pooled::ResetPut, upstream_tls));
        rows.push((Pooled::ResetPost, upstream_tls));
    }
    run_pooled(&rows);
}

/// プールの接続で期限まで書けなかった PUT は送り直さない: 読まない上流は 504、早い応答が在れば中継する
#[test]
fn b885_h2_buffered_upload_on_a_pooled_connection_does_not_resend_after_the_deadline() {
    let mut rows = Vec::new();
    for upstream_tls in [false, true] {
        rows.push((Pooled::StallPut, upstream_tls));
        rows.push((Pooled::Early413Put, upstream_tls));
    }
    run_pooled(&rows);
}

/// 本文を書き切れずに中継した早い応答は、保存できる状態と見出しでもキャッシュへ置かない。404 は書いている間の見張りが
/// 上りを止め、200 は上りを続けて書き込みの期限（30 秒）の後に中継する（`ReplyWatch` は 2xx では止めない）。対照は、本文を
/// 読み切った上流の同じ応答（2 回目はキャッシュから返る）。2 回目の要求は本文なし（キャッシュの鍵は本文を含まない）
#[cfg(feature = "cache")]
#[test]
fn b885_h2_buffered_upload_cut_short_does_not_cache_the_early_response() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // 上流が受けた要求のパスの末尾の区切り（`<full|early><状態>_<番号>`）
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let serve_cache = {
        let seen = seen.clone();
        move |s: &mut dyn ReadWrite, _raw: TcpStream, _conn: usize| {
            let Some((_, case, length)) = read_head(s) else {
                return;
            };
            seen.lock().unwrap().push(case.clone());
            // 本文つきの要求は、本文を読まずに応答して開いたまま置く
            let early = case.starts_with("early") && length > 0;
            if !early {
                let mut tmp = vec![0u8; 64 * 1024];
                let mut left = length;
                while left > 0 {
                    match s.read(&mut tmp[..left.min(64 * 1024)]) {
                        Ok(n) if n > 0 => left -= n,
                        _ => return,
                    }
                }
            }
            let status = if case.contains("404") { 404 } else { 200 };
            // 読み切った接続は閉じる（プールに残すと、同じ上流のほかの行が使う）
            let connection = if early { "" } else { "Connection: close\r\n" };
            let reply = format!(
                "HTTP/1.1 {status} R\r\nCache-Control: max-age=300\r\nContent-Length: 5\r\n{connection}\r\nfresh"
            );
            let _ = s.write_all(reply.as_bytes()).and_then(|()| s.flush());
            if early {
                // veil は中継の後に閉じる
                std::thread::sleep(Duration::from_secs(60));
            }
        }
    };
    let up = spawn_fake(None, serve_cache.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_fake(Some(tls_config), serve_cache);

    // (下流が TLS か, 上流が TLS か)
    let paths = [(true, false), (false, true)];
    let mut config = listeners_toml(ports, &cert, &key);
    for (i, &(_, upstream_tls)) in paths.iter().enumerate() {
        let server = if upstream_tls {
            format!(
                "servers = [\"https://127.0.0.1:{tls_up}\"]\ntls_ca = \"{}\"",
                tp(&ca)
            )
        } else {
            format!("servers = [\"http://127.0.0.1:{up}\"]")
        };
        config.push_str(&format!(
            r#"
[upstreams."b885c{i}"]
{server}

[[route]]
[route.conditions]
path = "/c{i}/*"
[route.action]
type = "Proxy"
upstream = "b885c{i}"
[route.security]
max_request_body_size = 268435456
[route.cache]
enabled = true
methods = ["GET"]
cacheable_statuses = [200, 404]
"#
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // (行の名前, 経路の番号, 状態, 上流へ届くはずの要求の数)
    let mut rows = Vec::new();
    for i in 0..paths.len() {
        for (kind, want) in [("full", 1), ("early", 2)] {
            for status in [404u16, 200] {
                rows.push((format!("{kind}{status}_{i}"), i, status, want));
            }
        }
    }
    let results = rt.block_on(async {
        let tasks: Vec<_> = rows
            .iter()
            .map(|(case, i, _, _)| {
                let client_tls = paths[*i].0;
                let path = format!("/c{i}/{case}");
                tokio::spawn(async move {
                    let limit = Duration::from_secs(90);
                    let first = send(client_tls, ports, "GET", &path, EARLY_BODY, limit).await;
                    let second = send(client_tls, ports, "GET", &path, 0, limit).await;
                    (first, second.0)
                })
            })
            .collect();
        let mut out = Vec::new();
        for t in tasks {
            out.push(t.await.unwrap());
        }
        out
    });
    let mut table = String::new();
    let mut bad = 0;
    for ((case, i, status, want), ((first, elapsed), second)) in rows.iter().zip(&results) {
        let reached = seen.lock().unwrap().iter().filter(|c| *c == case).count();
        let ok = [first, second]
            .iter()
            .all(|g| matches!(g, Ok((s, b)) if s == status && b == "fresh"))
            && reached == *want;
        bad += usize::from(!ok);
        table.push_str(&format!(
            "{} | {case} | client_tls={} upstream_tls={} | first={first:?} after {elapsed:?} \
             second={second:?} upstream_requests={reached} (want {want})\n",
            if ok { "ok " } else { "BAD" },
            paths[*i].0,
            paths[*i].1,
        ));
    }
    let _ = writeln!(std::io::stderr().lock(), "b885 cache table:\n{table}");
    assert_eq!(bad, 0, "\n{table}\nlog:\n{}", veil.log());
}
