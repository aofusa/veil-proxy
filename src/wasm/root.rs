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
//!   （出したゲストには OK を返してある。B-959）。送る直前に、今の設定の権限でもう 1 度調べる（[`still_allowed`]）。
//! - root のコールバックは、組ごとに 1 つずつ（頼んだ順に）インスタンスの列へ並ぶ（[`Root::turn`]）。応答が一斉に来ても、要求が
//!   待つのは root のコールバック 1 つ分まで。
//! - 上限（組ごと）: 待つ呼び出しの数と大きさ（[`Root::push`]）・溜めている応答（[`MAX_HELD_BODIES`]）・tick が使う時間と、
//!   落ちるコールバックの作り直しの間（[`Root::rest`]）。

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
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
use super::wait_list::WaitList;
use crate::runtime::time::sleep;
use crate::system::CatchUnwindFuture;

/// 1 つの [`Root`] が同時に送る呼び出しの数（超えた分は列で待つ。列の上限は、tick のスレッドの登録と同じ
/// [`MAX_GLOBAL_PENDING_CALLS`]・[`MAX_GLOBAL_PENDING_BYTES`]）
const MAX_SENDING: usize = 256;

/// root のコールバック（起動を含む）が出した呼び出しは、列が一杯でも、この数まで受ける（大きさは合わせて [`ROOT_BYTES`] まで）。
/// 待っている分は、要求が残した呼び出しより先に送る。クライアントが要求で列を埋めて、鍵やトークンの更新を止められない
const ROOT_CALLS: usize = 64;
const ROOT_BYTES: usize = 1024 * 1024;

/// 1 つの [`Root`] が、受けている途中と、root へ届けるのを待っている間に溜める応答の合計（本文の確保と、解析した見出し・
/// トレーラ。送る側の [`MAX_GLOBAL_PENDING_BYTES`] と同じ）。ほかに溜めている応答が無ければ、1 件は 1 件の上限
/// （本文は `http_call_max_response_bytes`、見出しは固定の上限）まで通す。超えた呼び出しは、1 件の上限を超えたときと同じ
/// 失敗の応答（504）になる
pub(super) const MAX_HELD_BODIES: usize = 64 * 1024 * 1024;

/// 作ってからこの時間落ちなかったインスタンスが落ちたら、続けて落ちた数を数え直す
const HEALTHY: Duration = Duration::from_secs(10);

/// 失敗した呼び出しの応答は、送り始めてからこの時間より前には届けない。すぐに失敗する呼び出し（上流が無い・接続を断られた）の
/// 応答で同じ呼び出しを出し直すフィルタが、ワーカーを使い切らない
const MIN_FAILED_CALL: Duration = Duration::from_millis(100);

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

/// 誰も待たない `http_call` を送る（応答は、出したインスタンスの root へ届く）。上限を超えたら、捨てて数えて偽。`by_root` は
/// root のコールバックが出したもの（[`ROOT_CALLS`]）
pub(super) fn send(instance: u32, module: &str, call: PendingHttpCall, by_root: bool) -> bool {
    // ランタイムの無いスレッドでは送れない（単体試験・スレッドの終わり）
    if !crate::runtime::has_driver() {
        return register_global_pending_call(module, call.token, call);
    }
    let slot = find(instance);
    let Some((slot, root)) = slot.as_ref().and_then(|s| Some((s, s.root()?))) else {
        // 出したインスタンスがもう無い。ほかの道で送ると、応答は使い捨てのインスタンスへ届き、SDK は知らない token で
        // 落ちるので、捨てて数える
        note_dropped_call(module);
        return false;
    };
    let bytes = call_bytes(module, &call);
    let accepted = root.push(Work {
        token: call.token,
        call: Outgoing::Send(call),
        slot: Rc::downgrade(slot),
        bytes,
        by_root,
    });
    if !accepted {
        note_dropped_call(module);
    }
    accepted
}

/// context `context_id` の要求が、応答を待っている途中で先に終わった: 失敗の応答を root へ届ける（SDK は、token と context の
/// 組を応答が来るまで持ち続ける。使い回すインスタンスでは、届けないと切れた要求の数だけ残る）。列が一杯なら、届けずに数える
pub(super) fn cancel(slot: &Rc<InstanceSlot>, context_id: i32, token: u32) {
    if slot.is_dead() || !crate::runtime::has_driver() {
        return;
    }
    if let Some(root) = slot.root() {
        let accepted = root.push(Work {
            token,
            call: Outgoing::Abandoned(context_id),
            slot: Rc::downgrade(slot),
            bytes: 0,
            by_root: false,
        });
        if !accepted {
            note_dropped_call(&root.module);
        }
    }
}

/// 列の仕事の中身
enum Outgoing {
    /// 送って、応答を届ける
    Send(PendingHttpCall),
    /// 応答を待っていた context の要求が先に終わった: 送らずに、失敗の応答を届ける（[`cancel`]）
    Abandoned(i32),
}

/// 応答を届ける仕事 1 つ
struct Work {
    token: u32,
    call: Outgoing,
    /// 出したインスタンス
    slot: Weak<InstanceSlot>,
    bytes: usize,
    /// root のコールバックが出した
    by_root: bool,
}

struct Calls {
    /// root のコールバックが出したもの（先に送る）
    by_root: VecDeque<Work>,
    waiting: VecDeque<Work>,
    /// 待っている呼び出しと、送っている呼び出しの大きさの合計
    bytes: usize,
    /// そのうち、root のコールバックが出したものの分
    root_bytes: usize,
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
    /// root のコールバック（tick・応答）が続けて落ちた数。成功では戻さない（1 回おきに落ちる tick・起動の後の応答で必ず落ちる
    /// フィルタが、作り直しを回し続けない）。戻すのは [`HEALTHY`]。周期のタスクでなくここに持つ: 周期を応答で置く
    /// フィルタでは、作り直すたびにタスクが替わる
    failures: Cell<u32>,
    /// 今のインスタンスができた時刻
    started: Cell<Option<Instant>>,
    /// 次の tick と、周期のタスクの作り直しは、この時刻より前には行わない（[`Self::rest_for`]）
    not_before: Cell<Option<Instant>>,
    /// root のコールバックの順番（[`Self::turn`]）を持っている人がいる
    in_turn: Cell<bool>,
    turns: WaitList,
    /// 溜めている応答の合計（[`HeldBody`]）
    held: Cell<usize>,
    /// 試験用: `held` の最大
    #[cfg(test)]
    most_held: Cell<usize>,
    /// 試験用: tick ごとの (始まり, 走った時間, 終わり)
    #[cfg(test)]
    ticks: RefCell<Vec<(Instant, Duration, Instant)>>,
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
            failures: Cell::new(0),
            started: Cell::new(None),
            not_before: Cell::new(None),
            in_turn: Cell::new(false),
            turns: WaitList::new(),
            held: Cell::new(0),
            #[cfg(test)]
            most_held: Cell::new(0),
            #[cfg(test)]
            ticks: RefCell::new(Vec::new()),
            closed: Cell::new(false),
            calls: RefCell::new(Calls {
                by_root: VecDeque::new(),
                waiting: VecDeque::new(),
                bytes: 0,
                root_bytes: 0,
                tasks: 0,
            }),
        })
    }

    /// 新しいインスタンス（番号 `instance`）に替わった。周期は、その起動のコールバックが置いたもの（置かなければ 0）にして、
    /// ここから数え直す
    pub(super) fn follow(self: &Rc<Self>, instance: u32, period_ms: u32) {
        self.instance.set(instance);
        self.failed_starts.set(0);
        self.started.set(Some(Instant::now()));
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

    /// 次の tick と作り直しまで、あと待つ時間
    fn rest(&self) -> Duration {
        self.not_before.get().map_or(Duration::ZERO, |t| {
            t.saturating_duration_since(Instant::now())
        })
    }

    /// 今から `time` の間、次の tick と周期のタスクの作り直しを行わない（もっと長く休むことになっていれば、そのまま）
    fn rest_for(&self, time: Duration) {
        let until = Instant::now() + time;
        let later = self.not_before.get().map_or(until, |t| t.max(until));
        self.not_before.set(Some(later));
    }

    /// root のコールバックの順番を待つ（先着順）。返るもの（落とすと次の人へ回る）を持つ間だけ、インスタンスの列に並ぶ
    fn turn(&self) -> WaitTurn<'_> {
        WaitTurn {
            root: self,
            seat: None,
        }
    }

    /// 順番の先頭の人を起こす（列に残す。その人が進むときに抜ける）
    fn wake_next_turn(&self) {
        let next = self.turns.front();
        if let Some((_, waker)) = next {
            waker.wake();
        }
    }

    /// 列に積み、手の空いたタスクが無ければ起こす。上限を超えるなら、積まずに偽
    fn push(self: &Rc<Self>, work: Work) -> bool {
        let mut calls = self.calls.borrow_mut();
        let bytes = calls.bytes.saturating_add(work.bytes);
        // 1 件だけで上限を超える呼び出しは、ほかに無いときに受ける（tick のスレッドの登録と同じ。B-971）
        let full = calls.by_root.len() + calls.waiting.len() >= MAX_GLOBAL_PENDING_CALLS
            || (work.bytes > 0 && bytes > MAX_GLOBAL_PENDING_BYTES && calls.bytes > 0);
        let kept = work.by_root
            && calls.by_root.len() < ROOT_CALLS
            && calls.root_bytes.saturating_add(work.bytes) <= ROOT_BYTES;
        if full && !kept {
            drop(calls);
            return false;
        }
        calls.bytes = bytes;
        if work.by_root {
            calls.root_bytes += work.bytes;
            calls.by_root.push_back(work);
        } else {
            calls.waiting.push_back(work);
        }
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
        let calls = self.calls.borrow();
        calls.by_root.len() + calls.waiting.len()
    }

    /// 溜めている応答の本文の (今の合計, 今までの最大)（試験用）
    #[cfg(test)]
    pub(super) fn held(&self) -> (usize, usize) {
        (self.held.get(), self.most_held.get())
    }

    /// 順番を待っている root のコールバックの数（試験用）
    #[cfg(test)]
    pub(super) fn queued_turns(&self) -> usize {
        self.turns.stats().queued
    }

    /// tick ごとの (始まり, 走った時間, 終わり)（試験用）
    #[cfg(test)]
    pub(super) fn ticks(&self) -> Vec<(Instant, Duration, Instant)> {
        self.ticks.borrow().clone()
    }

    /// 呼び出しを送っているタスクの数（試験用）
    #[cfg(test)]
    pub(super) fn sending(&self) -> usize {
        self.calls.borrow().tasks
    }

    /// 送らない仕事を 1 つ列に積む（試験用。`by_root` は root のコールバックが出したもの）
    #[cfg(test)]
    pub(super) fn push_for_test(self: &Rc<Self>, token: u32, by_root: bool) -> bool {
        self.push(Work {
            token,
            call: Outgoing::Abandoned(0),
            slot: Weak::new(),
            bytes: 0,
            by_root,
        })
    }

    /// 列の仕事を、送る順に全部取り出して token を返す（試験用）
    #[cfg(test)]
    pub(super) fn drain_for_test(&self) -> Vec<u32> {
        std::iter::from_fn(|| self.next())
            .map(|w| w.token)
            .collect()
    }

    /// 待っている呼び出しと送っている呼び出しの大きさの (合計, root の分)（試験用）
    #[cfg(test)]
    pub(super) fn queued_bytes(&self) -> (usize, usize) {
        let calls = self.calls.borrow();
        (calls.bytes, calls.root_bytes)
    }

    /// 次の仕事を取り出す
    fn next(&self) -> Option<Work> {
        let mut calls = self.calls.borrow_mut();
        let first = calls.by_root.pop_front();
        first.or_else(|| calls.waiting.pop_front())
    }

    /// 送り終えた呼び出しの大きさを、数えから引く
    fn sent(&self, bytes: usize, by_root: bool) {
        let mut calls = self.calls.borrow_mut();
        calls.bytes -= bytes;
        if by_root {
            calls.root_bytes -= bytes;
        }
    }

    /// 借りているインスタンスの root のコールバックを 1 つ呼び、返す（失敗したら、数えて捨てる）。要求のコールバックと同じ
    /// 上限を入れ、同じに譲る。`response` は届ける応答とその token（無ければ `proxy_on_tick`）。`gone` は、その応答を待って
    /// いた要求の context（先に終わった）
    async fn call(
        &self,
        slot: Rc<InstanceSlot>,
        inst: PooledInstance,
        response: Option<(u32, HttpCallResponse)>,
        gone: Option<i32>,
    ) -> bool {
        let id = slot.id();
        // 切れた要求の失敗の応答: その要求の context は、順番を待たせずに先に消す（終わった context が 1 回に消す数より
        // 多く溜まっていても、SDK が要求の値の無い context のコールバックへ届けない）
        let gone = gone.filter(|&c| slot.take_pending_delete(c));
        let mut ended =
            slot.take_pending_deletes(MAX_DELETES_PER_USE - usize::from(gone.is_some()));
        ended.extend(gone);
        let mut lease = Lease::resume_context(slot, inst, ROOT_CONTEXT_ID);
        // 前の要求の `response.code_details` を、root のコールバックと後始末に見せない（context の値は、読めるルートの段の
        // 始まりにだけ置き直すので、残っている。B-1229）
        lease.ctx_mut().code_details = None;
        if !ended.is_empty() {
            // 終わった要求の context を、root のコールバックより先に消す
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
    /// context を持つ処理中の要求は、要求のコールバックの失敗と同じに `instance_lost` になる。続けて落ちるほど、次の tick と
    /// 要求を待たない作り直しまでの間を延ばす
    fn fail(&self, lease: Lease, phase: &'static str, e: &anyhow::Error) -> bool {
        lease.fail();
        let healthy = self.started.get().is_some_and(|t| t.elapsed() >= HEALTHY);
        let before = if healthy { 0 } else { self.failures.get() };
        self.failures.set(before.saturating_add(1));
        self.rest_for(after_failures(self.failures.get()));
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

/// [`Root::turn`]
struct WaitTurn<'a> {
    root: &'a Root,
    /// 列の席（並んでから、順番が来るか落ちるまで）
    seat: Option<usize>,
}

impl<'a> Future for WaitTurn<'a> {
    type Output = Turn<'a>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Turn<'a>> {
        let root = self.root;
        // 列の先頭の人だけが進む（並んでいない人は、誰も並んでいないとき）
        let first = root.turns.front().map(|(seat, _)| seat) == self.seat;
        if first && !root.in_turn.replace(true) {
            if let Some(seat) = self.seat.take() {
                root.turns.leave(seat);
            }
            return Poll::Ready(Turn(root));
        }
        match self.seat {
            Some(seat) => root.turns.refresh(seat, cx.waker()),
            None => self.seat = Some(root.turns.join(cx.waker())),
        }
        Poll::Pending
    }
}

/// 待っている途中で落ちた（実行器の終わり）: 起こされた後かもしれないので、次の人を起こす
impl Drop for WaitTurn<'_> {
    fn drop(&mut self) {
        if let Some(seat) = self.seat.take() {
            self.root.turns.leave(seat);
            if !self.root.in_turn.get() {
                self.root.wake_next_turn();
            }
        }
    }
}

/// root のコールバックの順番
struct Turn<'a>(&'a Root);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.in_turn.set(false);
        self.0.wake_next_turn();
    }
}

/// root の呼び出し 1 件の、溜めている応答（本文と、解析した見出し・トレーラ）の数え（落ちたら返す）
pub(super) struct HeldBody {
    root: Rc<Root>,
    bytes: Cell<usize>,
}

impl HeldBody {
    pub(super) fn new(root: Rc<Root>) -> Self {
        Self {
            root,
            bytes: Cell::new(0),
        }
    }

    /// この呼び出しの数えに `more` バイト足す（[`Self::grow`]）
    pub(super) fn add(&self, more: usize) -> bool {
        self.grow(self.bytes.get().saturating_add(more))
    }

    /// この呼び出しの数えを `bytes` にする。合計の上限（[`MAX_HELD_BODIES`]）を超えるなら、数えずに偽
    pub(super) fn grow(&self, bytes: usize) -> bool {
        let others = self.root.held.get() - self.bytes.get();
        let total = others.saturating_add(bytes);
        if others > 0 && total > MAX_HELD_BODIES {
            return false;
        }
        self.bytes.set(bytes);
        self.root.held.set(total);
        #[cfg(test)]
        self.root
            .most_held
            .set(self.root.most_held.get().max(total));
        true
    }

    /// 溜めていた本文を捨てた
    pub(super) fn release(&self) {
        let held = &self.root.held;
        held.set(held.get() - self.bytes.replace(0));
    }
}

impl Drop for HeldBody {
    fn drop(&mut self) {
        self.release();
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

/// 続けて落ちた root のコールバックの後の、次の tick と作り直しまでの間（周期の方が長ければ、次の tick は周期）。短い周期で
/// 落ちるモジュールが、ワーカーごとに作り直しを回し続けない
pub(super) fn after_failures(failures: u32) -> Duration {
    delay(failures, Duration::from_millis(10), Duration::from_secs(1))
}

/// 周期のタスクが続けて起動に失敗した後の間（同じく）。要求が来れば、それを待たずに要求が作る
pub(super) fn after_failed_starts(failures: u32) -> Duration {
    delay(failures, Duration::from_secs(1), Duration::from_secs(10))
}

/// リロードで使わなくなったインスタンスを手放す。アイドル点の来ない忙しいワーカーでも、周期と呼び出しのタスクが古い
/// インスタンスのコールバックを呼ばないように、呼ぶ前に毎回見る
fn release_replaced() {
    super::resident::release_unloaded();
    super::resident::release_unused();
}

/// 周期ごとに `proxy_on_tick` を呼ぶ。終わってから次の周期を数えるので、重ならない。次の回までの間は、前の回に走った時間より
/// 短くしない（重い tick を短い周期で回しても、1 つの組がワーカーを使うのは半分まで）
async fn tick(ticking: Ticking) {
    let root = &ticking.0;
    // 前の回が落ちた: 周期を待たずに作り直す
    let mut rebuild = false;
    loop {
        let period = Duration::from_millis(u64::from(root.period.get()));
        if root.closed.get() || (period.is_zero() && !rebuild) {
            return;
        }
        let wait = if rebuild {
            root.rest()
        } else {
            let starts = after_failed_starts(root.failed_starts.get());
            period.max(root.rest()).max(starts)
        };
        if !root.nap(wait).await {
            continue;
        }
        let turn = root.turn().await;
        release_replaced();
        let Some(resident) = root.resident.upgrade() else {
            return;
        };
        if root.closed.get() {
            return;
        }
        let Some(slot) = resident.live_slot() else {
            // 作っている途中なら、次の周期に見る。落ちた・まだ無いなら、要求を待たずに作り直す（最初の tick は、新しい root が
            // 置いた周期の後）。待っている間に応答のコールバックが落ちていたら、その間が過ぎてから
            drop(turn);
            rebuild = !root.rest().is_zero();
            if !rebuild {
                restart(root, &resident).await;
            }
            continue;
        };
        // 作り直しを待っている間に要求が作った・待っている間に周期が変わった: 数え直す
        if std::mem::take(&mut rebuild) || root.changed.get() {
            continue;
        }
        // 塞がったままなら、この回は飛ばす
        let Ok(inst) = slot.lend(&mut QueueWait::new()).await else {
            continue;
        };
        if root.period.get() == 0 {
            // 待っている間に止まった
            slot.release(inst);
            return;
        }
        #[cfg(test)]
        let started = Instant::now();
        // 前に終わった要求の context の `proxy_on_delete`（[`MAX_DELETES_PER_USE`] 件まで）も、この回の時間に数える
        let mut used = Duration::ZERO;
        let done = metering::timed(&mut used, root.call(slot, inst, None, None)).await;
        #[cfg(test)]
        root.ticks
            .borrow_mut()
            .push((started, used, Instant::now()));
        root.rest_for(used);
        rebuild = !done;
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

/// 送る直前の権限の検査: 列で待っている間のリロードで許可から外れた上流（モジュールが設定から無くなった・`[wasm]` を
/// 止めたときも）へは送らない。呼び出しを出したときの検査は、出したインスタンスの設定のもの。待たない呼び出し 1 件につき
/// 1 回だけで、要求の道には無い
fn still_allowed(module: &str, upstream: &str) -> bool {
    let config = crate::config::CURRENT_CONFIG.load();
    let current = config.wasm_filter_engine.as_deref();
    // 単体試験はプロセス全体の設定を替えず、このスレッドの「今のエンジン」を置く（設定にエンジンの無い試験で、置かなければ
    // 検査しない）
    #[cfg(test)]
    let in_test = super::resident_tests::current_engine();
    #[cfg(test)]
    let current = match &in_test {
        Some(engine) => Some(&**engine),
        None if current.is_none() => return true,
        None => current,
    };
    current.is_some_and(|engine| engine.allows_upstream(module, upstream))
}

/// 上流の応答の無い呼び出しの失敗の応答
fn failed_response(why: &str) -> HttpCallResponse {
    HttpCallResponse {
        status_code: 504,
        headers: vec![(b"x-wasm-error".to_vec(), b"http_call_failed".to_vec())],
        body: format!("HTTP call failed: {why}").into_bytes(),
        trailers: Vec::new(),
    }
}

/// 列の呼び出しを 1 件ずつ行い、空になったら終わる
async fn send_waiting(sending: Sending) {
    let root = &sending.0;
    while let Some(work) = root.next() {
        let (bytes, by_root) = (work.bytes, work.by_root);
        // 1 件の panic で、残りの呼び出しを失わない
        CatchUnwindFuture::new(finish(Rc::clone(root), work)).await;
        root.sent(bytes, by_root);
        // すぐに終わる呼び出しが続いても、ほかのタスクを待たせない
        crate::runtime::yield_now().await;
    }
}

/// 1 件を送って、応答を出したインスタンスの root へ届ける
async fn finish(root: Rc<Root>, work: Work) {
    let Work {
        token, call, slot, ..
    } = work;
    // 応答を渡し終えるか捨てるまで（インスタンスを待つ間も）数える
    let held = HeldBody::new(Rc::clone(&root));
    let (response, gone) = match call {
        Outgoing::Send(call) => {
            let started = Instant::now();
            let response = if still_allowed(&root.module, &call.upstream) {
                FilterEngine::execute_http_call_inline(&root.module, call, Some(&held)).await
            } else {
                crate::logging::log_throttled!(
                    warn,
                    "[wasm:{}] HTTP call to '{}' denied: the current configuration does not allow it",
                    root.module,
                    super::host::logging::LogSafe(&call.upstream)
                );
                failed_response("the current configuration does not allow it")
            };
            if response.headers.iter().any(|(k, _)| k == b"x-wasm-error") {
                let left = MIN_FAILED_CALL.saturating_sub(started.elapsed());
                if !left.is_zero() {
                    sleep(left).await;
                }
            }
            (response, None)
        }
        Outgoing::Abandoned(context_id) => (
            failed_response("the request that waited for it ended"),
            Some(context_id),
        ),
    };
    // 並び直す間も、順番は持ったまま（応答は、来た順に届ける）
    let _turn = root.turn().await;
    loop {
        release_replaced();
        let Some(slot) = slot.upgrade() else { return };
        let lent = slot.lend(&mut QueueWait::new()).await;
        match lent {
            Ok(inst) => {
                root.call(slot, inst, Some((token, response)), gone).await;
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
