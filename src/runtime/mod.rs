//! カスタム io_uring ランタイム
//!
//! 自前の io_uring 実装（と readiness reactor）によるランタイムモジュール（F-28 で外部ランタイムから置き換えた）。
//!
//! ## 設計方針
//!
//! - **ライブラリは最小限**: `libc`（既存依存）と `bytes`（既存依存）のみ使用
//! - **ゼロコピー**: bytes クレートを活用してホットパスでのコピーを排除
//! - **ホットパスでのメモリアロケーション禁止**: 既存のバッファプールを最大限活用
//! - **ホットパスでの同期呼び出し禁止**: 全 I/O は非同期
//! - **io_uring IORING_REGISTER_RESTRICTIONS**: 許可オペコードを制限してセキュリティ強化
//! - **スレッドごとに io_uring リングを持つ** thread-per-core 設計
//!
//! ## モジュール構成
//!
//! - `buf` - IoBuf/IoBufMut トレイト（バックエンド共有）
//! - `io` - I/O トレイト・File（バックエンド共有）
//! - `offload` - ブロッキング処理のワーカースレッド退避（バックエンド共有）
//! - `uring` - io_uring バックエンド（`veil_rt_uring`）:
//!   - `ring` - io_uring リング管理（setup/enter/register、SQE/CQE raw 操作）
//!   - `executor` - シングルスレッド非同期エグゼキュータ
//!   - `tcp` - 非同期 TcpListener/TcpStream
//!   - `timer` - タイムアウト管理
//!   - `splice` - splice(2) 経由のゼロコピー転送
//!
//! バックエンドの選択は build.rs が発行する cfg（`veil_rt_uring` /
//! `veil_rt_reactor`）で行い、`runtime::tcp` 等の公開パスはどちらの
//! バックエンドでも不変に保つ（F-120）。`veil_rt_reactor`（Linux では
//! `--features epoll`）は readiness ベースの `reactor` バックエンドへ切り替える
//! （Phase 2。poller は現状 epoll のみ、kqueue は Phase 4 で追加予定）。

pub mod buf;
/// 上流ホスト名の非同期解決（B-107: 同期 getaddrinfo をイベントループから外す）。
pub mod dns;
/// クロスプラットフォームな FD/ソケットハンドル型（F-125、Windows 対応）。
///
/// `pub`（`pub(crate)` ではない）にする理由は `handle.rs` のモジュール doc 参照
/// （`private_bounds`/`private_interfaces` lint 回避）。
pub mod handle;
pub mod io;
pub mod offload;
// L4 UDP プロキシ専用の汎用 UDP ソケット（F-124）。`l4-proxy` feature でのみ使用するため
// dead_code 警告を避けるべくゲートする。
#[cfg(feature = "l4-proxy")]
pub mod udp;

// B-729: 試験用。スレッドの終わりのスレッドローカルの破棄の順を両方とも作る
#[cfg(test)]
pub(crate) mod exit_order;

#[cfg(veil_rt_reactor)]
mod reactor;
#[cfg(veil_rt_uring)]
mod uring;
// io_uring が使えないときの epoll 版への切り替え（F-237）
#[cfg(veil_rt_uring)]
pub mod fallback;

#[cfg(veil_rt_reactor)]
pub use reactor::{executor, tcp, timer};
// splice(2) は Linux 専用。BSD（kqueue reactor）では `runtime::splice` パス自体を提供せず、
// 消費側（L4 / kTLS proxy）が `cfg(target_os = "linux")` でバッファプール経由の
// read/write 転送へフォールバックする（F-120 設計 3.3 節）。
#[cfg(all(veil_rt_reactor, target_os = "linux"))]
pub use reactor::splice;
// sendfile(2) は FreeBSD 専用（F-141）。`splice` と同じ理由で他プラットフォームには
// `runtime::sendfile` パス自体を提供しない。
#[cfg(all(veil_rt_reactor, target_os = "freebsd"))]
pub use reactor::sendfile;
// 上流の HTTP/2（B-833）と HTTP/1.1 の上流への要求の本文（B-911）が、書き込みのフューチャを確保なしで持ち回るために
// 型を名指しする
#[cfg(veil_aio)]
pub(crate) use reactor::aio::AioWriteFuture;
#[cfg(veil_rt_uring)]
pub use uring::{executor, ring, splice, tcp, timer};
// udp_recv/udp_send は HTTP/3 io_uring 送受信専用（crate::udp を参照）。http3 無効時は
// 消費者（http3_server）ごと除外されるため、モジュールも http3 ゲートする。
#[cfg(all(veil_rt_uring, feature = "http3"))]
pub use uring::{udp_recv, udp_send};

// 公開 API の再エクスポート
pub use buf::{IoBuf, IoBufMut};
pub use executor::{spawn, yield_now, Executor, TaskPool};
// 使い回す Wasm のインスタンスの Drop だけが使う（B-1152）
#[cfg(feature = "wasm")]
pub(crate) use executor::spawn_or_drop;
// reactor の HTTP/3 のメインループだけが使う、イベントを見ない譲り（B-610）
#[cfg(all(veil_rt_reactor, feature = "http3"))]
pub(crate) use executor::yield_to_ready_tasks_without_reaping;
#[cfg(veil_rt_uring)]
pub use ring::IoUring;
pub use tcp::{TcpListener, TcpStream};
pub use timer::{sleep, timeout, Elapsed};
#[cfg(feature = "l4-proxy")]
pub use udp::UdpSocket;

/// 現在のスレッドにランタイムドライバ（io_uring リング、または reactor の poller）が
/// 初期化済みかを判定する、バックエンド中立な API。
///
/// `runtime::offload`（F-29）が、ドライバのあるワーカースレッドでは非同期待機を、
/// ドライバの無いコンテキスト（単体テスト等）では同期インライン実行をするための
/// 分岐に使う。
#[cfg(veil_rt_uring)]
pub fn has_driver() -> bool {
    executor::has_ring()
}

/// `has_driver` の reactor 版（epoll poller の初期化有無で判定する）。
#[cfg(veil_rt_reactor)]
pub fn has_driver() -> bool {
    executor::has_driver()
}

use std::future::Future;

// ====================
// デフォルトリングエントリ数
// ====================

/// デフォルトの io_uring リングエントリ数（2 の冪数）
pub const DEFAULT_RING_ENTRIES: u32 = 4096;

// ====================
// ランタイム設定
// ====================

/// ランタイム設定
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// io_uring リングエントリ数（デフォルト: 4096）
    pub ring_entries: u32,
    /// SQPOLL 有効化（カーネルがSQを自動ポーリング）
    pub sqpoll: bool,
    /// SQPOLL スレッドのアイドルタイムアウト（ミリ秒）
    pub sqpoll_idle_ms: u32,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            ring_entries: DEFAULT_RING_ENTRIES,
            sqpoll: false,
            sqpoll_idle_ms: 2000,
        }
    }
}

// ====================
// スレッドランタイム起動
// ====================

/// 現在のスレッドでランタイムを初期化して Future を実行する
///
/// 単一スレッドのランタイムを作り、Future を完了まで駆動する。
///
/// # 使用例
///
/// ```rust,ignore
/// runtime::block_on(async move {
///     // io_uring を使った非同期処理
/// });
/// ```
pub fn block_on<F, R>(future: F) -> R
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    block_on_with_config(future, &RuntimeConfig::default())
}

/// スレッドを終える前に、残っているタスクを破棄する（B-118）。
///
/// graceful shutdown の待ちが切れて接続タスクが残っていると、スレッドローカルの破棄の中でタスクが drop され、破棄済みの
/// スレッドローカルに触れて panic（abort）するため。`block_on` も抜けるときに呼ぶ（2 回目は何もしない）。
pub fn shutdown_thread() {
    executor::shutdown_tasks(std::time::Duration::from_millis(500));
}

/// capability mode（FreeBSD capsicum）セーフなスリープ。
///
/// FreeBSD の capability mode（`cap_enter(2)`）下では `std::thread::sleep` が内部で
/// 使う `clock_nanosleep(CLOCK_MONOTONIC)` が `ECAPMODE`（os error 94）で失敗し、
/// std 内部のアサーションで panic する（F-123 の VM 検証で発見）。設定/TLS リロード
/// 等の背景監視スレッドと、ワーカーの終了のときの FreeBSD の AIO の回収（B-730）は capability mode 内でも眠るため、capsicum セーフ
/// な `select(2)` タイムアウト（fd 集合なし = 権利不要）で代替する。他 OS では
/// `std::thread::sleep` に委譲し挙動を変えない。
// 理由付き allow: 非 FreeBSD 経路は従来どおり std スリープ（イベントループ外の
// 背景スレッド用ラッパ）。
#[allow(clippy::disallowed_methods)]
pub(crate) fn cap_safe_sleep(dur: std::time::Duration) {
    #[cfg(target_os = "freebsd")]
    {
        let mut tv = libc::timeval {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_usec: dur.subsec_micros() as libc::suseconds_t,
        };
        loop {
            let ret = unsafe {
                libc::select(
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if ret >= 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
            // EINTR: FreeBSD の select は tv に残余時間を書き戻すため、そのまま継続。
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        std::thread::sleep(dur);
    }
}

/// 設定付きでランタイムを初期化して Future を実行する
pub fn block_on_with_config<F, R>(future: F, config: &RuntimeConfig) -> R
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    block_on_with_config_backend(future, config)
}

/// `block_on` を抜けるとき（panic の巻き戻しも）、残ったタスクをスレッドローカルが生きているうちに片付ける（B-118・B-1152。
/// 受け口の受け取りのタスクは常駐するので、`shutdown_thread` を呼ばないスレッドでも残る。次の `block_on` の
/// `init_executor` でどのみち捨てられる）
struct DropTasks;

impl Drop for DropTasks {
    fn drop(&mut self) {
        shutdown_thread();
    }
}

/// バックエンド依存の `block_on_with_config` 実装（io_uring 版）。
///
/// `ring::IORING_SETUP_SQPOLL` 等、io_uring 固有のセットアップはここに閉じ込め、
/// reactor バックエンド追加時（Phase 2）はここに同名の reactor 版を追加する
/// （`config.ring_entries` / `config.sqpoll` は reactor では無視する契約）。
#[cfg(veil_rt_uring)]
fn block_on_with_config_backend<F, R>(future: F, config: &RuntimeConfig) -> R
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    // io_uring フラグを構築
    let mut flags = 0u32;
    if config.sqpoll {
        flags |= ring::IORING_SETUP_SQPOLL;
    }

    // スレッドローカル io_uring リングを初期化
    executor::init_ring(config.ring_entries, flags).expect("Failed to initialize io_uring ring");

    // スレッドローカルエグゼキュータを初期化
    executor::init_executor();

    let _drop_tasks = DropTasks;

    // spawn() と同じスレッドローカルエグゼキュータ（同一キュー）上で実行する。
    // 別途 Executor::new() で作ったエグゼキュータを使うと、spawn() されたタスクが
    // スレッドローカル側のキューに積まれて永遠にポーリングされない（接続を accept
    // しても handle_connection が動かず応答できなくなる）。
    let exec = executor::current_executor();
    exec.block_on(future)
}

/// バックエンド依存の `block_on_with_config` 実装（reactor 版）。
///
/// `config.ring_entries` / `config.sqpoll` は reactor では無視する（io_uring 固有設定の
/// ため）。poller（epoll インスタンス）の初期化のみ行う。
#[cfg(veil_rt_reactor)]
fn block_on_with_config_backend<F, R>(future: F, _config: &RuntimeConfig) -> R
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    executor::init_reactor().expect("Failed to initialize reactor poller (epoll_create1)");
    executor::init_executor();
    let _drop_tasks = DropTasks;

    let exec = executor::current_executor();
    exec.block_on(future)
}

// ====================
// time モジュール
// ====================

/// 時間関連ユーティリティ（`sleep`・`timeout`・`Instant`）
pub mod time {
    // timer モジュールの sleep/timeout/Elapsed を re-export
    pub(crate) use super::timer::timeout_tick;
    pub use super::timer::{
        coarse_now, expire_idle_timeouts, sleep, timeout, timeout_idle, Elapsed, Sleep,
    };
    pub use std::time::Duration;

    /// これ以上の期限（`sleep`・`timeout`）は、直近の park の終わりの時刻（[`coarse_now`]）から数える。短い期限は、作るときに
    /// 正確な時刻を読む。両方のバックエンドの `Sleep::new` が使う。
    ///
    /// 粗い時計から数えると、park の後、待ちを始めるまでにワーカーが走れなかった分だけ早く切れる。1 秒の期限では、1 秒止まった
    /// 直後の待ちがすぐ切れて、偽の 408・504 になった（B-982。以前の下限は 1 秒）。
    ///
    /// 上げるときは、要求の経路の既定の期限が 1 つも下回らないことを確かめる（待ちごとに時計の読みが足される。最も短い既定は
    /// API のクライアントとメッシュの上流への接続の 5 秒。`pool.rs` の `const` の `assert!` と `b982_` の単体が見る）。
    /// 期限でなく周期の見回りなら、短くても `Sleep::tick`・`timeout_tick` を使う
    pub(crate) const COARSE_CLOCK_MIN: Duration = Duration::from_secs(5);
}

// B-982・B-983: ワーカーが走れなかった後の期限（全部のバックエンド）
#[cfg(test)]
mod late_worker_tests;

#[cfg(test)]
mod tests {
    use super::time::Duration;

    /// B-729: このスレッドのドライバ（io_uring のリング・reactor の poller）と実行器を用意する。io_uring を作れない環境
    /// では false
    fn b729_init_driver() -> bool {
        #[cfg(veil_rt_uring)]
        {
            if super::executor::init_ring(8, 0).is_err() {
                eprintln!("io_uring unavailable; skipping");
                return false;
            }
        }
        #[cfg(veil_rt_reactor)]
        super::executor::init_reactor().expect("reactor");
        super::executor::init_executor();
        true
    }

    /// B-1129: `block_on` を抜けたスレッドの粗い時計は止まらない（残ると、抜けた後にライブラリの利用者が呼ぶ
    /// `is_ejected`・`select` で、排除が解けない）
    #[test]
    // 理由付き allow: テストは sleep を使用してよい（データプレーン非経由）。
    #[allow(clippy::disallowed_methods)]
    fn b1129_coarse_clock_advances_after_block_on() {
        if !b729_init_driver() {
            return;
        }
        // park を 1 度通して、起床の時刻を置かせる
        super::block_on(async { super::time::sleep(Duration::from_millis(1)).await });
        let before = super::time::coarse_now();
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            super::time::coarse_now() > before,
            "the coarse clock stopped after block_on"
        );
    }

    /// B-729: 待ちの op（io_uring は読みの SQE、reactor は読めるのを待つ登録）を持った読みの Future を、スレッドの終わり
    /// までスレッドローカルに持たせても、スレッドは abort せずに終わる（op の表・リングが先に破棄されていたら、取り消さずに
    /// バッファを漏らす。保持が先 = 表が先に破棄される順で、直す前の io_uring は abort した）
    #[cfg(unix)]
    fn b729_pending_read() -> Option<(
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<usize>>>>,
        std::os::unix::net::UnixStream,
    )> {
        use std::os::unix::io::IntoRawFd as _;
        if !b729_init_driver() {
            return None;
        }
        let (a, b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        a.set_nonblocking(true).expect("nonblocking");
        // SAFETY: socketpair が返した所有 fd を一度だけ移す
        let stream = unsafe { super::tcp::TcpStream::from_raw_fd(a.into_raw_fd()) };
        let mut read: std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<usize>>>> =
            Box::pin(async move {
                let mut stream = stream;
                let (res, _buf) = super::io::AsyncReadRent::read(&mut stream, vec![0u8; 64]).await;
                res
            });
        let waker = futures::task::noop_waker();
        assert!(read
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending());
        Some((read, b))
    }
    #[cfg(unix)]
    crate::runtime::exit_order::exit_order_tests!(
        b729_pending_read_at_thread_exit,
        b729_pending_read
    );

    /// B-729: スレッドの終わりの破棄の中から `shutdown_thread` を呼んでも（`tokio` 互換の層の `DriverGuard`・`Runtime`
    /// の drop）、スレッドは abort せずに終わる（実行器の状態が先に破棄されていたら落とすタスクは無い。io_uring は、
    /// park のタイマー〈`ARMED_TIMER`〉と op の表が先に破棄されていたら取り消しも完了の待ちもしない。保持が先 = それらが
    /// 先に破棄される順で、直す前は abort した）。先に 1 ms 眠る `block_on` を回し、io_uring は park がカーネルの
    /// TIMEOUT をアームする（`ARMED_TIMER` と op の表を保持より後に使う。使わないままだと、破棄の中で初めて使われて
    /// 作られるだけで、`shutdown_tasks` のその 3 か所〈`ARMED_TIMER`・待ちの条件の op の表・`leak_detached_guards`〉を
    /// 戻しても赤にならない）
    fn b729_shutdown_in_drop() -> Option<crate::runtime::exit_order::OnDrop<fn()>> {
        if !b729_init_driver() {
            return None;
        }
        super::block_on(async { super::time::sleep(Duration::from_millis(1)).await });
        super::spawn(std::future::pending::<()>());
        Some(crate::runtime::exit_order::OnDrop::new(
            super::shutdown_thread as fn(),
        ))
    }
    crate::runtime::exit_order::exit_order_tests!(
        b729_shutdown_thread_at_thread_exit,
        b729_shutdown_in_drop
    );

    /// B-729: スレッドの終わりの破棄の中でドライバの有無を見ても（`tokio::net` の `IoSourceRef` の drop）、スレッドは
    /// abort せずに終わる（ドライバのスレッドローカルが先に破棄されていたら「無い」。保持が先で、直す前は abort した）
    fn b729_has_driver_in_drop() -> Option<crate::runtime::exit_order::OnDrop<fn()>> {
        if !b729_init_driver() {
            return None;
        }
        assert!(super::has_driver());
        fn look() {
            let _ = super::has_driver();
        }
        Some(crate::runtime::exit_order::OnDrop::new(look as fn()))
    }
    crate::runtime::exit_order::exit_order_tests!(
        b729_has_driver_at_thread_exit,
        b729_has_driver_in_drop
    );

    /// B-1152: ドライバのある新しいスレッドで `f` を走らせる。スレッドは普通に終わる（abort しない）
    fn b1152_on_a_thread(f: impl FnOnce() + Send + 'static) {
        std::thread::spawn(move || {
            if b729_init_driver() {
                f();
            }
        })
        .join()
        .expect("the thread ends normally");
    }

    /// B-1152: 終わらないタスクを残す。落ちるときに `spawn` し、`dropped` に数える
    fn b1152_leave_a_task(dropped: &std::rc::Rc<std::cell::Cell<u32>>) {
        let dropped = dropped.clone();
        let on_drop = crate::runtime::exit_order::OnDrop::new(move || {
            super::spawn(async {});
            dropped.set(dropped.get() + 1);
        });
        super::spawn(async move {
            let _on_drop = on_drop;
            std::future::pending::<()>().await
        });
    }

    /// B-1152: `block_on` が戻った時点で、残ったタスクは落ちている（スレッドローカルの破棄の中まで残さない）
    #[test]
    fn b1152_block_on_drops_the_tasks_left() {
        b1152_on_a_thread(|| {
            let dropped = std::rc::Rc::new(std::cell::Cell::new(0));
            let d = dropped.clone();
            super::block_on(async move {
                b1152_leave_a_task(&d);
                super::yield_now().await;
                assert_eq!(d.get(), 0);
            });
            assert_eq!(dropped.get(), 1);
        });
    }

    /// B-1152: 主の Future の panic が `block_on` を抜けるときも同じ
    #[test]
    fn b1152_a_panic_out_of_block_on_drops_the_tasks_left() {
        b1152_on_a_thread(|| {
            let dropped = std::rc::Rc::new(std::cell::Cell::new(0));
            let d = dropped.clone();
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::block_on(async move {
                    b1152_leave_a_task(&d);
                    super::yield_now().await;
                    assert_ne!(d.get(), 0, "the main future fails (expected by this test)");
                })
            }));
            assert!(ended.is_err());
            assert_eq!(dropped.get(), 1);
        });
    }

    /// B-1152: `block_on` の外で残したタスクが落ちるときに `spawn` しても、次の `block_on` は二重の借用で panic しない
    #[test]
    fn b1152_init_executor_drops_tasks_that_spawn() {
        b1152_on_a_thread(|| {
            let dropped = std::rc::Rc::new(std::cell::Cell::new(0));
            b1152_leave_a_task(&dropped);
            let d = dropped.clone();
            super::block_on(async move { assert_eq!(d.get(), 1) });
            assert_eq!(dropped.get(), 1);
        });
    }

    /// B-610: `yield_now` を回し続けるタスクがいても、譲った時点で期限の過ぎたタイマーで起きるタスクは、`yield_now` が
    /// 戻るまでに走る（両バックエンド。修正の前の io_uring は列が空になるまで park せず、タイマーを起こさなかった。
    /// reactor は `EVENT_INTERVAL` 回の poll の後まで見なかった）
    #[test]
    fn b610_yield_now_fires_expired_timers() {
        #[cfg(veil_rt_uring)]
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping b610_yield_now_fires_expired_timers");
            return;
        }
        super::block_on(async {
            let fired = std::rc::Rc::new(std::cell::Cell::new(false));
            let f = fired.clone();
            super::spawn(async move {
                super::time::sleep(Duration::from_millis(1)).await;
                f.set(true);
            });
            // 眠るタスクをタイマーへ載せてから、期限を過ぎさせる
            super::yield_now().await;
            // 理由付き allow: 試験のスレッドを止めて期限を過ぎさせるだけ（データプレーン外）
            #[allow(clippy::disallowed_methods)]
            std::thread::sleep(Duration::from_millis(5));
            let mut yields = 0u32;
            while !fired.get() && yields < 1000 {
                super::yield_now().await;
                yields += 1;
            }
            assert_eq!(
                yields,
                1,
                "the task of an expired timer must run before the first yield_now returns (fired: {})",
                fired.get()
            );
        });
    }

    /// B-610: `yield_now` を回し続けるタスクがいても、譲った時点で届いていた I/O（読み取り可能）を待つタスクは、
    /// `yield_now` が戻るまでに走る（両バックエンド。修正の前の io_uring は待ちの SQE を `SUBMIT_INTERVAL` 回まで
    /// 提出せず、完了も刈り取らなかった）
    #[cfg(unix)]
    #[test]
    fn b610_yield_now_delivers_io_completions() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        #[cfg(veil_rt_uring)]
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping b610_yield_now_delivers_io_completions");
            return;
        }
        let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        super::block_on(async move {
            let woke = std::rc::Rc::new(std::cell::Cell::new(false));
            let w = woke.clone();
            let fd = rx.as_raw_fd();
            super::spawn(async move {
                let _ = super::tcp::wait_readable_fd(fd).await;
                w.set(true);
            });
            // 待つタスクに待ちを置かせてから（io_uring は POLL_ADD の SQE を積むだけ）、読めるようにする
            super::yield_now().await;
            (&tx).write_all(b"x").expect("write");
            let mut yields = 0u32;
            while !woke.get() && yields < 1000 {
                super::yield_now().await;
                yields += 1;
            }
            assert_eq!(
                yields,
                1,
                "a task woken by I/O must run before the first yield_now returns (woke: {})",
                woke.get()
            );
            drop(rx);
        });
    }

    /// B-610: park の前に張ったカーネルの TIMEOUT の完了を `yield_now` の刈り取りが受け取っても、次の park はタイマーの
    /// 期限で起きる（刈り取りが張った記録〈`ARMED_TIMER`〉を外さないと、次の park は完了済みの TIMEOUT を張ったままと
    /// 見て張り直さず、ほかの完了が来るまで眠る。ここでは 2 秒後の番犬まで）
    ///
    /// 段取り: 眠るタスクの期限を載せたまま I/O を待って park し（park はその期限の TIMEOUT を張る）、期限より前に I/O で
    /// 起こす。書き手のスレッドが遅れて park が先に期限で起きると、この形にならない（眠るタスクの旗と待った長さで分かる）。そのときは
    /// 期限を延ばしてやり直し、3 回ともならなければ失敗にする。段取りの park は眠るタスクの期限で必ず起きるので、番犬は張らない
    /// （やり直した回の番犬が後で測る park を起こし、欠陥を隠さないように）。形になったら、期限の 2 倍を過ぎ、かつ旗が立つまで
    /// 譲り続ける（TIMEOUT の期限を過ぎ、譲りの刈り取りがタイマーを起こした。時間だけで区切ると、期限をまたいで試験のスレッドが
    /// 止められたとき、区切りを過ぎて戻った回は刈り取らずに抜ける。上限 5 秒）。最後に番犬を 1 つだけ張って、20ms 眠る
    #[cfg(veil_rt_uring)]
    #[test]
    fn b610_a_timeout_reaped_by_a_yield_does_not_disarm_the_next_park() {
        use std::cell::Cell;
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        use std::rc::Rc;
        use std::time::Instant;
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping the B-610 armed TIMEOUT test");
            return;
        }
        super::block_on(async move {
            for sleeper_ms in [30u64, 120, 480] {
                let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                // 5ms 後に rx を読めるようにする（park を TIMEOUT の期限より前に起こす）
                std::thread::spawn(move || {
                    // 理由付き allow: 試験の書き手のスレッドを止めるだけ（データプレーン外）
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(Duration::from_millis(5));
                    let _ = (&tx).write_all(b"x");
                });
                // 期限を載せたまま I/O を待って park する（park は眠るタスクの期限の TIMEOUT を張り、5ms で I/O に起こされる）
                let fired = Rc::new(Cell::new(false));
                let f = Rc::clone(&fired);
                super::spawn(async move {
                    super::time::sleep(Duration::from_millis(sleeper_ms)).await;
                    f.set(true);
                });
                let t = Instant::now();
                let _ = super::tcp::wait_readable_fd(rx.as_raw_fd()).await;
                // 期限まで起こされなかった（同じ park で期限と書き込みが重なった回も含む）なら、この形になっていない
                if fired.get() || t.elapsed() >= Duration::from_millis(sleeper_ms) {
                    eprintln!(
                        "B610 armed TIMEOUT: the write did not wake the park before the {sleeper_ms}ms deadline ({:?}); retrying with a longer deadline",
                        t.elapsed()
                    );
                    drop(rx);
                    continue;
                }
                // park しないまま、TIMEOUT の期限の 2 倍を過ぎ、かつ眠るタスクが走るまで譲り続ける（TIMEOUT の完了は譲りの
                // 刈り取りが受け取る）
                let t = Instant::now();
                let past = Duration::from_millis(sleeper_ms * 2);
                let limit = Duration::from_secs(5);
                while (t.elapsed() < past || !fired.get()) && t.elapsed() < limit {
                    super::yield_now().await;
                }
                assert!(
                    fired.get(),
                    "the {sleeper_ms}ms sleeper did not run while the test kept yielding for {:?}",
                    t.elapsed()
                );
                // 次の park は、この 20ms の期限の TIMEOUT を張って起きる。張らなかったときに試験を止めないよう、ここで番犬を
                // 1 つだけ張る（2 秒後に読めるようにする。待ち合わせない〈番犬の 2 秒を試験の時間にしない〉）
                let (dog_tx, dog_rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                std::thread::spawn(move || {
                    // 理由付き allow: 試験の番犬のスレッドを止めるだけ（データプレーン外）
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(Duration::from_secs(2));
                    let _ = (&dog_tx).write_all(b"x");
                });
                let dog = dog_rx.as_raw_fd();
                super::spawn(async move {
                    let _ = super::tcp::wait_readable_fd(dog).await;
                });
                let t = Instant::now();
                super::time::sleep(Duration::from_millis(20)).await;
                let slept = t.elapsed();
                assert!(
                    slept < Duration::from_secs(1),
                    "the park after a TIMEOUT reaped by a yield slept {slept:?} instead of 20ms (set up with the {sleeper_ms}ms sleeper)"
                );
                drop((rx, dog_rx));
                return;
            }
            panic!(
                "the write never woke the park before the sleeper's TIMEOUT (3 tries up to 480ms); the test did not reach its state"
            );
        });
    }

    /// B-610: 何も積まれておらず届いてもいないときの `yield_now` はシステムコールを打たない（メモリを読むだけ）。
    /// 積まれた SQE があるときは、その 1 回で提出する
    #[cfg(veil_rt_uring)]
    #[test]
    fn b610_yield_with_nothing_pending_makes_no_syscall() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!(
                "io_uring unavailable; skipping b610_yield_with_nothing_pending_makes_no_syscall"
            );
            return;
        }
        let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        super::block_on(async move {
            super::yield_now().await;
            let before = super::ring::enter_calls();
            for _ in 0..100 {
                super::yield_now().await;
            }
            assert_eq!(
                super::ring::enter_calls(),
                before,
                "a yield with nothing queued or completed must not enter the kernel"
            );

            let woke = std::rc::Rc::new(std::cell::Cell::new(false));
            let w = woke.clone();
            let fd = rx.as_raw_fd();
            super::spawn(async move {
                let _ = super::tcp::wait_readable_fd(fd).await;
                w.set(true);
            });
            // 待つタスクが POLL_ADD を積む（提出はしない）
            super::yield_now().await;
            let queued = super::ring::enter_calls();
            assert_eq!(queued, before, "queuing an SQE must not enter the kernel");
            super::yield_now().await;
            assert_eq!(
                super::ring::enter_calls(),
                queued + 1,
                "a yield with a queued SQE submits it once"
            );
            (&tx).write_all(b"x").expect("write");
            let mut yields = 0u32;
            while !woke.get() && yields < 1000 {
                super::yield_now().await;
                yields += 1;
            }
            assert!(
                woke.get(),
                "the completion must arrive through yields alone"
            );
            drop(rx);
        });
    }

    /// B-610: `COOP_TASKRUN` のリングでは、別のスレッドの書き込みで終わった待ちは、このスレッドがカーネルへ入るまで CQ に
    /// 書かれない（`IORING_SQ_TASKRUN` が立つだけ）。何も積まれていない `yield_now` はその旗を見たときだけ入り
    /// （`run_task_work`）、待っていたタスクを走らせる。旗を見ない形では、譲り続ける間この完了は届かない。旗も積まれた
    /// SQE も無い譲りは、入らない。
    ///
    /// 1 件の完了に入る回数は 1 回とは限らない（B-713）: カーネルは旗を立ててから後処理を積む（`io_req_normal_work_add` の
    /// `atomic_or(IORING_SQ_TASKRUN)` の後に `task_work_add`）ので、その間に入った `enter` は走らせる後処理が無いまま戻り、
    /// 旗は立ったままで、次の譲りがもう一度入る。回数は「旗が立っているのを見た譲りの数」で上から押さえる。
    ///
    /// カーネルは、割り込みから戻るときにも後処理を走らせる（旗を見る前に CQ へ書かれ、譲りは入らずに受け取る）。そうなった
    /// 回は数え方を確かめられないので、3 回までやり直し、3 回ともそうなら見えるように書いて終える。旗の無いリング（古い
    /// カーネル）は旗の判定を飛ばし、そのことを書く
    #[cfg(veil_rt_uring)]
    #[test]
    fn b610_a_yield_runs_the_completion_work_the_kernel_flagged() {
        use std::cell::Cell;
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Instant;
        /// 入らないことを確かめる譲りの回数
        const QUIET_YIELDS: u32 = 64;
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!(
                "io_uring unavailable; skipping b610_a_yield_runs_the_completion_work_the_kernel_flagged"
            );
            return;
        }
        super::block_on(async {
            let flagged_ring = super::executor::with_ring(|r| {
                r.params.flags & super::ring::IORING_SETUP_TASKRUN_FLAG != 0
            });
            for attempt in 1..=3 {
                let (tx, rx) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                let woke = Rc::new(Cell::new(false));
                let w = Rc::clone(&woke);
                let fd = rx.as_raw_fd();
                super::spawn(async move {
                    let _ = super::tcp::wait_readable_fd(fd).await;
                    w.set(true);
                });
                // 待つタスクが POLL_ADD を積み、次の譲りが提出する
                super::yield_now().await;
                super::yield_now().await;
                let before = super::ring::enter_calls();
                // 待ちがまだ終わっていない間（積まれた SQE も、処理を待つ完了も無い）の譲りは、カーネルへ入らない
                for _ in 0..QUIET_YIELDS {
                    super::yield_now().await;
                }
                assert_eq!(
                    super::ring::enter_calls(),
                    before,
                    "a yield with nothing queued and no flagged completion entered the kernel"
                );
                // 書いたことは原子的な旗で渡す（この試験のスレッドは譲る間システムコールを打たない。打つとその戻りで
                // カーネルが後処理を走らせ、旗が消える）
                let written = Arc::new(AtomicBool::new(false));
                let wr = Arc::clone(&written);
                let writer = std::thread::spawn(move || {
                    (&tx).write_all(b"x").expect("write");
                    wr.store(true, Ordering::Release);
                    tx
                });
                // 旗が立っているのを見てから譲った回数
                let mut flagged = 0u64;
                let mut spins = 0u32;
                let started = Instant::now();
                while !written.load(Ordering::Acquire) {
                    flagged += u64::from(super::executor::with_ring(|r| r.taskrun_pending()));
                    super::yield_now().await;
                    // 時刻は 4096 回に 1 回だけ読む（vDSO の無い時計ではシステムコールになる）
                    spins += 1;
                    if spins == 4096 {
                        spins = 0;
                        assert!(
                            started.elapsed() < Duration::from_secs(5),
                            "the writer thread did not write within 5s"
                        );
                    }
                }
                // 書き込みを見た後、待っていたタスクは数回の譲りのうちに走る（旗のあるリングでは、書き込みが戻る前に
                // 旗が立っている。旗の無いリングでは、カーネルが割り込みでこのスレッドに後処理を走らせるまで待つ）
                let mut yields = 0u32;
                let bound = if flagged_ring { 4 } else { u32::MAX };
                let waited = Instant::now();
                while !woke.get() && yields < bound {
                    flagged += u64::from(super::executor::with_ring(|r| r.taskrun_pending()));
                    super::yield_now().await;
                    yields += 1;
                    if !flagged_ring && yields >= 4096 && waited.elapsed() > Duration::from_secs(5)
                    {
                        break;
                    }
                }
                assert!(
                    woke.get(),
                    "the waiting task did not run within {yields} yields after the write (flagged ring: {flagged_ring})"
                );
                let spent = super::ring::enter_calls() - before;
                // 受け取った後の譲りも、入らない
                for _ in 0..QUIET_YIELDS {
                    super::yield_now().await;
                }
                assert_eq!(
                    super::ring::enter_calls() - before,
                    spent,
                    "a yield after the completion was delivered entered the kernel"
                );
                drop((writer.join(), rx));
                if !flagged_ring {
                    assert_eq!(
                        spent, 0,
                        "a ring without TASKRUN_FLAG has nothing to enter for"
                    );
                    eprintln!(
                        "B610 TASKRUN: this ring has no IORING_SETUP_TASKRUN_FLAG (older kernel or fallback); skipped the flag assertion"
                    );
                    return;
                }
                // 入るのは旗の立っている譲りだけ。+2 は、この試験が旗を読んでから譲りの中の読みまでの間に旗が立つ分と、
                // 実行器の `SUBMIT_INTERVAL` 回ごとの刈り取りが入る分（旗が立ったままの間が長いときは、2 倍の側が覆う）
                assert!(
                    spent <= 2 * flagged + 2,
                    "{spent} io_uring_enter calls although the flag was seen before only {flagged} yields (a yield enters only for a flagged completion)"
                );
                if flagged >= 1 && spent >= 1 {
                    return;
                }
                eprintln!(
                    "B610 TASKRUN: attempt {attempt}: the kernel ran the completion work before a yield entered for the flag (flag seen before {flagged} yields, {spent} enters); retrying"
                );
            }
            eprintln!(
                "B610 TASKRUN: the flagged branch was not exercised in 3 attempts (the kernel always ran the work on its own); skipped the flag assertion"
            );
        });
    }
}
