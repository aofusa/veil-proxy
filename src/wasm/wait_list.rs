//! 使い回すインスタンスを待つ人の列（先着順。[`super::resident`]）。ワーカーのスレッドの中だけで使う。
//!
//! 並ぶ・抜ける・先頭を取り出すのは、どれも列の長さに依らない。過負荷のワーカーでは、並んだ全員がほぼ同時に抜ける
//! （待つ時間の上限・クライアントの切断）ので、抜ける 1 人ごとに列を見ると、列の長さの 2 乗の仕事でワーカーが止まり、Wasm を
//! 使わない要求まで待たせる。
//!
//! 席（1 人分の場所）は配列に置き、並び順を席の番号でつなぐ。抜けた席は次に並ぶ人が使うので、1 人ごとの確保は無く、配列は
//! 同時に待った人の数の最大より伸びない。
//!
//! 列を借りている間に、[`Waker`] を起こさない・落とさない（起こした先・落とした先から、ここへ戻って来得る）。

use std::cell::RefCell;
use std::task::Waker;

/// 席の番号の「無い」
const NONE: usize = usize::MAX;

/// 待つ人の列。席は、並んだ人が [`WaitList::leave`] で返すまで、その人のもの（起こされて列から外れた後も）
pub(super) struct WaitList(RefCell<Seats>);

struct Seats {
    seats: Vec<Seat>,
    /// 列の先頭・末尾
    first: usize,
    last: usize,
    /// 空いた席（[`Seat::next`] でつなぐ）
    free: usize,
    /// 席を見た回数（列の長さに依らないことの試験）
    #[cfg(test)]
    visits: usize,
}

struct Seat {
    /// 列に並んでいる間だけ在る
    waker: Option<Waker>,
    prev: usize,
    next: usize,
}

impl Seats {
    fn seat(&mut self, key: usize) -> &mut Seat {
        #[cfg(test)]
        {
            self.visits += 1;
        }
        &mut self.seats[key]
    }

    /// 席を列の末尾につなぐ
    fn link(&mut self, key: usize, waker: Waker) {
        let last = std::mem::replace(&mut self.last, key);
        *self.seat(key) = Seat {
            waker: Some(waker),
            prev: last,
            next: NONE,
        };
        if last == NONE {
            self.first = key;
        } else {
            self.seat(last).next = key;
        }
    }

    /// 席を列から外す（並んでいなければ何もしない）
    fn unlink(&mut self, key: usize) -> Option<Waker> {
        let seat = self.seat(key);
        let waker = seat.waker.take()?;
        let (prev, next) = (seat.prev, seat.next);
        if prev == NONE {
            self.first = next;
        } else {
            self.seat(prev).next = next;
        }
        if next == NONE {
            self.last = prev;
        } else {
            self.seat(next).prev = prev;
        }
        Some(waker)
    }
}

impl WaitList {
    pub(super) const fn new() -> Self {
        Self(RefCell::new(Seats {
            seats: Vec::new(),
            first: NONE,
            last: NONE,
            free: NONE,
            #[cfg(test)]
            visits: 0,
        }))
    }

    /// 末尾に並ぶ。返した席は [`Self::leave`] で返す
    pub(super) fn join(&self, waker: &Waker) -> usize {
        let waker = waker.clone();
        let mut l = self.0.borrow_mut();
        let key = if l.free == NONE {
            l.seats.push(Seat {
                waker: None,
                prev: NONE,
                next: NONE,
            });
            l.seats.len() - 1
        } else {
            let key = l.free;
            l.free = l.seat(key).next;
            key
        };
        l.link(key, waker);
        key
    }

    /// 起こす先を替える。並んだままなら順番は変わらず、列から外れていれば末尾に並び直す
    pub(super) fn refresh(&self, key: usize, waker: &Waker) {
        if super::resident::mutant(86) {
            return;
        }
        let queued = match self.0.borrow_mut().seat(key).waker.as_ref() {
            Some(w) if w.will_wake(waker) => return,
            w => w.is_some(),
        };
        let waker = waker.clone();
        let mut l = self.0.borrow_mut();
        if queued {
            let old = l.seat(key).waker.replace(waker);
            drop(l);
            drop(old);
        } else {
            if !super::resident::mutant(85) {
                l.link(key, waker);
            }
        }
    }

    pub(super) fn pop_back(&self) -> Option<(usize, Waker)> {
        let mut l = self.0.borrow_mut();
        let key = l.last;
        if key == NONE {
            return None;
        }
        l.unlink(key).map(|waker| (key, waker))
    }

    /// 列から抜けて、席を返す
    pub(super) fn leave(&self, key: usize) {
        let mut l = self.0.borrow_mut();
        if super::resident::mutant(78) {
            let mut k = l.first;
            while k != NONE {
                k = l.seat(k).next;
            }
        }
        let waker = l.unlink(key);
        if !super::resident::mutant(84) {
            let free = std::mem::replace(&mut l.free, key);
            l.seat(key).next = free;
        }
        drop(l);
        drop(waker);
    }

    /// 先頭の人（列に残す）
    pub(super) fn front(&self) -> Option<(usize, Waker)> {
        let l = self.0.borrow();
        let waker = l.seats.get(l.first)?.waker.clone()?;
        Some((l.first, waker))
    }

    /// 先頭の人を列から外す（席は、その人が返すまで残る）
    pub(super) fn pop_front(&self) -> Option<(usize, Waker)> {
        let mut l = self.0.borrow_mut();
        let key = l.first;
        if key == NONE {
            return None;
        }
        l.unlink(key).map(|waker| (key, waker))
    }

    /// 全員を列から外して起こす
    pub(super) fn wake_all(&self) {
        while let Some((_, waker)) = self.pop_front() {
            waker.wake();
        }
    }
}

/// 列の様子（試験用）
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stats {
    /// 並んでいる人の数
    pub(super) queued: usize,
    /// 席の数（空いたものを含む）
    pub(super) seats: usize,
    /// 席を見た回数
    pub(super) visits: usize,
}

#[cfg(test)]
impl WaitList {
    pub(super) fn stats(&self) -> Stats {
        let l = self.0.borrow();
        Stats {
            queued: l.seats.iter().filter(|s| s.waker.is_some()).count(),
            seats: l.seats.len(),
            visits: l.visits,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// 起こされた回数を数える
    struct Count(AtomicUsize);

    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 並ぶ・抜ける・取り出す・並び直すをどう混ぜても、先着順の列と同じで、席は同時に持った数より増えない
    #[test]
    pub(crate) fn f425_the_wait_list_is_a_queue() {
        let list = WaitList::new();
        let waker = Waker::noop();
        let mut queue: VecDeque<usize> = VecDeque::new();
        // 取り出された後、まだ席を返していない人
        let mut popped: Vec<usize> = Vec::new();
        let (mut peak, mut state) = (0, 1u32);
        for _ in 0..20_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (state >> 16) as usize;
            match r % 8 {
                0..=2 => {
                    let key = list.join(waker);
                    assert!(!queue.contains(&key) && !popped.contains(&key));
                    queue.push_back(key);
                }
                3 | 4 if !queue.is_empty() => {
                    let key = queue.remove(r / 8 % queue.len()).unwrap();
                    list.leave(key);
                }
                5 => {
                    assert_eq!(list.front().map(|f| f.0), queue.front().copied());
                    let key = list.pop_front().map(|f| f.0);
                    assert_eq!(key, queue.pop_front());
                    popped.extend(key);
                }
                6 if !popped.is_empty() => {
                    let key = popped.swap_remove(r / 8 % popped.len());
                    list.leave(key);
                }
                7 if !popped.is_empty() => {
                    let key = popped.swap_remove(r / 8 % popped.len());
                    list.refresh(key, waker);
                    queue.push_back(key);
                }
                _ => {}
            }
            peak = peak.max(queue.len() + popped.len());
            let stats = list.stats();
            assert_eq!((stats.queued, stats.seats), (queue.len(), peak));
        }
        assert!(peak > 8);
    }

    /// 並んだまま起こす先を替えても順番は変わらず、新しい方だけが起こされる
    #[test]
    pub(crate) fn f425_a_waiter_can_change_its_waker() {
        let counts: Vec<_> = (0..3).map(|_| Arc::new(Count(0.into()))).collect();
        let wakers: Vec<_> = counts.iter().cloned().map(Waker::from).collect();
        let list = WaitList::new();
        let (a, b) = (list.join(&wakers[0]), list.join(&wakers[1]));
        list.refresh(a, &wakers[2]);
        assert_eq!(list.front().map(|f| f.0), Some(a));
        list.wake_all();
        let woken: Vec<_> = counts.iter().map(|c| c.0.load(Ordering::Relaxed)).collect();
        assert_eq!(woken, [0, 1, 1]);
        list.leave(b);
        list.leave(a);
        assert_eq!(list.stats().queued, 0);
        drop(wakers);
        assert!(
            counts.iter().all(|c| Arc::strong_count(c) == 1),
            "a seat kept a waker"
        );
    }
}
