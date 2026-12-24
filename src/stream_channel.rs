//! # 単一スレッド・アクターモデル用の共有プリミティブ（HTTP/2 / HTTP/3 共通）
//!
//! HTTP/2・HTTP/3 のデータプレーンは、プロトコルコネクション（quiche / `Http2Connection`）を
//! 単一スレッドの**メインループ**が専有駆動し、per-stream の I/O（バックエンド往復・ファイル
//! 読み・WASM 実行等）を独立タスクへ切り出す **thread-per-core アクターモデル**で構成される。
//! 本モジュールは、この 2 アクターを **ロック・アトミックなしの単一スレッド非同期チャネル +
//! Notify** で接続するための共通プリミティブを提供する（元は [`crate::http3_stream`] に存在し、
//! HTTP/2 多重化（F-116）で共有するため抽出した）。
//!
//! - `Notify`: タスク → メインループの起床通知。メインループはソケット I/O 待機と本 Notify を
//!   同時に待つ（`select`）。タスクがレスポンスチャネルへ push した／リクエストチャネルを消費した
//!   際に `Notify::notify` を呼ぶと、メインループが起きて各ストリームを再駆動する。
//! - `channel`: 容量 `cap`（アイテム数）の有界 SPSC チャネル。`Rc``<``RefCell``>` ベースで
//!   **アトミック・ロックを一切使わない**（同一スレッド内の瞬間的 borrow のみ）。有界チャネルに
//!   より、クライアント遅延 → レスポンスチャネル満杯 → バックエンド read 停止、バックエンド遅延 →
//!   リクエストチャネル満杯 → 送信停止、という**バックプレッシャ**が双方向に自然伝播する。
//!   プロセスのヒープ保持は「並行ストリーム数 × 1 ストリームあたり有界バッファ」に収まり、
//!   **RSS は総ペイロードサイズに比例しない**。

#![cfg(any(feature = "http2", feature = "http3"))]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

// ============================================================================
// Notify — メインループを起こすための単一スレッド通知
// ============================================================================

struct NotifyInner {
    /// 通知済みフラグ（消費されるまで保持されるので取りこぼさない）。
    notified: bool,
    /// メインループ（待機側）の Waker。
    waker: Option<Waker>,
}

/// タスク → メインループの起床通知。
///
/// メインループはソケット I/O（HTTP/3 は UDP 受信、HTTP/2 は `wait_readable_fd`）を待ちつつ
/// 本 Notify も `select` する。タスクがレスポンスチャネルへ push した／リクエストチャネルを
/// 消費した際に [`notify`](Notify::notify) を呼ぶと、メインループが起きて各ストリームを再駆動する。
#[derive(Clone)]
pub struct Notify {
    inner: Rc<RefCell<NotifyInner>>,
}

impl Notify {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(NotifyInner {
                notified: false,
                waker: None,
            })),
        }
    }

    /// メインループを起こす。待機していなければフラグだけ立て、次回 `wait()` で即 Ready になる。
    pub fn notify(&self) {
        let waker = {
            let mut g = self.inner.borrow_mut();
            g.notified = true;
            g.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// 通知が来るまで（または既に来ていれば即座に）完了する Future を返す。
    ///
    /// 完了時にフラグを消費する。`select` の負け arm として drop されても副作用はない。
    pub async fn wait(&self) {
        poll_fn(|cx: &mut Context<'_>| {
            let mut g = self.inner.borrow_mut();
            if g.notified {
                g.notified = false;
                Poll::Ready(())
            } else {
                g.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// 単一スレッド SPSC 非同期チャネル（ロック・アトミックなし）
// ============================================================================

struct Shared<T> {
    queue: VecDeque<T>,
    cap: usize,
    sender_closed: bool,
    receiver_closed: bool,
    /// 受信端が [`Receiver::stop_reading`] で読むのをやめた（`receiver_closed` も立つ）
    #[cfg(feature = "http2")]
    receiver_stopped: bool,
    /// 送信端を [`Sender::finish`] で閉じた（drop だけで閉じたものは途中で切れた終わり。B-187）
    finished: bool,
    /// 受信端の持ち主（メインループ）が送信端の持ち主（要求のタスク）に代わってクライアントへ応えたステータス
    /// （0 = 応えていない）と本文の長さ（B-586）。u16 2 つは bool の後ろの詰め物に収まり、構造体は大きくならない
    answered_status: u16,
    answered_len: u16,
    recv_waker: Option<Waker>,
    send_waker: Option<Waker>,
}

/// チャネルの両端が、チャネルと同じ確保の中で共有する、使う側だけの状態（B-901: HTTP/3 の応答のチャネルの上流の見張り）。
/// 付けないチャネル（`()`。HTTP/2・要求の本文）は大きさも命令も増えない
pub trait Side: Default {
    /// 受信端が落ちた（チャネルの借用の外で呼ぶ）
    #[inline(always)]
    fn receiver_dropped(&self) {}
}

impl Side for () {}

struct Chan<T, S> {
    queue: RefCell<Shared<T>>,
    side: S,
}

/// 送信端。
pub struct Sender<T, S: Side = ()> {
    sh: Rc<Chan<T, S>>,
}

/// 受信端。
pub struct Receiver<T, S: Side = ()> {
    sh: Rc<Chan<T, S>>,
}

/// [`Sender::try_send`] の失敗種別。
pub enum TrySendError<T> {
    /// 容量上限（バックプレッシャ）。アイテムは返却される。
    Full(T),
    /// 受信端が閉じた（drop 済み、または `stop_reading` で読むのをやめた）。アイテムは破棄される（呼び出し側はすべて破棄していたので返さない）。
    Closed,
}

/// [`Sender::send`] の失敗: 受信端が閉じた（drop 済み、または `stop_reading` で読むのをやめた。アイテムは破棄される）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendClosed;

/// [`Receiver::try_recv`] の結果。
pub enum TryRecv<T> {
    /// アイテムを取り出した。
    Item(T),
    /// 今は空（送信端は生存）。
    Empty,
    /// 送信端が閉じ、キューも空（= EOF）。
    Closed,
}

/// 容量 `cap`（アイテム数）の有界チャネルを作る。
pub fn channel<T>(cap: usize) -> (Sender<T>, Receiver<T>) {
    channel_with_side(cap)
}

/// [`channel`] に、同じ確保に相乗りする状態 `S` を付けたもの
#[inline(always)]
pub(crate) fn channel_with_side<T, S: Side>(cap: usize) -> (Sender<T, S>, Receiver<T, S>) {
    let sh = Rc::new(Chan {
        queue: RefCell::new(Shared {
            queue: VecDeque::new(),
            cap,
            sender_closed: false,
            receiver_closed: false,
            #[cfg(feature = "http2")]
            receiver_stopped: false,
            finished: false,
            answered_status: 0,
            answered_len: 0,
            recv_waker: None,
            send_waker: None,
        }),
        side: S::default(),
    });
    (Sender { sh: sh.clone() }, Receiver { sh })
}

impl<T, S: Side> Sender<T, S> {
    /// 非ブロッキング送信。容量満杯なら [`TrySendError::Full`]。
    pub fn try_send(&self, item: T) -> Result<(), TrySendError<T>> {
        let waker = {
            let mut s = self.sh.queue.borrow_mut();
            if s.receiver_closed {
                drop(item);
                return Err(TrySendError::Closed);
            }
            if s.queue.len() >= s.cap {
                return Err(TrySendError::Full(item));
            }
            s.queue.push_back(item);
            s.recv_waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
        Ok(())
    }

    /// 受信端が閉じたか（drop 済み、または `stop_reading` で読むのをやめた。以後の送信はすべて `Closed` になる）。
    pub fn is_closed(&self) -> bool {
        self.sh.queue.borrow().receiver_closed
    }

    /// 受信端が [`Receiver::stop_reading`] で読むのをやめたか（drop で閉じただけなら偽）
    #[cfg(feature = "http2")]
    pub(crate) fn receiver_stopped(&self) -> bool {
        self.sh.queue.borrow().receiver_stopped
    }

    /// キューが容量上限に達しているか（バックプレッシャ判定）。
    pub fn is_full(&self) -> bool {
        let s = self.sh.queue.borrow();
        s.queue.len() >= s.cap
    }

    /// 容量に空きがある（または受信端が閉じた）なら `Ready`。満杯なら `cx` の Waker を登録して
    /// `Pending`（受信側が 1 つ取り出すと起こされる）。送信はしない。
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut s = self.sh.queue.borrow_mut();
        if s.receiver_closed || s.queue.len() < s.cap {
            Poll::Ready(())
        } else {
            s.send_waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    /// 受信端が閉じたら `Ready`。それまでは `cx` の Waker を登録して `Pending`（[`Receiver::wake_sender`] と、受信側が 1 つ
    /// 取り出したときにも起こされる。呼び出し側は待っている条件を見直す）。
    pub(crate) fn poll_closed(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut s = self.sh.queue.borrow_mut();
        if s.receiver_closed {
            Poll::Ready(())
        } else {
            s.send_waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    /// 容量が空くまで待ってから送信する。受信端が閉じていれば `Err(SendClosed)`。
    pub async fn send(&self, item: T) -> Result<(), SendClosed> {
        let mut item = Some(item);
        poll_fn(|cx: &mut Context<'_>| {
            let waker = {
                let mut s = self.sh.queue.borrow_mut();
                if s.receiver_closed {
                    return Poll::Ready(Err(SendClosed));
                }
                if s.queue.len() < s.cap {
                    s.queue
                        .push_back(item.take().expect("send polled after completion"));
                    s.recv_waker.take()
                } else {
                    s.send_waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            };
            if let Some(w) = waker {
                w.wake();
            }
            Poll::Ready(Ok(()))
        })
        .await
    }
}

impl<T, S: Side> Sender<T, S> {
    /// 送信を終えて閉じる（受信側の [`Receiver::is_cut_off`] が `false` になる）。drop だけで閉じると
    /// 途中で切れた終わりとして扱う（要求本文の中継で、クライアントのリセット・切断を正常な終わりと
    /// 区別するため。B-187）。
    pub fn finish(self) {
        self.sh.queue.borrow_mut().finished = true;
    }

    /// 受信端の持ち主が [`Receiver::set_answered`] でクライアントへ応えたなら、その (ステータス, 本文の長さ)。
    /// 送信端の持ち主（要求のタスク）が、終わるときに 1 回見る（B-586。受信端が応えていれば、タスクの応答は
    /// クライアントへ届いていない）
    pub fn answered(&self) -> Option<(u16, u64)> {
        let s = self.sh.queue.borrow();
        (s.answered_status != 0).then_some((s.answered_status, u64::from(s.answered_len)))
    }
}

#[cfg(feature = "http3")]
impl<T, S: Side> Sender<T, S> {
    /// 両端で共有する状態
    #[inline]
    pub(crate) fn side(&self) -> &S {
        &self.sh.side
    }
}

#[cfg(feature = "http3")]
impl<T, S: Side> Receiver<T, S> {
    /// 両端で共有する状態
    #[inline]
    pub(crate) fn side(&self) -> &S {
        &self.sh.side
    }

    /// 送信端が次を積めない（受け取る側が遅い）
    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        let s = self.sh.queue.borrow();
        s.queue.len() >= s.cap
    }

    /// 先頭の項目を取り出さずに見る。空なら `None`
    pub(crate) fn peek<R>(&self, see: impl FnOnce(&T) -> R) -> Option<R> {
        self.sh.queue.borrow().queue.front().map(see)
    }

    /// `try_recv` で取り出した項目（の残り）を先頭へ戻す。送信端がもう閉じたチャネルで使う（生きていれば、取り出した時に
    /// 空きを知らせた送信端が先に積み、容量を超える）
    pub(crate) fn put_back(&self, item: T) {
        let mut s = self.sh.queue.borrow_mut();
        debug_assert!(s.sender_closed);
        s.queue.push_front(item);
    }
}

impl<T, S: Side> Drop for Sender<T, S> {
    fn drop(&mut self) {
        let waker = {
            let mut s = self.sh.queue.borrow_mut();
            s.sender_closed = true;
            s.recv_waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl<T, S: Side> Receiver<T, S> {
    /// 非ブロッキング受信。
    pub fn try_recv(&self) -> TryRecv<T> {
        self.try_recv_inline()
    }

    /// [`Self::try_recv`] と同じで、呼び出し側へ必ず展開する。HTTP/3 の応答の書き出し（`drive_response_flush`）は
    /// 1 回の駆動と urgency ごとの駆動（F-360）の 2 か所へ展開されるので、普通の展開の判断ではここが関数として残る
    #[inline(always)]
    pub fn try_recv_inline(&self) -> TryRecv<T> {
        let (item, waker) = {
            let mut s = self.sh.queue.borrow_mut();
            match s.queue.pop_front() {
                Some(x) => (Some(x), s.send_waker.take()),
                None => {
                    if s.sender_closed {
                        return TryRecv::Closed;
                    }
                    return TryRecv::Empty;
                }
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
        // item は Some 確定。
        TryRecv::Item(item.unwrap())
    }

    /// 待っている送信端を起こす（[`Sender::poll_closed`] で待つ側へ、チャネルの外の条件が変わったことを知らせる）。
    #[cfg(feature = "http2")]
    pub(crate) fn wake_sender(&self) {
        let waker = self.sh.queue.borrow_mut().send_waker.take();
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// 受信端を持ったまま、もう読まないと決める（B-1047）。キューの残りを捨て、以後の送信は `Closed` になる。
    #[cfg(feature = "http2")]
    pub(crate) fn stop_reading(&self) {
        let (rest, waker) = {
            let mut s = self.sh.queue.borrow_mut();
            s.receiver_closed = true;
            s.receiver_stopped = true;
            (std::mem::take(&mut s.queue), s.send_waker.take())
        };
        drop(rest);
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// 送信端が閉じていて、キューに残りが無いか（= 次の `try_recv` は `Closed`）。
    ///
    /// 最後の断片を送るときに終端（fin / END_STREAM）を同じ送出へ載せるための先読みに使う。
    pub fn is_finished(&self) -> bool {
        let s = self.sh.queue.borrow();
        s.sender_closed && s.queue.is_empty()
    }

    /// 今、次の項目を待っているか（空のキューを poll した後で、まだ何も届いていない）。受け取った項目を処理している間は偽。
    #[cfg(feature = "mesh")]
    pub(crate) fn is_awaited(&self) -> bool {
        self.sh.queue.borrow().recv_waker.is_some()
    }

    /// 受信端の持ち主（メインループ）が、送信端の持ち主（要求のタスク）に代わってクライアントへ応えたことを記す
    /// （HTTP/2 の本文の上限の 413。タスクは [`Sender::answered`] で読んで、アクセスログ・メトリクスに記録する。
    /// B-586）。`body_len` は送った本文の長さ（u16 を超える分は切り詰める）
    pub fn set_answered(&self, status: u16, body_len: usize) {
        let mut s = self.sh.queue.borrow_mut();
        s.answered_status = status;
        s.answered_len = u16::try_from(body_len).unwrap_or(u16::MAX);
    }

    /// 送信端が [`Sender::finish`] を呼ばずに閉じたか（途中で切れた終わり。B-187）。
    pub fn is_cut_off(&self) -> bool {
        let s = self.sh.queue.borrow();
        s.sender_closed && !s.finished
    }

    /// 送信端が [`Sender::finish`] で閉じていて、キューに残りが無いか（[`Self::is_finished`] と違い、途中で切れた終わりを
    /// 終わりと答えない。読む量は同じ。B-771）。
    #[cfg(feature = "http2")]
    pub(crate) fn is_finished_cleanly(&self) -> bool {
        let s = self.sh.queue.borrow();
        s.finished && s.queue.is_empty()
    }

    /// アイテムが来るまで待つ。送信端が閉じてキューも空なら `None`。
    pub async fn recv(&self) -> Option<T> {
        poll_fn(|cx: &mut Context<'_>| self.poll_recv(cx)).await
    }

    /// [`recv`](Self::recv) の poll 版。空なら `cx` の Waker を登録して `Pending`。
    ///
    /// 複数のチャネルと他の I/O をまとめて 1 つの `poll_fn` で待つ側（F-174 の上流
    /// HTTP/2 アクター）が使う。
    pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.poll_recv_or(cx, || None)
    }

    /// [`poll_recv`](Self::poll_recv) と同じで、送信端が [`Sender::finish`] を呼ばずに閉じていたら（途中で切れた終わり）、
    /// キューを読み切った後に `None` でなく `cut_off()` を返す（B-771）。印を読むのは終わりに達したときだけで、アイテムを
    /// 受け取る経路は変わらない。
    #[inline(always)]
    pub(crate) fn poll_recv_or(
        &self,
        cx: &mut Context<'_>,
        cut_off: impl FnOnce() -> Option<T>,
    ) -> Poll<Option<T>> {
        let (item, waker) = {
            let mut s = self.sh.queue.borrow_mut();
            match s.queue.pop_front() {
                Some(x) => (x, s.send_waker.take()),
                None => {
                    if s.sender_closed {
                        return Poll::Ready(if s.finished { None } else { cut_off() });
                    }
                    s.recv_waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
        Poll::Ready(Some(item))
    }
}

impl<T, S: Side> Drop for Receiver<T, S> {
    fn drop(&mut self) {
        let waker = {
            let mut s = self.sh.queue.borrow_mut();
            s.receiver_closed = true;
            s.send_waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
        self.sh.side.receiver_dropped();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同一スレッドで Future を 1 つ実行する最小ランタイム（テスト用）。
    fn block_on<F: std::future::Future>(mut fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => {} // テストでは Pending を即リトライ（busy）しない設計のもののみ使用。
            }
        }
    }

    #[test]
    fn channel_try_send_recv_roundtrip() {
        let (tx, rx) = channel::<u32>(2);
        assert!(tx.try_send(1).is_ok());
        assert!(tx.try_send(2).is_ok());
        // 容量超過。
        assert!(matches!(tx.try_send(3), Err(TrySendError::Full(3))));
        assert!(matches!(rx.try_recv(), TryRecv::Item(1)));
        assert!(matches!(rx.try_recv(), TryRecv::Item(2)));
        assert!(matches!(rx.try_recv(), TryRecv::Empty));
        // 容量が空いたので送れる。
        assert!(tx.try_send(3).is_ok());
        assert!(matches!(rx.try_recv(), TryRecv::Item(3)));
    }

    #[test]
    fn channel_sender_drop_signals_eof() {
        let (tx, rx) = channel::<u32>(4);
        assert!(tx.try_send(7).is_ok());
        drop(tx);
        assert!(matches!(rx.try_recv(), TryRecv::Item(7)));
        // 送信端 drop 後、キュー空 → Closed（EOF）。
        assert!(matches!(rx.try_recv(), TryRecv::Closed));
    }

    #[test]
    fn channel_receiver_drop_blocks_send() {
        let (tx, rx) = channel::<u32>(1);
        drop(rx);
        assert!(matches!(tx.try_send(1), Err(TrySendError::Closed)));
    }

    #[test]
    fn channel_async_send_recv() {
        // 容量 1。send→recv→send→recv を単一スレッドで交互に進める。
        let (tx, rx) = channel::<u32>(1);
        block_on(async {
            tx.send(10).await.unwrap();
            assert_eq!(rx.recv().await, Some(10));
            tx.send(20).await.unwrap();
            assert_eq!(rx.recv().await, Some(20));
            drop(tx);
            assert_eq!(rx.recv().await, None);
        });
    }

    /// B-1047: 読むのをやめると、残りは捨て、以後の送りは `Closed`。受信端を落としただけでは、読むのをやめた印は立たない
    #[cfg(feature = "http2")]
    #[test]
    fn b1047_stop_reading_discards_the_rest_and_closes_the_sender() {
        let item = Rc::new(());
        let (tx, rx) = channel::<Rc<()>>(2);
        assert!(tx.try_send(item.clone()).is_ok());
        assert!(!tx.is_closed());
        assert!(!tx.receiver_stopped());
        rx.stop_reading();
        assert_eq!(Rc::strong_count(&item), 1);
        assert!(tx.is_closed());
        assert!(tx.receiver_stopped());
        assert!(matches!(
            tx.try_send(item.clone()),
            Err(TrySendError::Closed)
        ));
        assert!(matches!(rx.try_recv(), TryRecv::Empty));

        let (tx, rx) = channel::<u32>(1);
        drop(rx);
        assert!(tx.is_closed());
        assert!(!tx.receiver_stopped());
    }

    /// B-771: `finish` で閉じた終わりだけが正常な終わり。drop だけで閉じたら、残りを読み切った後に `cut_off` の値が返る
    #[cfg(feature = "http2")]
    #[test]
    fn poll_recv_or_tells_a_cut_off_end_from_a_finished_one() {
        let mut cx = Context::from_waker(Waker::noop());
        for finish in [true, false] {
            let (tx, rx) = channel::<u32>(2);
            assert!(rx.poll_recv_or(&mut cx, || Some(9)).is_pending());
            assert!(tx.try_send(1).is_ok());
            if finish {
                tx.finish();
            } else {
                drop(tx);
            }
            assert!(!rx.is_finished_cleanly());
            assert_eq!(rx.poll_recv_or(&mut cx, || Some(9)), Poll::Ready(Some(1)));
            assert!(rx.is_finished());
            assert_eq!(rx.is_finished_cleanly(), finish);
            let end = if finish { None } else { Some(9) };
            assert_eq!(rx.poll_recv_or(&mut cx, || Some(9)), Poll::Ready(end));
            assert_eq!(rx.poll_recv(&mut cx), Poll::Ready(None));
        }
    }

    /// B-586: 受信端が記した応答は、受信端を捨てた後も送信端から読める（メインループはストリームを除いてから
    /// タスクが終わる）。記していなければ `None`
    #[test]
    fn answered_outlives_the_receiver() {
        let (tx, rx) = channel::<u32>(1);
        assert_eq!(tx.answered(), None);
        rx.set_answered(413, 24);
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(tx.answered(), Some((413, 24)));
        let (tx, rx) = channel::<u32>(1);
        rx.set_answered(413, 1 << 20);
        assert_eq!(tx.answered(), Some((413, u64::from(u16::MAX))));
    }

    #[test]
    fn notify_sets_and_consumes_flag() {
        let n = Notify::new();
        n.notify();
        // 既に通知済みなら wait は即完了。
        block_on(n.wait());
        // 消費済み: 再 notify するまで Pending（busy ループ回避のためここでは検証のみ）。
        assert!(!n.inner.borrow().notified);
    }
}
