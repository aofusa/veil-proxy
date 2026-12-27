//! B-1167 の切り分け（main へ入れない）: veil を使わない受け付けの再現。std と libc だけで書く。
//!
//! 1 周 = ノンブロッキングの connect を 4 本ほぼ同時に張り、確立したものから 40 バイトを送る。受け付けは偽の上流と同じ形
//! （1 本のスレッドが受理し、接続ごとのスレッドが読む）。2 秒で 4 本がそろわなければ、もう 1 本つないで（突いて）、残りが
//! 来るかを見る。`blocking` は期限なしのブロッキングの `accept`、`polling` は対照の `poll(2)`（1 秒）+ ノンブロッキングの
//! `accept`。`kqueue`（BSD・macOS だけ）は製品の reactor と同じ形（ノンブロッキングの `accept` を先に試し、`WouldBlock` なら
//! `EVFILT_READ` を `EV_ADD|EV_ONESHOT` で登録して `kevent` で 1 秒まで待つ）。周の数は環境変数 `B1167_ROUNDS`（既定 2000）。
//!
//! クライアントは既定では 1 本のスレッドが 4 本を続けて張る（`serial`）。環境変数 `B1167_CLIENTS=parallel` か、名前が
//! `_parallel` で終わる試験は、使い回す 4 本のスレッドが周ごとに barrier でそろえて同時に張る。終わりの行の `late` は、
//! `poll`・`kevent` が期限切れになった後の `accept` で受理した数（起こされていれば 0 のはず）。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};

/// 1 周の接続の数
const CONNS: usize = 4;
/// 1 本が送るバイト数。先頭の 4 バイトは周の番号
const MSG: usize = 40;
/// 接続の確立と、知らせを待つ期限
const ROUND_WAIT: Duration = Duration::from_secs(2);
const DEFAULT_ROUNDS: usize = 2000;
/// 止まった周などを 1 行ずつ出す件数の上限
const REPORT: usize = 20;

#[derive(Clone, Copy)]
enum Mode {
    Blocking,
    Polling,
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    Kqueue,
}

/// クライアントの張り方
#[derive(Clone, Copy)]
enum Clients {
    /// 1 本のスレッドが続けて張る
    Serial,
    /// 4 本のスレッドが同時に張る
    Parallel,
}

impl Clients {
    fn from_env() -> Self {
        match std::env::var("B1167_CLIENTS").as_deref() {
            Err(_) | Ok("serial") => Clients::Serial,
            Ok("parallel") => Clients::Parallel,
            Ok(v) => panic!("B1167_CLIENTS must be serial or parallel: {v}"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Clients::Serial => "serial",
            Clients::Parallel => "parallel",
        }
    }
}

/// 同時に張るスレッドの列。周ごとに作らず、使い回す
struct Connectors {
    jobs: Vec<mpsc::Sender<(u16, [u8; MSG])>>,
    done: mpsc::Receiver<std::io::Result<Vec<TcpStream>>>,
}

impl Connectors {
    fn start() -> Self {
        let barrier = Arc::new(Barrier::new(CONNS));
        let (done_tx, done) = mpsc::channel();
        let jobs = (0..CONNS)
            .map(|_| {
                let (tx, rx) = mpsc::channel::<(u16, [u8; MSG])>();
                let (barrier, done_tx) = (Arc::clone(&barrier), done_tx.clone());
                std::thread::spawn(move || {
                    for (port, msg) in rx {
                        barrier.wait();
                        if done_tx.send(connect_all(port, 1, &msg)).is_err() {
                            break;
                        }
                    }
                });
                tx
            })
            .collect();
        Self { jobs, done }
    }

    /// 各スレッドが 1 本ずつ張る。全部の結果を受け取ってから返す
    fn connect(&self, port: u16, msg: [u8; MSG]) -> std::io::Result<Vec<TcpStream>> {
        for job in &self.jobs {
            job.send((port, msg)).expect("a connector thread ended");
        }
        let results: Vec<_> = (0..CONNS)
            .map(|_| self.done.recv().expect("a connector thread ended"))
            .collect();
        let mut conns = Vec::with_capacity(CONNS);
        for r in results {
            conns.extend(r?);
        }
        Ok(conns)
    }
}

/// 受け付ける側
struct Server {
    port: u16,
    /// 40 バイトを読み切った接続の、周の番号
    got: mpsc::Receiver<u32>,
    /// 受理した接続の数
    accepted: Arc<AtomicUsize>,
    /// `poll`・`kevent` が期限切れになった後の `accept` で受理した数（`polling`・`kqueue` だけ）
    late: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start(mode: Mode) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, got) = mpsc::channel();
        let accepted = Arc::new(AtomicUsize::new(0));
        let late = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (count, late_count, stopped) =
            (Arc::clone(&accepted), Arc::clone(&late), Arc::clone(&stop));
        match mode {
            Mode::Blocking => {
                std::thread::spawn(move || loop {
                    let s = l.accept();
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok((s, _)) = s else { continue };
                    count.fetch_add(1, Ordering::SeqCst);
                    hand_off(s, tx.clone());
                });
            }
            Mode::Polling => {
                l.set_nonblocking(true).unwrap();
                std::thread::spawn(move || {
                    let mut timed_out = false;
                    while !stopped.load(Ordering::SeqCst) {
                        match l.accept() {
                            Ok((s, _)) => {
                                // BSD では、受理した口が待ち受けの印を引き継ぎ得る
                                s.set_nonblocking(false).expect("set_nonblocking(false)");
                                if timed_out {
                                    late_count.fetch_add(1, Ordering::SeqCst);
                                }
                                count.fetch_add(1, Ordering::SeqCst);
                                hand_off(s, tx.clone());
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                let mut fds = [pollfd(l.as_raw_fd(), libc::POLLIN)];
                                timed_out = poll(&mut fds, Duration::from_secs(1)) == 0;
                            }
                            Err(_) => {}
                        }
                    }
                });
            }
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            Mode::Kqueue => {
                l.set_nonblocking(true).unwrap();
                std::thread::spawn(move || {
                    let kq = Kqueue::new();
                    let mut timed_out = false;
                    while !stopped.load(Ordering::SeqCst) {
                        match l.accept() {
                            Ok((s, _)) => {
                                s.set_nonblocking(false).expect("set_nonblocking(false)");
                                if timed_out {
                                    late_count.fetch_add(1, Ordering::SeqCst);
                                }
                                count.fetch_add(1, Ordering::SeqCst);
                                hand_off(s, tx.clone());
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                timed_out =
                                    !kq.wait_readable(l.as_raw_fd(), Duration::from_secs(1));
                            }
                            Err(_) => {}
                        }
                    }
                });
            }
        }
        Self {
            port,
            got,
            accepted,
            late,
            stop,
        }
    }

    /// 周 `round` の知らせを、`want` 個そろうか `timeout` まで数える（前の周の遅れた知らせは捨てる）
    fn arrivals(&self, round: u32, want: usize, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let mut n = 0;
        while n < want {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.got.recv_timeout(left) {
                Ok(r) if r == round => n += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        n
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 待っている `accept` を起こす
        let _ = connect_all(self.port, 1, &[]);
    }
}

/// 製品の reactor（`src/runtime/reactor/kqueue.rs`）と同じ登録: `EV_ADD|EV_ONESHOT` の変更と待ちを 1 回の `kevent` で渡す
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
struct Kqueue(std::os::fd::OwnedFd);

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
impl Kqueue {
    fn new() -> Self {
        // SAFETY: 引数は無い
        let kq = unsafe { libc::kqueue() };
        assert!(kq >= 0, "kqueue: {}", std::io::Error::last_os_error());
        // SAFETY: 上で作った記述子で、ほかに持ち主は無い
        Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(kq) })
    }

    /// `fd` が読めるまで `timeout` まで待つ。期限切れなら `false`
    fn wait_readable(&self, fd: std::os::fd::RawFd, timeout: Duration) -> bool {
        // SAFETY: `kevent` は全部 0 で有効な値
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = fd as libc::uintptr_t;
        change.filter = libc::EVFILT_READ as _;
        change.flags = (libc::EV_ADD | libc::EV_ONESHOT) as _;
        // SAFETY: 同上
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        // SAFETY: 変更・受け取りの列はそれぞれ 1 要素で、呼び出しの間有効（個数の型は OS ごとに違う）
        let n = unsafe { libc::kevent(self.0.as_raw_fd(), &change, 1, &mut event, 1, &ts) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            assert!(e.kind() == std::io::ErrorKind::Interrupted, "kevent: {e}");
            return true;
        }
        assert!(
            n == 0 || (event.flags & libc::EV_ERROR) == 0,
            "kevent reported EV_ERROR for the listener"
        );
        n > 0
    }
}

/// 接続ごとのスレッドで 40 バイトを読み切り、周の番号を知らせて閉じる
fn hand_off(mut s: TcpStream, tx: mpsc::Sender<u32>) {
    std::thread::spawn(move || {
        let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
        let mut buf = [0u8; MSG];
        if s.read_exact(&mut buf).is_ok() {
            let _ = tx.send(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]));
        }
    });
}

fn pollfd(fd: libc::c_int, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// `poll(2)`。`EINTR` は 0 でも正でもない値で返る
fn poll(fds: &mut [libc::pollfd], timeout: Duration) -> libc::c_int {
    // SAFETY: `fds` は有効な `pollfd` の列で、その長さを渡す
    unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            timeout.as_millis() as libc::c_int,
        )
    }
}

/// `127.0.0.1:port` へのノンブロッキングの connect を始める
fn start_connect(port: u16) -> std::io::Result<TcpStream> {
    // SAFETY: 引数は定数
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: 上で作った fd で、ほかに持ち主は無い
    let s = unsafe { TcpStream::from_raw_fd(fd) };
    s.set_nonblocking(true)?;
    // SAFETY: `sockaddr_in` は全部 0 で有効な値
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_port = port.to_be();
    sa.sin_addr.s_addr = u32::from(Ipv4Addr::LOCALHOST).to_be();
    // SAFETY: `sa` は呼び出しの間有効で、長さはその型の大きさ
    let rc = unsafe {
        libc::connect(
            fd,
            &sa as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
    }
    Ok(s)
}

/// `n` 本の connect を続けて始め、`poll(2)` で確立を待ち、確立したものから `msg` を送る
fn connect_all(port: u16, n: usize, msg: &[u8]) -> std::io::Result<Vec<TcpStream>> {
    let conns = (0..n)
        .map(|_| start_connect(port))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut fds: Vec<libc::pollfd> = conns
        .iter()
        .map(|s| pollfd(s.as_raw_fd(), libc::POLLOUT))
        .collect();
    let deadline = Instant::now() + ROUND_WAIT;
    let mut pending = n;
    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{pending} of {n} connects were not established"),
            ));
        }
        if poll(&mut fds, left) < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
            continue;
        }
        for (fd, mut s) in fds.iter_mut().zip(&conns) {
            if fd.fd >= 0 && fd.revents != 0 {
                if let Some(e) = s.take_error()? {
                    return Err(e);
                }
                s.write_all(msg)?;
                // `poll` は負の fd を読み飛ばす
                fd.fd = -1;
                pending -= 1;
            }
        }
    }
    Ok(conns)
}

/// 受け付ける側が閉じるのを待ってから閉じる（`TIME_WAIT` を受け付けの側に置き、周を多くしても番号を使い切らない）
fn close_after_peer(conns: Vec<TcpStream>) {
    for s in conns {
        let mut fds = [pollfd(s.as_raw_fd(), libc::POLLIN)];
        poll(&mut fds, Duration::from_secs(1));
    }
}

/// 標準エラーへ直に書く（成功した試験の `eprintln!` は libtest が捕まえて出さない）
fn report(name: &str, line: &str) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "B1167 accept probe [{name}]: {line}"
    );
}

fn run(mode: Mode, name: &str, clients: Clients) {
    let rounds: usize = std::env::var("B1167_ROUNDS").map_or(DEFAULT_ROUNDS, |v| {
        v.parse().expect("B1167_ROUNDS must be a number")
    });
    let server = Server::start(mode);
    let connectors = match clients {
        Clients::Serial => None,
        Clients::Parallel => Some(Connectors::start()),
    };
    let (mut stuck, mut recovered, mut connect_errors) = (0usize, 0usize, 0usize);
    let mut max_wait = Duration::ZERO;
    for round in 0..rounds as u32 {
        let mut msg = [b'x'; MSG];
        msg[..4].copy_from_slice(&round.to_le_bytes());
        let base = server.accepted.load(Ordering::SeqCst);
        let started = Instant::now();
        let connected = match &connectors {
            None => connect_all(server.port, CONNS, &msg),
            Some(c) => c.connect(server.port, msg),
        };
        let conns = match connected {
            Ok(c) => c,
            Err(e) => {
                connect_errors += 1;
                if connect_errors <= REPORT {
                    report(name, &format!("round={round} connect failed: {e}"));
                }
                continue;
            }
        };
        let arrived = server.arrivals(round, CONNS, ROUND_WAIT);
        max_wait = max_wait.max(started.elapsed());
        if arrived < CONNS {
            stuck += 1;
            // この周で受理した数（前の周の遅れた受理も入り得る）
            let before = server.accepted.load(Ordering::SeqCst) - base;
            let poke = connect_all(server.port, 1, &[]);
            let more = server.arrivals(round, CONNS - arrived, ROUND_WAIT);
            recovered += more;
            let after = server.accepted.load(Ordering::SeqCst) - base;
            if stuck <= REPORT {
                let failed = poke
                    .as_ref()
                    .err()
                    .map_or_else(String::new, |e| format!(" poke failed: {e}"));
                report(
                    name,
                    &format!(
                        "round={round} arrived={arrived}/{CONNS} after_poke={more} \
                         accepted_before_poke={before} accepted_after_poke={after}{failed}"
                    ),
                );
            }
        }
        close_after_peer(conns);
    }
    let late = server.late.load(Ordering::SeqCst);
    if late > 0 {
        report(name, &format!("accepted after a wait timeout: {late}"));
    }
    let _ = writeln!(
        std::io::stderr().lock(),
        "B1167 accept probe [{name}]: rounds={rounds} stuck={stuck} recovered_by_poke={recovered} \
         max_wait_ms={} clients={} late={late}",
        max_wait.as_millis(),
        clients.name()
    );
    assert!(
        stuck == 0 && connect_errors == 0,
        "stuck rounds: {stuck}, failed connects: {connect_errors} (of {rounds} rounds)"
    );
}

#[test]
fn b1167_accept_probe_blocking() {
    run(Mode::Blocking, "blocking", Clients::from_env());
}

#[test]
fn b1167_accept_probe_blocking_parallel() {
    run(Mode::Blocking, "blocking", Clients::Parallel);
}

#[test]
fn b1167_accept_probe_polling() {
    run(Mode::Polling, "polling", Clients::from_env());
}

#[test]
fn b1167_accept_probe_polling_parallel() {
    run(Mode::Polling, "polling", Clients::Parallel);
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
#[test]
fn b1167_accept_probe_kqueue() {
    run(Mode::Kqueue, "kqueue", Clients::from_env());
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
#[test]
fn b1167_accept_probe_kqueue_parallel() {
    run(Mode::Kqueue, "kqueue", Clients::Parallel);
}
