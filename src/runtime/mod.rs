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
#[cfg(veil_rt_uring)]
pub use uring::{executor, ring, splice, tcp, timer};
// udp_recv/udp_send は HTTP/3 io_uring 送受信専用（crate::udp を参照）。http3 無効時は
// 消費者（http3_server）ごと除外されるため、モジュールも http3 ゲートする。
#[cfg(all(veil_rt_uring, feature = "http3"))]
pub use uring::{udp_recv, udp_send};

// 公開 API の再エクスポート
pub use buf::{IoBuf, IoBufMut};
pub use executor::{spawn, yield_now, Executor, TaskPool};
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

/// このスレッドの実行器が park（io_uring は完了の待ち、reactor は poller の待ち。どちらもタイマーの満了を処理する）に
/// 入った回数（B-601）。
///
/// 比べるためだけに使う（値そのものに意味は無い）。ある `await` の前後で値が同じなら、その Future は park を通らずに
/// 終わった（その間このタスクは実行器を手放していない）。ユーザー空間の TLS の読み取りのように、データがある間は
/// 待たずに返る操作の後で、実行器を 1 周させる（期限 0 の `sleep`）かを決めるのに使う。park を通った操作の後で
/// `sleep` を足すと、io_uring では張ったばかりのカーネルのタイマーを外して張り直すことになる（B-72）
#[inline]
pub(crate) fn park_round() -> u64 {
    executor::park_round()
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
/// ワーカースレッドは `block_on` を抜けた直後に呼ぶ。graceful shutdown の待ちが切れて接続タスクが
/// 残っていると、スレッドローカルの破棄の中でタスクが drop され、破棄済みのスレッドローカルに触れて
/// panic（abort）するため。
pub fn shutdown_thread() {
    executor::shutdown_tasks(std::time::Duration::from_millis(500));
}

/// 設定付きでランタイムを初期化して Future を実行する
pub fn block_on_with_config<F, R>(future: F, config: &RuntimeConfig) -> R
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    block_on_with_config_backend(future, config)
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

    // 残ったタスクはスレッドローカルが生きているうちに片付ける（B-118。受け口の受け取りのタスクはカーネルに
    // POLL_ADD を出したまま常駐するので、`shutdown_thread` を呼ばないスレッドでも残る。次の `block_on` の
    // `init_executor` でどのみち捨てられる）
    struct DropTasks;
    impl Drop for DropTasks {
        fn drop(&mut self) {
            shutdown_thread();
        }
    }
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

    let exec = executor::current_executor();
    exec.block_on(future)
}

// ====================
// time モジュール
// ====================

/// 時間関連ユーティリティ（`sleep`・`timeout`・`Instant`）
pub mod time {
    // timer モジュールの sleep/timeout/Elapsed を re-export
    pub use super::timer::{
        coarse_now, expire_idle_timeouts, sleep, timeout, timeout_idle, Elapsed, Sleep,
    };
    pub use std::time::Duration;
}

#[cfg(test)]
mod tests {
    use super::time::Duration;

    /// B-601: `park_round` は park を通った待ち（期限 0 の `sleep`）で進み、その場で終わる Future・`yield_now` では
    /// 進まない（両バックエンド。閉じる前の読み捨ては、読み取りの前後でこれを比べて、park を通らなかったときだけ
    /// 期限 0 の `sleep` で実行器を 1 周させる）
    #[test]
    fn park_round_advances_only_across_a_park() {
        #[cfg(veil_rt_uring)]
        if super::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping park_round_advances_only_across_a_park");
            return;
        }
        super::block_on(async {
            let before = super::park_round();
            async {}.await;
            super::yield_now().await;
            assert_eq!(
                super::park_round(),
                before,
                "a ready future and yield_now must not go through park"
            );
            super::time::sleep(Duration::ZERO).await;
            assert_ne!(
                super::park_round(),
                before,
                "a zero-length sleep must go through park"
            );
        });
    }
}
