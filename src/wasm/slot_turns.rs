//! インスタンスの枠（`total_memories`）を待つ順番（B-1067）。
//!
//! 使い回さないインスタンスは、ゲストが譲っている間も枠を持つ。譲ったゲストはワーカーの列の後ろへ回るので、その前に在る新しい
//! 要求が次々にインスタンスを作ると、1 つも終わらないまま枠が尽き、枠を待つ要求は約 127 ms で断られる。枠を空けるのは
//! そのワーカーの CPU だけなので、始める数を増やしても速くはならない。
//!
//! 1 度枠が尽きたエンジンでは、譲ったゲストをワーカー 1 つの取り分（枠の数 ÷ ワーカーの数）だけ抱えたワーカーは、ゲストが 1 つ
//! 終わるまで次のインスタンスを作らずに、先着順で待つ。どのワーカーも取り分を超えないので、譲りだけでは枠が尽きない。枠の
//! 尽きた事の無いエンジンでは、何も待たない（始める数を限らない）。
//!
//! 待つのは譲ったゲスト（すぐに走れるもの）が在る間だけ。`proxy_http_call` の応答を待つインスタンスは数えないので、それで枠が
//! 尽きた時は、今までどおり約 127 ms で断る。
//!
//! 起こし忘れない理由: 列に人が居て、譲ったゲストが取り分より少ない時は、先頭の人が起こされている。譲ったゲストが減るのは
//! [`Yielded`] が落ちる時だけで、そこで先頭を起こす。先頭が抜ける（始める・時間切れ・要求が落ちる）時は、次の先頭を起こす。

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Instant;

use super::resident::QueueWait;
use super::wait_list::WaitList;

thread_local! {
    /// このワーカーの、譲ってからまだ終わっていないゲストのフューチャの数
    static YIELDED: Cell<usize> = const { Cell::new(0) };
    /// 枠を待つ人の列
    static LINE: WaitList = const { WaitList::new() };
}

/// ゲストのフューチャ（[`super::metering::drive_guest`]）が 1 度でも譲ったかの印。落ちた時に [`YIELDED`] から外す
pub(super) struct Yielded(bool);

impl Yielded {
    pub(super) const fn new() -> Self {
        Self(false)
    }

    /// 譲った（2 回目からは何もしない）
    pub(super) fn note(&mut self) {
        if !std::mem::replace(&mut self.0, true) {
            YIELDED.with(|n| n.set(n.get() + 1));
        }
    }
}

impl Drop for Yielded {
    #[inline]
    fn drop(&mut self) {
        if self.0 {
            guest_ended();
        }
    }
}

/// 譲ったゲストが終わったか、落とされた（スレッドローカルの破棄の中でも呼ばれ得る）
#[cold]
#[inline(never)]
fn guest_ended() {
    let _ = YIELDED.try_with(|n| n.set(n.get().saturating_sub(1)));
    wake_first();
}

/// 列の先頭の人を起こす（列には残す。始めてよいかは、起きた所で見る）
fn wake_first() {
    // 起こす間、列を借りない
    if let Ok(Some((_, waker))) = LINE.try_with(WaitList::front) {
        waker.wake();
    }
}

/// 1 つのエンジンの、枠の取り分と、枠が尽きた事の印
pub(super) struct SlotTurns {
    /// ワーカー 1 つの取り分（1 以上）
    share: usize,
    /// 枠が尽きた事が在る（立てるのは 1 度だけ）
    ran_out: AtomicBool,
}

impl SlotTurns {
    /// `threads` は要求の段を走らせるワーカーの数（分からなければ 0）
    pub(super) fn new(slots: usize, threads: usize) -> Self {
        Self {
            share: (slots / threads.max(1)).max(1),
            ran_out: AtomicBool::new(false),
        }
    }

    /// 枠が尽きた
    pub(super) fn note_ran_out(&self) {
        if !self.ran_out.load(Ordering::Relaxed) {
            self.ran_out.store(true, Ordering::Relaxed);
        }
    }

    /// 新しいインスタンスを作る前に、順番を待つか
    #[inline]
    pub(super) fn must_wait(&self) -> bool {
        self.ran_out.load(Ordering::Relaxed)
            && self.share == usize::MAX
            && (YIELDED.with(Cell::get) >= self.share || !LINE.with(WaitList::is_empty))
    }

    /// 順番を待つ。`left` を過ぎたら、待たずに枠を取りに行く（以後は待たない）
    pub(super) async fn wait(&self, left: &mut QueueWait) {
        if left.0.is_zero() {
            return;
        }
        let since = Instant::now();
        let turn = Turn {
            share: self.share,
            seat: None,
        };
        let _ = crate::runtime::time::timeout(left.0, turn).await;
        left.0 = left.0.saturating_sub(since.elapsed());
    }
}

/// [`SlotTurns::wait`]
struct Turn {
    share: usize,
    /// 列の席（並んでから落ちるまで）
    seat: Option<usize>,
}

impl Future for Turn {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let free = YIELDED.with(Cell::get) < self.share;
        LINE.with(|line| {
            let first = line.front().map(|f| f.0);
            if free && first == self.seat {
                return Poll::Ready(());
            }
            match self.seat {
                Some(seat) => line.refresh(seat, cx.waker()),
                None => self.seat = Some(line.join(cx.waker())),
            }
            Poll::Pending
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(seat) = self.seat {
            let _ = LINE.try_with(|line| line.leave(seat));
            wake_first();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 順番を待つ人と、起こされた回数
    struct Waiting(Pin<Box<Turn>>, Arc<Count>);

    impl Waiting {
        fn new(share: usize) -> Self {
            Self(
                Box::pin(Turn { share, seat: None }),
                Arc::new(Count(AtomicUsize::new(0))),
            )
        }

        fn starts(&mut self) -> bool {
            let waker = Waker::from(self.1.clone());
            let r = self.0.as_mut().poll(&mut Context::from_waker(&waker));
            r.is_ready()
        }

        fn woken(&self) -> usize {
            self.1 .0.swap(0, Ordering::Relaxed)
        }
    }

    fn yielded() -> Yielded {
        let mut y = Yielded::new();
        y.note();
        y.note();
        y
    }

    /// 取り分まで譲ったゲストが在る間は待ち、1 つ終わるごとに先着順で始める。始めた人が抜けると次の人を起こす
    #[test]
    fn b1067_turns_are_taken_in_order_as_guests_end() {
        let (a, b) = (yielded(), yielded());
        assert_eq!(YIELDED.with(Cell::get), 2);
        let (mut first, mut second) = (Waiting::new(2), Waiting::new(2));
        assert!(!first.starts() && !second.starts());
        drop(a);
        assert_eq!((first.woken(), second.woken()), (1, 0));
        // 起こされていない人・後から来た人は、先頭を抜かない
        assert!(!second.starts() && !Waiting::new(2).starts());
        assert!(first.starts());
        // 始めたゲストが譲ると、次の人はまだ待つ
        let c = yielded();
        drop(first);
        assert_eq!(second.woken(), 1);
        assert!(!second.starts());
        drop((b, c));
        assert!(second.woken() > 0 && second.starts());
        drop(second);
        assert!(LINE.with(WaitList::is_empty));
        assert_eq!(YIELDED.with(Cell::get), 0);
    }

    /// 起こされた先頭が、始めずに落ちても、次の人が起きる
    #[test]
    fn b1067_a_dropped_waiter_passes_its_turn_on() {
        let guest = yielded();
        let (mut first, mut second) = (Waiting::new(1), Waiting::new(1));
        assert!(!first.starts() && !second.starts());
        drop(guest);
        assert_eq!((first.woken(), second.woken()), (1, 0));
        drop(first);
        assert_eq!(second.woken(), 1);
        assert!(second.starts());
    }

    /// 枠が尽きた事の無いエンジンでは、譲ったゲストがいくつ在っても待たない
    #[test]
    fn b1067_nobody_waits_until_the_slots_run_out() {
        let guests: Vec<_> = (0..8).map(|_| yielded()).collect();
        let turns = SlotTurns::new(8, 4);
        assert_eq!(turns.share, 2);
        assert!(!turns.must_wait());
        turns.note_ran_out();
        assert!(turns.must_wait());
        drop(guests);
        assert!(!turns.must_wait());
        assert_eq!(SlotTurns::new(1, 64).share, 1);
        assert_eq!(SlotTurns::new(128, 0).share, 128);
    }
}
