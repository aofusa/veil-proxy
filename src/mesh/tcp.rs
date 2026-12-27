//! L4 の転送（F-216。Envoy の `tcp_proxy`）。
//!
//! 2 つの方向（`one_way`）を、接続の 1 つのタスクの中で独立に進める（TLS のストリームは読み書きで状態を共有するので、
//! タスクは分けない）。片方向が書き込みや相手のデータを待つ間も、もう片方向と無通信の期限は進む（B-869）。片側が閉じたら
//! 相手側へ送信の終わり（FIN）を伝え、もう一方が閉じるまで続ける（半クローズ）。
//!
//! 不変条件:
//!
//! - **ストリームを待ちをまたいで借りない**: 両方向が同じストリームを使うので、`RefCell` の借用は 1 回の poll の中の同期の
//!   区間だけ。待つもの（可読・書き込みの操作）は方向の側に持つ。
//! - **可読を見てから、待たずに読む**。読むものが無ければ、必ず可読の待ちへ戻る。読み取りの操作を待ちに残さないので、途中で
//!   捨ててもデータを失わず（F-116）、制御レコードだけを受けた側が反対方向を止めない。
//! - **バッファは可読を見てからプールで借り、書き切ったら返す**（B-866。アイドルの接続は持たない。B-101）。
//! - 起きるたびに両方向を poll する（方向ごとの Waker を持たない）。先に poll する側は毎回入れ替える: reactor では先の側が
//!   協調の予算を使い切り得るので、固定すると後の側が進まない。
//! - 転送の経路はタイマーを操作せず、時計も読まない（[`relay`] の中の説明）。
//!
//! `l4::tls_relay`（TLS 終端の中継。B-774）と考えは同じだが、あちらは TLS の側が 1 つに決まっていて feature も別なので、
//! 分岐を増やさずに済むように分けて書く。

use super::httpcore::LogError;
use crate::pool::{buf_get, buf_put_vec};
use crate::runtime::buf::SlicedIoBuf;
use crate::runtime::handle::{AsRawFd, RawFd};
use crate::runtime::io::{BufResult, BufferedReadState};
use crate::runtime::tcp::{wait_readable_fd, wait_writable_fd, ReadableFd, TcpStream, WritableFd};
use crate::runtime::time::{coarse_now, Sleep};
use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

// TLS の読み溜めの上限 `tls_writev::FILL_MAX` は、1 回の読みで空になる大きさ（B-858）
const _: () = assert!(crate::pool::BUF_SIZE == crate::tls_writev::FILL_MAX);

/// 無通信の期限と停止の印を見る間隔
const TICK: Duration = Duration::from_secs(1);

/// 送信側だけ閉じる（FIN。TLS は close_notify を送らない＝Envoy の tcp_proxy の半クローズと同じ扱い）。
fn half_close(fd: RawFd) {
    // SAFETY: 有効なソケット fd の送信側を閉じるだけ
    unsafe {
        libc::shutdown(fd, libc::SHUT_WR);
    }
}

/// 中継の片側。どの操作も待たず、終わった後に借用を残さない（[`Self::flush_held`] だけは中継の前に待つ）。
pub trait RelayIo {
    /// 下のソケット
    fn socket(&self) -> &TcpStream;

    /// 読めるものを既に手元に持っているか（TLS は rustls の中の復号済みの分と、受けた close_notify も含める）
    fn pending_read(&mut self) -> bool;

    /// ソケットが可読になった後に呼ぶ。読むものがあり得る（平文がある・閉じた）なら `true`。TLS は可読でも制御レコード
    /// （NewSessionTicket 等）だけのことがある。誤りの前に復号した平文は [`Self::pending_read`] に残る
    fn fill_ready(&mut self) -> io::Result<bool>;

    /// 待たずに 1 回読む。`buf` はプールのバッファで、長さは容量いっぱいのまま。先頭から返したバイト数だけが読んだデータで、
    /// その後ろは前の接続のデータかもしれない（切り詰めは呼び出し側）。`Ok(0)` は相手の終わり、読むものが無ければ
    /// `WouldBlock`
    fn read_now(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>>;

    /// ユーザー空間の TLS なら、`plain` を受け取れる分だけ暗号化して送信待ちに積み、受け取った長さを返す。平文と kTLS
    /// （カーネルが暗号化する）は `None`（呼び出し側がソケットへそのまま書く）
    fn encrypt(&mut self, plain: &[u8]) -> Option<io::Result<usize>>;

    /// [`Self::encrypt`] が積んだ暗号文を書き切るまで進める
    fn poll_flush(&mut self, wait: &mut FlushWait, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// 中継の前に、溜めてある応答（HTTP/1.1 のパイプライン。F-322）を送る
    fn flush_held(&mut self) -> impl Future<Output = io::Result<()>> {
        std::future::ready(Ok(()))
    }
}

/// 暗号文の書き出しの待ち（方向の側に持つ）
pub struct FlushWait<'a> {
    writable: WritableFd,
    /// 送信バッファの空きを待っている（真の間は `writev(2)` を試し直さない）
    waiting: bool,
    progressed: &'a Cell<bool>,
}

/// rustls の送信待ちの暗号文を書き切るまで進める（`tls_writev::flush_tls_writev` と同じ順に同じバイトを書く。待つ間、接続を
/// 借りない形）
fn poll_tls_flush<D>(
    fd: RawFd,
    conn: &mut rustls::ConnectionCommon<D>,
    wait: &mut FlushWait,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while conn.wants_write() {
        if wait.waiting {
            match Pin::new(&mut wait.writable).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => {
                    wait.waiting = false;
                    #[cfg(veil_rt_uring)]
                    crate::runtime::executor::raw_io_waited();
                }
                // SQE が取れなかっただけ（B-24）
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            }
        }
        // B-816: 生の `writev(2)` 1 回ごとに数える
        #[cfg(veil_rt_reactor)]
        if !crate::runtime::executor::coop_proceed(cx) {
            return Poll::Pending;
        }
        // B-908・B-937: 譲りと空き待ちを見分ける所は無いので、印は捨てる
        #[cfg(veil_rt_uring)]
        if !crate::runtime::executor::raw_io_proceed(&mut false, cx) {
            return Poll::Pending;
        }
        match conn.write_tls(&mut crate::tls_writev::FdVectoredWriter::new(fd)) {
            Ok(0) => break,
            #[cfg(veil_rt_uring)]
            Ok(n) => {
                crate::runtime::executor::raw_io_done(n);
                wait.progressed.set(true);
            }
            #[cfg(veil_rt_reactor)]
            Ok(_) => wait.progressed.set(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait.waiting = true,
            Err(e) => return Poll::Ready(Err(e)),
        }
    }
    Poll::Ready(Ok(()))
}

/// 平文か kTLS（カーネルが復号する）のソケットから、待たずに 1 回、バッファへ直接読む
fn read_socket_now(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match crate::pool::recv_now(fd, buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // kTLS: 平文以外のレコード（NewSessionTicket・close_notify）では EIO になる（B-259）。読み捨てた後に続きが
            // あれば、次の可読の待ちがすぐ終わる
            #[cfg(veil_ktls)]
            Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                return match crate::ktls::consume_control_record(fd, e)? {
                    crate::ktls::ControlRecord::Skipped => Err(io::ErrorKind::WouldBlock.into()),
                    crate::ktls::ControlRecord::CloseNotify => Ok(0),
                };
            }
            Err(e) => return Err(e),
        }
    }
}

impl RelayIo for TcpStream {
    #[inline]
    fn socket(&self) -> &TcpStream {
        self
    }
    #[inline]
    fn pending_read(&mut self) -> bool {
        false
    }
    #[inline]
    fn fill_ready(&mut self) -> io::Result<bool> {
        Ok(true)
    }
    #[inline]
    fn read_now(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        (read_socket_now(self.as_raw_fd(), &mut buf), buf)
    }
    #[inline]
    fn encrypt(&mut self, _plain: &[u8]) -> Option<io::Result<usize>> {
        None
    }
    #[inline]
    fn poll_flush(&mut self, _: &mut FlushWait, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// TLS のストリーム（下流・上流）の共通の部分
macro_rules! tls_relay_io {
    () => {
        #[inline]
        fn socket(&self) -> &TcpStream {
            self.get_ref()
        }
        #[inline]
        fn pending_read(&mut self) -> bool {
            self.take_pending_plaintext()
        }
        #[inline]
        fn fill_ready(&mut self) -> io::Result<bool> {
            self.fill_plaintext_nonblocking()
        }
        fn read_now(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            // kTLS へ移る前に rustls が復号した分も、ここで返す
            if self.user_space_tls().is_some() || self.has_buffered_read_data() {
                return self.read_plaintext_now(buf);
            }
            (read_socket_now(self.as_raw_fd(), &mut buf), buf)
        }
        #[inline]
        fn encrypt(&mut self, plain: &[u8]) -> Option<io::Result<usize>> {
            self.user_space_tls()
                .map(|conn| io::Write::write(&mut conn.writer(), plain))
        }
        fn poll_flush(
            &mut self,
            wait: &mut FlushWait,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            let fd = self.as_raw_fd();
            match self.user_space_tls() {
                Some(conn) => poll_tls_flush(fd, &mut **conn, wait, cx),
                None => Poll::Ready(Ok(())),
            }
        }
    };
}

impl RelayIo for super::server::DownStream {
    tls_relay_io!();

    fn flush_held(&mut self) -> impl Future<Output = io::Result<()>> {
        super::server::DownStream::flush_held(self)
    }
}

impl RelayIo for super::upstream::ClientTls {
    tls_relay_io!();
}

/// 中の接続へ渡す
macro_rules! each_up_io {
    ($io:expr, $s:ident => $e:expr) => {
        match $io {
            super::upstream::UpIo::Plain($s) => $e,
            super::upstream::UpIo::Tls($s) => $e,
            #[cfg(feature = "mesh-linkerd")]
            super::upstream::UpIo::Tracked($s, _) => $e,
        }
    };
}

impl RelayIo for super::upstream::UpIo {
    #[inline]
    fn socket(&self) -> &TcpStream {
        each_up_io!(self, s => s.socket())
    }
    #[inline]
    fn pending_read(&mut self) -> bool {
        each_up_io!(self, s => s.pending_read())
    }
    #[inline]
    fn fill_ready(&mut self) -> io::Result<bool> {
        each_up_io!(self, s => s.fill_ready())
    }
    #[inline]
    fn read_now(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        each_up_io!(self, s => s.read_now(buf))
    }
    #[inline]
    fn encrypt(&mut self, plain: &[u8]) -> Option<io::Result<usize>> {
        each_up_io!(self, s => s.encrypt(plain))
    }
    #[inline]
    fn poll_flush(&mut self, wait: &mut FlushWait, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each_up_io!(self, s => s.poll_flush(wait, cx))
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

/// TLS の誤りで接続を終える。両側を閉じる
struct Stop;

/// 接続ではなく TLS の誤りか（rustls の誤りは OS の番号を持たない。`EBADMSG` は kTLS の復号の失敗）
fn is_tls_error(e: &io::Error) -> bool {
    e.raw_os_error().is_none_or(|code| code == libc::EBADMSG)
}

/// ソケットの可読を待つ。待ちそのものの誤りは可読とみなす（続く読み取りが、その誤りを見る）。待ちを張れなかっただけ
/// （SQE が取れない。B-24）なら、実行器へ戻って張り直す
async fn wait_readable(readable: &mut ReadableFd) {
    poll_fn(|cx| match Pin::new(&mut *readable).poll(cx) {
        Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
        polled => polled.map(|_| ()),
    })
    .await
}

/// `buf` を全部書いて返す
async fn write_to<W: RelayIo>(
    to: &RefCell<&mut W>,
    buf: Vec<u8>,
    progressed: &Cell<bool>,
) -> (io::Result<()>, Vec<u8>) {
    let fd = to.borrow().socket().as_raw_fd();
    let mut at = 0;
    while at < buf.len() {
        let taken = to.borrow_mut().encrypt(&buf[at..]);
        match taken {
            None => return write_socket(to, buf, progressed).await,
            Some(Ok(0)) => return (Err(io::ErrorKind::WriteZero.into()), buf),
            Some(Ok(n)) => at += n,
            Some(Err(e)) => return (Err(e), buf),
        }
        let mut wait = FlushWait {
            writable: wait_writable_fd(fd),
            waiting: false,
            progressed,
        };
        if let Err(e) = poll_fn(|cx| to.borrow_mut().poll_flush(&mut wait, cx)).await {
            return (Err(e), buf);
        }
    }
    (Ok(()), buf)
}

/// 平文・kTLS のソケットへ `buf` を全部書いて返す（残りは詰めずに、オフセットで続ける）
async fn write_socket<W: RelayIo>(
    to: &RefCell<&mut W>,
    buf: Vec<u8>,
    progressed: &Cell<bool>,
) -> (io::Result<()>, Vec<u8>) {
    let mut left = buf.len();
    let mut buf = SlicedIoBuf::new(buf);
    while left > 0 {
        // 書き込みの操作は fd とバッファだけを持ち、ストリームを借りない
        let write = to.borrow().socket().write(buf);
        let (res, returned) = write.await;
        buf = returned;
        match res {
            Ok(0) => return (Err(io::ErrorKind::WriteZero.into()), buf.into_inner()),
            Ok(n) => {
                progressed.set(true);
                buf.advance(n);
                left = left.saturating_sub(n);
            }
            // 非ブロッキングのソケットへの io_uring の SEND は、空きを待たずに EAGAIN で終わる。待たずに試し直すと回り続ける
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let writable = wait_writable_fd(to.borrow().socket().as_raw_fd());
                if writable.await.is_err() {
                    crate::runtime::yield_now().await;
                }
            }
            Err(e) => return (Err(e), buf.into_inner()),
        }
    }
    (Ok(()), buf.into_inner())
}

/// `from` から読んで `to` へ書く。`from` の終わり・どちらかの接続の誤りで `to` へ送信の終わりを伝えて戻る（もう片方の方向は
/// 続けられる）。`from` の TLS の誤りは、その前に復号した平文を書き切ってから接続を終える（B-873）。
async fn one_way<R: RelayIo, W: RelayIo>(
    from: &RefCell<&mut R>,
    to: &RefCell<&mut W>,
    moved: &Cell<u64>,
    progressed: &Cell<bool>,
) -> Result<(), Stop> {
    let mut readable = wait_readable_fd(from.borrow().socket().as_raw_fd());
    let mut failed: Option<io::Error> = None;
    loop {
        let pending = from.borrow_mut().pending_read();
        if !pending {
            if let Some(e) = failed {
                if is_tls_error(&e) {
                    ftlog::debug!("[mesh] tcp relay: TLS error: {}", LogError(&e));
                    return Err(Stop);
                }
                break;
            }
            wait_readable(&mut readable).await;
            // B-865: reactor の可読の待ちは、可読なら最初の poll で終わり予算を数えない。平文の出ない読みが続く間も実行器へ
            // 戻るように数える（io_uring では、その場の刈り取り〈`executor::raw_io_turn_over`〉の後は、持ち越した待ちが同じ poll の
            // 中で完了することがある。握り続ける量は、量の上限〈同じタスクの 2 MiB〉で止まる。B-937）
            #[cfg(veil_rt_reactor)]
            crate::tls_writev::CoopTick.await;
            let filled = from.borrow_mut().fill_ready();
            match filled {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            }
        }
        let (res, mut buf) = from.borrow_mut().read_now(buf_get().into_pool_vec());
        let n = match res {
            Ok(n) => n,
            Err(e) => {
                buf_put_vec(buf);
                if e.kind() != io::ErrorKind::WouldBlock {
                    failed = Some(e);
                }
                continue;
            }
        };
        if n == 0 {
            buf_put_vec(buf);
            break;
        }
        progressed.set(true);
        // プールのバッファの残り（前の接続のデータ）を書かない。`Vec` の `set_init` は長さを縮めない
        buf.truncate(n);
        let (res, buf) = write_to(to, buf, progressed).await;
        buf_put_vec(buf);
        if res.is_err() {
            break;
        }
        moved.set(moved.get() + n as u64);
    }
    half_close(to.borrow().socket().as_raw_fd());
    Ok(())
}

/// 停止の排出が終わり、残った接続を閉じるところか
fn stopping() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    super::state::state().draining.load(Relaxed) && crate::config::SHUTDOWN_FLAG.load(Relaxed)
}

/// 両方向に転送する。戻り値は (a→b のバイト数, b→a のバイト数)。
///
/// `idle_timeout` の間どちらの方向も進まなければ閉じる（片方向だけが進む間は閉じない。確かめる間隔は 1 秒）。
pub async fn relay<A: RelayIo, B: RelayIo>(
    a: &mut A,
    b: &mut B,
    idle_timeout: Duration,
) -> (u64, u64) {
    if a.flush_held().await.is_err() || b.flush_held().await.is_err() {
        return (0, 0);
    }
    let (a, b) = (RefCell::new(a), RefCell::new(b));
    let (ab, ba) = (Cell::new(0), Cell::new(0));
    let progressed = Cell::new(false);
    let mut a_to_b = std::pin::pin!(one_way(&a, &b, &ab, &progressed));
    let mut b_to_a = std::pin::pin!(one_way(&b, &a, &ba, &progressed));
    let (mut a_done, mut b_done) = (false, false);
    let mut b_first = false;

    // 転送は `progressed` を立てるだけで、期限は 1 秒ごとの満了で数える。タイマーの満了は、実行器が起床ごとに 1 回読む時刻
    // （`coarse_now`）で決まるので、その時刻が期限に届くまではタイマーを poll しない（登録した Waker は残っている）。
    // 満了の起床が転送と重なっても、同じ時刻を見るので取りこぼさない
    let mut last_active = coarse_now();
    let mut tick_at = last_active + TICK;
    let mut tick = Sleep::tick(TICK);
    let mut registered = false;

    let end = poll_fn(|cx| {
        b_first = !b_first;
        for is_b in [b_first, !b_first] {
            let (done, polled) = if is_b {
                if b_done {
                    continue;
                }
                (&mut b_done, b_to_a.as_mut().poll(cx))
            } else {
                if a_done {
                    continue;
                }
                (&mut a_done, a_to_b.as_mut().poll(cx))
            };
            match polled {
                Poll::Ready(Ok(())) => *done = true,
                Poll::Ready(Err(Stop)) => return Poll::Ready("TLS error"),
                Poll::Pending => {}
            }
        }
        if a_done && b_done {
            return Poll::Ready("both sides finished");
        }
        let now = coarse_now();
        if now >= tick_at || !registered {
            registered = true;
            while Pin::new(&mut tick).poll(cx).is_ready() {
                if stopping() {
                    return Poll::Ready("shutdown");
                }
                if progressed.take() {
                    last_active = now;
                } else if now.saturating_duration_since(last_active) >= idle_timeout {
                    return Poll::Ready("idle timeout");
                }
                tick = Sleep::tick(TICK);
                tick_at = now + TICK;
            }
        }
        Poll::Pending
    })
    .await;
    ftlog::debug!(
        "[mesh] tcp relay ended: {} ({} bytes downstream -> upstream, {} bytes upstream -> downstream)",
        end,
        ab.get(),
        ba.get()
    );
    (ab.get(), ba.get())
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

    impl RelayIo for NoPlaintext {
        fn socket(&self) -> &TcpStream {
            &self.sock
        }
        fn pending_read(&mut self) -> bool {
            false
        }
        fn fill_ready(&mut self) -> io::Result<bool> {
            if self.neighbor_ran.get() || self.calls.get() >= SAFETY_LIMIT {
                return Ok(true);
            }
            self.calls.set(self.calls.get() + 1);
            Ok(false)
        }
        fn read_now(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            (Ok(0), buf)
        }
        fn encrypt(&mut self, plain: &[u8]) -> Option<io::Result<usize>> {
            Some(Ok(plain.len()))
        }
        fn poll_flush(&mut self, _: &mut FlushWait, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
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

    impl RelayIo for Flood {
        fn socket(&self) -> &TcpStream {
            &self.sock
        }
        fn pending_read(&mut self) -> bool {
            false
        }
        fn fill_ready(&mut self) -> io::Result<bool> {
            Ok(true)
        }
        fn read_now(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            if self.crossed_at.get().is_some() || self.reads >= SAFETY_LIMIT {
                return (Ok(0), buf);
            }
            self.reads += 1;
            buf[..1024].fill(b'f');
            (Ok(1024), buf)
        }
        fn encrypt(&mut self, plain: &[u8]) -> Option<io::Result<usize>> {
            if self.crossed_at.get().is_none() {
                self.crossed_at.set(Some(self.reads));
            }
            Some(Ok(plain.len()))
        }
        fn poll_flush(&mut self, _: &mut FlushWait, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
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

    /// 詰まりの試験で送る中身。位置で決まり、4 KiB・64 KiB の境目で同じ並びに戻らないので、量が合っていても同じ所の
    /// 送り直し・読み飛ばしが分かる
    fn pattern(at: usize) -> u8 {
        ((at as u32).wrapping_mul(0x9E37_79B1) >> 24) as u8
    }

    /// 受けた断片を送った中身と全バイト比べ、`received` を進める。最初に違った位置を `corrupt` に残す
    fn check_pattern(got: &[u8], received: &mut usize, corrupt: &mut Option<usize>) {
        if corrupt.is_none() {
            let base = *received;
            let diff = got
                .iter()
                .enumerate()
                .find(|(i, &b)| b != pattern(base + i));
            *corrupt = diff.map(|(i, _)| base + i);
        }
        *received += got.len();
    }

    /// 1 秒の間 1 バイトも書けなくなるまで書き（バッファの大きさに頼らない）、書けた量を返す。中継が読まなくなった =
    /// 反対の端への書き込みで止まっている
    fn write_until_stalled(sock: &mut UnixStream) -> usize {
        sock.set_nonblocking(true).unwrap();
        let mut block = [0u8; 8192];
        let (mut sent, mut stalled) = (0, 0);
        while stalled < 100 {
            for (i, b) in block.iter_mut().enumerate() {
                *b = pattern(sent + i);
            }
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
            let (mut received, mut corrupt) = (0, None);
            loop {
                match up.read(&mut buf).expect("the rest was not relayed") {
                    0 => break,
                    n => check_pattern(&buf[..n], &mut received, &mut corrupt),
                }
            }
            (sent, received, corrupt, crossed)
        });
        crate::runtime::block_on(async move {
            let (mut a, mut b) = (a_ours, b_ours);
            let relayed = relay(&mut a, &mut b, Duration::from_secs(60));
            let _ = crate::runtime::time::timeout(Duration::from_secs(45), relayed).await;
        });
        let (sent, received, corrupt, crossed) = peers.join().unwrap();
        assert_eq!(corrupt, None, "relayed bytes differ from what was sent");
        assert_eq!(sent, received);
        assert!(
            crossed,
            "the response did not arrive within {CROSS_WAIT:?} while the upstream write was stalled ({sent} bytes sent)"
        );
    }

    /// 平文の端が書けなくなるまで送り、TLS の端は読まずに `cross` を送る。それが届いたかを見た後に、TLS の端が全部を読む。
    /// 戻り値は (平文の端が送った量, TLS の端が受けた量, 中身が最初に違った位置, `cross` が届いたか)
    fn stall_towards_tls(
        mut tls: rustls::Connection,
        mut tls_sock: UnixStream,
        mut plain_sock: UnixStream,
        cross: &[u8],
    ) -> (usize, usize, Option<usize>, bool) {
        let sent = write_until_stalled(&mut plain_sock);
        tls.writer().write_all(cross).unwrap();
        while tls.wants_write() {
            tls.write_tls(&mut tls_sock).unwrap();
        }
        let crossed = arrives(&mut plain_sock, cross);
        plain_sock.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = vec![0u8; 65536];
        let (mut received, mut corrupt) = (0, None);
        loop {
            let n = tls_sock.read(&mut buf).expect("the rest was not relayed");
            if n == 0 {
                return (sent, received, corrupt, crossed);
            }
            let mut wire = &buf[..n];
            while !wire.is_empty() {
                tls.read_tls(&mut wire).unwrap();
                let ready = tls.process_new_packets().unwrap();
                let mut plain = vec![0u8; ready.plaintext_bytes_to_read()];
                tls.reader().read_exact(&mut plain).unwrap();
                check_pattern(&plain, &mut received, &mut corrupt);
            }
        }
    }

    /// B-869（詰まり）の逆向きで、下流がユーザー空間の TLS: クライアントが読まずに上流 → 下流の書き込みが止まっても、
    /// クライアントの送ったデータは上流へ届く
    #[test]
    fn b869_a_stalled_tls_downstream_write_does_not_hold_the_request() {
        if skip() {
            return;
        }
        let (client, server, _) = util::handshake(0);
        let (a_ours, client_sock) = util::plain_pair();
        let (b_ours, up) = util::plain_pair();
        let peers =
            std::thread::spawn(move || stall_towards_tls(client.into(), client_sock, up, b"ping"));
        crate::runtime::block_on(async move {
            let mut a = super::super::server::DownStream::for_test(a_ours, server);
            let mut b = b_ours;
            let relayed = relay(&mut a, &mut b, Duration::from_secs(60));
            let _ = crate::runtime::time::timeout(Duration::from_secs(45), relayed).await;
        });
        let (sent, received, corrupt, crossed) = peers.join().unwrap();
        assert_eq!(corrupt, None, "relayed bytes differ from what was sent");
        assert_eq!(sent, received);
        assert!(
            crossed,
            "the request did not arrive within {CROSS_WAIT:?} while the client write was stalled ({sent} bytes sent)"
        );
    }

    /// B-869（詰まり）で、上流がユーザー空間の TLS（Linkerd の数える接続も）
    #[test]
    fn b869_a_stalled_tls_upstream_write_does_not_hold_the_response() {
        use super::super::upstream::{ClientTls, UpIo};
        if skip() {
            return;
        }
        let kinds: &[fn(ClientTls) -> UpIo] = &[
            |s| UpIo::Tls(Box::new(s)),
            #[cfg(feature = "mesh-linkerd")]
            |s| {
                let target = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
                let guard =
                    super::super::linkerd::metrics::TcpGuard::outbound(target, "b869", None);
                UpIo::Tracked(Box::new(s), guard)
            },
        ];
        for (i, kind) in kinds.iter().enumerate() {
            let (client, server, _) = util::handshake(0);
            let (a_ours, app) = util::plain_pair();
            let (b_ours, up_sock) = util::plain_pair();
            let peers = std::thread::spawn(move || {
                stall_towards_tls(server.into(), up_sock, app, b"reply")
            });
            crate::runtime::block_on(async move {
                let mut a = a_ours;
                let mut b = kind(ClientTls::for_test(b_ours, client));
                let relayed = relay(&mut a, &mut b, Duration::from_secs(60));
                let _ = crate::runtime::time::timeout(Duration::from_secs(45), relayed).await;
            });
            let (sent, received, corrupt, crossed) = peers.join().unwrap();
            assert_eq!(
                corrupt, None,
                "kind {i}: relayed bytes differ from what was sent"
            );
            assert_eq!(sent, received, "kind {i}");
            assert!(
                crossed,
                "kind {i}: the response did not arrive within {CROSS_WAIT:?} while the upstream write was stalled ({sent} bytes sent)"
            );
        }
    }

    /// 自分で終わらない中継を止めるまでの長さ（下の試験の `idle_timeout` は 3 秒）
    const GIVE_UP: Duration = Duration::from_secs(30);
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

    /// 片方向だけが `idle_timeout` より長く進み続ける間は閉じず、止まったら閉じる
    #[test]
    fn b869_one_way_traffic_keeps_the_relay_open() {
        if skip() {
            return;
        }
        const PIECES: usize = 10;
        let (a_ours, mut app) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        let peers = std::thread::spawn(move || {
            let mut got = 0;
            for _ in 0..PIECES {
                if up.write_all(b"x").is_err() || !matches!(app.read(&mut [0u8; 8]), Ok(1)) {
                    break;
                }
                got += 1;
                std::thread::sleep(IDLE / 6);
            }
            (got, app, up)
        });
        let closed = crate::runtime::block_on(async move {
            let (mut a, mut b) = (a_ours, b_ours);
            crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, IDLE))
                .await
                .is_ok()
        });
        let (got, _app, _up) = peers.join().unwrap();
        assert_eq!(got, PIECES, "the relay closed while one side was sending");
        assert!(closed, "the relay stayed open after the traffic stopped");
    }

    /// kTLS で受信する端の代わり: 可読だが、届いたのは制御レコード（NewSessionTicket）だけで平文が出ない
    struct TicketOnly {
        sock: TcpStream,
        swallowed: std::sync::mpsc::Sender<()>,
    }

    impl RelayIo for TicketOnly {
        fn socket(&self) -> &TcpStream {
            &self.sock
        }
        fn pending_read(&mut self) -> bool {
            false
        }
        fn fill_ready(&mut self) -> io::Result<bool> {
            Ok(true)
        }
        fn read_now(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            match read_socket_now(self.sock.as_raw_fd(), &mut buf) {
                Ok(n) if n > 0 => {
                    let _ = self.swallowed.send(());
                    (Err(io::ErrorKind::WouldBlock.into()), buf)
                }
                res => (res, buf),
            }
        }
        fn encrypt(&mut self, _: &[u8]) -> Option<io::Result<usize>> {
            None
        }
        fn poll_flush(&mut self, _: &mut FlushWait, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// kTLS で受信する上流から制御レコードだけが届いて黙っても、クライアントが先に話すデータは上流へ渡る
    #[test]
    fn b869_control_records_on_one_side_do_not_hold_the_other() {
        if skip() {
            return;
        }
        let (a_ours, mut app) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        let (tx, rx) = std::sync::mpsc::channel();
        up.write_all(b"ticket").unwrap();
        let peers = std::thread::spawn(move || {
            let swallowed = rx.recv_timeout(CROSS_WAIT).is_ok();
            app.write_all(b"hello").unwrap();
            (swallowed, arrives(&mut up, b"hello"))
        });
        crate::runtime::block_on(async move {
            let mut a = a_ours;
            let mut b = TicketOnly {
                sock: b_ours,
                swallowed: tx,
            };
            let _ =
                crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, GIVE_UP * 2)).await;
        });
        assert_eq!(peers.join().unwrap(), (true, true));
    }

    /// B-866: 転送のバッファはプールから借りて返し、待つ間は持たない（同じ 1 本を使い回す）
    #[test]
    fn b866_the_relay_returns_its_buffer_before_it_waits() {
        if skip() {
            return;
        }
        let (a_ours, mut app) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        up.set_nonblocking(true).unwrap();
        crate::runtime::block_on(async move {
            crate::pool::BUF_POOL.with(|p| p.borrow_mut().clear());
            crate::runtime::spawn(async move {
                let (mut a, mut b) = (a_ours, b_ours);
                relay(&mut a, &mut b, Duration::from_secs(60)).await;
            });
            let mut seen = Vec::new();
            for _ in 0..3 {
                app.write_all(b"ping").unwrap();
                let deadline = std::time::Instant::now() + CROSS_WAIT;
                while !matches!(up.read(&mut [0u8; 8]), Ok(4)) {
                    assert!(std::time::Instant::now() < deadline, "nothing crossed");
                    crate::runtime::time::sleep(Duration::from_millis(1)).await;
                }
                // 書き込みの完了を中継が受け取るまで
                crate::runtime::time::sleep(Duration::from_millis(50)).await;
                seen.push(crate::pool::BUF_POOL.with(|p| {
                    let pool = p.borrow();
                    pool.iter().map(|b| b.as_ptr() as usize).collect::<Vec<_>>()
                }));
            }
            assert_eq!(seen[0].len(), 1, "buffers in the pool while idle");
            assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
        });
    }

    /// 復号に失敗する、長さの揃った 1 つのレコード（application_data、32 バイト）
    fn broken_record() -> Vec<u8> {
        let mut record = vec![0x17, 0x03, 0x03, 0x00, 0x20];
        record.resize(5 + 0x20, 0xa5);
        record
    }

    /// B-873: 下流（TLS）が壊れたレコードを 1 つ送って黙っても、中継は（無通信の期限を待たずに）閉じる。上流の応答は始めから届いている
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
            let closed = crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, GIVE_UP * 2))
                .await
                .is_ok();
            // 閉じる前に見る（閉じるときの close_notify・警告を、応答と取り違えない）
            client_sock.set_nonblocking(true).unwrap();
            let to_client = client_sock.read(&mut [0u8; 1024]);
            eprintln!("b873 downstream: closed={closed}, sent to the client: {to_client:?}");
            closed
        });
        drop(up);
        assert!(closed, "the relay was still open after {GIVE_UP:?}");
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
            crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, GIVE_UP * 2))
                .await
                .is_ok()
        });
        drop((app, up_sock));
        assert!(closed, "the relay was still open after {GIVE_UP:?}");
    }

    /// B-873: 壊れたレコードの前に届いた平文は、閉じる前に上流へ渡る
    #[test]
    fn b873_plaintext_before_a_broken_record_is_delivered() {
        if skip() {
            return;
        }
        let (mut client, server, _) = util::handshake(0);
        let (a_ours, mut client_sock) = util::plain_pair();
        let (b_ours, mut up) = util::plain_pair();
        let mut wire = Vec::new();
        client.writer().write_all(b"last words").unwrap();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        wire.extend_from_slice(&broken_record());
        client_sock.write_all(&wire).unwrap();
        let closed = crate::runtime::block_on(async move {
            let mut a = super::super::server::DownStream::for_test(a_ours, server);
            let mut b = b_ours;
            crate::runtime::time::timeout(GIVE_UP, relay(&mut a, &mut b, GIVE_UP * 2))
                .await
                .is_ok()
        });
        assert!(closed, "the relay was still open after {GIVE_UP:?}");
        let mut got = Vec::new();
        up.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"last words");
    }
}
