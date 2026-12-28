//! インスタンスの枠（`total_memories`）が尽きた時の待ち（B-1067）。
//!
//! 使い回さないインスタンスは、ゲストが譲っている間も枠を持つ。譲ったゲストはワーカーの列の後ろへ回るので、その前に在る新しい
//! 要求が次々にインスタンスを作ると、1 つも終わらないまま枠が尽きる。その枠を空けるのはこのワーカーの CPU だけなので、
//! 眠ってやり直す回数を決めて断るのでなく、枠が返るのを先着順で待つ。
//!
//! # 形
//!
//! 枠を取れなかった人だけが、ワーカーの列に並ぶ。列が空なら、誰も待たずにすぐ作る（枠が尽きた事を覚えない）。列に人が居る間に
//! 来た人は、後ろに並ぶ。作りに行くのは列の先頭だけで、失敗しても席を持ったまま次のきっかけを待つ（[`SlotWait::next_try`]）:
//!
//! | きっかけ | 先頭が作りに行く時 |
//! |---|---|
//! | このワーカーのインスタンスが枠を返した（[`Cue::Freed`]） | 走れるものが取り分より少なければすぐ。多ければ [`IDLE`] の後 |
//! | 前の人が、空いていた枠を取れた（[`Cue::Idle`]） | すぐ |
//! | 眠りの満了 | 前の失敗か、先頭になってから 1・2・4・4…ms |
//! | 待つ時間の上限（[`QueueWait`]。999 ms） | 列を抜けて、眠り 7 回（約 127 ms）までやり直す（先頭でなくても） |
//!
//! ランタイムの駆動の無いスレッド（tick・キューの通知・gRPC のコールバックのスレッド）は、列に並ばず、スレッドを眠らせて
//! 同じ 7 回（約 127 ms）だけやり直す（B-1299）。
//!
//! 「走れるもの」= 枠を持つインスタンスのうち、外の応答を待っていないもの。1 つのスレッドの中では、いま走っているタスクの他は、
//! 譲ったゲストだけである。使い回すインスタンスは、足してある別の枠を使うので数えない。
//!
//! # 守ること
//!
//! - **きっかけ無しにやり直さない。** 失敗すると、きっかけを消してから待つ。1 つの作成の失敗は、初めの 1 回・眠り 約 250 回（待つ
//!   時間の上限が限る）・枠が返った時 [`MAX_CUED`] 回・上限の時の 1 回と、列を抜けた後の 7 回まで。wasmtime は失敗した作成もストアの
//!   インスタンスの数（上限 10,000）に数えるので、桁を離しておく。
//! - **枠が空いていれば待たない。** 列の無い時は何も見ない。並んでいる間に空いた枠は、眠りの満了で見つけ、取れている間は次の人が
//!   続けて取る（[`Cue::Idle`]）。
//! - **起こし忘れない。** [`SlotWait::next_try`] の答えが早まるのは、きっかけが立つ・走れるものが減る・先頭が替わる時だけで、その
//!   全部（[`SlotHold`] の破棄・[`Outside::enter`]・[`SlotWait::leave`]）で先頭を起こす。先頭はいつもタイマーも持つので、枠を持つ
//!   のが誰でも、待ち合って止まることは無い。
//! - **あきらめる**のは、このワーカーに走れるものが 1 つも無いまま（ほかのワーカーか、外の応答を待つインスタンスが枠を持っている。
//!   どちらもここでは空けられない）[`PATIENCE`] を待ち、作ってみて枠が無い時と、列を抜けた後の眠りを使い切った時。走れるものが
//!   在った間の待ちは数えない（長く並んだワーカーが、枠を一瞬取られただけで、並んだ全員を断る事になる）。
//!
//! # 取り分と、枠を持たないワーカー
//!
//! 取り分（枠の数 ÷ 要求の段を走らせるワーカーの数）以上を走らせているワーカーは、列に人が居る間、自分の返した枠を [`IDLE`] の間は
//! 取り直さない。1 つも持たないワーカーの先頭は、それより短い間隔（4 ms まで）で見るので、空いた枠に気付ける。保証ではない:
//! 列の無いワーカーは取り分を見ない。ほかのワーカーが [`PATIENCE`] の間 1 つも枠を返さなければ、1 つも持たないワーカーは断る。
//! 取り分は `[[l4]]` のスレッドを数えず、ワーカーの数を渡さないメッシュのエンジンでは枠の全部になる。
//!
//! 列と数えはワーカーに 1 つで、エンジン（リロードの前後・メッシュのプラグイン）で分けない。別のエンジンの枠が空くのを待つ人の後ろで、
//! 空いているエンジンの人も待つことが在る（[`QueueWait`] まで。プールは別なので、きっかけの無駄は 1 回の失敗で済む）。

use std::cell::Cell;
use std::future::poll_fn;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use super::resident::QueueWait;
use super::wait_list::WaitList;

/// 走れるインスタンスの無いワーカーが、枠を待つ時間（B-299。列の外の眠り 1+2+…+64 ms と同じ）
const PATIENCE: Duration = Duration::from_millis(127);

/// 列の外でやり直す前に眠る時間の最大（1 ms から倍にする。合わせて [`PATIENCE`]）
const BACKOFF_MAX_MS: u64 = 64;

/// 取り分以上を走らせているワーカーが、自分の返した枠を取り直さない時間。先頭の眠りの間隔（[`NAP_MAX_MS`]）の 2 倍にして、枠を持たないワーカーの先頭が、その間に少なくとも 1 回は見るようにする
const IDLE: Duration = Duration::from_millis(8);

/// 先頭の人が眠る時間の最大（1 ms から倍にする）。試すのはワーカーに 1 人だけなので、短くてよい
const NAP_MAX_MS: u64 = 4;

/// 1 つの作成で、枠が返ったのを見て作りに行き、ほかのワーカーに先に取られてよい回数。過ぎたら列を抜け、次の人に譲る
const MAX_CUED: u32 = 64;

/// 先頭の人が、眠りの満了を待たずに作りに行くきっかけ
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cue {
    None,
    /// このワーカーのインスタンスが枠を返した（最後の失敗の後で、最初に返した時刻）
    Freed(Instant),
    /// 誰も取らずに空いていた枠を、前の人が取れた（まだ在るかもしれない）
    Idle,
}

/// ワーカーの、枠を持つインスタンスの数えと列
struct Worker {
    /// 枠を持つ、使い回さないインスタンスの数
    held: Cell<usize>,
    /// そのうち、外の応答を待っているもの
    outside: Cell<usize>,
    cue: Cell<Cue>,
    /// 列に人が居る間に、走れるインスタンスが無くなった最後の時刻
    dry_since: Cell<Option<Instant>>,
    line: WaitList,
}

impl Worker {
    /// 走れるインスタンスの数
    fn runnable(&self) -> usize {
        self.held.get().saturating_sub(self.outside.get())
    }

    /// 走れるインスタンスが減った（列に人が居る時に呼ぶ）
    fn fewer_runnable(&self, now: Instant) {
        if self.runnable() == 0 {
            self.dry_since.set(Some(now));
        }
        self.wake_first();
    }

    /// 列の先頭の人を起こす（列には残す。作りに行くかは、起きた所で決める）
    fn wake_first(&self) {
        // 起こす間、列を借りない
        if let Some((_, waker)) = self.line.front() {
            waker.wake();
        }
    }
}

thread_local! {
    static WORKER: Worker = const {
        Worker {
            held: Cell::new(0),
            outside: Cell::new(0),
            cue: Cell::new(Cue::None),
            dry_since: Cell::new(None),
            line: WaitList::new(),
        }
    };
}

/// 使い回さないインスタンス 1 つが枠を持っている印（ストアが持つ。[`super::resident_set::InstancePermit`]）。
///
/// ストアはワーカーのスレッドを出ないので、足し引きは同じスレッドの数えに当たる。wasmtime は、これの在る `data` をプールの枠より
/// 先に落とすが、起きた人が走るのは今のタスクが戻った後 = 枠が返った後になる
pub(super) struct SlotHold(());

impl SlotHold {
    #[inline]
    pub(super) fn new() -> Self {
        WORKER.with(|w| w.held.set(w.held.get() + 1));
        Self(())
    }

    /// 枠を取れなかった: 数えから外すだけで、枠が返った事にしない
    pub(super) fn cancel(self) {
        WORKER.with(|w| w.held.set(w.held.get() - 1));
        std::mem::forget(self);
    }
}

impl Drop for SlotHold {
    #[inline]
    fn drop(&mut self) {
        // スレッドローカルの破棄の中でも呼ばれ得る
        let _ = WORKER.try_with(|w| {
            w.held.set(w.held.get().saturating_sub(1));
            if !w.line.is_empty() {
                slot_freed(w);
            }
        });
    }
}

#[cold]
#[inline(never)]
fn slot_freed(w: &Worker) {
    let now = Instant::now();
    if w.cue.get() == Cue::None {
        w.cue.set(Cue::Freed(now));
    }
    w.fewer_runnable(now);
}

/// 枠を持ったまま外の応答（`proxy_http_call`）を待つ間の印。このワーカーの CPU では枠が空かない
pub(super) struct Outside(());

impl Outside {
    pub(super) fn enter() -> Self {
        WORKER.with(|w| {
            w.outside.set(w.outside.get() + 1);
            if !w.line.is_empty() {
                w.fewer_runnable(Instant::now());
            }
        });
        Self(())
    }
}

impl Drop for Outside {
    fn drop(&mut self) {
        let _ = WORKER.try_with(|w| w.outside.set(w.outside.get().saturating_sub(1)));
    }
}

/// 1 つのインスタンスを作る間の、枠の待ち
pub(super) struct SlotWait {
    /// ワーカーの取り分。`None` は並ばない（使い回すインスタンス・列を抜けた人）
    share: Option<usize>,
    /// 列の席
    seat: Option<usize>,
    /// 初めて並んだ時刻
    since: Option<Instant>,
    /// 眠りの満了（先頭になるか、先頭で失敗してから、次に作りに行くまで）
    nap_at: Option<Instant>,
    /// 眠った回数（[`NAP_MAX_MS`] に届くまで）
    naps: u32,
    /// 今の試しは、枠が返ったのを見たもの
    by_freed: bool,
    /// `by_freed` の失敗の数
    cued: u32,
    /// 列の外で次に眠る時間
    backoff_ms: u64,
}

impl SlotWait {
    /// `share` は [`super::resident_set::EngineResidents::share`]。`None` は使い回すインスタンス（足してある枠を使うので並ばない）
    pub(super) fn new(share: Option<usize>) -> Self {
        Self {
            share,
            seat: None,
            since: None,
            nap_at: None,
            naps: 0,
            by_freed: false,
            cued: 0,
            backoff_ms: 1,
        }
    }

    /// 初めて作りに行く前。列に人が居れば、後ろに並んで順番を待つ
    #[inline]
    pub(super) async fn enter(&mut self) {
        if self.share.is_some() && !WORKER.with(|w| w.line.is_empty()) {
            self.in_line().await;
        }
    }

    /// 枠を取れた（インスタンスの確保が済んだ）。列に居れば抜けて、次の人を起こす。何度呼んでもよい
    #[inline]
    pub(super) fn started(&mut self) {
        if self.seat.is_some() {
            self.leave_with_a_slot();
        }
    }

    #[cold]
    #[inline(never)]
    fn leave_with_a_slot(&mut self) {
        // 自分たちの返した枠を取り直しただけなら、ほかにも空いているとは限らない: 返った時刻を残し、取り分と [`IDLE`] で決める
        if !self.by_freed {
            WORKER.with(|w| w.cue.set(Cue::Idle));
        }
        self.leave();
    }

    /// 枠を取れなかった: きっかけを待って、もう 1 度作りに行くなら真。偽ならあきらめる
    pub(super) async fn again(&mut self) -> bool {
        // B-1299: ランタイムの無いスレッド（tick・gRPC のコールバックのスレッド）では、列にもタイマーにも頼らない
        if !crate::runtime::has_driver() {
            return self.again_blocking();
        }
        if crate::runtime::has_driver() {
            return false;
        }
        if self.seat.is_some() {
            // このきっかけは使い終わった
            WORKER.with(|w| w.cue.set(Cue::None));
            self.nap_at = None;
            self.cued += u32::from(self.by_freed);
            if self.cued >= MAX_CUED {
                self.leave();
                self.share = None;
            }
        }
        if self.share.is_some() {
            if self.gives_up_at().is_some_and(|at| at <= Instant::now()) {
                return false;
            }
            self.in_line().await;
            return true;
        }
        let Some(nap) = self.next_backoff() else {
            return false;
        };
        crate::runtime::time::sleep(nap).await;
        true
    }

    /// 列の外で次に眠る時間。[`PATIENCE`] を使い切ったら `None`
    fn next_backoff(&mut self) -> Option<Duration> {
        if self.backoff_ms > BACKOFF_MAX_MS {
            return None;
        }
        let nap = Duration::from_millis(self.backoff_ms);
        self.backoff_ms *= 2;
        Some(nap)
    }

    /// ランタイムの無いスレッドは、スレッドを眠らせてやり直す（要求の道ではない専用のスレッド。ランタイムのタイマーは、
    /// 満了させる物も起こす物も無く戻らない）
    #[cold]
    #[inline(never)]
    fn again_blocking(&mut self) -> bool {
        let Some(nap) = self.next_backoff() else {
            return false;
        };
        crate::runtime::cap_safe_sleep(nap);
        true
    }

    /// 列に並び（並んでいなければ）、作りに行ってよくなるまで待つ
    async fn in_line(&mut self) {
        let mut now = Instant::now();
        let since = *self.since.get_or_insert(now);
        let limit_at = since + QueueWait::new().0;
        loop {
            if self.nap_at.is_none() && self.is_first() {
                let nap = (1 << self.naps).min(NAP_MAX_MS);
                self.nap_at = Some(now + Duration::from_millis(nap));
                self.naps = (self.naps + 1).min(8);
            }
            let Some(until) = self.next_try(limit_at) else {
                self.by_freed = WORKER.with(|w| w.cue.get() != Cue::Idle);
                return;
            };
            if until <= now {
                self.by_freed = false;
                if now >= limit_at {
                    self.leave();
                    self.share = None;
                }
                return;
            }
            let changed = poll_fn(|cx| self.poll_line(until, limit_at, cx));
            let slept = crate::runtime::time::timeout(until - now, changed).await;
            now = Instant::now();
            if slept.is_err() {
                // タイマーの丸めで、少し早く起きても満了とする
                now = now.max(until);
            }
        }
    }

    /// 走れるインスタンスが無い時、あきらめてよくなる時刻（その後の 1 回が最後）。在れば `None`
    fn gives_up_at(&self) -> Option<Instant> {
        let since = self.since?;
        WORKER.with(|w| {
            let dry = || w.dry_since.get().map_or(since, |dry| dry.max(since));
            (w.runnable() == 0).then(|| dry() + PATIENCE)
        })
    }

    fn is_first(&self) -> bool {
        self.seat
            .is_some_and(|seat| WORKER.with(|w| w.line.is_first(seat)))
    }

    /// 作りに行ってよい時刻（`None` は今すぐ）。先頭でなければ、待つ時間の上限
    fn next_try(&self, limit_at: Instant) -> Option<Instant> {
        if !self.is_first() {
            return Some(limit_at);
        }
        let share = self.share.unwrap_or(usize::MAX);
        let (cue, runnable) = WORKER.with(|w| (w.cue.get(), w.runnable()));
        let at = match cue {
            Cue::Idle => return None,
            Cue::Freed(_) if runnable < share => return None,
            Cue::Freed(at) => at + IDLE,
            Cue::None => {
                let nap_at = self.nap_at.unwrap_or(limit_at);
                self.gives_up_at().map_or(nap_at, |at| nap_at.min(at))
            }
        };
        Some(at.min(limit_at))
    }

    /// 列で待つ。[`Self::next_try`] の答えが `until` から変わったら終わる
    fn poll_line(&mut self, until: Instant, limit_at: Instant, cx: &Context<'_>) -> Poll<()> {
        let seat = match self.seat {
            Some(seat) => seat,
            None => WORKER.with(|w| {
                if w.line.is_empty() {
                    // 前の列のきっかけは、今の失敗より前のもの
                    w.cue.set(Cue::None);
                }
                *self.seat.insert(w.line.join(cx.waker()))
            }),
        };
        // 先頭になったばかりなら、眠りの満了を決めてもらう
        if (self.nap_at.is_none() && self.is_first()) || self.next_try(limit_at) != Some(until) {
            return Poll::Ready(());
        }
        WORKER.with(|w| w.line.refresh(seat, cx.waker()));
        Poll::Pending
    }

    /// 列に居れば抜ける。先頭だったら、次の人を起こす
    fn leave(&mut self) {
        let Some(seat) = self.seat.take() else {
            return;
        };
        self.nap_at = None;
        let _ = WORKER.try_with(|w| {
            let first = w.line.is_first(seat);
            w.line.leave(seat);
            if first {
                w.wake_first();
            }
        });
    }
}

impl Drop for SlotWait {
    #[inline]
    fn drop(&mut self) {
        if self.seat.is_some() {
            self.leave();
        }
    }
}

/// (枠を持つインスタンス, 外の応答を待っているもの, 並んでいる人) の数（試験用）
#[cfg(test)]
pub(super) fn counts() -> (usize, usize, usize) {
    WORKER.with(|w| (w.held.get(), w.outside.get(), w.line.stats().queued))
}

#[cfg(test)]
mod tests {
    use super::super::resident_tests::{off_the_runtime, runtime_available, ShortQueueWait};
    use super::*;
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::task::Waker;

    /// 枠のプールの代わり
    #[derive(Default)]
    struct Pool {
        free: Cell<usize>,
        /// 終わった順の (名前, 取れたか, 失敗した試しの数)
        ended: RefCell<Vec<(u32, bool, u32)>>,
        /// 取れた枠（返さない）
        held: RefCell<Vec<SlotHold>>,
    }

    /// `Rig::configured_instance` と同じ順に、枠を取りに行く
    async fn create(pool: Rc<Pool>, name: u32, share: usize) {
        let mut wait = SlotWait::new(Some(share));
        let mut failed = 0;
        wait.enter().await;
        let got = loop {
            if pool.free.get() > 0 {
                pool.free.set(pool.free.get() - 1);
                pool.held.borrow_mut().push(SlotHold::new());
                wait.started();
                break true;
            }
            failed += 1;
            if !wait.again().await {
                break false;
            }
        };
        pool.ended.borrow_mut().push((name, got, failed));
    }

    /// `n` 個終わるまで待つ（止まっていれば落とす）
    async fn ended(pool: &Pool, n: usize) -> Vec<(u32, bool, u32)> {
        let since = Instant::now();
        while pool.ended.borrow().len() < n {
            assert!(since.elapsed() < Duration::from_secs(30), "a waiter hangs");
            crate::runtime::time::sleep(Duration::from_millis(1)).await;
        }
        pool.ended.borrow().clone()
    }

    /// 列に `n` 人並ぶまで待つ
    async fn queued(n: usize) {
        let since = Instant::now();
        while counts().2 < n {
            assert!(since.elapsed() < Duration::from_secs(30), "not queued");
            crate::runtime::yield_now().await;
        }
    }

    fn poll_once(f: &mut Pin<Box<impl Future>>) -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        f.as_mut().poll(&mut cx).is_ready()
    }

    /// 枠が空いたら、並んでいた人は先着順で続けて取る。前の人が枠を返すのも、取り分も待たない
    #[test]
    fn b1067_a_taken_slot_calls_the_next_waiter() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let _wait = ShortQueueWait::new(Duration::from_secs(300));
            let pool = Rc::new(Pool::default());
            let _running = SlotHold::new();
            for name in 0..4 {
                crate::runtime::spawn(create(Rc::clone(&pool), name, 1));
            }
            queued(4).await;
            assert_eq!(counts(), (1, 0, 4));
            pool.free.set(4);
            let ended = ended(&pool, 4).await;
            let order: Vec<_> = ended.iter().map(|e| (e.0, e.1)).collect();
            assert_eq!(order, [(0, true), (1, true), (2, true), (3, true)]);
            assert!(ended[1..].iter().all(|e| e.2 == 0), "{ended:?}");
            assert_eq!(counts(), (5, 0, 0));
        });
    }

    /// このワーカーの返した枠を、いつもほかに取られても、失敗する試しの数には上限が在る
    #[test]
    fn b1067_failed_tries_are_limited() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            // 機械が止まっても、試しの数が上限に届く前に、待つ時間の上限で列を抜けない
            let _wait = ShortQueueWait::new(Duration::from_secs(300));
            let pool = Rc::new(Pool::default());
            let _running = SlotHold::new();
            crate::runtime::spawn(create(Rc::clone(&pool), 0, 8));
            let since = Instant::now();
            while pool.ended.borrow().is_empty() {
                assert!(
                    since.elapsed() < Duration::from_secs(30),
                    "the waiter never gives up"
                );
                drop(SlotHold::new());
                crate::runtime::yield_now().await;
            }
            let (_, got, failed) = pool.ended.borrow()[0];
            assert!(!got);
            assert!((MAX_CUED..=MAX_CUED + 60).contains(&failed), "{failed}");
            assert_eq!(counts(), (1, 0, 0));
        });
    }

    /// 走れるインスタンスが無ければ [`PATIENCE`] であきらめ、在っても待つ時間の上限の後はあきらめる。どちらも、並んだ全員が
    /// 1 回は自分で試し、席も数えも残らない
    #[test]
    fn b1067_waiters_give_up_after_their_limits() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            for running in [false, true] {
                // 走れるものが無ければ、列の上限は効かない
                let limit = Duration::from_millis(if running { 30 } else { 300_000 });
                let _wait = ShortQueueWait::new(limit);
                let pool = Rc::new(Pool::default());
                let running = running.then(SlotHold::new);
                for name in 0..5 {
                    crate::runtime::spawn(create(Rc::clone(&pool), name, 1));
                }
                let ended = ended(&pool, 5).await;
                for (name, got, failed) in &ended {
                    assert!(!got && (1..=60).contains(failed), "{name}: {ended:?}");
                }
                assert_eq!(counts(), (usize::from(running.is_some()), 0, 0));
            }
        });
    }

    /// 走れるものが在る間に長く並んだ人は、それが無くなっても（枠はほかに取られた）、すぐにはあきらめない。機械の速さに依らない
    /// ように、並んだ時刻を渡して、あきらめてよくなる時刻を見る
    #[test]
    fn b1067_patience_starts_when_nothing_can_run() {
        let running = SlotHold::new();
        let mut wait = SlotWait::new(Some(1));
        let before = Instant::now();
        // [`PATIENCE`] より長く並んでいた
        wait.since = before.checked_sub(PATIENCE * 2);
        assert!(wait.since.is_some());
        wait.seat = Some(WORKER.with(|w| w.line.join(Waker::noop())));
        assert_eq!(wait.gives_up_at(), None, "something can run");
        drop(running);
        let at = wait.gives_up_at().expect("nothing can run");
        assert!(at >= before + PATIENCE, "gives up at once");
        drop(wait);
        assert_eq!(counts(), (0, 0, 0));
    }

    /// 並んでいる途中で落ちた人（先頭・途中）は席を残さず、次の人が進む
    #[test]
    fn b1067_dropped_waiters_pass_their_turn_on() {
        if !runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let _wait = ShortQueueWait::new(Duration::from_secs(300));
            let pool = Rc::new(Pool::default());
            let _running = SlotHold::new();
            let mut first = Box::pin(create(Rc::clone(&pool), 0, 1));
            let mut second = Box::pin(create(Rc::clone(&pool), 1, 1));
            assert!(!poll_once(&mut first) && !poll_once(&mut second));
            for name in 2..4 {
                crate::runtime::spawn(create(Rc::clone(&pool), name, 1));
            }
            queued(4).await;
            assert_eq!(counts(), (1, 0, 4));
            drop(second);
            drop(first);
            assert_eq!(counts(), (1, 0, 2));
            pool.free.set(2);
            let ended = ended(&pool, 2).await;
            assert_eq!((ended[0].0, ended[1].0), (2, 3));
            assert!(ended[0].1 && ended[1].1);
            assert_eq!(counts(), (3, 0, 0));
        });
    }

    /// 先頭が作りに行く時: きっかけが無ければ眠りの満了。枠が返れば、取り分より少ない間はすぐ、以上なら [`IDLE`] の後
    #[test]
    fn b1067_the_first_waiter_tries_only_on_a_cue() {
        let now = Instant::now();
        let (nap_at, limit_at) = (now + Duration::from_millis(4), now + Duration::from_secs(1));
        let mut wait = SlotWait::new(Some(2));
        wait.since = Some(now);
        wait.nap_at = Some(nap_at);
        assert_eq!(wait.next_try(limit_at), Some(limit_at), "not in the line");
        wait.seat = Some(WORKER.with(|w| w.line.join(Waker::noop())));
        assert_eq!(wait.next_try(limit_at), Some(nap_at));
        let (a, b, c) = (SlotHold::new(), SlotHold::new(), SlotHold::new());
        assert_eq!(wait.next_try(limit_at), Some(nap_at));
        drop(a);
        let Cue::Freed(at) = WORKER.with(|w| w.cue.get()) else {
            panic!("a freed slot is a cue");
        };
        assert_eq!(wait.next_try(limit_at), Some(at + IDLE));
        // 外の応答を待つものは、走れるものに数えない
        let outside = Outside::enter();
        assert_eq!(wait.next_try(limit_at), None);
        drop(outside);
        drop(b);
        assert_eq!(wait.next_try(limit_at), None);
        // 取れなかった枠は、返した事にならない
        WORKER.with(|w| w.cue.set(Cue::None));
        SlotHold::new().cancel();
        assert_eq!(wait.next_try(limit_at), Some(nap_at));
        assert_eq!(wait.gives_up_at(), None);
        drop(c);
        WORKER.with(|w| w.cue.set(Cue::None));
        // 走れるものが無くなってから [`PATIENCE`] であきらめる
        let dry = WORKER.with(|w| w.dry_since.get()).expect("dry");
        assert!(dry >= now);
        assert_eq!(wait.gives_up_at(), Some(dry + PATIENCE));
        wait.nap_at = Some(limit_at);
        assert_eq!(wait.next_try(limit_at), Some(dry + PATIENCE));
        drop(wait);
        assert_eq!(counts(), (0, 0, 0));
    }

    /// B-1299: ランタイムの無いスレッド（tick・gRPC のコールバックのスレッド）は、列に並ばず、スレッドを眠らせて決まった回数
    /// だけやり直す（ランタイムのタイマーは、満了させる物が無く戻らない）。枠が空けば取る
    #[test]
    fn b1299_a_thread_without_the_runtime_gives_up_or_takes_a_slot() {
        // (取り分, 枠が空くまでの失敗の数, (取れたか, 失敗の数))
        for (share, free_after, expected) in [
            (Some(1), u32::MAX, (false, 8)),
            (Some(1), 3, (true, 3)),
            // 使い回すインスタンス
            (None, u32::MAX, (false, 8)),
        ] {
            let (got, took, left) = off_the_runtime(move || {
                let since = Instant::now();
                let got = futures::executor::block_on(async {
                    let mut wait = SlotWait::new(share);
                    wait.enter().await;
                    let mut failed = 0;
                    loop {
                        if failed == free_after {
                            wait.started();
                            break (true, failed);
                        }
                        failed += 1;
                        if !wait.again().await {
                            break (false, failed);
                        }
                    }
                });
                (got, since.elapsed(), counts())
            });
            assert_eq!(got, expected, "{share:?}");
            // 眠りは 1・2・4・…・64 ms（Windows の眠りは少し早く戻り得る）
            assert!(got.0 || took >= Duration::from_millis(100), "{took:?}");
            assert_eq!(left, (0, 0, 0));
        }
    }
}
