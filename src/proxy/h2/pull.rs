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
const _: () = assert!(PULL_UNIT < http2::connection::UNIT_FRAMES_MAX);
// B-932: 1 単位で送り切れるファイルは、枠が空いていれば引き取りにせず丸ごと読む
const _: () = assert!(PULL_UNIT as u64 == cache::STREAM_WHOLE_MAX);

/// 1 接続が同時に出しておく許しの数。1 接続が持つ読んだ本文は、ストリームの数に依らず `PULL_UNITS * PULL_UNIT`（512 KiB）まで。
/// 2 にするのは、1 本がディスクを待つ間に、もう 1 本を進めるため。バイト数でなく数で抑えるのは、バッファの大きさが読む量に
/// 依らないため（小さいウィンドウのストリームが並ぶと、バイト数の上限ではバッファがストリームの数だけ要る）
const PULL_UNITS: usize = 2;

/// io_uring で、引き取り式の送りがこの量だけ進むごとに 1 度譲る（[`yield_for_completions`]）。4 単位ごと
#[cfg(veil_rt_uring)]
const PULL_YIELD_BYTES: u64 = 4 * PULL_UNIT as u64;

/// ワーカーが取っておく `PULL_UNIT` のバッファの数
const PULL_BUF_POOL_CAP: usize = 4;

/// 1 ワーカーが同時に offload へ出しておく、引き取りの読みの数（接続を閉じても、出した読みは取り消せずに残る）。FS の
/// スレッドは全ワーカーで `FS_THREADS_MAX` 本までなので、1 ワーカーだけが冷たいファイルを配る時も全部のスレッドを使える
/// 最小の値。読みのバッファは、接続を切っては繋ぐクライアントが居ても、ワーカーごとにこの数 × `PULL_UNIT`（2 MiB）で止まる
const OFFLOAD_READS: usize = crate::runtime::offload::FS_THREADS_MAX;

thread_local! {
    /// `PULL_UNIT` のバッファのプール（中身は空で、ほかに参照が無いものだけ。[`crate::pool::body_buf_put`] と同じ規則）
    static PULL_BUF_POOL: RefCell<Vec<BytesMut>> = const { RefCell::new(Vec::new()) };
}

// 試験用: [`buf_get`] で取って [`buf_put`] へ返していないバッファの数
#[cfg(test)]
thread_local! {
    static BUFS_OUT: Cell<isize> = const { Cell::new(0) };
}

/// `len`（[`PULL_UNIT`] まで）バイトを読むバッファ
fn buf_get(len: usize) -> BytesMut {
    #[cfg(test)]
    BUFS_OUT.with(|n| n.set(n.get() + 1));
    if len <= crate::pool::BODY_CHUNK_SIZE {
        return body_buf_get();
    }
    PULL_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(|| BytesMut::with_capacity(PULL_UNIT))
}

/// `split_to` で本文を切り出した残りを返す（切り出した `Bytes` は捨てた後）
fn buf_put(mut rest: BytesMut) {
    #[cfg(test)]
    BUFS_OUT.with(|n| n.set(n.get() - 1));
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

/// 本文を引き取るストリームの番号と口（待った順）。捨てたストリームの口も、出した許しの読みが終わるまで残る
pub(super) type Pulls = VecDeque<(u32, Rc<PullGate>)>;

/// 接続のループと、本文を送るストリームのタスクが共有する口（同じスレッドの中だけ）
pub(crate) struct PullGate {
    /// 出した許し（タスクが取ると 0）
    credit: Cell<u32>,
    /// 許しを出してから、その本文を全部送信バッファへ積むまでの量（0 = 許しを待っている）
    granted: Cell<u32>,
    /// 許しと一緒に接続の送信ウィンドウから取り分けた量（本文を積む直前に戻す）
    held: Cell<u32>,
    /// まだ許しを出していない残り
    remaining: Cell<u64>,
    /// 許しの分を offload で読んでいる（ワーカーの上で読めた分は、タスクが動いた時に終わっているので立てない）
    reading: Cell<bool>,
    /// 渡した本文を切り出したバッファの残り
    rest: Cell<Option<BytesMut>>,
}

impl PullGate {
    pub(super) fn new(len: u64) -> Rc<Self> {
        Rc::new(Self {
            credit: Cell::new(0),
            granted: Cell::new(0),
            held: Cell::new(0),
            remaining: Cell::new(len),
            reading: Cell::new(false),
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

    /// 接続がストリームを捨てた後も、出した許しのバッファがまだ在る（か、これから取る）か。タスクは読みの途中で落とされず、
    /// 読みの終わりまで待つので、数えはこのスレッドの中で閉じる
    fn is_reading(&self) -> bool {
        self.credit.get() > 0 || self.reading.get()
    }

    /// 許しを待っているか（接続の側）
    fn is_waiting(&self) -> bool {
        self.granted.get() == 0 && self.remaining.get() > 0
    }

    /// 接続のウィンドウを取り分けているか（許しを出してから、本文が渡されるまで）
    pub(super) fn holds_window(&self) -> bool {
        self.held.get() > 0
    }

    /// 取り分けたウィンドウを戻す（渡された 1 単位を積む直前）。これが最後の 1 単位なら `true`
    pub(super) fn release_window<S>(
        &self,
        conn: &mut http2::Http2Connection<S>,
    ) -> Result<bool, http2::Http2Error>
    where
        S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
    {
        conn.release_conn_send_window(self.held.take())?;
        Ok(self.remaining.get() == 0)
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

/// offload の読みの間だけ立てる印
struct Reading<'a>(&'a Cell<bool>);

impl<'a> Reading<'a> {
    fn start(flag: &'a Cell<bool>) -> Self {
        flag.set(true);
        Self(flag)
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// このワーカーの、offload へ出している引き取りの読みの数と、空きを待つタスクの列
struct ReadSlots {
    out: usize,
    next_ticket: u64,
    /// 来た順（番号は昇順）。空でない間は `out` が [`OFFLOAD_READS`]（空いた分は減らさずに先頭へ渡す）
    waiting: VecDeque<(u64, std::task::Waker)>,
}

thread_local! {
    static READ_SLOTS: RefCell<ReadSlots> = const {
        RefCell::new(ReadSlots { out: 0, next_ticket: 0, waiting: VecDeque::new() })
    };
}

/// offload へ読みを 1 つ出してよい印（[`OFFLOAD_READS`] まで）。落とすと、待ちの先頭へ渡すか、数えを返す
struct ReadSlot(());

impl ReadSlot {
    fn try_take() -> Option<Self> {
        READ_SLOTS.with(|s| {
            let mut s = s.borrow_mut();
            if s.out >= OFFLOAD_READS {
                return None;
            }
            s.out += 1;
            Some(Self(()))
        })
    }

    /// 空くまで来た順に待つ。受信端が閉じたら、空きを待たずに `None`
    async fn wait(resp_tx: &crate::stream_channel::Sender<H2RespMsg>) -> Option<Self> {
        let mut place = Place(None);
        std::future::poll_fn(|cx| {
            if resp_tx.poll_closed(cx).is_ready() {
                return std::task::Poll::Ready(None);
            }
            place.poll(cx).map(Some)
        })
        .await
    }
}

impl Drop for ReadSlot {
    fn drop(&mut self) {
        // B-729: スレッドの終わりの破棄の中で落とされることがある（表が先に破棄されていたら何もしない）
        let next = READ_SLOTS.try_with(|s| {
            let mut s = s.borrow_mut();
            let next = s.waiting.pop_front();
            if next.is_none() {
                s.out -= 1;
            }
            next
        });
        if let Ok(Some((_, waker))) = next {
            waker.wake();
        }
    }
}

/// 待ちの列での自分の番号。落とすと列から抜ける。もう空きを渡されていたら、次へ渡す
struct Place(Option<u64>);

impl Place {
    fn poll(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<ReadSlot> {
        use std::task::Poll;
        let Some(ticket) = self.0 else {
            if let Some(slot) = ReadSlot::try_take() {
                return Poll::Ready(slot);
            }
            READ_SLOTS.with(|s| {
                let mut s = s.borrow_mut();
                self.0 = Some(s.next_ticket);
                let entry = (s.next_ticket, cx.waker().clone());
                s.next_ticket += 1;
                s.waiting.push_back(entry);
            });
            return Poll::Pending;
        };
        READ_SLOTS.with(|s| {
            let mut s = s.borrow_mut();
            match s.waiting.binary_search_by_key(&ticket, |w| w.0) {
                Ok(i) => {
                    if !s.waiting[i].1.will_wake(cx.waker()) {
                        s.waiting[i].1 = cx.waker().clone();
                    }
                    Poll::Pending
                }
                // 列に無い = 空きを渡された
                Err(_) => {
                    self.0 = None;
                    Poll::Ready(ReadSlot(()))
                }
            }
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let Some(ticket) = self.0 else {
            return;
        };
        let left = READ_SLOTS.try_with(|s| {
            let mut s = s.borrow_mut();
            match s.waiting.binary_search_by_key(&ticket, |w| w.0) {
                Ok(i) => s.waiting.remove(i),
                Err(_) => None,
            }
        });
        // 渡さないと、空きが在るのに誰も起きない
        if matches!(left, Ok(None)) {
            drop(ReadSlot(()));
        }
    }
}

/// 許し 1 回の分の続きを offload で読む（`buf` は待たずに読めた `n` バイトまで。`at` は 1 単位の先頭）。接続がストリームを
/// 捨てたら `None`。
///
/// 出している読みが [`OFFLOAD_READS`] に達していたら、バッファを返してから空きを待つ。待つ間に持つのは fd と小さい状態だけで、
/// 切断されればその場で終わる。待つ間にページキャッシュに載ったかもしれないので、待たない読みからやり直す
async fn read_missed(
    resp_tx: &crate::stream_channel::Sender<H2RespMsg>,
    gate: &PullGate,
    file: &std::sync::Arc<std::fs::File>,
    mut buf: BytesMut,
    at: u64,
    take: usize,
    mut n: usize,
) -> Option<std::io::Result<BytesMut>> {
    if resp_tx.is_closed() {
        return None;
    }
    let _slot = match ReadSlot::try_take() {
        Some(slot) => slot,
        None => {
            buf.clear();
            buf_put(buf);
            let slot = ReadSlot::wait(resp_tx).await?;
            buf = buf_get(take);
            n = match crate::runtime::io::read_chunk_now(file, &mut buf, at, take) {
                Ok(n) if n == take => return Some(Ok(buf)),
                Ok(n) => n,
                Err(e) => return Some(Err(e)),
            };
            slot
        }
    };
    let _reading = Reading::start(&gate.reading);
    Some(crate::runtime::io::read_chunk_offloaded(file, buf, at + n as u64, take - n).await)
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
        let mut buf = buf_get(take);
        let read = match crate::runtime::io::read_chunk_now(file, &mut buf, start + sent, take) {
            Ok(n) if n == take => Ok(buf),
            Ok(n) => match read_missed(resp_tx, &gate, file, buf, start + sent, take, n).await {
                Some(read) => read,
                None => break,
            },
            Err(e) => Err(e),
        };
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
        if h2_send(resp_tx, notify, H2RespMsg::Unit(body))
            .await
            .is_err()
        {
            break;
        }
        sent += take as u64;
    }
    sent
}

/// 引き取り式のストリームへ許しを出す（接続のループが、送信バッファを flush し、溜まったフレームを処理した後に呼ぶ）。
///
/// `pulls` は待った順の列で、許しを出したものは後ろへ回す。ウィンドウの尽きたストリームは順番を保ったまま飛ばす（ほかを
/// 待たせない）。終わった・捨てたストリームはここで列から落とす。出し済みの数は毎回数え直すので、リセットで捨てた分を
/// 戻す所は要らない。捨てたストリームでも、offload の読みが終わるまで（列で待つ間も）は 1 単位に数える: 数えないと、要求と
/// リセットを繰り返すクライアントが、遅いディスクの上で読みとバッファを際限なく積める。読みが終わるとタスクが通知する。
///
/// 許しの分の接続のウィンドウは、読む間に取り分けておく（途切れない中継は、開いた分を次の周ですぐ使い切るので、残りを見るだけ
/// では順番が来ない）。ほかの応答がフロー制御で待っていれば、取り分けるのは今のウィンドウの半分まで（残りはその応答が使う）。
///
/// 許しに下限は置かない: 初期ウィンドウが下限より小さいクライアントが、いつまでも受け取れなくなる
pub(super) fn grant<S>(
    conn: &mut http2::Http2Connection<S>,
    streams: &http2::stream::StreamIdMap<H2ActiveStream>,
    scratch: &mut H2DriveScratch,
    notify: &crate::stream_channel::Notify,
) -> Result<(), http2::Http2Error>
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    let H2DriveScratch {
        pulls,
        send_blocked,
        ..
    } = scratch;
    let (mut units, mut live, mut waiting, mut unused) = (0usize, 0usize, false, 0u32);
    pulls.retain(|(id, g)| {
        if !streams.contains_key(id) {
            unused += g.held.take();
            units += usize::from(g.is_reading());
            return g.is_reading();
        }
        live += 1;
        waiting |= g.is_waiting();
        units += usize::from(g.granted.get() > 0);
        g.granted.get() > 0 || g.remaining.get() > 0
    });
    if unused > 0 {
        // 捨てたストリームの分を戻す。待っているほかの応答が使えるように、もう 1 周させる
        conn.release_conn_send_window(unused)?;
        notify.notify();
    }
    if pulls.is_empty() {
        conn.trim_write_buf();
    }
    if !waiting {
        return Ok(());
    }
    if window_with_held(conn, pulls) <= 0 {
        *send_blocked = true;
        return Ok(());
    }
    let mut avail = i64::from(conn.conn_send_window());
    if *send_blocked && streams.len() > live {
        avail = (avail + 1) / 2;
    }
    let mut at = 0;
    for _ in 0..pulls.len() {
        if units >= PULL_UNITS || avail <= 0 {
            break;
        }
        let (id, g) = &pulls[at];
        let Some(st) = streams.get(id).filter(|_| g.is_waiting()) else {
            at += 1;
            continue;
        };
        let stream_window = i64::from(conn.stream_send_window(*id));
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
        g.held.set(n);
        g.credit.set(n);
        conn.hold_conn_send_window(n);
        st.resp_rx.wake_sender();
        units += 1;
        avail -= i64::from(n);
        let entry = pulls.remove(at);
        pulls.extend(entry);
    }
    Ok(())
}

/// 取り分けた分を足した、接続の送信ウィンドウ（クライアントが開けている量）
pub(super) fn window_with_held<S>(conn: &http2::Http2Connection<S>, pulls: &Pulls) -> i64
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    let held: i64 = pulls.iter().map(|(_, g)| i64::from(g.held.get())).sum();
    i64::from(conn.conn_send_window()) + held
}

/// 許しを待っていて、ウィンドウが尽きているので出せないか（送信の止まりの見回りが数える。`conn_window` は
/// [`window_with_held`]）
pub(super) fn window_blocked<S>(
    conn: &http2::Http2Connection<S>,
    conn_window: i64,
    id: u32,
    gate: &Option<Rc<PullGate>>,
) -> bool
where
    S: crate::runtime::io::AsyncReadRent + crate::runtime::io::AsyncWriteRentExt + Unpin,
{
    gate.as_ref().is_some_and(|g| g.is_waiting())
        && (conn_window <= 0 || conn.stream_send_window(id) <= 0)
}

/// ユーザー空間の TLS の接続で、[`PULL_YIELD_BYTES`] を送るごとに、引き取りの区切り（次の読みの前）で 1 度譲る（io_uring だけ）。
///
/// 1 つの接続がワーカーを握り続けないことは、生の書き込みの量の譲り（`executor::raw_io_turn_over`）が守る。ここで譲るのは、この
/// 区切りで譲る方が読み・書きの回数が少ない、という計測の結果による（外すと、100 KiB の静的配信で命令 +1.9%・read 系の
/// システムコール +15%・write 系 +8%。B-937）
#[cfg(veil_rt_uring)]
pub(super) async fn yield_for_completions(scratch: &mut H2DriveScratch) {
    if scratch.conn_sent.wrapping_sub(scratch.pull_yield_mark) >= PULL_YIELD_BYTES {
        scratch.pull_yield_mark = scratch.conn_sent;
        crate::runtime::yield_now().await;
        // 実行器へ戻ったので、続けて書いた量を 0 から数え直す（量の譲りを重ねない）
        crate::runtime::executor::raw_io_waited();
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

    /// 引き取り式の送りは [`PULL_YIELD_BYTES`] ごとに 1 度だけ譲り、譲った後は、続けて書いた量を 0 から数える。届いていなければ
    /// 譲らず、数えにも触らない
    #[cfg(veil_rt_uring)]
    #[test]
    fn b937_pull_yields_once_per_mark_and_starts_a_new_run() {
        use crate::runtime::executor::{raw_io_done, raw_io_turn_over, RAW_RUN_MAX};
        use std::future::Future;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::task::Context;
        #[derive(Default)]
        struct Count(AtomicU32);
        impl std::task::Wake for Count {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = std::sync::Arc::new(Count::default());
        let waker = std::task::Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut scratch = H2DriveScratch::default();
        for round in 1..=3 {
            // 1 バイト足りなければ譲らない。使い切った量も残る（次の書き込みの前に譲る）
            assert!(!raw_io_turn_over(&cx));
            raw_io_done(RAW_RUN_MAX as usize);
            scratch.conn_sent += PULL_YIELD_BYTES - 1;
            let early = std::pin::pin!(yield_for_completions(&mut scratch)).poll(&mut cx);
            assert!(early.is_ready(), "round {round}: yielded too early");
            assert!(raw_io_turn_over(&cx), "round {round}: the run was lost");

            raw_io_done(RAW_RUN_MAX as usize);
            scratch.conn_sent += 1;
            {
                let mut wait = std::pin::pin!(yield_for_completions(&mut scratch));
                let first = wait.as_mut().poll(&mut cx);
                assert!(first.is_pending(), "round {round}: never yielded");
                assert_eq!(count.0.load(Ordering::Relaxed), round);
                assert!(wait.as_mut().poll(&mut cx).is_ready());
            }
            assert!(!raw_io_turn_over(&cx), "round {round}: the run went on");
            let again = std::pin::pin!(yield_for_completions(&mut scratch)).poll(&mut cx);
            assert!(again.is_ready(), "round {round}: yielded twice");
        }
    }

    /// 送受信をしない接続
    struct NullIo;

    impl crate::runtime::io::AsyncReadRent for NullIo {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            (Ok(0), buf)
        }
    }

    impl crate::runtime::io::AsyncWriteRent for NullIo {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            let len = buf.bytes_init();
            (Ok(len), buf)
        }

        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `Pull` を受け取った後のストリーム
    fn pulling(
        resp_rx: crate::stream_channel::Receiver<H2RespMsg>,
        gate: &Rc<PullGate>,
    ) -> H2ActiveStream {
        H2ActiveStream {
            resp_rx,
            req_tx: None,
            req_pending: VecDeque::new(),
            req_streaming: false,
            req_eof: true,
            req_bytes_total: 0,
            max_request_body: 0,
            head_sent: true,
            end_sent: false,
            pending_body: None,
            end_with_pending: false,
            peeked: None,
            head_req: false,
            send_watch: crate::l7::SendStallWatch::new(),
            pull: Some(Rc::clone(gate)),
        }
    }

    /// ウィンドウが最大の接続と、受け終えた要求のストリーム `ids`
    async fn open_conn(ids: &[u32]) -> http2::Http2Connection<NullIo> {
        let mut conn = http2::Http2Connection::new(NullIo, Default::default());
        for &id in ids {
            conn.open_stream_for_test(id);
        }
        for &stream_id in [0].iter().chain(ids) {
            let increment = i32::MAX as u32 - 65535;
            let frame = http2::frame::Frame::WindowUpdate {
                stream_id,
                increment,
            };
            conn.process_frame(frame).await.unwrap();
        }
        conn
    }

    /// 静的配信が接続のウィンドウを全部取り分けたまま読みが終わらない時、ウィンドウを待つほかの応答は打ち切らない。期限を
    /// 超えたら取り分けている側を打ち切って返させ、その後は、ほかの応答の期限も普通に働く
    #[test]
    fn f408_a_held_window_does_not_time_out_other_responses() {
        futures::executor::block_on(async {
            let limit = crate::pool::WRITE_TIMEOUT.as_secs() as usize;
            let notify = crate::stream_channel::Notify::new();
            let mut conn = open_conn(&[1, 3]).await;
            let mut streams: http2::stream::StreamIdMap<H2ActiveStream> = Default::default();
            let mut scratch = H2DriveScratch::default();
            let mut stalled = Vec::new();

            let window = conn.conn_send_window() as u32;
            let gate = PullGate::new(1 << 20);
            gate.granted.set(1);
            gate.held.set(window);
            conn.hold_conn_send_window(window);
            scratch.pulls.push_back((3, Rc::clone(&gate)));
            let (_tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            streams.insert(3, pulling(rx, &gate));

            let (_tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            let mut relay = pulling(rx, &gate);
            relay.pull = None;
            relay.pending_body = Some((Bytes::from_static(b"relayed"), 0));

            // ほかに待つ応答が無ければ、読みが遅いだけの静的配信は打ち切らない
            for _ in 0..2 * limit {
                scratch.send_blocked = true;
                h2_reset_stalled_streams(&mut conn, &mut streams, &mut stalled, &mut scratch)
                    .await
                    .unwrap();
            }
            assert!(streams.contains_key(&3), "a slow read alone must not end");

            streams.insert(1, relay);
            let mut ticks = [0; 2];
            for (n, id) in ticks.iter_mut().zip([3, 1]) {
                while streams.contains_key(&id) {
                    *n += 1;
                    assert!(*n <= limit + 1, "stream {id} is never reset");
                    scratch.send_blocked = true;
                    h2_reset_stalled_streams(&mut conn, &mut streams, &mut stalled, &mut scratch)
                        .await
                        .unwrap();
                    if id == 3 {
                        assert!(streams.contains_key(&1), "the relay was reset at tick {n}");
                    }
                }
                // 打ち切った静的配信の取り分けは、次の周で戻る
                grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
                assert_eq!(conn.conn_send_window() as u32, window);
            }
            assert_eq!(ticks, [limit + 1; 2]);
        });
    }

    /// 取り分けている間の WINDOW_UPDATE で上限を超えたら、本文を積む時に GOAWAY(FLOW_CONTROL_ERROR) で閉じる
    #[test]
    fn f408_window_overflow_with_a_held_window_sends_goaway() {
        futures::executor::block_on(async {
            let mut conn = open_conn(&[1]).await;
            let gate = PullGate::new(0);
            gate.granted.set(10);
            gate.held.set(10);
            conn.hold_conn_send_window(10);
            let frame = http2::frame::Frame::WindowUpdate {
                stream_id: 0,
                increment: 10,
            };
            conn.process_frame(frame).await.unwrap();
            let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            assert!(tx
                .try_send(H2RespMsg::Unit(Bytes::from_static(&[0; 10])))
                .is_ok());
            let mut streams: http2::stream::StreamIdMap<H2ActiveStream> = Default::default();
            streams.insert(1, pulling(rx, &gate));
            let e = drive_h2_streams(&mut conn, &mut streams, &mut Default::default())
                .await
                .expect_err("the window is over the limit");
            assert_eq!(e.error_code(), http2::Http2ErrorCode::FlowControlError);
            assert!(conn.goaway_sent_for_test());
        });
    }

    /// 大きい応答を続けて配っても、送信バッファは最初の応答で用意した物のまま（応答ごと・単位ごとの確保と写しが無い）
    #[cfg(unix)]
    #[test]
    fn f408_write_buffer_is_kept_across_large_responses() {
        const LEN: u64 = 5 * PULL_UNIT as u64 + 1000;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = tempfile::tempfile().unwrap();
            file.set_len(LEN).unwrap();
            let file = std::sync::Arc::new(file);
            let notify = crate::stream_channel::Notify::new();
            let mut conn = open_conn(&[1, 3, 5]).await;
            let mut streams: http2::stream::StreamIdMap<H2ActiveStream> = Default::default();
            let mut scratch = H2DriveScratch::default();
            let mut kept = None;
            for id in [1, 3, 5] {
                let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
                let (file, task_notify) = (std::sync::Arc::clone(&file), notify.clone());
                crate::runtime::spawn(async move {
                    assert_eq!(send_file(&tx, &task_notify, &file, 0, LEN).await, LEN);
                });
                streams.insert(id, pulling(rx, &PullGate::new(0)));
                while !streams.is_empty() {
                    drive_h2_streams(&mut conn, &mut streams, &mut scratch)
                        .await
                        .unwrap();
                    conn.flush_write_buf().await.unwrap();
                    if !scratch.pulls.is_empty() {
                        grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
                    }
                    let buf = conn.write_buf_for_test();
                    if buf.1 > 0 {
                        assert_eq!(*kept.get_or_insert(buf), buf, "stream {id}");
                    }
                    if !streams.is_empty() {
                        notify.wait().await;
                    }
                }
                assert!(scratch.pulls.is_empty());
                let buf = conn.write_buf_for_test();
                assert_eq!(Some(buf), kept, "after the response on stream {id}");
                assert!(buf.1 <= http2::connection::UNIT_FRAMES_MAX);
            }
            assert_eq!(scratch.conn_sent, 3 * LEN);
        });
    }

    /// io_uring を使えるか（使えない環境では実行器が要る試験を飛ばす。reactor では常に真）
    #[cfg(unix)]
    fn runtime_available() -> bool {
        #[cfg(veil_rt_uring)]
        return crate::runtime::IoUring::new(8, 0).is_ok();
        #[cfg(not(veil_rt_uring))]
        true
    }

    /// 読みが必ず offload を通るファイル（中身は "Linux version" で始まる）。Linux は `RWF_NOWAIT` を受け付けない
    /// `/proc/version`
    #[cfg(target_os = "linux")]
    fn uncached_file() -> std::sync::Arc<std::fs::File> {
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        std::sync::Arc::new(std::fs::File::open("/proc/version").unwrap())
    }

    /// Linux 以外は待たずに読む経路が無いので、普通の一時ファイル
    #[cfg(all(unix, not(target_os = "linux")))]
    fn uncached_file() -> std::sync::Arc<std::fs::File> {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"Linux version").unwrap();
        std::sync::Arc::new(file)
    }

    /// offload のスレッドを全部塞ぐ。落とすと放す（断言で落ちた時も、ほかの試験の offload を止めたままにしない）
    #[cfg(unix)]
    struct OffloadStall(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

    #[cfg(unix)]
    impl OffloadStall {
        async fn start() -> Self {
            let stall = Self(Default::default());
            for _ in 0..crate::runtime::offload::FS_THREADS_MAX {
                let open = std::sync::Arc::clone(&stall.0);
                crate::runtime::spawn(crate::runtime::offload::offload(move || {
                    let mut ok = open.0.lock().unwrap();
                    while !*ok {
                        ok = open.1.wait(ok).unwrap();
                    }
                }));
            }
            crate::runtime::yield_now().await;
            stall
        }
    }

    #[cfg(unix)]
    impl Drop for OffloadStall {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }

    /// [`send_file`] のタスク 1 つと、その受信端（接続のループの代わり）
    #[cfg(unix)]
    struct Pulling {
        rx: crate::stream_channel::Receiver<H2RespMsg>,
        gate: Rc<PullGate>,
        ended: Rc<Cell<bool>>,
    }

    #[cfg(unix)]
    impl Pulling {
        /// `file` の先頭の 10 バイトを引き取るタスクを起こし、許しを出して 1 度動かす
        async fn start(
            file: &std::sync::Arc<std::fs::File>,
            notify: &crate::stream_channel::Notify,
        ) -> Self {
            let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            let (file, notify) = (std::sync::Arc::clone(file), notify.clone());
            let ended = Rc::new(Cell::new(false));
            let task_ended = Rc::clone(&ended);
            crate::runtime::spawn(async move {
                send_file(&tx, &notify, &file, 0, 10).await;
                task_ended.set(true);
                notify.notify();
            });
            crate::runtime::yield_now().await;
            let crate::stream_channel::TryRecv::Item(H2RespMsg::Pull(gate)) = rx.try_recv() else {
                panic!("the task must hand over its gate first");
            };
            gate.remaining.set(0);
            gate.granted.set(10);
            gate.credit.set(10);
            rx.wake_sender();
            crate::runtime::yield_now().await;
            Self { rx, gate, ended }
        }

        /// 本文の 1 単位を受け取る
        async fn unit(&self) -> Bytes {
            match self.rx.recv().await {
                Some(H2RespMsg::Unit(body)) => body,
                _ => panic!("expected a unit"),
            }
        }
    }

    /// (offload へ出している読み, 空きを待つタスク, 出ているバッファ)
    #[cfg(unix)]
    fn slots() -> (usize, usize, isize) {
        let (out, waiting) = READ_SLOTS.with(|s| {
            let s = s.borrow();
            (s.out, s.waiting.len())
        });
        (out, waiting, BUFS_OUT.with(Cell::get))
    }

    /// 1 ワーカーが offload へ出す読みは [`OFFLOAD_READS`] まで。そこまでは待たずに出て、それを超えた物はバッファを持たずに待ち、
    /// 切断されれば offload の空きを待たずに終わる。残りは来た順に読む
    #[cfg(unix)]
    #[test]
    fn f408_offloaded_reads_are_capped_per_worker() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (file, notify) = (uncached_file(), crate::stream_channel::Notify::new());
            let stall = OffloadStall::start().await;
            let mut pulls = Vec::new();
            for i in 1..=OFFLOAD_READS + 4 {
                let p = Pulling::start(&file, &notify).await;
                assert_eq!(p.gate.reading.get(), i <= OFFLOAD_READS, "pull {i}");
                pulls.push(p);
                let out = i.min(OFFLOAD_READS);
                assert_eq!(slots(), (out, i - out, out as isize), "after {i} pulls");
            }

            let gone = pulls.remove(OFFLOAD_READS + 1);
            let ended = Rc::clone(&gone.ended);
            drop(gone);
            crate::runtime::yield_now().await;
            assert!(ended.get(), "a waiting pull must end once it is closed");
            assert_eq!(slots(), (OFFLOAD_READS, 3, OFFLOAD_READS as isize));

            drop(stall);
            for p in &pulls {
                assert_eq!(p.unit().await[..], b"Linux version"[..10]);
            }
            assert_eq!((slots().0, slots().1), (0, 0));
        });
    }

    /// 接続を切っては繋ぐクライアントが居ても、出ている読み・バッファ・残るタスクは [`OFFLOAD_READS`] で止まる
    #[cfg(unix)]
    #[test]
    fn f408_reads_of_closed_connections_are_capped() {
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (file, notify) = (uncached_file(), crate::stream_channel::Notify::new());
            let stall = OffloadStall::start().await;
            let mut ended = Vec::new();
            for i in 1..=10 * OFFLOAD_READS {
                ended.push(Pulling::start(&file, &notify).await.ended);
                crate::runtime::yield_now().await;
                let out = i.min(OFFLOAD_READS);
                assert_eq!(slots(), (out, 0, out as isize), "after {i} connections");
                let live = ended.iter().filter(|e| !e.get()).count();
                assert_eq!(live, out, "tasks after {i} connections");
            }
            drop(stall);
            while ended.iter().any(|e| !e.get()) {
                notify.wait().await;
            }
            assert_eq!((slots().0, slots().1), (0, 0));
        });
    }

    /// 空きを渡された後に閉じた・落とされた待ちは、空きを次へ渡す
    #[cfg(unix)]
    #[test]
    fn f408_a_read_slot_passes_over_closed_waiters() {
        use std::future::Future;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let (file, notify) = (uncached_file(), crate::stream_channel::Notify::new());
            let mut taken: Vec<_> = (0..OFFLOAD_READS)
                .map(|_| ReadSlot::try_take().expect("a free slot"))
                .collect();
            assert!(ReadSlot::try_take().is_none());

            // 先頭は、空きを渡された後、動く前に落とす。2 番目は、動く前に受信端を閉じる
            let (tx, _rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            let mut dropped = Box::pin(ReadSlot::wait(&tx));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(dropped.as_mut().poll(&mut cx).is_pending());
            let closed = Pulling::start(&file, &notify).await;
            let next = Pulling::start(&file, &notify).await;
            assert_eq!(slots(), (OFFLOAD_READS, 3, 0));

            taken.pop();
            assert_eq!(slots().1, 2, "the first waiter owns the slot");
            drop(dropped);
            assert_eq!(slots().1, 1, "the second waiter owns the slot");
            let ended = Rc::clone(&closed.ended);
            drop(closed);
            crate::runtime::yield_now().await;
            assert!(ended.get());
            assert_eq!(slots().1, 0, "the third waiter owns the slot");
            assert_eq!(next.unit().await[..], b"Linux version"[..10]);
            assert_eq!(slots().0, OFFLOAD_READS - 1);
            taken.clear();
            assert_eq!(slots().0, 0);
        });
    }

    /// 空きを待つ間にページキャッシュに載った分は、空きを使わずに返す
    #[cfg(target_os = "linux")]
    #[test]
    fn f408_a_waiting_read_starts_over_from_the_page_cache() {
        use std::io::Write;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&[7; 100]).unwrap();
            let file = std::sync::Arc::new(file);
            let mut taken: Vec<_> = (0..OFFLOAD_READS)
                .map(|_| ReadSlot::try_take().expect("a free slot"))
                .collect();
            let (tx, _rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
            let gate = PullGate::new(100);
            // 途中まで（中身の違う 30 バイト）読めていた形
            let mut part = buf_get(100);
            part.resize(30, 1);
            let read = read_missed(&tx, &gate, &file, part, 0, 100, 30);
            let mut read = std::pin::pin!(read);
            assert!(futures::poll!(read.as_mut()).is_pending());
            assert_eq!(slots(), (OFFLOAD_READS, 1, 0));
            taken.pop();
            let buf = read.await.unwrap().unwrap();
            assert_eq!(buf[..], [7; 100]);
            assert_eq!(slots(), (OFFLOAD_READS - 1, 0, 1));
        });
    }

    /// 要求 → 許し → リセットを繰り返しても、offload の列で待つ・走っている読みは 1 接続に [`PULL_UNITS`] まで。読みが
    /// 終われば、接続へ通知が来て、次の許しが出る
    #[cfg(unix)]
    #[test]
    fn f408_reads_of_reset_streams_count_until_they_finish() {
        use std::sync::Arc;
        if !runtime_available() {
            return;
        }
        crate::runtime::block_on(async {
            let file = uncached_file();
            let stall = OffloadStall::start().await;

            let notify = crate::stream_channel::Notify::new();
            let mut conn = http2::Http2Connection::new(NullIo, Default::default());
            let mut streams: http2::stream::StreamIdMap<H2ActiveStream> = Default::default();
            let mut scratch = H2DriveScratch::default();
            let mut reads = Vec::new();
            for i in 0..20u32 {
                let id = 1 + 2 * i;
                conn.open_stream_for_test(id);
                let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
                let (file, task_notify) = (Arc::clone(&file), notify.clone());
                crate::runtime::spawn(async move {
                    send_file(&tx, &task_notify, &file, 0, 10).await;
                    task_notify.notify();
                });
                crate::runtime::yield_now().await;
                let crate::stream_channel::TryRecv::Item(H2RespMsg::Pull(gate)) = rx.try_recv()
                else {
                    panic!("the task must hand over its gate first");
                };
                scratch.pulls.push_back((id, Rc::clone(&gate)));
                streams.insert(id, pulling(rx, &gate));
                grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
                // 半分は、タスクが動く前（許しを取る前）にリセットする
                if i % 2 == 0 {
                    crate::runtime::yield_now().await;
                }
                streams.remove(&id);
                grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
                crate::runtime::yield_now().await;
                grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
                reads.push(gate);
                let queued = reads.iter().filter(|g| g.reading.get()).count();
                assert!(
                    queued <= PULL_UNITS,
                    "{queued} reads after {} resets",
                    i + 1
                );
            }
            assert_eq!(
                scratch.pulls.len(),
                PULL_UNITS,
                "the queued reads hold the units"
            );

            drop(stall);
            while reads.iter().any(|g| g.reading.get()) {
                notify.wait().await;
            }
            grant(&mut conn, &streams, &mut scratch, &notify).unwrap();
            assert!(
                scratch.pulls.is_empty(),
                "finished reads release their units"
            );
            assert_eq!(
                conn.conn_send_window(),
                65535,
                "the held windows are returned"
            );
        });
    }
}
