//! B-1067: 重いコールバックが譲る間に、同じワーカーの I/O の完了とタイマーが進む。
//!
//! 待つ側が「ゲストの何回目の譲りの後に進んだか」で縛る（機械の速さで合否が変わらない）。`clock` と `fuel` は譲りの道が違う
//! （エポックの締切の [`super::Resume`] と、wasmtime の中の燃料の譲り）ので、両方で確かめる。

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use wasmtime::{Instance, Store};

use super::{arm, install, spawn_ticker, Limits, Window};
use crate::wasm::capabilities::ModuleCapabilities;
use crate::wasm::context::{HostState, HttpContext};
use crate::wasm::exports;
use crate::wasm::types::{Metering, WasmConfig, WasmDefaults};

/// 待つ側が進むまでにゲストが譲ってよい回数
const MAX_YIELDS: u32 = 2;

/// 単体試験の環境でランタイムが使えるか（コンテナのビルドの中では io_uring が断られる）
fn runtime_available(test: &str) -> bool {
    #[cfg(veil_rt_uring)]
    if crate::runtime::ring::IoUring::new(8, 0).is_err() {
        eprintln!("io_uring unavailable; skipping {test}");
        return false;
    }
    let _ = test;
    true
}

/// `proxy_on_delete(1)` が終わらず（上限で切れる）、`proxy_on_delete(0)` がすぐ戻るゲスト
struct Guest {
    store: Store<HostState>,
    instance: Instance,
    limits: Limits,
}

impl Guest {
    fn new(metering: Metering) -> Self {
        let config = WasmConfig {
            metering: Some(metering),
            defaults: WasmDefaults {
                max_execution_time_ms: 100,
                // `fuel`: 1 つの区間が、速い機械でも reactor の時間の門（250 µs）より長くなる量
                yield_interval_us: match metering {
                    Metering::Clock => 1_000,
                    Metering::Fuel => 5_000,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
        let module = wasmtime::Module::new(
            &engine,
            r#"(module (func (export "proxy_on_delete") (param i32)
                (if (local.get 0) (then (loop $l (br $l))))))"#,
        )
        .expect("module");
        let limits = Limits::new(&config);
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        if metering == Metering::Clock {
            let ticker = spawn_ticker(&engine, &limits).expect("ticker");
            install(&mut store, &limits, &ticker);
        }
        arm(&mut store, &limits, Window::Callback).expect("arm");
        let instance = futures::executor::block_on(
            wasmtime::Linker::new(&engine).instantiate_async(&mut store, &module),
        )
        .expect("instance");
        Self {
            store,
            instance,
            limits,
        }
    }

    /// コールバックを 1 回走らせる。`before_segment` は区間を始める前ごとに呼ぶ。譲った回数を `yields` に数える
    async fn run(
        &mut self,
        spin: bool,
        yields: &Cell<u32>,
        mut before_segment: impl FnMut(),
    ) -> anyhow::Result<()> {
        arm(&mut self.store, &self.limits, Window::Callback)?;
        let mut call = pin!(exports::call(
            &mut self.store,
            self.instance,
            |e| &mut e.on_delete,
            "proxy_on_delete",
            i32::from(spin),
        ));
        poll_fn(|cx| {
            before_segment();
            let r = call.as_mut().poll(cx);
            if r.is_pending() {
                yields.set(yields.get() + 1);
            }
            r
        })
        .await
        .expect("the export")
    }
}

/// 待つ側が進んだ時の、ゲストの譲りの回数の記録を確かめる
fn assert_ran_early(metering: Metering, what: &str, ran_at: Option<u32>, yields: u32) {
    assert!(yields > MAX_YIELDS, "{metering:?}: only {yields} yields");
    assert!(
        ran_at.is_some_and(|at| at <= MAX_YIELDS),
        "{metering:?}: the task waiting for {what} ran after yield {ran_at:?} of {yields}"
    );
}

/// 届いている I/O を待つタスクは、重いコールバックの次の区間までに進む
#[cfg(unix)]
#[test]
fn b1067_io_completes_while_a_guest_yields() {
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    if !runtime_available("b1067_io_completes_while_a_guest_yields") {
        return;
    }
    for metering in [Metering::Clock, Metering::Fuel] {
        let mut guest = Guest::new(metering);
        let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        crate::runtime::block_on(async move {
            let yields = Rc::new(Cell::new(0u32));
            let ran_at = Rc::new(Cell::new(None));
            let (y, r, fd) = (yields.clone(), ran_at.clone(), rx.as_raw_fd());
            crate::runtime::spawn(async move {
                let _ = crate::runtime::tcp::wait_readable_fd(fd).await;
                r.set(Some(y.get()));
            });
            // 待ちを置かせてから（io_uring は POLL_ADD の SQE を積むだけ）、読めるようにする
            crate::runtime::yield_now().await;
            (&tx).write_all(b"x").expect("write");
            assert!(ran_at.get().is_none());
            guest
                .run(true, &yields, || {})
                .await
                .expect_err("an endless guest must be cut");
            assert_ran_early(metering, "I/O", ran_at.get(), yields.get());
            drop(rx);
        });
    }
}

/// 期限の過ぎたタイマーを待つタスクも同じ
#[test]
fn b1067_timers_fire_while_a_guest_yields() {
    if !runtime_available("b1067_timers_fire_while_a_guest_yields") {
        return;
    }
    for metering in [Metering::Clock, Metering::Fuel] {
        let mut guest = Guest::new(metering);
        crate::runtime::block_on(async move {
            let yields = Rc::new(Cell::new(0u32));
            let ran_at = Rc::new(Cell::new(None));
            let (y, r) = (yields.clone(), ran_at.clone());
            crate::runtime::spawn(async move {
                crate::runtime::sleep(Duration::from_millis(20)).await;
                r.set(Some(y.get()));
            });
            // タイマーへ載せてから、期限を過ぎさせる
            crate::runtime::yield_now().await;
            assert!(ran_at.get().is_none());
            // 理由付き allow: 試験のスレッドを止めて期限を過ぎさせるだけ（データプレーン外）
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(Duration::from_millis(30));
            guest
                .run(true, &yields, || {})
                .await
                .expect_err("an endless guest must be cut");
            assert_ran_early(metering, "a timer", ran_at.get(), yields.get());
        });
    }
}

/// I/O を続けるタスクが何本いても、ゲストは譲った後に順番どおり戻る（1 区間の間に、どのタスクも高々 1 周）
#[cfg(unix)]
#[test]
fn b1067_a_yielding_guest_is_not_starved_by_io() {
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    const TASKS: usize = 8;
    if !runtime_available("b1067_a_yielding_guest_is_not_starved_by_io") {
        return;
    }
    for metering in [Metering::Clock, Metering::Fuel] {
        let mut guest = Guest::new(metering);
        // いつでも読めるソケット（1 バイトを読まずに残す）
        let pairs: Vec<_> = (0..TASKS)
            .map(|_| {
                let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                (&tx).write_all(b"x").expect("write");
                (tx, rx)
            })
            .collect();
        crate::runtime::block_on(async move {
            let rounds: Rc<[Cell<u32>; TASKS]> = Rc::default();
            let stop = Rc::new(Cell::new(false));
            for (i, (_, rx)) in pairs.iter().enumerate() {
                let (rounds, stop, fd) = (rounds.clone(), stop.clone(), rx.as_raw_fd());
                crate::runtime::spawn(async move {
                    while !stop.get() {
                        let _ = crate::runtime::tcp::wait_readable_fd(fd).await;
                        rounds[i].set(rounds[i].get() + 1);
                        crate::runtime::yield_now().await;
                    }
                });
            }
            let yields = Cell::new(0u32);
            let (mut last, mut most) = ([0u32; TASKS], 0u32);
            let _ = guest
                .run(true, &yields, || {
                    for (last, now) in last.iter_mut().zip(rounds.iter()) {
                        most = most.max(now.get() - *last);
                        *last = now.get();
                    }
                })
                .await;
            stop.set(true);
            assert!(yields.get() > MAX_YIELDS, "{metering:?}: {yields:?}");
            assert!(
                (1..=2).contains(&most),
                "{metering:?}: a task ran {most} rounds between two segments of the guest"
            );
            assert!(
                last.iter().all(|&n| n > 0),
                "{metering:?}: a task made no progress: {last:?}"
            );
            // 残ったタスクが fd を離してから閉じる
            for _ in 0..4 {
                crate::runtime::yield_now().await;
            }
            drop(pairs);
        });
    }
}

/// io_uring: 取り込む物の無い譲りはカーネルへ入らない（重いコールバックの間に増えるのは、積まれた SQE の提出の分だけ）。
/// 譲らない軽いコールバックは何も取り込まない
#[cfg(veil_rt_uring)]
#[test]
fn b1067_yields_with_nothing_to_reap_make_no_syscall() {
    use std::os::unix::io::AsRawFd;
    if !runtime_available("b1067_yields_with_nothing_to_reap_make_no_syscall") {
        return;
    }
    for metering in [Metering::Clock, Metering::Fuel] {
        let mut guest = Guest::new(metering);
        let (_tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        crate::runtime::block_on(async move {
            let enters = crate::runtime::ring::enter_calls;
            let fd = rx.as_raw_fd();
            crate::runtime::spawn(async move {
                let _ = crate::runtime::tcp::wait_readable_fd(fd).await;
            });
            // 待つタスクが POLL_ADD を積む（提出はしない）
            crate::runtime::yield_now().await;
            let queued = enters();
            let yields = Cell::new(0u32);
            guest.run(false, &yields, || {}).await.expect("light");
            assert_eq!(
                (yields.get(), enters()),
                (0, queued),
                "{metering:?}: a callback that never yields must not reap"
            );
            let _ = guest.run(true, &yields, || {}).await;
            assert!(yields.get() > MAX_YIELDS, "{metering:?}: {yields:?}");
            assert_eq!(
                enters(),
                queued + 1,
                "{metering:?}: {} yields submit the queued SQE once and enter no more",
                yields.get()
            );
        });
    }
}

/// ワーカーで走るゲストの呼び出しは、全部 [`super::call_guest`] を通る（`call_async` を直に使うと、その呼び出しの譲りだけが
/// I/O を止める）
#[test]
fn b1067_guest_calls_go_through_call_guest() {
    for (name, source) in [
        ("engine.rs", include_str!("../engine.rs")),
        ("exports.rs", include_str!("../exports.rs")),
    ] {
        // Windows の checkout は CRLF
        let source = source.replace("\r\n", "\n");
        // ファイルの末尾の試験のモジュールより前
        let production = source
            .rfind("\n#[cfg(test)]\nmod ")
            .map_or(source.as_str(), |at| &source[..at]);
        assert!(production.contains("call_guest("), "{name}");
        assert!(
            !production.contains(".call_async("),
            "{name}: call the guest through metering::call_guest"
        );
    }
}
