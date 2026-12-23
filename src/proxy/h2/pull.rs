//! 静的配信の本文を、接続が引き取る（F-408）。
//!
//! 大きいファイルを送るストリームのタスクは、接続のループの許し（あと何バイト読んでよいか）を待ってから、その量だけ読んで
//! 1 単位で渡す。接続のループは、送れる量（ストリームと接続のウィンドウ）が在るストリームにだけ、待った順に許しを出す。
//! ウィンドウの尽きたストリームが持つのは fd と [`PullGate`] だけで、読んだ本文は持たない。
//!
//! 許しは受信端の `send_waker` で起こす（[`crate::stream_channel::Receiver::wake_sender`]）。受信端を捨てれば（リセット・切断）
//! 同じ所が必ず起こすので、許しを待つタスクは残らない。
// B-893: 以前は本文を丸ごと、F-408 の最初の形は 1 ストリームに 7 塊を、送り終えるまで持った

use super::*;
use bytes::BytesMut;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

/// 1 回の許しの上限（1 回に読む量・1 周に 1 ストリームが送る量）。ページキャッシュに在る普通の静的ファイルが 1 回の読みで済み、
/// 1 回の写し（数十 µs）の間しかほかのストリームを待たせない大きさ
pub(super) const PULL_UNIT: usize = 256 * 1024;

/// 1 接続が同時に出しておく許しの数。1 接続が持つ読んだ本文は、ストリームの数に依らず `PULL_UNITS * PULL_UNIT`（512 KiB）まで。
/// 2 にするのは、1 本がディスクを待つ間に、もう 1 本を進めるため。バイト数でなく数で抑えるのは、バッファの大きさが読む量に
/// 依らないため（小さいウィンドウのストリームが並ぶと、バイト数の上限ではバッファがストリームの数だけ要る）
const PULL_UNITS: usize = 2;

/// io_uring で、引き取り式の送りがこの量だけ進むごとに 1 度譲る。4 単位ごと。譲りは、積まれた SQE も処理を待つ完了も無ければ
/// カーネルへ入らないので、1 MiB の暗号化（数百 µs）に対して費用にならず、ほかの接続の待ちは 1 MiB を送る時間で止まる
#[cfg(veil_rt_uring)]
const PULL_YIELD_BYTES: u64 = 4 * PULL_UNIT as u64;

/// ワーカーが取っておく `PULL_UNIT` のバッファの数
const PULL_BUF_POOL_CAP: usize = 4;

thread_local! {
    /// `PULL_UNIT` のバッファのプール（中身は空で、ほかに参照が無いものだけ。[`crate::pool::body_buf_put`] と同じ規則）
    static PULL_BUF_POOL: RefCell<Vec<BytesMut>> = const { RefCell::new(Vec::new()) };
}

/// `len`（[`PULL_UNIT`] まで）バイトを読むバッファ
fn buf_get(len: usize) -> BytesMut {
    if len <= crate::pool::BODY_CHUNK_SIZE {
        return body_buf_get();
    }
    PULL_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(|| BytesMut::with_capacity(PULL_UNIT))
}

/// `split_to` で本文を切り出した残りを返す（切り出した `Bytes` は捨てた後）
fn buf_put(mut rest: BytesMut) {
    if !rest.is_empty() {
        return;
    }
    if !rest.try_reclaim(PULL_UNIT) {
        return body_buf_put(rest);
    }
    PULL_BUF_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < PULL_BUF_POOL_CAP {
            pool.push(rest);
        }
    });
}

/// 接続のループと、本文を送るストリームのタスクが共有する口（同じスレッドの中だけ）
pub(crate) struct PullGate {
    /// 出した許し（タスクが取ると 0）
    credit: Cell<u32>,
    /// 許しを出してから、その本文を全部送信バッファへ積むまでの量（0 = 許しを待っている）
    granted: Cell<u32>,
    /// まだ許しを出していない残り
    remaining: Cell<u64>,
    /// 渡した本文を切り出したバッファの残り
    rest: Cell<Option<BytesMut>>,
}

impl PullGate {
    pub(super) fn new(len: u64) -> Rc<Self> {
        Rc::new(Self {
            credit: Cell::new(0),
            granted: Cell::new(0),
            remaining: Cell::new(len),
            rest: Cell::new(None),
        })
    }

    /// 許しを待つ（タスクの側）。接続がストリームを捨てたら `None`
    async fn credit(&self, resp_tx: &crate::stream_channel::Sender<H2RespMsg>) -> Option<usize> {
        std::future::poll_fn(|cx| match self.credit.take() {
            0 => resp_tx.poll_closed(cx).map(|()| None),
            n => std::task::Poll::Ready(Some(n as usize)),
        })
        .await
    }

    /// 許しを待っているか（接続の側）
    fn is_waiting(&self) -> bool {
        self.granted.get() == 0 && self.remaining.get() > 0
    }

    /// 1 単位の本文を全部送信バッファへ積んだ（接続の側）。バッファを使い回しに戻す
    pub(super) fn unit_queued(&self, body: Bytes) {
        drop(body);
        self.granted.set(0);
        if let Some(rest) = self.rest.take() {
            buf_put(rest);
        }
    }
}

/// `file` の `start` から `len` バイトを、許しの分ずつ読んで送る（タスクの側。見出しは送った後）。送った量を返す
pub(super) async fn send_file(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    notify: &crate::stream_channel::Notify,
    file: &std::sync::Arc<std::fs::File>,
    start: u64,
    len: u64,
) -> u64 {
    let gate = PullGate::new(len);
    if h2_send(resp_tx, notify, H2RespMsg::Pull(Rc::clone(&gate)))
        .await
        .is_err()
    {
        return 0;
    }
    let mut sent = 0u64;
    while sent < len {
        let Some(take) = gate.credit(resp_tx).await else {
            break;
        };
        let read = crate::runtime::io::read_chunk_at(file, buf_get(take), start + sent, take).await;
        let mut buf = match read {
            Ok(b) => b,
            Err(e) => {
                // 見出しで約束した長さを送れない（ファイルが縮んだ・読めない）: 切り詰めを完結した応答に見せない
                debug!("[HTTP/2] Static file read failed after the response head was sent: {e}");
                let code = http2::Http2ErrorCode::InternalError as u32;
                let _ = h2_send(resp_tx, notify, H2RespMsg::Reset(code)).await;
                break;
            }
        };
        let body = buf.split_to(take).freeze();
        gate.rest.set(Some(buf));
        if h2_send(resp_tx, notify, H2RespMsg::Body(body))
            .await
            .is_err()
        {
            break;
        }
        sent += take as u64;
    }
    sent
}

/// 引き取り式のストリームへ許しを出す（送信バッファを flush した後に、接続のループが呼ぶ）。
///
/// `pulls` は待った順の列で、許しを出したものは後ろへ回す。ウィンドウの尽きたストリームは順番を保ったまま飛ばす（ほかを
/// 待たせない）。終わった・捨てたストリームはここで列から落とす。出し済みの量は毎回ストリームから数えるので、リセットで
/// 捨てた分を戻す所は要らない。
///
/// 許しに下限は置かない: 初期ウィンドウが下限より小さいクライアントが、いつまでも受け取れなくなる
pub(super) fn grant<S>(
    conn: &http2::Http2Connection<S>,
    streams: &http2::stream::StreamIdMap<H2ActiveStream>,
    pulls: &mut VecDeque<u32>,
    send_blocked: &mut bool,
) where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    let gate = |id: &u32| streams.get(id).and_then(|st| st.pull.as_ref());
    let (mut units, mut granted, mut waiting) = (0usize, 0i64, false);
    pulls.retain(|id| {
        let Some(g) = gate(id) else { return false };
        waiting |= g.is_waiting();
        units += usize::from(g.granted.get() > 0);
        granted += i64::from(g.granted.get());
        g.granted.get() > 0 || g.remaining.get() > 0
    });
    if !waiting {
        return;
    }
    let window = i64::from(conn.conn_send_window());
    if window <= 0 {
        *send_blocked = true;
        return;
    }
    let mut avail = window - granted;
    let mut at = 0;
    for _ in 0..pulls.len() {
        if units >= PULL_UNITS || avail <= 0 {
            break;
        }
        let id = pulls[at];
        let Some((st, g)) = streams
            .get(&id)
            .and_then(|st| Some((st, st.pull.as_ref()?)))
            .filter(|(_, g)| g.is_waiting())
        else {
            at += 1;
            continue;
        };
        let stream_window = i64::from(conn.stream_send_window(id));
        if stream_window <= 0 {
            *send_blocked = true;
            at += 1;
            continue;
        }
        // `PULL_UNIT` 以下の正の数
        let n = stream_window.min(avail).min(PULL_UNIT as i64) as u64;
        let n = n.min(g.remaining.get()) as u32;
        g.remaining.set(g.remaining.get() - u64::from(n));
        g.granted.set(n);
        g.credit.set(n);
        st.resp_rx.wake_sender();
        units += 1;
        avail -= i64::from(n);
        pulls.remove(at);
        pulls.push_back(id);
    }
}

/// 許しを待っていて、ウィンドウが尽きているので出せないか（送信の止まりの見回りが数える）
pub(super) fn window_blocked<S>(
    conn: &http2::Http2Connection<S>,
    id: u32,
    gate: Option<&Rc<PullGate>>,
) -> bool
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    gate.is_some_and(|g| g.is_waiting())
        && (conn.conn_send_window() <= 0 || conn.stream_send_window(id) <= 0)
}

/// ユーザー空間の TLS の接続で、[`PULL_YIELD_BYTES`] を送るごとに 1 度譲る（io_uring だけ）。
///
/// 読みは `preadv2`、書きは生の `writev(2)`、起こしは通知なので、相手が遅れずに読む間はリングの完了を待つ所が無い。実行可能の
/// 列も空にならず、同じワーカーのほかの接続の完了・受理・タイマーは `SUBMIT_INTERVAL` 回の poll ごとにしか届かない。
/// 平文と kTLS の書き込みはリングを通るので、書くたびに完了を待つ。reactor は `writev(2)` ごとに予算を数える
#[cfg(veil_rt_uring)]
pub(super) async fn yield_for_completions(scratch: &mut H2DriveScratch) {
    if scratch.conn_sent.wrapping_sub(scratch.pull_yield_mark) >= PULL_YIELD_BYTES {
        scratch.pull_yield_mark = scratch.conn_sent;
        crate::runtime::yield_now().await;
    }
}

/// [`h2_select_readable_notify_or_sweep`] の、引き取り式のストリームがある間のもの。可読の待ち（`readable`）を、通知に負けても
/// 捨てずに次の周回へ持ち越す。
///
/// io_uring の可読の待ちは提出した後の完了でしか分からず、最初の poll では必ず `Pending` になる。毎回作り直すと、ページキャッシュ
/// から読むタスクの通知が周回のたびに先に届き、クライアントのフレーム（ほかの要求・WINDOW_UPDATE）を読む番が来ない。読み込みを
/// したら呼び出し側が捨てる（読む前の可読を見て、何も無いソケットを読みに行かないため）
pub(super) async fn select_keeping_readable(
    fd: RawFd,
    notify: &crate::stream_channel::Notify,
    mut sweep: Option<std::pin::Pin<&mut crate::runtime::time::Sleep>>,
    readable: &mut Option<crate::runtime::tcp::ReadableFd>,
) -> H2Wake {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;

    let mut wait = std::pin::pin!(notify.wait());
    std::future::poll_fn(move |cx| {
        let r = readable.get_or_insert_with(|| crate::runtime::tcp::wait_readable_fd(fd));
        if Pin::new(r).poll(cx).is_ready() {
            *readable = None;
            return Poll::Ready(H2Wake::Readable);
        }
        if wait.as_mut().poll(cx).is_ready() {
            return Poll::Ready(H2Wake::Notify);
        }
        if let Some(s) = sweep.as_mut() {
            if s.as_mut().poll(cx).is_ready() {
                return Poll::Ready(H2Wake::Sweep);
            }
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2 単位目からは同じバッファを使う（読みごとの確保が無い）。本文の参照が残っている間はプールへ戻さない
    #[test]
    fn f408_pull_buffers_are_reused_once_the_body_is_dropped() {
        for len in [1, 64 * 1024, 64 * 1024 + 1, PULL_UNIT] {
            let gate = PullGate::new(1 << 30);
            let mut first = None;
            for round in 0..4u8 {
                let mut buf = buf_get(len);
                assert!(buf.is_empty() && buf.capacity() >= len);
                buf.resize(len, round);
                let at = buf.as_ptr();
                assert_eq!(*first.get_or_insert(at), at, "len {len} round {round}");
                let body = buf.split_to(len).freeze();
                gate.rest.set(Some(buf));
                gate.unit_queued(body);
            }

            let mut buf = buf_get(len);
            buf.resize(len, 7);
            let held = buf.split_to(len).freeze();
            gate.rest.set(Some(buf));
            gate.unit_queued(held.clone());
            let mut other = buf_get(len);
            other.resize(len, 9);
            assert!(
                held.iter().all(|&b| b == 7),
                "len {len}: a live body was overwritten"
            );
        }
    }

    /// 許しを待つタスクは、許しでも受信端の破棄（`Pull` を受け取る前でも）でも起きる
    #[test]
    fn f408_waiting_for_credit_ends_when_the_receiver_goes_away() {
        use std::future::Future;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll};
        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = std::sync::Arc::new(Count(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
        let gate = PullGate::new(10);
        assert!(tx.try_send(H2RespMsg::Pull(Rc::clone(&gate))).is_ok());
        {
            let mut wait = std::pin::pin!(gate.credit(&tx));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            gate.credit.set(5);
            rx.wake_sender();
            assert_eq!(count.0.load(Ordering::Relaxed), 1);
            assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(Some(5)));
        }
        let mut wait = std::pin::pin!(gate.credit(&tx));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        drop(rx);
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
        assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(None));
    }
}
