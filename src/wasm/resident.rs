//! 使い回すインスタンス（`[[wasm.modules]] instance_reuse = true`）の持ち方と借り方（F-271・B-177・F-425）。
//!
//! `_start`・`proxy_on_vm_start`・`proxy_on_configure` を済ませたインスタンス（Store + Instance）を、ワーカーのスレッド
//! ごと・（モジュール, 設定）ごとに 1 つ持つ（[`Resident`]）。1 つのインスタンスに複数の要求の http context が同時に住む。
//! どれもワーカーのスレッドの中だけで使い、ロックは使わない。
//!
//! - **借りる**: コールバックの間はインスタンスを取り出して使う（[`Lease`]）。塞がっていたら、新しく作らずに先着順で待つ
//!   （[`InstanceSlot::acquire`]）。待つのは、相手のコールバックが譲っている途中か、作っている途中のときだけ。
//!   待つのは 1 つの段で約 1 秒まで（[`QueueWait`]）。
//! - **`http_call` を待つ間は返す**: 要求のホスト側の状態（[`HttpContext`]）を取り出してインスタンスを返し（[`Parked`]）、
//!   応答が来たら借り直して戻す。CPU の予算も取り出して入れ直す（待つ間にほかの要求が使った分と混ぜない・増やさない）。
//!   `http_call` の中身は [`Parked`] からしか取れないので、借りたまま待つ形は書けない。
//! - **途中で落ちた要求のコールバックは終わりまで走らせる**: コールバックのフューチャはインスタンスの箱（[`Runner`]）が
//!   持つ。要求が落ちたら、箱ごとワーカーのタスクへ渡し、譲りながら終わりまで回してから次の要求へ渡す（[`Running`]）。
//!   その場で回し切ると（譲らないので）ワーカーのほかの要求が全部止まり、捨てると root の状態とほかの要求の context を失う。
//! - **落ちたインスタンスは生き返らない**: トラップ・エラーの枠（[`InstanceSlot`]）は死んだ印を付け、次に使う要求が新しい枠を
//!   作る。死んだ枠に context を持っていた要求の以後の段は呼ばない（前の段を見ていない context で後の段を呼ぶと、前の段で
//!   決めたことが既定の値に戻る。`failure_policy` に従う。`instance_lost`）。
//! - ルートごとにプラグインの設定（`configuration`）を上書きできるので、設定ごとに別のインスタンスにする
//!   （`on_configure` は作ったときの設定で 1 回だけ走るため）。
//!
//! - **数は設定だけで決まる**: 組（モジュール, 設定）は設定の読み込みが中身で 1 つに揃える（[`super::resident_set`]）。リロードで
//!   どのルートも使わなくなった組のインスタンスは、表から外して、そこに context を持つ要求だけに持たせる（[`release_unused`]）。
//!   交代したインスタンスは、スレッドごとに組 1 つに 1 つまで（[`Resident::note_retired`]）。
//!
//! 借用の決まり: `LOCAL`・`RETIRED`・`Resident::state` を借りている間に、ゲストの呼び出し・await・Store の破棄・`spawn`・`wake` を
//! しない（どれも、ここへ戻って来得る）。

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use wasmtime::{Instance, Store};

use super::context::{HostState, HttpContext};
use super::exports::{Callback, Chain, Step};
use super::metering::{Budget, Limits, Window};
use super::resident_set::EngineResidents;
use super::runner::{ChainJob, Guest, Job, JobOut, Runner};
use super::types::PendingHttpCall;
use super::wait_list::WaitList;

/// 新しいインスタンスの最初の http context の ID（1 は root）
const FIRST_CONTEXT_ID: i32 = 2;

/// http context の ID をここまで使ったインスタンスは、新しい要求には使わない（次の要求から新しいインスタンスに替える）
const LAST_CONTEXT_ID: i32 = i32::MAX - 1;

thread_local! { pub(crate) static MUT: Cell<u32> = const { Cell::new(0) }; }
pub(crate) fn mutant(n: u32) -> bool {
    MUT.with(Cell::get) == n
}

/// 1 つの段が、塞がっているインスタンスを待つ時間の上限（1 回のコールバックの実時間の上限〈`Window::Callback`〉と同じ
/// 約 1 秒。B-1065）。
///
/// 1 秒ちょうどにしない: 1 秒以上のタイマーは、期限を実行器の粗い時計から数える（`runtime::time::sleep`）。長いコールバックが
/// 続いて走れるタスクの尽きないワーカー（列ができるのはこのとき）では、その時計が 1 秒ほど古いことがあり、待ち始めてすぐに
/// 満了する
const MAX_QUEUE_WAIT: Duration = Duration::from_millis(999);

/// 1 つの段がインスタンスの列で待てる残りの時間（[`MAX_QUEUE_WAIT`]）。並んでいる間にインスタンスが捨てられて並び直しても
/// 延びない。インスタンスを作っている間は数えない（作る側に上限がある。`Window::Lifecycle`）
pub(crate) struct QueueWait(pub(super) Duration);

impl QueueWait {
    pub(crate) fn new() -> Self {
        #[cfg(test)]
        if let Some(limit) = super::resident_tests::queue_wait() {
            return Self(limit);
        }
        if mutant(39) {
            return Self(Duration::from_secs(1));
        }
        Self(MAX_QUEUE_WAIT)
    }
}

/// インスタンスを借りられなかった理由
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoInstance {
    /// 捨てられた
    Lost,
    /// 塞がったまま、待つ時間の上限（[`QueueWait`]）が過ぎた
    Busy,
}

/// 空いているインスタンス
pub(crate) struct PooledInstance {
    guest: Guest,
    runner: Runner,
    /// 次の要求に使う http context の ID
    next_context_id: i32,
}

impl PooledInstance {
    /// 起動時のコールバックを済ませたインスタンスから作る
    pub(crate) fn new(mut store: Store<HostState>, instance: Instance, limits: &Limits) -> Self {
        super::metering::exclude_yields(&mut store, limits);
        Self {
            guest: Guest { store, instance },
            runner: Runner::new(limits),
            next_context_id: FIRST_CONTEXT_ID,
        }
    }
}

/// 1 つのインスタンスと、そこに住む http context の管理
pub(crate) struct InstanceSlot {
    /// 借りている間は `None`
    inst: RefCell<Option<PooledInstance>>,
    /// 塞がっている間に待つ人（先着順。返す人が先頭へ直に手渡すので、後から来た人は割り込めない）
    waiters: WaitList,
    /// 返した人が先頭の人（席の番号）へ手渡し、まだ受け取られていないインスタンス
    handed: RefCell<Option<(usize, PooledInstance)>>,
    /// トラップ等で捨てた（生き返らない）
    dead: Cell<bool>,
    /// 終わった要求の context（次に使うときに `proxy_on_delete` する）
    pending_delete: RefCell<Vec<i32>>,
    /// 要求が落ちた後に、ワーカーのタスクが `proxy_on_delete` まで済ませた context（要求の並びにはまだ ID が残っている。
    /// もう 1 度消すと、SDK は知らない ID でトラップする）
    already_deleted: RefCell<Vec<i32>>,
    /// `http_call` を待つ要求が、自分の context の代わりに Store へ置く空の context
    spare: RefCell<Option<Box<HttpContext>>>,
    /// 作ったときのプラグインの設定（同じ設定の要求にだけ使う）
    pub(crate) configuration: Arc<[u8]>,
    /// `fail_reload` のモジュールの作り直しの世代（落ちた要求のコールバックが失敗したときに進める）
    reload: Option<Arc<AtomicU64>>,
    /// どのルートも使わなくなった組の持ち主（このインスタンスを使う要求が残っている間だけ、持ち主も残す。
    /// [`State::Leaving`]）
    owner: RefCell<Option<Rc<Resident>>>,
}

impl InstanceSlot {
    /// インスタンスの無い（借りられている状態の）枠
    fn empty(configuration: Arc<[u8]>, reload: Option<Arc<AtomicU64>>) -> Rc<Self> {
        Rc::new(Self {
            inst: RefCell::new(None),
            waiters: WaitList::new(),
            handed: RefCell::new(None),
            dead: Cell::new(false),
            pending_delete: RefCell::new(Vec::new()),
            already_deleted: RefCell::new(Vec::new()),
            spare: RefCell::new(None),
            configuration,
            reload,
            owner: RefCell::new(None),
        })
    }

    /// 初めから死んでいる枠（インスタンスを借りられずに段を飛ばした要求の印。以後の段も呼ばない）
    pub(crate) fn lost(configuration: Arc<[u8]>) -> Rc<Self> {
        let slot = Self::empty(configuration, None);
        slot.dead.set(true);
        slot
    }

    /// 試験用: インスタンスの無い枠
    #[cfg(test)]
    pub(crate) fn for_test(configuration: Arc<[u8]>) -> Rc<Self> {
        Self::empty(configuration, None)
    }

    /// インスタンスを借りる（塞がっていれば、先着順で `wait` まで待つ）。空いていれば、時計もタイマーも使わない。
    ///
    /// 時間切れと手渡しが重なったら手渡しが勝つ（`timeout` は内側を先に見る）。時間切れになったら列から抜ける（[`Acquire`] の
    /// `Drop`）ので、後ろの人は起こし忘れなく進む
    pub(crate) async fn lend(&self, wait: &mut QueueWait) -> Result<PooledInstance, NoInstance> {
        let free = self.inst.borrow_mut().take();
        if let Some(inst) = free {
            return Ok(inst);
        }
        if self.dead.get() {
            return Err(NoInstance::Lost);
        }
        if mutant(35) {
            return self.acquire().await.ok_or(NoInstance::Lost);
        }
        let since = Instant::now();
        match crate::runtime::time::timeout(wait.0, self.acquire()).await {
            Ok(Some(inst)) if mutant(46) && since.elapsed() > wait.0 => {
                self.release(inst);
                Err(NoInstance::Busy)
            }
            Ok(Some(inst)) => Ok(inst),
            Ok(None) => {
                if !mutant(40) {
                    wait.0 = wait.0.saturating_sub(since.elapsed());
                }
                Err(NoInstance::Lost)
            }
            Err(_) => Err(NoInstance::Busy),
        }
    }

    /// インスタンスを借りる（塞がっていれば先着順で待つ）。捨てられていれば `None`
    pub(crate) fn acquire(&self) -> Acquire<'_> {
        Acquire {
            slot: self,
            seat: None,
        }
    }

    /// 借りたインスタンスを返す（待つ人がいれば、先頭へ手渡して起こす）
    pub(crate) fn release(&self, inst: PooledInstance) {
        if self.dead.get() {
            return;
        }
        let next = if mutant(7) {
            self.waiters.pop_back()
        } else {
            self.waiters.pop_front()
        };
        match next {
            None => *self.inst.borrow_mut() = Some(inst),
            Some((seat, waker)) => {
                *self.handed.borrow_mut() = Some((seat, inst));
                waker.wake();
            }
        }
    }

    /// `seat` の人に手渡されたインスタンス
    fn take_handed(&self, seat: usize) -> Option<PooledInstance> {
        let mut handed = self.handed.borrow_mut();
        handed.take_if(|h| h.0 == seat).map(|h| h.1)
    }

    /// トラップ・エラーのインスタンスを捨てる（待っている人を全員起こす）
    pub(crate) fn discard(&self) {
        self.dead.set(true);
        // 取り出してから落とす（Store の破棄の間、枠を借りない）
        let inst = self.inst.borrow_mut().take();
        drop(inst);
        let spare = self.spare.borrow_mut().take();
        drop(spare);
        if mutant(12) {
            while self.waiters.pop_front().is_some() {}
        }
        self.waiters.wake_all();
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.get()
    }

    /// 要求が `on_log` まで行かずに終わった: 次に使うときに `proxy_on_delete` する（もう済んでいれば何もしない）
    pub(crate) fn end_context(&self, context_id: i32) {
        if self.dead.get() || self.forget_deleted(context_id) {
            return;
        }
        self.pending_delete.borrow_mut().push(context_id);
    }

    /// 要求が落ちた後に、ワーカーのタスクがこの context を消し終えたか
    pub(crate) fn was_deleted(&self, context_id: i32) -> bool {
        self.already_deleted.borrow().contains(&context_id)
    }

    /// [`Self::was_deleted`] なら、その印を外して真
    fn forget_deleted(&self, context_id: i32) -> bool {
        let mut deleted = self.already_deleted.borrow_mut();
        match deleted.iter().position(|&d| d == context_id) {
            Some(i) => {
                deleted.swap_remove(i);
                true
            }
            None => false,
        }
    }

    /// ワーカーのタスクが、落ちた要求の context を消し終えた。要求の並びが先に終わっていれば消す予定から外し、まだなら
    /// 印を残す
    fn note_deleted(&self, context_id: i32) {
        if mutant(9) {
            return;
        }
        let mut pending = self.pending_delete.borrow_mut();
        match pending.iter().position(|&d| d == context_id) {
            Some(i) => {
                pending.swap_remove(i);
            }
            None => self.already_deleted.borrow_mut().push(context_id),
        }
    }

    /// 消す予定の context を `max` 個まで取り出す
    pub(crate) fn take_pending_deletes(&self, max: usize) -> Vec<i32> {
        let mut pending = self.pending_delete.borrow_mut();
        if pending.is_empty() {
            return Vec::new();
        }
        let n = pending.len().min(max);
        pending.drain(..n).collect()
    }

    /// 消す予定の context の数（試験用）
    #[cfg(test)]
    pub(crate) fn pending_deletes(&self) -> usize {
        self.pending_delete.borrow().len()
    }

    /// 待つ人の列の様子（試験用）
    #[cfg(test)]
    pub(super) fn queue(&self) -> super::wait_list::Stats {
        self.waiters.stats()
    }
}

/// [`InstanceSlot::acquire`]
pub(crate) struct Acquire<'a> {
    slot: &'a InstanceSlot,
    /// 列の席（並んでから、借りるか落ちるまで）
    seat: Option<usize>,
}

impl Future for Acquire<'_> {
    type Output = Option<PooledInstance>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let slot = self.slot;
        if slot.dead.get() {
            return Poll::Ready(None);
        }
        if let Some(seat) = self.seat {
            let handed = slot.take_handed(seat);
            if handed.is_none() {
                slot.waiters.refresh(seat, cx.waker());
                return Poll::Pending;
            }
            self.seat = None;
            slot.waiters.leave(seat);
            return Poll::Ready(handed);
        }
        let free = slot.inst.borrow_mut().take();
        if free.is_some() {
            return Poll::Ready(free);
        }
        self.seat = Some(slot.waiters.join(cx.waker()));
        Poll::Pending
    }
}

/// 待っている要求が落ちた（切断・時間切れ）: 列から抜け、手渡された後なら次の人へ回す
impl Drop for Acquire<'_> {
    fn drop(&mut self) {
        let Some(seat) = self.seat.take() else {
            return;
        };
        let handed = self.slot.take_handed(seat);
        if handed.is_some() || !mutant(50) {
            self.slot.waiters.leave(seat);
        }
        if let Some(inst) = handed.filter(|_| !mutant(8)) {
            self.slot.release(inst);
        }
    }
}

/// インスタンスを 1 つ作るフューチャ（起動時のコールバックまで。何も借りない）
pub(crate) type Start = Pin<Box<dyn Future<Output = anyhow::Result<PooledInstance>>>>;

/// インスタンスを作っている 1 回の試み。待っている要求の誰かが進め、終わったら全員が同じ結果を受け取る
struct Attempt {
    /// 作るフューチャ（進めている間は取り出している）
    start: RefCell<Option<Start>>,
    result: RefCell<Option<Result<Rc<InstanceSlot>, Rc<anyhow::Error>>>>,
    waiters: WaitList,
    /// 最後にフューチャを進めた人の席（フューチャはこの人だけを起こす）
    driver: Cell<Option<usize>>,
}

/// [`Attempt`] を待つ（待っている人は、自分が poll されるたびに作るフューチャを進める）
struct WaitStart {
    resident: Rc<Resident>,
    attempt: Rc<Attempt>,
    /// [`Attempt::waiters`] の席
    seat: Option<usize>,
    /// 結果を受け取った・ワーカーのタスクとして最後まで回している（落ちても引き継がない）
    settled: bool,
}

impl Future for WaitStart {
    type Output = Result<Rc<InstanceSlot>, Rc<anyhow::Error>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let attempt = Rc::clone(&self.attempt);
        if attempt.result.borrow().is_none() {
            // 進めている間は取り出しておく。進めている途中で panic したら、フューチャも結果も無くなる（次に見た人が
            // 失敗にする）
            let start = attempt.start.borrow_mut().take();
            let done = match start {
                Some(mut start) => match start.as_mut().poll(cx) {
                    Poll::Ready(r) => r,
                    Poll::Pending => {
                        *attempt.start.borrow_mut() = Some(start);
                        match self.seat {
                            Some(seat) => attempt.waiters.refresh(seat, cx.waker()),
                            None => self.seat = Some(attempt.waiters.join(cx.waker())),
                        }
                        attempt.driver.set(self.seat);
                        return Poll::Pending;
                    }
                },
                None => Err(anyhow::anyhow!("the instance start was interrupted")),
            };
            let r = self.resident.started(&attempt, done);
            *attempt.result.borrow_mut() = Some(r);
            if let Some(seat) = self.seat.take() {
                attempt.waiters.leave(seat);
            }
            attempt.waiters.wake_all();
        }
        self.settled = true;
        let r = attempt.result.borrow().clone();
        r.map_or(Poll::Pending, Poll::Ready)
    }
}

/// 作っている途中で、待っている要求が落ちた: 作るフューチャは最後に進めた人だけを起こすので、落ちたのがその人なら、先頭の
/// 1 人を起こして引き継ぐ（全員を起こすと、切断のたびに待っている全員がフューチャを進め直す）。
/// 誰もいなければ、ワーカーのタスクが終わりまで回す（切断の繰り返しで、作るのに時間のかかるモジュールがいつまでも
/// 作り終わらないことを防ぐ）
impl Drop for WaitStart {
    fn drop(&mut self) {
        let attempt = &self.attempt;
        if let Some(seat) = self.seat {
            attempt.waiters.leave(seat);
        }
        if self.settled {
            return;
        }
        if std::thread::panicking() {
            // 作るフューチャは失われた: ほかに待っている人が、次に見たときに失敗にする
            attempt.waiters.wake_all();
            return;
        }
        if attempt.result.borrow().is_some() {
            return;
        }
        if mutant(10) {
            self.resident.set_state(State::Empty);
            attempt.waiters.wake_all();
            return;
        }
        // この人のほかに待っている人がいる（表・この人・ほかの人が試みを持つ）
        if Rc::strong_count(attempt) > 2 {
            if mutant(79) {
                attempt.waiters.wake_all();
                return;
            }
            if mutant(80) {
                return;
            }
            if self.seat.is_some() && self.seat == attempt.driver.get() {
                // 誰も並んでいないのは、終わりまで回すタスクがまだ 1 度も進めていないとき（これから進める）
                if let Some((next, waker)) = attempt.waiters.front() {
                    // 起こした人が、進める前に落ちたときは、その人がまた次の人へ引き継ぐ
                    if !mutant(83) {
                        attempt.driver.set(Some(next));
                    }
                    waker.wake();
                }
            }
            return;
        }
        if crate::runtime::has_driver() {
            let rest = WaitStart {
                resident: Rc::clone(&self.resident),
                attempt: Rc::clone(attempt),
                seat: None,
                settled: true,
            };
            crate::runtime::spawn(async move {
                let _ = rest.await;
            });
        }
    }
}

/// (ワーカー, モジュール, 設定) に 1 つ。インスタンスを作り直しても同じものが残る
pub(crate) struct Resident {
    configuration: Arc<[u8]>,
    state: RefCell<State>,
    /// 見た作り直しの世代（[`ResidentPool::reload`]）
    generation: Cell<u64>,
    /// [`InstanceSlot::reload`]
    reload: Option<Arc<AtomicU64>>,
    /// [`ResidentPool::id`]
    pool: u64,
    engine: Arc<EngineResidents>,
    /// 今の設定のどのルートも使わない（前の設定で始まった要求だけが使う）
    leaving: Cell<bool>,
}

enum State {
    /// まだ無い（次に使う要求が作る）
    Empty,
    Building(Rc<Attempt>),
    /// 作った（死んでいれば、次に使う要求が作り直す）
    Live(Rc<InstanceSlot>),
    /// どのルートも使わなくなった組のもの（使う要求が終われば無くなる）
    Leaving(Weak<InstanceSlot>),
}

impl State {
    /// 今のインスタンスの枠（死んでいれば `None`）
    fn slot(&self) -> Option<Rc<InstanceSlot>> {
        match self {
            State::Live(slot) => Some(Rc::clone(slot)),
            State::Leaving(slot) => slot.upgrade(),
            State::Empty | State::Building(_) => None,
        }
        .filter(|s| !s.is_dead())
    }
}

/// 新しい要求には使わなくなったが、処理中の要求がまだ使っているかもしれないインスタンス
struct Retired {
    /// [`ResidentPool::id`]
    pool: u64,
    engine: std::sync::Weak<EngineResidents>,
    slot: Weak<InstanceSlot>,
}

impl Retired {
    /// まだ使われているインスタンスの枠
    fn slot(&self) -> Option<Rc<InstanceSlot>> {
        self.slot.upgrade().filter(|s| !s.is_dead())
    }
}

impl Resident {
    /// 今のインスタンスの枠（無ければ作る。作っている途中なら、その 1 回が終わるまで待つ）
    async fn live(
        self: &Rc<Self>,
        start: impl FnOnce() -> Start,
    ) -> anyhow::Result<Rc<InstanceSlot>> {
        let building = match &*self.state.borrow() {
            State::Live(slot) if !slot.is_dead() => return Ok(Rc::clone(slot)),
            State::Building(attempt) => Some(Rc::clone(attempt)),
            other => match other.slot() {
                Some(slot) => return Ok(slot),
                None => None,
            },
        };
        let attempt = building.unwrap_or_else(|| {
            // これから作るものは今の世代のもの（進めておかないと、トラップで捨てられた枠を待っていた要求が作り直した
            // インスタンスを、次の要求が世代の遅れと見てもう 1 度作り直す）
            if let (false, Some(generation)) = (mutant(17), &self.reload) {
                self.generation.set(generation.load(Ordering::Relaxed));
            }
            let attempt = Rc::new(Attempt {
                start: RefCell::new(Some(start())),
                result: RefCell::new(None),
                waiters: WaitList::new(),
                driver: Cell::new(None),
            });
            self.set_state(State::Building(Rc::clone(&attempt)));
            attempt
        });
        let wait = WaitStart {
            resident: Rc::clone(self),
            attempt,
            seat: None,
            settled: false,
        };
        // 失敗は待っていた全員で共有するので、文と種類だけを写して返す
        wait.await.map_err(|e| super::engine::shared_error(&e))
    }

    /// インスタンスを作っている間に待つ人の列の様子（試験用）
    #[cfg(test)]
    pub(super) fn start_queue(&self) -> Option<super::wait_list::Stats> {
        match &*self.state.borrow() {
            State::Building(attempt) => Some(attempt.waiters.stats()),
            _ => None,
        }
    }

    /// 状態を替える（前のものは、借用の外で落とす）
    fn set_state(&self, state: State) {
        let old = self.state.replace(state);
        drop(old);
    }

    /// 作り終えた・作れなかった
    fn started(
        self: &Rc<Self>,
        attempt: &Rc<Attempt>,
        r: anyhow::Result<PooledInstance>,
    ) -> Result<Rc<InstanceSlot>, Rc<anyhow::Error>> {
        let current = matches!(&*self.state.borrow(), State::Building(a) if Rc::ptr_eq(a, attempt));
        match r {
            Ok(inst) => {
                let slot =
                    InstanceSlot::empty(Arc::clone(&self.configuration), self.reload.clone());
                slot.release(inst);
                if current && self.leaving.get() && !mutant(65) {
                    self.hand_over(&slot);
                    self.note_retired(&slot);
                } else if current {
                    self.set_state(State::Live(Rc::clone(&slot)));
                }
                Ok(slot)
            }
            Err(e) => {
                if current {
                    self.set_state(State::Empty);
                }
                Err(Rc::new(e))
            }
        }
    }

    /// 新しい要求の context を作るために借りる。まだ 1 つも段を呼んでいない要求なので、並んでいる間にインスタンスが
    /// 捨てられたら、作り直しを待って進む。列で待つ時間は合わせて `wait` まで
    pub(crate) async fn checkout(
        self: &Rc<Self>,
        wait: &mut QueueWait,
        start: impl Fn() -> Start,
    ) -> anyhow::Result<(Rc<InstanceSlot>, PooledInstance)> {
        loop {
            let slot = if mutant(47) {
                match crate::runtime::time::timeout(wait.0, self.live(&start)).await {
                    Ok(slot) => slot?,
                    Err(_) => return Err(super::engine::no_instance(NoInstance::Busy)),
                }
            } else {
                self.live(&start).await?
            };
            if mutant(1) && slot.inst.borrow().is_none() {
                self.retire(&slot);
                continue;
            }
            let inst = match slot.lend(wait).await {
                Ok(inst) => inst,
                Err(NoInstance::Lost) => continue,
                Err(why @ NoInstance::Busy) => return Err(super::engine::no_instance(why)),
            };
            if inst.next_context_id < LAST_CONTEXT_ID || mutant(30) {
                return Ok((slot, inst));
            }
            // context の ID を使い切った: 静かに新しいものへ替える（処理中の要求は、終わるまで前のものを使う）
            self.retire(&slot);
            slot.release(inst);
        }
    }

    /// `slot` を新しい要求には使わない（捨てない。処理中の要求は自分の参照で最後まで使う）
    fn retire(&self, slot: &Rc<InstanceSlot>) {
        let current = self
            .state
            .borrow()
            .slot()
            .is_some_and(|s| Rc::ptr_eq(&s, slot));
        if current {
            if mutant(13) {
                slot.discard();
            }
            self.set_state(State::Empty);
            // 呼び出し元のほかに誰も使っていなければ、このまま無くなる
            if Rc::strong_count(slot) > 1 {
                self.note_retired(slot);
            }
        }
    }

    /// 作り直しの世代が進んでいたら、今のインスタンスを新しい要求には使わない。
    ///
    /// 前に交代したものを処理中の要求がまだ使っていて、交代すると枠を超える間は、替えずに今のものを使い続ける（空いてから、
    /// 次に来た要求で替える）。失敗したのは別のインスタンスで、今のものは壊れていない。前のものを捨てて替えると、1 つの
    /// ワーカーの失敗 2 回で、ほかの全部のワーカーの処理中の要求が失敗する。どのルートも使わなくなった組のものは替えない
    /// （前の設定で始まった要求が終われば無くなる）
    fn follow_generation(&self, generation: u64) {
        let current = match &*self.state.borrow() {
            State::Live(slot) if !slot.is_dead() => Some(Rc::clone(slot)),
            // 作っている途中・死んでいる・まだ無い: 次に使うものはこれから作る
            _ => None,
        };
        if let Some(slot) = current {
            if !self.can_retire() && !mutant(29) {
                if mutant(87) {
                    self.generation.set(generation);
                }
                return;
            }
            self.retire(&slot);
        }
        self.generation.set(generation);
    }

    /// どのルートも使わなくなった: 今のインスタンスを、使っている要求だけに持たせる（誰も使っていなければ、ここで落ちる）
    fn leave(self: &Rc<Self>) {
        self.leaving.set(true);
        let slot = self.state.borrow().slot();
        if let Some(slot) = slot {
            if mutant(56) {
                slot.discard();
                return;
            }
            self.hand_over(&slot);
            if Rc::strong_count(&slot) > 1 {
                self.note_retired(&slot);
            }
        }
    }

    /// インスタンスの持ち主を、使う要求に替える（要求 → 枠 → この持ち主。持ち主から枠へは弱い参照）
    fn hand_over(self: &Rc<Self>, slot: &Rc<InstanceSlot>) {
        *slot.owner.borrow_mut() = Some(Rc::clone(self));
        self.set_state(State::Leaving(Rc::downgrade(slot)));
    }

    /// `r` はこの組の、交代したインスタンスか
    fn owns(&self, r: &Retired) -> bool {
        r.pool == self.pool
            && r.slot()
                .is_some_and(|s| Arc::ptr_eq(&s.configuration, &self.configuration))
    }

    /// `r` はこのエンジンの、交代したインスタンスか
    fn same_engine(&self, r: &Retired) -> bool {
        std::ptr::eq(r.engine.as_ptr(), Arc::as_ptr(&self.engine))
    }

    /// 前に交代した、まだ使われているインスタンスを 1 つも捨てずに、今のものを交代できるか（[`Self::note_retired`] の上限）
    fn can_retire(&self) -> bool {
        RETIRED.with(|l| {
            let l = l.borrow();
            let in_use = l
                .iter()
                .filter(|r| self.same_engine(r) && r.slot().is_some());
            if mutant(82) {
                return !in_use
                    .clone()
                    .any(|r| self.owns(r) && r.slot().is_some_and(|s| s.inst.borrow().is_none()));
            }
            (mutant(88) || !in_use.clone().any(|r| self.owns(r)))
                && (mutant(81) || in_use.count() < self.engine.max_retired())
        })
    }

    /// `slot` を、交代したインスタンスとして数える。スレッドごとに、1 つの組に 1 つまで・エンジンで合わせて枠を足した組の数
    /// まで（枠の計算の前提。[`super::resident_set`]）。超えたら古い方から捨て、そこに context を持つ要求の以後の段を呼ばない
    /// （組が替わるリロードと、context の ID の使い切りだけ。作り直しの世代を追うときは [`Self::can_retire`] で待つ）
    fn note_retired(&self, slot: &Rc<InstanceSlot>) {
        let over = RETIRED.with(|l| {
            let mut l = l.borrow_mut();
            l.retain(|r| r.slot().is_some_and(|s| !Rc::ptr_eq(&s, slot)));
            let mut over = Vec::new();
            if let Some(i) = l.iter().position(|r| self.owns(r) && !mutant(58)) {
                over.push(l.remove(i));
            }
            while l.iter().filter(|r| self.same_engine(r)).count() >= self.engine.max_retired()
                && !mutant(59)
            {
                let Some(i) = l.iter().position(|r| self.same_engine(r)) else {
                    break;
                };
                over.push(l.remove(i));
            }
            l.push(Retired {
                pool: self.pool,
                engine: Arc::downgrade(&self.engine),
                slot: Rc::downgrade(slot),
            });
            over
        });
        for old in over.iter().filter_map(Retired::slot) {
            if mutant(67) {
                slot.discard();
            } else {
                old.discard();
            }
        }
    }
}

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

/// モジュールごとの持ち主（中身はワーカーのスレッドごと）
pub(crate) struct ResidentPool {
    id: u64,
    /// モジュールが捨てられたら、ほかのスレッドの持ち分も次に触ったときに捨てる
    alive: Arc<()>,
    /// 作り直しの世代（F-293 の `fail_reload`）
    generation: Arc<AtomicU64>,
    /// 失敗の方針が `fail_reload`
    fail_reload: bool,
    /// モジュールの名前
    module: Arc<str>,
    engine: Arc<EngineResidents>,
}

struct LocalEntry {
    id: u64,
    alive: std::sync::Weak<()>,
    residents: Vec<Rc<Resident>>,
    /// どのルートも使わなくなった組（使う要求が残っている間だけ在る）
    leaving: Vec<Weak<Resident>>,
    module: Arc<str>,
    engine: Arc<EngineResidents>,
    /// `residents` を最後に照らした組の一覧（[`super::resident_set::ResidentSet::id`]。0 はまだ）
    seen: u64,
}

impl LocalEntry {
    /// 組の一覧が替わっていたら、どのルートも使わなくなった組を表から外す
    fn take_unused(&mut self, unused: &mut Vec<Rc<Resident>>) {
        if mutant(55) {
            return;
        }
        let set = self.engine.set();
        let Some(set) = set.filter(|s| s.id() != self.seen) else {
            return;
        };
        self.seen = set.id();
        let (used, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut self.residents)
            .into_iter()
            .partition(|r| set.contains(&self.module, &r.configuration));
        self.residents = used;
        self.leaving.retain(|r| r.strong_count() > 0);
        self.leaving.extend(gone.iter().map(Rc::downgrade));
        unused.extend(gone);
    }
}

thread_local! {
    static LOCAL: RefCell<Vec<LocalEntry>> = const { RefCell::new(Vec::new()) };
    /// 交代したインスタンス（古い順）
    static RETIRED: RefCell<Vec<Retired>> = const { RefCell::new(Vec::new()) };
}

/// 今の設定のどのルートも使わない組のインスタンスを手放す（エンジンを引き継ぐリロードの後）。使っている要求があれば、その要求が
/// 終わったときに落ちる。組の一覧が替わっていなければ何もしない。
///
/// 要求ごとには呼ばない: ワーカーのルートの表が新しい設定のものに替わったとき・ワーカーのアイドル点・新しい組のインスタンスを
/// 作る前（古いものが枠に残ったまま作らない）
pub(crate) fn release_unused() {
    let unused = LOCAL
        .try_with(|l| {
            let mut unused = Vec::new();
            for e in l.borrow_mut().iter_mut() {
                e.take_unused(&mut unused);
            }
            unused
        })
        .unwrap_or_default();
    for r in unused {
        r.leave();
    }
}

/// 捨てられたモジュール（リロード前のエンジンのもの）の持ち分を捨てる
pub(crate) fn release_unloaded() {
    let old: Vec<LocalEntry> = LOCAL
        .try_with(|l| {
            let mut l = l.borrow_mut();
            // 普通は 1 つも無い（確保しない）
            if l.iter().all(|e| e.alive.strong_count() > 0) {
                return Vec::new();
            }
            let (live, old) = std::mem::take(&mut *l)
                .into_iter()
                .partition(|e| e.alive.strong_count() > 0);
            *l = live;
            old
        })
        .unwrap_or_default();
    drop(old);
}

/// このスレッドのインスタンスを全部手放す（ワーカーのスレッドの終わりで、ランタイムが生きているうちに呼ぶ。
/// スレッドローカルの破棄の中で Store を落とさない。B-118 と同じ）
pub(crate) fn release_local() {
    if mutant(31) {
        return;
    }
    let old = LOCAL
        .try_with(|l| std::mem::take(&mut *l.borrow_mut()))
        .unwrap_or_default();
    drop(old);
}

impl ResidentPool {
    pub(crate) fn new(module: Arc<str>, engine: Arc<EngineResidents>, fail_reload: bool) -> Self {
        Self {
            id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            alive: Arc::new(()),
            generation: Arc::new(AtomicU64::new(0)),
            fail_reload,
            module,
            engine,
        }
    }

    /// 全スレッドの使い回しているインスタンスを作り直させる（F-293 の `fail_reload`）。各スレッドは、次に来た新しい
    /// 要求から新しいインスタンスを使う（その前の交代で残ったものを処理中の要求がまだ使っていれば、それが終わってから。
    /// [`Resident::follow_generation`]）。処理中の要求は、終わるまで前のインスタンスを使う（ほかのワーカーの要求を
    /// 巻き添えにしない）
    pub(crate) fn reload(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// このスレッドの、`configuration` のインスタンスの持ち主（無ければ作る）
    pub(crate) fn resident(&self, configuration: &Arc<[u8]>) -> Rc<Resident> {
        release_unloaded();
        let generation = self.generation.load(Ordering::Relaxed);
        let known = LOCAL.with(|l| {
            let l = l.borrow();
            let entry = l.iter().find(|e| e.id == self.id)?;
            entry
                .residents
                .iter()
                .find(|r| Arc::ptr_eq(&r.configuration, configuration))
                .map(Rc::clone)
        });
        let resident = known.unwrap_or_else(|| self.new_resident(configuration, generation));
        if resident.generation.get() != generation {
            resident.follow_generation(generation);
        }
        resident
    }

    /// このスレッドで初めて使う組の持ち主を作る。今の設定のどのルートも使わない組（リロードの前に始まった要求が、リロードの
    /// 後で初めて段を呼んだ）は表に載せず、使う要求だけに持たせる
    #[cold]
    fn new_resident(&self, configuration: &Arc<[u8]>, generation: u64) -> Rc<Resident> {
        if !mutant(70) {
            release_unused();
        }
        let leaving = self
            .engine
            .set()
            .is_some_and(|s| !s.contains(&self.module, configuration))
            && !mutant(62);
        LOCAL.with(|l| {
            let mut l = l.borrow_mut();
            let i = match l.iter().position(|e| e.id == self.id) {
                Some(i) => i,
                None => {
                    l.push(LocalEntry {
                        id: self.id,
                        alive: Arc::downgrade(&self.alive),
                        residents: Vec::new(),
                        leaving: Vec::new(),
                        module: Arc::clone(&self.module),
                        engine: Arc::clone(&self.engine),
                        seen: 0,
                    });
                    l.len() - 1
                }
            };
            let entry = &mut l[i];
            if leaving {
                let known = entry
                    .leaving
                    .iter()
                    .filter_map(Weak::upgrade)
                    .find(|r| Arc::ptr_eq(&r.configuration, configuration));
                if let Some(r) = known {
                    return r;
                }
            }
            let r = Rc::new(Resident {
                configuration: Arc::clone(configuration),
                state: RefCell::new(State::Empty),
                generation: Cell::new(generation),
                reload: self.fail_reload.then(|| Arc::clone(&self.generation)),
                pool: self.id,
                engine: Arc::clone(&self.engine),
                leaving: Cell::new(leaving),
            });
            if leaving {
                entry.leaving.retain(|r| r.strong_count() > 0);
                entry.leaving.push(Rc::downgrade(&r));
            } else {
                entry.residents.push(Rc::clone(&r));
            }
            r
        })
    }

    /// 試験用: 組の一覧の無い持ち主
    #[cfg(test)]
    pub(crate) fn for_test(fail_reload: bool) -> Self {
        let engine = EngineResidents::new(&Default::default(), None, 0);
        Self::new(Arc::from("test"), Arc::new(engine), fail_reload)
    }

    /// このスレッドの今のインスタンスの枠（試験用）
    #[cfg(test)]
    fn live_slots(&self) -> Vec<Rc<InstanceSlot>> {
        LOCAL.with(|l| {
            l.borrow()
                .iter()
                .filter(|e| e.id == self.id)
                .flat_map(|e| &e.residents)
                .filter_map(|r| match &*r.state.borrow() {
                    State::Live(slot) if !slot.is_dead() => Some(Rc::clone(slot)),
                    _ => None,
                })
                .collect()
        })
    }

    /// このスレッドが新しい要求に使うインスタンスの数（試験用）
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.live_slots().len()
    }

    /// このスレッドで、交代したが処理中の要求がまだ使っているインスタンスの数（試験用）
    #[cfg(test)]
    pub(crate) fn retired(&self) -> usize {
        RETIRED.with(|l| {
            l.borrow()
                .iter()
                .filter(|r| r.pool == self.id && r.slot().is_some())
                .count()
        })
    }

    /// 使い回しのインスタンスを作り直させた回数（`fail_reload`。試験用）
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// このスレッドのインスタンスに溜まっている、消す予定の context の数（試験用）
    #[cfg(test)]
    pub(crate) fn pending_deletes(&self) -> usize {
        self.live_slots().iter().map(|s| s.pending_deletes()).sum()
    }

    /// このスレッドのインスタンスが次の要求に使う context の ID を置く（試験用。空いているときだけ）
    #[cfg(test)]
    pub(crate) fn set_next_context_id(&self, id: i32) {
        for slot in self.live_slots() {
            if let Some(inst) = slot.inst.borrow_mut().as_mut() {
                inst.next_context_id = id;
            }
        }
    }
}

/// 借りているインスタンスの枠。返さずに落ちたら枠を捨てる（インスタンスは戻らないので、待っている要求を永久に
/// 待たせない）
struct SlotGuard(Option<Rc<InstanceSlot>>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            slot.discard();
        }
    }
}

/// 使い回すインスタンスの、戻る先
struct Home {
    runner: Runner,
    slot: SlotGuard,
    next_context_id: i32,
}

/// 走っているコールバックと、終わった後のインスタンスの戻し方
struct Abandoned {
    home: Home,
    /// 要求の並びに載っていない context（要求が落ちたら、次に使うときに消す）
    one_shot: Option<i32>,
}

/// 要求の側の持ち手: 箱（[`Runner`]）の中のコールバックを進める。途中で落ちたら、箱ごとワーカーのタスクへ渡して、
/// 譲りながら終わりまで回す
struct Running(Option<Abandoned>);

impl Future for Running {
    type Output = (Guest, JobOut, Home);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(job) = self.0.as_mut() else {
            return Poll::Pending;
        };
        let Poll::Ready(done) = job.home.runner.poll(cx) else {
            return Poll::Pending;
        };
        match self.0.take() {
            Some(job) => Poll::Ready((done.guest, done.out, job.home)),
            None => Poll::Pending,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(job) = self.0.take() else {
            return;
        };
        // panic の巻き戻しの途中と、ランタイムの無いスレッド（単体試験・スレッドの終わり）は、続きを回す者がいないので
        // 捨てる（`SlotGuard` が枠を捨て、待っている要求を起こす）
        if std::thread::panicking() || !crate::runtime::has_driver() {
            return;
        }
        if mutant(2) {
            return;
        }
        if mutant(3) {
            let mut f = Box::pin(job.finish());
            let mut cx = Context::from_waker(std::task::Waker::noop());
            while f.as_mut().poll(&mut cx).is_pending() {}
            return;
        }
        crate::runtime::spawn(job.finish());
    }
}

impl Abandoned {
    /// 落ちた要求のコールバックを終わりまで回し、インスタンスを次の要求へ渡す（CPU と実時間の上限は、呼び出しを始めた
    /// ときに入れたもの）
    async fn finish(mut self) {
        let done = poll_fn(|cx| self.home.runner.poll(cx)).await;
        let Home {
            runner,
            mut slot,
            next_context_id,
        } = self.home;
        let mut guest = done.guest;
        if let Some(e) = done.out.error() {
            let name = &guest.store.data().http_ctx.plugin_name;
            let reason = super::engine::failure_reason(e);
            if !mutant(25) {
                crate::metrics::inc_wasm_failure(name, "abandoned", reason, "continued");
            }
            crate::logging::log_throttled!(
                warn,
                "[wasm:{}] a callback of an abandoned request failed ({}): {:#}",
                name,
                reason,
                e
            );
            if let Some(generation) = slot.0.as_ref().and_then(|s| s.reload.as_ref()) {
                generation.fetch_add(u64::from(!mutant(26)), Ordering::Relaxed);
            }
            return;
        }
        let ctx = &mut guest.store.data_mut().http_ctx;
        ctx.release_http_calls();
        ctx.recycle();
        let Some(slot) = slot.0.take() else {
            return;
        };
        match (self.one_shot, done.deleted) {
            (Some(id), None) if !mutant(28) => slot.end_context(id),
            (None, Some(id)) => slot.note_deleted(id),
            _ => {}
        }
        slot.release(PooledInstance {
            guest,
            runner,
            next_context_id,
        });
    }
}

/// 1 つの段の間、インスタンスを借りている持ち主。
///
/// 使い回すインスタンスは [`Self::release`]・[`Self::fail`]・[`Self::park`] のどれかで必ず手放す。呼び出し（[`Self::call`]・
/// [`Self::call_chain`]）は持ち主を値で受けて返すので、呼んでいる間に外の I/O を待つ形は書けない。使い回さないモジュールの
/// 新しいインスタンス（[`Self::fresh`]）は、落ちれば捨てられる
pub(crate) struct Lease {
    guest: Guest,
    /// この段の http context の ID
    pub(crate) context_id: i32,
    /// context が要求の終わり（`on_log`）まで続く（B-177。偽なら段の終わりに消す）
    pub(crate) request_scoped: bool,
    /// まだ呼んでいない `proxy_on_context_create` の (context, 親)（F-319）
    pub(crate) create_pending: Option<(i32, i32)>,
    /// `proxy_on_context_create` を呼び始めた
    created: bool,
    /// 使い回すインスタンスの戻る先（使い回さないモジュールは `None`）
    home: Option<Home>,
}

impl Lease {
    /// 使い回さないモジュールの、この段だけのインスタンス（http context は作ってある）
    pub(crate) fn fresh(store: Store<HostState>, instance: Instance, context_id: i32) -> Self {
        Lease {
            guest: Guest { store, instance },
            context_id,
            request_scoped: false,
            create_pending: None,
            created: true,
            home: None,
        }
    }

    /// 前の段で作った context（`context_id`）で借りる
    pub(crate) fn resume_context(
        slot: Rc<InstanceSlot>,
        inst: PooledInstance,
        context_id: i32,
    ) -> Self {
        Self::pooled(slot, inst, context_id, true, true)
    }

    /// 新しい context の ID を取って借りる（まだ作っていない）
    pub(crate) fn new_context(
        slot: Rc<InstanceSlot>,
        mut inst: PooledInstance,
        request_scoped: bool,
    ) -> Self {
        let context_id = inst.next_context_id;
        inst.next_context_id = context_id.saturating_add(1);
        Self::pooled(slot, inst, context_id, request_scoped, false)
    }

    fn pooled(
        slot: Rc<InstanceSlot>,
        inst: PooledInstance,
        context_id: i32,
        request_scoped: bool,
        created: bool,
    ) -> Self {
        let PooledInstance {
            mut guest,
            runner,
            next_context_id,
        } = inst;
        // B-959: 段の終わり（`release`）まで、`http_call` を context に溜める
        guest.store.data_mut().http_ctx.http_calls_held = true;
        Lease {
            guest,
            context_id,
            request_scoped,
            create_pending: None,
            created,
            home: Some(Home {
                runner,
                slot: SlotGuard(Some(slot)),
                next_context_id,
            }),
        }
    }

    /// 使い回すインスタンスの枠（使い回さないモジュールは `None`）
    pub(crate) fn slot(&self) -> Option<&Rc<InstanceSlot>> {
        self.home.as_ref().and_then(|h| h.slot.0.as_ref())
    }

    pub(crate) fn store(&self) -> &Store<HostState> {
        &self.guest.store
    }

    pub(crate) fn store_mut(&mut self) -> &mut Store<HostState> {
        &mut self.guest.store
    }

    pub(crate) fn ctx(&self) -> &HttpContext {
        &self.guest.store.data().http_ctx
    }

    pub(crate) fn ctx_mut(&mut self) -> &mut HttpContext {
        &mut self.guest.store.data_mut().http_ctx
    }

    /// エクスポートを 1 つ呼ぶ（無ければ `None`。戻り値の無いコールバックは 0）
    pub(crate) async fn call(mut self, callback: Callback) -> (Self, Option<anyhow::Result<i32>>) {
        self.created |= matches!(callback, Callback::ContextCreate(..));
        let (lease, out) = self.run(Job::Call(callback)).await;
        match out {
            JobOut::Call(r) => (lease, r),
            JobOut::Chain(c) => (lease, c.error.map(Err)),
        }
    }

    /// 段を続けて呼ぶ（1 回のファイバーの出入り。[`super::exports::call_chain_with`]）
    pub(crate) async fn call_chain(mut self, job: ChainJob) -> (Self, Chain) {
        self.created |= matches!(job.steps.first(), Some(Step::ContextCreate(..)));
        let (lease, out) = self.run(Job::Chain(job)).await;
        match out {
            JobOut::Chain(c) => (lease, c),
            JobOut::Call(r) => (
                lease,
                Chain::failed(match r {
                    Some(Err(e)) => e,
                    _ => anyhow::anyhow!("the callbacks did not run"),
                }),
            ),
        }
    }

    /// 終わった要求の context を消す
    pub(crate) async fn delete_contexts(self, ids: Vec<i32>) -> (Self, anyhow::Result<()>) {
        let (lease, out) = self.run(Job::Deletes(ids)).await;
        match out {
            JobOut::Call(Some(Err(e))) => (lease, Err(e)),
            _ => (lease, Ok(())),
        }
    }

    async fn run(self, job: Job) -> (Self, JobOut) {
        let Lease {
            guest,
            context_id,
            request_scoped,
            create_pending,
            created,
            home,
        } = self;
        let (guest, out, home) = match home {
            // 使い回さないモジュールのインスタンスは要求が持ち、落ちたら捨てる。箱に入れない（コールバックごとの確保を
            // 足さない。段の入口のフューチャは、もう箱の中に在る。B-240）
            None => {
                let done = super::runner::run_job(guest, job).await;
                (done.guest, done.out, None)
            }
            Some(mut home) => {
                home.runner.start(guest, job);
                let (guest, out, home) = Running(Some(Abandoned {
                    home,
                    one_shot: (!request_scoped && created).then_some(context_id),
                }))
                .await;
                (guest, out, Some(home))
            }
        };
        let lease = Lease {
            guest,
            context_id,
            request_scoped,
            create_pending,
            created,
            home,
        };
        (lease, out)
    }

    /// 段が済んだインスタンスを返す。要求の中身（ヘッダ・本文）は消し、モジュールのものは残す（F-318）
    pub(crate) fn release(mut self) {
        self.ctx_mut().release_http_calls();
        let Some(Home {
            runner,
            mut slot,
            next_context_id,
        }) = self.home.take()
        else {
            return;
        };
        self.ctx_mut().recycle();
        if mutant(11) {
            self.store_mut().data_mut().metrics = Default::default();
        }
        if let Some(slot) = slot.0.take() {
            slot.release(PooledInstance {
                guest: self.guest,
                runner,
                next_context_id,
            });
        }
    }

    /// トラップ・エラーのインスタンスを捨てる
    pub(crate) fn fail(mut self) {
        self.ctx_mut().release_http_calls();
        // `home` の枠は、落ちるときに捨てられる（[`SlotGuard`]）
    }

    /// 次の `http_call` を 1 件取り出し、待つ間インスタンスを返す（要求のホスト側の状態と CPU の予算は取り出して持つ。
    /// 使い回さないモジュールは今のインスタンスを持ったまま待つ）。呼び出しが無ければ `Err`（借りたまま）。取り出したものは
    /// このワーカーだけが行う（B-959）
    pub(crate) fn park(mut self, limits: &Limits) -> Result<(Parked, PendingHttpCall), Self> {
        let Some(call) = self.ctx_mut().take_queued_http_call() else {
            return Err(self);
        };
        let Some(Home {
            runner,
            slot: mut guard,
            next_context_id,
        }) = self.home.take()
        else {
            return Ok((Parked(Waiting::Fresh(self)), call));
        };
        let Some(slot) = guard.0.take() else {
            return Ok((Parked(Waiting::Fresh(self)), call));
        };
        let budget = Budget::save(&self.guest.store, limits);
        let spare = slot.spare.borrow_mut().take();
        let mut ctx = spare.unwrap_or_else(|| Box::new(self.ctx().empty_like()));
        self.ctx_mut().swap_request(&mut ctx);
        let back = PooledInstance {
            guest: self.guest,
            runner,
            next_context_id,
        };
        let held = if mutant(5) {
            Some(back)
        } else {
            slot.release(back);
            None
        };
        let one_shot = OneShot((!self.request_scoped).then(|| (Rc::clone(&slot), self.context_id)));
        let waiting = Waiting::Returned {
            slot,
            ctx,
            one_shot,
            budget,
            context_id: self.context_id,
            held,
        };
        Ok((Parked(waiting), call))
    }
}

/// `http_call` を待っている要求（使い回すインスタンスは返してある）
pub(crate) struct Parked(Waiting);

enum Waiting {
    /// 使い回さないモジュール: 持ったまま待つ
    Fresh(Lease),
    Returned {
        slot: Rc<InstanceSlot>,
        /// 取り出した要求の状態。待っている間に要求が落ちたら、始めていない `http_call` は tick のスレッドへ移る
        /// （`HttpContext` の `Drop`。B-959）
        ctx: Box<HttpContext>,
        one_shot: OneShot,
        budget: Budget,
        context_id: i32,
        held: Option<PooledInstance>,
    },
}

/// 要求の並びに載っていない context。待っている間に要求が落ちたら、次に使うときに消す
struct OneShot(Option<(Rc<InstanceSlot>, i32)>);

impl Drop for OneShot {
    fn drop(&mut self) {
        if let (false, Some((slot, id))) = (mutant(27), self.0.take()) {
            slot.end_context(id);
        }
    }
}

impl Parked {
    /// 応答が来た: インスタンスを借り直して、要求の状態と CPU の予算を戻す（実時間の締切だけ引き直す。B-56）。待つ間に
    /// インスタンスが捨てられた・借り直す列で時間切れになったら `Err`（要求の状態も返す）
    pub(crate) async fn resume(
        self,
        limits: &Limits,
    ) -> Result<Lease, (Box<HttpContext>, NoInstance)> {
        match self.0 {
            Waiting::Fresh(mut lease) => {
                super::metering::rearm_wall(lease.store_mut(), limits, Window::Callback);
                Ok(lease)
            }
            Waiting::Returned {
                slot,
                mut ctx,
                mut one_shot,
                budget,
                context_id,
                held,
            } => {
                if let Some(h) = held {
                    slot.release(h);
                }
                let inst = match slot.lend(&mut QueueWait::new()).await {
                    Ok(inst) => inst,
                    Err(why) => return Err((ctx, why)),
                };
                let request_scoped = one_shot.0.take().is_none();
                let mut lease =
                    Lease::pooled(Rc::clone(&slot), inst, context_id, request_scoped, true);
                if mutant(6) {
                    let _ = super::metering::arm(lease.store_mut(), limits, Window::Callback);
                } else if let Err(e) = budget.restore(lease.store_mut(), limits) {
                    ftlog::debug!("[wasm] could not restore the CPU budget: {:#}", e);
                    lease.fail();
                    return Err((ctx, NoInstance::Lost));
                }
                if !mutant(15) {
                    lease.ctx_mut().swap_request(&mut ctx);
                }
                // 入れ替えて出てきた空の context は、次に待つ要求が使う
                ctx.http_calls_held = false;
                let old = slot.spare.borrow_mut().replace(ctx);
                drop(old);
                Ok(lease)
            }
        }
    }
}
