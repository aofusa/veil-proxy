//! BinaryHeap ベースのタイマー（io_uring バックエンド）
//!
//! B-72: 旧実装は `Sleep` 1 本ごとに `IORING_OP_TIMEOUT` SQE を張り、
//! `timeout(READ_TIMEOUT, read)` で内側が勝つ（＝タイマーが負ける）度に
//! **キャンセルを投げず** 30 秒間そのままカーネルの `ctx->timeout_list` に
//! 居座らせていた。数千 rps では同リストが 10^5 オーダーまで肥大し、
//! 別経路（in-flight POLL_ADD の drop）が出す `IORING_OP_ASYNC_CANCEL` の
//! カーネル側フォールバック（`io_timeout_cancel` → `io_timeout_extract` →
//! `io_cancel_req_match`）がそのリストを**毎回線形走査**して CPU の 4 割超を
//! 消費していた（詳細: `docs/backlog/bugs/B-72-iouring-timeout-list-on-scan.md`）。
//!
//! 修正: `src/runtime/reactor/timer.rs` と同一の「スレッドローカルの
//! デッドライン最小ヒープ」実装へ置き換える。`Sleep::poll`/`Sleep::drop` は
//! ユーザ空間のヒープ操作のみで SQE も syscall も出さない。カーネルへの
//! `IORING_OP_TIMEOUT` は `executor::wait_for_completions` が park 直前に
//! **最近接の live デッドラインに対して 1 本だけ**アームする
//! （`next_deadline()` / `fire_expired()` は executor 側から呼ばれる）。
//! これにより `ctx->timeout_list` の長さは常に 0 か 1 に収まる。
//!
//! ## スロット/世代
//!
//! `executor.rs` の op テーブルと同様、スロット index + 世代カウンタで
//! （index, generation）をパックしたトークンを発行する。`Sleep` が完了前に drop された
//! （`timeout()` で内側 Future が勝った等）場合はスロットを即座に free-list へ返す。
//! ヒープ上には stale なエントリが残り得るが、pop 時に世代不一致で無視されるため
//! 安全である（不要エントリは「そのデッドラインに達した時」に遅延パージされる）。
//!
//! B-117: 遅延パージだけだと、I/O が先に終わってキャンセルされたタイマー（`timeout(READ_TIMEOUT, ..)`）が
//! デッドライン（30〜60 秒後）までヒープに残り、ヒープの長さが「要求レート × タイムアウト秒数」に比例する
//! （数千 rps のプロキシでワーカーあたり 6MB まで伸び、Vec の容量はそのまま残っていた）。reactor 版と
//! 同じく、生存数に対してヒープが大きくなりすぎたら生存エントリだけで作り直す（償却 O(1)、確保なし）。

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use crate::runtime::time::COARSE_CLOCK_MIN;

/// タイマースロットの状態。
enum SlotState {
    /// 空きスロット（free-list に登録済み）。
    Free,
    /// 待機中（Waker は初回 poll でセットされるまで None）。
    Armed(Option<Waker>),
    /// 満了済み（`Sleep::poll` の次回呼び出しでスロットを解放する）。
    Fired,
}

struct TimerSlot {
    generation: u32,
    state: SlotState,
    /// 登録時のデッドライン（ヒープ圧縮で生存エントリを積み直すために保持する）。
    deadline: Instant,
    /// キープアライブの次の要求待ちのタイマー（F-187: graceful shutdown で即満了させる）。
    idle: bool,
}

/// (index, generation) を u64 へパックする。
#[inline]
fn pack(index: u32, generation: u32) -> u64 {
    ((generation as u64) << 32) | index as u64
}

#[inline]
fn unpack(token: u64) -> (u32, u32) {
    (token as u32, (token >> 32) as u32)
}

struct TimerState {
    slots: Vec<TimerSlot>,
    free: Vec<u32>,
    heap: BinaryHeap<Reverse<(Instant, u64)>>,
    /// Free 以外のスロット数（= ヒープ上で意味のあるエントリの上限）。
    live: usize,
    /// F-187: graceful shutdown 中（[`expire_idle_timeouts`] の後）。以後に登録される
    /// アイドル待ちのタイマーは登録した時点で満了済みにする。
    idle_shutdown: bool,
}

impl TimerState {
    const PREALLOC: usize = 256;

    fn new() -> Self {
        let mut slots = Vec::with_capacity(Self::PREALLOC);
        let mut free = Vec::with_capacity(Self::PREALLOC);
        let epoch = Instant::now();
        for i in 0..Self::PREALLOC as u32 {
            slots.push(TimerSlot {
                generation: 1,
                state: SlotState::Free,
                deadline: epoch,
                idle: false,
            });
            free.push(i);
        }
        Self {
            slots,
            free,
            heap: BinaryHeap::with_capacity(Self::PREALLOC),
            live: 0,
            idle_shutdown: false,
        }
    }

    fn register(&mut self, deadline: Instant, idle: bool) -> u64 {
        let index = match self.free.pop() {
            Some(i) => i,
            None => {
                let i = self.slots.len() as u32;
                self.slots.push(TimerSlot {
                    generation: 1,
                    state: SlotState::Free,
                    deadline,
                    idle,
                });
                i
            }
        };
        let slot = &mut self.slots[index as usize];
        slot.deadline = deadline;
        slot.idle = idle;
        self.live += 1;
        let token = pack(index, slot.generation);
        if idle && self.idle_shutdown {
            // F-187: 停止中のアイドル待ちは待たない（ヒープにも積まない）。
            slot.state = SlotState::Fired;
            return token;
        }
        slot.state = SlotState::Armed(None);
        self.heap.push(Reverse((deadline, token)));
        token
    }

    /// F-187: アイドル待ちのタイマーをすべて満了させ、以後のアイドル待ちも即満了にする。
    /// graceful shutdown の開始時に 1 回だけ呼ばれる（O(スロット数)）。ヒープのエントリは
    /// 満了済みスロットを指す stale として通常どおり捨てられる。
    fn expire_idle(&mut self) {
        self.idle_shutdown = true;
        for slot in &mut self.slots {
            if slot.idle && matches!(slot.state, SlotState::Armed(_)) {
                if let SlotState::Armed(Some(w)) =
                    std::mem::replace(&mut slot.state, SlotState::Fired)
                {
                    w.wake();
                }
            }
        }
    }

    fn resolve(&self, token: u64) -> Option<usize> {
        let (index, generation) = unpack(token);
        let slot = self.slots.get(index as usize)?;
        if slot.generation != generation {
            return None;
        }
        Some(index as usize)
    }

    fn set_waker(&mut self, token: u64, waker: Waker) {
        if let Some(i) = self.resolve(token) {
            if let SlotState::Armed(w) = &mut self.slots[i].state {
                *w = Some(waker);
            }
        }
    }

    /// 満了済みなら true を返しスロットを解放する。
    fn take_fired(&mut self, token: u64) -> bool {
        let Some(i) = self.resolve(token) else {
            return false;
        };
        if matches!(self.slots[i].state, SlotState::Fired) {
            self.free_slot(i);
            true
        } else {
            false
        }
    }

    /// 完了を待たずスロットを解放する（Future drop 時。ヒープのエントリは stale として残る）。
    ///
    /// 生存数に対してヒープが大きくなりすぎたら生存エントリだけで作り直す（B-117。reactor 版と同じ）。
    fn cancel(&mut self, token: u64) {
        if let Some(i) = self.resolve(token) {
            self.free_slot(i);
            if self.heap.len() > 2 * self.live + Self::PREALLOC * 4 {
                self.compact();
            }
        }
    }

    /// ヒープを Armed のスロットだけで作り直す（既存の Vec を使い回すので確保しない）。
    fn compact(&mut self) {
        let mut entries = std::mem::take(&mut self.heap).into_vec();
        entries.clear();
        for (i, slot) in self.slots.iter().enumerate() {
            if matches!(slot.state, SlotState::Armed(_)) {
                entries.push(Reverse((slot.deadline, pack(i as u32, slot.generation))));
            }
        }
        self.heap = BinaryHeap::from(entries);
    }

    fn free_slot(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !matches!(slot.state, SlotState::Free) {
            self.live -= 1;
        }
        slot.generation = slot.generation.wrapping_add(1);
        if slot.generation == 0 {
            slot.generation = 1;
        }
        slot.state = SlotState::Free;
        self.free.push(index as u32);
    }

    /// 次のタイマーデッドラインを返す（stale なヒープ先頭は遅延パージする）。
    fn next_deadline(&mut self) -> Option<Instant> {
        loop {
            let Reverse((deadline, token)) = *self.heap.peek()?;
            match self.resolve(token) {
                Some(i) if matches!(self.slots[i].state, SlotState::Armed(_)) => {
                    return Some(deadline);
                }
                _ => {
                    // stale（cancel 済み、または既に fire 済みで別サイクルに積まれた同一 index
                    // の新規エントリの可能性は世代不一致で弾かれる）。パージして次を見る。
                    self.heap.pop();
                }
            }
        }
    }

    /// `now` 以前に満了した待機中のタイマーが在るか（stale なヒープの先頭は捨てる。[`Self::next_deadline`] と同じ）。
    fn has_expired(&mut self, now: Instant) -> bool {
        while let Some(&Reverse((deadline, token))) = self.heap.peek() {
            if deadline > now {
                return false;
            }
            match self.resolve(token) {
                Some(i) if matches!(self.slots[i].state, SlotState::Armed(_)) => return true,
                _ => self.heap.pop(),
            };
        }
        false
    }

    /// `now` 以前に満了したタイマーを起こす。
    fn fire_expired(&mut self, now: Instant) {
        while let Some(&Reverse((deadline, token))) = self.heap.peek() {
            if deadline > now {
                break;
            }
            self.heap.pop();
            let Some(i) = self.resolve(token) else {
                continue; // stale
            };
            if let SlotState::Armed(Some(w)) =
                std::mem::replace(&mut self.slots[i].state, SlotState::Fired)
            {
                w.wake();
            }
        }
    }
}

thread_local! {
    static TIMERS: RefCell<TimerState> = RefCell::new(TimerState::new());
    /// 実行器が起床ごとに 1 回だけ読む時刻（[`refresh_now`]。reactor 版と同じ。F-323）
    static LOOP_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// 起床ごとに 1 回だけ時刻を読み直して保持する（`executor` の park からの起床・`block_on` の周回から呼ぶ）
#[inline]
pub(crate) fn refresh_now() -> Instant {
    let now = Instant::now();
    LOOP_NOW.with(|c| c.set(Some(now)));
    now
}

/// `block_on` を抜けるときに保持した時刻を捨てる（次の `block_on` の前に古い時刻を返さない）
pub(crate) fn clear_loop_now() {
    LOOP_NOW.with(|c| c.set(None));
}

/// 現在のスレッドの最近接タイマーデッドラインを返す（`executor::wait_for_completions` の
/// park 直前に呼ばれ、アームすべきカーネル `IORING_OP_TIMEOUT` の期限を決めるために使う）。
pub(crate) fn next_deadline() -> Option<Instant> {
    TIMERS.with(|t| t.borrow_mut().next_deadline())
}

/// F-187: このスレッドのアイドル待ち（[`timeout_idle`] で `idle = true` のもの）を即座に満了させ、
/// 以後に始まるアイドル待ちも待たずに満了させる。graceful shutdown でワーカーが接続の
/// 完了待ちに入るときに呼ぶ（キープアライブで次の要求を待っているだけの接続を閉じさせる）。
pub fn expire_idle_timeouts() {
    TIMERS.with(|t| t.borrow_mut().expire_idle());
}

/// `now` 以前に満了したタイマーを起こす（park からの起床処理、および busy ループ中の
/// `block_on` から毎周呼ばれる）。
///
/// 満了したものが在るときだけ、起こす前に CQ を刈り直す（B-983。[`expire`]）。無い回は、ヒープの先頭と比べるだけ。
pub(crate) fn fire_expired(now: Instant) {
    if TIMERS.with(|t| t.borrow_mut().has_expired(now)) {
        expire(now);
    }
}

/// 満了したタイマーを、その時点までに届いた完了より後に起こす（B-983）。
///
/// 完了を刈り取ってからここへ来るまでにワーカーが止まる（プロセスの停止・長い横取り）と、その間に届いたデータの完了が
/// CQ（か、カーネルの後処理の列）に残ったまま期限も切れる。そのまま起こすと、起きたタスクの読みはまだ `Pending` で、期限が
/// 勝って 408 になった。`now` は刈り直しの前に読んだ時刻なので、`now` までに届いて完了した読みが期限に勝つ
#[cold]
#[inline(never)]
fn expire(now: Instant) {
    super::executor::reap_before_expiry();
    TIMERS.with(|t| t.borrow_mut().fire_expired(now));
}

/// ヒープが空でないかを返す。`Instant::now()` すら呼ばずに「タイマーが 1 本もない」
/// 定常状態を判定するためのショートカット（B-72: `fire_expired` を毎周呼ぶ際、
/// 空なら `Instant::now()` の呼び出し自体を避ける）。
pub(crate) fn has_timers() -> bool {
    TIMERS.with(|t| !t.borrow().heap.is_empty())
}

// ====================
// Sleep Future
// ====================

/// タイムアウト/スリープ Future
///
/// カーネルの `IORING_OP_TIMEOUT` には触れず、スレッドローカルのデッドラインヒープに
/// 登録するのみ（SQE も syscall も出さない）。実際にカーネルへタイムアウトをアームするのは
/// `executor::wait_for_completions` が park 直前に最近接デッドラインに対して行う。
pub struct Sleep {
    deadline: Instant,
    token: u64,
    registered: bool,
    /// F-187: キープアライブの次の要求待ち（graceful shutdown で即満了する）。
    idle: bool,
}

impl Sleep {
    /// 指定した Duration 後に完了する Sleep Future を作成する
    pub fn new(duration: Duration) -> Self {
        let now = if duration >= COARSE_CLOCK_MIN {
            coarse_now()
        } else {
            Instant::now()
        };
        Self::at(now + duration)
    }

    /// 周期の見回りの待ち: 長さにかかわらず粗い時計（[`coarse_now`]）から数え、時計を読まない（B-982）。
    ///
    /// ワーカーが走れなかった分だけ早く満了し得るので、早く切れると要求や接続を落とす期限には使わない（使うのは、停止の旗を
    /// 見る区切り・見回り・`coarse_now` 同士の差を満了の後で確かめ直す監視）
    pub(crate) fn tick(duration: Duration) -> Self {
        Self::at(coarse_now() + duration)
    }

    #[inline(always)]
    fn at(deadline: Instant) -> Self {
        Self {
            deadline,
            token: 0,
            registered: false,
            idle: false,
        }
    }

    /// 試験用: 満了の時刻
    #[cfg(test)]
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.registered {
            let token = TIMERS.with(|t| t.borrow_mut().register(self.deadline, self.idle));
            self.token = token;
            self.registered = true;
        }

        if TIMERS.with(|t| t.borrow_mut().take_fired(self.token)) {
            return Poll::Ready(());
        }

        TIMERS.with(|t| t.borrow_mut().set_waker(self.token, cx.waker().clone()));
        Poll::Pending
    }
}

// Sleep に FusedFuture を実装（futures::select_biased! で使用するため）
impl futures::future::FusedFuture for Sleep {
    fn is_terminated(&self) -> bool {
        if !self.registered {
            return false;
        }
        TIMERS.with(|t| {
            let t = t.borrow();
            match t.resolve(self.token) {
                Some(i) => matches!(t.slots[i].state, SlotState::Fired),
                None => false,
            }
        })
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        // B-72: カーネルへ SQE を出していないため、キャンセルの syscall も不要。
        // スロットを即座に解放する（世代が進み、ヒープ上の stale エントリは
        // 次回 next_deadline()/fire_expired() で無視される）。
        if self.registered {
            // B-729: スレッドの終わりのスレッドローカルの破棄の中で落とされることがある（プールやタスクの列に残った値の
            // 中の Sleep）。`TIMERS` が先に破棄されていたら取り消すものは無い（ヒープごと無い）。`with` は破棄済みで
            // panic し、破棄の中の panic はプロセスを abort する
            let _ = TIMERS.try_with(|t| t.borrow_mut().cancel(self.token));
        }
    }
}

// ====================
// sleep / timeout API
// ====================

/// 直近の起床時に読んだ時刻（実行器のループの外のスレッドではその場で読む。reactor 版と同じ）。
///
/// 要求ごとに作られる長いタイムアウト（I/O の 30〜60 秒）の期限・HTTP/2 のストリームの最終活動時刻・アクセスログが
/// 無効なときの要求の開始時刻で、毎回 `Instant::now()` を読まないために使う（aofish の h2c の `Respond` で
/// `clock_gettime` がユーザー時間の 2.9%。F-323）。値は最大で「起床後に動いたタスクの処理時間」だけ古いので、
/// 精度が必要な用途には使わないこと。
#[inline]
pub fn coarse_now() -> Instant {
    // None のときに値を保存しない（実行器のループが無いスレッドで初回の時刻に固定しない）
    LOOP_NOW.with(|c| c.get()).unwrap_or_else(Instant::now)
}

/// 指定した Duration スリープする
pub fn sleep(duration: Duration) -> Sleep {
    Sleep::new(duration)
}

/// Future にタイムアウトを設定する
///
/// タイムアウト前に Future が完了すれば `Ok(R)` を返す。
/// タイムアウトした場合は `Err(Elapsed)` を返す。
///
/// タイマー（[`Sleep`]）は内側の Future が最初の poll で終わらなかったときに作る。その場で終わる Future
/// （パイプラインで溜める応答の書き込み等）にタイマーの登録（`COARSE_CLOCK_MIN` 未満の期限は正確な時計の読み取りも）の費用を
/// 払わせない（F-322。期限は最初の poll からで、作った直後に poll する使い方では同じ）。
pub fn timeout<F: Future>(duration: Duration, future: F) -> Timeout<F> {
    Timeout {
        future,
        sleep: None,
        duration,
        idle: false,
    }
}

/// [`timeout`] と同じだが、`idle = true` なら graceful shutdown（[`expire_idle_timeouts`]）で
/// 即座に `Err(Elapsed)` になる（F-187）。キープアライブで次の要求を待つ間だけ `idle = true` に
/// する（要求の途中・応答の途中の待ちに使うと処理中の要求を打ち切る）。内側の Future が先に
/// 完了していればそちらを返す（パイプライン化された次の要求は処理される）。
pub fn timeout_idle<F: Future>(duration: Duration, idle: bool, future: F) -> Timeout<F> {
    Timeout {
        future,
        sleep: None,
        duration,
        idle,
    }
}

/// 周期の見回りの [`timeout`]: 待ちを `duration` ごとに区切るだけで、期限ではない（[`Sleep::tick`]。B-982）
pub(crate) fn timeout_tick<F: Future>(duration: Duration, future: F) -> Timeout<F, true> {
    Timeout {
        future,
        sleep: None,
        duration,
        idle: false,
    }
}

/// [`timeout`]・[`timeout_idle`]・`timeout_tick`（`TICK`）の Future。内側の Future を先に poll する（両方が終わっていれば内側の結果を返す）
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Timeout<F, const TICK: bool = false> {
    future: F,
    /// 内側の Future が最初に `Pending` を返したときに作る
    sleep: Option<Sleep>,
    duration: Duration,
    idle: bool,
}

impl<F: Future, const TICK: bool> Future for Timeout<F, TICK> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` だけを構造的にピン留めする（この中でも外でもムーブしない）。他のフィールドは
        // ピン留めしない（`Sleep` は Unpin）
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: `this.future` は `self` と一緒にピン留めされている
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        if let Poll::Ready(r) = future.poll(cx) {
            return Poll::Ready(Ok(r));
        }
        let (duration, idle) = (this.duration, this.idle);
        let sleep = this.sleep.get_or_insert_with(|| {
            let mut s = if TICK {
                Sleep::tick(duration)
            } else {
                Sleep::new(duration)
            };
            s.idle = idle;
            s
        });
        match Pin::new(sleep).poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(Elapsed)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// タイムアウトエラー
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl std::fmt::Display for Elapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "deadline has elapsed")
    }
}

impl std::error::Error for Elapsed {}

// ====================
// テスト
// ====================

#[cfg(test)]
mod tests {
    use super::*;

    /// B-729: 一度 poll した（`TIMERS` に載った）Sleep を、スレッドの終わりまでスレッドローカルに持たせても、スレッドは
    /// abort せずに終わる（`TIMERS` が先に破棄されていたら取り消さない。保持が先 = `TIMERS` が先に破棄される順で、
    /// 直す前は abort した）
    fn b729_polled_sleep() -> std::pin::Pin<Box<Sleep>> {
        let mut s = Box::pin(sleep(Duration::from_secs(3600)));
        let waker = futures::task::noop_waker();
        assert!(s
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending());
        s
    }
    crate::runtime::exit_order::exit_order_tests!(b729_sleep_at_thread_exit, b729_polled_sleep);

    /// io_uring が利用可能か（生成できるか）を検査する。
    /// io_uring を許可しない環境（Docker ビルドサンドボックス・古いカーネル・
    /// seccomp 制限下など）ではリング生成が失敗するため、実行を伴うテストはスキップする。
    fn io_uring_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[test]
    fn sleep_completes_after_duration() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping sleep_completes_after_duration");
            return;
        }
        crate::runtime::block_on(async {
            let start = Instant::now();
            sleep(Duration::from_millis(20)).await;
            assert!(start.elapsed() >= Duration::from_millis(20));
        });
    }

    #[test]
    fn timeout_ok_when_inner_finishes_first() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping timeout_ok_when_inner_finishes_first");
            return;
        }
        crate::runtime::block_on(async {
            let result = timeout(Duration::from_secs(5), async { 42 }).await;
            assert_eq!(result, Ok(42));
        });
    }

    /// F-322: 最初の poll で終わる Future にはタイマーを作らない（時計も読まない）。終わらない Future には作る
    /// （io_uring を使わない）
    #[test]
    fn timeout_makes_no_timer_for_a_future_that_is_ready_at_once() {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut ready = timeout(Duration::from_secs(30), async { 7 });
        // SAFETY: この関数の中でムーブしない
        let ready = unsafe { Pin::new_unchecked(&mut ready) };
        assert_eq!(ready.poll(&mut cx), Poll::Ready(Ok(7)));
        assert!(!has_timers(), "a ready future must not register a timer");

        {
            let mut pending = timeout(Duration::from_secs(30), std::future::pending::<()>());
            // SAFETY: このブロックの中でムーブしない
            let pending = unsafe { Pin::new_unchecked(&mut pending) };
            assert_eq!(pending.poll(&mut cx), Poll::Pending);
            assert!(has_timers(), "a pending future needs its timer");
        }
        assert_eq!(
            next_deadline(),
            None,
            "the timer is released with the future"
        );
    }

    #[test]
    fn timeout_elapsed_when_inner_never_finishes() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping timeout_elapsed_when_inner_never_finishes");
            return;
        }
        crate::runtime::block_on(async {
            let result = timeout(Duration::from_millis(20), std::future::pending::<()>()).await;
            assert_eq!(result, Err(Elapsed));
        });
    }

    /// B-72: Sleep を満了前に drop すると、スロットが即座に解放され（ヒープに
    /// stale エントリのみが残り）、カーネルへタイマーがアームされたままにならないこと。
    #[test]
    fn dropping_sleep_frees_slot_without_arming_kernel_timer() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping dropping_sleep_frees_slot_without_arming_kernel_timer"
            );
            return;
        }
        crate::runtime::block_on(async {
            {
                let mut s = sleep(Duration::from_secs(30));
                // 1 回 poll して登録させる（token 発行・ヒープへ push）。30 秒先の
                // デッドラインなので確実に Pending が返る。
                let waker = noop_waker();
                let mut cx = Context::from_waker(&waker);
                assert_eq!(Pin::new(&mut s).poll(&mut cx), Poll::Pending);
            }
            // drop 後は live なデッドラインが存在しない（stale エントリは
            // next_deadline() が遅延パージして無視する）。
            assert_eq!(
                next_deadline(),
                None,
                "dropped Sleep must not leave a live deadline"
            );
        });
    }

    /// B-117: I/O が先に終わってキャンセルされたタイマーがヒープに溜まり続けないこと
    /// （io_uring を使わない TimerState 単体のテスト）。
    #[test]
    fn cancelled_timers_do_not_accumulate_in_heap() {
        let mut st = TimerState::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        for _ in 0..100_000 {
            let t = st.register(deadline, false);
            st.cancel(t);
        }
        assert_eq!(st.live, 0);
        assert!(
            st.heap.len() <= TimerState::PREALLOC * 4 + 1,
            "heap grew to {} entries",
            st.heap.len()
        );
    }

    /// F-187: graceful shutdown でアイドル待ちのタイマーだけが満了し、以後のアイドル待ちは
    /// 登録した時点で満了済みになる。通常のタイマーには影響しない。
    #[test]
    fn expire_idle_fires_only_idle_timers() {
        let mut st = TimerState::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        let idle = st.register(deadline, true);
        let busy = st.register(deadline, false);
        st.expire_idle();
        assert!(st.take_fired(idle), "idle timer not expired");
        assert!(!st.take_fired(busy), "non-idle timer expired");
        let later = st.register(deadline, true);
        assert!(
            st.take_fired(later),
            "idle timer registered after shutdown must fire"
        );
        st.cancel(busy);
        assert_eq!(st.live, 0);
        assert_eq!(st.next_deadline(), None);
    }

    /// B-117: 圧縮しても生存しているタイマーは失われず、期限で満了すること。
    #[test]
    fn compaction_keeps_live_timers() {
        let mut st = TimerState::new();
        let base = Instant::now();
        let keep: Vec<u64> = (0..10)
            .map(|i| st.register(base + Duration::from_secs(10 + i), false))
            .collect();
        for _ in 0..50_000 {
            let t = st.register(base + Duration::from_secs(30), false);
            st.cancel(t);
        }
        assert_eq!(st.live, 10);
        assert_eq!(st.next_deadline(), Some(base + Duration::from_secs(10)));
        st.fire_expired(base + Duration::from_secs(25));
        for t in keep {
            assert!(st.take_fired(t), "live timer lost by compaction");
        }
        assert_eq!(st.live, 0);
    }

    /// 何もしない Waker（poll 1 回だけを目的とする手動 poll 用）。
    fn noop_waker() -> Waker {
        use std::task::{RawWaker, RawWakerVTable};
        const VTABLE: RawWakerVTable = RawWakerVTable::new(
            |_| RawWaker::new(std::ptr::null(), &VTABLE),
            |_| {},
            |_| {},
            |_| {},
        );
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }
}
