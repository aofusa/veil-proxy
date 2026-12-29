//! # rustls 暗号文の `writev(2)` 直接送出（F-150）
//!
//! rustls の `ConnectionCommon::write_tls` は、内部の暗号文チャンク列
//! （TLS レコード単位の `Vec<u8>` のデック、`ChunkVecBuffer`）を
//! `wr.write_vectored(&[IoSlice; <=64])` **1 回**で吐き出す
//! （rustls-0.23 `src/vecbuf.rs::write_to`）。書き込み先が中間 `Vec<u8>` だと、
//! この `write_vectored` は暗号文をまるごと `Vec` へ memcpy し、さらに容量拡張の
//! `realloc` コピーが乗る（`src/simple_tls.rs`・`src/ktls_rustls.rs` の旧実装）。
//!
//! 本モジュールはソケット fd を直接保持し `writev(2)`（Windows は `WSASend`）を
//! 発行する [`FdVectoredWriter`] を提供し、この中間コピーと malloc/free を
//! 完全に消す（AGENTS.md ホットパス絶対規則「ゼロコピーを徹底する」）。

use std::io::{self, IoSlice, Write};

use crate::runtime::buf::IoBuf;
#[cfg(feature = "http2")]
use crate::runtime::buf::{WriteBatch, BATCH_IOV};
use crate::runtime::handle::{AsRawFd as _, RawFd};
use crate::runtime::tcp::TcpStream;

// ====================
// iovec 本数の上限
// ====================

/// `writev(2)` に渡せる iovec の最大本数。
///
/// BSD 系（macOS/FreeBSD/OpenBSD/NetBSD/Dragonfly）は `libc::IOV_MAX` を定数として
/// 公開しているためそれを使う。Linux 等 `libc` クレートが `IOV_MAX` を公開しない
/// 環境では、実際のカーネル上限（Linux は `UIO_MAXIOV` = 1024）に合わせた
/// フォールバック定数を使う。rustls の `ChunkVecBuffer::write_to` は実際には
/// 高々 64 個の `IoSlice` しか積まないため、通常はこの上限に達しない
/// （防御的なクランプ）。
#[cfg(unix)]
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
const MAX_IOVEC: usize = libc::IOV_MAX as usize;

#[cfg(unix)]
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
const MAX_IOVEC: usize = 1024;

/// Windows 版 `WSASend` に渡す `WSABUF` 配列のスタック上限。rustls の
/// `ChunkVecBuffer::write_to` は高々 64 個の `IoSlice` しか積まないため、
/// この本数を超えることはない（防御的なクランプ）。
#[cfg(windows)]
const MAX_WSABUF: usize = 64;

// ====================
// FdVectoredWriter
// ====================

/// ソケット fd を直接保持し `writev(2)`／`WSASend` を発行する `io::Write` 実装。
///
/// rustls の `write_tls` はこの実装に対して `write_vectored` のみを呼ぶ
/// （`ChunkVecBuffer::write_to` の実装契約）が、`io::Write` トレイト契約として
/// `write`/`flush` も実装する。
pub(crate) struct FdVectoredWriter {
    fd: RawFd,
}

impl FdVectoredWriter {
    #[inline]
    pub(crate) fn new(fd: RawFd) -> Self {
        Self { fd }
    }
}

#[cfg(unix)]
impl Write for FdVectoredWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result =
            unsafe { libc::write(self.fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result as usize)
        }
    }

    #[inline]
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        if bufs.is_empty() {
            return Ok(0);
        }
        let len = bufs.len().min(MAX_IOVEC);

        // SAFETY: `std::io::IoSlice` は Unix において `libc::iovec`（`{iov_base, iov_len}`）
        // と同一のメモリレイアウトであることが標準ライブラリで保証されている
        // （`IoSlice` は unix 実装上 `iovec` を `repr(transparent)` でラップするのみ）。
        // よってポインタキャストのみで安全に `writev` へ渡せる。渡す本数は `MAX_IOVEC`
        // でクランプ済みであり、`bufs` の実際の要素数を超えないため範囲外アクセスは
        // 発生しない。
        let iov = bufs.as_ptr() as *const libc::iovec;
        let result = unsafe { libc::writev(self.fd, iov, len as libc::c_int) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result as usize)
        }
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl Write for FdVectoredWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use crate::runtime::handle::win;
        let result = unsafe {
            windows_sys::Win32::Networking::WinSock::send(
                win::to_socket(self.fd),
                buf.as_ptr(),
                buf.len() as i32,
                0,
            )
        };
        if result < 0 {
            Err(io::Error::from_raw_os_error(unsafe {
                windows_sys::Win32::Networking::WinSock::WSAGetLastError()
            }))
        } else {
            Ok(result as usize)
        }
    }

    #[inline]
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        if bufs.is_empty() {
            return Ok(0);
        }
        use crate::runtime::handle::win;
        use windows_sys::Win32::Networking::WinSock;

        let len = bufs.len().min(MAX_WSABUF);
        let mut wsabufs = [WinSock::WSABUF {
            len: 0,
            buf: std::ptr::null_mut(),
        }; MAX_WSABUF];
        for (dst, src) in wsabufs.iter_mut().zip(bufs.iter()).take(len) {
            *dst = WinSock::WSABUF {
                len: src.len() as u32,
                buf: src.as_ptr() as *mut u8,
            };
        }

        let mut sent: u32 = 0;
        let ret = unsafe {
            WinSock::WSASend(
                win::to_socket(self.fd),
                wsabufs.as_ptr(),
                len as u32,
                &mut sent,
                0,
                std::ptr::null_mut(),
                None,
            )
        };
        if ret == 0 {
            Ok(sent as usize)
        } else {
            Err(io::Error::from_raw_os_error(unsafe {
                WinSock::WSAGetLastError()
            }))
        }
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ====================
// TlsWriteSink
// ====================

/// `rustls::ServerConnection` と `rustls::ClientConnection` の両方を同じ
/// [`flush_tls_writev`] ヘルパで扱うための最小トレイト。
pub(crate) trait TlsWriteSink {
    fn sink_wants_write(&self) -> bool;
    fn sink_write_tls(&mut self, wr: &mut dyn io::Write) -> io::Result<usize>;
    /// close_notify のアラートを送信待ちに積む（積み済み・致命的なアラートを送った後なら何もしない）
    fn sink_send_close_notify(&mut self);
}

impl TlsWriteSink for rustls::ServerConnection {
    #[inline]
    fn sink_wants_write(&self) -> bool {
        self.wants_write()
    }

    #[inline]
    fn sink_write_tls(&mut self, wr: &mut dyn io::Write) -> io::Result<usize> {
        self.write_tls(wr)
    }

    #[inline]
    fn sink_send_close_notify(&mut self) {
        self.send_close_notify();
    }
}

/// Box で持つコネクション（`KtlsServerStream` / `SimpleTlsServerStream`）用。
impl<T: TlsWriteSink + ?Sized> TlsWriteSink for Box<T> {
    #[inline]
    fn sink_wants_write(&self) -> bool {
        (**self).sink_wants_write()
    }

    #[inline]
    fn sink_write_tls(&mut self, wr: &mut dyn io::Write) -> io::Result<usize> {
        (**self).sink_write_tls(wr)
    }

    #[inline]
    fn sink_send_close_notify(&mut self) {
        (**self).sink_send_close_notify()
    }
}

impl TlsWriteSink for rustls::ClientConnection {
    #[inline]
    fn sink_wants_write(&self) -> bool {
        self.wants_write()
    }

    #[inline]
    fn sink_write_tls(&mut self, wr: &mut dyn io::Write) -> io::Result<usize> {
        self.write_tls(wr)
    }

    #[inline]
    fn sink_send_close_notify(&mut self) {
        self.send_close_notify();
    }
}

/// ユーザー空間の TLS の `read_plaintext` の形（定数引数 `MODE`）: 1 回だけ poll して終える読み取り（`try_read`）。
/// 協調の予算を数えず、`Pending` を返さない（`read_at_once` が頼っている。B-816）。平文の出ない生の `read(2)` が [`FILL_READS`]
/// 回続いたら、続きがソケットに在っても `WouldBlock` を返す（可読の待ちはすぐ終わる。B-880）
pub(crate) const READ_TRY: u8 = 0;
/// `read_ready`（平文が出なければ `WouldBlock`。B-769）。reactor は生の `read(2)` の前に予算を数える。io_uring は数えないので
/// [`READ_TRY`] と同じ値（実体を増やさない。回数の上限で戻った後の可読の待ちが、必ず実行器へ戻る）
pub(crate) const READ_READY: u8 = if cfg!(veil_rt_reactor) { 1 } else { READ_TRY };
/// `read`（平文が出るまで待つ）。reactor は生の `read(2)` の前に予算を数え、io_uring は平文の出ない
/// `read(2)` のたびに、短い読みなら可読を待ち、満杯の読みなら譲る（B-880）
pub(crate) const READ_WAIT: u8 = 2;
/// [`READ_TRY`] のうち、生の `read(2)` 1 回で平文が出なければ `Interrupted` を返すもの（サーバの側だけ）。回数の上限は
/// 呼び出し側（`l4::tls_relay::RelayClient::read_now`）が持つ。本体に回数の変数を置くと、待ちをまたぐ変数になって `read` の
/// フューチャまで太る（B-774）
pub(crate) const READ_STEP: u8 = 3;

/// `fill_plaintext_nonblocking` の読み溜めの上限。`pool::BUF_SIZE`（`mesh::tcp::one_way` の 1 回の読み）と同じ値で、次の
/// 1 回の読みで空になる。暗号文が溜まっている間は、`one_way` の 1 回の読みが運ぶ量が約 48 KiB になり、その分の書き込みと可読の待ちが
/// 増える（未計測。作り直しは F-399）（B-858）
pub(crate) const FILL_MAX: usize = 64 * 1024;
/// 1 回の読み（16 KiB）で出る平文の上限: 前の読みの残りで揃うレコード 1 つと、その読みに丸ごと入る分
pub(crate) const FILL_PER_READ: usize = 2 * 16384;
/// `fill_plaintext_nonblocking` の 1 回の呼び出しで、生の読み（16 KiB）を行う回数の上限。平文の出ないレコードの列は
/// 大きさの判定に届かないので、回数でも区切る（B-865）。L4 の TLS 終端の `read_now`（B-774）と、待たない読み（[`READ_TRY`]。B-880）も同じ
/// 回数で区切る
pub(crate) const FILL_READS: usize = FILL_MAX / 16384;

/// ソケットを生の `read(2)`・`writev(2)` で読み書きする経路が、協調の予算を 1 回数える（reactor だけ。B-816）。平文・kTLS の
/// 読み書きが `ReadFuture`・`WriteFuture` で数えるのと同じ。使い切っていれば、自分を起こして 1 度 `Pending` を返す（まだ何も
/// していないので、失うものは無い）。数えないと、相手が途切れずに送る間、タスクが 1 度も `Pending` を返さない。1 回だけ
/// poll して終える読み取り（`read_at_once`）の中からは呼ばない
///
/// `async fn` にしない: 呼ぶ所が 2 つ以上あるとフューチャの `poll` が展開されず（`#[inline]` は生成される `poll` に届かない）、
/// 1 回ごとに呼び出しと状態の分岐の命令が掛かる（`proxy::h1` の `drain_loop!` の文書。B-612）
#[cfg(veil_rt_reactor)]
pub(crate) struct CoopTick;

#[cfg(veil_rt_reactor)]
impl std::future::Future for CoopTick {
    type Output = ();

    #[inline(always)]
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if crate::runtime::executor::coop_proceed(cx) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }
}

// ====================
// flush_tls_writev
// ====================

/// rustls コネクションが保持する送信待ちの暗号文をすべて `writev(2)` で吐き出す。
///
/// # 不変条件
///
/// `WouldBlock` が返るとき、rustls の `ChunkVecBuffer::write_to` は
/// （呼び出した `write_vectored` が `Err` を返したため）`consume` を呼ばずに
/// エラーを伝播する。つまり送信待ちキューのデータは 1 バイトも失われない。
/// `stream.writable().await` の後に `sink_write_tls` を再実行すれば、
/// 同じデータが（今度は成功する分だけ）再送出される。
///
/// `Ok(0)` は「送るものが無い」ことを示す防御的なケースで、無限ループを避けるため
/// ここで打ち切る（`sink_wants_write()` が真のまま `Ok(0)` を返すことは通常
/// 起こらないが、そうなった場合でもハングしないようにする）。
pub(crate) async fn flush_tls_writev(
    stream: &TcpStream,
    conn: &mut impl TlsWriteSink,
) -> io::Result<()> {
    while conn.sink_wants_write() {
        // B-816: 生の `writev(2)` 1 回ごとに数える（相手が遅れずに読む間は `WouldBlock` が来ず、大きな応答の間ずっと
        // `Pending` を返さない）
        #[cfg(veil_rt_reactor)]
        CoopTick.await;
        // B-908・B-937: io_uring でも、リングを通らないので同じ。ワーカーの量でその場で刈り取り、このタスクが続けて書いた量で譲る
        #[cfg(veil_rt_uring)]
        if std::future::poll_fn(|cx| {
            std::task::Poll::Ready(crate::runtime::executor::raw_io_turn_over(cx))
        })
        .await
        {
            crate::runtime::yield_now().await;
        }
        let mut w = FdVectoredWriter::new(stream.as_raw_fd());
        match conn.sink_write_tls(&mut w) {
            Ok(0) => break,
            #[cfg(veil_rt_uring)]
            Ok(n) => crate::runtime::executor::raw_io_done(n),
            #[cfg(veil_rt_reactor)]
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                stream.writable().await?;
                #[cfg(veil_rt_uring)]
                crate::runtime::executor::raw_io_waited();
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 待たない読み取り（ユーザー空間の TLS の `read_ready`・復号済みの平文の取り出し）を、その場で終わらせる
#[cfg(any(feature = "http2", feature = "l4-proxy"))]
pub(crate) fn read_at_once(
    read: impl std::future::Future<Output = (io::Result<usize>, Vec<u8>)>,
) -> (io::Result<usize>, Vec<u8>) {
    use futures::FutureExt;
    read.now_or_never().unwrap_or_else(|| {
        let e = io::Error::other("a read that never waits was left pending");
        (Err(e), Vec::new())
    })
}

/// ユーザー空間の TLS の書き込み 1 回（上流の HTTP/2。B-833。L4 の TLS 終端の中継のクライアントの側。B-774。HTTP/1.1 の
/// 上流への要求の本文。B-911）。暗号化は
/// [`Self::begin`] で済ませ、書き出しは [`Self::poll`] の間だけ rustls の状態を借りる（送信バッファの空きを待つ間に、同じ接続を
/// 読める）。`write` + [`flush_tls_writev`] と同じ順に同じバイトを書く。
pub(crate) struct ClientTlsWrite<T: IoBuf = Vec<u8>> {
    /// 完了で返す平文（返した後は `None`）
    buf: Option<T>,
    /// rustls が受け取った平文の長さ
    accepted: io::Result<usize>,
    /// 送信バッファの空きを待っている（真の間は `writev(2)` を試し直さない）
    waiting: bool,
    /// 続けて書いた量で譲ったことがある（`executor::raw_io_proceed`。B-908・B-937）
    #[cfg(veil_rt_uring)]
    yielded: bool,
    writable: crate::runtime::tcp::WritableFd,
}

impl<T: IoBuf> ClientTlsWrite<T> {
    /// `buf[at..]` を、rustls が受け取れる分だけ暗号化して送信待ちに積む（残りは呼び出し側が次の書き込みで続ける）
    pub(crate) fn begin<D>(
        fd: RawFd,
        conn: Option<&mut rustls::ConnectionCommon<D>>,
        buf: T,
        at: usize,
    ) -> Self {
        // SAFETY: `IoBuf` の契約で、`read_ptr` は初期化済みの `bytes_init` バイトを指す。`buf` はこの後で動かすまで借りたまま
        let all = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };
        let plain = &all[at..];
        let accepted = match conn {
            Some(conn) => match conn.writer().write(plain) {
                Ok(0) if !plain.is_empty() => Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "rustls writer accepted 0 bytes",
                )),
                res => res,
            },
            None => Err(io::Error::other("No TLS connection")),
        };
        Self {
            buf: Some(buf),
            accepted,
            waiting: false,
            #[cfg(veil_rt_uring)]
            yielded: false,
            writable: crate::runtime::tcp::wait_writable_fd(fd),
        }
    }

    /// 直前の [`Self::poll`] の `Pending` は、続けて書いた量での譲りか（偽なら、送信バッファの空き待ち）。譲りの時は書き込みを
    /// 試していないので `waiting` は偽、`yielded` が前の譲りから残っている poll は書き込みを試すので、`Pending` なら `waiting` が真
    #[cfg(all(veil_rt_uring, feature = "http2"))]
    pub(crate) fn pending_is_yield(&self) -> bool {
        self.yielded && !self.waiting
    }

    /// 送信待ちの暗号文を書き切るまで進める。`Ready` の後は poll しない
    pub(crate) fn poll<D>(
        &mut self,
        fd: RawFd,
        conn: Option<&mut rustls::ConnectionCommon<D>>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<(io::Result<usize>, T)> {
        use std::future::Future;
        use std::task::Poll;
        if let (Ok(_), Some(conn)) = (&self.accepted, conn) {
            // 待つ間の読み取り（`answer_records_now`）が先に書き切ることもあるので、待ちより先に残りを見る
            while conn.wants_write() {
                if self.waiting {
                    match std::pin::Pin::new(&mut self.writable).poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(())) => {
                            self.waiting = false;
                            #[cfg(veil_rt_uring)]
                            crate::runtime::executor::raw_io_waited();
                        }
                        // SQE が取れなかっただけ（B-24）。誤りで返すと、暗号化済みの平文をもう一度書かせてしまう
                        Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(e)) => {
                            self.accepted = Err(e);
                            break;
                        }
                    }
                }
                // B-816: [`flush_tls_writev`] と同じく、`writev(2)` 1 回ごとに数える。使い切った時は自分を起こし済みで、
                // 残りは rustls に在るので次の poll が続きから書く
                #[cfg(veil_rt_reactor)]
                if !crate::runtime::executor::coop_proceed(cx) {
                    return Poll::Pending;
                }
                #[cfg(veil_rt_uring)]
                if !crate::runtime::executor::raw_io_proceed(&mut self.yielded, cx) {
                    return Poll::Pending;
                }
                match conn.write_tls(&mut FdVectoredWriter::new(fd)) {
                    Ok(0) => break,
                    #[cfg(veil_rt_uring)]
                    Ok(n) => crate::runtime::executor::raw_io_done(n),
                    #[cfg(veil_rt_reactor)]
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.waiting = true,
                    Err(e) => {
                        self.accepted = Err(e);
                        break;
                    }
                }
            }
        }
        Poll::Ready((
            std::mem::replace(&mut self.accepted, Ok(0)),
            self.buf
                .take()
                .expect("ClientTlsWrite polled after completion"),
        ))
    }
}

#[cfg(feature = "l4-proxy")]
impl ClientTlsWrite {
    /// close_notify を送信待ちに積む（平文は無い。積み済みなら、残りの暗号文を書き切るだけ）
    pub(crate) fn close_notify<D>(
        fd: RawFd,
        conn: Option<&mut rustls::ConnectionCommon<D>>,
    ) -> Self {
        if let Some(conn) = conn {
            conn.send_close_notify();
        }
        Self {
            buf: Some(Vec::new()),
            accepted: Ok(0),
            waiting: false,
            #[cfg(veil_rt_uring)]
            yielded: false,
            writable: crate::runtime::tcp::wait_writable_fd(fd),
        }
    }
}

// ====================
// close_notify（B-401）
// ====================
//
// RFC 8446 §6.1: 誤りのアラートを送っていない限り、書き込み側を閉じる前に close_notify を送る。送らずに閉じると、
// EOF まで読む OpenSSL 3 のクライアントは切り詰めの攻撃と見分けられないので、その接続のセッションを捨てる（次の接続が
// 完全なハンドシェイクになる）。veil は TLS の接続を close_notify 無しで閉じていたので、`Connection: close` の応答を
// EOF まで読むクライアントが毎回完全なハンドシェイクをしていた。

/// 閉じる直前の送出に使う、待たない `io::Write`。`MSG_DONTWAIT` で送信バッファが一杯なら `WouldBlock` を返し
/// （io_uring の CONNECT で作ったソケットはノンブロッキングとは限らない）、`MSG_NOSIGNAL` で相手が先に閉じていても
/// SIGPIPE を上げない（veil は SIGPIPE を無視しないプロセスにライブラリとして組み込まれることがある）。
///
/// macOS・NetBSD の送信は `MSG_DONTWAIT` を見ない（ブロッキングのソケットでは空きを待つ。`O_NONBLOCK` だけを見る。NetBSD 10.1
/// は AF_UNIX・TCP とも。B-635）。reactor の OS でここへ来るソケットは全部ノンブロッキングなので待たない: 受理は
/// `accept4(SOCK_NONBLOCK)`（macOS は `accept` + `fcntl`）、接続（TCP・UDS）は `create_nonblocking_socket`、FreeBSD の
/// 接続ブローカーが渡すソケットは `SOCK_NONBLOCK` で作ったもの（`runtime::reactor::tcp::unix`・`connect_broker`）。
/// `TcpStream::from_raw_fd` も非ブロッキングの fd を求める。ブロッキングのソケットを reactor の `TcpStream` にしない
/// （書き込みごとに `fcntl` で切り替えない）。
#[cfg(unix)]
struct NoWaitWriter {
    fd: RawFd,
}

#[cfg(unix)]
impl Write for NoWaitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(buf)])
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        if bufs.is_empty() {
            return Ok(0);
        }
        // macOS には `MSG_NOSIGNAL` が無い（reactor の TcpStream と同じく、ソケットの `SO_NOSIGPIPE` で抑える）
        #[cfg(target_os = "macos")]
        const FLAGS: libc::c_int = libc::MSG_DONTWAIT;
        #[cfg(not(target_os = "macos"))]
        const FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        // SAFETY: msghdr はゼロ初期化が正しい初期値。`IoSlice` は unix で `iovec` と同じレイアウト
        // （`FdVectoredWriter::write_vectored` と同じ）で、指す先は呼び出しの間だけ生きる `bufs`。
        // 本数は `MAX_IOVEC` でクランプし、`bufs` の要素数を超えない。sendmsg は iovec を読むだけ
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = bufs.as_ptr() as *mut libc::iovec;
        msg.msg_iovlen = bufs.len().min(MAX_IOVEC) as _;
        let ret = unsafe { libc::sendmsg(self.fd, &msg, FLAGS) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ret as usize)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
#[inline]
fn no_wait_writer(fd: RawFd) -> NoWaitWriter {
    NoWaitWriter { fd }
}

/// Windows のソケットはノンブロッキング（WSAPoll の reactor）で、SIGPIPE も無い。
#[cfg(windows)]
#[inline]
fn no_wait_writer(fd: RawFd) -> FdVectoredWriter {
    FdVectoredWriter::new(fd)
}

/// rustls の送信待ちの暗号文を、待たずに書けるだけ書く。
pub(crate) fn write_tls_now(fd: RawFd, conn: &mut impl TlsWriteSink) -> io::Result<()> {
    while conn.sink_wants_write() {
        let mut w = no_wait_writer(fd);
        if conn.sink_write_tls(&mut w)? == 0 {
            break;
        }
    }
    Ok(())
}

/// B-769: 平文の出ないレコードを取り込んだ後、rustls が返したいもの（KeyUpdate への返事・TLS 1.2 の再ハンドシェイクの断り）を、
/// 待たずに書けるだけ書く。rustls は KeyUpdate への返事を次の書き込みの前まで手元に持つ（RFC 8446 §4.6.3 はそれでよい）ので、
/// 空の書き込みで送信待ちへ移す（レコードは増えない）。書き切れない分は rustls に残り、次の書き込みが先に送る。失敗しても
/// ここでは何もしない（閉じた接続は次の読み取りが見つける）。
///
/// 送信待ちが残っている間は、次の返事を移さない。rustls が手元に持つ返事は 1 つだけで、その間の KeyUpdate には返事を増やさない
/// （まとめて 1 つで答えてよい）。移し続けると、読まない相手が KeyUpdate を送るだけで送信待ちが上限なく伸びる（rustls の上限は
/// 平文の書き込みにしか掛からない）
pub(crate) fn answer_records_now<D>(fd: RawFd, conn: &mut rustls::ConnectionCommon<D>) {
    if !conn.wants_write() {
        let _ = conn.writer().write(&[]);
    }
    while conn.wants_write() {
        if !matches!(conn.write_tls(&mut no_wait_writer(fd)), Ok(n) if n > 0) {
            break;
        }
    }
}

/// 平文（kTLS の送信ではカーネルが暗号化する）を待たずに書けるだけ書く。`Drop` で閉じる直前に、溜めた応答
/// （F-322）を送る保険。送信バッファが一杯・相手が閉じた等で送れなければ諦める
pub(crate) fn write_now(fd: RawFd, mut data: &[u8]) {
    let mut w = no_wait_writer(fd);
    while !data.is_empty() {
        match w.write(data) {
            Ok(0) | Err(_) => return,
            Ok(n) => data = &data[n..],
        }
    }
}

/// close_notify を積んで、待たずに送る。`Drop` で閉じる直前に呼ぶ（待てない）。送信バッファが一杯・相手が閉じた等で
/// 送れなければ諦める（接続を閉じることに変わりは無い）。接続ごとに 1 回の `sendmsg(2)`。
pub(crate) fn send_close_notify_now(fd: RawFd, conn: &mut impl TlsWriteSink) {
    conn.sink_send_close_notify();
    let _ = write_tls_now(fd, conn);
}

/// close_notify を積んで送る。送信バッファが空くのを `wait` まで待つ（`AsyncWriteRent::shutdown` から呼ぶ）。
pub(crate) async fn send_close_notify(
    stream: &TcpStream,
    conn: &mut impl TlsWriteSink,
    wait: std::time::Duration,
) {
    conn.sink_send_close_notify();
    let fd = stream.as_raw_fd();
    let _ = crate::runtime::time::timeout(wait, async {
        loop {
            match write_tls_now(fd, conn) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if stream.writable().await.is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    })
    .await;
}

/// `AsyncWriteRent::shutdown` で close_notify の送出を待つ上限（相手が読まずに送信バッファが空かない接続で
/// 閉じる処理を止めない。HTTP/2 の GOAWAY の後の読み捨ての上限と同じ）。
pub(crate) const CLOSE_NOTIFY_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

// ====================
// テスト
// ====================

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::io::RawFd as StdRawFd;

    /// テスト用の `socketpair(AF_UNIX, SOCK_STREAM)` ペアを作る。戻り値は
    /// `(送信側 fd, 受信側 fd)`。呼び出し側で `close` する。
    fn make_socketpair() -> (StdRawFd, StdRawFd) {
        let mut fds = [0i32; 2];
        let ret =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(ret, 0, "socketpair failed: {}", io::Error::last_os_error());
        (fds[0], fds[1])
    }

    fn set_nonblocking(fd: StdRawFd) {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        assert!(flags >= 0);
        let ret = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(ret, 0);
    }

    fn set_sndbuf(fd: StdRawFd, size: i32) {
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &size as *const i32 as *const libc::c_void,
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        assert_eq!(ret, 0, "setsockopt(SO_SNDBUF) failed");
    }

    fn read_all_available(fd: StdRawFd, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chunk = vec![0u8; 65536];
        loop {
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n as usize]);
            if out.len() >= max {
                break;
            }
        }
        out
    }

    fn close_fd(fd: StdRawFd) {
        unsafe {
            libc::close(fd);
        }
    }

    #[test]
    fn write_vectored_matches_contiguous_write() {
        let (tx, rx) = make_socketpair();

        let part_a = b"hello, ".to_vec();
        let part_b = b"tls writev".to_vec();
        let part_c = b"! zero-copy".to_vec();
        let expected = [part_a.as_slice(), part_b.as_slice(), part_c.as_slice()].concat();

        let mut writer = FdVectoredWriter::new(tx);
        let iov = [
            IoSlice::new(&part_a),
            IoSlice::new(&part_b),
            IoSlice::new(&part_c),
        ];
        let n = writer.write_vectored(&iov).expect("write_vectored failed");
        assert_eq!(n, expected.len());

        let received = read_all_available(rx, expected.len());
        assert_eq!(received, expected);

        close_fd(tx);
        close_fd(rx);
    }

    #[test]
    fn write_vectored_partial_write_reports_actual_count() {
        let (tx, rx) = make_socketpair();
        set_nonblocking(tx);
        // 送信バッファを小さく絞る（カーネルは指定値の概ね倍程度に丸めることが多いが、
        // いずれにせよ「大きな入力に対して有限」であればテストは成立する）。
        set_sndbuf(tx, 4096);

        // 合計 512KB 分の IoSlice を積み、送信バッファを確実に超えさせる。
        let chunk = vec![0xABu8; 4096];
        let iov: Vec<IoSlice<'_>> = (0..128).map(|_| IoSlice::new(&chunk)).collect();
        let total: usize = iov.iter().map(|s| s.len()).sum();

        let mut writer = FdVectoredWriter::new(tx);
        let n = writer.write_vectored(&iov).expect("write_vectored failed");

        assert!(n > 0, "expected some bytes written");
        assert!(n < total, "expected a partial write, got {n} of {total}");

        let received = read_all_available(rx, n);
        assert_eq!(received.len(), n);

        close_fd(tx);
        close_fd(rx);
    }

    #[test]
    fn write_vectored_would_block_when_full() {
        let (tx, rx) = make_socketpair();
        set_nonblocking(tx);
        set_sndbuf(tx, 4096);

        let mut writer = FdVectoredWriter::new(tx);
        let chunk = vec![0xCDu8; 4096];

        // 送信バッファ + 受信バッファが埋まるまで書き込み続ける。
        let mut filled = false;
        for _ in 0..64 {
            let iov = [IoSlice::new(&chunk)];
            match writer.write_vectored(&iov) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    filled = true;
                    break;
                }
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(filled, "expected WouldBlock after filling send buffer");

        close_fd(tx);
        close_fd(rx);
    }

    #[test]
    fn write_vectored_empty_is_zero() {
        let (tx, rx) = make_socketpair();
        let mut writer = FdVectoredWriter::new(tx);
        let n = writer.write_vectored(&[]).expect("write_vectored failed");
        assert_eq!(n, 0);
        close_fd(tx);
        close_fd(rx);
    }

    #[test]
    fn iov_max_clamp() {
        let (tx, rx) = make_socketpair();
        set_nonblocking(tx);

        // MAX_IOVEC を上回る本数の 1 バイト IoSlice を渡してもエラーにならず、
        // クランプされた本数ぶんが送られること（エラー無しであれば十分）。
        let bytes = vec![0x41u8; MAX_IOVEC + 100];
        let iov: Vec<IoSlice<'_>> = bytes
            .iter()
            .map(std::slice::from_ref)
            .map(IoSlice::new)
            .collect();

        let mut writer = FdVectoredWriter::new(tx);
        let n = writer.write_vectored(&iov).expect("write_vectored failed");
        assert!(n > 0);
        assert!(n <= MAX_IOVEC);

        let received = read_all_available(rx, n);
        assert_eq!(received.len(), n);

        close_fd(tx);
        close_fd(rx);
    }
}

/// rustls の送信平文バッファへ `a` と `b` を続けて積み、受理したバイト数を返す（`write_all_vectored` の下請け。F-330）。
///
/// 2 つを 1 回の `write_vectored` で渡す。rustls は続いた平文として TLS の記録に分けるので、ヘッダと 16 KiB までの本文は
/// 1 つの記録になる（別々に `write` すると記録が 2 つになり、記録ごとの暗号化と送るバイトが増える。こちらで 1 つのバッファへ
/// 写してまとめるより安い）。片方が空なら `write`（rustls は要素が 2 つ以上の `write_vectored` で要素の表を確保する）。
/// 送信のバッファの上限で一部だけ受理したら、受理した分を [`advance_pair`] で外して呼び直す
pub(crate) fn write_plaintext_pair(
    conn: &mut rustls::ServerConnection,
    a: &[u8],
    b: &[u8],
) -> io::Result<usize> {
    let mut wr = conn.writer();
    if b.is_empty() {
        wr.write(a)
    } else if a.is_empty() {
        wr.write(b)
    } else {
        wr.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])
    }
}

/// `batch` の区切りを 1 つの平文の列として rustls へ渡し、全部の暗号文を書き切る（B-1363。F-330 と同じく、区切りを 1 つの
/// TLS の記録にまとめる）。rustls の送信の上限（既定 64 KiB）に当たった分は、書き出してから続ける
#[cfg(feature = "http2")]
pub(crate) async fn push_plaintext_batch(
    stream: &TcpStream,
    conn: &mut rustls::ServerConnection,
    batch: &WriteBatch,
) -> io::Result<()> {
    let total = batch.total();
    let mut sent = 0;
    while sent < total {
        let accepted = write_plaintext_batch(conn, batch, sent)?;
        if accepted == 0 {
            // 送信の列が上限に達している。書き出して空けてから続ける（書き出す物が無いのに 0 なら進めないのでエラー）
            if !conn.wants_write() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "rustls writer accepted 0 bytes",
                ));
            }
        }
        sent += accepted;
        flush_tls_writev(stream, conn).await?;
    }
    Ok(())
}

/// `batch` の `skip` バイトより後ろを、rustls が受け取れる分だけ送信の列へ積む（`IoSlice` を await をまたいで持たないために
/// 分けている）
#[cfg(feature = "http2")]
fn write_plaintext_batch(
    conn: &mut rustls::ServerConnection,
    batch: &WriteBatch,
    skip: usize,
) -> io::Result<usize> {
    let mut slices = [IoSlice::new(&[]); BATCH_IOV];
    let mut count = 0;
    for (slot, part) in slices.iter_mut().zip(batch.slices_from(skip)) {
        *slot = IoSlice::new(part);
        count += 1;
    }
    conn.writer().write_vectored(&slices[..count])
}

/// [`write_plaintext_pair`] が受理した `n` バイトを `a`・`b` の先頭から外す
pub(crate) fn advance_pair(a: &mut &[u8], b: &mut &[u8], n: usize) {
    let from_a = n.min(a.len());
    *a = &a[from_a..];
    *b = &b[(n - from_a).min(b.len())..];
}

/// 受信した暗号文 `data` を**全量** rustls へ投入し、レコードを処理する（B-90）。
///
/// rustls の `read_tls` は 1 回の呼び出しで最大 4KB（deframer の `READ_SIZE`）しか
/// 取り込まない。`conn.read_tls(&mut &buf[..n])` を 1 回だけ呼んで戻り値を捨てると、
/// `n` が 4KB を超えたときに**残りの暗号文が黙って失われ**、以降のレコード境界がずれて
/// 相手側は `cannot decrypt peer's message` になる。ハンドシェイクでは、クライアントの
/// Finished と直後のアプリケーションデータ（リクエストヘッダ + ボディ先頭）が 1 回の
/// read に入ると発生する（FreeBSD の E2E で HTTP/3 → TLS バックエンドの 1.5MB アップロードが
/// 毎回失敗していた B-68 の真因）。
///
/// ハンドシェイク中・直後の 1 回分（最大 16KB の暗号文）は受信平文上限（16KB）を超えないため、
/// ここでは平文の排出は行わない（排出が必要なデータ転送経路は各ストリームの read が担う）。
pub(crate) fn read_tls_all<D>(
    conn: &mut rustls::ConnectionCommon<D>,
    data: &[u8],
) -> io::Result<()> {
    let mut consumed = 0;
    while consumed < data.len() {
        let n = conn.read_tls(&mut &data[consumed..])?;
        if n == 0 {
            // close_notify 受信後は rustls がこれ以上読まない（以降のバイトは無意味）。
            break;
        }
        consumed += n;
        conn.process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod read_tls_all_tests {
    use super::read_tls_all;
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;

    /// サーバが Finished 待ちになるところまでメモリ上でハンドシェイクを進める。
    pub(super) fn pair_until_client_finished(
    ) -> (rustls::ClientConnection, rustls::ServerConnection) {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        let cert_der = ck.cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
        );
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(
            Arc::new(client_cfg),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut server = rustls::ServerConnection::new(Arc::new(server_cfg)).unwrap();
        // ClientHello → サーバの応答フライト → クライアントがハンドシェイク完了（Finished は未送出）。
        let mut buf = Vec::new();
        client.write_tls(&mut buf).unwrap();
        read_tls_all(&mut server, &buf).unwrap();
        let mut buf = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut buf).unwrap();
        }
        read_tls_all(&mut client, &buf).unwrap();
        assert!(!client.is_handshaking());
        assert!(
            server.is_handshaking(),
            "server must still wait for client Finished"
        );
        (client, server)
    }

    /// クライアントの Finished と 4KB を超えるアプリケーションデータが 1 回の read に
    /// 入っても、全量がサーバへ届くこと（B-90。単発の `read_tls` だと 4KB 以降が失われる）。
    #[test]
    fn finished_and_app_data_in_one_read_are_fully_consumed() {
        let (mut client, mut server) = pair_until_client_finished();
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        client.writer().write_all(&payload).unwrap();
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        assert!(
            wire.len() > 4096,
            "the flight must exceed rustls' 4KB read size"
        );

        read_tls_all(&mut server, &wire).unwrap();
        assert!(!server.is_handshaking());
        let mut got = Vec::new();
        let _ = server.reader().read_to_end(&mut got);
        assert_eq!(got, payload);
    }

    /// 対照: 単発の `read_tls` は 4KB しか取り込まない（本ヘルパーが必要な理由の固定）。
    #[test]
    fn single_read_tls_consumes_at_most_4k() {
        let (mut client, mut server) = pair_until_client_finished();
        client.writer().write_all(&[7u8; 10_000]).unwrap();
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let n = server.read_tls(&mut &wire[..]).unwrap();
        assert!(
            n < wire.len(),
            "rustls read_tls consumed {} of {}",
            n,
            wire.len()
        );
    }
}

#[cfg(test)]
mod plaintext_pair_tests {
    use super::read_tls_all_tests::pair_until_client_finished;
    use super::{advance_pair, read_tls_all, write_plaintext_pair};
    use std::io::{Read as _, Write as _};

    /// ハンドシェイクを終わらせ、サーバの送る残り（TLS 1.3 のチケット）もクライアントへ渡す
    fn established() -> (rustls::ClientConnection, rustls::ServerConnection) {
        let (mut client, mut server) = pair_until_client_finished();
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        read_tls_all(&mut server, &wire).unwrap();
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        read_tls_all(&mut client, &wire).unwrap();
        (client, server)
    }

    /// サーバの送る暗号文をクライアントへ渡し、アプリケーションデータの記録の数と届いた平文を返す
    fn deliver(
        server: &mut rustls::ServerConnection,
        client: &mut rustls::ClientConnection,
        got: &mut Vec<u8>,
    ) -> usize {
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let (mut records, mut at) = (0, 0);
        while at + 5 <= wire.len() {
            records += usize::from(wire[at] == 23);
            let end = at + 5 + usize::from(u16::from_be_bytes([wire[at + 3], wire[at + 4]]));
            // 受信の平文の上限（16 KiB）を超えないよう、記録ごとに渡して平文を取り出す（B-86）
            read_tls_all(client, &wire[at..end]).unwrap();
            let _ = client.reader().read_to_end(got);
            at = end;
        }
        assert_eq!(at, wire.len());
        records
    }

    const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 8000\r\n\r\n";

    /// ヘッダと本文を 1 回で積むと 1 つの記録になる（別々に積むと 2 つ）。届く平文は同じ
    #[test]
    fn a_pair_is_one_record() {
        let body = vec![b'x'; 8000];
        let want = [HEAD, &body[..]].concat();
        let (mut client, mut server) = established();
        let n = write_plaintext_pair(&mut server, HEAD, &body).unwrap();
        assert_eq!(n, want.len());
        let mut got = Vec::new();
        assert_eq!(deliver(&mut server, &mut client, &mut got), 1);
        assert_eq!(got, want);

        let (mut client, mut server) = established();
        server.writer().write_all(HEAD).unwrap();
        server.writer().write_all(&body).unwrap();
        let mut got = Vec::new();
        assert_eq!(deliver(&mut server, &mut client, &mut got), 2);
        assert_eq!(got, want);

        // 片方が空
        for (a, b) in [(HEAD, &b""[..]), (&b""[..], HEAD)] {
            let (mut client, mut server) = established();
            assert_eq!(write_plaintext_pair(&mut server, a, b).unwrap(), HEAD.len());
            let mut got = Vec::new();
            assert_eq!(deliver(&mut server, &mut client, &mut got), 1);
            assert_eq!(got, HEAD);
        }
    }

    /// 受理した長さの分だけ先頭から外す（`a` を使い切るまで `b` は減らない。どの境目でも）
    #[test]
    fn advance_pair_handles_every_boundary() {
        let (a0, b0): (&[u8], &[u8]) = (b"abc", b"defg");
        for n in 0..=9 {
            let (mut a, mut b) = (a0, b0);
            advance_pair(&mut a, &mut b, n);
            let want: (&[u8], &[u8]) = if n <= a0.len() {
                (&a0[n..], b0)
            } else {
                (b"", &b0[(n - a0.len()).min(b0.len())..])
            };
            assert_eq!((a, b), want, "n={n}");
        }
        for (a0, b0, n) in [(&b""[..], &b"xy"[..], 1), (b"xy", b"", 5), (b"", b"", 0)] {
            let (mut a, mut b) = (a0, b0);
            advance_pair(&mut a, &mut b, n);
            assert_eq!(
                [a, b].concat(),
                [a0, b0].concat()[n.min(a0.len() + b0.len())..]
            );
        }
    }

    /// 両方が空なら何も積まない
    #[test]
    fn an_empty_pair_writes_nothing() {
        let (mut client, mut server) = established();
        assert_eq!(write_plaintext_pair(&mut server, b"", b"").unwrap(), 0);
        let mut got = Vec::new();
        assert_eq!(deliver(&mut server, &mut client, &mut got), 0);
        assert!(got.is_empty());
    }

    /// 16 KiB を超える組は記録の上限でだけ分かれる（要素の境目では分けない。別々に積むと 1 つ多い）
    #[test]
    fn a_pair_larger_than_a_record_is_split_by_size_only() {
        let body = vec![b'z'; 20_000];
        let want = [HEAD, &body[..]].concat();
        let (mut client, mut server) = established();
        assert_eq!(
            write_plaintext_pair(&mut server, HEAD, &body).unwrap(),
            want.len()
        );
        let mut got = Vec::new();
        assert_eq!(deliver(&mut server, &mut client, &mut got), 2);
        assert_eq!(got, want);

        let (mut client, mut server) = established();
        server.writer().write_all(HEAD).unwrap();
        server.writer().write_all(&body).unwrap();
        let mut got = Vec::new();
        assert_eq!(deliver(&mut server, &mut client, &mut got), 3);
        assert_eq!(got, want);
    }

    /// 送信のバッファが一杯なら何も受理せず（`push_plaintext_pair_server` は吐き出してから積み直す）、吐き出した後は
    /// 続きから受理する
    #[test]
    fn a_full_buffer_accepts_nothing_until_flushed() {
        let body = vec![b'y'; 30_000];
        let want = [HEAD, &body[..]].concat();
        let (mut client, mut server) = established();
        server.set_buffer_limit(Some(4096));
        let (mut a, mut b) = (HEAD, &body[..]);
        let n = write_plaintext_pair(&mut server, a, b).unwrap();
        assert!(n > 0 && n < want.len(), "{n}");
        advance_pair(&mut a, &mut b, n);
        assert_eq!(write_plaintext_pair(&mut server, a, b).unwrap(), 0);
        let mut got = Vec::new();
        deliver(&mut server, &mut client, &mut got);
        while !a.is_empty() || !b.is_empty() {
            let n = write_plaintext_pair(&mut server, a, b).unwrap();
            assert!(n > 0);
            advance_pair(&mut a, &mut b, n);
            deliver(&mut server, &mut client, &mut got);
        }
        assert_eq!(got, want);
    }

    /// 送信のバッファの上限で一部だけ受理されても、受理した分を外して積み直せば全部が順に届く（`write_all_vectored` の
    /// ループと同じ）
    #[test]
    fn partial_acceptance_resumes_where_it_stopped() {
        let body: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let want = [HEAD, &body[..]].concat();
        for limit in [10, HEAD.len(), HEAD.len() + 1, 4096, 20_000] {
            let (mut client, mut server) = established();
            server.set_buffer_limit(Some(limit));
            let (mut a, mut b) = (HEAD, &body[..]);
            let mut got = Vec::new();
            while !a.is_empty() || !b.is_empty() {
                let n = write_plaintext_pair(&mut server, a, b).unwrap();
                assert!(n > 0, "limit {limit}");
                advance_pair(&mut a, &mut b, n);
                deliver(&mut server, &mut client, &mut got);
            }
            assert_eq!(got, want, "limit {limit}");
        }
    }
}

#[cfg(all(test, unix))]
mod close_notify_tests {
    use super::answer_records_now;
    use super::read_tls_all;
    use super::read_tls_all_tests::pair_until_client_finished;
    use super::send_close_notify_now;
    use std::io::{self, Read as _, Write as _};

    /// メモリ上でハンドシェイクを終わらせる（クライアントの Finished をサーバへ、サーバの残り（TLS 1.3 のチケット）を
    /// クライアントへ渡す）。
    fn established_pair() -> (rustls::ClientConnection, rustls::ServerConnection) {
        let (mut client, mut server) = pair_until_client_finished();
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        read_tls_all(&mut server, &wire).unwrap();
        assert!(!server.is_handshaking());
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        read_tls_all(&mut client, &wire).unwrap();
        (client, server)
    }

    fn socketpair(nonblocking_rx: bool) -> (i32, i32) {
        let mut fds = [0i32; 2];
        let ret =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(ret, 0, "socketpair failed: {}", io::Error::last_os_error());
        if nonblocking_rx {
            let flags = unsafe { libc::fcntl(fds[1], libc::F_GETFL, 0) };
            assert_eq!(
                unsafe { libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
        }
        (fds[0], fds[1])
    }

    fn read_available(fd: i32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n <= 0 {
                return out;
            }
            out.extend_from_slice(&chunk[..n as usize]);
        }
    }

    /// B-769: 読まない相手が KeyUpdate（と、rustls の回数の制限を戻す平文）を送り続けても、送信待ちの返事は溜まらない。
    /// 相手が読み始めたら、残りの返事と平文が順に届いて復号できる
    #[test]
    fn unread_key_update_answers_do_not_pile_up() {
        const ROUNDS: usize = 300;
        let (mut client, mut server) = established_pair();
        let (tx, rx) = socketpair(true);
        // SAFETY: tx は上で作った有効なソケット。フラグを読んで O_NONBLOCK を足すだけ
        unsafe {
            let flags = libc::fcntl(tx, libc::F_GETFL, 0);
            assert_eq!(libc::fcntl(tx, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }
        // 送信のバッファを一杯にする（相手は読まない）。最後は 1 バイトずつ詰める（BSD は大きな書き込みを、空きが少し残って
        // いても断る。残すと返事が何十個も入る）
        let junk = [0u8; 4096];
        let mut filled = 0;
        for len in [junk.len(), 1] {
            loop {
                // SAFETY: junk は len バイト以上読める。tx は有効なソケット
                let n = unsafe { libc::write(tx, junk.as_ptr().cast(), len) };
                if n < 0 {
                    assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
                    break;
                }
                filled += n as usize;
            }
        }
        let feed = |client: &mut rustls::ClientConnection,
                    server: &mut rustls::ServerConnection| {
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            read_tls_all(server, &wire).unwrap();
        };
        let mut most = 0;
        let mut byte = [0u8; 4];
        for _ in 0..ROUNDS {
            client.refresh_traffic_keys().unwrap();
            feed(&mut client, &mut server);
            answer_records_now(tx, &mut server);
            most = most.max(server.process_new_packets().unwrap().tls_bytes_to_write());
            client.writer().write_all(b"x").unwrap();
            feed(&mut client, &mut server);
            assert_eq!(server.reader().read(&mut byte).unwrap(), 1);
        }
        // 返事 1 つは 30 バイトほど
        assert!(
            most < 256,
            "{most} bytes of answers are waiting to be written after {ROUNDS} key updates"
        );
        // 相手が読み始める
        let mut wire = read_available(rx);
        answer_records_now(tx, &mut server);
        server.writer().write_all(b"done").unwrap();
        super::write_tls_now(tx, &mut server).unwrap();
        assert!(!server.wants_write());
        wire.extend_from_slice(&read_available(rx));
        read_tls_all(&mut client, &wire[filled..]).unwrap();
        assert_eq!(client.reader().read(&mut byte).unwrap(), 4);
        assert_eq!(&byte, b"done");
        // SAFETY: 上で作った 2 つの fd を 1 度ずつ閉じる
        unsafe {
            libc::close(tx);
            libc::close(rx);
        }
    }

    /// 閉じる直前に送った close_notify を相手が「正しく閉じた」と読める。2 回呼んでも 2 つ目は送らない（B-401）。
    #[test]
    fn close_notify_reaches_the_peer_once() {
        let (mut client, mut server) = established_pair();
        let (tx, rx) = socketpair(true);
        send_close_notify_now(tx, &mut server);
        let wire = read_available(rx);
        assert!(!wire.is_empty(), "no close_notify was written");
        read_tls_all(&mut client, &wire).unwrap();
        let state = client.process_new_packets().unwrap();
        assert!(state.peer_has_closed(), "the peer did not see close_notify");

        send_close_notify_now(tx, &mut server);
        assert!(read_available(rx).is_empty(), "close_notify was sent twice");
        unsafe {
            libc::close(tx);
            libc::close(rx);
        }
    }

    /// 送信バッファが一杯でも待たない（`Drop` から呼ぶ。ブロッキングのソケットでも返る。B-401）。
    #[test]
    fn close_notify_does_not_wait_for_a_full_socket() {
        use std::time::{Duration, Instant};
        let (_client, mut server) = established_pair();
        // tx はブロッキングのまま（io_uring の CONNECT で作ったソケットはノンブロッキングとは限らない。Linux は MSG_DONTWAIT
        // で待たない）。macOS・NetBSD の送信は MSG_DONTWAIT を見ない（ブロッキングのソケットでは空きを待つ。O_NONBLOCK だけを
        // 見る）ので、veil のソケット（reactor が作るので常にノンブロッキング）と同じくノンブロッキングにする（B-635）
        let (tx, rx) = socketpair(false);
        #[cfg(any(target_os = "macos", target_os = "netbsd"))]
        unsafe {
            let flags = libc::fcntl(tx, libc::F_GETFL, 0);
            assert_eq!(libc::fcntl(tx, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }
        // どの待ちにも期限を付ける（B-635: MSG_DONTWAIT を見ない OS では下の詰め込みの送信が空きを待ち、試験ごと止まって
        // いた）。空きを待った送信は `SEND_TIMEOUT` で EAGAIN になって戻る。判定の期限（5 秒）より長くする
        const SEND_TIMEOUT: Duration = Duration::from_secs(10);
        let tv = libc::timeval {
            tv_sec: SEND_TIMEOUT.as_secs() as _,
            tv_usec: 0,
        };
        // SAFETY: tx は socketpair が返した有効なソケット。tv は timeval を指し長さはその大きさ
        let rc = unsafe {
            libc::setsockopt(
                tx,
                libc::SOL_SOCKET,
                libc::SO_SNDTIMEO,
                &tv as *const libc::timeval as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "SO_SNDTIMEO: {}", io::Error::last_os_error());
        let started = Instant::now();
        let fill = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::send(
                    tx,
                    fill.as_ptr() as *const libc::c_void,
                    fill.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
                break;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "send(MSG_DONTWAIT) waited for buffer space on a blocking socket ({:?}): \
             this OS ignores MSG_DONTWAIT there, so the socket must be O_NONBLOCK",
            started.elapsed()
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send_close_notify_now(tx, &mut server);
            done_tx.send(()).unwrap();
        });
        let result = done_rx.recv_timeout(Duration::from_secs(5));
        // 待ってしまった場合も試験を終わらせる（相手を閉じると書き込みは EPIPE で戻る。戻らなくても `SEND_TIMEOUT` で戻る）
        unsafe { libc::close(rx) };
        worker.join().unwrap();
        unsafe { libc::close(tx) };
        assert!(
            result.is_ok(),
            "send_close_notify_now blocked on a full socket"
        );
    }

    /// 相手が先に閉じていても返る（`MSG_NOSIGNAL`。誤りは捨てる）。
    #[test]
    fn close_notify_to_a_closed_peer_returns() {
        let (_client, mut server) = established_pair();
        let (tx, rx) = socketpair(false);
        unsafe { libc::close(rx) };
        send_close_notify_now(tx, &mut server);
        unsafe { libc::close(tx) };
    }
}

/// ユーザー空間 TLS の受信スクラッチ（暗号文 1 回分の生 read 先）のサイズ。
const RX_SCRATCH_SIZE: usize = 16 * 1024;

thread_local! {
    /// スレッドごとに 1 本だけ持つ受信スクラッチ。以前は `read()` の呼び出しごとに
    /// `vec![0u8; 16384]`（16KB の確保 + ゼロ埋め）していた（ホットパス規則違反）。
    /// 借用は「生 read → rustls へ投入」の同期区間だけで、`.await` を跨がないため
    /// 同じスレッドの他タスクと競合しない。
    static RX_SCRATCH: std::cell::RefCell<Box<[u8]>> =
        std::cell::RefCell::new(vec![0u8; RX_SCRATCH_SIZE].into_boxed_slice());
}

#[cfg(test)]
thread_local! {
    /// [`with_rx_scratch`] を呼んだ回数。待つ読みでは、生の `read(2)` の回数（B-880 の試験）
    pub(crate) static RX_SCRATCH_USES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 受信スクラッチを借りて `f` を実行する（同期区間専用。`f` の中で `.await` しないこと）。
#[inline]
pub(crate) fn with_rx_scratch<R>(f: impl FnOnce(&mut [u8]) -> R) -> R {
    #[cfg(test)]
    RX_SCRATCH_USES.with(|c| c.set(c.get() + 1));
    RX_SCRATCH.with(|s| f(&mut s.borrow_mut()))
}

/// [`with_rx_scratch`] の中で行う「生 read → rustls 投入」1 回分の結果。
pub(crate) enum RxFed {
    /// 暗号文を読んで rustls へ投入した（平文はループ先頭で取り出す）。
    Fed,
    /// 相手が切断した（EOF）。
    Eof,
    /// readable を待つ: 読めるデータが無い・平文の出ない読みが上限まで続いた・平文の出ない短い読みで受信の列を読み切った
    /// （io_uring の [`READ_WAIT`]）（B-880）。
    WouldBlock,
    /// 平文が出ず、続きが在り得る（スクラッチが満杯の読み）か、close_notify を受けた（[`READ_WAIT`]）。実行器へ 1 回譲ってから読む（B-880）。
    #[cfg(veil_rt_uring)]
    FullWithoutPlaintext,
}

/// B-908・B-937: io_uring で、生の `writev(2)` が続く間も完了を刈り取り、1 つのタスクが続けて書いた量で実行器へ戻る
#[cfg(all(test, veil_rt_uring))]
mod raw_io_tests {
    use super::*;
    use crate::pool::idle_tls_test_util as util;
    use crate::runtime::executor::{raw_io_done, raw_io_turn_over, RAW_RUN_MAX};
    use std::cell::Cell;
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    /// `cx` のタスクが、続けて書いてよい量を使い切ったことにする
    fn spend(cx: &Context<'_>) {
        let _ = raw_io_turn_over(cx);
        raw_io_done(RAW_RUN_MAX as usize);
    }

    /// [`spend`] を今のタスクで
    async fn spend_own() {
        std::future::poll_fn(|cx| {
            spend(cx);
            Poll::Ready(())
        })
        .await
    }

    /// 今のタスクとは別のタスク（起こされた回数を数える）。`Waker::noop()` のデータは null で、実行器の最初のタスク（番号 0・
    /// 世代 0）と重なるので使わない
    #[derive(Default)]
    struct Another(std::sync::atomic::AtomicU32);

    impl std::task::Wake for Another {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// 相手の側で、届いているだけの平文を取り出す
    fn received(client: &mut rustls::ClientConnection, mut sock: &UnixStream) -> Vec<u8> {
        sock.set_nonblocking(true).unwrap();
        let mut wire = Vec::new();
        let _ = sock.read_to_end(&mut wire);
        let mut got = Vec::new();
        let mut left = &wire[..];
        while !left.is_empty() {
            client.read_tls(&mut left).unwrap();
            client.process_new_packets().unwrap();
            let _ = client.reader().read_to_end(&mut got);
        }
        got
    }

    /// 自分が続けて書いた量を使い切っていれば、`flush_tls_writev` は書く前に譲り（隣のタスクが走る）、続きを書き切る。使い切って
    /// いなければ譲らない。ほかのタスクが書いた量では譲らない（B-937）
    #[test]
    fn b908_flush_yields_only_when_the_budget_is_spent() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Spent {
            None,
            ByAnother,
            Own,
        }
        for spent in [Spent::None, Spent::ByAnother, Spent::Own] {
            let (mut client, mut server, _) = util::handshake(0);
            let (ours, sock) = util::plain_pair();
            let ran = crate::runtime::block_on(async move {
                let ran = Rc::new(Cell::new(false));
                let neighbor = ran.clone();
                crate::runtime::spawn(async move { neighbor.set(true) });
                match spent {
                    Spent::None => {}
                    Spent::ByAnother => spend(&Context::from_waker(&Waker::from(
                        std::sync::Arc::new(Another::default()),
                    ))),
                    Spent::Own => spend_own().await,
                }
                server.writer().write_all(&[7; 20_000]).unwrap();
                flush_tls_writev(&ours, &mut server).await.unwrap();
                assert!(!server.wants_write());
                ran.get()
            });
            assert_eq!(ran, spent == Spent::Own, "the neighbor ran: {spent:?}");
            assert!(received(&mut client, &sock) == [7; 20_000]);
        }
    }

    /// `poll` で書く形も同じ: 書く前に 1 度だけ `Pending` を返し、譲っている間にほかのタスクが量を使い切っても次の poll で進む
    #[test]
    fn b908_poll_write_yields_once_and_then_goes_through() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (mut client, mut server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        crate::runtime::block_on(async move {
            let fd = ours.as_raw_fd();
            let another = std::sync::Arc::new(Another::default());
            let waker = Waker::from(another.clone());
            let mut cx = Context::from_waker(&waker);
            let mut write = ClientTlsWrite::begin(fd, Some(&mut *server), vec![7; 20_000], 0);
            spend(&cx);
            assert!(write.poll(fd, Some(&mut *server), &mut cx).is_pending());
            // 譲りは自分を起こす
            assert_eq!(another.0.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert!(received(&mut client, &sock).is_empty());
            spend_own().await;
            match write.poll(fd, Some(&mut *server), &mut cx) {
                Poll::Ready((res, _)) => assert_eq!(res.unwrap(), 20_000),
                Poll::Pending => panic!("the write did not go through after it had yielded"),
            }
            assert!(received(&mut client, &sock) == [7; 20_000]);
        });
    }

    /// `Pending` が譲りか空き待ちかを見分ける: 書く前の譲りは真、譲った後の書き込みが送信バッファで止まれば偽
    #[cfg(feature = "http2")]
    #[test]
    fn b908_a_pending_write_tells_a_yield_from_a_full_socket() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (_client, mut server, _) = util::handshake(0);
        // 相手は読まない
        let (ours, _sock) = util::plain_pair();
        crate::runtime::block_on(async move {
            let fd = ours.as_raw_fd();
            let mut cx = Context::from_waker(Waker::noop());
            let full = (0..1000).any(|_| {
                let mut write = ClientTlsWrite::begin(fd, Some(&mut *server), vec![7; 20_000], 0);
                spend(&cx);
                assert!(write.poll(fd, Some(&mut *server), &mut cx).is_pending());
                assert!(write.pending_is_yield());
                let pending = write.poll(fd, Some(&mut *server), &mut cx).is_pending();
                assert!(!pending || !write.pending_is_yield());
                pending
            });
            assert!(full, "the socket never filled up");
        });
    }

    /// B-937: 送信バッファの空きを待って戻った書き込みは、続けて書いた量を 0 から数える（待ちの前の量で譲らない）
    #[test]
    fn b937_a_write_that_waited_starts_a_new_run() {
        use std::future::Future as _;
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (mut client, mut server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let pending = crate::runtime::block_on(async move {
            for _ in 0..1000 {
                server.writer().write_all(&[7; 20_000]).unwrap();
                let mut flush = std::pin::pin!(flush_tls_writev(&ours, &mut server));
                if std::future::poll_fn(|cx| Poll::Ready(flush.as_mut().poll(cx).is_ready())).await
                {
                    continue;
                }
                // 相手が読まないので、空きを待っている
                spend_own().await;
                received(&mut client, &sock);
                let mut pending = 0;
                std::future::poll_fn(|cx| {
                    let polled = flush.as_mut().poll(cx);
                    pending += usize::from(polled.is_pending());
                    polled
                })
                .await
                .unwrap();
                return pending;
            }
            panic!("the socket never filled up");
        });
        // 空きの知らせが届く前の poll だけ
        assert!(pending <= 1, "pending {pending} times");
    }

    /// B-937: [`b937_a_write_that_waited_starts_a_new_run`] の、`poll` で書く形
    #[cfg(feature = "http2")]
    #[test]
    fn b937_a_polled_write_that_waited_starts_a_new_run() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (mut client, mut server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        crate::runtime::block_on(async move {
            let fd = ours.as_raw_fd();
            for _ in 0..1000 {
                let mut write = ClientTlsWrite::begin(fd, Some(&mut *server), vec![7; 20_000], 0);
                let first = std::future::poll_fn(|cx| {
                    Poll::Ready(write.poll(fd, Some(&mut *server), cx).is_ready())
                });
                if first.await {
                    continue;
                }
                assert!(!write.pending_is_yield());
                spend_own().await;
                received(&mut client, &sock);
                let (res, _) = std::future::poll_fn(|cx| {
                    let polled = write.poll(fd, Some(&mut *server), cx);
                    assert!(polled.is_ready() || !write.pending_is_yield());
                    polled
                })
                .await;
                assert_eq!(res.unwrap(), 20_000);
                return;
            }
            panic!("the socket never filled up");
        });
    }

    /// B-937: 1 つのタスクが 2 つの接続へ交互に書いても、続けて書いた量（合わせて約 2 MiB）で譲る
    #[test]
    fn b937_one_task_writing_to_two_sockets_yields() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let mut conns = [(); 2].map(|_| (util::handshake(0), util::plain_pair()));
        let writes = crate::runtime::block_on(async move {
            let ran = Rc::new(Cell::new(false));
            let neighbor = ran.clone();
            crate::runtime::spawn(async move { neighbor.set(true) });
            for i in 0..200 {
                let ((client, server, _), (ours, sock)) = &mut conns[i % 2];
                server.writer().write_all(&[7; 20_000]).unwrap();
                flush_tls_writev(ours, server).await.unwrap();
                assert!(received(client, sock) == [7; 20_000]);
                if ran.get() {
                    return i;
                }
            }
            panic!("the task never yielded");
        });
        // 2 MiB / (約 20 KB + 4 KiB) = 約 86
        assert!((75..95).contains(&writes), "yielded after {writes} writes");
    }
}
