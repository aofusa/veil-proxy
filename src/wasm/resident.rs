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

use std::cell::{Cell, OnceCell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use wasmtime::{Instance, Store};

use super::context::{HostState, HttpCalls, HttpContext};
use super::exports::{self, Callback, ChainIo, LogView, Step};
use super::metering::{Budget, Limits, Window};
use super::resident_set::EngineResidents;
use super::root::Root;
use super::runner::{Guest, Job, Runner};
use super::types::PendingHttpCall;
use super::wait_list::WaitList;
use crate::system::CatchUnwindFuture;

/// 新しいインスタンスの最初の http context の ID（1 は root）
const FIRST_CONTEXT_ID: i32 = 2;

/// http context の ID をここまで使ったインスタンスは、新しい要求には使わない（次の要求から新しいインスタンスに替える）
const LAST_CONTEXT_ID: i32 = i32::MAX - 1;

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
    /// root の周期と、待たない `http_call`（インスタンスの無い枠は `None`）
    root: Option<Rc<Root>>,
    /// このスレッドの中の番号（[`super::root::register`]）
    id: Cell<u32>,
}

impl InstanceSlot {
    /// インスタンスの無い（借りられている状態の）枠
    fn empty(
        configuration: Arc<[u8]>,
        reload: Option<Arc<AtomicU64>>,
        root: Option<Rc<Root>>,
    ) -> Rc<Self> {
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
            root,
            id: Cell::new(0),
        })
    }

    /// 初めから死んでいる枠（インスタンスを借りられずに段を飛ばした要求の印。以後の段も呼ばない）
    pub(crate) fn lost(configuration: Arc<[u8]>) -> Rc<Self> {
        let slot = Self::empty(configuration, None, None);
        slot.dead.set(true);
        slot
    }

    /// 試験用: インスタンスの無い枠
    #[cfg(test)]
    pub(crate) fn for_test(configuration: Arc<[u8]>) -> Rc<Self> {
        Self::empty(configuration, None, None)
    }

    /// [`Root`]（組のもの）
    pub(super) fn root(&self) -> Option<&Rc<Root>> {
        self.root.as_ref()
    }

    /// [`super::root::register`] の番号
    pub(super) fn id(&self) -> u32 {
        self.id.get()
    }

    /// 空いているインスタンスを借りる（塞がっている・捨てられていれば `None`）
    pub(crate) fn take_free(&self) -> Option<PooledInstance> {
        self.inst.borrow_mut().take()
    }

    /// インスタンスを借りる（塞がっていれば、先着順で `wait` まで待つ）。空いていれば、時計もタイマーも使わない。
    ///
    /// 時間切れと手渡しが重なったら手渡しが勝つ（`timeout` は内側を先に見る）。時間切れになったら列から抜ける（[`Acquire`] の
    /// `Drop`）ので、後ろの人は起こし忘れなく進む
    pub(crate) async fn lend(&self, wait: &mut QueueWait) -> Result<PooledInstance, NoInstance> {
        if let Some(inst) = self.take_free() {
            return Ok(inst);
        }
        if self.dead.get() {
            return Err(NoInstance::Lost);
        }
        let since = Instant::now();
        match crate::runtime::time::timeout(wait.0, self.acquire()).await {
            Ok(Some(inst)) => Ok(inst),
            Ok(None) => {
                wait.0 = wait.0.saturating_sub(since.elapsed());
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
        match self.waiters.pop_front() {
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
        let mut pending = self.pending_delete.borrow_mut();
        match pending.iter().position(|&d| d == context_id) {
            Some(i) => {
                pending.swap_remove(i);
            }
            None => self.already_deleted.borrow_mut().push(context_id),
        }
    }

    /// 消す予定の context があるか
    pub(crate) fn has_pending_deletes(&self) -> bool {
        !self.pending_delete.borrow().is_empty()
    }

    /// `context_id` が消す予定に在れば、取り出して真
    pub(crate) fn take_pending_delete(&self, context_id: i32) -> bool {
        let mut pending = self.pending_delete.borrow_mut();
        let found = pending.iter().position(|&d| d == context_id);
        found.map(|i| pending.swap_remove(i)).is_some()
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
        // `poll` と同じに、手渡しの分を取ってから席を返す（返した席の番号は、次に並ぶ人が使う）
        let handed = self.slot.take_handed(seat);
        self.slot.waiters.leave(seat);
        if let Some(inst) = handed {
            self.slot.release(inst);
        }
    }
}

/// インスタンスを 1 つ作るフューチャ（起動時のコールバックまで。何も借りない）
pub(crate) type Start = Pin<Box<dyn Future<Output = anyhow::Result<PooledInstance>>>>;

/// [`Start`] を何度でも作る（エンジンを借りない）
pub(crate) type Starter = Box<dyn Fn() -> Start>;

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
            // 進めている間は取り出しておく。進めている途中で panic したら、フューチャも結果も無くなる（[`Drop`] が失敗に
            // する）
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
                None => Err(interrupted()),
            };
            // 待っている要求がいない（表・この人が試みを持ち、もう 1 つは上の写し）
            let unwanted = self.settled && Rc::strong_count(&attempt) <= 3;
            let r = self.resident.started(&attempt, done, unwanted);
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
        // B-1180: ワーカーのタスク（`settled`）の panic でも、待っている要求を起こす
        if std::thread::panicking() {
            self.resident.interrupted(attempt);
            return;
        }
        if self.settled {
            return;
        }
        if attempt.result.borrow().is_some() {
            return;
        }
        // この人のほかに待っている人がいる（表・この人・ほかの人が試みを持つ）
        if Rc::strong_count(attempt) > 2 {
            if self.seat.is_some() && self.seat == attempt.driver.get() {
                // 誰も並んでいないのは、終わりまで回すタスクがまだ 1 度も進めていないとき（これから進める）
                if let Some((next, waker)) = attempt.waiters.front() {
                    // 起こした人が、進める前に落ちたときは、その人がまた次の人へ引き継ぐ
                    attempt.driver.set(Some(next));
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
            // スレッドの終わりの破棄の中では、ドライバが残っていても渡せないことがある（B-1152。作りかけは捨てる）
            // panic は、ワーカーのスレッドまで届かせない（B-1180）
            crate::runtime::spawn_or_drop(CatchUnwindFuture::new(async move {
                let _ = rest.await;
            }));
        }
    }
}

fn interrupted() -> anyhow::Error {
    anyhow::anyhow!("the instance start was interrupted")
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
    /// インスタンスの作り方（初めて作るときに置く）
    starter: OnceCell<Starter>,
    /// root の周期と、待たない `http_call`
    root: Rc<Root>,
}

/// 周期のタスクは、弱い参照でしか持ち主を見ない。長い周期で眠っていても、ここで終わる
impl Drop for Resident {
    fn drop(&mut self) {
        self.root.close();
    }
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
        self.live_for(false, start).await
    }

    /// `task`: 要求でなく、ワーカーのタスクが待つ（[`WaitStart::settled`]）
    async fn live_for(
        self: &Rc<Self>,
        task: bool,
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
            if let Some(generation) = &self.reload {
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
            settled: task,
        };
        // 失敗は待っていた全員で共有するので、文と種類だけを写して返す
        wait.await.map_err(|e| super::engine::shared_error(&e))
    }

    /// 要求を待たずに作っておく（今のインスタンスが在るか、作っている途中なら、それを使う）。ワーカーのタスクから呼ぶ: 途中で
    /// 要求が来たら、その要求も同じ 1 回を待って進める
    pub(crate) async fn prepare(
        self: &Rc<Self>,
        start: impl FnOnce() -> Start,
    ) -> anyhow::Result<()> {
        self.live_for(true, start).await.map(drop)
    }

    /// インスタンスを作るフューチャ。作り方は、初めてのときだけ `make` で作る
    pub(super) fn start_with(&self, make: impl FnOnce() -> Starter) -> Start {
        self.starter.get_or_init(make)()
    }

    /// 新しい要求が使う、今のインスタンスの枠（作っている途中・死んでいる・まだ無いなら `None`）
    pub(super) fn live_slot(&self) -> Option<Rc<InstanceSlot>> {
        match &*self.state.borrow() {
            State::Live(slot) if !slot.is_dead() => Some(Rc::clone(slot)),
            _ => None,
        }
    }

    /// 要求を待たずに、無くなったインスタンスを作り直す（周期のタスクから）。今のものが在る・誰かが作っている途中・どの
    /// ルートも使わないなら、何もしない（`None`）
    pub(super) async fn restart(self: &Rc<Self>) -> Option<anyhow::Result<()>> {
        let gone = match &*self.state.borrow() {
            State::Empty => true,
            State::Live(slot) => slot.is_dead(),
            State::Building(_) | State::Leaving(_) => false,
        };
        let starter = self.starter.get()?;
        if !gone || self.leaving.get() {
            return None;
        }
        Some(self.live_for(true, starter).await.map(drop))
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

    /// 作り終えた・作れなかった。`unwanted`: 使う要求が待っていない（ワーカーのタスクが回した）
    fn started(
        self: &Rc<Self>,
        attempt: &Rc<Attempt>,
        r: anyhow::Result<PooledInstance>,
        unwanted: bool,
    ) -> Result<Rc<InstanceSlot>, Rc<anyhow::Error>> {
        let current = matches!(&*self.state.borrow(), State::Building(a) if Rc::ptr_eq(a, attempt));
        match r {
            Ok(mut inst) => {
                let slot = InstanceSlot::empty(
                    Arc::clone(&self.configuration),
                    self.reload.clone(),
                    Some(Rc::clone(&self.root)),
                );
                let id = super::root::register(&slot);
                slot.id.set(id);
                // B-966: 起動の間に出した呼び出しも、これからの要求が待たずに残す呼び出しも、このインスタンスの root のもの。
                // B-967: 起動の間に置いた周期
                let ctx = &mut inst.guest.store.data_mut().http_ctx;
                ctx.http_calls = HttpCalls::Root(id);
                let period = ctx.tick_period_ms;
                ctx.recycle();
                ctx.leave_root_callback();
                slot.release(inst);
                if current && self.leaving.get() && unwanted {
                    // 作っている間に、どのルートも使わなくなった: このまま無くなる。交代したものに数えると、処理中の
                    // 要求が使っている前のインスタンスを、誰も使わないもののために捨てる
                    self.set_state(State::Empty);
                } else if current && self.leaving.get() {
                    self.hand_over(&slot);
                    self.note_retired(&slot);
                } else if current {
                    self.set_state(State::Live(Rc::clone(&slot)));
                    self.root.follow(id, period);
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

    /// `attempt` を待つ人が panic で落ちた。作るフューチャを失っていたら（それを進めている間の panic）、この試みを失敗にする:
    /// 待っている全員が失敗を受け取り、次に使う要求が作り直す。残っていれば、待っている人が続ける
    fn interrupted(self: &Rc<Self>, attempt: &Rc<Attempt>) {
        if attempt.result.borrow().is_none() && attempt.start.borrow().is_none() {
            let r = self.started(attempt, Err(interrupted()), false);
            *attempt.result.borrow_mut() = Some(r);
        }
        attempt.waiters.wake_all();
    }

    /// [`Self::checkout`] の普通の道: 今のインスタンスが空いていて、すぐに新しい context を作れるなら借りる。先にすることが
    /// ある（作る・待つ・替える・終わった要求の context を消す）なら、何もせずに `None`
    pub(crate) fn checkout_free(&self) -> Option<(Rc<InstanceSlot>, PooledInstance)> {
        let state = self.state.borrow();
        let State::Live(slot) = &*state else {
            return None;
        };
        if slot.has_pending_deletes() {
            return None;
        }
        let mut free = slot.inst.borrow_mut();
        let inst = free.take_if(|i| i.next_context_id < LAST_CONTEXT_ID)?;
        drop(free);
        Some((Rc::clone(slot), inst))
    }

    /// 新しい要求の context を作るために借りる。まだ 1 つも段を呼んでいない要求なので、並んでいる間にインスタンスが
    /// 捨てられたら、作り直しを待って進む。列で待つ時間は合わせて `wait` まで
    pub(crate) async fn checkout(
        self: &Rc<Self>,
        wait: &mut QueueWait,
        start: impl Fn() -> Start,
    ) -> anyhow::Result<(Rc<InstanceSlot>, PooledInstance)> {
        loop {
            let slot = self.live(&start).await?;
            let inst = match slot.lend(wait).await {
                Ok(inst) => inst,
                Err(NoInstance::Lost) => continue,
                Err(why @ NoInstance::Busy) => return Err(super::engine::no_instance(why)),
            };
            if inst.next_context_id < LAST_CONTEXT_ID {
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
    /// 次に来た要求で替える）。前のものを捨てて替えると、1 つのワーカーの失敗 2 回で、ほかの全部のワーカーの処理中の要求が
    /// 失敗する。
    ///
    /// すぐ作り直すのは、インスタンスを捨てた失敗（トラップ・上限切れ・作成の失敗）の時だけ（捨てた物の枠が空くので、ここを
    /// 通らずに、次に使う要求が作る）。インスタンスを捨てない失敗（止められない段での `Pause`）は、失敗したワーカーも、
    /// ほかのワーカーと同じに、退役が空いてから追う。今のインスタンスは壊れていないので、追うのが遅れても判定は弱まらない。
    /// どのルートも使わなくなった組のものは替えない（前の設定で始まった要求が終われば無くなる）
    fn follow_generation(&self, generation: u64) {
        let current = match &*self.state.borrow() {
            State::Live(slot) if !slot.is_dead() => Some(Rc::clone(slot)),
            // 作っている途中・死んでいる・まだ無い: 次に使うものはこれから作る
            _ => None,
        };
        if let Some(slot) = current {
            if !self.can_retire() {
                return;
            }
            self.retire(&slot);
        }
        self.generation.set(generation);
    }

    /// どのルートも使わなくなった: 今のインスタンスを、使っている要求だけに持たせる（誰も使っていなければ、ここで落ちる）
    fn leave(self: &Rc<Self>) {
        self.leaving.set(true);
        self.root.close();
        let slot = self.state.borrow().slot();
        if let Some(slot) = slot {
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
            !in_use.clone().any(|r| self.owns(r)) && in_use.count() < self.engine.max_retired()
        })
    }

    /// `slot` を、交代したインスタンスとして数える。スレッドごとに、1 つの組に 1 つまで・エンジンで合わせて枠を足した組の数
    /// まで（枠の計算の前提。[`super::resident_set`]）。超えたら古い方から捨て、そこに context を持つ要求の以後の段を呼ばない
    /// （組が替わるリロードと、context の ID の使い切りだけ。作り直しの世代を追うときは [`Self::can_retire`] で待つ）。
    /// リロードで替わったエンジンでは数えない（枠を使う新しいものが無い）
    fn note_retired(&self, slot: &Rc<InstanceSlot>) {
        if self.engine.is_retired() {
            return;
        }
        let over = RETIRED.with(|l| {
            let mut l = l.borrow_mut();
            l.retain(|r| r.slot().is_some_and(|s| !Rc::ptr_eq(&s, slot)));
            let mut over = Vec::new();
            if let Some(i) = l.iter().position(|r| self.owns(r)) {
                over.push(l.remove(i));
            }
            while l.iter().filter(|r| self.same_engine(r)).count() >= self.engine.max_retired() {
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
            old.discard();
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
    limits: Limits,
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

/// 今の設定のどのルートも使わない組のインスタンスを手放す（リロードの後。替わったエンジンのものは全部）。使っている要求があれば、
/// その要求が終わったときに落ちる。組の一覧が替わっていなければ何もしない。
///
/// 要求ごとには呼ばない: ワーカーのルートの表が新しい設定のものに替わったとき・ワーカーのアイドル点・新しい組のインスタンスを
/// 作る前（古いものが枠に残ったまま作らない）
pub(crate) fn release_unused() {
    let unused = LOCAL
        .try_with(|l| {
            let mut unused = Vec::new();
            let mut l = l.borrow_mut();
            for e in l.iter_mut() {
                e.take_unused(&mut unused);
            }
            // 捨てられたモジュールの、もう何も持たない項目（インスタンスは持っていないので、借りたまま落としてよい）
            l.retain(|e| !e.residents.is_empty() || e.alive.strong_count() > 0);
            unused
        })
        .unwrap_or_default();
    for r in unused {
        r.leave();
    }
}

/// 捨てられたモジュール（リロード前のエンジンのもの）の持ち分を捨てる
#[cold]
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
    let old = LOCAL
        .try_with(|l| std::mem::take(&mut *l.borrow_mut()))
        .unwrap_or_default();
    drop(old);
}

impl ResidentPool {
    pub(crate) fn new(
        module: Arc<str>,
        engine: Arc<EngineResidents>,
        fail_reload: bool,
        limits: Limits,
    ) -> Self {
        Self {
            id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            alive: Arc::new(()),
            generation: Arc::new(AtomicU64::new(0)),
            fail_reload,
            module,
            engine,
            limits,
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
        let generation = self.generation.load(Ordering::Relaxed);
        let mut unloaded = false;
        let known = LOCAL.with(|l| {
            let mut known = None;
            for e in l.borrow().iter() {
                if e.id == self.id {
                    known = e
                        .residents
                        .iter()
                        .find(|r| Arc::ptr_eq(&r.configuration, configuration))
                        .map(Rc::clone);
                } else {
                    unloaded |= e.alive.strong_count() == 0;
                }
            }
            known
        });
        if unloaded {
            release_unloaded();
        }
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
        release_unused();
        let leaving = self
            .engine
            .set()
            .is_some_and(|s| !s.contains(&self.module, configuration));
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
            let r = Rc::new_cyclic(|resident| Resident {
                configuration: Arc::clone(configuration),
                state: RefCell::new(State::Empty),
                generation: Cell::new(generation),
                reload: self.fail_reload.then(|| Arc::clone(&self.generation)),
                pool: self.id,
                engine: Arc::clone(&self.engine),
                leaving: Cell::new(leaving),
                starter: OnceCell::new(),
                root: Root::new(Arc::clone(&self.module), self.limits, Weak::clone(resident)),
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
        let limits = Limits::new(&Default::default());
        Self::new(Arc::from("test"), Arc::new(engine), fail_reload, limits)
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

    /// このスレッドの今のインスタンスの [`Root`]（試験用）
    #[cfg(test)]
    pub(super) fn root(&self) -> Option<Rc<Root>> {
        self.live_slots().first().and_then(|s| s.root.clone())
    }

    /// このスレッドの今のインスタンスを、コールバックが借りているか（試験用）
    #[cfg(test)]
    pub(super) fn lent(&self) -> bool {
        self.live_slots().iter().any(|s| s.inst.borrow().is_none())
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

/// 要求の側の持ち手: 箱（[`Runner`]）の中のコールバックを進め、終わったら借りている形（[`Lease`]）に戻す。途中で落ちたら、
/// 箱ごとワーカーのタスクへ渡して、譲りながら終わりまで回す
struct Running {
    job: Option<Abandoned>,
    context_id: i32,
    request_scoped: bool,
    created: bool,
}

impl Future for Running {
    type Output = (Lease, Option<anyhow::Result<i32>>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(job) = self.job.as_mut() else {
            return Poll::Pending;
        };
        let Poll::Ready(done) = job.home.runner.poll(cx) else {
            return Poll::Pending;
        };
        let Some(job) = self.job.take() else {
            return Poll::Pending;
        };
        let lease = Lease {
            guest: done.guest,
            context_id: self.context_id,
            request_scoped: self.request_scoped,
            create_pending: None,
            created: self.created,
            home: Some(job.home),
        };
        Poll::Ready((lease, done.out))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(job) = self.job.take() else {
            return;
        };
        // panic の巻き戻しの途中と、ランタイムの無いスレッド（単体試験・スレッドの終わり）は、続きを回す者がいないので
        // 捨てる（`SlotGuard` が枠を捨て、待っている要求を起こす）。スレッドの終わりの破棄の中では、ドライバが残っていても
        // 実行器が先に無くなっていることがあり、そのときも捨てる（B-1152）
        if std::thread::panicking() || !crate::runtime::has_driver() {
            return;
        }
        // panic したら、枠を捨てる（トラップと同じ。[`SlotGuard`]）。ワーカーのスレッドまでは届かせない（B-1180）
        crate::runtime::spawn_or_drop(CatchUnwindFuture::new(job.finish()));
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
        let deleted = done.deleted();
        let mut guest = done.guest;
        if let Some(Err(e)) = &done.out {
            let name = &guest.store.data().http_ctx.plugin_name;
            let reason = super::engine::failure_reason(e);
            crate::metrics::inc_wasm_failure(name, "abandoned", reason, "continued");
            crate::logging::log_throttled!(
                warn,
                "[wasm:{}] a callback of an abandoned request failed ({}): {:#}",
                name,
                reason,
                e
            );
            if let Some(generation) = slot.0.as_ref().and_then(|s| s.reload.as_ref()) {
                generation.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        // 続けて呼んだ段の結果（本文・ヘッダ・ローカル応答）を受け取る要求はもういない
        exports::clear_chain(&mut guest.store);
        let ctx = &mut guest.store.data_mut().http_ctx;
        ctx.recycle();
        ctx.leave_root_callback();
        let Some(slot) = slot.0.take() else {
            return;
        };
        match (self.one_shot, deleted) {
            (Some(id), None) => slot.end_context(id),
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
            guest,
            runner,
            next_context_id,
        } = inst;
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
    pub(crate) fn call(
        mut self,
        callback: Callback,
    ) -> impl Future<Output = (Self, Option<anyhow::Result<i32>>)> {
        self.created |= matches!(callback, Callback::ContextCreate(..));
        self.run(Job::Call(callback))
    }

    /// 段を続けて呼ぶ（1 回のファイバーの出入り。引数は [`exports::set_chain`]）。結果は [`Self::chain`] に残る
    pub(crate) fn call_chain(
        mut self,
        steps: &[Step],
        limits: &Limits,
        body: Option<bytes::Bytes>,
        log: LogView,
    ) -> impl Future<Output = (Self, Option<anyhow::Result<i32>>)> {
        self.created |= matches!(steps.first(), Some(Step::ContextCreate(..)));
        let arm = (*limits, Window::Callback);
        exports::set_chain(&mut self.guest.store, steps, arm, body, log);
        self.run(Job::Chain)
    }

    /// [`Self::call_chain`] の結果
    pub(crate) fn chain(&mut self) -> &mut ChainIo {
        &mut self.guest.store.data_mut().exports.chain_io
    }

    /// 終わった要求の context を消す
    pub(crate) fn delete_contexts(
        self,
        ids: Vec<i32>,
    ) -> impl Future<Output = (Self, Option<anyhow::Result<i32>>)> {
        self.run(Job::Deletes(ids))
    }

    async fn run(mut self, job: Job) -> (Self, Option<anyhow::Result<i32>>) {
        debug_assert!(self.create_pending.is_none());
        let Some(mut home) = self.home.take() else {
            // 使い回さないモジュールのインスタンスは要求が持ち、落ちたら捨てる。箱に入れない（コールバックごとの確保を
            // 足さない。段の入口のフューチャは、もう箱の中に在る。B-240）
            let (store, instance) = (&mut self.guest.store, self.guest.instance);
            let out = match job {
                Job::Deletes(ids) => super::runner::delete_all(store, instance, ids).await,
                Job::Call(callback) => exports::call_one(store, instance, callback).await,
                Job::Chain => Some(exports::run_set_chain(store, instance).await.map(|()| 0)),
            };
            return (self, out);
        };
        home.runner.start(self.guest, job);
        Running {
            job: Some(Abandoned {
                home,
                one_shot: (!self.request_scoped && self.created).then_some(self.context_id),
            }),
            context_id: self.context_id,
            request_scoped: self.request_scoped,
            created: self.created,
        }
        .await
    }

    /// 段が済んだインスタンスを返す。要求の中身（ヘッダ・本文）は消し、モジュールのものは残す（F-318）
    pub(crate) fn release(mut self) {
        // B-1153: 段の結果はストアに在る。返す前に取り出す（残すと、次の要求の段が置き直すときに失われる）
        debug_assert!(!self.store().data().exports.chain_io.holds_results());
        let Some(Home {
            runner,
            mut slot,
            next_context_id,
        }) = self.home.take()
        else {
            self.ctx_mut().release_http_calls();
            return;
        };
        // B-959: ワーカーが行わなかった `http_call` も、ここで root へ渡る
        self.ctx_mut().recycle();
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
        // B-1153: 待つ間はほかの要求が使う（[`Self::release`] と同じ）
        debug_assert!(!self.store().data().exports.chain_io.holds_results());
        let budget = Budget::save(&self.guest.store, limits);
        let spare = slot.spare.borrow_mut().take();
        let mut ctx = spare.unwrap_or_else(|| Box::new(self.ctx().empty_like()));
        self.ctx_mut().swap_request(&mut ctx);
        slot.release(PooledInstance {
            guest: self.guest,
            runner,
            next_context_id,
        });
        let waiting = Waiting::Returned {
            ctx,
            place: Place {
                slot,
                context_id: self.context_id,
                one_shot: !self.request_scoped,
                token: Some(call.token),
            },
            budget,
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
        /// 取り出した要求の状態。待っている間に要求が落ちたら、始めていない `http_call` は root へ渡る（`HttpContext` の
        /// `Drop`。B-959）。そのとき枠が要るので、`place` より先に落とす
        ctx: Box<HttpContext>,
        place: Place,
        budget: Budget,
    },
}

/// 応答を待つ要求の、戻る context
struct Place {
    slot: Rc<InstanceSlot>,
    context_id: i32,
    /// 要求の並びに載っていない context（待っている間に要求が落ちたら、次に使うときに消す）
    one_shot: bool,
    /// 待っている呼び出し（応答を届けられるようになったら外す）
    token: Option<u32>,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(token) = self.token {
            if self.one_shot {
                self.slot.end_context(self.context_id);
            }
            super::root::cancel(&self.slot, self.context_id, token);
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
            // 途中で落ちたら後の方から落ちる（`ctx` を `place` より先に）
            Waiting::Returned {
                mut place,
                mut ctx,
                budget,
            } => {
                let inst = match place.slot.lend(&mut QueueWait::new()).await {
                    Ok(inst) => inst,
                    Err(why) => return Err((ctx, why)),
                };
                place.token = None;
                let slot = Rc::clone(&place.slot);
                let mut lease = Lease::pooled(slot, inst, place.context_id, !place.one_shot, true);
                if let Err(e) = budget.restore(lease.store_mut(), limits) {
                    ftlog::debug!("[wasm] could not restore the CPU budget: {:#}", e);
                    lease.fail();
                    return Err((ctx, NoInstance::Lost));
                }
                lease.ctx_mut().swap_request(&mut ctx);
                // 入れ替えて出てきた空の context は、次に待つ要求が使う
                let old = place.slot.spare.borrow_mut().replace(ctx);
                drop(old);
                Ok(lease)
            }
        }
    }
}
