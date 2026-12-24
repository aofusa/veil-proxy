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

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use wasmtime::{Instance, Store};

use super::context::HostState;
use super::exports::{self, Callback, Chain, LogView, Step, MAX_STEPS};
use super::metering::{Limits, Window};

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
pub(crate) enum Job {
    /// 終わった要求の context を消す（`proxy_on_delete` を順に。最初のエラーで止める）
    Deletes(Vec<i32>),
    /// エクスポートを 1 つ呼ぶ
    Call(Callback),
    /// 段を続けて呼ぶ
    Chain(ChainJob),
}

/// [`Job`] の結果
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
    /// ゲストがトラップした・上限で打ち切られた（インスタンスはもう使わない）
    pub(crate) fn failed(&self) -> bool {
        match self {
            JobOut::Call(r) => matches!(r, Some(Err(_))),
            JobOut::Chain(c) => c.error.is_some(),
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
    pub(crate) fn new() -> Self {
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
        Runner(boxed(run_job))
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

#[cfg(test)]
mod probe_f425_slot_future {
    use super::*;
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::HttpContext;
    use crate::wasm::metering;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const WAT: &str = r#"(module
      (global $n (mut i32) (i32.const 0))
      (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
        (local $i i32)
        (local.set $i (i32.const 200000))
        (loop $l
          (local.set $i (i32.sub (local.get $i) (i32.const 1)))
          (br_if $l (local.get $i)))
        (global.set $n (i32.add (global.get $n) (i32.const 1)))
        (global.get $n)))"#;

    fn limits() -> Limits {
        Limits::with_fuel(100_000_000, 10_000)
    }

    fn guest() -> Guest {
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&crate::wasm::WasmConfig {
            metering: Some(crate::wasm::Metering::Fuel),
            ..Default::default()
        });
        let module = wasmtime::Module::new(&engine, WAT).unwrap();
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        metering::arm(&mut store, &limits(), Window::Callback).unwrap();
        let instance =
            futures::executor::block_on(Instance::new_async(&mut store, &module, &[])).unwrap();
        Guest { store, instance }
    }

    type Home = Rc<RefCell<Option<(Guest, Runner)>>>;

    /// 要求の側の持ち手
    struct Holder {
        runner: Option<Runner>,
        home: Home,
        polls: Rc<Cell<u32>>,
    }
    impl Future for Holder {
        type Output = JobOut;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<JobOut> {
            let Poll::Ready(done) = self.runner.as_mut().unwrap().poll(cx) else {
                return Poll::Pending;
            };
            let runner = self.runner.take().unwrap();
            *self.home.borrow_mut() = Some((done.guest, runner));
            Poll::Ready(done.out)
        }
    }
    impl Drop for Holder {
        fn drop(&mut self) {
            if let Some(mut runner) = self.runner.take() {
                let (home, polls) = (self.home.clone(), self.polls.clone());
                crate::runtime::spawn(async move {
                    let done = std::future::poll_fn(|cx| {
                        polls.set(polls.get() + 1);
                        runner.poll(cx)
                    })
                    .await;
                    assert!(!done.out.failed());
                    *home.borrow_mut() = Some((done.guest, runner));
                });
            }
        }
    }

    fn size<F, M: Fn(Guest, Job) -> F>(_: M) -> usize {
        std::mem::size_of::<F>()
    }

    fn start(home: &Home, polls: &Rc<Cell<u32>>) -> Holder {
        let (mut guest, mut runner) = home.borrow_mut().take().expect("at home");
        metering::arm(&mut guest.store, &limits(), Window::Callback).unwrap();
        runner.start(guest, Job::Call(Callback::RequestHeaders(2, 0, 1)));
        Holder {
            runner: Some(runner),
            home: home.clone(),
            polls: polls.clone(),
        }
    }

    #[test]
    fn probe_f425_slot_future_finishes_in_a_task() {
        let report = crate::runtime::block_on(async {
            let home: Home = Rc::new(RefCell::new(Some((guest(), Runner::new()))));
            let polls = Rc::new(Cell::new(0));
            let ticks = Rc::new(Cell::new(0u32));
            let stop = Rc::new(Cell::new(false));
            let (t, s) = (ticks.clone(), stop.clone());
            crate::runtime::spawn(async move {
                while !s.get() {
                    t.set(t.get() + 1);
                    crate::runtime::yield_now().await;
                }
            });
            // 3 回だけ進めて落とす
            let mut h = Box::pin(start(&home, &polls));
            let mut n = 0;
            std::future::poll_fn(|cx| {
                n += 1;
                assert!(h.as_mut().poll(cx).is_pending());
                if n == 3 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            let at_drop = ticks.get();
            drop(h);
            assert!(home.borrow().is_none());
            while home.borrow().is_none() {
                crate::runtime::yield_now().await;
            }
            let between = ticks.get() - at_drop;
            // 同じインスタンスで次の呼び出し: 落とした分が数えに残る
            let out = start(&home, &polls).await;
            let JobOut::Call(Some(Ok(v))) = out else {
                panic!("second call failed")
            };
            stop.set(true);
            (v, between, polls.get())
        });
        panic!(
            "PROBE value={} (2 = the dropped call finished) other_task_turns={} finisher_polls={} \
             size_of_F={} size_of_done={} size_of_guest={} size_of_job={}",
            report.0,
            report.1,
            report.2,
            size(run_job),
            std::mem::size_of::<Done>(),
            std::mem::size_of::<Guest>(),
            std::mem::size_of::<Job>()
        );
    }
}
