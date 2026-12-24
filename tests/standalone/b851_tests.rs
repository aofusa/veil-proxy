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
use std::os::fd::AsRawFd;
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
    /// 応答を書いてすぐ、どの OS でも RST で close（BSD は未読を残した close で FIN を出すので `SO_LINGER` 0 にする）
    Rst,
    /// 応答を書き、送信側を閉じ、256 KiB まで読み捨ててから、未読を残して close（nginx の lingering close の形）
    Linger,
    /// 応答を書き、送信側を閉じ、相手が閉じるまで全部読み捨てる
    Drain,
    /// 応答を書かずに、どの OS でも RST で close（`Rst` と同じ理由）。502 で、上流の失敗に数える
    Silent,
    /// `connection: close` を付けない応答を書き、接続を開いたまま本文を読まない（veil の書き込みは時間切れになる）
    Stall,
    /// `Rst` と同じ。ただし応答は、veil のカーネルの kTLS が解析しないまま受信の列に残し、veil が上りの書き込みで詰まって
    /// いる間に送る（[`hold_ktls_parser`]。B-1050）
    Unparsed,
    /// `Unparsed` と同じ形で、長さの無い（接続の終わりで決まる）応答を、本文の途中で切る。キャッシュできる応答にする
    Cut,
}

impl Close {
    fn name(self) -> &'static str {
        match self {
            Close::Rst => "rst",
            Close::Linger => "linger",
            Close::Drain => "drain",
            Close::Silent => "silent",
            Close::Stall => "stall",
            Close::Unparsed => "unparsed",
            Close::Cut => "cut",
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

    fn socket(&self) -> &TcpStream {
        match self {
            Up::Plain(s) => s,
            Up::Tls(s) => &s.sock,
        }
    }

    /// この後の close で FIN でなく RST を出す（`SO_LINGER` を有効にして待ち時間 0）
    fn reset_on_close(&self) {
        let sock = self.socket();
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

/// B-1050: `up` につながる veil の側のソケットの `SO_RCVLOWAT` を大きくする。この後に届くレコードは受信の列に入るが、量が
/// 足りないのでカーネルは kTLS の解析へ知らせない。veil がソケットへ書いている間にレコードが届き、解析が後回しになった直後に
/// RST が届いた時（ふだんは競り合い）と同じ状態が、いつも起きる
#[cfg(target_os = "linux")]
fn hold_ktls_parser(up: &TcpStream) {
    use std::os::fd::{FromRawFd, OwnedFd};
    let ours = format!(":{:04X}", up.local_addr().unwrap().port());
    let veils = format!(":{:04X}", up.peer_addr().unwrap().port());
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
    let inode = table
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|f| f.len() > 9 && f[1].ends_with(&veils) && f[2].ends_with(&ours))
        .map(|f| f[9].to_string())
        .expect("veil's socket is not in /proc/net/tcp");
    let link = format!("socket:[{inode}]");
    let number = |e: std::fs::DirEntry| e.file_name().to_str()?.parse::<libc::c_int>().ok();
    let (pid, fd) = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(number)
        .find_map(|pid| {
            // ほかの利用者のプロセスの fd は読めない
            let fd = std::fs::read_dir(format!("/proc/{pid}/fd"))
                .ok()?
                .flatten()
                .find(|e| std::fs::read_link(e.path()).is_ok_and(|l| l.as_os_str() == &*link))?;
            Some((pid, number(fd)?))
        })
        .expect("no process holds veil's socket");
    // SAFETY: どちらも整数だけを渡し、成功すれば新しい fd を返す
    let (_pidfd, sock) = unsafe {
        let pidfd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
        assert!(
            pidfd >= 0,
            "pidfd_open: {}",
            std::io::Error::last_os_error()
        );
        let pidfd = OwnedFd::from_raw_fd(pidfd as libc::c_int);
        let sock = libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), fd, 0);
        assert!(
            sock >= 0,
            "pidfd_getfd: {}",
            std::io::Error::last_os_error()
        );
        (pidfd, OwnedFd::from_raw_fd(sock as libc::c_int))
    };
    let lowat: libc::c_int = 256 * 1024;
    // SAFETY: sock は開いている。値は呼び出しの間生きる c_int で、長さはその大きさ
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVLOWAT,
            (&lowat as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(rc, 0, "SO_RCVLOWAT: {}", std::io::Error::last_os_error());
}

/// kTLS で受信するのは Linux だけ（`ktls_case_runs`）
#[cfg(not(target_os = "linux"))]
fn hold_ktls_parser(_up: &TcpStream) {
    unreachable!("the kTLS cases run on Linux only");
}

/// [`hold_ktls_parser`] は `pidfd_getfd` で veil のソケットを取る。Yama の `ptrace_scope` が 2 以上（`CAP_SYS_PTRACE` 無し）の
/// 機械や、seccomp が断るコンテナでは使えないので、試験の子プロセスで先に確かめる（veil も子なので、許可の条件は同じ）。
/// 使えなければ理由を出して飛ばす（`VEIL_E2E_REQUIRE_KTLS=1` なら落とす）
#[cfg(target_os = "linux")]
fn pidfd_getfd_runs() -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // SAFETY: どちらも整数だけを渡し、成功すれば新しい fd を返す
    let taken = unsafe {
        let pidfd = libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0);
        if pidfd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            let pidfd = OwnedFd::from_raw_fd(pidfd as libc::c_int);
            let fd = libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), 0, 0);
            if fd < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                drop(OwnedFd::from_raw_fd(fd as libc::c_int));
                Ok(())
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let Err(e) = taken else {
        return true;
    };
    assert!(
        matches!(e.raw_os_error(), Some(libc::EPERM | libc::ENOSYS)),
        "pidfd_getfd: {e}"
    );
    assert_ne!(
        std::env::var("VEIL_E2E_REQUIRE_KTLS").as_deref(),
        Ok("1"),
        "VEIL_E2E_REQUIRE_KTLS=1 but pidfd_getfd is not permitted: {e}"
    );
    eprintln!("skipped the kTLS case: pidfd_getfd is not permitted ({e})");
    false
}

#[cfg(not(target_os = "linux"))]
fn pidfd_getfd_runs() -> bool {
    false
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
        Some("silent") => Close::Silent,
        Some("stall") => Close::Stall,
        Some("unparsed") => Close::Unparsed,
        Some("cut") => Close::Cut,
        _ => Close::Rst,
    };
    let mut tmp = vec![0u8; 4096];
    if status == 413 && !matches!(up.stream().read(&mut tmp), Ok(n) if n > 0) {
        return;
    }
    if close == Close::Silent {
        up.reset_on_close();
        drop(up);
        flags.lock().unwrap().insert(case);
        return;
    }
    if matches!(close, Close::Unparsed | Close::Cut) {
        // クライアントは残りを送る。読まないので、veil はすぐ書き込みで詰まる（本文の無い要求の `Cut` は、veil が応答を
        // 待っている）
        flags.lock().unwrap().insert(case.clone());
        std::thread::sleep(Duration::from_millis(300));
        hold_ktls_parser(up.socket());
    }
    let connection = if close == Close::Stall {
        ""
    } else {
        "Connection: close\r\n"
    };
    let framing = if close == Close::Cut {
        "Cache-Control: max-age=60\r\n"
    } else {
        "Content-Length: 5\r\n"
    };
    let reply = format!("HTTP/1.1 {status} Early\r\n{framing}{connection}\r\nearly");
    if up
        .stream()
        .write_all(reply.as_bytes())
        .and_then(|()| up.stream().flush())
        .is_err()
    {
        return;
    }
    match close {
        Close::Rst | Close::Unparsed => {
            // 200 は本文の無い後続の GET（未読が無く、元から FIN で閉じる筋書き）なので変えない
            if status != 200 {
                up.reset_on_close();
            }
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
        Close::Cut => {
            up.reset_on_close();
            drop(up);
        }
        Close::Silent => {}
        Close::Stall => {
            flags.lock().unwrap().insert(case);
            std::thread::sleep(Duration::from_secs(150));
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
    rest: usize,
    expect_close: bool,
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
        format!("Content-Length: {}", FIRST + rest)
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
        for _ in 0..rest / (64 * 1024) {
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
    // veil の期限（書き込み 30 秒）より十分に長く待つ
    let result = tokio::time::timeout(Duration::from_secs(90), async {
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
    .unwrap_or_else(|_| Err("no response in 90 s".to_string()));
    // 応答の後、veil はクライアントの接続を閉じる（本文の残りを次の要求として読まない）
    let result = match result {
        Ok(response) if expect_close => {
            let closed = tokio::time::timeout(Duration::from_secs(60), async {
                match rd.read(&mut tmp).await {
                    Ok(0) | Err(_) => Ok(()),
                    Ok(n) => Err(format!("{n} more bytes after the response {response:?}")),
                }
            })
            .await
            .unwrap_or_else(|_| Err(format!("not closed after the response {response:?}")));
            closed.map(|()| response)
        }
        other => other,
    };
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

/// グループ `b851u<i>` のブレーカーが開いたことがあるか
fn breaker_opened(metrics: &str, i: usize) -> bool {
    metrics.contains(&format!(
        "veil_circuit_breaker_open_total{{upstream=\"b851u{i}\"}}"
    ))
}

/// 中継の結果の記録は応答を書いた後なので、POST の要求が `posts` 件記録され（上流の結果の記録はその前に済む）、`done` が
/// 真になるまでメトリクスを読み直す。期限が切れたら最後に読んだものを返す（呼び出し側の断言で落ちる）
fn poll_metrics(port: u16, posts: usize, done: impl Fn(&str) -> bool) -> String {
    let mut metrics = String::new();
    wait_until(Duration::from_secs(30), || {
        metrics = http1_get(port, "/__metrics").unwrap().text();
        let recorded: f64 = metrics
            .lines()
            .filter(|l| {
                l.starts_with("veil_proxy_http_requests_total{") && l.contains("method=\"POST\"")
            })
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum();
        recorded as usize >= posts && done(&metrics)
    });
    metrics
}

/// 経路 × (ステータス, 閉じ方) の 1 行ごとに、別のグループ `b851u<N>` とルート `/u<N>/*` を持つ設定と、行の一覧
#[allow(clippy::too_many_arguments)]
fn matrix_config(
    ports: Ports,
    cert: &std::path::Path,
    key: &std::path::Path,
    up: u16,
    tls_up: u16,
    ca: &std::path::Path,
    kinds: &[Kind],
    cases: &[(u16, Close)],
    ktls: bool,
) -> (String, Vec<(Kind, u16, Close)>) {
    let mut listeners = listeners_toml(ports, cert, key);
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
                    tp(ca)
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
    (config, rows)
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
    let (mut tls_config, ca) = upstream_tls_server_config(dir.path());
    if cases.iter().any(|c| c.1 == Close::Unparsed) {
        // 握手の後のチケットが解析済みで残っていると、それを取り出した時に、続く応答も解析される
        Arc::make_mut(&mut tls_config).send_tls13_tickets = 0;
    }
    let tls_up = spawn_early_upstream(Some(tls_config), flags.clone(), hits.clone());

    let (config, rows) = matrix_config(ports, &cert, &key, up, tls_up, &ca, kinds, cases, ktls);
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
                h1_request(kind, ports, path, case, flags, REST, close != Close::Drain).await
            }
        });
        results.push(got);
    }
    let metrics = poll_metrics(ports.clear, rows.len(), |m| {
        rows.iter()
            .enumerate()
            .all(|(i, (_, _, close))| breaker_opened(m, i) == (*close == Close::Silent))
    });
    let mut table = String::new();
    let mut bad = 0;
    for (i, ((kind, status, close), got)) in rows.iter().zip(&results).enumerate() {
        let opened = breaker_opened(&metrics, i);
        let case = format!("case{i}x-");
        let seen = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(&case))
            .count();
        let ok = if *close == Close::Silent {
            // 応答が無ければ今のとおり 502 で、上流の失敗に数える
            matches!(got, Ok((502, _))) && opened && seen == 1
        } else {
            matches!(got, Ok((s, b)) if s == status && b == "early") && !opened && seen == 1
        };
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

/// B-1050: kTLS の上流の早い応答が、カーネルの解析の前に RST に追い越されても中継する
#[test]
fn b1050_ktls_reply_overtaken_by_the_reset_is_relayed() {
    if !ktls_case_runs() || !pidfd_getfd_runs() {
        return;
    }
    let ktls = Kind {
        name: "h1 ktls -> https (ktls upstream)",
        client_tls: true,
        upstream_tls: true,
        ..PLAIN
    };
    let kinds = [
        ktls,
        Kind {
            name: "h1 ktls chunked -> https (ktls upstream)",
            chunked: true,
            ..ktls
        },
        Kind {
            name: "h1 plain -> https (ktls upstream)",
            client_tls: false,
            ..ktls
        },
        Kind {
            name: "h2 ktls -> https (ktls upstream)",
            h2: true,
            ..ktls
        },
    ];
    let cases = [(413, Close::Unparsed), (401, Close::Unparsed)];
    run_matrix(&kinds, &cases, true);
}

/// HTTP/1.1（TLS）の GET を 1 つ送り、接続の終わりまで読む。戻り値は読んだバイト列と、終わり方（close_notify で終われば
/// `Ok`）
#[cfg(feature = "cache")]
async fn h1_get_to_end(port: u16, path: &str) -> (String, std::io::Result<()>) {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(b"http/1.1")));
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(name, tcp).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    tls.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(45), tls.read_to_end(&mut raw))
        .await
        .expect("veil did not close the connection in 45 s")
        .map(|_| ());
    (String::from_utf8_lossy(&raw).into_owned(), end)
}

/// HTTP/2（TLS）の GET を 1 つ送る。戻り値はステータスと、本文の終わり方
#[cfg(feature = "cache")]
async fn h2_get_status_and_end(port: u16, path: &str) -> (u16, Result<(), String>) {
    let client = h2_connect(true, port).await.unwrap();
    let req = h2_request(true, port, "GET", path, &[]);
    let mut client = client.ready().await.unwrap();
    let (response, _stream) = client.send_request(req, true).unwrap();
    tokio::time::timeout(Duration::from_secs(45), async {
        let response = response.await.unwrap();
        let status = response.status().as_u16();
        let mut body = response.into_body();
        while let Some(chunk) = body.data().await {
            match chunk {
                Ok(chunk) => {
                    let _ = body.flow_control().release_capacity(chunk.len());
                }
                Err(e) => return (status, Err(e.to_string())),
            }
        }
        (status, Ok(()))
    })
    .await
    .expect("no response in 45 s")
}

/// B-1050: kTLS の上流の、接続の終わりで決まる応答が、本文の途中で RST に切られたら、読み直しで届いた分を中継しても、
/// 下流へ完全な応答として渡さず（HTTP/1.1 は close_notify を送らない・HTTP/2 はストリームのリセット）、保存しない
#[cfg(feature = "cache")]
#[test]
fn b1050_ktls_cut_close_delimited_reply_stays_truncated() {
    if !ktls_case_runs() || !pidfd_getfd_runs() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let flags: Flags = Arc::default();
    let hits: Hits = Arc::default();
    let (mut tls_config, ca) = upstream_tls_server_config(dir.path());
    Arc::make_mut(&mut tls_config).send_tls13_tickets = 0;
    let up = spawn_early_upstream(Some(tls_config), flags, hits.clone());
    let listeners = listeners_toml(ports, &cert, &key).replace(
        "ktls_enabled = false",
        "ktls_enabled = true\nktls_fallback_enabled = false",
    );
    let config = format!(
        r#"{listeners}
[upstreams."b1050cut"]
servers = ["https://127.0.0.1:{up}"]
tls_ca = "{ca}"

[[route]]
[route.conditions]
path = "/cut/*"
[route.action]
type = "Proxy"
upstream = "b1050cut"
[route.cache]
enabled = true
methods = ["GET"]
cacheable_statuses = [200]
"#,
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (h1, h2) = ("/cut/case0x-200-cut", "/cut/case1x-200-cut");
        // 2 回目も上流へ届く（1 回目の切れた応答を保存していない）
        for round in 1..=2 {
            let (got, end) = h1_get_to_end(ports.tls, h1).await;
            assert!(
                got.starts_with("HTTP/1.1 200") && got.ends_with("\r\n\r\nearly"),
                "h1 #{round}: {got:?} {end:?}\n{}",
                veil.log()
            );
            assert!(
                end.is_err(),
                "h1 #{round}: a cut response ended with close_notify\n{}",
                veil.log()
            );
            let (status, end) = h2_get_status_and_end(ports.tls, h2).await;
            assert!(
                status == 200 && end.is_err(),
                "h2 #{round}: {status} {end:?}\n{}",
                veil.log()
            );
        }
        // ルートの接頭辞（`/cut`）は上流へ送らないので、最後の要素で数える
        for case in ["/case0x-200-cut", "/case1x-200-cut"] {
            let seen = hits.lock().unwrap().clone();
            let count = seen.iter().filter(|p| p.ends_with(case)).count();
            assert_eq!(count, 2, "{case}: {seen:?}\n{}", veil.log());
        }
    });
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
    let metrics = poll_metrics(ports.clear, 1, |_| true);
    assert!(
        !metrics.contains("veil_circuit_breaker_open_total{upstream=\"b851c\"}"),
        "{metrics}"
    );
}

/// 上流が本文の途中で応答せずに切る（RST）形は、今のとおり 502 で、上流の失敗に数える
#[test]
fn b851_upstream_that_closes_without_a_response_is_still_502() {
    let mut kinds = h1_kinds();
    kinds.extend(h2_kinds());
    run_matrix(&kinds, &[(413, Close::Silent)], false);
}

/// 上流が `connection: close` の無い早い応答を書いて、接続を閉じずに本文を読まない形: veil の書き込みが時間切れ（30 秒）に
/// なった後で応答を中継し、書きかけの本文を持つ上流の接続は使い回さない（次の要求は新しい接続で 200）
#[test]
fn b851_early_response_connection_is_not_reused() {
    let kinds = [
        PLAIN,
        Kind {
            name: "h1 plain -> https",
            upstream_tls: true,
            ..PLAIN
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let flags: Flags = Arc::default();
    let hits: Hits = Arc::default();
    let up = spawn_early_upstream(None, flags.clone(), hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_early_upstream(Some(tls_config), flags.clone(), hits.clone());
    let (config, _) = matrix_config(
        ports,
        &cert,
        &key,
        up,
        tls_up,
        &ca,
        &kinds,
        &[(413, Close::Stall)],
        false,
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // ループバックのバッファを確実に超える大きさ（書けなくなるまで送る）
    let request = |i: usize| {
        h1_request(
            kinds[i],
            ports,
            format!("/u{i}/case{i}x-413-stall"),
            format!("case{i}x"),
            flags.clone(),
            128 * 1024 * 1024,
            false,
        )
    };
    let got = rt.block_on(async { tokio::join!(request(0), request(1)) });
    for (i, got) in [got.0, got.1].into_iter().enumerate() {
        assert_eq!(
            got,
            Ok((413, "early".to_string())),
            "{}: {}",
            kinds[i].name,
            veil.log()
        );
        let next = http1_get(ports.clear, &format!("/u{i}/case{i}y-200-rst")).unwrap();
        assert_eq!(next.status, 200, "{}: {}", kinds[i].name, veil.log());
    }
}

/// HTTP/2 の下流が受けるフレーム: 応答は END_STREAM まで届き、本文を送り切っていないストリームは、その後の
/// RST_STREAM(NO_ERROR) で送信を止められる（RFC 9113 8.1）
#[test]
fn b851_h2_client_frames_end_stream_then_rst_no_error() {
    const DATA: u8 = 0;
    const HEADERS: u8 = 1;
    const RST_STREAM: u8 = 3;
    const SETTINGS: u8 = 4;
    fn frame(out: &mut Vec<u8>, ty: u8, flags: u8, stream: u32, payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(ty);
        out.push(flags);
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(payload);
    }
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let flags: Flags = Arc::default();
    let hits: Hits = Arc::default();
    let up = spawn_early_upstream(None, flags.clone(), hits.clone());
    let (tls_config, ca) = upstream_tls_server_config(dir.path());
    let tls_up = spawn_early_upstream(Some(tls_config), flags.clone(), hits.clone());
    let (config, _) = matrix_config(
        ports,
        &cert,
        &key,
        up,
        tls_up,
        &ca,
        &h2_kinds(),
        &[(413, Close::Rst)],
        false,
    );
    let veil = spawn_config(dir.path(), ports, &config);

    let tcp = connect(ports.tls).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls_client_config(b"h2")), name).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    let path = b"/u0/case0x-413-rst";
    // :method POST・:scheme https・:path・:authority（索引なしのリテラル）
    let mut block = vec![0x83, 0x87, 0x04, path.len() as u8];
    block.extend_from_slice(path);
    block.extend_from_slice(&[0x01, 9]);
    block.extend_from_slice(b"localhost");
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    frame(&mut out, SETTINGS, 0, 0, &[]);
    frame(&mut out, HEADERS, 0x4, 1, &block);
    frame(&mut out, DATA, 0, 1, &[b'a'; 16 * 1024]);
    tls.write_all(&out).unwrap();
    tls.flush().unwrap();
    assert!(
        wait_until(Duration::from_secs(30), || flags
            .lock()
            .unwrap()
            .contains("case0x")),
        "{}",
        veil.log()
    );
    out.clear();
    for _ in 0..2 {
        frame(&mut out, DATA, 0, 1, &[b'a'; 8 * 1024]);
    }
    tls.write_all(&out).unwrap();
    tls.flush().unwrap();

    // ストリーム 1 の（種類, フラグの END_STREAM, 本文か誤りコード）
    let mut seen: Vec<(u8, bool, Vec<u8>)> = Vec::new();
    loop {
        let mut head = [0u8; 9];
        if let Err(e) = tls.read_exact(&mut head) {
            panic!("{e} after {seen:?}\n{}", veil.log());
        }
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        let (ty, fl) = (head[3], head[4]);
        let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
        let mut payload = vec![0u8; len];
        tls.read_exact(&mut payload).unwrap();
        if ty == SETTINGS && fl & 0x1 == 0 {
            let mut ack = Vec::new();
            frame(&mut ack, SETTINGS, 0x1, 0, &[]);
            let _ = tls.write_all(&ack).and_then(|()| tls.flush());
        }
        if stream != 1 || !matches!(ty, DATA | HEADERS | RST_STREAM) {
            continue;
        }
        let end = ty != RST_STREAM && fl & 0x1 != 0;
        if ty == HEADERS {
            payload.clear();
        }
        seen.push((ty, end, payload));
        if ty == RST_STREAM {
            break;
        }
    }
    let body: Vec<u8> = seen
        .iter()
        .filter(|f| f.0 == DATA)
        .flat_map(|f| f.2.clone())
        .collect();
    let ended = seen.iter().position(|f| f.1);
    assert!(
        seen.first().is_some_and(|f| f.0 == HEADERS)
            && body == b"early"
            && ended == Some(seen.len() - 2)
            && seen.last().is_some_and(|f| f.2 == [0, 0, 0, 0]),
        "stream 1 frames (type, END_STREAM, payload): {seen:?}\n{}",
        veil.log()
    );
}
