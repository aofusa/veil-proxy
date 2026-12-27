//! B-1067: 重いコールバックが譲る間に、同じワーカーの I/O の完了とタイマーが進む。
//!
//! 待つ側が「ゲストの何回目の譲りの後に進んだか」で縛る（機械の速さで合否が変わらない）。`clock` と `fuel` は譲りの道が違う
//! （エポックの締切の [`super::Resume`] と、wasmtime の中の燃料の譲り）ので、両方で確かめる。
//!
//! 上限の中で何回譲れるかは実時間に依る（B-1265: `clock` の譲りは専用スレッドがエポックを進めた時だけ起き、そのスレッドが
//! CPU をもらえない間にゲストが上限の分を走ると、1 回の譲りで切れる）。上限で切れるまで走らせずに、上限を十分に長くして、
//! [`SEGMENTS`] 回譲った所で試験が呼び出しのフューチャを落とす。

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use wasmtime::{Instance, Store};

use super::{arm, install, spawn_ticker, Limits, Window};
use crate::wasm::capabilities::ModuleCapabilities;
use crate::wasm::context::{HostState, HttpContext};
use crate::wasm::exports;
use crate::wasm::types::{Metering, WasmConfig, WasmDefaults};

/// 待つ側が進むまでにゲストが譲ってよい回数
const MAX_YIELDS: u32 = 2;

/// 終わらないゲストを、試験が止めるまでの譲りの回数
const SEGMENTS: u32 = 20;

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

/// `proxy_on_delete(1)` が終わらず、`proxy_on_delete(0)` がすぐ戻るゲスト
struct Guest {
    store: Store<HostState>,
    instance: Instance,
    limits: Limits,
    window: Window,
    /// この回数だけ譲ったら、試験が呼び出しを止める
    stop_after: u32,
}

impl Guest {
    /// [`SEGMENTS`] 回譲ったら止めるゲスト。上限（CPU は 100 秒・実時間は 60 秒）には掛からない
    fn new(metering: Metering) -> Self {
        Self::with_limit(metering, 10_000, Window::Lifecycle, SEGMENTS)
    }

    fn with_limit(
        metering: Metering,
        max_execution_time_ms: u64,
        window: Window,
        stop_after: u32,
    ) -> Self {
        let config = WasmConfig {
            metering: Some(metering),
            defaults: WasmDefaults {
                max_execution_time_ms,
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
        arm(&mut store, &limits, window).expect("arm");
        let instance = futures::executor::block_on(
            wasmtime::Linker::new(&engine).instantiate_async(&mut store, &module),
        )
        .expect("instance");
        Self {
            store,
            instance,
            limits,
            window,
            stop_after,
        }
    }

    /// コールバックを 1 回走らせる。`before_segment` は区間を始める前ごとに呼ぶ。譲った回数を `yields` に数え、
    /// `stop_after` 回目の譲りの後（ほかのタスクが走った後）は、次の区間を始めずに呼び出しのフューチャを落として
    /// `None` を返す
    async fn run(
        &mut self,
        spin: bool,
        yields: &Cell<u32>,
        mut before_segment: impl FnMut(),
    ) -> Option<anyhow::Result<()>> {
        arm(&mut self.store, &self.limits, self.window).expect("arm");
        let stop_after = self.stop_after;
        // probe (B-1265): 2 回目の区間の前に試験のスレッドが 150 ms 止まり、その区間の間はエポックも 150 ms 進まない
        let ticker = self.store.data().meter.ticker.clone();
        let mut segments = 0u32;
        let mut call = pin!(exports::call(
            &mut self.store,
            self.instance,
            |e| &mut e.on_delete,
            "proxy_on_delete",
            i32::from(spin),
        ));
        poll_fn(|cx| {
            segments += 1;
            if segments == 2 {
                #[allow(clippy::disallowed_methods)]
                std::thread::sleep(Duration::from_millis(150));
                if let Some(t) = &ticker {
                    t.hold();
                    let t = std::sync::Arc::clone(t);
                    std::thread::spawn(move || {
                        #[allow(clippy::disallowed_methods)]
                        std::thread::sleep(Duration::from_millis(150));
                        t.held.store(false, std::sync::atomic::Ordering::Release);
                    });
                }
            }
            before_segment();
            if yields.get() >= stop_after {
                return Poll::Ready(None);
            }
            let r = call.as_mut().poll(cx);
            if r.is_pending() {
                yields.set(yields.get() + 1);
            }
            r.map(|r| Some(r.expect("the export")))
        })
        .await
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
            let ended = guest.run(true, &yields, || {}).await;
            assert!(ended.is_none(), "{metering:?}: {ended:?}");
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
            let ended = guest.run(true, &yields, || {}).await;
            assert!(ended.is_none(), "{metering:?}: {ended:?}");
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
            let ended = guest
                .run(true, &yields, || {
                    for (last, now) in last.iter_mut().zip(rounds.iter()) {
                        most = most.max(now.get() - *last);
                        *last = now.get();
                    }
                })
                .await;
            stop.set(true);
            assert!(ended.is_none(), "{metering:?}: {ended:?}");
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
            let light = guest.run(false, &yields, || {}).await;
            light.expect("not stopped").expect("light");
            assert_eq!(
                (yields.get(), enters()),
                (0, queued),
                "{metering:?}: a callback that never yields must not reap"
            );
            let ended = guest.run(true, &yields, || {}).await;
            assert!(ended.is_none(), "{metering:?}: {ended:?}");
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

/// 終わらないゲストは、[`super::drive_guest`] を通る呼び出しでも上限で切れる。譲りの回数は見ない（機械が止まって
/// 1 回も譲らずに切れても、実時間の上限で切れても通る）
#[test]
fn b1067_an_endless_guest_is_cut() {
    if !runtime_available("b1067_an_endless_guest_is_cut") {
        return;
    }
    for metering in [Metering::Clock, Metering::Fuel] {
        let mut guest = Guest::with_limit(metering, 20, Window::Callback, u32::MAX);
        crate::runtime::block_on(async move {
            let ended = guest.run(true, &Cell::new(0), || {}).await;
            let e = ended
                .expect("not stopped")
                .expect_err("an endless guest must be cut");
            assert!(
                matches!(
                    e.downcast_ref::<wasmtime::Trap>(),
                    Some(wasmtime::Trap::OutOfFuel | wasmtime::Trap::Interrupt)
                ),
                "{metering:?}: {e:#}"
            );
        });
    }
}

/// 起こさずに `Pending` を返すフューチャ（待つホスト関数を足した形）は、デバッグのビルドで落ちる
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "without waking")]
fn b1067_a_pending_without_a_wake_is_rejected() {
    // `Pending` は 1 度だけ（見張りが無ければ、終わって落ちない）
    let mut polled = false;
    futures::executor::block_on(super::drive_guest(poll_fn(move |_| {
        if std::mem::replace(&mut polled, true) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })));
}

/// `fuel` の使い回すインスタンスの走った時間（[`super::YieldClock`]）に、譲りの取り込みに掛かった時間を数えない
#[test]
fn b1067_the_fuel_run_time_leaves_out_the_reap() {
    const REAP: Duration = Duration::from_millis(100);
    let mut clock = super::YieldClock::default();
    // 最初の区間は 0 から数える
    assert!(clock.poll(|| Poll::<()>::Pending).is_pending());
    let _ = clock.poll(|| {
        super::off_the_segment(|| {
            // 理由付き allow: 取り込みが長く掛かった形を作るだけ（データプレーン外）
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(REAP);
        });
        Poll::<()>::Pending
    });
    assert!(clock.ran.is_some_and(|ran| ran < REAP), "{:?}", clock.ran);
}

/// `dir` の下の、試験のファイルでない `.rs`
fn production_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("src/wasm") {
        let path = entry.expect("entry").path();
        let name = path.file_name().and_then(|n| n.to_str()).expect("name");
        if path.is_dir() {
            if name != "resident_tests" {
                production_sources(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

/// ワーカーで走るゲストの呼び出し（start 関数を含むインスタンスの作成も）は、全部 [`super::drive_guest`] を通る
/// （直に待つと、その呼び出しの譲りだけが I/O を止める）
#[test]
fn b1067_guest_calls_go_through_call_guest() {
    const WORDS: [&str; 4] = [
        ".call_async(",
        "::call_async(",
        ".instantiate_async(",
        "::instantiate_async(",
    ];
    // 直に待ってよい所: ファイル、行の一部（理由はすぐ上のコメント）
    const EXCLUDED: [(&str, &str); 1] = [
        // 起動・リロードの検査は、ワーカーの外のスレッドで `futures` の実行器が待つ（実行器の輪が無い）
        ("engine.rs", "module.instance_pre.instantiate_async("),
    ];
    let mut files = Vec::new();
    production_sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/wasm"),
        &mut files,
    );
    let (mut wrapped, mut excluded) = (Vec::new(), [0; EXCLUDED.len()]);
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).expect("name");
        // 理由付き allow: 試験がソースを読むだけ（データプレーン外）
        #[allow(clippy::disallowed_methods)]
        let source = std::fs::read_to_string(&path).expect("source");
        // `#[cfg(test)]` の付いたモジュールの中は見ない（閉じ括弧は行頭の `}`）。Windows の CRLF は `lines` が除く
        let (mut cfg_test, mut in_test) = (false, false);
        for line in source.lines() {
            if in_test {
                in_test = line != "}";
            } else if line == "#[cfg(test)]" {
                cfg_test = true;
            } else if cfg_test && line.starts_with("mod ") {
                (cfg_test, in_test) = (false, line.ends_with('{'));
            } else if !(cfg_test && line.starts_with("#[")) {
                cfg_test = false;
                if line.trim_start().starts_with("//") || !WORDS.iter().any(|w| line.contains(w)) {
                    continue;
                }
                if line.contains("drive_guest(") {
                    wrapped.push(name.to_owned());
                } else if let Some(i) = EXCLUDED
                    .iter()
                    .position(|(file, part)| *file == name && line.contains(part))
                {
                    excluded[i] += 1;
                } else {
                    panic!(
                        "{}: run the guest through metering::drive_guest: {line}",
                        path.display()
                    );
                }
            }
        }
    }
    // 見ている事の確かめ: 包んだ 2 か所（呼び出しとインスタンスの作成）と、除外の 1 か所が在る
    wrapped.sort();
    assert_eq!(wrapped, ["engine.rs", "metering.rs"]);
    assert_eq!(excluded, [1; EXCLUDED.len()]);
}
