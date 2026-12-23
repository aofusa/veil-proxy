//! L4 の転送（F-216。Envoy の `tcp_proxy`）。
//!
//! 片方向ずつのタスクに分けられない（TLS のストリームは読み書きで状態を共有する）ので、1 つのタスクで
//! 両側の可読（`wait_readable_fd`。TLS の復号済みの平文は `BufferedReadState`）を待ち、読めた側から
//! もう一方へ書く。読み取りを取り消さない（io_uring の読み取りを途中で捨てるとデータを失う。F-116）。
//! 片側が閉じたら相手側へ送信の終わり（FIN / close_notify）を伝え、もう一方が閉じるまで続ける（半クローズ）。

use crate::runtime::handle::AsRawFd;
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
use std::future::poll_fn;
use std::future::Future;
use std::task::Poll;
use std::time::Duration;

// TLS の読み溜めの上限 `tls_writev::FILL_MAX` と同じ値（B-858）
const BUF: usize = 64 * 1024;
const _: () = assert!(BUF == crate::tls_writev::FILL_MAX);

enum Ready {
    A,
    B,
    Idle,
}

async fn wait_either(a_fd: i32, b_fd: i32, wait_a: bool, wait_b: bool, idle: Duration) -> Ready {
    let ra = crate::runtime::tcp::wait_readable_fd(a_fd as _);
    let rb = crate::runtime::tcp::wait_readable_fd(b_fd as _);
    let sleep = crate::runtime::time::sleep(idle);
    let mut ra = std::pin::pin!(ra);
    let mut rb = std::pin::pin!(rb);
    let mut sleep = std::pin::pin!(sleep);
    poll_fn(move |cx| {
        if wait_a && ra.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ready::A);
        }
        if wait_b && rb.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ready::B);
        }
        if sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ready::Idle);
        }
        Poll::Pending
    })
    .await
}

/// 送信側だけ閉じる（FIN。TLS は close_notify を送らない＝Envoy の tcp_proxy の半クローズと同じ扱い）。
fn half_close(fd: i32) {
    // SAFETY: 有効なソケット fd の送信側を閉じるだけ
    unsafe {
        libc::shutdown(fd, libc::SHUT_WR);
    }
}

/// 1 回読んで相手へ書く。`Ok(0)` は EOF。
async fn pump<R, W>(r: &mut R, w: &mut W) -> std::io::Result<usize>
where
    R: AsyncReadRent,
    W: AsyncWriteRentExt,
{
    let buf: Vec<u8> = Vec::with_capacity(BUF);
    let (res, mut buf) = r.read(buf).await;
    let n = res?;
    if n == 0 {
        return Ok(0);
    }
    buf.truncate(n);
    let (wr, _) = w.write_all(buf).await;
    wr?;
    Ok(n)
}

/// 読める平文を既に手元に持っているか（TLS は rustls の中の復号済みの分も含める）。
pub trait PendingRead {
    fn pending_read(&mut self) -> bool;
    /// ソケットが可読になった後に呼ぶ。`read` が待たずに返る（平文がある・閉じた）なら `true`。
    /// TLS は可読でも制御レコード（NewSessionTicket 等）だけのことがあり、そこで `read` すると
    /// 平文が来るまで待ってしまい、反対方向の転送が止まる。
    fn fill_ready(&mut self) -> bool {
        true
    }
}

impl PendingRead for super::server::DownStream {
    fn pending_read(&mut self) -> bool {
        self.take_pending_plaintext()
    }
    fn fill_ready(&mut self) -> bool {
        self.fill_plaintext_nonblocking().unwrap_or(true)
    }
}

impl PendingRead for super::upstream::UpIo {
    fn pending_read(&mut self) -> bool {
        match self {
            super::upstream::UpIo::Plain(_) => false,
            super::upstream::UpIo::Tls(s) => s.take_pending_plaintext(),
            #[cfg(feature = "mesh-linkerd")]
            super::upstream::UpIo::Tracked(s, _) => s.take_pending_plaintext(),
        }
    }
    fn fill_ready(&mut self) -> bool {
        match self {
            super::upstream::UpIo::Plain(_) => true,
            super::upstream::UpIo::Tls(s) => s.fill_plaintext_nonblocking().unwrap_or(true),
            #[cfg(feature = "mesh-linkerd")]
            super::upstream::UpIo::Tracked(s, _) => s.fill_plaintext_nonblocking().unwrap_or(true),
        }
    }
}

/// 下流の送信の側だけを閉じる（受信は続けられる）。TLS は close_notify を送ってから FIN
pub trait CloseWrite {
    fn close_write(&mut self) -> impl std::future::Future<Output = ()>;
}

impl CloseWrite for super::server::DownStream {
    async fn close_write(&mut self) {
        let _ = crate::runtime::io::AsyncWriteRent::shutdown(self).await;
    }
}

/// 試験の下流（素の TCP）。`AsyncWriteRent::shutdown` は両方向を閉じるので使わない
#[cfg(test)]
impl CloseWrite for crate::runtime::tcp::TcpStream {
    async fn close_write(&mut self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

/// 両方向に転送する。戻り値は (a→b のバイト数, b→a のバイト数)。
pub async fn relay<A, B>(a: &mut A, b: &mut B, idle_timeout: Duration) -> (u64, u64)
where
    A: AsyncReadRent + AsyncWriteRentExt + AsRawFd + PendingRead,
    B: AsyncReadRent + AsyncWriteRentExt + AsRawFd + PendingRead,
{
    let (mut ab, mut ba) = (0u64, 0u64);
    let (mut a_open, mut b_open) = (true, true);
    let a_fd = a.as_raw_fd();
    let b_fd = b.as_raw_fd();
    let mut last_activity = std::time::Instant::now();
    while a_open || b_open {
        if super::state::state()
            .draining
            .load(std::sync::atomic::Ordering::Relaxed)
            && crate::config::SHUTDOWN_FLAG.load(std::sync::atomic::Ordering::Relaxed)
        {
            break;
        }
        let pa = a_open && a.pending_read();
        let pb = !pa && b_open && b.pending_read();
        let which = if pa {
            Ready::A
        } else if pb {
            Ready::B
        } else {
            match wait_either(a_fd, b_fd, a_open, b_open, Duration::from_secs(1)).await {
                // B-865: reactor の可読の待ちは、可読なら最初の poll で `Ready` を返し予算を数えない。平文の出ない読みが
                // 続く間も実行器へ戻るように数える（io_uring は待ちが必ず戻る）
                Ready::A if !a.fill_ready() => {
                    #[cfg(veil_rt_reactor)]
                    crate::tls_writev::CoopTick.await;
                    continue;
                }
                Ready::B if !b.fill_ready() => {
                    #[cfg(veil_rt_reactor)]
                    crate::tls_writev::CoopTick.await;
                    continue;
                }
                r => r,
            }
        };
        match which {
            Ready::A => match pump(a, b).await {
                Ok(0) | Err(_) => {
                    ftlog::debug!("[mesh] tcp relay: downstream closed after {} bytes", ab);
                    a_open = false;
                    half_close(b_fd);
                }
                Ok(n) => {
                    ftlog::debug!("[mesh] tcp relay: {} bytes downstream -> upstream", n);
                    ab += n as u64;
                    last_activity = std::time::Instant::now();
                }
            },
            Ready::B => match pump(b, a).await {
                Ok(0) | Err(_) => {
                    ftlog::debug!("[mesh] tcp relay: upstream closed after {} bytes", ba);
                    b_open = false;
                    half_close(a_fd);
                }
                Ok(n) => {
                    ftlog::debug!("[mesh] tcp relay: {} bytes upstream -> downstream", n);
                    ba += n as u64;
                    last_activity = std::time::Instant::now();
                }
            },
            Ready::Idle => {
                if last_activity.elapsed() >= idle_timeout {
                    break;
                }
            }
        }
    }
    (ab, ba)
}

#[cfg(test)]
// 理由付き allow: テストは同期 I/O（std::net・std::fs）で前提を作る（データプレーンの外）。
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::pool::idle_tls_test_util as util;
    use crate::runtime::tcp::TcpStream;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    impl PendingRead for TcpStream {
        fn pending_read(&mut self) -> bool {
            false
        }
    }

    fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        (c, s)
    }

    fn to_rt(s: std::net::TcpStream) -> TcpStream {
        use std::os::fd::IntoRawFd;
        s.set_nonblocking(true).unwrap();
        // SAFETY: 所有権を移す
        unsafe { TcpStream::from_raw_fd(s.into_raw_fd()) }
    }

    /// 待ちに入ってから届いたデータも両方向に転送する（データが後から来る場合の起床）。
    #[test]
    fn relays_late_data_both_ways() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let (mut app, a_srv) = pair();
        let (b_cli, mut echo) = pair();
        let echo_t = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let n = echo.read(&mut buf).unwrap();
            echo.write_all(&buf[..n]).unwrap();
            // 相手が送信側を閉じるまで待つ
            let _ = echo.read(&mut buf);
        });
        let app_t = std::thread::spawn(move || {
            // 理由付き allow: 試験のスレッド
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(Duration::from_millis(300));
            app.write_all(b"ping-tcp").unwrap();
            let mut buf = [0u8; 8];
            app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            app.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ping-tcp");
            app.shutdown(std::net::Shutdown::Write).unwrap();
        });
        crate::runtime::block_on(async move {
            let mut a = to_rt(a_srv);
            let mut b = to_rt(b_cli);
            let (ab, ba) = relay(&mut a, &mut b, Duration::from_secs(10)).await;
            assert_eq!((ab, ba), (8, 8));
        });
        app_t.join().unwrap();
        echo_t.join().unwrap();
    }

    /// B-691: クライアント（ユーザー空間の TLS）が close_notify を送ったら、TCP が開いたままでも上流へ送信の終わりを伝え、
    /// 上流の残りはクライアントへ返し続ける（半クローズ）。以前は TCP が閉じるまで伝えなかった
    #[test]
    fn b691_client_close_notify_half_closes_the_upstream() {
        use crate::pool::idle_tls_test_util as util;
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        // データと一緒に届く close_notify（ソケットの可読では通知されない）と、後から届く close_notify
        for how in [util::Closing::WithData, util::Closing::AfterData] {
            let (client, server, _) = util::handshake(0);
            let (ours, sock) = util::plain_pair();
            let mut peer = util::ClosingPeer::new(client, sock, how);
            let (b_cli, mut up) = pair();
            let up_t = std::thread::spawn(move || {
                up.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let want = peer.send_data();
                let mut got = vec![0u8; want.len()];
                up.read_exact(&mut got).unwrap();
                assert!(got == want);
                peer.data_was_read();
                assert_eq!(
                    up.read(&mut [0u8; 16]).expect("the end was not relayed"),
                    0,
                    "{how:?}"
                );
                up.write_all(b"reply").unwrap();
                peer
            });
            crate::runtime::block_on(async move {
                let mut a = super::super::server::DownStream::for_test(ours, server);
                let mut b = to_rt(b_cli);
                let moved = relay(&mut a, &mut b, Duration::from_secs(15)).await;
                assert_eq!(moved, (20_000, 5), "{how:?}");
            });
            drop(up_t.join().unwrap());
        }
    }

    /// B-865: 常に可読で平文の出ない端。隣のタスクが走るか、安全弁の回数に達したら、平文があると答えて EOF を返す
    struct NoPlaintext {
        sock: TcpStream,
        calls: std::rc::Rc<std::cell::Cell<u32>>,
        neighbor_ran: std::rc::Rc<std::cell::Cell<bool>>,
    }

    /// 直っていない輪はハングさせずにここで落とす
    const SAFETY_LIMIT: u32 = 10_000;

    impl AsyncReadRent for NoPlaintext {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            (Ok(0), buf)
        }
    }

    impl crate::runtime::io::AsyncWriteRent for NoPlaintext {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            (Ok(buf.bytes_init()), buf)
        }
        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl AsRawFd for NoPlaintext {
        fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
            self.sock.as_raw_fd()
        }
    }

    impl PendingRead for NoPlaintext {
        fn pending_read(&mut self) -> bool {
            false
        }
        fn fill_ready(&mut self) -> bool {
            if self.neighbor_ran.get() || self.calls.get() >= SAFETY_LIMIT {
                return true;
            }
            self.calls.set(self.calls.get() + 1);
            false
        }
    }

    /// B-865: 平文の出ない可読が続く間も、`relay` は実行器へ戻って隣のタスクを走らせる（reactor の可読の待ちは
    /// 予算を数えない）
    #[test]
    fn b865_relay_yields_while_no_plaintext() {
        use std::cell::Cell;
        use std::rc::Rc;
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            return;
        }
        let (mut peer, a_srv) = pair();
        // 読まれないまま残るので、ずっと可読
        peer.write_all(b"x").unwrap();
        let (b_cli, b_peer) = pair();
        drop(b_peer);
        let calls = Rc::new(Cell::new(0u32));
        let ran = Rc::new(Cell::new(false));
        let (calls2, ran2) = (calls.clone(), ran.clone());
        crate::runtime::block_on(async move {
            let mut a = NoPlaintext {
                sock: to_rt(a_srv),
                calls: calls2,
                neighbor_ran: ran2.clone(),
            };
            let mut b = to_rt(b_cli);
            crate::runtime::spawn(async move { ran2.set(true) });
            relay(&mut a, &mut b, Duration::from_secs(10)).await;
        });
        drop(peer);
        let _ = writeln!(std::io::stderr(), "b865 relay: {} calls", calls.get());
        assert!(ran.get());
        assert!(
            calls.get() < SAFETY_LIMIT,
            "the neighbor did not run within {SAFETY_LIMIT} iterations"
        );
    }

    // ---- B-869・B-873: 片方向が止まっても、もう片方向と期限が動くこと ----

    /// 反対方向のデータが届くのを待つ長さ
    const CROSS_WAIT: Duration = Duration::from_secs(5);

    /// io_uring の使えない環境では飛ばす
    fn skip() -> bool {
        let skip = !util::runtime_available();
        if skip {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
        }
        skip
    }

    /// 常に可読で、読むたびに待たずにデータを返す端。反対方向のデータが書かれるか、安全弁の回数に達したら EOF を返す
    struct Flood {
        sock: TcpStream,
        reads: u32,
        /// 反対方向の最初のデータが書かれた時の、それまでの読みの回数
        crossed_at: std::rc::Rc<std::cell::Cell<Option<u32>>>,
    }

    impl AsyncReadRent for Flood {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            if self.crossed_at.get().is_some() || self.reads >= SAFETY_LIMIT {
                return (Ok(0), buf);
            }
            self.reads += 1;
            let n = buf.bytes_total().min(1024);
            // SAFETY: write_ptr() から bytes_total() バイトは書き込める。n はそれ以下で、書いた分だけを初期化済みにする
            unsafe {
                std::ptr::write_bytes(buf.write_ptr(), b'f', n);
                buf.set_init(n);
            }
            (Ok(n), buf)
        }
    }

    impl crate::runtime::io::AsyncWriteRent for Flood {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            if self.crossed_at.get().is_none() {
                self.crossed_at.set(Some(self.reads));
            }
            (Ok(buf.bytes_init()), buf)
        }
        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl AsRawFd for Flood {
        fn as_raw_fd(&self) -> crate::runtime::handle::RawFd {
            self.sock.as_raw_fd()
        }
    }

    impl PendingRead for Flood {
        fn pending_read(&mut self) -> bool {
            false
        }
    }

    /// 片側が途切れずに送る間に、もう片側に始めから届いているデータが何回目の読みの後に渡るか
    fn reads_before_the_other_side(flood_is_a: bool) -> u32 {
        let (mut flood_peer, flood_sock) = pair();
        // 読まれないまま残るので、ずっと可読
        flood_peer.write_all(b"x").unwrap();
        let (quiet_ours, mut quiet) = pair();
        quiet.write_all(b"reply").unwrap();
        quiet
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let sink = std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while quiet.read(&mut buf).unwrap() > 0 {}
        });
        let crossed_at = std::rc::Rc::new(std::cell::Cell::new(None));
        let crossed = crossed_at.clone();
        let started = std::time::Instant::now();
        crate::runtime::block_on(async move {
            let mut flood = Flood {
                sock: to_rt(flood_sock),
                reads: 0,
                crossed_at: crossed,
            };
            let mut other = to_rt(quiet_ours);
            let idle = Duration::from_secs(10);
            if flood_is_a {
                relay(&mut flood, &mut other, idle).await;
            } else {
                relay(&mut other, &mut flood, idle).await;
            }
        });
        sink.join().unwrap();
        let reads = crossed_at.get().expect("the other side was never relayed");
        eprintln!(
            "b869 flood_is_a={flood_is_a}: crossed after {reads} reads, {:?} in total",
            started.elapsed()
        );
        reads
    }

    /// B-869（片寄り）: 下流が途切れずに送る間も、上流に届いているデータは下流へ渡る
    #[test]
    fn b869_a_flooding_downstream_does_not_starve_the_upstream() {
        if skip() {
            return;
        }
        let reads = reads_before_the_other_side(true);
        assert!(
            reads < SAFETY_LIMIT,
            "upstream data waited until the downstream ended ({reads} reads)"
        );
    }

    /// B-869 の逆向き: 上流が途切れずに送る間も、下流に届いているデータは上流へ渡る
    #[test]
    fn b869_a_flooding_upstream_does_not_starve_the_downstream() {
        if skip() {
            return;
        }
        let reads = reads_before_the_other_side(false);
        assert!(
            reads < SAFETY_LIMIT,
            "downstream data waited until the upstream ended ({reads} reads)"
        );
    }

    /// 1 秒の間 1 バイトも書けなくなるまで書き（バッファの大きさに頼らない）、書けた量を返す。中継が読まなくなった =
    /// 反対の端への書き込みで止まっている
    fn write_until_stalled(sock: &mut UnixStream) -> usize {
        sock.set_nonblocking(true).unwrap();
        let block = [b'd'; 8192];
        let (mut sent, mut stalled) = (0, 0);
        while stalled < 100 {
            match sock.write(&block) {
                Ok(n) => (sent, stalled) = (sent + n, 0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    stalled += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("flood write: {e}"),
            }
        }
        sock.set_nonblocking(false).unwrap();
        sent
    }

    /// `want` が [`CROSS_WAIT`] の間に届くか
    fn arrives(sock: &mut UnixStream, want: &[u8]) -> bool {
        let before = sock.read_timeout().unwrap();
        sock.set_read_timeout(Some(CROSS_WAIT)).unwrap();
        let mut got = vec![0u8; want.len()];
        let res = sock.read_exact(&mut got);
        sock.set_read_timeout(before).unwrap();
        match res {
            Ok(()) => {
                assert_eq!(got, want);
                true
            }
            Err(e) => {
                eprintln!("b869: nothing crossed: {e}");
                false
            }
        }
    }

    /// B-869（詰まり）: 上流が読まずに下流 → 上流の書き込みが止まっても、上流の応答は下流へ届く。上流は応答が読まれた後に
    /// 残りを読み、全部が渡る
    #[test]
    fn b869_a_stalled_upstream_write_does_not_hold_the_response() {
        if skip() {
            return;
        }
        let (a_ours, mut app) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        let peers = std::thread::spawn(move || {
            let sent = write_until_stalled(&mut app);
            up.write_all(b"reply").unwrap();
            let crossed = arrives(&mut app, b"reply");
            app.shutdown(std::net::Shutdown::Write).unwrap();
            let mut buf = vec![0u8; 65536];
            let mut received = 0;
            loop {
                match up.read(&mut buf).expect("the rest was not relayed") {
                    0 => break,
                    n => received += n,
                }
            }
            (sent, received, crossed)
        });
        crate::runtime::block_on(async move {
            let (mut a, mut b) = (a_ours, b_ours);
            let relayed = relay(&mut a, &mut b, Duration::from_secs(60));
            let _ = crate::runtime::time::timeout(Duration::from_secs(45), relayed).await;
        });
        let (sent, received, crossed) = peers.join().unwrap();
        assert_eq!(sent, received);
        assert!(
            crossed,
            "the response did not arrive within {CROSS_WAIT:?} while the upstream write was stalled ({sent} bytes sent)"
        );
    }

    /// B-869（詰まり）の逆向きで、下流がユーザー空間の TLS: クライアントが読まずに上流 → 下流の書き込みが止まっても、
    /// クライアントの送ったデータは上流へ届く
    #[test]
    fn b869_a_stalled_tls_downstream_write_does_not_hold_the_request() {
        if skip() {
            return;
        }
        let (mut client, server, _) = util::handshake(0);
        let (a_ours, mut client_sock) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        let peers = std::thread::spawn(move || {
            let sent = write_until_stalled(&mut up);
            client.writer().write_all(b"ping").unwrap();
            while client.wants_write() {
                client.write_tls(&mut client_sock).unwrap();
            }
            let crossed = arrives(&mut up, b"ping");
            up.shutdown(std::net::Shutdown::Write).unwrap();
            let mut buf = vec![0u8; 65536];
            let mut received = 0;
            loop {
                let n = client_sock
                    .read(&mut buf)
                    .expect("the rest was not relayed");
                if n == 0 {
                    break;
                }
                let mut wire = &buf[..n];
                while !wire.is_empty() {
                    client.read_tls(&mut wire).unwrap();
                    let ready = client.process_new_packets().unwrap();
                    let mut plain = vec![0u8; ready.plaintext_bytes_to_read()];
                    client.reader().read_exact(&mut plain).unwrap();
                    received += plain.len();
                }
            }
            (sent, received, crossed)
        });
        crate::runtime::block_on(async move {
            let mut a = super::super::server::DownStream::for_test(a_ours, server);
            let mut b = b_ours;
            let relayed = relay(&mut a, &mut b, Duration::from_secs(60));
            let _ = crate::runtime::time::timeout(Duration::from_secs(45), relayed).await;
        });
        let (sent, received, crossed) = peers.join().unwrap();
        assert_eq!(sent, received);
        assert!(
            crossed,
            "the request did not arrive within {CROSS_WAIT:?} while the client write was stalled ({sent} bytes sent)"
        );
    }

    /// 自分で終わらない中継を止めるまでの長さ（下の試験の `idle_timeout` は 3 秒）
    const GIVE_UP: Duration = Duration::from_secs(12);
    const IDLE: Duration = Duration::from_secs(3);

    /// B-869（期限）: 書き込みが止まったままどちらの方向も進まなければ、`idle_timeout` で閉じる
    #[test]
    fn b869_a_stalled_write_still_hits_the_idle_timeout() {
        if skip() {
            return;
        }
        let (a_ours, mut app) = util::plain_pair();
        let (b_ours, up) = util::plain_pair();
        // どちらの端も、中継が終わるまで開けておく
        let peers = std::thread::spawn(move || (write_until_stalled(&mut app), app, up));
        let closed = crate::runtime::block_on(async move {
            let (mut a, mut b) = (a_ours, b_ours);
            crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, IDLE))
                .await
                .is_ok()
        });
        let (sent, _app, _up) = peers.join().unwrap();
        assert!(
            closed,
            "the relay was still open after {GIVE_UP:?} with idle_timeout {IDLE:?} ({sent} bytes sent, no progress)"
        );
    }

    /// 復号に失敗する、長さの揃った 1 つのレコード（application_data、32 バイト）
    fn broken_record() -> Vec<u8> {
        let mut record = vec![0x17, 0x03, 0x03, 0x00, 0x20];
        record.resize(5 + 0x20, 0xa5);
        record
    }

    /// B-873: 下流（TLS）が壊れたレコードを 1 つ送って黙っても、中継は閉じる。上流の応答は始めから届いている
    #[test]
    fn b873_a_broken_downstream_record_does_not_hold_the_relay() {
        if skip() {
            return;
        }
        let (_client, server, _) = util::handshake(0);
        let (a_ours, mut client_sock) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        client_sock.write_all(&broken_record()).unwrap();
        up.write_all(b"reply").unwrap();
        let closed = crate::runtime::block_on(async move {
            let mut a = super::super::server::DownStream::for_test(a_ours, server);
            let mut b = b_ours;
            let closed = crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, IDLE))
                .await
                .is_ok();
            // 閉じる前に見る（閉じるときの close_notify・警告を、応答と取り違えない）
            client_sock.set_nonblocking(true).unwrap();
            let to_client = client_sock.read(&mut [0u8; 1024]);
            eprintln!("b873 downstream: closed={closed}, sent to the client: {to_client:?}");
            closed
        });
        drop(up);
        assert!(
            closed,
            "the relay was still open after {GIVE_UP:?} with idle_timeout {IDLE:?}"
        );
    }

    /// B-873: 上流（TLS）が壊れたレコードを 1 つ送って黙っても、中継は閉じる
    #[test]
    fn b873_a_broken_upstream_record_does_not_hold_the_relay() {
        if skip() {
            return;
        }
        let (client, _server, _) = util::handshake(0);
        let (a_ours, app) = util::plain_pair();
        let (b_ours, mut up_sock) = util::plain_pair();
        up_sock.write_all(&broken_record()).unwrap();
        let closed = crate::runtime::block_on(async move {
            let mut a = a_ours;
            let tls = super::super::upstream::ClientTls::for_test(b_ours, client);
            let mut b = super::super::upstream::UpIo::Tls(Box::new(tls));
            crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, IDLE))
                .await
                .is_ok()
        });
        drop((app, up_sock));
        assert!(
            closed,
            "the relay was still open after {GIVE_UP:?} with idle_timeout {IDLE:?}"
        );
    }
}
