//! 使い回すインスタンス（[`super::resident`]）の root の context が後で受けるコールバック（F-425）: 周期の `proxy_on_tick`
//! （B-967）と、待たない `proxy_http_call` の応答（B-966）。どちらも、要求と同じインスタンスの root へ届ける。
//!
//! - 組（ワーカー, モジュール, 設定）の持ち主（[`Resident`]）が 1 つの [`Root`] を持つ。全部ワーカーのスレッドの中だけで使い、
//!   ロックもスレッドの間で共有する書き込みも無い。
//! - ホスト関数は、インスタンスの番号（[`HttpCalls`]）で [`INSTANCES`] の表を引く。引くのは、周期を置くとき・呼び出しを出す
//!   （流す）ときだけ。要求の段の入口と出口では引かない。
//! - タスク（周期・呼び出し）は、持ち主とインスタンスを弱い参照で持つ。どのルートも使わなくなった組・リロードで替わった
//!   エンジン・捨てられたインスタンスを生かし続けない。外の応答を待つ間も、インスタンスは借りない。
//! - 呼び出しの token は、出したインスタンスのもの。応答が来たときにそのインスタンスが無ければ、応答は捨てる（作り直した
//!   インスタンスの SDK は、知らない token でトラップする）。まだ始めていない呼び出しは、インスタンスが無くなっても送る
//!   （出したゲストには OK を返してある。B-959）。

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use super::context::HttpCalls;
use super::engine::{failure_reason, FilterEngine, MAX_DELETES_PER_USE, ROOT_CONTEXT_ID};
use super::exports::Callback;
use super::metering::{self, Limits, Window};
use super::persistent_context::{
    call_bytes, note_dropped_call, register_global_pending_call, MAX_GLOBAL_PENDING_BYTES,
    MAX_GLOBAL_PENDING_CALLS,
};
use super::resident::{InstanceSlot, Lease, NoInstance, PooledInstance, QueueWait, Resident};
use super::types::{HttpCallResponse, PendingHttpCall};
use crate::runtime::time::sleep;
use crate::system::CatchUnwindFuture;

/// 1 つの [`Root`] が同時に送る呼び出しの数（超えた分は列で待つ。列の上限は、tick のスレッドの登録と同じ
/// [`MAX_GLOBAL_PENDING_CALLS`]・[`MAX_GLOBAL_PENDING_BYTES`]）
const MAX_SENDING: usize = 256;

/// 失敗した呼び出しの応答は、送り始めてからこの時間より前には届けない。すぐに失敗する呼び出し（上流が無い・接続を断られた）の
/// 応答で同じ呼び出しを出し直すフィルタが、ワーカーを使い切らない
const MIN_FAILED_CALL: Duration = Duration::from_millis(0);

thread_local! {
    static INSTANCES: RefCell<Instances> = const {
        RefCell::new(Instances {
            last: 0,
            slots: Vec::new(),
        })
    };
}

/// このスレッドの使い回すインスタンスの番号の表
struct Instances {
    last: u32,
    slots: Vec<(u32, Weak<InstanceSlot>)>,
}

/// `slot` に番号を付ける（もう無いインスタンスの番号は、ここで表から外す）
pub(super) fn register(slot: &Rc<InstanceSlot>) -> u32 {
    let slot = Rc::downgrade(slot);
    INSTANCES
        .try_with(|t| {
            let mut t = t.borrow_mut();
            t.slots.retain(|(_, s)| s.strong_count() > 0);
            // 一周しても、使っている番号は付けない
            let mut id = t.last.wrapping_add(1);
            while t.slots.iter().any(|(used, _)| *used == id) {
                id = id.wrapping_add(1);
            }
            t.last = id;
            t.slots.push((id, slot));
            id
        })
        .unwrap_or(0)
}

/// 番号 `instance` のインスタンスの枠（捨てられていても、使う要求が残っていれば在る）
fn find(instance: u32) -> Option<Rc<InstanceSlot>> {
    INSTANCES
        .try_with(|t| {
            let t = t.borrow();
            let known = t.slots.iter().rev().find(|(id, _)| *id == instance);
            known.and_then(|(_, slot)| slot.upgrade())
        })
        .ok()
        .flatten()
}

/// ゲストの `proxy_set_tick_period_milliseconds`（起動が済んだインスタンス）。新しい要求が使わなくなったインスタンスのものは
/// 見ない
pub(super) fn set_tick_period(instance: u32, period_ms: u32) {
    let Some(slot) = find(instance) else { return };
    if let Some(root) = slot.root().filter(|r| r.instance.get() == instance) {
        root.set_period(period_ms);
    }
}

/// 誰も待たない `http_call` を送る（応答は、出したインスタンスの root へ届く）。上限を超えたら、捨てて数えて偽
pub(super) fn send(instance: u32, module: &str, call: PendingHttpCall) -> bool {
    let slot = find(instance).filter(|_| crate::runtime::has_driver());
    let Some((slot, root)) = slot.as_ref().and_then(|s| Some((s, s.root()?))) else {
        // ランタイムの無いスレッドでは送れない（単体試験・スレッドの終わり）
        return register_global_pending_call(module, call.token, call);
    };
    let bytes = call_bytes(module, &call);
    let accepted = root.push(Work {
        token: call.token,
        call: Some(call),
        slot: Rc::downgrade(slot),
        bytes,
    });
    if !accepted {
        note_dropped_call(module);
    }
    accepted
}

/// 応答を待っていた要求が先に終わった: 失敗の応答を root へ届ける（SDK は、token と context の組を応答が来るまで持ち続ける。
/// 使い回すインスタンスでは、届けないと切れた要求の数だけ残る）
pub(super) fn cancel(slot: &Rc<InstanceSlot>, token: u32) {
    if slot.is_dead() || !crate::runtime::has_driver() {
        return;
    }
    if let Some(root) = slot.root() {
        root.push(Work {
            token,
            call: None,
            slot: Rc::downgrade(slot),
            bytes: 0,
        });
    }
}

/// 応答を届ける仕事 1 つ
struct Work {
    token: u32,
    /// 送る呼び出し（無ければ、送らずに失敗を届ける。[`cancel`]）
    call: Option<PendingHttpCall>,
    /// 出したインスタンス
    slot: Weak<InstanceSlot>,
    bytes: usize,
}

struct Calls {
    waiting: VecDeque<Work>,
    /// 待っている呼び出しと、送っている呼び出しの大きさの合計
    bytes: usize,
    /// 列を空にするタスクの数（[`MAX_SENDING`] まで）
    tasks: usize,
}

/// 1 つの組の root の、周期と呼び出し（インスタンスを作り直しても同じものが残る）
pub(super) struct Root {
    module: Arc<str>,
    limits: Limits,
    resident: Weak<Resident>,
    /// 今のインスタンスの番号
    instance: Cell<u32>,
    /// `proxy_on_tick` の周期（ミリ秒。0 は呼ばない）
    period: Cell<u32>,
    /// 周期のタスクが在る
    ticking: Cell<bool>,
    /// 周期が変わった・終わる（眠っているタスクを起こす）
    changed: Cell<bool>,
    waker: RefCell<Option<Waker>>,
    /// 周期のタスクが続けて起動に失敗した数
    failed_starts: Cell<u32>,
    /// どのルートも使わなくなった
    closed: Cell<bool>,
    calls: RefCell<Calls>,
}

impl Root {
    pub(super) fn new(module: Arc<str>, limits: Limits, resident: Weak<Resident>) -> Rc<Self> {
        Rc::new(Self {
            module,
            limits,
            resident,
            instance: Cell::new(0),
            period: Cell::new(0),
            ticking: Cell::new(false),
            changed: Cell::new(false),
            waker: RefCell::new(None),
            failed_starts: Cell::new(0),
            closed: Cell::new(false),
            calls: RefCell::new(Calls {
                waiting: VecDeque::new(),
                bytes: 0,
                tasks: 0,
            }),
        })
    }

    /// 新しいインスタンス（番号 `instance`）に替わった。周期は、その起動のコールバックが置いたもの（置かなければ 0）にして、
    /// ここから数え直す
    pub(super) fn follow(self: &Rc<Self>, instance: u32, period_ms: u32) {
        self.instance.set(instance);
        self.failed_starts.set(0);
        if self.ticking.get() && !self.closed.get() {
            self.period.set(period_ms);
            self.wake();
        } else {
            self.set_period(period_ms);
        }
    }

    /// 周期を替える。同じ値なら、眠っている途中の周期を延ばさない（要求のたびに置き直すフィルタでも tick が来る）
    fn set_period(self: &Rc<Self>, period_ms: u32) {
        if self.closed.get() {
            return;
        }
        let same = self.period.replace(period_ms) == period_ms;
        if self.ticking.get() {
            if !same {
                self.wake();
            }
        } else if period_ms > 0 && crate::runtime::has_driver() {
            self.ticking.set(true);
            let task = tick(Ticking(Rc::clone(self)));
            crate::runtime::spawn_or_drop(CatchUnwindFuture::new(task));
        }
    }

    /// 周期を止める（どのルートも使わなくなった・持ち主が無くなった）。始めていない呼び出しは、送り終える
    pub(super) fn close(&self) {
        self.closed.set(true);
        self.period.set(0);
        self.wake();
    }

    fn wake(&self) {
        self.changed.set(true);
        let waker = self.waker.borrow_mut().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// `time` だけ眠る。途中で周期が変わったら（終わるときも）偽。
    ///
    /// 満了した [`sleep`] は 2 度 poll しない（もう 1 度 poll すると、起こされない待ちになる。F-187）: 満了を見た poll で
    /// このフューチャも終わる
    async fn nap(&self, time: Duration) -> bool {
        self.changed.set(false);
        let mut timer = pin!(sleep(time));
        let elapsed = poll_fn(|cx| {
            if self.changed.get() {
                return Poll::Ready(false);
            }
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(true);
            }
            let old = self.waker.borrow_mut().replace(cx.waker().clone());
            drop(old);
            Poll::Pending
        })
        .await;
        let old = self.waker.borrow_mut().take();
        drop(old);
        elapsed
    }

    /// 列に積み、手の空いたタスクが無ければ起こす。上限を超えるなら、積まずに偽
    fn push(self: &Rc<Self>, work: Work) -> bool {
        let mut calls = self.calls.borrow_mut();
        let bytes = calls.bytes.saturating_add(work.bytes);
        // 1 件だけで上限を超える呼び出しは、ほかに無いときに受ける（tick のスレッドの登録と同じ。B-971）
        if calls.waiting.len() >= MAX_GLOBAL_PENDING_CALLS
            || (work.bytes > 0 && bytes > MAX_GLOBAL_PENDING_BYTES && calls.bytes > 0)
        {
            drop(calls);
            return false;
        }
        calls.bytes = bytes;
        calls.waiting.push_back(work);
        let start = calls.tasks < MAX_SENDING;
        calls.tasks += usize::from(start);
        drop(calls);
        if start {
            let task = send_waiting(Sending(Rc::clone(self)));
            crate::runtime::spawn_or_drop(CatchUnwindFuture::new(task));
        }
        true
    }

    /// 周期のタスクが在るか（試験用）
    #[cfg(test)]
    pub(super) fn is_ticking(&self) -> bool {
        self.ticking.get()
    }

    /// 送り始めていない呼び出しの数（試験用）
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.calls.borrow().waiting.len()
    }

    /// 呼び出しを送っているタスクの数（試験用）
    #[cfg(test)]
    pub(super) fn sending(&self) -> usize {
        self.calls.borrow().tasks
    }

    /// 次の仕事を取り出す
    fn next(&self) -> Option<Work> {
        self.calls.borrow_mut().waiting.pop_front()
    }

    /// 借りているインスタンスの root のコールバックを 1 つ呼び、返す（失敗したら、数えて捨てる）。要求のコールバックと同じ
    /// 上限を入れ、同じに譲る。`response` は届ける応答とその token（無ければ `proxy_on_tick`）
    async fn call(
        &self,
        slot: Rc<InstanceSlot>,
        inst: PooledInstance,
        response: Option<(u32, HttpCallResponse)>,
    ) -> bool {
        let id = slot.id();
        let ended = slot.take_pending_deletes(0 * MAX_DELETES_PER_USE);
        let mut lease = Lease::resume_context(slot, inst, ROOT_CONTEXT_ID);
        if !ended.is_empty() {
            // 終わった要求の context を先に消す（切れた要求の失敗の応答を、もう無い要求のコールバックへ届けない）
            if let Err(e) = metering::arm(lease.store_mut(), &self.limits, Window::Callback) {
                return self.fail(lease, "delete", &e);
            }
            let (l, deleted) = lease.delete_contexts(ended).await;
            lease = l;
            if let Some(Err(e)) = deleted {
                return self.fail(lease, "delete", &e);
            }
        }
        let phase = if response.is_some() {
            "http_call_response"
        } else {
            "tick"
        };
        if let Err(e) = metering::arm(lease.store_mut(), &self.limits, Window::Callback) {
            return self.fail(lease, phase, &e);
        }
        let ctx = lease.ctx_mut();
        ctx.http_calls = HttpCalls::Root(id);
        let callback = match response {
            Some((token, response)) => {
                let sizes = (
                    response.headers.len() as i32,
                    response.body.len() as i32,
                    response.trailers.len() as i32,
                );
                ctx.http_call_responses.insert(token, response);
                ctx.current_http_call_token = Some(token);
                Callback::HttpCallResponse(ROOT_CONTEXT_ID, token as i32, sizes.0, sizes.1, sizes.2)
            }
            None => Callback::Tick(ROOT_CONTEXT_ID),
        };
        let (mut lease, out) = lease.call(callback).await;
        lease.ctx_mut().leave_root_callback();
        if let Some(Err(e)) = out {
            return self.fail(lease, phase, &e);
        }
        lease.release();
        true
    }

    /// root のコールバックの失敗: 数えて記録し、インスタンスを捨てる。`failure_policy` を当てる要求は無い。そのインスタンスに
    /// context を持つ処理中の要求は、要求のコールバックの失敗と同じに `instance_lost` になる
    fn fail(&self, lease: Lease, phase: &'static str, e: &anyhow::Error) -> bool {
        lease.fail();
        let reason = failure_reason(e);
        crate::metrics::inc_wasm_failure(&self.module, phase, reason, "continued");
        crate::logging::log_throttled!(
            warn,
            "[wasm:{}] {} of the plugin (root) context failed ({}); the instance is replaced: {:#}",
            self.module,
            phase,
            reason,
            e
        );
        false
    }
}

/// 周期のタスクの印（落ちたら下ろす）
struct Ticking(Rc<Root>);

impl Drop for Ticking {
    fn drop(&mut self) {
        self.0.ticking.set(false);
        // 眠っている途中で落ちた（実行器の終わり）
        let old = self.0.waker.borrow_mut().take();
        drop(old);
    }
}

/// 続けて `failures` 回失敗した後の間（`first` から 2 倍ずつ `max` まで。失敗していなければ 0）
fn delay(failures: u32, first: Duration, max: Duration) -> Duration {
    match failures.checked_sub(1) {
        Some(n) => first.saturating_mul(1 << n.min(16)).min(max),
        None => Duration::ZERO,
    }
}

/// 成功を挟まずに続けて落ちた `proxy_on_tick` の、次の回までの間（周期の方が長ければ周期）。短い周期で毎回落ちるモジュールが、
/// ワーカーごとに作り直しを回し続けない
pub(super) fn after_failed_ticks(failures: u32) -> Duration {
    delay(failures, Duration::from_millis(10), Duration::from_secs(1))
}

/// 周期のタスクが続けて起動に失敗した後の間（同じく）。要求が来れば、それを待たずに要求が作る
fn after_failed_starts(failures: u32) -> Duration {
    delay(failures, Duration::from_secs(1), Duration::from_secs(10))
}

/// リロードで使わなくなったインスタンスを手放す。アイドル点の来ない忙しいワーカーでも、周期と呼び出しのタスクが古い
/// インスタンスのコールバックを呼ばないように、呼ぶ前に毎回見る
fn release_replaced() {
    super::resident::release_unloaded();
    super::resident::release_unused();
}

/// 周期ごとに `proxy_on_tick` を呼ぶ。終わってから次の周期を数えるので、重ならない
async fn tick(ticking: Ticking) {
    let root = &ticking.0;
    // 成功を挟まずに続けて落ちた数
    let mut failures = 0;
    loop {
        let period = Duration::from_millis(u64::from(root.period.get()));
        if period.is_zero() {
            return;
        }
        let wait = period
            .max(after_failed_ticks(failures))
            .max(after_failed_starts(root.failed_starts.get()));
        if !root.nap(wait).await {
            continue;
        }
        release_replaced();
        let Some(resident) = root.resident.upgrade() else {
            return;
        };
        if root.closed.get() {
            return;
        }
        let Some(slot) = resident.live_slot() else {
            // 作っている途中なら、次の周期に見る。落ちた・まだ無いなら、要求を待たずに作り直す（最初の tick は、新しい root が
            // 置いた周期の後）
            restart(root, &resident).await;
            continue;
        };
        // 塞がったままなら、この回は飛ばす
        let Ok(inst) = slot.lend(&mut QueueWait::new()).await else {
            continue;
        };
        if root.period.get() == 0 {
            // 待っている間に止まった
            slot.release(inst);
            return;
        }
        if root.call(slot, inst, None).await {
            failures = 0;
        } else {
            failures = failures.saturating_add(1);
            restart(root, &resident).await;
        }
    }
}

/// 無くなったインスタンスを作り直す
async fn restart(root: &Root, resident: &Rc<Resident>) {
    let Some(started) = resident.restart().await else {
        return;
    };
    if let Err(e) = started {
        root.failed_starts
            .set(root.failed_starts.get().saturating_add(1));
        crate::logging::log_throttled!(
            warn,
            "[wasm:{}] could not start a new instance for proxy_on_tick; trying again later: {:#}",
            root.module,
            e
        );
    }
}

/// 列を空にするタスクの印（落ちたら数を戻す）
struct Sending(Rc<Root>);

impl Drop for Sending {
    fn drop(&mut self) {
        self.0.calls.borrow_mut().tasks -= 1;
    }
}

/// 列の呼び出しを 1 件ずつ行い、空になったら終わる
async fn send_waiting(sending: Sending) {
    let root = &sending.0;
    while let Some(work) = root.next() {
        let bytes = work.bytes;
        // 1 件の panic で、残りの呼び出しを失わない
        CatchUnwindFuture::new(finish(Rc::clone(root), work)).await;
        root.calls.borrow_mut().bytes -= bytes;
        // すぐに終わる呼び出しが続いても、ほかのタスクを待たせない
        crate::runtime::yield_now().await;
    }
}

/// 1 件を送って、応答を出したインスタンスの root へ届ける
async fn finish(root: Rc<Root>, work: Work) {
    let Work {
        token, call, slot, ..
    } = work;
    let response = match call {
        Some(call) => {
            let started = Instant::now();
            let response = FilterEngine::execute_http_call_inline(&root.module, call).await;
            if response.headers.iter().any(|(k, _)| k == b"x-wasm-error") {
                let left = MIN_FAILED_CALL.saturating_sub(started.elapsed());
                if !left.is_zero() {
                    sleep(left).await;
                }
            }
            response
        }
        None => HttpCallResponse {
            status_code: 504,
            headers: vec![(b"x-wasm-error".to_vec(), b"http_call_failed".to_vec())],
            body: b"HTTP call failed: the request that waited for it ended".to_vec(),
            trailers: Vec::new(),
        },
    };
    loop {
        release_replaced();
        let Some(slot) = slot.upgrade() else { return };
        let lent = slot.lend(&mut QueueWait::new()).await;
        match lent {
            Ok(inst) => {
                root.call(slot, inst, Some((token, response))).await;
                return;
            }
            Err(NoInstance::Lost) => return,
            // 過負荷: 並び直す（応答を捨てると、root は待ち続ける）
            Err(NoInstance::Busy) => {}
        }
        drop(slot);
        crate::runtime::yield_now().await;
    }
}
