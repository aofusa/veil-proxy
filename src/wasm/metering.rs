//! ゲストの CPU の上限と協調的な yield の計り方（`[wasm] metering`。F-319）
//!
//! - `clock`（既定）: wasmtime のエポックで測る。専用スレッド（[`Ticker`]）がエポックを進め（長く走るゲストがいる
//!   間は `yield_interval_us` ごと。下の 3 段）、走っているゲストは締切（次のエポック）に届くと [`on_epoch`] を呼ぶ。そこで走った時間を足し、
//!   `max_execution_time_ms` を超えたら打ち切り（`OutOfFuel`。メトリクスの `reason` は `fuel`）、実時間の上限を超えたら
//!   時間切れ（`Interrupt`。`timeout`）、それ以外はワーカーへ譲る。ゲストのコードに入る検査はエポックの比較（関数の
//!   入口とループの戻り）だけになる。
//! - `fuel`: wasmtime の fuel（命令数）で測る。基本ブロックごとに残量を数えるので、ゲストの実行が遅くなる（aofish の
//!   交互 A/B で、Wasm の経路の 1 要求の CPU が `clock` より 3〜14% 多い）。エポックは 100 ms ごとに進め、実時間の
//!   上限だけに使う（B-173）。
//!
//! `clock` の走った時間は、締切に届くたびにスレッドの CPU 時間（`CLOCK_THREAD_CPUTIME_ID`）の差を足す。他のスレッドに
//! CPU を取られていた時間・ページフォールトでディスクを待った時間（B-336）は入らない（壁時計で数えると、CPU を
//! 取り合う負荷の下で走った時間を最大で数倍に数え、重い `on_configure` が上限を超えた）。区間（呼び出しを始めてから、
//! または譲ったあと再開してから）の最初の検査と、スレッドの CPU 時間を読めない OS（Windows）は、実時間をエポック
//! 1 回の間隔（[`Limits::slow_tick`]）までに切り詰めて足す。読むのは締切に届いたとき（走り続けるゲストでエポックごと）と
//! 再開したときだけで、エポックの間に終わる普通のコールバックは読まない。
//!
//! 譲るのは、区間が `yield_interval_us` 続いたとき。まだ譲っていない呼び出しは、最初の検査の時刻から測る（B-1293）: 呼び出しの
//! 始まりは実行器の粗い時計で、混んだワーカーでは数 ms ほど古いので、そこから測ると、数十 µs のコールバックがエポックを
//! またいだだけで譲る。長く走るコールバックの最初の譲りは、最初の検査の次の検査になる。
//!
//! ただし、起点が [`SLOW_TICK`] と `yield_interval_us` の長い方より古ければ、最初の検査でも譲る（このワーカーはそれだけの間
//! I/O とタイマーを見ていない。続けて走る短いコールバックの列が、1 度も譲らずにワーカーを握らないように。上流を待たない
//! HTTP/1.1 のパイプライン等）。この譲りは、ワーカーあたり同じ長さに 1 回まで（実行器が粗い時計を進めないスレッドで、軽い
//! コールバックが毎回譲らないように）。CPU と実時間の上限は、どちらの場合も先に見る。
//!
//! 既定は `clock`。ただし Pulley インタープリタ（`interpreter = true`、OpenBSD・NetBSD・FreeBSD aarch64 は常に）では
//! `fuel` にする（[`resolve`]）。インタープリタはゲストのコードが 10〜30 倍遅く、時間で測ると fuel で収まっていた
//! モジュールが上限を超える。
//!
//! 専用スレッドがエポックを進める間隔は 3 段（[`Ticker`]）:
//!
//! - 締切に届いた呼び出しが、呼び出しを始めてから [`Limits::slow_tick`] の半分を超えて続いている（長く走るゲストが
//!   いる）間は `yield_interval_us` ごと（[`Limits::tick`]）。譲る間隔と CPU の上限の検査はこの間隔になる。
//! - 呼び出しが来ているだけの間は 10 ms ごと（[`SLOW_TICK`]）。エポックの間に終わる普通の呼び出しは締切に届かない。
//!   長く走るゲストは最初の検査（長くても 10 ms 後）で見つかる（粗い時計が古くないワーカーで、始めてから 5 ms たつ前に最初の
//!   検査が来たときは、その 10 ms 後の次の検査）。専用スレッドが起きるたびにワーカーが 1 つ CPU を
//!   奪われるので、呼び出しが来ている間ずっと 1 ms ごとに起こすと、aofish の epoll の h1-wasm で 1 要求の CPU が
//!   約 15% 増えた（2 ms で約 10%、5 ms 以上は差が無い）。
//! - Wasm の呼び出しが無い間は 100 ms ごと（呼び出しを始めたワーカーが起こす。サイドカーのように多くのプロセスを
//!   並べる配置でアイドルの起床を増やさない）。

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use wasmtime::{
    AsContext, AsContextMut, Engine, Store, TypedFunc, UpdateDeadline, WasmParams, WasmResults,
};

use super::context::HostState;
use super::types::{Metering, WasmConfig};

/// `[wasm] metering` の実際の値（未指定なら、Pulley インタープリタでは `fuel`、それ以外は `clock`）
pub(crate) fn resolve(config: &WasmConfig) -> Metering {
    config
        .metering
        .unwrap_or(if super::registry::uses_pulley(config) {
            Metering::Fuel
        } else {
            Metering::Clock
        })
}

/// `fuel` の方式でエポックを進める間隔（B-173。`Window::fuel_ticks` と合わせて実時間の上限になる）
pub(crate) const FUEL_EPOCH_TICK: Duration = Duration::from_millis(100);

/// `clock` の方式で、呼び出しが無い間にエポックを進める間隔（実時間の上限の検査がこれより遅れない）
const IDLE_TICK: Duration = Duration::from_millis(100);

/// `clock` の方式で、呼び出しが来ているが長く走るゲストがいない間にエポックを進める間隔（[`Limits::slow_tick`]。
/// CPU の上限の 4 分の 1 まで）
const SLOW_TICK: Duration = Duration::from_millis(10);

/// `clock` の方式のエポックの間隔の下限（`yield_interval_us` がこれより短くてもこの間隔で進める。専用スレッドの
/// 起床が増えすぎないように）
const MIN_TICK: Duration = Duration::from_micros(100);

/// `clock` の方式の専用スレッドが、呼び出しが来ているかを見直す間隔
const ACTIVE_WINDOW: Duration = Duration::from_millis(100);

/// Windows の `park_timeout`（`WaitOnAddress`。ミリ秒で待つ）が戻るまでの最短の時間（スケジューラの既定の刻み 15.6 ms）。
/// これより短い間隔を park で待つと、エポックは約 15.6 ms ごとにしか進まない（B-533）
#[cfg(windows)]
const WINDOWS_PARK_GRANULARITY: Duration = Duration::from_millis(16);

/// macOS で、タイマーのまとめ（coalescing）を受けずに眠る（B-540）。macOS の `park_timeout`・`std::thread::sleep`・
/// kqueue の普通のタイマーは、カーネルが他のタイマーとまとめるために遅らせる（GitHub の macos-15 のランナーで 1 ms を
/// 求めて中央値 9.0 ms）。kqueue の `EVFILT_TIMER` に `NOTE_CRITICAL` を付けたタイマーは遅らせない（同じランナーで
/// 中央値 1.06 ms）。専用スレッドが 1 つ持ち、スレッドが終われば閉じる
#[cfg(target_os = "macos")]
struct CriticalTimer(std::os::fd::OwnedFd);

#[cfg(target_os = "macos")]
impl CriticalTimer {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: 引数の無い kqueue(2)。失敗は負の値で返る
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `kq` は今作った開いている fd で、ほかに持ち主はいない（閉じるのはこの `OwnedFd` だけ）
        Ok(Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(kq) }))
    }

    /// `d` だけ眠る（`unpark` で起こされても早く戻らない）
    fn sleep(&self, d: Duration) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        let timer = libc::kevent {
            ident: 0,
            filter: libc::EVFILT_TIMER,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_NSECONDS | libc::NOTE_CRITICAL,
            data: isize::try_from(d.as_nanos()).unwrap_or(isize::MAX),
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `kevent` は整数とポインタだけの構造体で、全部のビットが 0 の値も有効
        let mut fired: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: `self.0` は開いている kqueue。登録する表と受け取る表はそれぞれ有効な `kevent` 1 個を指し、数は 1。
        // 待つ時間はヌル（タイマーが発火するまで待つ）
        let n = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                &timer,
                1,
                &mut fired,
                1,
                std::ptr::null(),
            )
        };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // 登録に失敗すると、`EV_ERROR` の付いた事象として返る（`data` が errno）
        if fired.flags & libc::EV_ERROR != 0 {
            return Err(std::io::Error::from_raw_os_error(
                i32::try_from(fired.data).unwrap_or(libc::EINVAL),
            ));
        }
        Ok(())
    }
}

/// コールバックの実時間の上限の種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Window {
    /// 1 回のコールバック（約 1 秒。他の要求へ譲っていた時間も含む。使い回すインスタンスでは含まない。[`exclude_yields`]）
    Callback,
    /// 新しいインスタンスの起動時のコールバック（`_start` → root コンテキスト → `on_vm_start` → `on_configure`）と
    /// 起動時の検査（約 60 秒。インスタンスごとに 1 度だけ走る。B-110・B-336）
    Lifecycle,
}

impl Window {
    /// CPU の上限（`max_execution_time_ms`）の倍率。起動時のコールバックは正規表現の組み立て・設定やデータの読み込みで
    /// 普通のコールバックより重く、インスタンスごとに 1 度だけ走る（暴走するモジュールは起動時の検査で拒否する）
    fn budget_scale(self) -> u32 {
        match self {
            Window::Callback => 1,
            Window::Lifecycle => 10,
        }
    }

    /// 実時間の上限（`clock`）
    fn wall(self) -> Duration {
        match self {
            Window::Callback => Duration::from_secs(1),
            Window::Lifecycle => Duration::from_secs(60),
        }
    }

    /// エポックの締切のティック数（`fuel`。[`FUEL_EPOCH_TICK`] ごとに進む）
    pub(crate) fn fuel_ticks(self) -> u64 {
        match self {
            Window::Callback => 10,
            Window::Lifecycle => 600,
        }
    }
}

/// エンジンの計り方と上限（`FilterEngine` が持ち、コピーして使う）
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    metering: Metering,
    /// 1 回のコールバックの CPU の上限（`max_execution_time_ms`）
    cpu: Duration,
    /// 譲る間隔（`yield_interval_us`）
    yield_interval: Duration,
    /// 長く走るゲストがいる間にエポックを進める間隔（`clock`。`yield_interval` と CPU の上限の 4 分の 1 の短い方を
    /// [`MIN_TICK`]〜[`IDLE_TICK`] に収める）
    tick: Duration,
    /// 呼び出しが来ているが長く走るゲストがいない間にエポックを進める間隔（`clock`。[`SLOW_TICK`] と CPU の上限の
    /// 4 分の 1 の短い方、`tick` より短くはしない）。検査の間隔はこれより長くならないので、区間の最初の検査・
    /// スレッドの CPU 時間を読めない OS で実時間を数えるのはこの間隔まで（上限が小さくてもその誤差は上限の 4 分の 1 まで）
    slow_tick: Duration,
    /// `fuel` の燃料（約 1M で 1 ms）
    fuel: u64,
    /// `fuel` で譲る間隔（燃料。約 1,000 で 1 µs。B-175）
    fuel_yield: u64,
}

impl Limits {
    pub(crate) fn new(config: &WasmConfig) -> Self {
        let max_ms = config.defaults.max_execution_time_ms;
        let yield_us = config.defaults.yield_interval_us.max(1);
        let yield_interval = Duration::from_micros(yield_us);
        let quarter = Duration::from_millis(max_ms) / 4;
        let tick = yield_interval.min(quarter).clamp(MIN_TICK, IDLE_TICK);
        Self {
            metering: resolve(config),
            cpu: Duration::from_millis(max_ms),
            yield_interval,
            tick,
            slow_tick: SLOW_TICK.min(quarter).clamp(tick, IDLE_TICK),
            fuel: max_ms.saturating_mul(1_000_000),
            fuel_yield: yield_us.saturating_mul(1_000),
        }
    }

    /// 試験用: fuel の方式で、燃料 `fuel` を入れ、燃料 `fuel_yield` ごとに譲る
    #[cfg(test)]
    pub(crate) fn with_fuel(fuel: u64, fuel_yield: u64) -> Self {
        Self {
            metering: Metering::Fuel,
            cpu: Duration::from_millis(fuel / 1_000_000),
            yield_interval: Duration::from_micros(fuel_yield / 1_000),
            tick: FUEL_EPOCH_TICK,
            slow_tick: FUEL_EPOCH_TICK,
            fuel,
            fuel_yield,
        }
    }

    /// wasmtime の fuel を使うか（エンジンの `consume_fuel`）
    pub(crate) fn uses_fuel(&self) -> bool {
        self.metering == Metering::Fuel
    }

    /// 締切に届いた呼び出しが、始めてから `running` 続いているとき、長く走るゲストか（専用スレッドを速くする）。
    /// エポックの間に終わる普通の呼び出しがたまたま締切をまたいだだけでは速くしない（呼び出しの始まりは実行器の
    /// 粗い時計なので、負荷の下では 1〜2 ms 古いことがある）
    fn is_long(&self, running: Duration) -> bool {
        running >= self.slow_tick / 2
    }

    /// 専用スレッドがエポックを進める間隔: 長く走るゲストがいれば `tick`、呼び出しが来ていれば `slow_tick`、
    /// どちらも無ければ [`IDLE_TICK`]
    fn pace(&self, busy: bool, active: bool) -> Duration {
        if busy {
            self.tick
        } else if active {
            self.slow_tick
        } else {
            IDLE_TICK
        }
    }
}

/// ストアごとの計量の状態（`clock`。`HostState` に置く）
#[derive(Debug)]
pub(crate) struct Meter {
    /// 呼び出しを始めた時刻（実時間の上限の起点）。実行器の粗い時計なので、最初の検査で [`Limits::slow_tick`] 前までに
    /// 引き直す。使い回すインスタンスでは、譲っていた間だけ後ろへずらす（`excludes_yields`）
    armed_at: Instant,
    /// 起点を入れてから最初の検査の時刻（まだ検査していなければ無し）。最初の区間が 2 回目からの検査で譲るまでの長さを
    /// ここから測る（B-1293）
    first_check: Option<Instant>,
    /// 実時間の上限に、譲っていた間を数えない（[`exclude_yields`]）
    excludes_yields: bool,
    /// 走った時間をどこまで足したか
    counted_to: Instant,
    /// `counted_to` のときのスレッドの CPU 時間（区間の最初の検査の前・読めない OS では無し）
    cpu_mark: Option<Duration>,
    /// 呼び出しを始めてから走った時間
    run: Duration,
    /// CPU の上限（`max_execution_time_ms` に [`Window::budget_scale`] を掛けたもの）
    budget: Duration,
    /// 実時間の上限
    wall: Duration,
    /// エポックを進める専用スレッド（[`install`] が置く。上限を入れるたびに眠っていれば起こす）
    ticker: Option<Arc<Ticker>>,
}

impl Meter {
    /// 呼び出しの始まり（CPU と実時間の両方を測り直す）
    fn arm(&mut self, now: Instant, window: Window, limits: &Limits) {
        self.armed_at = now;
        self.first_check = None;
        self.counted_to = now;
        self.cpu_mark = None;
        self.run = Duration::ZERO;
        self.budget = limits.cpu.saturating_mul(window.budget_scale());
        self.wall = window.wall();
    }

    /// 実時間の上限だけを測り直す（[`rearm_wall`]）
    fn rearm_wall(&mut self, now: Instant, window: Window) {
        self.armed_at = now;
        self.first_check = None;
        self.counted_to = now;
        self.cpu_mark = None;
        self.wall = window.wall();
    }

    /// 再開の記録（[`Resumed`]）の持ち主の印（ストアの中の `HostState` は動かない）
    fn id(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }
}

/// 上限を入れる前（[`arm`] の前）のストアは CPU の上限が 0（fuel の方式で燃料が 0 なのと同じく、最初の検査で止まる）
impl Default for Meter {
    fn default() -> Self {
        let now = crate::runtime::time::coarse_now();
        Self {
            armed_at: now,
            first_check: None,
            excludes_yields: false,
            counted_to: now,
            cpu_mark: None,
            run: Duration::ZERO,
            budget: Duration::ZERO,
            wall: Window::Callback.wall(),
            ticker: None,
        }
    }
}

/// 譲ったゲストが再開したときの記録（[`Resume`]）
#[derive(Clone, Copy, Debug)]
struct Resumed {
    /// 再開したゲストの [`Meter::id`]（呼び出しを始めてからゲストが走り出すまでの間に同じスレッドで他のゲストが
    /// 再開しても、その記録を自分のものと取り違えない）
    owner: usize,
    at: Instant,
    /// 再開したときのスレッドの CPU 時間
    cpu: Option<Duration>,
}

thread_local! {
    /// このスレッドで最後に再開したゲストの記録（[`Resume`]）。呼び出しを始めるたびに消す（[`arm`]）
    static RESUMED: Cell<Option<Resumed>> = const { Cell::new(None) };

    /// `fuel` の方式で今走っている使い回すインスタンスのコールバックが、上限を入れてから譲っていれば、最初に譲った後に
    /// 走った時間（今の区間の前まで）と、今の区間の始まり（[`YieldClock`]）
    static SEGMENT: Cell<Option<(Duration, Instant)>> = const { Cell::new(None) };

    /// このスレッドで、起点が古いので最初の検査で譲った最後の時刻（`clock`。[`yields_for_stale_start`]）
    static STALE_YIELD: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// このスレッドが使った CPU 時間（`clock` の数え方。読めない OS では `None` で、実時間で数える）
#[cfg(unix)]
fn thread_cpu_time() -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` は書き込める `timespec`。CLOCK_THREAD_CPUTIME_ID は対象の全 unix にある（seccomp は clock_gettime を
    // 許可済み・capsicum の capability mode でも使える）
    let r = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    if r != 0 {
        return None;
    }
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

/// Windows のスレッドの CPU 時間（`GetThreadTimes`）はスケジューラの刻み（約 15.6 ms）でしか進まないので使わない
#[cfg(not(unix))]
fn thread_cpu_time() -> Option<Duration> {
    None
}

/// コールバックを呼ぶ前に上限を入れる（呼び出しごと。`clock` は時刻の読み取りもしない）
///
/// インライン化しない: 段を続けて呼ぶ `exports::run_chain` のループに入ると、LLVM が上限の計算（`Duration` の掛け算・
/// 割り算）を入れ直す段の分岐の外（関数の入口）へ持ち上げ、入れ直さない呼び出し（要求あたり 2 回）まで払う
/// （epoll のビルドで要求あたり約 +118 命令。B-562 の第 2 段で、`run_chain` の別の関数の中身が変わっただけでこう変わった）
#[inline(never)]
pub(crate) fn arm(
    mut ctx: impl AsContextMut<Data = HostState>,
    limits: &Limits,
    window: Window,
) -> anyhow::Result<()> {
    let mut ctx = ctx.as_context_mut();
    match limits.metering {
        Metering::Fuel => {
            ctx.set_fuel(limits.fuel.saturating_mul(u64::from(window.budget_scale())))?;
            ctx.fuel_async_yield_interval(Some(limits.fuel_yield))?;
            SEGMENT.with(|c| c.set(None));
            ctx.set_epoch_deadline(window.fuel_ticks());
        }
        Metering::Clock => {
            let meter = &mut ctx.data_mut().meter;
            meter.arm(crate::runtime::time::coarse_now(), window, limits);
            // 専用スレッドが眠っていたら起こす（エポックが進まないと締切を検査できない。段を続けて呼ぶ `call_chain` が
            // 段の間に入れ直すときも。F-329）。動いている間は読み取り 1 回
            if let Some(t) = &meter.ticker {
                t.wake();
            }
            RESUMED.with(|c| c.set(None));
            ctx.set_epoch_deadline(1);
        }
    }
    Ok(())
}

/// 外部 I/O（`proxy_http_call`）を待ったあと、同じ要求のコールバックを続ける前に実時間の上限だけを引き直す
/// （B-56。外部 I/O の待ち時間はゲストの CPU ではない。CPU の上限はそのまま引き継ぐ）
pub(crate) fn rearm_wall(
    mut ctx: impl AsContextMut<Data = HostState>,
    limits: &Limits,
    window: Window,
) {
    let mut ctx = ctx.as_context_mut();
    match limits.metering {
        Metering::Fuel => ctx.set_epoch_deadline(window.fuel_ticks()),
        Metering::Clock => {
            let meter = &mut ctx.data_mut().meter;
            meter.rearm_wall(crate::runtime::time::coarse_now(), window);
            if let Some(t) = &meter.ticker {
                t.wake();
            }
            RESUMED.with(|c| c.set(None));
            ctx.set_epoch_deadline(1);
        }
    }
}

/// 外部 I/O を待つ間にインスタンスを返す要求の、CPU の予算の残り（F-425）。待つ間に同じストアを使うほかの要求は自分の
/// 上限を入れ直すので、取り出しておいて戻す（待った要求の上限を増やさない・ほかの要求が使った分を引かない）
pub(crate) enum Budget {
    /// 残りの燃料
    Fuel(u64),
    /// 走った時間と上限
    Clock { run: Duration, budget: Duration },
}

impl Budget {
    pub(crate) fn save(store: &Store<HostState>, limits: &Limits) -> Self {
        match limits.metering {
            Metering::Fuel => Budget::Fuel(store.get_fuel().unwrap_or(0)),
            Metering::Clock => {
                let meter = &store.data().meter;
                Budget::Clock {
                    run: meter.run,
                    budget: meter.budget,
                }
            }
        }
    }

    /// 予算を戻し、実時間の上限だけを引き直す（[`rearm_wall`]）
    pub(crate) fn restore(
        self,
        store: &mut Store<HostState>,
        limits: &Limits,
    ) -> anyhow::Result<()> {
        match self {
            Budget::Fuel(left) => store.set_fuel(left)?,
            Budget::Clock { run, budget } => {
                let meter = &mut store.data_mut().meter;
                meter.run = run;
                meter.budget = budget;
            }
        }
        rearm_wall(store, limits, Window::Callback);
        Ok(())
    }
}

/// 作ったストアにエポックの割り込みの扱いを入れる（ストアごとに 1 回。`fuel` は締切でトラップする wasmtime の既定のまま）
pub(crate) fn install(store: &mut Store<HostState>, limits: &Limits, ticker: &Arc<Ticker>) {
    if limits.metering != Metering::Clock {
        return;
    }
    let limits = *limits;
    store.data_mut().meter.ticker = Some(Arc::clone(ticker));
    let ticker = Arc::clone(ticker);
    store.epoch_deadline_callback(move |mut ctx| {
        let meter = &mut ctx.data_mut().meter;
        let now = Instant::now();
        let update = on_epoch(meter, &limits, now);
        // 長く走るゲストがいる間は、譲る間隔で検査できるように専用スレッドを速く回す（起点は検査が引き直した後のもの）
        if limits.is_long(now.saturating_duration_since(meter.armed_at)) {
            ticker.hurry();
        }
        update
    });
}

/// 以後のコールバックの実時間の上限に、譲っていた間を数えない（使い回すインスタンスのストアに、起動時のコールバックの後に
/// 1 回。B-1065）。
///
/// 要求ごとのインスタンスでは、混んだワーカーで長く譲ったコールバックを切るのは、その要求だけを落とす負荷の逃がしになる。
/// 使い回すインスタンスで切ると、処理中の全部の要求と root の状態を失い、作り直しが負荷を足す。待つ要求は
/// `super::resident::QueueWait` で抜ける。CPU の上限と、譲らずに止まった時間の上限は変わらない
pub(crate) fn exclude_yields(store: &mut Store<HostState>, limits: &Limits) {
    match limits.metering {
        Metering::Clock => store.data_mut().meter.excludes_yields = true,
        // エポックは譲っている間も進む: 締切に届いたら、譲っていた間を除いた時間（[`YieldClock`]）で決め直す
        Metering::Fuel => store.epoch_deadline_callback(|_| {
            let ran = SEGMENT
                .with(Cell::get)
                .map(|(ran, since)| ran + since.elapsed());
            match fuel_ticks_left(ran) {
                0 => Err(wasmtime::Trap::Interrupt.into()),
                ticks => Ok(UpdateDeadline::Continue(ticks)),
            }
        }),
    }
}

/// `fuel` の締切に届いた使い回すインスタンスのコールバックに残っているエポックの数。`ran` は最初に譲った後に走った時間
/// （譲っていなければ `None`: 締切までの時間を全部走っていた）
fn fuel_ticks_left(ran: Option<Duration>) -> u64 {
    let left = ran.map_or(Duration::ZERO, |ran| {
        Window::Callback.wall().saturating_sub(ran)
    });
    let ticks = left.as_nanos().div_ceil(FUEL_EPOCH_TICK.as_nanos());
    u64::try_from(ticks).unwrap_or(0)
}

/// `fuel` の方式の、使い回すインスタンスの 1 つの仕事が走った時間（wasmtime の譲りには、譲る前後に呼ばれるものが無いので、
/// 仕事のフューチャの外側で測る）。譲ったときだけ時計を読む
#[derive(Default)]
pub(crate) struct YieldClock {
    /// 譲っている間: 最初に譲った後に走った時間
    ran: Option<Duration>,
}

impl YieldClock {
    /// 仕事を 1 回進める
    pub(crate) fn poll<T>(&mut self, poll: impl FnOnce() -> Poll<T>) -> Poll<T> {
        let resumed = self.ran.take().map(|ran| (ran, Instant::now()));
        SEGMENT.with(|c| c.set(resumed));
        let r = poll();
        if r.is_pending() {
            // 上限を入れてから初めての譲り: 始まりの時刻が無いので 0 から数える（`clock` の最初の検査と同じく、始まりの遅れを
            // 数えない）
            let segment = SEGMENT.with(Cell::get);
            self.ran = Some(segment.map_or(Duration::ZERO, |(ran, since)| ran + since.elapsed()));
        }
        r
    }
}

/// `run` が走った時間（[`crate::runtime`] へ譲っていた間を除く）を `used` に足しながら進める。
///
/// `clock` の数え（[`Meter::run`]）は使わない: エポックの検査に届いた時にしか足さず（約 10 ms より短いコールバックは 0 の
/// まま）、コールバックごとに 0 へ戻る。燃料も、インタープリタでは時間の 10〜30 分の 1 になる。poll のたびに時計を 2 回読む
/// ので、root の周期の仕事だけに使う（要求のコールバックには使わない）
pub(super) async fn timed<F: Future>(used: &mut Duration, run: F) -> F::Output {
    let mut run = std::pin::pin!(run);
    std::future::poll_fn(|cx| {
        let started = Instant::now();
        let r = run.as_mut().poll(cx);
        *used += started.elapsed();
        r
    })
    .await
}

/// `fuel` で、直前のコールバックが使った燃料（`clock` は数えないので `None`）
pub(crate) fn fuel_consumed(
    store: impl AsContext<Data = HostState>,
    limits: &Limits,
) -> Option<u64> {
    if !limits.uses_fuel() {
        return None;
    }
    Some(
        limits
            .fuel
            .saturating_sub(store.as_context().get_fuel().unwrap_or(0)),
    )
}

/// エポックの締切に届いたゲストの扱いを決める（`clock`）
fn on_epoch(m: &mut Meter, limits: &Limits, now: Instant) -> anyhow::Result<UpdateDeadline> {
    let resumed = resumed_by(m);
    match decide(m, limits, now, thread_cpu_time(), resumed) {
        Decision::OutOfCpu => Err(wasmtime::Trap::OutOfFuel.into()),
        Decision::OutOfTime => Err(wasmtime::Trap::Interrupt.into()),
        Decision::Continue => Ok(UpdateDeadline::Continue(1)),
        // 再開したときに締切を引き直す（wasmtime は yield から戻ってから `set_epoch_deadline` する）ので、待つ間に
        // エポックが進んでも、再開した直後にまた譲ることはない
        Decision::Yield => Ok(UpdateDeadline::YieldCustom(
            1,
            Box::pin(Resume {
                owner: m.id(),
                yielded: false,
            }),
        )),
    }
}

/// このスレッドの再開の記録のうち、`m` のゲストのもの
fn resumed_by(m: &Meter) -> Option<Resumed> {
    RESUMED.with(Cell::get).filter(|r| r.owner == m.id())
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    OutOfCpu,
    OutOfTime,
    Continue,
    Yield,
}

/// [`on_epoch`] の本体（時刻を引数にして試験できるようにする）。`cpu_now` はスレッドの CPU 時間、`resumed` は
/// このゲストが譲ったあと再開したときの記録
fn decide(
    m: &mut Meter,
    limits: &Limits,
    now: Instant,
    cpu_now: Option<Duration>,
    resumed: Option<Resumed>,
) -> Decision {
    // 起点は実行器の粗い時計で、走れるタスクが尽きないワーカーでは 1 秒ほど古いことがある（B-1080）。始めたばかりの
    // コールバックを時間切れにしないように、最初の検査で、起点を長くても `slow_tick` 前までに引き直す。起点を入れてから最初の
    // 検査が来るまでの本当の時間も `slow_tick` を超えた分は除かれるので、実時間の上限はその分（最初の検査が来るまでの時間 −
    // `slow_tick`）だけ延びる。起点を入れ直すたびに 1 度だけで、普通は 0〜数ミリ秒（長くなるのは、スレッドが CPU を
    // もらえないときと、長いホスト呼び出しのとき）
    let first = m.first_check.is_none() && resumed.is_none();
    let first_check = *m.first_check.get_or_insert(now);
    // 引き直す前の起点の古さ（最初の検査だけ。B-1293）
    let mut stale = Duration::ZERO;
    if first {
        stale = now.saturating_duration_since(m.armed_at);
        if let Some(oldest) = now.checked_sub(limits.slow_tick) {
            m.armed_at = m.armed_at.max(oldest);
        }
    }
    // 今の区間の始まり: 譲ったあとなら再開した時刻、まだ譲っていなければ最初の検査の時刻
    let segment_start = resumed.map_or(first_check, |r| r.at);
    // 最後に数えたあとに再開していれば、再開したところから数える
    let (from, from_cpu) = match resumed {
        Some(r) if r.at > m.counted_to => {
            // 譲ってから再開するまで（最後の検査が譲ると決めた）
            if m.excludes_yields {
                m.armed_at += r.at - m.counted_to;
            }
            (r.at, r.cpu)
        }
        _ => (m.counted_to, m.cpu_mark),
    };
    m.run += match (cpu_now, from_cpu) {
        // 他のスレッドに CPU を取られていた時間・ディスクを待った時間（B-336）は入らない
        (Some(cpu_now), Some(from_cpu)) => cpu_now.saturating_sub(from_cpu),
        // 区間の最初の検査と、スレッドの CPU 時間を読めない OS: 検査の間隔（長くても `slow_tick`）を超える遅れは数えない
        _ => now.saturating_duration_since(from).min(limits.slow_tick),
    };
    m.counted_to = now;
    m.cpu_mark = cpu_now;
    if m.run >= m.budget {
        return Decision::OutOfCpu;
    }
    if now.saturating_duration_since(m.armed_at) >= m.wall {
        return Decision::OutOfTime;
    }
    // B-1293: 最初の検査では、起点がよほど古くない限り譲らない。起点（粗い時計）からの少しの時間では、始めたばかりの軽い
    // コールバックと長く走っているコールバックを見分けられない（見分けるのは、もう 1 度検査が来たか）
    //
    // 2 回目からは、区間の長さが平均で `yield_interval` になるように譲る（区間の途中から始まったエポックの半端を均す）。
    // スレッドの CPU 時間でなく実時間で測る: 同じワーカーの他の要求が待つのは実時間
    let yields = if first {
        yields_for_stale_start(limits, stale, now)
    } else {
        now.saturating_duration_since(segment_start) + limits.tick / 2 >= limits.yield_interval
    };
    if yields {
        Decision::Yield
    } else {
        Decision::Continue
    }
}

/// まだ譲っていない呼び出しの最初の検査で譲るか（B-1293）。`stale` は引き直す前の起点の古さで、起点は実行器の粗い時計
/// （このワーカーが最後に I/O とタイマーを見た時刻）なので、このワーカーが実行器へ戻らずに走り続けた長さになる。
///
/// しきいは [`SLOW_TICK`]（CPU の上限が小さい構成で縮む [`Limits::slow_tick`] は使わない）と `yield_interval` の長い方。
/// 譲った後の取り込みが粗い時計を進めないスレッドでは起点が古いままになるので、この譲りはスレッドあたりしきいに 1 回まで
fn yields_for_stale_start(limits: &Limits, stale: Duration, now: Instant) -> bool {
    let threshold = SLOW_TICK.max(limits.yield_interval);
    if stale < threshold {
        return false;
    }
    STALE_YIELD.with(|last| {
        let due = last
            .get()
            .is_none_or(|at| now.saturating_duration_since(at) >= threshold);
        if due {
            last.set(Some(now));
        }
        due
    })
}

/// 譲るためのフューチャ（最初の poll で自分を起こして戻り、次の poll で再開の記録を残す）
struct Resume {
    /// 譲ったゲストの [`Meter::id`]
    owner: usize,
    yielded: bool,
}

impl Future for Resume {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            let resumed = Resumed {
                owner: self.owner,
                at: Instant::now(),
                cpu: thread_cpu_time(),
            };
            RESUMED.with(|c| c.set(Some(resumed)));
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// ゲストの関数を呼ぶ（[`drive_guest`] を通す）。ワーカーで走るゲストの呼び出しは、`TypedFunc::call_async` を直に
/// 使わずに全部ここを通す。
///
/// `async fn` にしない: 引数を自分の欄と `call_async` の欄の 2 か所に載せず、先に `call_async` のフューチャを作る
pub(crate) fn call_guest<'a, P, R>(
    func: &'a TypedFunc<P, R>,
    store: impl AsContextMut<Data = HostState> + 'a,
    params: P,
) -> impl Future<Output = anyhow::Result<R>> + 'a
where
    P: WasmParams + Sync + 'a,
    R: WasmResults + Sync + 'a,
{
    drive_guest(func.call_async(store, params))
}

/// ゲストを走らせるフューチャ（`call_async`・`instantiate_async`）を回す。ゲストが協調で譲るたびに、届いた I/O の完了と
/// 満了したタイマーを取り込んでから、実行の列の後ろへ回る（B-1067）。ワーカーで待つゲストのフューチャは全部ここを通す。
///
/// 譲ったゲストのフューチャは自分を起こすだけなので、そのまま待つと列が空にならず、実行器は決まった回数の poll ごとにしか
/// I/O とタイマーを見ない。重いコールバックが続く間、同じワーカーのほかの接続が、最悪でコールバックが終わるまで進まなかった。
///
/// 譲りの側（[`Resume`]）でなく呼び出しの外側で取り込む理由: `fuel` の譲りは wasmtime の中のフューチャで [`Resume`] を通らない。
/// ファイバーのスタックの上で完了の後始末を走らせない。
///
/// `Pending` になるのは譲りだけ（待つホスト関数は無い。デバッグのビルドは [`poll_guest`] が確かめる）なので、中へは
/// 何もしない Waker を渡し、取り込んだ後に自分を起こす。完了で起きたタスクは、先に列へ載るので、このゲストの続きより先に
/// 走る。譲らない呼び出しは何も取り込まない
pub(crate) fn drive_guest<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    DriveGuest { fut }
}

/// [`drive_guest`] のフューチャ。`async fn` にすると、受け取ったフューチャが引数の欄とピン留めの欄の 2 か所に載る
struct DriveGuest<F> {
    /// ゲストのフューチャ（構造的にピン留めする欄）
    fut: F,
}

impl<F: Future> Future for DriveGuest<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `fut` は構造的にピン留めする欄。`DriveGuest` は `Drop` を実装せず、`repr(packed)` でなく、`Unpin` は
        // 自動実装（`F: Unpin` の時だけ）。ピン留めした後に `fut` を動かすコードは無い（触るのはこの射影だけ）
        let fut = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        let r = poll_guest(fut);
        if r.is_pending() {
            guest_yielded(cx);
        }
        r
    }
}

/// ゲストのフューチャを 1 回進める。中へは何もしない Waker を渡す（取り込んだ後に呼び出し元を起こすのは [`guest_yielded`]）
#[cfg(not(debug_assertions))]
#[inline(always)]
fn poll_guest<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
    fut.poll(&mut Context::from_waker(Waker::noop()))
}

/// デバッグのビルド: 起こされたかを記録する Waker を渡し、[`drive_guest`] の前提（`Pending` は協調の譲りだけで、譲りは
/// 自分を起こしてから返る）が崩れたら落とす。起こさずに `Pending` を返すのは、待つホスト関数が足された時
#[cfg(debug_assertions)]
fn poll_guest<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
    struct Woken(AtomicBool);
    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let woken = Arc::new(Woken(AtomicBool::new(false)));
    let r = fut.poll(&mut Context::from_waker(&Waker::from(Arc::clone(&woken))));
    debug_assert!(
        r.is_ready() || woken.0.load(Ordering::Relaxed),
        "a guest future returned Pending without waking its task: a waiting host function was \
         added, but drive_guest assumes that Pending is only a cooperative yield"
    );
    r
}

/// 譲ったゲストの [`drive_guest`]
#[cold]
#[inline(never)]
fn guest_yielded(cx: &Context<'_>) {
    off_the_segment(crate::runtime::executor::reap_for_guest_yield);
    cx.waker().wake_by_ref();
}

/// `f`（取り込み）に掛かった時間を、今の区間の走った時間に数えない（`fuel` の使い回すインスタンス。[`YieldClock`] は
/// 仕事の外側で測るので、区間の始まりをその分だけ後ろへずらす）。区間の始まりが無い時（最初の区間・使い回さない
/// インスタンス・`clock`）は、時計を読まない
fn off_the_segment(f: impl FnOnce()) {
    let Some((ran, since)) = SEGMENT.with(Cell::get) else {
        return f();
    };
    let started = Instant::now();
    f();
    SEGMENT.with(|c| c.set(Some((ran, since + started.elapsed()))));
}

/// エポックを進める専用スレッドを起こすための状態（エンジンごと）。2 つの印は専用スレッドが [`ACTIVE_WINDOW`] ごとに
/// 下ろし、窓の間に立った印で次の窓の間隔を決める（[`Limits::pace`]）
#[derive(Debug)]
pub(crate) struct Ticker {
    /// 呼び出しが来ている（`slow_tick` ごとに進める）。呼び出しを始めたワーカーが立てる
    active: AtomicBool,
    /// 長く走るゲストがいる（`tick` ごとに進める）。締切に届いたゲストが立てる（[`Limits::is_long`]）
    busy: AtomicBool,
    /// 専用スレッド（眠っているときに起こす）
    thread: OnceLock<std::thread::Thread>,
    /// 試験用: 立っている間、専用スレッドはエポックを進めない（[`Ticker::hold`]。B-680）
    #[cfg(test)]
    held: AtomicBool,
}

impl Ticker {
    /// コールバックを呼ぶ前に呼ぶ（`clock`）。動いている間は読み取り 1 回で、立てるのは窓ごとに 1 回
    #[inline]
    pub(crate) fn wake(&self) {
        self.raise(&self.active);
    }

    /// 長く走るゲストがいる（`clock`。エポックのコールバックから）
    fn hurry(&self) {
        self.raise(&self.busy);
    }

    /// 試験用: 専用スレッドがエポックを進めるのを止める（時間の経過を止め、締切を実時間に頼らずに試す。B-680）。
    /// 止めるのは専用スレッドだけで、それ以外の `increment_epoch` は止めない。呼んだ時点で進めかけていた 1 回は
    /// そのまま進むことがある（ティックは高々 1 つ）
    #[cfg(test)]
    pub(crate) fn hold(&self) {
        self.held.store(true, Ordering::Release);
    }

    /// 印を立て、下りていたら専用スレッドを起こす（すぐに間隔を縮める）
    #[inline]
    fn raise(&self, flag: &AtomicBool) {
        if !flag.load(Ordering::Relaxed) && !flag.swap(true, Ordering::AcqRel) {
            if let Some(t) = self.thread.get() {
                t.unpark();
            }
        }
    }
}

/// `engine` のエポックを進める専用スレッドを起こす（B-173）。エンジンが捨てられたら（リロードで作り直したら）
/// 次の周期で終わる。データプレーンからは [`Ticker::wake`] しか呼ばない
pub(crate) fn spawn_ticker(engine: &Engine, limits: &Limits) -> anyhow::Result<Arc<Ticker>> {
    let ticker = Arc::new(Ticker {
        active: AtomicBool::new(false),
        busy: AtomicBool::new(false),
        thread: OnceLock::new(),
        #[cfg(test)]
        held: AtomicBool::new(false),
    });
    let weak = engine.weak();
    let state = Arc::clone(&ticker);
    let metering = limits.metering;
    let limits = *limits;
    let spawned = std::thread::Builder::new()
        .name("veil-wasm-epoch".into())
        .spawn(move || {
            let advance = || {
                // B-514: ファイルを使わないスレッドなので、サンドボックスができたら自分にも Landlock を掛ける
                // （設定の読み込みで、サンドボックスより前に作られる。掛けた後はスレッドローカルの印を見るだけ）
                crate::security::landlock_restrict_current_thread();
                match weak.upgrade() {
                    Some(engine) => {
                        // 試験で止められている間は進めない（エンジンが捨てられたら終わるのは同じ）
                        #[cfg(test)]
                        if state.held.load(Ordering::Acquire) {
                            return true;
                        }
                        engine.increment_epoch();
                        true
                    }
                    None => false,
                }
            };
            match metering {
                Metering::Fuel => loop {
                    crate::server::cap_safe_sleep(FUEL_EPOCH_TICK);
                    if !advance() {
                        return;
                    }
                },
                Metering::Clock => {
                    // B-540: macOS の短い間隔の待ち（作れなければ park で待つ）
                    #[cfg(target_os = "macos")]
                    let mut precise = match CriticalTimer::new() {
                        Ok(timer) => Some(timer),
                        Err(e) => {
                            ftlog::warn!(
                                "[wasm] the epoch thread cannot create a precise timer ({}); \
                                 short epoch periods may run late",
                                e
                            );
                            None
                        }
                    };
                    let mut last = Instant::now();
                    let mut window_end = last;
                    let mut period = IDLE_TICK;
                    loop {
                        let now = Instant::now();
                        if now >= window_end {
                            // 窓の始め: 前の窓に立った印で間隔を決め直す（間隔を延ばすのはここだけ）
                            window_end = now + ACTIVE_WINDOW;
                            period = limits.pace(
                                state.busy.swap(false, Ordering::AcqRel),
                                state.active.swap(false, Ordering::AcqRel),
                            );
                        } else {
                            // 窓の途中で印が立った（起こされた）: すぐに間隔を縮める
                            period = period.min(limits.pace(
                                state.busy.load(Ordering::Relaxed),
                                state.active.load(Ordering::Relaxed),
                            ));
                        }
                        if now.saturating_duration_since(last) >= period {
                            if !advance() {
                                return;
                            }
                            last = now;
                        }
                        let wait = (last + period).saturating_duration_since(now);
                        // B-533: Windows の park（`WaitOnAddress`）はスケジューラの刻み（既定 15.6 ms）より早く戻らないので、
                        // それより短い間隔（呼び出しが来ている・長く走るゲストがいる間）は高分解能のタイマーで眠る。眠っている間は
                        // 起こされても早く戻らない（長く走るゲストの印には次のエポックで気付く。100 ms の間隔は park のまま）
                        #[cfg(windows)]
                        if period < WINDOWS_PARK_GRANULARITY {
                            crate::server::cap_safe_sleep(wait);
                            continue;
                        }
                        // B-540: macOS の park（std はディスパッチのセマフォで待つ）はタイマーのまとめで遅れる（1 ms を求めて
                        // 中央値 9.0 ms）ので、100 ms より短い間隔は `NOTE_CRITICAL` のタイマーで眠る。Windows と同じく、眠っている
                        // 間は起こされても早く戻らない（長く走るゲストの印には次のエポックで気付く。そのとき残った unpark の印で、
                        // 後の park が 1 回だけすぐに戻る）。100 ms の間隔は park のままで、呼び出しが来たら起こされてすぐ戻る
                        #[cfg(target_os = "macos")]
                        if period < IDLE_TICK {
                            if let Some(timer) = &precise {
                                match timer.sleep(wait) {
                                    Ok(()) => continue,
                                    // シグナルで戻った: 時刻を測り直して待ち直す
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                        continue
                                    }
                                    Err(e) => {
                                        ftlog::warn!(
                                            "[wasm] the epoch thread's precise timer failed ({}); \
                                             short epoch periods may run late",
                                            e
                                        );
                                        precise = None;
                                    }
                                }
                            }
                        }
                        // 起こされたら早く戻る（park は `_umtx_op`・futex で、capsicum の capability mode でも使える）
                        std::thread::park_timeout(wait);
                    }
                }
            }
        });
    match spawned {
        Ok(handle) => {
            let _ = ticker.thread.set(handle.thread().clone());
            Ok(ticker)
        }
        // `clock` はこのスレッドが無いと譲れず上限も効かないので、起動を失敗にする
        Err(e) if metering == Metering::Clock => Err(anyhow::anyhow!(
            "failed to start the Wasm epoch thread: {e}"
        )),
        Err(e) => {
            ftlog::warn!("[wasm] failed to start the epoch ticker thread: {}", e);
            Ok(ticker)
        }
    }
}

#[cfg(test)]
mod yield_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// 上限（`max_execution_time_ms`・`yield_interval_us`）と計り方（`None` はこの OS の既定）の設定
    fn config(metering: Option<Metering>, cpu_ms: u64, yield_us: u64) -> WasmConfig {
        WasmConfig {
            defaults: super::super::types::WasmDefaults {
                max_execution_time_ms: cpu_ms,
                yield_interval_us: yield_us,
                ..Default::default()
            },
            metering,
            ..Default::default()
        }
    }

    fn limits(cpu_ms: u64, yield_us: u64) -> Limits {
        Limits::new(&config(None, cpu_ms, yield_us))
    }

    /// `at` に 1 回のコールバックとして上限を入れたもの
    fn meter(at: Instant, l: &Limits) -> Meter {
        let mut m = Meter::default();
        m.arm(at, Window::Callback, l);
        m
    }

    /// このスレッドの「起点が古いので最初の検査で譲った」最後の時刻を置く（`None` はまだ無い）
    fn set_stale_yield(at: Option<Instant>) {
        STALE_YIELD.with(|c| c.set(at));
    }

    /// [`meter`] の、始めたところで最初の検査（譲らない。B-1293）を済ませたもの。最初の区間は `at` から測る
    fn checked_meter(at: Instant, l: &Limits) -> Meter {
        let mut m = meter(at, l);
        assert_eq!(decide(&mut m, l, at, None, None), Decision::Continue);
        assert_eq!(m.run, Duration::ZERO);
        m
    }

    /// 再開の記録（スレッドの CPU 時間を読めない OS と同じく、実時間で数える）
    fn resumed(at: Instant) -> Option<Resumed> {
        Some(Resumed {
            owner: 0,
            at,
            cpu: None,
        })
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_tick_follows_the_yield_interval_within_bounds() {
        assert_eq!(limits(100, 1_000).tick, MS);
        assert_eq!(limits(100, 10).tick, MIN_TICK);
        assert_eq!(limits(1_000, 10_000_000).tick, IDLE_TICK);
        // CPU の上限が小さいときは上限の 4 分の 1（区間の最初の検査の誤差を抑える）
        assert_eq!(limits(1, 1_000).tick, MS / 4);
        assert_eq!(limits(100, 10_000_000).tick, 25 * MS);
        assert_eq!(limits(100, 0).yield_interval, Duration::from_micros(1));
    }

    // 長く走るゲストがいない間の間隔は 10 ms。CPU の上限の 4 分の 1 を超えず、`tick` より短くしない
    #[test]
    fn the_slow_tick_is_ten_milliseconds_within_bounds() {
        assert_eq!(limits(100, 1_000).slow_tick, SLOW_TICK);
        assert_eq!(limits(100, 10).slow_tick, SLOW_TICK);
        assert_eq!(limits(20, 1_000).slow_tick, 5 * MS);
        assert_eq!(limits(1, 1_000).slow_tick, MS / 4);
        assert_eq!(limits(100, 10_000_000).slow_tick, 25 * MS);
        assert_eq!(limits(1_000, 10_000_000).slow_tick, IDLE_TICK);
    }

    // 専用スレッドの間隔: 長く走るゲストがいれば `tick`、呼び出しが来ていれば `slow_tick`、静かなら 100 ms
    #[test]
    fn the_pace_follows_the_flags() {
        let l = limits(100, 1_000);
        assert_eq!(l.pace(true, true), MS);
        assert_eq!(l.pace(true, false), MS);
        assert_eq!(l.pace(false, true), SLOW_TICK);
        assert_eq!(l.pace(false, false), IDLE_TICK);
    }

    // 締切をまたいだだけの短い呼び出し（粗い時計で数 ms 古く見えるものを含む）では速くしない
    #[test]
    fn only_a_call_running_for_half_a_slow_tick_is_long() {
        let l = limits(100, 1_000);
        assert!(!l.is_long(Duration::ZERO));
        assert!(!l.is_long(2 * MS));
        assert!(!l.is_long(SLOW_TICK / 2 - Duration::from_micros(1)));
        assert!(l.is_long(SLOW_TICK / 2));
        assert!(l.is_long(Duration::from_secs(1)));
    }

    // 区間が `yield_interval` の半分に届かないうちは続け、届いたら譲る
    #[test]
    fn a_short_segment_continues_and_a_long_one_yields() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        let mut m = checked_meter(t0, &l);
        assert_eq!(
            decide(&mut m, &l, t0 + MS / 4, None, None),
            Decision::Continue
        );
        assert_eq!(decide(&mut m, &l, t0 + MS, None, None), Decision::Yield);
        assert_eq!(m.run, MS);
        // 再開した区間は再開した時刻から測る
        let at = t0 + 5 * MS;
        assert_eq!(
            decide(&mut m, &l, at + MS / 4, None, resumed(at)),
            Decision::Continue
        );
        assert_eq!(m.run, MS + MS / 4);
    }

    // 走った時間の合計が `max_execution_time_ms` に届いたら打ち切る。譲っていた時間は数えない
    #[test]
    fn the_cpu_budget_counts_only_the_running_segments() {
        let l = limits(10, 1_000);
        let t0 = Instant::now();
        let mut m = checked_meter(t0, &l);
        // 1 ms 走って譲り、9 ms 待ってから再開する（最初の区間は呼び出しの始まりから）
        let mut last = None;
        let mut now = t0;
        for round in 1..=10 {
            now += MS;
            let d = decide(&mut m, &l, now, None, last);
            if round < 10 {
                assert_eq!(d, Decision::Yield, "round {round}");
            } else {
                assert_eq!(d, Decision::OutOfCpu, "round {round}");
            }
            now += 9 * MS;
            last = resumed(now);
        }
        assert_eq!(m.run, 10 * MS);
    }

    // 検査の間隔（`slow_tick`）を超える遅れ（ページフォールトでディスクを待つ等。B-336）は CPU に数えない
    #[test]
    fn a_stall_counts_at_most_one_slow_tick() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        let mut m = meter(t0, &l);
        set_stale_yield(None);
        // 起点が古いので譲る（B-1293）
        let d = decide(&mut m, &l, t0 + Duration::from_millis(500), None, None);
        assert_eq!(d, Decision::Yield);
        assert_eq!(m.run, SLOW_TICK);
    }

    // 譲っていた時間も含めて実時間の上限を超えたら時間切れ
    #[test]
    fn the_wall_limit_includes_the_time_spent_yielding() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        let mut m = checked_meter(t0, &l);
        let at = t0 + Duration::from_millis(1_200);
        assert_eq!(
            decide(&mut m, &l, at + MS, None, resumed(at)),
            Decision::OutOfTime
        );
        let mut m = checked_meter(t0, &l);
        m.wall = Window::Lifecycle.wall();
        assert_eq!(
            decide(&mut m, &l, at + MS, None, resumed(at)),
            Decision::Yield
        );
    }

    // 使い回すインスタンスでは、譲っていた間を実時間の上限に数えない（合計が 1 秒を超えても、走った分だけで決める）
    #[test]
    fn b1065_the_wall_limit_of_a_resident_excludes_the_time_spent_yielding() {
        let l = limits(100, 1_000);
        for resident in [true, false] {
            let mut now = Instant::now();
            let mut m = checked_meter(now, &l);
            m.excludes_yields = resident;
            let mut last = None;
            // 1 ms 走って 600 ms 譲る
            for round in 0..10 {
                now += MS;
                let expected = if resident || round < 2 {
                    Decision::Yield
                } else {
                    Decision::OutOfTime
                };
                let d = decide(&mut m, &l, now, None, last);
                assert_eq!(d, expected, "resident: {resident}, round {round}");
                if d == Decision::OutOfTime {
                    break;
                }
                now += 600 * MS;
                last = resumed(now);
            }
        }
    }

    // 区間の中の遅れ（譲らずに止まっていた時間）は、使い回すインスタンスでも実時間の上限に数える
    #[test]
    fn b1065_a_stall_without_a_yield_still_ends_a_resident_callback() {
        let l = limits(100, 1_000);
        for resident in [true, false] {
            let t0 = Instant::now();
            let mut m = checked_meter(t0, &l);
            m.excludes_yields = resident;
            assert_eq!(decide(&mut m, &l, t0 + MS, None, None), Decision::Yield);
            let at = t0 + 5 * MS;
            let d = decide(&mut m, &l, at + 990 * MS, None, resumed(at));
            assert_eq!(d, Decision::Yield, "resident: {resident}");
            let d = decide(&mut m, &l, at + 1_000 * MS, None, resumed(at));
            assert_eq!(d, Decision::OutOfTime, "resident: {resident}");
        }
    }

    // CPU の上限は、使い回すインスタンスでも同じところで効く
    #[test]
    fn b1065_the_cpu_budget_of_a_resident_is_unchanged() {
        let l = limits(10, 1_000);
        let rounds = [true, false].map(|resident| {
            let mut now = Instant::now();
            let mut m = checked_meter(now, &l);
            m.excludes_yields = resident;
            let mut last = None;
            let mut round = 0;
            loop {
                now += MS;
                round += 1;
                match decide(&mut m, &l, now, None, last) {
                    Decision::Yield => {}
                    d => break (d, round),
                }
                now += 9 * MS;
                last = resumed(now);
            }
        });
        for ended in rounds {
            assert_eq!(ended, (Decision::OutOfCpu, 10));
        }
    }

    // `fuel`: 最初に譲った後に走った時間が上限に届くまで、締切を延ばす。譲っていなければ延ばさない
    #[test]
    fn b1065_the_fuel_deadline_is_extended_by_the_time_left() {
        assert_eq!(fuel_ticks_left(None), 0);
        assert_eq!(fuel_ticks_left(Some(Duration::ZERO)), 10);
        assert_eq!(fuel_ticks_left(Some(901 * MS)), 1);
        assert_eq!(fuel_ticks_left(Some(1_000 * MS)), 0);
        assert_eq!(fuel_ticks_left(Some(5_000 * MS)), 0);
    }

    // `fuel`: 1 つの仕事で続けて呼ぶ次のコールバックに、前のコールバックが走った時間を持ち越さない
    #[test]
    fn b1065_the_fuel_run_time_starts_over_with_each_callback() {
        use crate::wasm::capabilities::ModuleCapabilities;
        use crate::wasm::context::HttpContext;

        let config = config(Some(Metering::Fuel), 100, 1_000);
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
        let limits = Limits::new(&config);
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        let mut clock = YieldClock::default();
        assert!(clock.poll(|| Poll::<()>::Pending).is_pending());
        let _ = clock.poll(|| {
            assert!(SEGMENT.with(Cell::get).is_some());
            arm(&mut store, &limits, Window::Callback).unwrap();
            assert!(SEGMENT.with(Cell::get).is_none());
            Poll::Ready(())
        });
    }

    // 実時間の上限の起点は実行器の粗い時計: 2 秒古くても、始めたばかりのコールバックは時間切れにならない（始めたときも、
    // 外部 I/O の後に測り直したときも）。実際に 1 秒走り続ければ時間切れになる（上限は残る）
    #[test]
    fn b1080_a_stale_start_does_not_end_a_callback() {
        let l = limits(100, 1_000);
        for resident in [true, false] {
            for rearmed in [true, false] {
                let what = format!("resident: {resident}, rearmed: {rearmed}");
                let stale = Instant::now();
                let mut m = meter(stale, &l);
                m.excludes_yields = resident;
                if rearmed {
                    assert_eq!(
                        decide(&mut m, &l, stale + MS, None, None),
                        Decision::Continue
                    );
                    m.rearm_wall(stale + MS, Window::Callback);
                }
                let now = stale + Duration::from_secs(2);
                let c = Some(Duration::from_secs(3));
                set_stale_yield(None);
                // 時間切れにはせず、起点が古いので譲る（B-1293）
                assert_eq!(decide(&mut m, &l, now, c, None), Decision::Yield, "{what}");
                // 起点は `slow_tick` 前: 上限までちょうど 990 ms
                let d = decide(&mut m, &l, now + 989 * MS, c, None);
                assert_eq!(d, Decision::Yield, "{what}");
                let d = decide(&mut m, &l, now + 990 * MS, c, None);
                assert_eq!(d, Decision::OutOfTime, "{what}");
            }
        }
    }

    // 最初の検査は、起点（粗い時計）が 10 ms より新しければ譲らず、10 ms 以上古ければ譲る（始めたときも、外部 I/O の後に
    // 測り直したときも）。走った時間の数え方は変わらない
    #[test]
    fn b1293_only_a_start_older_than_the_threshold_yields_at_the_first_check() {
        let l = limits(100, 1_000);
        for stale in [Duration::ZERO, MS, 9 * MS, 10 * MS, Duration::from_secs(1)] {
            for cpu in [None, Some(Duration::from_secs(3))] {
                for rearmed in [false, true] {
                    let what = format!("stale: {stale:?}, cpu: {cpu:?}, rearmed: {rearmed}");
                    let at = Instant::now();
                    let mut m = meter(at, &l);
                    if rearmed {
                        m.rearm_wall(at, Window::Callback);
                    }
                    set_stale_yield(None);
                    let d = decide(&mut m, &l, at + stale, cpu, None);
                    let expected = if stale < SLOW_TICK {
                        Decision::Continue
                    } else {
                        Decision::Yield
                    };
                    assert_eq!(d, expected, "{what}");
                    assert_eq!(m.run, stale.min(SLOW_TICK), "{what}");
                }
            }
        }
    }

    // 粗い時計が動かないまま短い呼び出しを続けると（上流を待たないパイプライン）、起点が 10 ms 古くなった所の最初の検査で
    // 譲る。起点が古いままでも、次の譲りはさらに 10 ms 後（それより前の呼び出しは続ける）
    #[test]
    fn b1293_a_run_of_short_callbacks_yields_once_per_threshold() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        set_stale_yield(None);
        let mut yielded_at = Vec::new();
        for i in 1..=300u32 {
            let at = MS / 10 * i;
            let mut m = meter(t0, &l);
            if decide(&mut m, &l, t0 + at, None, None) == Decision::Yield {
                yielded_at.push(at);
            }
        }
        assert_eq!(yielded_at, [10 * MS, 20 * MS, 30 * MS]);
    }

    // しきいは 10 ms と `yield_interval_us` の長い方（CPU の上限が小さく `slow_tick` が縮む構成でも 10 ms より短くしない）。
    // 次の譲りまでの間隔も同じ
    #[test]
    fn b1293_the_stale_threshold_is_the_longer_of_ten_ms_and_the_yield_interval() {
        assert!(limits(2, 1_000).slow_tick < SLOW_TICK);
        for (cpu_ms, yield_us, threshold) in [
            (100, 1_000, 10 * MS),
            (100, 20_000, 20 * MS),
            (2, 1_000, 10 * MS),
        ] {
            let l = limits(cpu_ms, yield_us);
            let t0 = Instant::now();
            let check = |stale: Duration, last: Option<Instant>| {
                set_stale_yield(last);
                let mut m = meter(t0, &l);
                decide(&mut m, &l, t0 + stale, None, None)
            };
            let what = format!("{cpu_ms} ms, {yield_us} us");
            assert_eq!(check(threshold - MS, None), Decision::Continue, "{what}");
            assert_eq!(check(threshold, None), Decision::Yield, "{what}");
            // 前の譲りからしきいに届かない間は続け、届いたら譲る
            assert_eq!(
                check(threshold, Some(t0 + MS)),
                Decision::Continue,
                "{what}"
            );
            assert_eq!(check(threshold, Some(t0)), Decision::Yield, "{what}");
        }
    }

    // 走り続ける呼び出しは、最初の検査で譲らなかったら、そこから `yield_interval` たった検査で譲る（起点が古くても、
    // このスレッドが古い起点で譲ったばかりなら同じ）。エポックの間隔が
    // `yield_interval` より短い構成（CPU の上限が小さい）で検査が何度来ても、測り始めは最初の検査のまま
    #[test]
    fn b1293_a_heavy_callback_yields_one_interval_after_the_first_check() {
        for (cpu_ms, yield_us) in [(100, 1_000), (100, 10_000), (2, 1_000), (20, 10_000)] {
            let l = limits(cpu_ms, yield_us);
            for stale in [Duration::ZERO, Duration::from_secs(1)] {
                let what = format!("{cpu_ms} ms, {yield_us} us, stale: {stale:?}");
                let start = Instant::now();
                let mut m = meter(start, &l);
                let first = start + stale + l.tick;
                let mut now = first;
                // 古い起点の譲りはしたばかりなので、最初の検査では譲らない
                set_stale_yield(Some(first));
                // スレッドの CPU 時間は進めない（譲りは実時間で決まり、CPU の上限には当たらない）
                let cpu = Some(Duration::from_secs(3));
                while now - first + l.tick / 2 < l.yield_interval {
                    let d = decide(&mut m, &l, now, cpu, None);
                    assert_eq!(d, Decision::Continue, "{what}, {:?}", now - first);
                    now += l.tick;
                }
                assert!(now > first, "{what}");
                let d = decide(&mut m, &l, now, cpu, None);
                assert_eq!(d, Decision::Yield, "{what}, {:?}", now - first);
                assert_eq!(now - first, l.yield_interval, "{what}");
            }
        }
        // 検査が 3 回以上来る構成を含む
        assert_eq!(limits(2, 1_000).tick, MS / 2);
    }

    // 最初の検査でも、CPU と実時間の上限では打ち切る（起点が古くて譲る番でも、上限が先）
    #[test]
    fn b1293_the_first_check_still_applies_the_limits() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        // 外部 I/O の前のコールバックが使った分を引き継いだ呼び出し
        for (used, expected) in [(98, Decision::Continue), (99, Decision::OutOfCpu)] {
            let mut m = meter(t0, &l);
            m.run = used * MS;
            m.rearm_wall(t0, Window::Callback);
            let d = decide(&mut m, &l, t0 + MS, None, None);
            assert_eq!(d, expected, "{used} ms used");
        }
        // 起点が 1 秒古くても、CPU の上限が譲りより先
        let mut m = meter(t0, &l);
        m.run = 90 * MS;
        set_stale_yield(None);
        let d = decide(&mut m, &l, t0 + Duration::from_secs(1), None, None);
        assert_eq!(d, Decision::OutOfCpu);
        // 起点は `slow_tick` 前までに引き直すので、普通の実時間の上限（1 秒）には最初の検査では届かない
        let mut m = meter(t0, &l);
        m.wall = SLOW_TICK;
        set_stale_yield(None);
        let d = decide(&mut m, &l, t0 + 20 * MS, None, None);
        assert_eq!(d, Decision::OutOfTime);
    }

    /// `run(n)` が `n` 回エポックをまたぐ（1 回ごとにホスト関数がエポックを進め、輪の戻りで検査が来る）ゲストを走らせ、譲った
    /// 回数と、起点から呼び出しが終わるまでの時間を返す。起点は `stale` だけ古い。専用スレッドは動かさないので、検査の数は
    /// 機械の速さに依らない
    fn yields_across_epochs(crossings: i32, yield_us: u64, stale: Duration) -> (u32, Duration) {
        use crate::wasm::capabilities::ModuleCapabilities;
        use crate::wasm::context::HttpContext;

        let config = config(Some(Metering::Clock), 10_000, yield_us);
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
        let module = wasmtime::Module::new(
            &engine,
            r#"(module (import "t" "advance" (func $advance))
                (func (export "run") (param i32)
                    (loop $l (if (local.get 0) (then
                        (call $advance)
                        (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
                        (br $l))))))"#,
        )
        .unwrap();
        let mut linker = wasmtime::Linker::new(&engine);
        linker
            .func_wrap("t", "advance", |caller: wasmtime::Caller<'_, HostState>| {
                caller.engine().increment_epoch()
            })
            .unwrap();
        let limits = Limits::new(&config);
        let ticker = Arc::new(Ticker {
            active: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            thread: OnceLock::new(),
            held: AtomicBool::new(false),
        });
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        install(&mut store, &limits, &ticker);
        let instance =
            futures::executor::block_on(linker.instantiate_async(&mut store, &module)).unwrap();
        let run = instance
            .get_typed_func::<i32, ()>(&mut store, "run")
            .unwrap();

        arm(&mut store, &limits, Window::Lifecycle).unwrap();
        let meter = &mut store.data_mut().meter;
        let start = meter.armed_at.checked_sub(stale).expect("uptime");
        (meter.armed_at, meter.counted_to) = (start, start);
        let mut call = std::pin::pin!(run.call_async(&mut store, crossings));
        let mut cx = Context::from_waker(Waker::noop());
        let mut yields = 0u32;
        loop {
            match call.as_mut().poll(&mut cx) {
                Poll::Ready(r) => break r.unwrap(),
                Poll::Pending => yields += 1,
            }
        }
        (yields, start.elapsed())
    }

    /// 起点が新しい呼び出しの譲りの回数。始めてから終わるまでに 10 ms 以上かかった回（機械の止まり）は、検査の時に起点が
    /// 古くなっていたかもしれないので捨てる（10 ms より短く終わった回は、どの検査でも起点の古さが 10 ms より短い）
    fn yields_from_a_fresh_start(crossings: i32, yield_us: u64) -> u32 {
        for _ in 0..100 {
            set_stale_yield(None);
            let (yields, took) = yields_across_epochs(crossings, yield_us, Duration::ZERO);
            if took < SLOW_TICK {
                return yields;
            }
        }
        panic!("no call finished within {SLOW_TICK:?}");
    }

    // 実物の呼び出し: 起点が新しければ、エポックを 1 回またぐだけの軽いコールバックは 1 度も譲らない。起点が 1 秒古ければ、
    // 最初の検査で 1 度譲る
    #[test]
    fn b1293_a_light_guest_crossing_an_epoch_yields_only_for_a_stale_start() {
        for yield_us in [1_000, 1] {
            let yields = yields_from_a_fresh_start(1, yield_us);
            assert_eq!(yields, 0, "{yield_us} us");
        }
        // エポックを続けてまたぐコールバックは、2 回目の検査から譲る（`yield_interval` がエポックの間隔の下限より短いので、
        // 検査の間の時間に依らない）
        assert_eq!(yields_from_a_fresh_start(4, 1), 3);
        for yield_us in [1_000, 1] {
            set_stale_yield(None);
            let (yields, _) = yields_across_epochs(1, yield_us, Duration::from_secs(1));
            assert_eq!(yields, 1, "{yield_us} us, stale");
        }
    }

    // 外部 I/O を待ったあと（B-56）は実時間の上限だけを測り直し、CPU は引き継ぐ
    #[test]
    fn rearming_the_wall_limit_keeps_the_cpu_used() {
        let l = limits(100, 1_000);
        let t0 = Instant::now();
        let mut m = meter(t0, &l);
        assert_eq!(decide(&mut m, &l, t0 + MS, None, None), Decision::Continue);
        let t1 = t0 + Duration::from_secs(5);
        m.rearm_wall(t1, Window::Callback);
        assert_eq!(decide(&mut m, &l, t1 + MS, None, None), Decision::Continue);
        assert_eq!(m.run, 2 * MS);
        m.arm(t1, Window::Callback, &l);
        assert_eq!(m.run, Duration::ZERO);
    }

    // 起動時のコールバックは CPU の上限が 10 倍（実時間の上限は約 60 秒）
    #[test]
    fn startup_callbacks_get_ten_times_the_budget() {
        let l = limits(10, 1_000);
        let t0 = Instant::now();
        let c0 = Duration::from_secs(1);
        let mut m = Meter::default();
        m.arm(t0, Window::Lifecycle, &l);
        assert_eq!(
            decide(&mut m, &l, t0 + MS, Some(c0), None),
            Decision::Continue
        );
        let d = decide(&mut m, &l, t0 + 60 * MS, Some(c0 + 50 * MS), None);
        assert_eq!(d, Decision::Yield);
        let d = decide(&mut m, &l, t0 + 120 * MS, Some(c0 + 99 * MS), None);
        assert_eq!(d, Decision::OutOfCpu);
        // 上限を入れる前のストアは最初の検査で止まる
        let mut fresh = Meter::default();
        assert_eq!(decide(&mut fresh, &l, t0, None, None), Decision::OutOfCpu);
    }

    // スレッドの CPU 時間を読めるときは、検査の間に CPU が進んだぶんだけを数える（CPU を取り合う負荷の下で、他の
    // スレッドが走っていた時間を数えない）。区間の最初の検査だけは CPU の起点が無いので実時間（エポック 1 つ分まで）
    #[test]
    fn the_cpu_clock_does_not_count_the_time_other_threads_ran() {
        let l = limits(10, 1_000);
        let t0 = Instant::now();
        let c0 = Duration::from_secs(3);
        let mut m = meter(t0, &l);
        assert_eq!(
            decide(&mut m, &l, t0 + MS / 4, Some(c0), None),
            Decision::Continue
        );
        assert_eq!(m.run, MS / 4);
        // 実時間で 40 ms のあいだ、このスレッドは 2 ms しか走れなかった（譲る判断は実時間の区間で行う）
        let d = decide(&mut m, &l, t0 + 40 * MS, Some(c0 + 2 * MS), None);
        assert_eq!(d, Decision::Yield);
        assert_eq!(m.run, MS / 4 + 2 * MS);
        // 譲っている間に他の要求が 50 ms 使い、再開してから 1 ms 走った
        let at = t0 + 100 * MS;
        let back = Some(Resumed {
            owner: 0,
            at,
            cpu: Some(c0 + 52 * MS),
        });
        let d = decide(&mut m, &l, at + MS, Some(c0 + 53 * MS), back);
        assert_eq!(d, Decision::Yield);
        assert_eq!(m.run, MS / 4 + 3 * MS);
        // 上限は CPU 時間で効く
        let d = decide(&mut m, &l, at + 2 * MS, Some(c0 + 60 * MS), back);
        assert_eq!(d, Decision::OutOfCpu);
    }

    // 呼び出しを始めてからゲストが走り出すまでの間（インスタンスの枠を待つ等）に同じスレッドで再開した他のゲストの
    // 記録は使わない
    #[test]
    fn a_resume_of_another_guest_is_not_taken_for_ours() {
        let t0 = Instant::now();
        let ours = meter(t0, &limits(100, 1_000));
        let theirs = Resumed {
            owner: ours.id().wrapping_add(1),
            at: t0 + MS,
            cpu: Some(Duration::ZERO),
        };
        RESUMED.with(|c| c.set(Some(theirs)));
        assert!(resumed_by(&ours).is_none());
        let mine = Resumed {
            owner: ours.id(),
            ..theirs
        };
        RESUMED.with(|c| c.set(Some(mine)));
        assert!(resumed_by(&ours).is_some());
        RESUMED.with(|c| c.set(None));
    }

    #[cfg(unix)]
    #[test]
    fn the_thread_cpu_time_advances_with_work() {
        let a = thread_cpu_time().expect("CLOCK_THREAD_CPUTIME_ID");
        let mut x = 0u64;
        let until = Instant::now() + 5 * MS;
        while Instant::now() < until {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let b = thread_cpu_time().expect("CLOCK_THREAD_CPUTIME_ID");
        assert!(b > a, "{a:?} -> {b:?} ({x})");
    }

    // B-540: macOS の専用スレッドの短い待ち。同じタイマーを続けて使え（発火したら消える）、求めた時間より早くは戻らない
    #[cfg(target_os = "macos")]
    #[test]
    fn the_critical_timer_sleeps_repeatedly() {
        let timer = CriticalTimer::new().expect("kqueue");
        let started = Instant::now();
        for _ in 0..3 {
            timer.sleep(MS).expect("kevent");
        }
        assert!(started.elapsed() >= 3 * MS, "{:?}", started.elapsed());
    }

    /// 終わらないゲストを、この OS の既定の計り方で 1 回走らせ、譲った回数を返す（`max_execution_time_ms` で打ち切られることも
    /// 確かめる）。エンジンも上限も同じ設定から製品と同じ形で作る（B-634: 以前は素の `wasmtime::Config` で、既定が `fuel` の
    /// OpenBSD・NetBSD では燃料の無いストアに上限を入れられず、OpenBSD ではファイバーのスタックが `MAP_STACK` でなかった）
    fn endless_guest_yields() -> u32 {
        use crate::wasm::capabilities::ModuleCapabilities;
        use crate::wasm::context::HttpContext;

        // `clock`: CPU の上限 25 ms・1 ms ごとに譲る（最初の検査〈約 6 ms〉では譲らないので、譲るのは残りの約 18 ms の間）。`fuel`: 燃料は実時間に合わせていない（約 1M で 1 ms はネイティブのコードの
        // 目安で、Pulley はその何分の 1 かの速さ）。20 ms 分の燃料では、混んだ NetBSD のゲストで使い切る前に実時間の上限
        // （`fuel_ticks` × 100 ms = 1 秒）に掛かった（`Interrupt`）。燃料 1M・5 万ごとに譲る（譲る回数は同じ約 20 回）
        let config = match resolve(&config(None, 25, 1_000)) {
            Metering::Clock => config(None, 25, 1_000),
            Metering::Fuel => config(None, 1, 50),
        };
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
        let module = wasmtime::Module::new(
            &engine,
            r#"(module (func (export "spin") (loop $l (br $l))))"#,
        )
        .unwrap();
        let limits = Limits::new(&config);
        let ticker = spawn_ticker(&engine, &limits).unwrap();
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        install(&mut store, &limits, &ticker);
        let instance = futures::executor::block_on(
            wasmtime::Linker::new(&engine).instantiate_async(&mut store, &module),
        )
        .unwrap();
        let spin = instance
            .get_typed_func::<(), ()>(&mut store, "spin")
            .unwrap();

        ticker.wake();
        arm(&mut store, &limits, Window::Callback).unwrap();
        let started = Instant::now();
        let mut call = std::pin::pin!(spin.call_async(&mut store, ()));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut yields = 0u32;
        let r = loop {
            match call.as_mut().poll(&mut cx) {
                Poll::Ready(r) => break r,
                Poll::Pending => yields += 1,
            }
        };
        let e = r.expect_err("an endless guest must be cut");
        assert_eq!(
            e.downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::OutOfFuel),
            "{e:#}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        yields
    }

    /// `clock`: 終わらないゲストは最初の検査（`slow_tick` 後）で見つかり、そのあと約 1 ms ごとに譲りながら走り、
    /// `max_execution_time_ms` で打ち切られる（`OutOfFuel`。エポックを進める専用スレッドを本当に動かす）。
    /// `fuel`（Pulley の構成の既定）: 燃料 `yield_interval_us` × 1,000 ごとに譲り、燃料が尽きて打ち切られる（`OutOfFuel`）。
    ///
    /// B-540: 譲った回数の下限（5 回）は 3 回まで試す。直した後の GitHub の macOS のランナー（3 vCPU）で、単独では 6〜12 回だが、
    /// 全部の単体試験と並べると専用スレッドが CPU をもらえずにエポックが飛び、全体の実行 3 回のうち 1 回が 4 回だった。下限は
    /// 緩めない。待ちが粗いティッカー（B-533 の Windows・B-540 の macOS の park）は 2〜4 回で、どの回も届かない
    #[test]
    fn an_endless_guest_yields_and_is_cut_by_the_cpu_budget() {
        // B-808: 機械の止まりが実時間の上限（1 秒）を越えると、CPU の上限でなく時間切れで打ち切る。上限の半分以上の
        // 止まりを見た試行だけやり直す
        crate::test_timing::retry_on_stall(Duration::from_millis(500), || {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let yields = endless_guest_yields();
                if yields >= 5 {
                    return;
                }
                seen.push(yields);
            }
            panic!("the guest must yield about every millisecond: {seen:?}");
        });
    }

    // F-329: 上限を入れるたびに、眠っている専用スレッドを起こす（段を続けて呼ぶ `call_chain` が段の間に入れ直すとき、
    // 前の段の間に専用スレッドが眠っていても、次の段の締切を `slow_tick` ごとに検査できる）
    #[test]
    fn arming_wakes_the_ticker() {
        use crate::wasm::capabilities::ModuleCapabilities;
        use crate::wasm::context::HttpContext;

        // 専用スレッドを起こすのは `clock` だけ（B-634: OpenBSD・NetBSD の既定は `fuel`）
        let config = config(Some(Metering::Clock), 20, 1_000);
        let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
        let limits = Limits::new(&config);
        let ticker = Arc::new(Ticker {
            active: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            thread: OnceLock::new(),
            held: AtomicBool::new(false),
        });
        let mut store = Store::new(
            &engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        install(&mut store, &limits, &ticker);
        arm(&mut store, &limits, Window::Callback).unwrap();
        assert!(ticker.active.load(Ordering::Relaxed));
        ticker.active.store(false, Ordering::Relaxed);
        rearm_wall(&mut store, &limits, Window::Callback);
        assert!(ticker.active.load(Ordering::Relaxed));
    }

    #[test]
    fn resume_yields_once_and_records_the_resume() {
        RESUMED.with(|c| c.set(None));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut r = Resume {
            owner: 7,
            yielded: false,
        };
        assert!(Pin::new(&mut r).poll(&mut cx).is_pending());
        assert!(RESUMED.with(Cell::get).is_none());
        let before = Instant::now();
        assert!(Pin::new(&mut r).poll(&mut cx).is_ready());
        let got = RESUMED.with(Cell::get).expect("recorded");
        assert_eq!(got.owner, 7);
        assert!(got.at >= before);
        assert_eq!(got.cpu.is_some(), cfg!(unix));
        RESUMED.with(|c| c.set(None));
    }
}
