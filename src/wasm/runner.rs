//! 使い回すインスタンスのコールバックのフューチャを、要求でなくインスタンスの側が持つ（F-425）。
//!
//! 要求のフューチャは、コールバックが譲っている途中で落ちることがある（期限切れ・`select` の負け側・切断）。そのとき
//! コールバックのフューチャも一緒に落ちると、ゲストの処理が途中で消え、ゲストのメモリは作りかけの状態で残る（SDK の
//! `RefCell` は借りられたまま）ので、インスタンスごと捨てるしかない = 1 つの切断で、同じインスタンスに住むほかの要求と
//! root の状態を失う。ここでは呼び出しを 1 つの型（[`run_job`] のフューチャ）にまとめ、インスタンスごとに 1 つの箱
//! （[`Runner`]）に入れ直して回す。要求が落ちたら、箱ごとワーカーのタスクへ渡して、譲りながら終わりまで回す
//! （`resident::Running`）。
//!
//! 箱の確保はインスタンスごとに 1 回で、呼び出しごとの確保は無い。`Store` はコールバックの間、値でフューチャの中に在る。

use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::task::{Context, Poll};

use wasmtime::{Instance, Store};

use super::context::HostState;
use super::exports::{self, Callback, Chain, LogView, Step, MAX_STEPS};
use super::metering::{Limits, Window, YieldClock};

/// 1 つのインスタンス（`Store` と `Instance`）
pub(crate) struct Guest {
    pub(crate) store: Store<HostState>,
    pub(crate) instance: Instance,
}

/// 1 回のファイバーの出入りで続けて呼ぶ段（[`exports::call_chain`]）
pub(crate) struct ChainJob {
    pub(crate) steps: [Step; MAX_STEPS],
    /// `steps` のうち使う数
    pub(crate) n: usize,
    pub(crate) arm: (Limits, Window),
    pub(crate) body: Option<bytes::Bytes>,
    pub(crate) log: LogView,
}

/// インスタンスで走らせる 1 つの仕事
// 理由付き allow: 大きい方（段を続けて呼ぶ仕事）が要求の普通の道で、箱に入れると要求ごとの確保が増える。どちらも 1 つずつ
// 値で渡すだけで、溜めない。
#[allow(clippy::large_enum_variant)]
pub(crate) enum Job {
    /// 終わった要求の context を消す（`proxy_on_delete` を順に。最初のエラーで止める）
    Deletes(Vec<i32>),
    /// エクスポートを 1 つ呼ぶ
    Call(Callback),
    /// 段を続けて呼ぶ
    Chain(ChainJob),
}

/// [`Job`] の結果
// 理由付き allow: 大きい方（段を続けて呼ぶ仕事）が要求の普通の道で、箱に入れると要求ごとの確保が増える。どちらも 1 つずつ
// 値で渡すだけで、溜めない。
#[allow(clippy::large_enum_variant)]
pub(crate) enum JobOut {
    /// [`Job::Deletes`]・[`Job::Call`]（エクスポートが無ければ `None`。戻り値の無いコールバックは 0）
    Call(Option<anyhow::Result<i32>>),
    Chain(Chain),
}

/// 終わった仕事
pub(crate) struct Done {
    pub(crate) guest: Guest,
    pub(crate) out: JobOut,
    /// この仕事が `proxy_on_delete` を終えた、呼び出し元の context の ID（[`Job::Deletes`] の分は含まない）
    pub(crate) deleted: Option<i32>,
}

impl JobOut {
    /// ゲストのトラップ・上限での打ち切り（インスタンスはもう使わない）
    pub(crate) fn error(&self) -> Option<&anyhow::Error> {
        match self {
            JobOut::Call(r) => r.as_ref().and_then(|r| r.as_ref().err()),
            JobOut::Chain(c) => c.error.as_ref(),
        }
    }
}

/// 1 つの仕事を走らせる（`Pending` になるのは、ゲストの協調的な yield だけ）
pub(crate) async fn run_job(mut guest: Guest, job: Job) -> Done {
    let (store, instance) = (&mut guest.store, guest.instance);
    let (out, deleted) = match job {
        Job::Deletes(ids) => {
            let r = exports::call_each(
                store,
                instance,
                |e| &mut e.on_delete,
                "proxy_on_delete",
                ids,
            )
            .await;
            (JobOut::Call(Some(r.map(|()| 0))), None)
        }
        Job::Call(callback) => {
            let r = exports::call_one(store, instance, callback).await;
            let deleted = match callback {
                Callback::Delete(id) if !matches!(r, Some(Err(_))) => Some(id),
                _ => None,
            };
            (JobOut::Call(r), deleted)
        }
        Job::Chain(j) => {
            let steps = &j.steps[..j.n];
            let chain =
                exports::call_chain_with(store, instance, steps, j.arm, j.body, j.log).await;
            let deleted = steps.iter().enumerate().find_map(|(i, s)| match s {
                Step::Delete(id) if chain.completed(i) => Some(*id),
                _ => None,
            });
            (JobOut::Chain(chain), deleted)
        }
    };
    Done {
        guest,
        out,
        deleted,
    }
}

/// [`run_job`] と同じで、譲っていた間を除いた時間を測る（`fuel` の方式。[`YieldClock`]）
async fn run_job_clocked(guest: Guest, job: Job) -> Done {
    let mut run = pin!(run_job(guest, job));
    let mut clock = YieldClock::default();
    poll_fn(|cx| clock.poll(|| run.as_mut().poll(cx))).await
}

/// フューチャの型を隠した [`Slot`]
trait Run {
    fn start(&mut self, guest: Guest, job: Job);
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Done>;
}

struct Slot<F, M> {
    /// 走っている仕事（走っていなければ `None`）
    running: Pin<Box<Option<F>>>,
    make: M,
}

impl<F, M> Run for Slot<F, M>
where
    F: Future<Output = Done>,
    M: Fn(Guest, Job) -> F,
{
    fn start(&mut self, guest: Guest, job: Job) {
        self.running.set(Some((self.make)(guest, job)));
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Done> {
        // 走っていなければ起こす人はいない（`start` の後、終わるまでしか poll しない）
        let Some(job) = self.running.as_mut().as_pin_mut() else {
            return Poll::Pending;
        };
        let Poll::Ready(done) = job.poll(cx) else {
            return Poll::Pending;
        };
        self.running.set(None);
        Poll::Ready(done)
    }
}

/// 仕事のフューチャの箱。インスタンスごとに 1 つ持ち、呼び出しごとに入れ直す
pub(crate) struct Runner(Box<dyn Run>);

impl Runner {
    pub(crate) fn new(limits: &Limits) -> Self {
        fn boxed<F, M>(make: M) -> Box<dyn Run>
        where
            F: Future<Output = Done> + 'static,
            M: Fn(Guest, Job) -> F + 'static,
        {
            Box::new(Slot {
                running: Box::pin(None),
                make,
            })
        }
        Runner(if limits.uses_fuel() {
            boxed(run_job_clocked)
        } else {
            boxed(run_job)
        })
    }

    /// 仕事を始める（前の仕事が終わってから呼ぶ。残っていれば捨てる）
    pub(crate) fn start(&mut self, guest: Guest, job: Job) {
        self.0.start(guest, job);
    }

    /// 仕事を進める。終わったらインスタンスと結果を返す
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Done> {
        self.0.poll(cx)
    }
}
