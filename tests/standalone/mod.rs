//! 自己完結型 E2E の共通ハーネス（veil プロセスの起動・停止、平文 HTTP/1.1 クライアント）。
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub mod parity;

/// cargo がビルドした veil バイナリ。
pub fn veil_bin() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_veil"));
    #[cfg(target_os = "netbsd")]
    allow_mprotect_once(&bin);
    bin
}

/// kTLS の場合を回すか（B-694）。自己完結型 E2E の kTLS の場合は、飛ばす判定をここへ集める。
///
/// Linux の `ktls` の feature のビルドで、カーネルが `/proc/sys/net/ipv4/tcp_available_ulp` に `tls` を挙げているときに
/// true。ULP が無いときは、既定では理由を標準エラーへ出して false（その場合を飛ばす）。`VEIL_E2E_REQUIRE_KTLS=1` のときは
/// 飛ばさずに panic する（CI で黙って飛ばされ、走ったかがログから分からなくなるのを防ぐ）。Linux 以外・`ktls` の無いビルドでは
/// kTLS が走り得ないので、変数によらず panic せずに false を返す（呼ぶ試験が unix だけなので、Windows では作らない）。
#[cfg(unix)]
pub fn ktls_case_runs() -> bool {
    if !cfg!(all(target_os = "linux", feature = "ktls")) {
        return false;
    }
    let ulp = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_available_ulp").unwrap_or_default();
    if ulp.split_whitespace().any(|u| u == "tls") {
        return true;
    }
    if std::env::var("VEIL_E2E_REQUIRE_KTLS").as_deref() == Ok("1") {
        panic!(
            "VEIL_E2E_REQUIRE_KTLS=1 but the kernel tls ULP is not available \
             (tcp_available_ulp = {ulp:?}); load it with `modprobe tls`"
        );
    }
    eprintln!("skipped the kTLS case: the kernel tls ULP is not available ({ulp:?})");
    false
}

/// NetBSD は PaX MPROTECT がシステム全体で有効で、veil の WASM（wasmtime）の起動が EACCES で失敗する（B-60）。
/// E2E（`tests/e2e_setup.sh`）と同じくバイナリに `paxctl +m` を掛ける（自己完結型 E2E は掛けておらず、WASM を使う試験が
/// 落ちていた。B-365）。最初の 1 回だけ働く。
#[cfg(target_os = "netbsd")]
fn allow_mprotect_once(bin: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(
        || match Command::new("/usr/sbin/paxctl").arg("+m").arg(bin).status() {
            Ok(s) if s.success() => {}
            r => eprintln!(
                "paxctl +m {} failed ({:?}); tests that run WASM modules may fail",
                bin.display(),
                r
            ),
        },
    );
}

/// 設定（TOML の基本文字列）に埋め込むパス。Windows の `\\` はエスケープとして読まれるので `/` にする。
pub fn tp(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// この試験のプロセスの fd の上限（ソフト）をハードの上限（65536 まで）へ上げ、前後の値を 1 行出す。
///
/// OpenBSD は ssh の root でもソフトの上限が 128 で、並列の試験の接続・ランタイム・一時ファイルで足りなくなる（B-359）。
/// 最初の 1 回だけ働く。上げられないときはそのまま続ける。macOS はハードが無制限でも `OPEN_MAX`（10240）を超える値を
/// 拒否するので、そこまでにする。
#[cfg(unix)]
fn raise_nofile_limit() {
    static RAISED: std::sync::Once = std::sync::Once::new();
    RAISED.call_once(|| {
        let Some(before) = nofile_limit() else {
            return;
        };
        let cap: libc::rlim_t = if cfg!(target_os = "macos") {
            10240
        } else {
            65536
        };
        let target = before.rlim_max.min(cap);
        if before.rlim_cur < target {
            let mut limit = before;
            limit.rlim_cur = target;
            // SAFETY: 有効な rlimit のポインタを渡すだけ。プロセス全体の値を上げても他のスレッドの動作は変わらない
            unsafe {
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
        let after = nofile_limit().unwrap_or(before);
        // 成功した試験の行も実行のログに残るように、標準エラーへ直接書く
        let _ = writeln!(
            std::io::stderr().lock(),
            "B1144 fd limit: {} -> {} (hard {})",
            before.rlim_cur,
            after.rlim_cur,
            before.rlim_max
        );
    });
}

#[cfg(not(unix))]
fn raise_nofile_limit() {}

/// このプロセスの `RLIMIT_NOFILE`
#[cfg(unix)]
fn nofile_limit() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: 有効な rlimit のポインタを渡すだけ
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0).then_some(limit)
}

/// このプロセスが今開いている記述子の数と、そのうちのソケット・待ち受けているソケットの数
#[cfg(unix)]
#[derive(Debug, Default)]
struct OpenFds {
    all: usize,
    sockets: usize,
    /// `SO_ACCEPTCONN` を読めない OS（macOS 等）では `None`
    listening: Option<usize>,
}

/// 番号を順に調べて数える（`/proc` の無い OS でも、記述子を 1 つも使わずに数えられる。上限まで使い切った後に呼ぶ）
#[cfg(unix)]
fn open_fds() -> OpenFds {
    let end = nofile_limit().map_or(0, |l| l.rlim_cur.min(65536) as libc::c_int);
    let mut count = OpenFds::default();
    for fd in 0..end {
        // SAFETY: 番号を調べるだけ。開いていなければ -1（EBADF）
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            continue;
        }
        count.all += 1;
        // SAFETY: 全部が 0 の `stat` は有効な値で、`fstat` が書き込むだけ
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: 書き込み先は有効
        if unsafe { libc::fstat(fd, &mut stat) } != 0
            || stat.st_mode & libc::S_IFMT != libc::S_IFSOCK
        {
            continue;
        }
        count.sockets += 1;
        let mut listening: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: 書き込み先の値と長さは有効で、大きさが合っている
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                &mut listening as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        if rc == 0 {
            *count.listening.get_or_insert(0) += usize::from(listening != 0);
        }
    }
    count
}

/// 記述子を使い切った失敗（EMFILE）なら、今開いている数を標準エラーへ 1 行出す（B-1144）。数えるのは unix だけ
#[cfg(unix)]
pub fn report_emfile(what: &str, error: &dyn std::fmt::Display) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if !error
        .to_string()
        .contains(&format!("(os error {})", libc::EMFILE))
    {
        return;
    }
    // 起動の待ちのように同じ失敗を繰り返す所があるので、行数を抑える
    static LINES: AtomicUsize = AtomicUsize::new(0);
    if LINES.fetch_add(1, Ordering::Relaxed) >= 8 {
        return;
    }
    let open = open_fds();
    let limit = nofile_limit().map_or(0, |l| l.rlim_cur.min(65536) as libc::c_int);
    let listening = open
        .listening
        .map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let _ = writeln!(
        std::io::stderr().lock(),
        "B1144 too many open files: {what}: {} open ({} sockets, {listening} listening), limit {limit}",
        open.all,
        open.sockets
    );
}

#[cfg(not(unix))]
pub fn report_emfile(_what: &str, _error: &dyn std::fmt::Display) {}

/// 成功の値を返す。失敗なら（EMFILE なら開いている数を出して）`failed to <what>` で panic する
#[track_caller]
pub fn ok_or_report<T>(result: std::io::Result<T>, what: &str) -> T {
    match result {
        Ok(v) => v,
        Err(e) => {
            report_emfile(what, &e);
            panic!("failed to {what}: {e:?}");
        }
    }
}

/// 試験が終わったら立てる旗と、待っている `accept` を起こす宛先
type FakeUpstream = (Arc<AtomicBool>, SocketAddr);

thread_local! {
    /// この試験（のスレッド）の偽の上流。スレッドが終わると送り口が落ちて、[`watch_test_end`] のスレッドが受け付けを終わらせる
    static FAKE_UPSTREAMS: mpsc::Sender<FakeUpstream> = watch_test_end();
}

/// 送り口が落ちる（試験のスレッドが終わる）まで待って、預かった受け付けを終わらせるスレッドを起動する。接続を
/// スレッドローカルの破棄の中で張らないのは、Windows の破棄がローダーのロックの下で走り得るため
fn watch_test_end() -> mpsc::Sender<FakeUpstream> {
    let (tx, rx) = mpsc::channel::<FakeUpstream>();
    std::thread::spawn(move || {
        let upstreams: Vec<FakeUpstream> = rx.iter().collect();
        for (ended, addr) in upstreams {
            ended.store(true, Ordering::SeqCst);
            // 待っている `accept` を起こす。先に閉じていれば拒まれるだけ
            let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
        }
    });
    tx
}

/// 偽の上流の受け付け `l` を、呼んだ試験の終わりで終わらせる（B-1144）。返す旗は試験が終わると立ち、そのとき `l` へ
/// 1 度つないで、待っている `accept` を起こす。`accept` した側は旗を見て輪を抜け、`l` を落とす。
///
/// 受け付けの輪はそれ自身では終わらないので、以前は試験が終わっても受け付けの口（tokio の上流はランタイムの記述子も）が
/// 試験のプロセスに残り、全部を回すと記述子の上限に当たった。
///
/// 終わりは、呼んだスレッドの終わり。試験の中で起こしたスレッドから呼ぶなら、上流を使い終わるまでそのスレッドが生きて
/// いること（先に終わると口が閉じ、その後の接続は拒まれる）
pub fn stop_at_test_end(l: &TcpListener) -> Arc<AtomicBool> {
    let mut addr = l.local_addr().unwrap();
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    let ended = Arc::new(AtomicBool::new(false));
    FAKE_UPSTREAMS.with(|tx| tx.send((ended.clone(), addr)).unwrap());
    ended
}

/// `l.incoming()` の代わり: 呼んだ試験が終わると列が終わり、`l` は閉じる（[`stop_at_test_end`]）。偽の上流の受け付けの
/// 輪は、これ（tokio の上流は [`tokio_incoming_until_test_end`]）を使う。渡す口はブロッキング。
///
/// 期限なしのブロッキングの `accept(2)` は、接続が受け付けの列に在るのに起こされない事が在る（OpenBSD で、veil を使わない
/// 再現でも観測。B-1167）ので、Unix では待ち受けの口をノンブロッキングにして `poll(2)` で待ち、起こされなくても期限ごとに
/// 見直す
pub fn incoming_until_test_end(
    l: TcpListener,
) -> impl Iterator<Item = std::io::Result<TcpStream>> + Send + 'static {
    let ended = stop_at_test_end(&l);
    #[cfg(unix)]
    l.set_nonblocking(true)
        .expect("set the fake upstream listener non-blocking");
    std::iter::from_fn(move || {
        let accepted = next_accept(&l, &ended)?;
        (!ended.load(Ordering::SeqCst)).then_some(accepted)
    })
}

/// ノンブロッキングの `l` から次の接続を受ける。`ended` が立っていれば `None`
#[cfg(unix)]
fn next_accept(l: &TcpListener, ended: &AtomicBool) -> Option<std::io::Result<TcpStream>> {
    use std::os::fd::AsRawFd;
    /// 起こされなかった時に、受け付けの列を見直すまでの時間
    const RECHECK_MS: libc::c_int = 250;
    while !ended.load(Ordering::SeqCst) {
        match l.accept() {
            // BSD・macOS は、受理した口が待ち受けのノンブロッキングを引き継ぐ
            Ok((s, _)) => return Some(s.set_nonblocking(false).map(|()| s)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Some(Err(e)),
        }
        let mut fd = libc::pollfd {
            fd: l.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` は 1 要素の pollfd で呼び出しの間は生きていて、記述子は `l` が開いたまま持つ
        if unsafe { libc::poll(&mut fd, 1, RECHECK_MS) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Some(Err(e));
            }
        }
    }
    None
}

/// Windows はブロッキングの `accept` のまま（起こされない現象を観測したのは OpenBSD だけで、`poll(2)` も無い）。終わりは
/// [`stop_at_test_end`] の起こすための接続で知る
#[cfg(not(unix))]
fn next_accept(l: &TcpListener, _ended: &AtomicBool) -> Option<std::io::Result<TcpStream>> {
    Some(l.accept().map(|(s, _)| s))
}

/// tokio の偽の上流の受け付け: [`incoming_until_test_end`] を std のスレッドで回し、受理した口をノンブロッキングにして渡す
/// （受ける側が `tokio::net::TcpStream::from_std` で自分のランタイムに登録する）。試験が終わると列が閉じる。呼ぶスレッドの
/// 条件は [`stop_at_test_end`] と同じ
pub fn tokio_incoming_until_test_end(
    l: TcpListener,
) -> tokio::sync::mpsc::UnboundedReceiver<TcpStream> {
    let incoming = incoming_until_test_end(l);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for s in incoming.flatten() {
            s.set_nonblocking(true)
                .expect("set the accepted socket non-blocking");
            if tx.send(s).is_err() {
                return;
            }
        }
    });
    rx
}

/// B-1167: 同時に張られた接続を、偽の上流の受け付けは全部、ブロッキングの口で渡す
#[test]
fn b1167_a_fake_upstream_hands_over_every_simultaneous_connection() {
    const ROUNDS: usize = 200;
    const CLIENTS: usize = 4;
    let (done_tx, done) = mpsc::channel();
    // 試験のスレッドの代わり
    std::thread::spawn(move || {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let incoming = incoming_until_test_end(l);
        let (served_tx, served) = mpsc::channel();
        std::thread::spawn(move || {
            for s in incoming {
                served_tx.send(s.unwrap()).unwrap();
            }
            done_tx.send(()).unwrap();
        });
        for round in 0..ROUNDS {
            let start = std::sync::Barrier::new(CLIENTS);
            std::thread::scope(|scope| {
                let clients: Vec<_> = (0..CLIENTS)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            let mut c =
                                TcpStream::connect_timeout(&addr, Duration::from_secs(10)).unwrap();
                            // 受ける側が先に読み始めるように、少し待ってから送る
                            std::thread::sleep(Duration::from_millis(10));
                            c.write_all(b"x").unwrap();
                            c
                        })
                    })
                    .collect();
                let deadline = Instant::now() + Duration::from_secs(2);
                for n in 0..CLIENTS {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let mut s = served.recv_timeout(left).unwrap_or_else(|e| {
                        panic!("round {round}: {n} of {CLIENTS} connections handed over: {e}")
                    });
                    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    let mut byte = [0];
                    s.read_exact(&mut byte)
                        .unwrap_or_else(|e| panic!("round {round}: read from the accepted: {e}"));
                }
                for c in clients {
                    drop(c.join().unwrap());
                }
            });
        }
    })
    .join()
    .unwrap();
    done.recv_timeout(Duration::from_secs(10))
        .expect("the accept loop did not end");
}

/// B-1144: 偽の上流の受け付けは、作った試験のスレッドが終わると終わる
#[test]
fn b1144_a_fake_upstream_stops_accepting_when_its_test_ends() {
    let (served_tx, served) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    // 試験のスレッドの代わり
    std::thread::spawn(move || {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let incoming = incoming_until_test_end(l);
        std::thread::spawn(move || {
            let mut accepted = 0;
            for s in incoming {
                s.unwrap();
                accepted += 1;
                served_tx.send(()).unwrap();
            }
            done_tx.send(accepted).unwrap();
        });
        let _client = connect(port).unwrap();
        served.recv_timeout(Duration::from_secs(10)).unwrap();
    })
    .join()
    .unwrap();
    let accepted = done
        .recv_timeout(Duration::from_secs(10))
        .expect("the accept loop did not end");
    // 起こすための接続は、上流の接続として渡さない
    assert_eq!(accepted, 1);
}

/// B-1144: 開いている記述子の数え方は、ソケットと、読める OS では待ち受けているソケットを見分ける
#[cfg(unix)]
#[test]
fn b1144_open_fds_counts_listening_sockets() {
    let _listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let open = open_fds();
    assert!(open.sockets >= 1 && open.all >= open.sockets, "{open:?}");
    // Linux と FreeBSD は `SO_ACCEPTCONN` が読める
    if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        assert!(open.listening.is_some_and(|n| n >= 1), "{open:?}");
    }
}

/// 接続が必ず拒まれる 127.0.0.1 の TCP のポート（上流へつながらない 502 の試験に使う）。落とすと解放する。
///
/// unix では bind だけして listen しないソケットを持ち、持っている間はほかの試験のプロセス（`free_port`）もそのポートで
/// 待ち受けられない（以前は `free_port` の番号を空けておくだけで、同じ機械の別の試験のプロセスの veil がそのポートで待ち受け
/// 得た）。ただし、bind だけのソケット宛ての SYN に RST を返すのは Linux・FreeBSD で、OpenBSD・NetBSD は古い BSD の動きの
/// まま CLOSED の状態のソケット宛ての segment を黙って捨てる（接続は拒まれず、veil は接続の期限まで待って 504 を返した。B-626
/// の見直し 5。macOS も同じかもしれない）。そこで bind の後に 1 回つないでみて（[`REFUSAL_PROBE`] の内）、拒まれた
/// （`ConnectionRefused`）ときだけそのソケットを持つ。拒まれなければ閉じて、unix 以外と同じく空いている番号を閉じたまま返す
/// （ソケットの無い番号はどの OS も拒む。その OS では番号を持っておけず、別の試験のプロセスが待ち受け得るのは以前と同じ）
pub struct RefusingPort {
    /// 持っている bind だけのソケット（拒まれると確かめたときだけ。`None` は番号を空けておくだけ）
    #[cfg(unix)]
    fd: Option<libc::c_int>,
    pub port: u16,
}

/// [`RefusingPort::reserve`] が、bind だけのソケットへの接続が拒まれるかを確かめる期限（拒む OS では待たずに拒まれる）
#[cfg(unix)]
const REFUSAL_PROBE: Duration = Duration::from_millis(300);

impl RefusingPort {
    #[cfg(unix)]
    pub fn reserve() -> Self {
        let (fd, port) = Self::bind_without_listening();
        match connect_once(port, REFUSAL_PROBE) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                Self { fd: Some(fd), port }
            }
            probe => {
                eprintln!(
                    "a bound socket that does not listen is not refused here ({:?}); using a closed port instead",
                    probe.map(|_| ())
                );
                // SAFETY: `bind_without_listening` が作り、ほかに渡していない fd を 1 度だけ閉じる
                unsafe {
                    libc::close(fd);
                }
                Self::closed()
            }
        }
    }

    /// unix 以外は番号を空けておくだけ（[`free_port`]）
    #[cfg(not(unix))]
    pub fn reserve() -> Self {
        Self::closed()
    }

    /// 空いている番号を閉じたまま返す（[`Self::reserve`] が bind だけのソケットは拒まれないと分かったとき・unix 以外。番号は
    /// 持たない）
    pub fn closed() -> Self {
        Self {
            #[cfg(unix)]
            fd: None,
            port: free_port(),
        }
    }

    /// 127.0.0.1 の空いている番号に bind だけして listen しないソケットと、その番号
    #[cfg(unix)]
    fn bind_without_listening() -> (libc::c_int, u16) {
        // SAFETY: socket・bind・getsockname に渡すのは、この関数の中で作った有効な fd と、大きさを合わせた
        // sockaddr_in・socklen_t だけ
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let mut sa: libc::sockaddr_in = std::mem::zeroed();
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
            sa.sin_port = 0;
            sa.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
            let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let rc = libc::bind(
                fd,
                &sa as *const libc::sockaddr_in as *const libc::sockaddr,
                len,
            );
            assert_eq!(rc, 0, "bind: {}", std::io::Error::last_os_error());
            let rc = libc::getsockname(
                fd,
                &mut sa as *mut libc::sockaddr_in as *mut libc::sockaddr,
                &mut len,
            );
            assert_eq!(rc, 0, "getsockname: {}", std::io::Error::last_os_error());
            (fd, u16::from_be(sa.sin_port))
        }
    }
}

#[cfg(unix)]
impl Drop for RefusingPort {
    fn drop(&mut self) {
        if let Some(fd) = self.fd {
            // SAFETY: `reserve` が作り、ほかに渡していない fd
            unsafe {
                libc::close(fd);
            }
        }
    }
}

/// B-626 の見直し 5: [`RefusingPort`] のどちらの形も、その番号への接続は拒まれる。`reserve` はこの OS で拒まれると確かめた
/// ときだけ bind だけのソケットを持つ（Linux・FreeBSD はこちら）。番号を空けておくだけの形（OpenBSD で `reserve` が
/// 選ぶ形）は `closed` で作って確かめる。期限を長めに取るのは、Windows のループバックは閉じた番号への接続が拒まれるまで
/// 2 秒ほどかかるため
#[test]
fn b626_refusing_port_is_refused_in_both_shapes() {
    for (shape, dead) in [
        ("reserve", RefusingPort::reserve()),
        ("closed", RefusingPort::closed()),
    ] {
        let got = connect_once(dead.port, Duration::from_secs(5));
        assert!(
            matches!(&got, Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused),
            "{shape}: a connect to port {} was not refused: {:?}",
            dead.port,
            got.map(|_| ())
        );
        #[cfg(unix)]
        if shape == "closed" {
            assert!(dead.fd.is_none(), "closed holds no socket");
        }
        // bind だけのソケットを拒む OS では、`reserve` は番号を持つ（持たない形へ落ちていない）
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if shape == "reserve" {
            assert!(dead.fd.is_some(), "reserve fell back to a closed port");
        }
    }
}

/// TCP と UDP の両方で空いているポートを 1 つ返す。
///
/// `bind(0)` で選んだ番号を閉じて返す方式は、閉じてから試験対象のプロセスが bind するまでの間に、同じ番号がカーネルの
/// エフェメラルポートの範囲にあるせいで、並列の試験が張る外向きの接続や `bind(0)` に割り当てられることがあった
/// （接続のローカルポートになった番号へは listen できず、veil が `Address already in use` で起動に失敗する。B-545）。
/// そこで、エフェメラルの範囲の外から順に探す。範囲は OS ごとに違うので実行時に読む（B-1105）。
///
/// - Linux（既定 32768-60999）: `/proc/sys/net/ipv4/ip_local_port_range`。20000 から、32000 とこの下限の小さい方まで
/// - FreeBSD（既定 10000-65535。release/14.3.0 の `sys/netinet/in.h` の `IPPORT_EPHEMERALFIRST`・`LAST`）・OpenBSD（既定
///   1024-49151。`sys/netinet/in_pcb.c` の `ipport_firstauto`・`ipport_lastauto`。無作為に配る）・NetBSD・macOS: sysctl。
///   範囲の外で 1024 以上の、いちばん広い区間（[`pool_for`]）
/// - Windows（既定 49152-65535）と、読めないとき: 20000-31999
///
/// 候補が 2000 に満たなければ `bind(0)` に戻る（[`free_port_ephemeral`]）。
///
/// 探す起点はプロセス番号から決めるので、同じ機械で複数の試験プロセスが走っても別の場所から始まる。各候補は
/// 127.0.0.1 の TCP と UDP の両方で bind できたものだけを採る（HTTP/3 は TLS と同じ番号の UDP で待ち受ける。Windows では
/// Hyper-V などが UDP だけ予約する範囲があり bind が `WSAEACCES` で失敗するが、その候補は読み飛ばす。B-352）。
/// このプロセスで一度返した番号は返さない（1 つの試験の平文と TLS のポートが同じ番号になって設定の検査で落ちた。B-403）。
pub fn free_port() -> u16 {
    raise_nofile_limit();
    let (lo, hi) = port_pool_range();
    if hi - lo < MIN_POOL {
        return free_port_ephemeral();
    }
    static CURSOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
    let size = hi - lo;
    // 最初の呼び出しだけ、プロセス番号から起点を決める
    let _ = CURSOR.compare_exchange(
        u32::MAX,
        std::process::id().wrapping_mul(2_654_435_761) % size,
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
    for _ in 0..size {
        let n = CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % size;
        let port = (lo + n) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok()
            && std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
            && take_port(port)
        {
            return port;
        }
    }
    panic!("no port in {lo}..{hi} is free for both TCP and UDP");
}

/// このプロセスで払い出した番号と、払い出した時刻
static GIVEN: std::sync::Mutex<std::collections::BTreeMap<u16, Instant>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn given_ports() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<u16, Instant>> {
    GIVEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// まだ払い出していない番号なら、覚えて true を返す
fn take_port(port: u16) -> bool {
    match given_ports().entry(port) {
        std::collections::btree_map::Entry::Vacant(v) => {
            v.insert(Instant::now());
            true
        }
        std::collections::btree_map::Entry::Occupied(_) => false,
    }
}

/// 候補の範囲の最小の大きさ
const MIN_POOL: u32 = 2000;

/// カーネルが番号を選ぶ範囲（`connect`・`bind(0)`）。各組は両端を含む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ephemeral {
    /// Linux の `ip_local_port_range`
    Linux { first: u32, last: u32 },
    /// BSD・macOS の sysctl。`high` は `IP_PORTRANGE_HIGH` を指定したソケットだけが使う範囲
    Sysctl {
        default: (u32, u32),
        high: Option<(u32, u32)>,
    },
    /// 読めない・読まない（Windows）
    Unknown,
}

impl std::fmt::Display for Ephemeral {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Linux { first, last } => write!(f, "{first}..={last}"),
            Self::Sysctl {
                default: (first, last),
                high,
            } => {
                write!(f, "{first}..={last}")?;
                match high {
                    Some((first, last)) => write!(f, ", high {first}..={last}"),
                    None => Ok(()),
                }
            }
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// `/proc/sys/net/ipv4/ip_local_port_range` の中身を読む
fn ephemeral_from_proc(text: &str) -> Ephemeral {
    let mut words = text.split_whitespace().map(|v| v.parse::<u32>());
    match (words.next(), words.next()) {
        (Some(Ok(first)), Some(Ok(last))) => Ephemeral::Linux { first, last },
        _ => Ephemeral::Unknown,
    }
}

/// `os`（`std::env::consts::OS`）の sysctl の名前で範囲を読む。`get` は 1 つの値を返す。
fn ephemeral_from_sysctl(os: &str, get: impl Fn(&str) -> Option<u32>) -> Ephemeral {
    type Names = (&'static str, &'static str);
    let (default, high): (Names, Option<Names>) = match os {
        "freebsd" | "macos" => (
            ("net.inet.ip.portrange.first", "net.inet.ip.portrange.last"),
            Some((
                "net.inet.ip.portrange.hifirst",
                "net.inet.ip.portrange.hilast",
            )),
        ),
        "openbsd" => (
            ("net.inet.ip.portfirst", "net.inet.ip.portlast"),
            Some(("net.inet.ip.porthifirst", "net.inet.ip.porthilast")),
        ),
        "netbsd" => (("net.inet.ip.anonportmin", "net.inet.ip.anonportmax"), None),
        _ => return Ephemeral::Unknown,
    };
    let pair = |(first, last): Names| Some((get(first)?, get(last)?));
    match pair(default) {
        Some(default) => Ephemeral::Sysctl {
            default,
            high: high.and_then(pair),
        },
        None => Ephemeral::Unknown,
    }
}

/// この機械のエフェメラルの範囲
fn running_ephemeral() -> Ephemeral {
    if cfg!(target_os = "linux") {
        return std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
            .map_or(Ephemeral::Unknown, |s| ephemeral_from_proc(&s));
    }
    // OpenBSD には `sysctlbyname` が無いので、どの OS も `sysctl -n` で読む
    let sysctl = if cfg!(target_os = "macos") {
        "/usr/sbin/sysctl"
    } else {
        "/sbin/sysctl"
    };
    ephemeral_from_sysctl(std::env::consts::OS, |name| {
        let out = Command::new(sysctl).args(["-n", name]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()
    })
}

/// エフェメラルの範囲から、候補のポートの範囲 `[lo, hi)` を決める（`lo <= hi`）
fn pool_for(ephemeral: Ephemeral) -> (u32, u32) {
    match ephemeral {
        Ephemeral::Unknown => (20000, 32000),
        Ephemeral::Linux { first, .. } => (20000, first.clamp(20000, 32000)),
        Ephemeral::Sysctl { default, high } => {
            if let Some(high) = high {
                let pool = widest_outside(&[default, high]);
                if pool.1 - pool.0 >= MIN_POOL {
                    return pool;
                }
            }
            // `high` を避けると残らない（OpenBSD の既定は 1024 以上の全部が 2 つの範囲に入る）。試験も veil も
            // `IP_PORTRANGE_HIGH` を指定しないので、既定の範囲だけを避ける
            widest_outside(&[default])
        }
    }
}

/// `[1024, 65536)` から `excluded`（各組は両端を含む）を除いた、いちばん広い区間 `[lo, hi)`。同じ広さなら下の方。
/// 残らなければ大きさ 0 の区間。
fn widest_outside(excluded: &[(u32, u32)]) -> (u32, u32) {
    const FIRST_UNPRIVILEGED: u32 = 1024;
    const PORT_END: u32 = 65536;
    let mut excluded: Vec<(u32, u32)> = excluded
        .iter()
        .map(|&(a, b)| (a.min(b), a.max(b).saturating_add(1)))
        .collect();
    excluded.sort_unstable();
    let mut best = (FIRST_UNPRIVILEGED, FIRST_UNPRIVILEGED);
    let mut cursor = FIRST_UNPRIVILEGED;
    for (start, end) in excluded.into_iter().chain([(PORT_END, PORT_END)]) {
        let start = start.min(PORT_END);
        if start > cursor && start - cursor > best.1 - best.0 {
            best = (cursor, start);
        }
        cursor = cursor.max(end);
    }
    best
}

/// この機械の候補のポートの範囲 `[lo, hi)`。最初の 1 回だけ読んで、1 行出す。
fn port_pool_range() -> (u32, u32) {
    static POOL: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *POOL.get_or_init(|| {
        let ephemeral = running_ephemeral();
        let (lo, hi) = pool_for(ephemeral);
        let note = if hi - lo < MIN_POOL {
            " (too narrow, using bind(0))"
        } else {
            ""
        };
        // 成功した試験の行も実行のログに残るように、標準エラーへ直接書く
        let _ = writeln!(
            std::io::stderr().lock(),
            "B1105 port pool: {lo}..{hi} (ephemeral {ephemeral}){note}"
        );
        (lo, hi)
    })
}

/// veil の起動がアドレスの使用中で落ちたときに、その番号を今誰が持っているかの手がかりを 1 行で返す（B-1105）。
/// ログに使用中の行が無ければ `None`。`spawned` は veil を起動した時刻。
fn address_in_use_hint(log: &str, spawned: Instant) -> Option<String> {
    let line = log
        .lines()
        // Windows の文言は言語で変わるので、番号（`WSAEADDRINUSE`）でも見る
        .find(|l| l.contains("Address already in use") || l.contains("os error 10048"))?;
    let (_, rest) = ["127.0.0.1:", "0.0.0.0:"]
        .iter()
        .find_map(|host| line.split_once(host))?;
    let port: u16 = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let outcome =
        |r: std::io::Result<()>| r.map_or_else(|e| format!("failed ({e})"), |()| "ok".into());
    let connect = outcome(connect_once(port, Duration::from_millis(500)).map(drop));
    let tcp = outcome(TcpListener::bind(("127.0.0.1", port)).map(drop));
    let udp = outcome(std::net::UdpSocket::bind(("127.0.0.1", port)).map(drop));
    let given = given_ports().get(&port).map_or_else(
        || "not given by free_port".to_string(),
        |at| {
            format!(
                "given by free_port {} ms before the spawn",
                spawned.saturating_duration_since(*at).as_millis()
            )
        },
    );
    Some(format!(
        "B1105 address in use: port {port}: connect {connect}, tcp bind {tcp}, udp bind {udp}, {given}"
    ))
}

/// 候補の範囲が使えないとき（エフェメラルの範囲が極端に低い環境）の従来の方式（`bind(0)` で選ばせる）。TCP で取った番号が
/// UDP で使えなければ、逆に UDP で取った番号を TCP でも試す（B-537。Windows の `bind(0)` はプロトコルごとに番号を順に配り、
/// ほかのプロトコルの除外の範囲は飛ばさない）。
fn free_port_ephemeral() -> u16 {
    // 同じ番号を次の周回で引かないように、失敗したものは持ったままにする
    let mut rejected = Vec::new();
    for _ in 0..64 {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() && take_port(port) {
            return port;
        }
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        if TcpListener::bind(("127.0.0.1", port)).is_ok() && take_port(port) {
            return port;
        }
        rejected.push((tcp, udp));
    }
    panic!("no port is free for both TCP and UDP");
}

#[test]
fn b545_free_port_is_distinct_and_outside_ephemeral_range() {
    let (lo, hi) = port_pool_range();
    let ports: Vec<u16> = (0..500).map(|_| free_port()).collect();
    let set: std::collections::BTreeSet<u16> = ports.iter().copied().collect();
    assert_eq!(set.len(), 500, "ports must be distinct");
    if hi - lo >= MIN_POOL {
        assert!(
            ports.iter().all(|p| (lo..hi).contains(&u32::from(*p))),
            "ports must lie in {lo}..{hi}"
        );
    }
}

/// B-1105: 各 OS の既定のエフェメラルの範囲と、そこから決まる候補の範囲 `[lo, hi)`
#[test]
fn b1105_pool_is_outside_each_default_ephemeral_range() {
    let sysctl = |os: &str, values: &[(&str, u32)]| {
        ephemeral_from_sysctl(os, |name| {
            values
                .iter()
                .find(|(n, _)| *n == name)
                .map(|&(_, value)| value)
        })
    };
    let portrange = [
        ("net.inet.ip.portrange.first", 10000),
        ("net.inet.ip.portrange.last", 65535),
        ("net.inet.ip.portrange.hifirst", 49152),
        ("net.inet.ip.portrange.hilast", 65535),
    ];
    let mut macos = portrange;
    macos[0].1 = 49152;
    let openbsd = [
        ("net.inet.ip.portfirst", 1024),
        ("net.inet.ip.portlast", 49151),
        ("net.inet.ip.porthifirst", 49152),
        ("net.inet.ip.porthilast", 65535),
    ];
    let netbsd = [
        ("net.inet.ip.anonportmin", 49152),
        ("net.inet.ip.anonportmax", 65535),
    ];
    for (os, ephemeral, pool) in [
        ("freebsd", sysctl("freebsd", &portrange), (1024, 10000)),
        ("openbsd", sysctl("openbsd", &openbsd), (49152, 65536)),
        ("netbsd", sysctl("netbsd", &netbsd), (1024, 49152)),
        ("macos", sysctl("macos", &macos), (1024, 49152)),
        (
            "linux",
            ephemeral_from_proc("32768\t60999\n"),
            (20000, 32000),
        ),
        (
            "linux, low range",
            ephemeral_from_proc("25000\t60999\n"),
            (20000, 25000),
        ),
        // Windows は読まない
        ("windows", sysctl("windows", &portrange), (20000, 32000)),
    ] {
        assert_eq!(pool_for(ephemeral), pool, "{os}: {ephemeral}");
    }
}

/// B-1105: 範囲が読めないときは 20000..32000、高い方の範囲だけ読めないときは既定の範囲だけを避ける
#[test]
fn b1105_pool_when_the_range_cannot_be_read() {
    for os in ["freebsd", "openbsd", "netbsd", "macos"] {
        let ephemeral = ephemeral_from_sysctl(os, |_| None);
        assert_eq!(ephemeral, Ephemeral::Unknown, "{os}");
        assert_eq!(pool_for(ephemeral), (20000, 32000), "{os}");
    }
    for text in ["", "32768", "a b"] {
        assert_eq!(ephemeral_from_proc(text), Ephemeral::Unknown, "{text:?}");
    }
    let no_high = ephemeral_from_sysctl("freebsd", |name| match name {
        "net.inet.ip.portrange.first" => Some(10000),
        "net.inet.ip.portrange.last" => Some(65535),
        _ => None,
    });
    assert_eq!(pool_for(no_high), (1024, 10000));
}

/// B-1105: 範囲の外がほとんど残らなければ、[`MIN_POOL`] に満たない区間になる（`free_port` は `bind(0)` に戻る）
#[test]
fn b1105_pool_too_narrow() {
    for ephemeral in [
        Ephemeral::Linux {
            first: 1024,
            last: 65535,
        },
        Ephemeral::Sysctl {
            default: (1024, 65535),
            high: Some((49152, 65535)),
        },
        Ephemeral::Sysctl {
            default: (2000, 65000),
            high: None,
        },
    ] {
        let (lo, hi) = pool_for(ephemeral);
        assert!(lo <= hi && hi - lo < MIN_POOL, "{ephemeral}: {lo}..{hi}");
    }
}

/// B-1105: この OS のカーネルが実際に選ぶ番号（`bind(0)`）は、候補の範囲に入らない（範囲の読み方が実機で合っている）
#[test]
fn b1105_kernel_assigned_ports_are_outside_the_pool() {
    let (lo, hi) = port_pool_range();
    if hi - lo < MIN_POOL {
        eprintln!("skipped: the pool {lo}..{hi} is too narrow and free_port uses bind(0)");
        return;
    }
    // 同じ番号を引き直さないように、持ったままにする
    let mut held = Vec::new();
    for _ in 0..64 {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for port in [
            tcp.local_addr().unwrap().port(),
            udp.local_addr().unwrap().port(),
        ] {
            assert!(
                !(lo..hi).contains(&u32::from(port)),
                "the kernel assigned port {port} inside the pool {lo}..{hi}"
            );
        }
        held.push((tcp, udp));
    }
}

/// B-1105: 使用中の番号を持たれたまま veil を起動すると、台は veil のログから番号を読んで手がかりを出せる
/// （製品の起動の失敗の行と合っている）。Windows は持たれた番号にも bind できることがあるので回さない
#[cfg(unix)]
#[test]
fn b1105_address_in_use_hint_names_the_port_holder() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let _holder = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten_cleartext = \"127.0.0.1:{port}\"\nenable_secure_redirect = false\nthreads = 1\n"
        ),
    )
    .unwrap();
    let mut veil = VeilProcess::spawn(&config, &[], &[]);
    let status = veil.wait_exit(Duration::from_secs(60));
    let log = veil.log();
    assert!(
        status.is_some_and(|st| !st.success()),
        "veil did not fail to start: {status:?}\n{log}"
    );
    let hint = address_in_use_hint(&log, veil.spawned).unwrap_or_else(|| panic!("no hint\n{log}"));
    for part in [
        format!("port {port}:"),
        "connect ok".to_string(),
        "tcp bind failed".to_string(),
        "given by free_port".to_string(),
    ] {
        assert!(hint.contains(&part), "{part:?} is not in {hint:?}");
    }
    assert_eq!(address_in_use_hint("listening\n", veil.spawned), None);
}

/// 自己署名証明書（localhost / 127.0.0.1）を書き出す。
pub fn write_self_signed(dir: &Path) -> (PathBuf, PathBuf) {
    write_self_signed_named(dir, "cert.pem", "key.pem", "localhost")
}

/// 自己署名証明書を任意のファイル名・CN で書き出す。
pub fn write_self_signed_named(
    dir: &Path,
    cert_name: &str,
    key_name: &str,
    cn: &str,
) -> (PathBuf, PathBuf) {
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
        cn.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .unwrap();
    let cert_path = dir.join(cert_name);
    let key_path = dir.join(key_name);
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    (cert_path, key_path)
}

/// テスト用に起動した veil プロセス。Drop で SIGTERM → 待機（猶予後 SIGKILL）。
pub struct VeilProcess {
    child: Option<Child>,
    /// 起動した時刻（起動の失敗の手がかりに使う）
    spawned: Instant,
    log_path: PathBuf,
    _log_dir: tempfile::TempDir,
}

impl VeilProcess {
    /// `-c <config>` で起動する。`env` は追加の環境変数、`args` は追加の引数。
    pub fn spawn(config: &Path, env: &[(&str, &str)], args: &[&str]) -> Self {
        Self::spawn_with(veil_bin().as_path(), config, env, args)
    }

    /// 任意の実行ファイル（ライブラリのサンプル等）を `-c` 無しで起動する場合にも使える汎用版。
    pub fn spawn_with(bin: &Path, config: &Path, env: &[(&str, &str)], args: &[&str]) -> Self {
        raise_nofile_limit();
        let log_dir = ok_or_report(tempfile::tempdir(), "create the log directory");
        let log_path = log_dir.path().join("veil.log");
        let log = ok_or_report(std::fs::File::create(&log_path), "create the log");
        let mut cmd = Command::new(bin);
        if !config.as_os_str().is_empty() {
            cmd.arg("-c").arg(config);
        }
        cmd.args(args)
            .stdout(Stdio::from(ok_or_report(log.try_clone(), "clone the log")))
            .stderr(Stdio::from(log));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let spawned = Instant::now();
        let child = ok_or_report(cmd.spawn(), "spawn veil");
        VeilProcess {
            child: Some(child),
            spawned,
            log_path,
            _log_dir: log_dir,
        }
    }

    #[cfg(unix)]
    pub fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    /// 標準出力・標準エラーの内容（失敗時の診断用）。
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    #[cfg(unix)]
    pub fn sighup(&self) {
        unsafe {
            libc::kill(self.pid(), libc::SIGHUP);
        }
    }

    /// シグナルを送らずに、プロセスが自分で終わるのを待つ（最大 `wait`）。終わっていれば終了コードを返す
    /// （起動の失敗で終わることを確かめる試験用。終わらなければ None で、プロセスはそのまま残る）。
    pub fn wait_exit(&mut self, wait: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(Some(st)) = self.child.as_mut()?.try_wait() {
                // 回収済みの pid へ Drop がシグナルを送らないようにする
                self.child = None;
                return Some(st);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGTERM を送り、終了を待つ（最大 `wait`）。終了コードを返す（タイムアウトなら None）。
    pub fn terminate(&mut self, wait: Duration) -> Option<std::process::ExitStatus> {
        let mut child = self.child.take()?;
        #[cfg(unix)]
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        // Windows にシグナルは無い（終了待ちの代わりに即終了させる）
        #[cfg(windows)]
        let _ = child.kill();
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(Some(st)) = child.try_wait() {
                return Some(st);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for VeilProcess {
    fn drop(&mut self) {
        // 試験が落ちて片付けるときだけ、起動がアドレスの使用中で失敗していないかを見る（B-1105）
        if std::thread::panicking() {
            if let Some(hint) = address_in_use_hint(&self.log(), self.spawned) {
                eprintln!("{hint}");
            }
        }
        let _ = self.terminate(Duration::from_secs(10));
    }
}

/// `127.0.0.1:port` へ期限内に 1 回だけ接続する（やり直さない）。起動・停止の待ちの短い試行と、拒まれる・つながらないことを
/// 確かめる所に使う。要求を送る接続は [`connect`]・[`connect_local`]。
///
/// NetBSD では拒否された接続でも std の `connect_timeout` が `Ok` を返してエラーを `SO_ERROR` に残すので（B-91）、
/// `take_error` まで確かめる。
///
/// Windows では確かめない（B-532）。std の `connect_timeout` は拒否を誤りで返し（`select` の例外の集合を見る）、
/// 非ブロッキングの connect の後の `getsockopt(SO_ERROR)` は半分ほどがスケジューラの刻み（約 15 ms）戻らない
/// （300 本続けて張ると約 2.7 秒かかり、B-497 の試験の 500 ms の上限を超えた）。
pub fn connect_once(port: u16, timeout: Duration) -> std::io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&format!("127.0.0.1:{}", port).parse().unwrap(), timeout)
        .inspect_err(|e| report_emfile("connect", e))?;
    if cfg!(windows) {
        return Ok(s);
    }
    match s.take_error()? {
        Some(e) => Err(e),
        None => Ok(s),
    }
}

/// [`connect`] の期限
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 試験の生のクライアントが veil・偽の上流へつなぐ入口（B-823）。期限なしのブロッキングの `TcpStream::connect` を使わない
/// （OpenBSD のゲストで、確立済みの接続の `connect(2)` が戻らず、試験が終わらなかった。libtest は試験に期限を持たない）。
pub fn connect(port: u16) -> std::io::Result<TcpStream> {
    connect_local(port, CONNECT_TIMEOUT)
}

/// [`connect_once`] と同じ接続で、**期限で失敗したときだけ** 1 回やり直す（B-823）。拒否などほかの誤りはやり直さない
/// （veil が落ちた・口が開いていないことを隠さない）。
///
/// Windows は閉じた番号への接続が拒まれるまで 2 秒ほどかかり、2 秒の期限では拒否が期限切れに化ける（拒まれることを
/// 見込んだ `http1_get` がやり直して行を出した）。拒否を拒否として返すために、Windows では期限を 5 秒以上にする。
pub fn connect_local(port: u16, timeout: Duration) -> std::io::Result<TcpStream> {
    let timeout = if cfg!(windows) {
        timeout.max(Duration::from_secs(5))
    } else {
        timeout
    };
    retry_connect_on_timeout(
        port,
        timeout,
        || connect_once(port, timeout),
        // `eprintln!` は成功した試験では libtest が捕まえて出さないので、標準エラーへ直接書く
        |line| {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        },
    )
}

/// [`connect_local`] のやり直しの判断（試験は接続の関数と行の出し先を差し替える）
fn retry_connect_on_timeout<T>(
    port: u16,
    timeout: Duration,
    mut attempt: impl FnMut() -> std::io::Result<T>,
    report: impl FnOnce(&str),
) -> std::io::Result<T> {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    match attempt() {
        Err(e) if matches!(e.kind(), TimedOut | WouldBlock) => {
            let second = attempt();
            let outcome = match &second {
                Ok(_) => "connected".to_owned(),
                Err(e) => format!("failed: {e}"),
            };
            report(&format!(
                "timing-sensitive test: connect to 127.0.0.1:{port} timed out after {} ms; \
                 retried once ({outcome})",
                timeout.as_millis()
            ));
            second
        }
        first => first,
    }
}

/// B-823: 差し替えた接続の関数が返す誤りの列を順に返して、呼んだ回数と出した行を返す
#[cfg(test)]
fn b823_run(
    results: &[Result<(), std::io::ErrorKind>],
) -> (Result<(), std::io::ErrorKind>, usize, Vec<String>) {
    let mut calls = 0;
    let mut lines = Vec::new();
    let got = retry_connect_on_timeout(
        4321,
        Duration::from_millis(10_000),
        || {
            let result = results[calls];
            calls += 1;
            result.map_err(std::io::Error::from)
        },
        |line| lines.push(line.to_owned()),
    );
    (got.map_err(|e| e.kind()), calls, lines)
}

#[test]
fn b823_a_refused_connect_is_not_retried() {
    use std::io::ErrorKind::ConnectionRefused;
    let (got, calls, lines) = b823_run(&[Err(ConnectionRefused), Ok(())]);
    assert_eq!(got, Err(ConnectionRefused));
    assert_eq!(calls, 1);
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn b823_a_timed_out_connect_is_retried_once() {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    for first in [TimedOut, WouldBlock] {
        let (got, calls, lines) = b823_run(&[Err(first), Ok(())]);
        assert_eq!(got, Ok(()), "{first:?}");
        assert_eq!(calls, 2, "{first:?}");
        assert_eq!(
            lines,
            [
                "timing-sensitive test: connect to 127.0.0.1:4321 timed out after 10000 ms; \
              retried once (connected)"
            ]
        );
    }
    // 2 回目も期限切れなら、誤りを返す（3 回目は無い）
    let (got, calls, lines) = b823_run(&[Err(TimedOut), Err(TimedOut), Ok(())]);
    assert_eq!(got, Err(TimedOut));
    assert_eq!(calls, 2);
    assert!(lines[0].contains("retried once (failed: "), "{lines:?}");
}

/// Proxy-Wasm のモジュールを読む veil の起動を待つ上限。debug ビルドの veil は wasm を最適化していない Cranelift で
/// コンパイルするので、`tests/fixtures/wasm/baseline_filter.wasm` は 1 本で 5〜7 秒、同時に 3 本で 22 秒かかった（4 CPU で
/// 負荷 4〜5。リリースビルドは 0.2 秒）。試験は並列に走るので 30 秒では足りないことがある（2026-11-26 に b186・b188・b189 が
/// 起動待ちで落ちた）
#[cfg(feature = "wasm")]
pub const WASM_STARTUP: Duration = Duration::from_secs(120);

/// `port` に接続できるようになるまで待つ。
pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    wait_until(timeout, || {
        connect_once(port, Duration::from_millis(200)).is_ok()
    })
}

/// 条件が真になるまで 100ms 間隔で待つ。
pub fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 平文 HTTP/1.1 の GET（`Connection: close`）。
pub fn http1_get(port: u16, path: &str) -> std::io::Result<HttpResponse> {
    http1_request(port, "GET", path, &[], b"")
}

/// 平文 HTTP/1.1 の任意リクエスト（`Connection: close`、本文は Content-Length 付き）。
pub fn http1_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<HttpResponse> {
    let mut s = connect_local(port, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        method,
        path,
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())?;
    s.write_all(body)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    parse_http1_response(&raw)
}

/// HTTP/1.1 応答（Content-Length / chunked / close 区切り）を解析する。
pub fn parse_http1_response(raw: &[u8]) -> std::io::Result<HttpResponse> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("no header terminator"))?;
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| bad("non-utf8 head"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| bad("empty"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    let rest = &raw[head_end + 4..];
    let chunked = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        decode_chunked(rest).ok_or_else(|| bad("bad chunked body"))?
    } else if let Some(cl) = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
    {
        rest[..cl.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn decode_chunked(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&data[..line_end]).ok()?;
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

/// TLS ハンドシェイクしてサーバ証明書（DER の先頭 1 枚）を返す（検証しない）。
/// 使うのは unix 専用の試験（シンボリックリンクの付け替え）だけ。
#[cfg(unix)]
pub fn tls_peer_cert(port: u16, sni: &str) -> std::io::Result<Vec<u8>> {
    use std::sync::Arc;
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(sni.to_string())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut sock = connect_local(port, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut sock)?;
    }
    conn.peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref().to_vec())
        .ok_or_else(|| std::io::Error::other("no peer certificate"))
}

/// 証明書を検証しない（自己署名の試験用）
#[derive(Debug)]
pub struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        veil::tls_provider::provider::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// TLS で ALPN に `alpn` を出してハンドシェイクし、HTTP/1.1 の GET（`Connection: close`）を送る（F-260）。
/// (ネゴシエートした ALPN, 応答)。ALPN で h2 が選ばれたら HTTP/1.1 は送らず応答は `None`。
pub fn tls_alpn_get(
    port: u16,
    alpn: &[&[u8]],
    path: &str,
) -> std::io::Result<(Option<Vec<u8>>, Option<HttpResponse>)> {
    use std::sync::Arc;
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let name = rustls::pki_types::ServerName::try_from("localhost".to_string())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let sock = connect_local(port, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    let negotiated = tls.conn.alpn_protocol().map(|p| p.to_vec());
    if negotiated.as_deref() == Some(b"h2") {
        return Ok((negotiated, None));
    }
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    // close_notify なしで閉じられても読めた分で解析する
    let _ = tls.read_to_end(&mut raw);
    Ok((negotiated, Some(parse_http1_response(&raw)?)))
}

/// HTTP/3 で GET してステータスを返す（quinn + h3、証明書は検証しない。F-260）。
#[cfg(feature = "http3")]
pub fn h3_get_status(port: u16, path: &str) -> Result<u16, String> {
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let run = async {
            let _ = veil::tls_provider::provider::default_provider().install_default();
            let mut tls = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth();
            tls.alpn_protocols = vec![b"h3".to_vec()];
            let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .map_err(|e| e.to_string())?;
            let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap())
                .map_err(|e| e.to_string())?;
            endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));
            let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let conn = endpoint
                .connect(addr, "localhost")
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())?;
            let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(conn))
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(async move {
                let _ = driver.wait_idle().await;
            });
            let req = http::Request::builder()
                .method("GET")
                .uri(format!("https://localhost:{port}{path}"))
                .body(())
                .unwrap();
            let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
            stream.finish().await.map_err(|e| e.to_string())?;
            let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
            Ok::<u16, String>(resp.status().as_u16())
        };
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(|_| "HTTP/3 request timed out".to_string())?
    })
}

/// h2c（prior knowledge）で GET し、(status, body) を返す（h2 クレート + tokio のテスト専用クライアント）。
pub fn h2c_get(port: u16, path: &str) -> (u16, Vec<u8>) {
    let (status, _, body) = h2c_get_with_headers(port, path);
    (status, body)
}

/// h2c で `body_len` バイトの本文を POST して応答のステータスを返す（`timeout` を過ぎたら None）。
/// 本文は相手の流量制御ウィンドウに従って送る（ウィンドウが補充されなければ止まる）。
pub fn h2c_post(port: u16, path: &str, body_len: usize, timeout: Duration) -> Option<u16> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let run = async {
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let (mut client, conn) = h2::client::handshake(tcp).await.expect("h2c handshake");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = http::Request::builder()
                .method("POST")
                .uri(format!("http://localhost:{}{}", port, path))
                .body(())
                .unwrap();
            let (resp, mut send) = client.send_request(req, false).expect("send");
            let resp = tokio::spawn(resp);
            let chunk = bytes::Bytes::from(vec![b'x'; 16 * 1024]);
            let mut left = body_len;
            while left > 0 {
                send.reserve_capacity(left.min(chunk.len()));
                let cap = match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                    Some(Ok(n)) => n,
                    // 応答が先に来てストリームが閉じた
                    _ => break,
                };
                let n = cap.min(left);
                if send.send_data(chunk.slice(..n), n == left).is_err() {
                    break;
                }
                left -= n;
            }
            let resp = resp.await.expect("join").expect("response");
            resp.status().as_u16()
        };
        tokio::time::timeout(timeout, run).await.ok()
    })
}

/// `h2c_get` の応答ヘッダ付き版。(status, ヘッダ（名前は小文字）, body)。
pub fn h2c_get_with_headers(port: u16, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let (mut client, conn) = h2::client::handshake(tcp).await.expect("h2c handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .method("GET")
            .uri(format!("http://localhost:{}{}", port, path))
            .body(())
            .unwrap();
        let (resp, _) = client.send_request(req, true).expect("send");
        let resp = resp.await.expect("response");
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.expect("data");
            let _ = body.flow_control().release_capacity(chunk.len());
            out.extend_from_slice(&chunk);
        }
        (status, headers, out)
    })
}
