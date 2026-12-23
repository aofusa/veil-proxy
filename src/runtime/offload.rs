//! ブロッキング FS 操作の非同期オフロード（F-29）
//!
//! `canonicalize`（シンボリックリンク解決を含むパス正規化）は io_uring に対応オペコードが
//! 無く（`readlink` 系が存在しない）、純 io_uring では非同期化できない。また thread-per-core
//! エグゼキュータのタスクは `Send` でないため、ワーカースレッドからタスク Waker を直接
//! 呼ぶのは不健全である。
//!
//! そこで「ブロッキング処理を専用スレッドプールにオフロードし、完了をスレッドごとの
//! `eventfd`（`POLL_ADD` で待機）でイベントループへ通知する」非同期オフロード機構を
//! **一から自作** する。これにより、キャッシュミス時の `canonicalize`/`metadata` を
//! **イベントループをブロックせず** に実行できる。新規 io_uring オペコードは追加しない
//! （`POLL_ADD` は許可済み）ため、セキュリティサーフェスは変わらない。
//!
//! プールは 2 つ: すぐ終わるファイルの操作（`offload`）と、相手の応答を待つ仕事（名前解決・Proxy-Wasm の `http_call`。
//! `offload_network`）。分けるのは、応答しない相手がファイルの操作を待たせないため（B-949）。
//!
//! ## 健全性
//!
//! - 待機は起点スレッド自身の `wait_readable_fd(eventfd)`（POLL_ADD）で行う＝同一スレッドで
//!   完結し Waker のクロススレッド呼び出しは発生しない。
//! - ワーカースレッドは結果スロットに値を格納し `done` を `Release` で立て、起点スレッドの
//!   `eventfd` を `write(2)` で叩く（fd への write はスレッド安全）。完了ごとに必ず
//!   eventfd を叩くため取りこぼしは無い。
//! - ランタイムドライバ未初期化（単体テスト等）では同期インライン実行にフォールバックする。

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::runtime::handle::RawFd;

use once_cell::sync::Lazy;

use crate::runtime::has_driver;
#[cfg(veil_rt_uring)]
use crate::runtime::tcp::wait_readable_fd;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// ブロッキングな仕事のスレッドプール（MPMC: `Mutex<VecDeque>` + Condvar）。ファイルの操作用と、相手の応答を待つ仕事用の
/// 2 つを作る。
struct OffloadPool {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    /// 試験が自分用に作ったプールを畳む印（列が空になったらスレッドが終わる）。本番のプールは畳まない
    #[cfg(test)]
    closed: AtomicBool,
}

impl OffloadPool {
    fn submit(&self, job: Job) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(job);
        }
        self.cv.notify_one();
    }
}

impl OffloadPool {
    /// `workers` 本のスレッド（名前 `name`）を持つプールを起動する。
    ///
    /// `sandboxed` のプールのスレッドは、ジョブの前に自分へ Landlock を掛ける（B-514）。Landlock は
    /// `landlock_restrict_self` を呼んだスレッドと、その後にそのスレッドが作るスレッドにしか掛からない。プールは
    /// 最初に使った（か `warmup` を呼んだ）スレッドが作るので、それが Landlock の外のスレッド（サンドボックスより前に
    /// 動き出すスレッド）だと、ワーカーの仕事（静的配信・キャッシュのファイル操作、上流の名前解決）まで Landlock の外で
    /// 実行される。誰が作っても、ruleset ができた後のジョブは Landlock の中で実行する（ruleset ができるまでは
    /// 何もしない。掛けた後はスレッドローカルの印を見るだけ）。
    fn spawn(name: &str, workers: usize, sandboxed: bool) -> Arc<OffloadPool> {
        let pool = Arc::new(OffloadPool {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            #[cfg(test)]
            closed: AtomicBool::new(false),
        });
        for _ in 0..workers {
            let pool = Arc::clone(&pool);
            std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || loop {
                    let job = {
                        let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                        while q.is_empty() {
                            #[cfg(test)]
                            if pool.closed.load(Ordering::Acquire) {
                                return;
                            }
                            q = pool.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        q.pop_front()
                    };
                    if let Some(job) = job {
                        if sandboxed {
                            crate::security::landlock_restrict_current_thread();
                        }
                        // B-226: 閉包の panic でプールのスレッドを失わない（`offload` の閉包は自分で捕まえるが、
                        // 他の投入口の閉包にも効くようにここでも捕まえる）
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .unwrap_or_else(|e| panic!("failed to spawn {} thread: {}", name, e));
        }
        pool
    }
}

/// FS のプールのスレッドの最大の数（全ワーカーで共有）
pub(crate) const FS_THREADS_MAX: usize = 8;

// FS の syscall は短時間なので少数のワーカーで十分。最低 2、最大 `FS_THREADS_MAX`。
// B-514: ワーカーの要求のファイル操作を実行するので、Landlock の中で動かす。
static POOL: Lazy<Arc<OffloadPool>> = Lazy::new(|| {
    let threads = num_cpus::get().clamp(2, FS_THREADS_MAX);
    OffloadPool::spawn("veil-fs-offload", threads, true)
});

/// 相手の応答を待つ仕事のスレッドの数（全ワーカーで共有。CPU は使わないので、コアの数に合わせない）
const NET_THREADS: usize = 8;

// B-949: 名前解決（応答の無い DNS で 10 秒以上）と Proxy-Wasm の http_call（期限は接続と読み書きの 1 回ごとで、既定の
// 上限 60 秒。少しずつ送る相手はそれより長く握れる）は、相手の応答を待つ間スレッドを握る。ファイルのプール（2〜8 本）で動かすと、本数だけ止まった時に、全ワーカーのファイルの読み（Linux 以外では
// 静的配信の塊の全部）が、それが終わるまで止まる。スレッドは最初の利用（か `warmup`）で作る。FS のプールと同じく
// Landlock の中で動かす（ワーカーの要求の名前解決と通信を実行する）。
static NET_POOL: Lazy<Arc<OffloadPool>> =
    Lazy::new(|| OffloadPool::spawn("veil-net-wait", NET_THREADS, false));

/// 仕事を受けるプール
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pool {
    /// ファイルの操作（すぐ終わる物）
    Files,
    /// 相手の応答を待つ物
    Network,
}

impl Pool {
    #[inline]
    fn submit(self, job: Job) {
        #[cfg(test)]
        let Some(job) = own_pools::submit(self, job) else {
            return;
        };
        match self {
            Pool::Files => POOL.submit(job),
            Pool::Network => NET_POOL.submit(job),
        }
    }
}

/// 試験の道具: 呼んだスレッドが [`offload`]・[`offload_network`] で投げる仕事だけを受けるプール。プールを塞ぐ試験が、
/// 並んで走るほかの試験の仕事を止めない（B-949）
#[cfg(test)]
pub(crate) mod own_pools {
    use super::*;

    thread_local! {
        static OWN: std::cell::RefCell<Option<[Arc<OffloadPool>; 2]>> =
            const { std::cell::RefCell::new(None) };
    }

    /// 落とすと、このスレッドの次の仕事から共有のプールへ戻る。受けた仕事は全部走る
    pub(crate) struct OwnPools(());

    impl OwnPools {
        pub(crate) fn install() -> Self {
            let pools = [
                OffloadPool::spawn("own-fs", FS_THREADS_MAX, false),
                OffloadPool::spawn("own-net", NET_THREADS, false),
            ];
            let old = OWN.with(|o| o.borrow_mut().replace(pools));
            assert!(old.is_none(), "this thread already has its own pools");
            Self(())
        }
    }

    impl Drop for OwnPools {
        fn drop(&mut self) {
            for pool in OWN.with(|o| o.borrow_mut().take()).into_iter().flatten() {
                // 列のロックの中で立てる（印を見てから眠るまでの間に起こしても届かない）
                let q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                pool.closed.store(true, Ordering::Release);
                drop(q);
                pool.cv.notify_all();
            }
        }
    }

    /// 自分のプールが在れば渡す。無ければ仕事を返す
    pub(super) fn submit(pool: Pool, job: Job) -> Option<Job> {
        // スレッドの終わりの破棄の中（退避したファイルの削除など）からも呼ばれる
        let own = OWN.try_with(|o| {
            let own = o.borrow();
            own.as_ref().map(|pools| match pool {
                Pool::Files => Arc::clone(&pools[0]),
                Pool::Network => Arc::clone(&pools[1]),
            })
        });
        let Ok(Some(own)) = own else {
            return Some(job);
        };
        own.submit(job);
        None
    }

    /// 共有のファイルのプールの列で、まだどのスレッドも取っていない仕事の数（読みが終わらない試験の失敗の文に添える）
    #[cfg(all(feature = "http3", unix))]
    pub(crate) fn queued_file_jobs() -> usize {
        POOL.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// オフロードワーカープールを事前生成する（スレッド spawn を前倒しする）。
///
/// FreeBSD capability mode（`cap_enter(2)`）へ入った後に初めてオフロードを使うと、
/// その時点でワーカースレッドの遅延生成が走る。cap_enter 後のスレッド生成はスタック
/// ガード設定等で失敗し得るため、**cap_enter 前** に本関数でプールを暖機しておく。
/// 冪等（`Lazy` の初回参照のみが生成を行う）。ファイルの操作用と、相手の応答を待つ仕事用の両方を作る。
///
/// ファイルを開けなくするスレッド（`security::landlock_deny_files_current_thread`）も、掛ける前に呼ぶ（後で最初に
/// 使うと、プールのスレッドが ruleset を継いで、ファイルも名前解決のファイルも開けない）。
pub fn warmup() {
    Lazy::force(&POOL);
    Lazy::force(&NET_POOL);
}

/// テスト専用: FS のプールのスレッドで `f` を実行し、終わるまでこのスレッドを止めて結果を返す（ドライバの無いスレッド
/// からも呼べる。`offload()` はドライバが無いとその場で実行する）。`f` が panic したら `None`（プールのスレッドは
/// 失わない）。
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn run_on_fs_pool<R: Send + 'static>(
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    run_on(&POOL, f)
}

/// テスト専用: [`run_on_fs_pool`] の、相手の応答を待つ仕事のプールの版（B-949）
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn run_on_network_pool<R: Send + 'static>(
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    run_on(&NET_POOL, f)
}

#[cfg(all(test, target_os = "linux"))]
fn run_on<R: Send + 'static>(
    pool: &OffloadPool,
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    let (tx, rx) = std::sync::mpsc::channel();
    pool.submit(Box::new(move || {
        let _ = tx.send(f());
    }));
    rx.recv().ok()
}

thread_local! {
    /// 起点スレッドの完了通知用 fd ペア（読み取り fd, 書き込み fd）。初回オフロード時に
    /// 遅延生成する。Linux は eventfd（読み書き同一 fd）、非 Linux（BSD）は
    /// `pipe2(O_NONBLOCK|O_CLOEXEC)` の読み/書き端（F-120 Phase 4: eventfd は Linux 専用
    /// のため、BSD では通知抽象をパイプへ差し替える。設計 3.3 節）。
    static OFFLOAD_NOTIFY: Cell<(RawFd, RawFd)> = const { Cell::new((-1, -1)) };
}

/// 現在のスレッドのオフロード用通知 fd ペア（読み取り fd, 書き込み fd）を取得する
/// （ランタイムドライバがある場合のみ）。Linux では両者は同一の eventfd。
fn current_thread_notify_fds() -> Option<(RawFd, RawFd)> {
    if !has_driver() {
        return None;
    }
    OFFLOAD_NOTIFY.with(|cell| {
        let (r, w) = cell.get();
        if r >= 0 {
            return Some((r, w));
        }
        let fds = create_notify_fds()?;
        cell.set(fds);
        Some(fds)
    })
}

/// 通知 fd のペア（読み取り fd, 書き込み fd）を作る。Linux では両者は同一の eventfd。
fn create_notify_fds() -> Option<(RawFd, RawFd)> {
    #[cfg(target_os = "linux")]
    {
        // EFD_NONBLOCK: ドレイン read が即時に返る。EFD_CLOEXEC: exec で漏らさない。
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        Some((fd, fd))
    }
    // macOS には `pipe2(2)` が無いため `pipe(2)` + `fcntl(F_SETFL, O_NONBLOCK)` +
    // `fcntl(F_SETFD, FD_CLOEXEC)` の 2 段構えへフォールバックする（F-125、設計
    // docs/artifacts/f125_windows_macos_design.md の macOS 節 7）。他 BSD
    // （FreeBSD/OpenBSD）は pipe2 のまま。
    #[cfg(target_os = "macos")]
    {
        let mut fds = [0 as RawFd; 2];
        let ret = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if ret < 0 {
            return None;
        }
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        Some((fds[0], fds[1]))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let mut fds = [0 as RawFd; 2];
        let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if ret < 0 {
            return None;
        }
        Some((fds[0], fds[1]))
    }
    // Windows には eventfd/pipe2 相当が無いため、ループバック TCP ソケットペアで
    // 自己パイプ相当を実装する（F-125 設計ドキュメント参照）。読み取り fd/書き込み fd
    // は別ソケット（accept 側/connect 側）になる。
    #[cfg(windows)]
    {
        windows_notify_pair()
    }
}

/// Windows 版の自己パイプ相当（ループバック TCP ソケットペア）を生成する。
///
/// `127.0.0.1` にバインドした一時リスナーへ即座に接続し、accept 側を読み取り fd、
/// connect 側を書き込み fd として使う。生成はスレッド初回オフロード時のみのコールド
/// パスのため、ブロッキング呼び出し（bind/listen/connect/accept）を使って単純化する
/// （生成後は両ソケットとも非ブロッキングへ切り替える）。
#[cfg(windows)]
// 理由付き allow: スレッド初回オフロード時 1 回だけのコールドパス初期化（eventfd/pipe2
// 生成の Windows 版代替）であり、リクエストごとのホットパスでは呼ばれない。
#[allow(clippy::disallowed_methods)]
fn windows_notify_pair() -> Option<(RawFd, RawFd)> {
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let addr = listener.local_addr().ok()?;
    let client = TcpStream::connect(addr).ok()?;
    let client_addr = client.local_addr().ok()?;
    // B-461: 一時リスナーへは同じ端末の他のプロセス（他の利用者）も接続できる。相手のアドレスが自分の client の
    // ローカルアドレスである接続だけを読み取り側にし、他は閉じる（以前は最初に受けた接続を使っており、先に接続した
    // 他のプロセスが通知を握って、このワーカーのオフロードの完了を止めたり空回りさせたりできた。CPython の
    // CVE-2024-3219 と同じ）。自分の接続は connect が返った時点でバックログにある
    let mut accepted = None;
    for _ in 0..64 {
        let (s, peer) = listener.accept().ok()?;
        if peer == client_addr {
            accepted = Some(s);
            break;
        }
    }
    let accepted = accepted?;

    // std の TcpStream/TcpListener は Drop で close するため、生ソケットの所有権を
    // こちら側へ移した上で `into_raw_socket()` で取り出す（Drop による二重 close を防ぐ）。
    use std::os::windows::io::IntoRawSocket;
    let read_sock = accepted.into_raw_socket();
    let write_sock = client.into_raw_socket();

    let mut nonblocking: u32 = 1;
    unsafe {
        windows_sys::Win32::Networking::WinSock::ioctlsocket(
            read_sock as windows_sys::Win32::Networking::WinSock::SOCKET,
            windows_sys::Win32::Networking::WinSock::FIONBIO,
            &mut nonblocking,
        );
        windows_sys::Win32::Networking::WinSock::ioctlsocket(
            write_sock as windows_sys::Win32::Networking::WinSock::SOCKET,
            windows_sys::Win32::Networking::WinSock::FIONBIO,
            &mut nonblocking,
        );
    }
    Some((read_sock as RawFd, write_sock as RawFd))
}

/// 通知 fd の完了シグナルをドレインする（best-effort）。
///
/// Linux（eventfd）は 8 バイト固定の 64bit カウンタ読み取りで全完了分を一括ドレインできる。
/// 非 Linux（パイプ）は完了ごとに 1 バイト書き込まれるため、複数完了が溜まっている場合に
/// 備えてまとまった読み取りバッファでドレインする（読み残しがあっても次回 poll で `done`
/// を再検査するため正当性には影響しない。詳細は `OffloadWait::poll` のコメント参照）。
/// ドレインを実行し、1 バイト以上読み取れたら `true` を返す。
#[inline]
#[cfg(not(windows))]
fn drain_notify(read_fd: RawFd) -> bool {
    #[cfg(target_os = "linux")]
    let ret = {
        let mut buf = [0u8; 8];
        unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, 8) }
    };
    #[cfg(not(target_os = "linux"))]
    let ret = {
        let mut buf = [0u8; 256];
        unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) }
    };
    ret > 0
}

/// 通知シグナルをドレインする（Windows 版: ループバックソケットからの `recv`）。
#[inline]
#[cfg(windows)]
fn drain_notify(read_fd: RawFd) -> bool {
    use crate::runtime::handle::win;
    let mut buf = [0u8; 256];
    let ret = unsafe {
        windows_sys::Win32::Networking::WinSock::recv(
            win::to_socket(read_fd),
            buf.as_mut_ptr(),
            buf.len() as i32,
            0,
        )
    };
    ret > 0
}

/// 完了通知を書き込む（ワーカースレッドから起点スレッドへ）。
///
/// # Safety
/// `write_fd` は呼び出し時点で有効な fd であること（起点スレッドが `offload()` 呼び出し中
/// 保持し続けるため、ジョブ実行完了までクローズされない）。
#[inline]
#[cfg(not(windows))]
unsafe fn signal_notify(write_fd: RawFd) {
    #[cfg(target_os = "linux")]
    {
        let val: u64 = 1;
        libc::write(write_fd, &val as *const u64 as *const libc::c_void, 8);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let val: u8 = 1;
        libc::write(write_fd, &val as *const u8 as *const libc::c_void, 1);
    }
}

/// 完了通知を書き込む（Windows 版: ループバックソケットへの `send`）。
///
/// # Safety
/// `write_fd` は呼び出し時点で有効なソケットハンドルであること。
#[inline]
#[cfg(windows)]
unsafe fn signal_notify(write_fd: RawFd) {
    use crate::runtime::handle::win;
    let val: u8 = 1;
    windows_sys::Win32::Networking::WinSock::send(
        win::to_socket(write_fd),
        &val as *const u8,
        1,
        0,
    );
}

// テスト専用: `offload()` の呼び出し回数を数えるフック（B-65）。
//
// 「両キャッシュヒット時に offload を 1 回も呼ばない」ことを単体テストで直接
// 検証するために使う。
//
// **スレッドローカルにすること**（グローバルにしてはならない）。`cargo test` は
// テストを並列実行するため、グローバルカウンタだと**無関係なテストの offload まで
// 数えてしまい、単体では通るのに全体実行でだけ落ちる**という偽陽性になる
// （実際にそれで 2 度落とした）。カウント対象のテストは `block_on_fresh_thread` で
// 専用スレッドを立てて実行するため、スレッドローカルなら他テストと干渉しない。
//
// 同期/非同期どちらの実行経路でも `offload()` に入った時点で必ずインクリメントする。
// 消費側（`cache::static_file` のテスト）が `cache` feature でのみコンパイルされるため、
// フックも同じ条件に揃える（`cache` 無効ビルドで dead_code 警告になるのを防ぐ。
// `allow(dead_code)` は使わない）。
#[cfg(all(test, feature = "cache"))]
thread_local! {
    /// テスト専用: `offload()` 呼び出し回数（呼び出しスレッド単位）。
    pub(crate) static OFFLOAD_CALL_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// テスト専用: 呼び出し回数カウンタ（呼び出しスレッド単位）をリセットする。
#[cfg(all(test, feature = "cache"))]
pub(crate) fn reset_offload_call_count() {
    OFFLOAD_CALL_COUNT.with(|c| c.set(0));
}

/// テスト専用: 現在の呼び出し回数（呼び出しスレッド単位）を取得する。
#[cfg(all(test, feature = "cache"))]
pub(crate) fn offload_call_count() -> u64 {
    OFFLOAD_CALL_COUNT.with(|c| c.get())
}

/// ブロッキングなクロージャ `f` を FS のプールで実行し、完了を待たない（結果を受け取らない）。`Drop` の中のように
/// await できないところから、後片付け（退避したファイルの削除、静的配信のキャッシュの索引から外した最後の参照の解放
/// 〈F-361。fd の close・本体の解放〉など）を投げる。ドライバの有無にかかわらず、呼んだ
/// スレッドでは実行しない（イベントループを塞がない）。`f` の panic はプールのスレッドで捕まえる（B-226 と同じ）。
/// 停止の最後に、まだ終わっていない分を待つ（[`detached_jobs`]）
pub fn offload_detached<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    let job = DetachedJob::start();
    Pool::Files.submit(Box::new(move || {
        let _job = job;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    }));
}

// B-628 の見直し 2: [`offload_detached`] で投げて、まだ終わっていない仕事の数（キューにある分と実行中の分）。停止の
// 最後に 0 になるのを待つ（[`detached_jobs`]）。投げるのは退避したファイルの削除と、静的配信のキャッシュの索引から外した
// 最後の参照の解放（F-361。ワーカーがキャッシュを引く要求の中から投げる。見回りが終わったとき・1 秒ごとの見回りの点・
// アイドル点・溜まったものが `cache::local::GRAVE_FLUSH` 件に達したときだけで、1 回の引きで 1 回まで。要求ごとには
// 投げない）。数え方はハンドラ用プールの [`HANDLER_JOBS`]（B-467）と同じ
static DETACHED_JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 仕事が終わった（実行した閉包を捨てた）ら [`DETACHED_JOBS`] を減らす印。閉包へ移して持たせる（大きさ 0）
struct DetachedJob;

impl DetachedJob {
    fn start() -> DetachedJob {
        DETACHED_JOBS.fetch_add(1, Ordering::Relaxed);
        DetachedJob
    }
}

impl Drop for DetachedJob {
    fn drop(&mut self) {
        DETACHED_JOBS.fetch_sub(1, Ordering::Release);
    }
}

/// [`offload_detached`] で投げて、まだ終わっていない仕事（キューにある分と実行中の分）の数。
///
/// B-628 の見直し 2・3: 停止の最後（ワーカーを join した後）に `entry::run_server` がこれが 0 になるのを上限付きで待つ。
/// 待たずに抜けるとプロセスが終わり、FS のプールの列に残った後片付け（退避したファイルの削除。キャッシュの解放は
/// プロセスの終わりにカーネルが fd を閉じるので残らない）が走らずに残る。待つ
/// ループは `runtime` に置かない（待つのは停止の手順の側。FreeBSD の capability mode では `std::thread::sleep` が panic
/// するので、待つ側は `crate::runtime::cap_safe_sleep` で眠る）
pub fn detached_jobs() -> usize {
    DETACHED_JOBS.load(Ordering::Acquire)
}

/// ブロッキングなファイル操作 `f` を専用スレッドで実行し、結果を非同期に受け取る。相手の応答を待つ処理（名前解決・
/// 通信）は `offload_network` で投げる（ここへ投げると、全ワーカーのファイル操作がその後ろに並ぶ）。
///
/// ドライバのあるワーカースレッドでは eventfd で待機して**イベントループをブロックしない**。
/// ドライバが無い（単体テスト等）場合は同期インライン実行にフォールバックする。
pub fn offload<F, R>(f: F) -> impl std::future::Future<Output = R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    offload_to(Pool::Files, f)
}

/// [`offload`] の、相手の応答を待つ処理（名前解決・通信）の版。ファイル操作とは別のスレッドで動かす。
pub(crate) fn offload_network<F, R>(f: F) -> impl std::future::Future<Output = R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    offload_to(Pool::Network, f)
}

async fn offload_to<F, R>(pool: Pool, f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // カウンタ本体と同じ cfg 条件に揃える（`cache` 無効ビルドでは
    // `OFFLOAD_CALL_COUNT` 自体が存在しない）。
    #[cfg(all(test, feature = "cache"))]
    OFFLOAD_CALL_COUNT.with(|c| c.set(c.get() + 1));

    let (read_fd, write_fd) = match current_thread_notify_fds() {
        Some(fds) => fds,
        // ドライバ無し: 同期実行（このパスは単体テスト等のみ）
        None => return f(),
    };

    // B-226: 閉包の panic はプールのスレッドで捕まえ、結果として起点のタスクへ返して再送出する。捕まえないと
    // スレッドが消え（全滅すると以後の静的配信・DNS の解決がすべて止まる）、`done` が立たずに要求も永久に待っていた。
    // 起点のタスクは接続ごとの CatchUnwindFuture の中なので、その要求だけが失敗する。
    type Slot<R> = Mutex<Option<std::thread::Result<R>>>;
    let slot: Arc<Slot<R>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let slot_w = Arc::clone(&slot);
    let done_w = Arc::clone(&done);

    pool.submit(Box::new(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        *slot_w.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        // 結果格納を Release で公開してから通知 fd を叩く（起点スレッドは Acquire で読む）。
        done_w.store(true, Ordering::Release);
        // SAFETY: write_fd は起点スレッドが `offload()` 呼び出しの間ずっと保持し続ける
        // （関数末尾までクローズされない）。
        unsafe {
            signal_notify(write_fd);
        }
    }));

    wait_until_done(read_fd, &done).await;
    let result = slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("offload result must be present once done");
    match result {
        Ok(r) => r,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// 完了フラグ `done` が立つまで、起点スレッドの通知 fd（`read_fd`）で待つ。
///
/// `offload()` と（`handler` feature 時の）`await_completion()` が共有する待機ループ。
/// 完了側は結果を格納してから `done` を `Release` で立て、通知 fd を叩く。
async fn wait_until_done(read_fd: RawFd, done: &Arc<AtomicBool>) {
    // ===== io_uring バックエンド: POLL_ADD 待機 =====
    //
    // カーネルへ渡し済みの POLL_ADD の完了は eventfd への write 時点で CQE として **各待機者に個別に** 記録される
    // （後から他タスクがカウンタを drain しても、既に発行された完了は失われない）。
    // ただし SQE の提出は park でまとめて行う（F-300）ので、`done` を確認して積んだ POLL_ADD は同じスレッドの
    // 他のタスクが動く間 SQ に残っている。その間に完了の write が来て、別の待機者がカウンタを読み捨てると、
    // 後から提出された POLL_ADD は読むものが無く、次の完了まで眠る（読み捨ての無い負荷の末尾で要求が永久に
    // 止まった。B-354）。読み捨ては周回（完了の束: park か、完了を受け取った `yield_now` の刈り取り）の最初の待機者が
    // 1 回だけ行い、その前に SQ を全部カーネルへ渡す（`notify_drain_turn`。渡せなければ読み捨てない。fd は読めるまま残るので、次の POLL_ADD が
    // すぐ完了する）。積んだ後で完了した待機者は渡した時点の readable で完了し、読み捨ての後に `done` を確認する
    // 待機者は（完了の write が読み捨てより前なので）`done` を観測する。読み捨ての後に来た完了はカウンタに残るので、
    // その周回の後に積まれた POLL_ADD も次の提出で完了する（周回の 2 番目以降の待機者は読み捨てなくてよい）。
    // veil_rt_uring は target_os = "linux" 限定（build.rs）のため read_fd/write_fd は
    // 常に同一の eventfd。
    #[cfg(veil_rt_uring)]
    loop {
        if done.load(Ordering::Acquire) {
            return;
        }
        // eventfd が読み取り可能（=どれかのオフロードが完了）になるまで待つ。
        let _ = wait_readable_fd(read_fd).await;
        if crate::runtime::executor::notify_drain_turn() {
            drain_notify(read_fd);
        }
    }

    // ===== reactor（readiness）バックエンド: done 検査つき専用 Future で待機 =====
    //
    // eventfd カウンタは全 completions を合算した 1 本のレベル信号のため、あるタスクの
    // drain が **他の待機タスク宛ての通知シグナルごと消費** し得る。消費されたシグナルの
    // 持ち主は「readable 待ち」のままでは二度と起床できない（epoll のイベントは
    // epoll_wait 時点のレベルの評価で蒸発する）。そのため:
    //
    // 1. 待機 Future の poll で **毎回 `done` を最初に検査**する（どんな起床でも、
    //    readiness の有無に関わらず完了を観測できる）。
    // 2. drain した者は同じ eventfd の残り待機者を全員起こす
    //    （`reactor::executor::wake_all_readers`）。起こされた各タスクは (1) により
    //    自身の done を再確認し、未完了なら再登録して待機に戻る。
    //
    // この 2 つの組で「シグナル横取り + 起床消失」を構造的に排除する
    // （F-120 Phase 2 の E2E `test_f62_wasm_http_call_concurrent_requests` で発見）。
    #[cfg(veil_rt_reactor)]
    {
        struct OffloadWait {
            read_fd: RawFd,
            done: Arc<AtomicBool>,
        }

        impl std::future::Future for OffloadWait {
            type Output = ();

            fn poll(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<()> {
                // (1) どんな起床経路でも、まず完了フラグを観測する。
                if self.done.load(Ordering::Acquire) {
                    return std::task::Poll::Ready(());
                }
                // try-first: 既に readable なら drain して他の待機者へ再配布する。
                #[cfg(not(windows))]
                let now_readable = {
                    let mut pfd = libc::pollfd {
                        fd: self.read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
                    ret > 0 && pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0
                };
                #[cfg(windows)]
                let now_readable = {
                    use crate::runtime::handle::win;
                    use windows_sys::Win32::Networking::WinSock::{
                        WSAPoll, POLLERR, POLLHUP, POLLRDNORM, WSAPOLLFD,
                    };
                    let mut pfd = WSAPOLLFD {
                        fd: win::to_socket(self.read_fd),
                        events: POLLRDNORM,
                        revents: 0,
                    };
                    let ret = unsafe { WSAPoll(&mut pfd, 1, 0) };
                    ret > 0 && pfd.revents & (POLLRDNORM | POLLERR | POLLHUP) != 0
                };
                if now_readable {
                    let drained = drain_notify(self.read_fd);
                    // (2) drain したシグナルは他タスク宛てかもしれない。全読者を起こして
                    // 各自の done を再確認させる（起こされた側は本 poll の (1) で観測する）。
                    if drained {
                        crate::runtime::executor::wake_all_readers(self.read_fd);
                    }
                    // 呼び出し元ループで done を再確認させる（自分宛てだったかは分からない）。
                    return std::task::Poll::Ready(());
                }
                crate::runtime::executor::register_read(self.read_fd, cx.waker().clone());
                std::task::Poll::Pending
            }
        }

        loop {
            if done.load(Ordering::Acquire) {
                return;
            }
            OffloadWait {
                read_fd,
                done: Arc::clone(done),
            }
            .await;
        }
    }
}

// ===== API ライブラリ用（`handler` feature のみ）: 外部スレッドの完了待ち・ハンドラ専用プール =====

/// 別スレッドの完了をワーカーへ届ける受け口（F-299）。ワーカーごとに 1 つ。
///
/// 完了側は [`WaitCell`] を積み、通知 fd を叩くのは前回の取り出しの後の最初の 1 件だけ。ワーカーの受け取りの
/// タスク（[`drain_inbox`]）が積まれた分の Waker をまとめて呼ぶ。以前はハンドラの完了ごとに通知 fd へ `write(2)` し、
/// 同じ fd で待つ全タスクが起きて `poll(2)` を打っていた（1 件の完了で待ちの数だけ起床と syscall が走る）。
///
/// 通知 fd は [`offload`] のものと分ける（`offload` の待機は fd のシグナルを読み捨てる）。
#[cfg(feature = "handler-pool")]
struct Inbox {
    done: Mutex<Vec<Arc<WaitCell>>>,
    /// 通知 fd を叩いた後、受け取りのタスクがまだ取り出していない。
    signaled: AtomicBool,
    read_fd: RawFd,
    write_fd: RawFd,
}

#[cfg(feature = "handler-pool")]
impl Inbox {
    fn push(&self, cell: Arc<WaitCell>) {
        self.done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(cell);
        // 積んでから旗を見る。受け取り側は旗を下ろしてから取り出すので、旗が立っていれば（叩かなくても）この分は
        // 次の取り出しに入る
        if !self.signaled.swap(true, Ordering::SeqCst) {
            // SAFETY: write_fd は `Inbox` が持っていて、`Inbox` の生存中は閉じられない。
            unsafe { signal_notify(self.write_fd) };
        }
    }
}

// fd を閉じるのは Unix だけ（Windows はスレッドの通知のソケットを閉じない。ワーカーはプロセスと同じ長さ生きる）
#[cfg(all(feature = "handler-pool", unix))]
impl Drop for Inbox {
    fn drop(&mut self) {
        // SAFETY: fd はこの `Inbox` だけが持つ。完了側は `Arc` を持つので、これより後に叩く者はいない。
        unsafe {
            libc::close(self.read_fd);
            if self.write_fd != self.read_fd {
                libc::close(self.write_fd);
            }
        }
    }
}

#[cfg(feature = "handler-pool")]
thread_local! {
    static INBOX: std::cell::RefCell<Option<Arc<Inbox>>> = const { std::cell::RefCell::new(None) };
    /// このスレッドの受け取りのタスクが動いている（実行器が作り直されるとタスクごと捨てられるので見張る）。
    static INBOX_DRAIN_RUNNING: Cell<bool> = const { Cell::new(false) };
}

/// このスレッド（ワーカー）の受け口。ドライバが無い（単体テスト等）ときは `None`。
#[cfg(feature = "handler-pool")]
fn current_inbox() -> Option<Arc<Inbox>> {
    if !has_driver() {
        return None;
    }
    // スレッドの終了処理の中（破棄の順は決まらない）では作らない
    let inbox = INBOX
        .try_with(|cell| {
            let mut cell = cell.borrow_mut();
            if cell.is_none() {
                let (read_fd, write_fd) = create_notify_fds()?;
                *cell = Some(Arc::new(Inbox {
                    done: Mutex::new(Vec::new()),
                    signaled: AtomicBool::new(false),
                    read_fd,
                    write_fd,
                }));
            }
            cell.clone()
        })
        .ok()??;
    if !INBOX_DRAIN_RUNNING.with(|r| r.replace(true)) {
        crate::runtime::spawn(drain_inbox(Arc::clone(&inbox)));
    }
    Some(inbox)
}

/// 受け口の通知を待つ（シグナルを読み捨てて返る）。
#[cfg(all(feature = "handler-pool", veil_rt_uring))]
async fn inbox_signal(inbox: &Inbox) {
    if wait_readable_fd(inbox.read_fd).await.is_err() {
        // 待てなくてもタスクを独占しない（次の周回で積まれた分は見る）
        crate::runtime::yield_now().await;
    }
    drain_notify(inbox.read_fd);
}

/// 受け口の通知を待つ（シグナルを読み捨てて返る）。fd はこのタスクだけが読むので確認の `poll(2)` は要らず、
/// 旗が倒れていれば読まずに待つ（積まれていないときの `read(2)` を打たない）。
#[cfg(all(feature = "handler-pool", veil_rt_reactor))]
async fn inbox_signal(inbox: &Inbox) {
    let mut woken = false;
    std::future::poll_fn(|cx| {
        if (woken || inbox.signaled.load(Ordering::SeqCst)) && drain_notify(inbox.read_fd) {
            return std::task::Poll::Ready(());
        }
        woken = true;
        crate::runtime::executor::register_read(inbox.read_fd, cx.waker().clone());
        std::task::Poll::Pending
    })
    .await
}

/// 受け口に積まれた完了の Waker を呼ぶタスク（ワーカーごとに 1 本）。
///
/// 旗の後始末はタスクと一緒に持たせる（一度も poll されずに捨てられても下ろす）。
#[cfg(feature = "handler-pool")]
fn drain_inbox(inbox: Arc<Inbox>) -> impl std::future::Future<Output = ()> {
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = INBOX_DRAIN_RUNNING.try_with(|r| r.set(false));
        }
    }
    let running = Running;
    async move {
        let _running = running;
        let mut batch: Vec<Arc<WaitCell>> = Vec::new();
        loop {
            inbox_signal(&inbox).await;
            // 旗を下ろしてから取り出す（`Inbox::push` の順と対）
            inbox.signaled.store(false, Ordering::SeqCst);
            std::mem::swap(
                &mut batch,
                &mut *inbox.done.lock().unwrap_or_else(|e| e.into_inner()),
            );
            for cell in batch.drain(..) {
                // 読み書き一体で下ろす。`notify` が積まずに帰った（`queued` が立っていた）なら、その `flag` が
                // この後の poll に見える（`store` だと下ろす前に `flag` を先読みして起床を取りこぼし得る）
                cell.queued.swap(false, Ordering::AcqRel);
                // SAFETY: このタスクは起点のスレッドで動く（`waker` は起点のスレッドだけが触れる）
                if let Some(w) = unsafe { (*cell.waker.get()).take() } {
                    w.wake();
                }
            }
        }
    }
}

/// 別スレッドから立てる旗と、それを待つタスクの Waker（待つのは 1 タスクだけ）。
#[cfg(feature = "handler-pool")]
struct WaitCell {
    flag: AtomicBool,
    /// 受け口に積み済み（同じ待ちを 2 回積まない）。
    queued: AtomicBool,
    /// 待っているタスクの Waker。**起点のスレッドだけが読み書きする**（ランタイムのタスクは `Send` でない）。
    waker: std::cell::UnsafeCell<Option<std::task::Waker>>,
    /// `None` はドライバ無し（単体テスト等。待機側はポーリングする）。
    inbox: Option<Arc<Inbox>>,
}

// SAFETY: `waker` は起点のスレッドだけが触れる（`WaitFuture` と `drain_inbox`）。起点のスレッド以外で最後の参照が
// 落ちても Waker は残らない（`WaitFuture` が完了・破棄のときに取り除き、`drain_inbox` は取り出す）。
#[cfg(feature = "handler-pool")]
unsafe impl Send for WaitCell {}
#[cfg(feature = "handler-pool")]
unsafe impl Sync for WaitCell {}

#[cfg(feature = "handler-pool")]
impl WaitCell {
    /// 起点のスレッド（現在のスレッド）で待つ旗。
    fn new() -> Arc<WaitCell> {
        Arc::new(WaitCell {
            flag: AtomicBool::new(false),
            queued: AtomicBool::new(false),
            waker: std::cell::UnsafeCell::new(None),
            inbox: current_inbox(),
        })
    }

    /// 旗を立てて起点のスレッドへ知らせる（どのスレッドからでも）。
    fn notify(self: &Arc<Self>) {
        self.flag.store(true, Ordering::Release);
        if let Some(inbox) = &self.inbox {
            if !self.queued.swap(true, Ordering::AcqRel) {
                inbox.push(Arc::clone(self));
            }
        }
    }

    /// 旗が立つまで待つ（起点のスレッドで）。
    async fn wait(&self) {
        if self.inbox.is_some() {
            WaitFuture { cell: self }.await;
        } else {
            poll_wait_done(&self.flag);
        }
    }
}

/// [`WaitCell::wait`] の Future。破棄されたら Waker を残さない。
#[cfg(feature = "handler-pool")]
struct WaitFuture<'a> {
    cell: &'a WaitCell,
}

#[cfg(feature = "handler-pool")]
impl std::future::Future for WaitFuture<'_> {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.cell.flag.load(Ordering::Acquire) {
            return std::task::Poll::Ready(());
        }
        // SAFETY: 起点のスレッドで poll される（`drain_inbox` と同じスレッド）
        let slot = unsafe { &mut *self.cell.waker.get() };
        match slot {
            Some(w) if w.will_wake(cx.waker()) => {}
            _ => *slot = Some(cx.waker().clone()),
        }
        // 受け口の取り出しは同じスレッドなので、ここで旗が倒れていれば Waker は次の取り出しで呼ばれる
        if self.cell.flag.load(Ordering::Acquire) {
            return std::task::Poll::Ready(());
        }
        std::task::Poll::Pending
    }
}

#[cfg(feature = "handler-pool")]
impl Drop for WaitFuture<'_> {
    fn drop(&mut self) {
        // SAFETY: 起点のスレッドで破棄される（タスクは `Send` でない）
        unsafe { *self.cell.waker.get() = None };
    }
}

/// 別スレッドで完了する処理の結果を、起点スレッドへ届ける送り手（`await_completion` が渡す）。
///
/// `complete` を呼ばずに drop された場合（完了側の panic 等）も待機側は起きて `None` を受け取る。
#[cfg(feature = "handler-pool")]
pub struct Completer<R> {
    slot: Arc<Mutex<Option<R>>>,
    cell: Arc<WaitCell>,
    sent: bool,
}

#[cfg(feature = "handler-pool")]
impl<R> Completer<R> {
    /// 結果を格納して起点スレッドを起こす。
    pub fn complete(mut self, value: R) {
        *self.slot.lock().unwrap() = Some(value);
        self.finish();
    }

    fn finish(&mut self) {
        if self.sent {
            return;
        }
        self.sent = true;
        self.cell.notify();
    }
}

#[cfg(feature = "handler-pool")]
impl<R> Drop for Completer<R> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// `submit` に [`Completer`] を渡し、別スレッド（tokio ランタイム・専用プール等）で
/// `complete` されるのを、イベントループをブロックせずに待つ。
///
/// スレッド越しに Waker を呼ぶ代わりに受け口（`Inbox`）で起点スレッドへ戻る（executor のタスクは `!Send`）。
/// ランタイムドライバが無い場合（単体テスト等）は完了までポーリングして待つ。`Completer` が `complete` されずに
/// drop されたら `None`。
#[cfg(feature = "handler-pool")]
pub async fn await_completion<R, S>(submit: S) -> Option<R>
where
    R: Send + 'static,
    S: FnOnce(Completer<R>),
{
    let slot: Arc<Mutex<Option<R>>> = Arc::new(Mutex::new(None));
    let cell = WaitCell::new();
    submit(Completer {
        slot: Arc::clone(&slot),
        cell: Arc::clone(&cell),
        sent: false,
    });
    cell.wait().await;
    let value = slot.lock().unwrap().take();
    value
}

/// ドライバ無し（単体テスト等）のスレッドで完了を待つ。
// 理由付き allow: ランタイムドライバが無いスレッド（イベントループ外の単体テスト）でだけ呼ぶ
#[cfg(feature = "handler-pool")]
#[allow(clippy::disallowed_methods)]
fn poll_wait_done(done: &AtomicBool) {
    while !done.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// 別スレッドから起点スレッド（ワーカー）を起こすための旗（F-210 の C・Python の橋渡し）。
///
/// 起点スレッドで作り（そのスレッドの受け口を覚える）、`Arc` で別スレッドへ渡す。別スレッドは
/// [`WakeFlag::notify`] で旗を立て、起点スレッドは [`WakeFlag::wait`] で旗が立つまで待つ
/// （`await_completion` と同じ受け口。スレッド越しに Waker を呼ばない）。待つのは 1 つのタスクだけ。
/// 取りこぼさない使い方: 待つ側は `reset()` → 条件を確かめる → 満たされなければ `wait()`。
#[cfg(feature = "handler-pool")]
pub struct WakeFlag {
    cell: Arc<WaitCell>,
}

#[cfg(feature = "handler-pool")]
impl WakeFlag {
    /// 現在のスレッド（ワーカー）を起こす旗。ドライバが無い（単体テスト等）ときはポーリングで待つ。
    pub fn new() -> WakeFlag {
        WakeFlag {
            cell: WaitCell::new(),
        }
    }

    /// 旗を立てて起点スレッドを起こす（どのスレッドからでも）。
    pub fn notify(&self) {
        self.cell.notify();
    }

    /// 旗を下ろす（起点スレッドが条件を確かめる前に）。
    pub fn reset(&self) {
        // 読み書き一体で下ろす（`store` だと、この後の条件の読み取りが先に走ったときに `notify` を消し得る）
        self.cell.flag.swap(false, Ordering::AcqRel);
    }

    /// 旗が立つまで待つ（起点スレッドで）。
    pub async fn wait(&self) {
        self.cell.wait().await;
    }
}

#[cfg(feature = "handler-pool")]
impl Default for WakeFlag {
    fn default() -> Self {
        WakeFlag::new()
    }
}

/// ハンドラ用プールの既定スレッド数（CPU 数 × 2、最低 4）。
#[cfg(feature = "handler-pool")]
fn default_handler_threads() -> usize {
    (num_cpus::get() * 2).max(4)
}

/// ハンドラ用プールのスレッド数（`set_handler_pool_threads` で起動前に変更できる）。
#[cfg(feature = "handler-pool")]
static HANDLER_POOL_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// API ライブラリのブロッキングなハンドラ（Python・C・`offload = true` の Rust）を実行する専用プール。
/// FS 用プール（2〜8 本）と分けるのは、重いハンドラで静的配信のオフロードを枯渇させないため。
#[cfg(feature = "handler-pool")]
// ハンドラはアプリケーションのコードで、どのファイルを使うかは veil には分からない。自分では Landlock を掛けない
// （プールを作ったスレッドの Landlock は継ぐ）。
static HANDLER_POOL: Lazy<Arc<OffloadPool>> =
    Lazy::new(|| OffloadPool::spawn("veil-handler", handler_pool_threads(), false));

/// ハンドラ用プールのスレッド数を設定する（最初のハンドラ実行より前に呼ぶこと。以後は無効）。
#[cfg(feature = "handler-pool")]
pub fn set_handler_pool_threads(n: usize) {
    HANDLER_POOL_THREADS.store(n, Ordering::Relaxed);
}

/// ブロッキングなハンドラを同時に動かすスレッド数（`[api] handler_threads`。バインディングが自分の実行線を
/// 同じ本数で持つときに読む）。
#[cfg(feature = "handler-pool")]
pub fn handler_pool_threads() -> usize {
    match HANDLER_POOL_THREADS.load(Ordering::Relaxed) {
        0 => default_handler_threads(),
        n => n,
    }
}

// B-467: ハンドラ用プールへ渡してまだ終わっていない仕事の数（キューにある分と実行中の分）。C の `veil_run` は
// サーバが止まった後、停止の関数（C の状態を解放する）を呼ぶ前にこれが 0 になるのを待つ。プールはプロセスに 1 つで
// キューを捨てないので、止めた後もキューに残った要求のハンドラ・ミドルウェア（`veil_kit_jwt_authenticate` 等）が
// 解放済みの状態で動いていた。数えるのはハンドラ用プールの仕事だけ（FS 用のプールは数えない）
#[cfg(feature = "handler-pool")]
static HANDLER_JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 仕事が終わった（実行した閉包を捨てた）ら [`HANDLER_JOBS`] を減らす印。閉包へ移して持たせる（大きさ 0）。
#[cfg(feature = "handler-pool")]
struct HandlerJob;

#[cfg(feature = "handler-pool")]
impl HandlerJob {
    fn start() -> HandlerJob {
        HANDLER_JOBS.fetch_add(1, Ordering::Relaxed);
        HandlerJob
    }
}

#[cfg(feature = "handler-pool")]
impl Drop for HandlerJob {
    fn drop(&mut self) {
        HANDLER_JOBS.fetch_sub(1, Ordering::Release);
    }
}

/// Waits until every job given to the handler pool (queued or running) has finished, for at most `timeout`.
/// Returns `false` when jobs were still left at the deadline. For use after the server stopped, off the data plane.
#[cfg(feature = "handler-pool")]
// 理由付き allow: サーバが止まった後に呼び出し元（`veil_run`）のスレッドで待つ（データプレーンの外）
#[allow(clippy::disallowed_methods)]
pub fn wait_handler_jobs(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while HANDLER_JOBS.load(Ordering::Acquire) != 0 {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// ブロッキングな処理 `f` をハンドラ用プールで実行し、完了を待たない（結果は呼び出し側が
/// `api::bridge` のキュー等で受け取る。F-210）。`f` の panic はプールのスレッドで捕まえる。
#[cfg(feature = "handler-pool")]
pub fn spawn_handler<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    let job = HandlerJob::start();
    HANDLER_POOL.submit(Box::new(move || {
        let _job = job;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    }));
}

/// ブロッキングなハンドラ `f` をハンドラ用プールで実行し、結果を非同期に受け取る。
/// `f` が panic したら `None`。
#[cfg(feature = "handler-pool")]
pub async fn offload_handler<F, R>(f: F) -> Option<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    await_completion(move |completer: Completer<R>| {
        let job = HandlerJob::start();
        HANDLER_POOL.submit(Box::new(move || {
            let _job = job;
            // panic しても Completer の Drop が待機側を起こす（None）。
            if let Ok(v) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
                completer.complete(v);
            }
        }));
    })
    .await
}

// B-467: ハンドラ用プールの仕事が終わるまで待てる（他の試験の仕事も数えるので、待ち切る側の期限は長く取る）
#[cfg(all(test, feature = "handler-pool"))]
mod b467_tests {
    // 理由付き allow: 試験のプールの仕事で時間を掛ける
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn wait_handler_jobs_waits_for_queued_and_running_jobs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        super::spawn_handler(move || {
            std::thread::sleep(Duration::from_millis(300));
            d.store(true, Ordering::Release);
        });
        assert!(!super::wait_handler_jobs(Duration::from_millis(20)));
        assert!(super::wait_handler_jobs(Duration::from_secs(60)));
        assert!(
            done.load(Ordering::Acquire),
            "returned before the job finished"
        );
        // panic した仕事も終わりとして数える
        super::spawn_handler(|| panic!("handler job panicked on purpose"));
        assert!(super::wait_handler_jobs(Duration::from_secs(60)));
    }
}

#[cfg(test)]
mod b628_tests {
    /// [`super::detached_jobs`] が 0 になるまで待つ（ほかの試験が投げた仕事も数えるので、0 を待つ。上限 60 秒）
    // 理由付き allow: 試験のスレッドで数を見て待つ
    #[allow(clippy::disallowed_methods)]
    fn wait_for_no_detached_jobs() -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while super::detached_jobs() != 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        true
    }

    /// B-628 の見直し 2・3: 投げた仕事は、キューにある間と実行中の間は数に入り、終わる（panic した仕事も）と数から
    /// 外れる（停止の最後に `run_server` がこの数が 0 になるのを待つ）
    #[test]
    fn detached_jobs_counts_queued_and_running_jobs() {
        use std::sync::mpsc;
        use std::time::Duration;
        let (started_tx, started) = mpsc::channel::<()>();
        let (release, release_rx) = mpsc::channel::<()>();
        super::offload_detached(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(60));
        });
        // 投げた直後（キューにある間か実行中）から数に入る
        assert!(super::detached_jobs() >= 1);
        started
            .recv_timeout(Duration::from_secs(60))
            .expect("the detached job did not start");
        // 実行中も数に入る（まだ終わらせていない）
        assert!(super::detached_jobs() >= 1);
        release.send(()).unwrap();
        assert!(
            wait_for_no_detached_jobs(),
            "a finished job is still counted"
        );
        // panic した仕事も終わりとして数から外れる
        super::offload_detached(|| panic!("detached job panicked on purpose"));
        assert!(
            wait_for_no_detached_jobs(),
            "a panicked job is still counted"
        );
    }
}

#[cfg(test)]
mod b226_tests {
    /// B-226: 閉包が panic してもプールのスレッドは残り、要求はその panic で終わる（永久に待たない）。
    /// ワーカーの本数（2〜8）より多く panic させても、次の `offload` が結果を返す。
    #[test]
    fn panicking_job_does_not_kill_pool_or_hang() {
        #[cfg(all(veil_rt_uring, target_os = "linux"))]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            for _ in 0..16 {
                let r = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                    super::offload(|| -> u32 { panic!("offload job panicked on purpose") }),
                ))
                .await;
                assert!(r.is_err(), "the panic must reach the caller");
            }
            assert_eq!(super::offload(|| 7u32).await, 7);
        });
    }
}

// B-354: `offload` の通知 eventfd を読み捨てても、まだ SQ にある待機を取りこぼさない
#[cfg(all(test, veil_rt_uring))]
mod drain_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    fn signal(fd: RawFd) {
        // SAFETY: fd はこの試験の中で生きている eventfd。
        unsafe { signal_notify(fd) };
    }

    /// 待機 X の POLL_ADD がまだ SQ にある間に X の完了の write が来て、先に起きた待機 A がカウンタを読み捨てても、
    /// X は起きること。以前は読み捨てで X のシグナルが消え、後から提出された POLL_ADD が次の完了まで眠った。
    ///
    /// 実行の順を確定させる: X は別の eventfd（`gate`）で、A は通知 eventfd で待ち、`gate` → 通知の順に書く。
    /// 同じ park で CQE が順に届くので、X → A の順に poll される。X は通知 fd の待ちを 1 回 poll して
    /// SQ に積んでから完了を立てる（ワーカースレッドの完了がこの窓に当たった状況）。
    #[test]
    fn a_drain_keeps_the_signal_of_a_wait_still_in_the_sq() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let (read_fd, write_fd) = current_thread_notify_fds().expect("notify fds");
            // SAFETY: eventfd は整数引数のみを取り、失敗は直後に検査する。
            let gate = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            assert!(gate >= 0, "eventfd");
            let a_done = Arc::new(AtomicBool::new(false));
            let finished = Rc::new(Cell::new(0u32));

            let x_finished = Rc::clone(&finished);
            crate::runtime::spawn(async move {
                let _ = wait_readable_fd(gate).await;
                let x_done = Arc::new(AtomicBool::new(false));
                let mut wait = std::pin::pin!(wait_until_done(read_fd, &x_done));
                assert!(futures::poll!(wait.as_mut()).is_pending());
                x_done.store(true, Ordering::Release);
                signal(write_fd);
                wait.await;
                x_finished.set(x_finished.get() + 1);
            });
            let a_finished = Rc::clone(&finished);
            let a_wait = Arc::clone(&a_done);
            crate::runtime::spawn(async move {
                wait_until_done(read_fd, &a_wait).await;
                a_finished.set(a_finished.get() + 1);
            });

            // 2 本の POLL_ADD をカーネルへ渡す（park で提出される）
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
            signal(gate);
            a_done.store(true, Ordering::Release);
            signal(write_fd);

            let deadline = Instant::now() + Duration::from_secs(5);
            while finished.get() < 2 && Instant::now() < deadline {
                crate::runtime::time::sleep(Duration::from_millis(2)).await;
            }
            // SAFETY: gate はこの試験が作った eventfd で、ここで 1 度だけ閉じる。
            unsafe { libc::close(gate) };
            assert_eq!(finished.get(), 2, "a waiter never woke up");
        });
    }

    /// 読み捨ての順番は 1 周回に 1 回だけ回ってくること（待機者ごとにシステムコールを増やさない）。park は周回を進める
    /// （完了を受け取った刈り取りも進める。下の `the_drain_turn_follows_batches_reaped_by_yields`）。
    #[test]
    fn the_drain_turn_comes_once_per_park() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            use crate::runtime::executor::notify_drain_turn;
            // block_on の周回の途中なので 1 回目で順番を取り、同じ周回の 2 回目以降は回ってこない
            assert!(notify_drain_turn(), "the first waiter of a round drains");
            assert!(!notify_drain_turn(), "only one drain per round");
            assert!(!notify_drain_turn(), "only one drain per round");
            // park を挟むと次の周回
            crate::runtime::time::sleep(Duration::from_millis(1)).await;
            assert!(notify_drain_turn(), "the next round drains again");
        });
    }

    /// 読み捨ての順番は park でなく完了の束ごとに回ってくること（B-610 の見直し）。park を挟まずに譲り続ける間に、`yield_now` の
    /// 刈り取りが 2 回の完了を別々に受け取り、3 本目の待機者の仕事はまだ終わっていない形。以前は 2 回目の束で起きた待機者に
    /// 順番が無く（周回は park でしか進まなかった）、読めるまま残った eventfd に 3 本目が積み直す POLL_ADD が提出のたびにすぐ
    /// 完了し、譲るたびに `io_uring_enter` が 1 本ずつ増えた。
    ///
    /// 完了は `offload` の仕事の代わりに、この試験が `done` を立てて通知 fd を叩く（ワーカースレッドの完了と同じ順:
    /// 結果を公開してから叩く）。どの poll でも park しない（譲るタスクが自分を起こし、列が空にならない）。
    #[test]
    fn the_drain_turn_follows_batches_reaped_by_yields() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        // 譲る回数（費用が回数に比例しないことを見る）
        const YIELDS: u32 = 1000;
        crate::runtime::block_on(async {
            let (read_fd, write_fd) = current_thread_notify_fds().expect("notify fds");
            let done: Vec<Arc<AtomicBool>> =
                (0..3).map(|_| Arc::new(AtomicBool::new(false))).collect();
            let finished = Rc::new(Cell::new(0u32));
            for d in &done {
                let d = Arc::clone(d);
                let finished = Rc::clone(&finished);
                crate::runtime::spawn(async move {
                    wait_until_done(read_fd, &d).await;
                    finished.set(finished.get() + 1);
                });
            }
            // 譲るだけで finished が want になるまで待つ（park しない。上限は時間で、届くのは普通すぐ）
            async fn yield_until(finished: &Cell<u32>, want: u32) {
                let deadline = Instant::now() + Duration::from_secs(5);
                while finished.get() < want && Instant::now() < deadline {
                    crate::runtime::yield_now().await;
                }
                assert_eq!(
                    finished.get(),
                    want,
                    "a waiter did not finish through yields alone"
                );
            }
            // 3 本の待機者が POLL_ADD を積み、次の譲りが提出する
            crate::runtime::yield_now().await;
            crate::runtime::yield_now().await;

            done[0].store(true, Ordering::Release);
            signal(write_fd);
            yield_until(&finished, 1).await;
            done[1].store(true, Ordering::Release);
            signal(write_fd);
            yield_until(&finished, 2).await;

            // 3 本目は積み直した POLL_ADD で待つ。読み捨てられていれば、最初の譲りがそれを提出するだけで、後は何も打たない
            let before = crate::runtime::ring::enter_calls();
            for _ in 0..YIELDS {
                crate::runtime::yield_now().await;
            }
            let spent = crate::runtime::ring::enter_calls() - before;
            assert!(
                spent <= 2,
                "{spent} io_uring_enter calls over {YIELDS} yields with only a pending offload waiter (the drain turn did not come after a batch reaped by a yield)"
            );
            assert_eq!(finished.get(), 2, "the third waiter must still be waiting");

            done[2].store(true, Ordering::Release);
            signal(write_fd);
            yield_until(&finished, 3).await;
        });
    }

    /// 同じワーカーで多数のタスクが同時に `offload` を待っても、全部完了すること。
    #[test]
    fn many_concurrent_offloads_all_complete() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            for round in 0..64u32 {
                let finished = Rc::new(Cell::new(0u32));
                for i in 0..64u32 {
                    let finished = Rc::clone(&finished);
                    crate::runtime::spawn(async move {
                        assert_eq!(offload(move || i).await, i);
                        finished.set(finished.get() + 1);
                    });
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                while finished.get() < 64 && Instant::now() < deadline {
                    crate::runtime::yield_now().await;
                    if finished.get() < 64 {
                        crate::runtime::time::sleep(Duration::from_micros(200)).await;
                    }
                }
                assert_eq!(finished.get(), 64, "round {round}: a waiter never woke up");
            }
        });
    }
}

// F-299: 別スレッドの完了を受け口で受け取る（通知はまとめられるので、1 件も落とさないことを見る）
#[cfg(all(test, feature = "handler-pool"))]
mod inbox_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    fn on_worker<F: std::future::Future<Output = ()> + 'static>(f: F) {
        #[cfg(all(veil_rt_uring, target_os = "linux"))]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(f);
    }

    #[test]
    fn every_completion_of_many_waiters_arrives() {
        on_worker(async {
            let left = Rc::new(Cell::new(2000u32));
            let done = Arc::new(WakeFlag::new());
            for i in 0..2000u32 {
                let left = Rc::clone(&left);
                let done = Arc::clone(&done);
                crate::runtime::spawn(async move {
                    let got = await_completion(|c| spawn_handler(move || c.complete(i))).await;
                    assert_eq!(got, Some(i));
                    left.set(left.get() - 1);
                    if left.get() == 0 {
                        done.notify();
                    }
                });
            }
            done.wait().await;
        });
    }

    #[test]
    fn a_dropped_completer_wakes_the_waiter() {
        on_worker(async {
            let got: Option<u32> = await_completion(|c| spawn_handler(move || drop(c))).await;
            assert_eq!(got, None);
        });
    }

    // 待ちの直前の `notify` を取りこぼさない（行き来の毎回が `reset`・確認・`wait` の窓を通る）
    #[test]
    fn ping_pong_loses_no_wakeup() {
        on_worker(async {
            const ROUNDS: u32 = 20_000;
            let flag = Arc::new(WakeFlag::new());
            let seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let h = {
                let (flag, seen, sent) = (Arc::clone(&flag), Arc::clone(&seen), Arc::clone(&sent));
                std::thread::spawn(move || {
                    for i in 1..=ROUNDS {
                        sent.store(i, Ordering::Release);
                        flag.notify();
                        while seen.load(Ordering::Acquire) < i {
                            std::hint::spin_loop();
                        }
                    }
                })
            };
            let mut i = 0;
            while i < ROUNDS {
                flag.reset();
                let now = sent.load(Ordering::Acquire);
                if now > i {
                    i = now;
                    seen.store(i, Ordering::Release);
                    continue;
                }
                flag.wait().await;
            }
            h.join().unwrap();
        });
    }

    // 待ちを捨てた後の通知は、次の待ちを起こす（古い Waker を残さない）
    #[test]
    fn notify_after_an_abandoned_wait_reaches_the_next_wait() {
        on_worker(async {
            let flag = Arc::new(WakeFlag::new());
            let abandoned =
                crate::runtime::time::timeout(Duration::from_millis(5), flag.wait()).await;
            assert!(abandoned.is_err());
            let f = Arc::clone(&flag);
            spawn_handler(move || f.notify());
            flag.wait().await;
        });
    }

    // 同じスレッドで `block_on` を繰り返す（タスクも poller も作り直される）
    #[test]
    fn the_inbox_works_again_in_the_next_block_on() {
        for _ in 0..3 {
            on_worker(async {
                let got = await_completion(|c| spawn_handler(move || c.complete(1u8))).await;
                assert_eq!(got, Some(1));
            });
        }
    }
}

// B-949: 相手の応答を待つ仕事が何本止まっても、ファイルの操作は待たない
#[cfg(test)]
mod b949_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn b949_stuck_network_jobs_do_not_hold_up_file_jobs() {
        #[cfg(all(veil_rt_uring, target_os = "linux"))]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let _own = own_pools::OwnPools::install();
        crate::runtime::block_on(async {
            // 応答の来ない相手。`open` を落とすと、全部が一斉に戻る
            let (open, gate) = std::sync::mpsc::channel::<()>();
            let gate = Arc::new(Mutex::new(gate));
            let jobs = NET_THREADS.max(FS_THREADS_MAX) * 2;
            let back = std::rc::Rc::new(Cell::new(0));
            for _ in 0..jobs {
                let (gate, back) = (Arc::clone(&gate), std::rc::Rc::clone(&back));
                crate::runtime::spawn(async move {
                    offload_network(move || {
                        let _ = gate.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    })
                    .await;
                    back.set(back.get() + 1);
                });
            }
            crate::runtime::yield_now().await;
            let file = crate::runtime::timeout(Duration::from_secs(20), offload(|| 7)).await;
            assert!(
                matches!(file, Ok(7)),
                "a file job waited behind stuck network jobs"
            );
            assert_eq!(back.get(), 0, "precondition: the network jobs are stuck");
            drop(open);
            while back.get() < jobs {
                crate::runtime::sleep(Duration::from_millis(1)).await;
            }
        });
    }

    /// 同じワーカーの待機者は 1 本の通知 fd を分け合い、先に起きた者がほかの者の分の通知まで読み捨てる。それでも全員が
    /// 完了を受け取る（io_uring の `many_concurrent_offloads_all_complete` の、reactor の版）。4 本のワーカーが共有の
    /// プールへ同時に投げ、待つ間は眠って口を見る（最後の完了の後に通知は来ないので、起こし損ねた待機者は残る）。
    #[cfg(veil_rt_reactor)]
    #[test]
    fn b949_reactor_waiters_sharing_a_notification_all_complete() {
        const WAITERS: u32 = 64;
        let workers: Vec<_> = (0..4u32)
            .map(|worker| {
                std::thread::spawn(move || {
                    crate::runtime::block_on(async move {
                        for round in 0..32u32 {
                            let finished = std::rc::Rc::new(Cell::new(0u32));
                            for i in 0..WAITERS {
                                let finished = std::rc::Rc::clone(&finished);
                                crate::runtime::spawn(async move {
                                    assert_eq!(offload(move || i).await, i);
                                    finished.set(finished.get() + 1);
                                });
                            }
                            let deadline = std::time::Instant::now() + Duration::from_secs(20);
                            while finished.get() < WAITERS && std::time::Instant::now() < deadline {
                                crate::runtime::sleep(Duration::from_millis(1)).await;
                            }
                            assert_eq!(
                                finished.get(),
                                WAITERS,
                                "worker {worker}, round {round}: a waiter never woke up"
                            );
                        }
                    });
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("a worker failed");
        }
    }
}
