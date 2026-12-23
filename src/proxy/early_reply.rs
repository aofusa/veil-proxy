//! 要求の本文を上流へ送っている間も、上流の早い応答と切断に気づく（B-911）
//!
//! 上流は本文の途中で応答（413・401 など）を返して、閉じるか、読むのをやめることがある。本文の書き込みの誤りだけを合図に
//! すると、書き込みが失敗しないまま（FIN で閉じた・別の機械・閉じずに読まない）クライアントが送るのを止めたときに、応答を
//! 読まずに本文の期限で切っていた。[`ReplyWatch`] は、上りが待つ間だけ上流の可読を見て、読めるようになったら届いたものを覗く:
//!
//! - 誤りの最終の応答（4xx・5xx・101 など）の始まり・EOF・誤り: 上りを止める。応答はソケット（か復号済みの平文）に残した
//!   ままなので、呼び出し側がいつもの応答の中継で読む
//! - 2xx・3xx の始まり: 上りを続け、もう見ない。見出しを先に返して本文を読み続ける上流への上りを切らず、接続も使い回せる。
//!   応答は残したままで、上りの後のいつもの応答の中継が読む
//! - 1xx（101 を除く）: 中継（`drain_interim_responses`・`h2_skip_interim_responses`）と同じく読み捨てて、上りを続ける
//! - 平文の出ない TLS のレコード（セッションチケットなど）: 取り込んで待ちへ戻る
//!
//! 速い上りに費用を載せないよう、epoll の外では、上りが初めて待ってから 1 秒（[`ReplyWatch::ARM_AFTER`]）たつまで可読の待ちを
//! 張らない（io_uring は `POLL_ADD` と応答の前の周回、kqueue・WSAPoll は `poll(2)` と登録が要る）。
//!
//! 応答の読み（RECV）そのものを早く出す形にしないのは、TLS の読みがセッションを借りたままになって書き込みと並べられず、
//! 応答の中継の全部の入口が、途中まで進んだ読みを受け取れなければならないため。

use super::*;
use std::future::Future;
use std::pin::pin;
#[cfg(not(veil_poller_epoll))]
use std::pin::Pin;
use std::task::{Context, Poll};

/// 1 回に覗く量。1xx の見出しより十分に大きければよい（最終の応答は先頭の 10 バイトで決まる）
const PEEK_SIZE: usize = 4096;
/// 1 つの要求で読み捨てる 1xx の合計の上限。超えたら見るのをやめ、残りは応答の中継の上限に任せる
const MAX_INTERIM_TOTAL: usize = 64 * 1024;

/// 届いているものの見立て
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    /// 応答はまだ始まっていない（1xx・制御のレコードは読み捨てた）
    Nothing,
    /// 誤りの最終の応答が始まった・上流が閉じた・読みの誤り
    Stop,
    /// 誤りでない最終の応答（2xx・3xx）が始まった。上りを続け、もう見ない
    Carry,
    /// 途中までの 1xx（か、1xx かまだ分からない）。読み捨てられず、残したまま待つと可読のまま回り続ける
    Unclear,
}

/// 応答のバイト列の先頭から、読み捨ててよい 1xx のバイト数と、その後ろの見立て
fn skim(data: &[u8]) -> (usize, Look) {
    const VERSION: &[u8] = b"HTTP/1.";
    let mut at = 0;
    loop {
        let rest = &data[at..];
        if rest.is_empty() {
            return (at, Look::Nothing);
        }
        let n = rest.len().min(VERSION.len());
        if rest[..n] != VERSION[..n] {
            return (at, Look::Stop);
        }
        // "HTTP/1.1 " の次がステータスの 1 桁目
        match rest.get(9) {
            None => return (at, Look::Unclear),
            Some(b'1') => {}
            Some(b'2' | b'3') => return (at, Look::Carry),
            Some(_) => return (at, Look::Stop),
        }
        match parse_http_response(rest) {
            Some(p) if p.status_code < 200 && p.status_code != 101 => at += p.header_len,
            Some(_) => return (at, Look::Stop),
            None if response_head_invalid(rest) => return (at, Look::Stop),
            None => return (at, Look::Unclear),
        }
    }
}

/// 1xx を捨てた後の見立て（捨てた分があれば、続きは次の可読で見る）
fn settle(dropped: usize, look: Look) -> Look {
    if dropped > 0 && look == Look::Unclear {
        Look::Nothing
    } else {
        look
    }
}

/// カーネルが平文を返すソケットを覗く。`failed` は、覗いた誤りの見立て（平文の接続では `Stop`）
fn look_socket(fd: RawFd, skipped: &mut usize, failed: impl FnOnce(io::Error) -> Look) -> Look {
    crate::tls_writev::with_rx_scratch(|buf| {
        let n = loop {
            match crate::pool::peek_now(fd, &mut buf[..PEEK_SIZE]) {
                Ok(0) => return Look::Stop,
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Look::Nothing,
                Err(e) => return failed(e),
            }
        };
        let (interim, look) = skim(&buf[..n]);
        *skipped += interim;
        let mut left = interim;
        while left > 0 {
            match crate::pool::recv_now(fd, &mut buf[..left]) {
                Ok(n) if n > 0 => left -= n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => return Look::Stop,
            }
        }
        settle(interim, look)
    })
}

/// HTTP/1.1 の上流の接続（[`ReplyWatch`] が見る）
pub(super) trait UpstreamSocket {
    /// ソケットを覗くだけで応答が見える（平文の接続）。偽なら [`look`](Self::look) に接続の `&mut` が要るので、書き込みの間は
    /// 見ない
    const PLAIN: bool;
    fn socket_fd(&self) -> RawFd;
    /// 可読になった接続に届いているものを、待たずに見る。読み捨てた 1xx の量を `skipped` に足す
    fn look(&mut self, skipped: &mut usize) -> Look;
}

impl UpstreamSocket for TcpStream {
    const PLAIN: bool = true;

    #[inline]
    fn socket_fd(&self) -> RawFd {
        self.as_raw_fd()
    }

    fn look(&mut self, skipped: &mut usize) -> Look {
        look_socket(self.as_raw_fd(), skipped, |_| Look::Stop)
    }
}

impl UpstreamSocket for ClientTls {
    const PLAIN: bool = false;

    #[inline]
    fn socket_fd(&self) -> RawFd {
        self.get_ref().as_raw_fd()
    }

    fn look(&mut self, skipped: &mut usize) -> Look {
        match self.unread_plaintext() {
            Ok(Some(data)) => {
                let (interim, look) = skim(data);
                *skipped += interim;
                data.drain(..interim);
                settle(interim, look)
            }
            // kTLS の受信: 制御のレコードで EIO になる（読み取りと同じ扱い）。close_notify は、それだけなら切断
            #[cfg(all(veil_ktls, target_os = "linux"))]
            Ok(None) => {
                let fd = self.get_ref().as_raw_fd();
                look_socket(fd, skipped, |e| {
                    let ticket = e.raw_os_error() == Some(libc::EIO)
                        && matches!(
                            crate::ktls::consume_control_record(fd, e),
                            Ok(crate::ktls::ControlRecord::Skipped)
                        );
                    if ticket {
                        Look::Nothing
                    } else {
                        Look::Stop
                    }
                })
            }
            // Linux のほかの kTLS は制御のレコードと本当の誤りを見分けられないので、誤りでは上りを止めない
            #[cfg(not(all(veil_ktls, target_os = "linux")))]
            Ok(None) => look_socket(self.get_ref().as_raw_fd(), skipped, |_| Look::Unclear),
            Err(_) => Look::Stop,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// まだ待っていない
    Idle,
    /// 待ち始めた。[`ReplyWatch::ARM_AFTER`] の間は、可読の待ちを張らない
    #[cfg(not(veil_poller_epoll))]
    Grace,
    /// 張ってある（このタスクが起きる）
    Armed,
    /// 可読になったが、まだ見ていない
    Ready,
    /// もう見ない
    Off,
}

/// 上りの間に上流の可読を見る。要求に 1 つ。確保はしない。
///
/// epoll では、上りが初めて待ったときに読みの登録だけをする（確認の `poll(2)` を打たない。登録は後の応答の読みが使う）。
/// ほかでは、初めて待ったときはタイマーの登録（ユーザー空間のヒープ）だけで、`ARM_AFTER` の後の最初の待ちで可読の待ちを
/// 張り、可読になるまで張ったままにする（塊ごとに張り直さない。io_uring では `POLL_ADD` 1 つ）。io_uring で
/// `WRITES_BEFORE_ARM` 回書いた TLS の上りは、`ARM_AFTER` を待たない。
/// 可読の待ちはこの構造体と一緒に落ちて取り消されるので、上流の接続より先に落とす。登録した Waker を使い続けるので、
/// Waker が変わらない 1 つのタスクからだけ使う（`UploadStall` と同じ）
pub(super) struct ReplyWatch {
    state: State,
    skipped: usize,
    /// 待ちを張らないまま行った書き込みの数（[`ReplyWatch::WRITES_BEFORE_ARM`] まで数える）
    #[cfg(veil_rt_uring)]
    unwatched_writes: u8,
    /// `Grace` の終わり。満了を見たら `None`（使い切った `Sleep` を poll し直すと、起こされないまま `Pending` になる）
    #[cfg(not(veil_poller_epoll))]
    grace: Option<crate::runtime::time::Sleep>,
    #[cfg(not(veil_poller_epoll))]
    readable: Option<crate::runtime::tcp::ReadableFd>,
}

impl ReplyWatch {
    /// io_uring の書き込みは必ず 1 回は待つので、短い上りの `POLL_ADD` を増やさないよう、これだけ書いても本文を 1 度も
    /// 待たなかった上り（クライアントのほうが速い）で初めて、書き込みの間に張る。上流が読まなくなってもソケットの
    /// バッファがこの数の書き込みは受けるので、詰まるより前に張れる
    #[cfg(veil_rt_uring)]
    const WRITES_BEFORE_ARM: u8 = 16;

    /// 上りが初めて待ってから、可読の待ちを張るまでの猶予。1 秒未満にしない（タイマーが正確な時刻を読むようになる）
    #[cfg(not(veil_poller_epoll))]
    const ARM_AFTER: Duration = Duration::from_secs(1);

    /// `enabled` が偽なら何も見ない（早い応答を中継できない要求）
    #[inline]
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            state: if enabled { State::Idle } else { State::Off },
            skipped: 0,
            #[cfg(veil_rt_uring)]
            unwatched_writes: 0,
            #[cfg(not(veil_poller_epoll))]
            grace: None,
            #[cfg(not(veil_poller_epoll))]
            readable: None,
        }
    }

    /// 可読の待ちを張ってよいか。偽なら、猶予が終わればタスクが起きる
    #[cfg(not(veil_poller_epoll))]
    fn past_grace(&mut self, cx: &mut Context<'_>) -> bool {
        if !matches!(self.state, State::Idle | State::Grace) {
            return true;
        }
        self.state = State::Grace;
        let grace = self
            .grace
            .get_or_insert_with(|| crate::runtime::time::sleep(Self::ARM_AFTER));
        if Pin::new(grace).poll(cx).is_pending() {
            return false;
        }
        self.grace = None;
        true
    }

    /// 可読か。偽なら待ち（か、待ちを張るまでの猶予）が張ってあり、可読になれば（猶予が終われば）タスクが起きる
    fn poll_readable(&mut self, fd: RawFd, cx: &mut Context<'_>) -> bool {
        #[cfg(not(veil_poller_epoll))]
        if !self.past_grace(cx) {
            return false;
        }
        #[cfg(veil_poller_epoll)]
        let ready = crate::runtime::executor::lazy_read_ready(fd, cx.waker());
        #[cfg(not(veil_poller_epoll))]
        let ready = {
            let readable = self
                .readable
                .get_or_insert_with(|| crate::runtime::tcp::wait_readable_fd(fd));
            match Pin::new(readable).poll(cx) {
                Poll::Pending => false,
                // 待ちを張れなかった（SQE が取れない。B-24）: 実行器へ戻って張り直す
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    cx.waker().wake_by_ref();
                    false
                }
                // 待ちそのものの誤りは、続く覗きが見る
                Poll::Ready(_) => true,
            }
        };
        self.state = if ready { State::Ready } else { State::Armed };
        ready
    }

    /// 上流に早い応答か切断が来ていれば `Ready`（上りを止める）。`Pending` なら、来たときにタスクが起きる
    fn poll_look(
        &mut self,
        fd: RawFd,
        cx: &mut Context<'_>,
        mut look: impl FnMut(&mut usize) -> Look,
    ) -> Poll<()> {
        if self.state == State::Off {
            return Poll::Pending;
        }
        if self.state != State::Ready && !self.poll_readable(fd, cx) {
            return Poll::Pending;
        }
        match look(&mut self.skipped) {
            Look::Stop => {
                self.state = State::Off;
                return Poll::Ready(());
            }
            Look::Nothing if self.skipped <= MAX_INTERIM_TOTAL => {}
            // 応答を残したまま見続けると、可読のまま回り続ける
            Look::Nothing | Look::Unclear | Look::Carry => {
                self.state = State::Off;
                return Poll::Pending;
            }
        }
        // 続きがもう届いていれば、見るのは 1 回の poll に 1 度だけにして実行器へ戻る（平文の出ないレコードを送り続ける
        // 上流で回り続けない。B-858・B-865）
        if self.poll_readable(fd, cx) {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// クライアントの本文を待つ間に見る
    #[inline]
    pub(super) fn poll_waiting<U: UpstreamSocket>(
        &mut self,
        upstream: &mut U,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        // TLS の上流は、書き込みが詰まるとその間は見られない（書き込みの期限まで待つ）。書き続けている上りは、詰まる前に
        // 見始められるよう、猶予の途中でも張る
        #[cfg(veil_rt_uring)]
        if !U::PLAIN
            && matches!(self.state, State::Idle | State::Grace)
            && self.unwatched_writes >= Self::WRITES_BEFORE_ARM
        {
            self.grace = None;
            self.state = State::Armed;
        }
        let fd = upstream.socket_fd();
        self.poll_look(fd, cx, |skipped| upstream.look(skipped))
    }

    /// 平文の上流が書き込みを受け付けるのを待つ間に見る（`&mut` は書き込みが借りているので、ソケットだけを見る）
    fn poll_blocked(&mut self, fd: RawFd, cx: &mut Context<'_>) -> Poll<()> {
        self.poll_look(fd, cx, |skipped| look_socket(fd, skipped, |_| Look::Stop))
    }

    /// 上流への書き込みを待つ。`None` は、書き込みが待たされている間に早い応答か切断が来た（書き込みは取り消す。接続は使い
    /// 回さない）。TLS の上流では、書き込みがセッションを借りているので可読になった印だけを
    /// 付け、次の書き込みか本文の待ちの前に見る（その書き込みが詰まったままなら、書き込みの期限の後に応答を読む）。
    ///
    /// io_uring で、本文を 1 度も待っていない上りの待ちを張るのは、[`Self::WRITES_BEFORE_ARM`] 回書いた後だけ（猶予は置かない）
    pub(super) async fn beside_write<const PLAIN: bool, F: Future>(
        &mut self,
        fd: RawFd,
        write: F,
    ) -> Option<F::Output> {
        let mut write = pin!(write);
        #[cfg(veil_rt_uring)]
        if matches!(self.state, State::Idle | State::Grace)
            && self.unwatched_writes < Self::WRITES_BEFORE_ARM
        {
            self.unwatched_writes += 1;
        }
        std::future::poll_fn(|cx| {
            if let Poll::Ready(r) = write.as_mut().poll(cx) {
                return Poll::Ready(Some(r));
            }
            #[cfg(veil_rt_uring)]
            if self.state == State::Idle {
                if self.unwatched_writes < Self::WRITES_BEFORE_ARM {
                    return Poll::Pending;
                }
                self.state = State::Armed;
            }
            if PLAIN {
                return self.poll_blocked(fd, cx).map(|()| None);
            }
            if !matches!(self.state, State::Ready | State::Off) {
                self.poll_readable(fd, cx);
            }
            Poll::Pending
        })
        .await
    }

    /// TLS の上流が前の書き込みの間に可読になっていれば、次を書く前に見る。真なら上りを止める
    #[inline]
    pub(super) async fn noticed<U: UpstreamSocket>(&mut self, upstream: &mut U) -> bool {
        if U::PLAIN || self.state != State::Ready {
            return false;
        }
        std::future::poll_fn(|cx| Poll::Ready(self.poll_waiting(upstream, cx).is_ready())).await
    }

    /// ソケットの待ち（可読・書き込みの空き）と並べて、平文の上流を見る（splice の経路）。`None` は [`Self::beside_write`] と同じ
    #[cfg(all(veil_ktls, target_os = "linux"))]
    pub(super) async fn beside_socket_wait<F: Future>(
        &mut self,
        fd: RawFd,
        wait: F,
    ) -> Option<F::Output> {
        let mut wait = pin!(wait);
        std::future::poll_fn(|cx| {
            if let Poll::Ready(r) = wait.as_mut().poll(cx) {
                return Poll::Ready(Some(r));
            }
            self.poll_blocked(fd, cx).map(|()| None)
        })
        .await
    }

    /// 上りの終わりに、残っている猶予のタイマーを外す（応答の中継の途中でタスクを余計に起こさない）。張ってある可読の待ちは
    /// そのまま持つ
    #[cfg(feature = "http2")]
    #[inline]
    pub(super) fn end_upload(&mut self) {
        #[cfg(not(veil_poller_epoll))]
        {
            self.grace = None;
        }
    }

    /// 上りを終えた後、張ってある可読の待ちで応答の最初のバイトを待つ（io_uring。取り消しの SQE を出さずに使い切る）。
    /// 偽は、応答の見出しの期限が切れた。reactor の登録は、続く応答の読みがそのまま使うので何もしない
    pub(super) async fn finish(self) -> bool {
        #[cfg(veil_rt_uring)]
        if self.state == State::Armed {
            if let Some(readable) = self.readable {
                return timeout(BACKEND_HEADER_TIMEOUT, readable).await.is_ok();
            }
        }
        true
    }
}

/// HTTP/1.1 の下流の要求の本文を送る先。書き込みの間と、[`AsyncWriter::poll_early_reply`] で本文を待つ間に、上流を見る
pub(super) struct WatchedUpstream<'a, U> {
    upstream: &'a mut U,
    watch: ReplyWatch,
}

impl<'a, U: UpstreamSocket> WatchedUpstream<'a, U> {
    #[inline]
    pub(super) fn new(upstream: &'a mut U, enabled: bool) -> Self {
        Self {
            upstream,
            watch: ReplyWatch::new(enabled),
        }
    }

    /// [`ReplyWatch::finish`]
    #[inline]
    pub(super) async fn finish(self) -> bool {
        self.watch.finish().await
    }
}

impl<U: UpstreamSocket + AsyncWriter> AsyncWriter for WatchedUpstream<'_, U> {
    async fn write_buf(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        if self.watch.noticed(&mut *self.upstream).await {
            return (Err(io::ErrorKind::ConnectionAborted.into()), buf);
        }
        let fd = self.upstream.socket_fd();
        let write = self.upstream.write_buf(buf);
        let written = if U::PLAIN {
            self.watch.beside_write::<true, _>(fd, write).await
        } else {
            self.watch.beside_write::<false, _>(fd, write).await
        };
        // バッファは、取り消した書き込みと一緒に手放した
        written.unwrap_or_else(|| (Err(io::ErrorKind::ConnectionAborted.into()), Vec::new()))
    }

    #[inline]
    fn poll_early_reply(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.watch.poll_waiting(&mut *self.upstream, cx)
    }
}

/// クライアントの本文の読み取りを待つ。待つ間に上流の早い応答か切断が来たら `None`（読み取りは取り消す。クライアントの接続は
/// 応答の後に閉じる）
#[inline]
pub(super) async fn read_or_early_reply<F: Future, W: AsyncWriter>(
    read: F,
    writer: &mut W,
) -> Option<F::Output> {
    let mut read = pin!(read);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(r) = read.as_mut().poll(cx) {
            return Poll::Ready(Some(r));
        }
        writer.poll_early_reply(cx).map(|()| None)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b911_skim_drops_interim_responses_and_finds_the_final_one() {
        let interim = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\n";
        let n = interim.len();
        let cases: &[(String, usize, Look)] = &[
            (String::new(), 0, Look::Nothing),
            (interim.into(), n, Look::Nothing),
            // 最終の応答は、見出しが揃う前でもステータスの 1 桁目で決まる
            ("HTTP/1.1 4".into(), 0, Look::Stop),
            ("HTTP/1.1 5".into(), 0, Look::Stop),
            (format!("{interim}HTTP/1.1 413 x"), n, Look::Stop),
            // 誤りでない最終の応答は、上りを止めない
            ("HTTP/1.1 2".into(), 0, Look::Carry),
            ("HTTP/1.1 302 ".into(), 0, Look::Carry),
            (format!("{interim}HTTP/1.1 200 OK\r\n"), n, Look::Carry),
            ("HTTP/1.1 101 Switching\r\n\r\n".into(), 0, Look::Stop),
            ("garbage".into(), 0, Look::Stop),
            ("HTTP/1.1 1\x01\r\n".into(), 0, Look::Stop),
            ("HTTP/1.1 ".into(), 0, Look::Unclear),
            ("HTTP/1.1 100 Cont".into(), 0, Look::Unclear),
            (format!("{interim}HTT"), n, Look::Unclear),
        ];
        for (data, dropped, look) in cases {
            assert_eq!(skim(data.as_bytes()), (*dropped, *look), "{data:?}");
        }
    }

    /// つないだ上流のソケットと、相手の端で `f` を走らせる。io_uring を許可しない環境では飛ばす
    #[cfg(not(veil_poller_epoll))]
    fn with_upstream<F: Future<Output = ()> + 'static>(
        f: impl FnOnce(TcpStream, std::net::TcpStream) -> F + 'static,
    ) {
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        crate::runtime::block_on(async move {
            let upstream = TcpStream::connect(addr).await.unwrap();
            let (peer, _) = listener.accept().unwrap();
            f(upstream, peer).await;
        });
    }

    #[cfg(not(veil_poller_epoll))]
    fn body_after(ms: u64) -> impl Future<Output = ()> {
        crate::runtime::time::sleep(Duration::from_millis(ms))
    }

    /// 速い上りには可読の待ち（io_uring の `POLL_ADD`・kqueue と WSAPoll の `poll(2)` と登録）の費用を載せない
    #[cfg(not(veil_poller_epoll))]
    #[test]
    fn b911_a_fast_upload_is_not_watched() {
        with_upstream(|mut upstream, peer| async move {
            let mut upstream = WatchedUpstream::new(&mut upstream, true);
            for _ in 0..3 {
                let read = read_or_early_reply(body_after(20), &mut upstream).await;
                assert!(read.is_some());
                assert!(upstream.watch.readable.is_none());
                assert_ne!(upstream.watch.state, State::Armed);
            }
            assert!(upstream.finish().await);
            drop(peer);
        });
    }

    /// 1 秒を超えて待った上りは、本文の待ちでも詰まった書き込みでも見張りに入り、早い応答で止まる
    #[cfg(not(veil_poller_epoll))]
    #[test]
    fn b911_a_slow_upload_is_watched() {
        use std::io::Write;
        with_upstream(|mut upstream, mut peer| async move {
            let mut upstream = WatchedUpstream::new(&mut upstream, true);
            let read = read_or_early_reply(body_after(1300), &mut upstream).await;
            assert!(read.is_some());
            assert_eq!(upstream.watch.state, State::Armed);
            assert!(upstream.watch.readable.is_some());
            peer.write_all(b"HTTP/1.1 413 Early\r\n").unwrap();
            let read = read_or_early_reply(body_after(5000), &mut upstream).await;
            assert!(read.is_none(), "the early response was not noticed");
        });
        with_upstream(|upstream, mut peer| async move {
            let fd = upstream.as_raw_fd();
            // 平文の上流は書き込みの間に止め、TLS の上流は可読の印だけを付ける
            for plain in [true, false] {
                let mut watch = ReplyWatch::new(true);
                let mut nothing = |_: &mut usize| Look::Nothing;
                let first = std::future::poll_fn(|cx| {
                    Poll::Ready(watch.poll_look(fd, cx, &mut nothing).is_pending())
                });
                assert!(first.await);
                if plain {
                    let write = body_after(1300);
                    assert!(watch.beside_write::<true, _>(fd, write).await.is_some());
                    assert_eq!(watch.state, State::Armed);
                    peer.write_all(b"HTTP/1.1 413 Early\r\n").unwrap();
                    let write = body_after(5000);
                    assert!(watch.beside_write::<true, _>(fd, write).await.is_none());
                } else {
                    let write = body_after(1300);
                    assert!(watch.beside_write::<false, _>(fd, write).await.is_some());
                    assert_eq!(watch.state, State::Ready);
                }
            }
        });
    }
}
