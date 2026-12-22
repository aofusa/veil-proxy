// ====================
// システム機能モジュール
// ====================
//
// HugePages、権限降格、サンドボックス設定、
// パニックキャッチ、CBPFなどのシステムレベル機能

use ftlog::{error, info, warn};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
#[allow(unused_imports)]
use std::sync::atomic::Ordering;
#[allow(unused_imports)]
use std::sync::Arc;
use std::task::{Context, Poll};

// ====================
// HugePages
// ====================

/// Huge Pages の可用性情報
#[derive(Debug)]
pub(crate) struct HugePagesInfo {
    /// Huge Pagesが利用可能かどうか
    pub(crate) available: bool,
    /// 確保済みHuge Pages総数
    pub(crate) total: u64,
    /// 空きHuge Pages数
    pub(crate) free: u64,
    /// Huge Pagesサイズ（KB）
    pub(crate) page_size_kb: u64,
}

/// /proc/meminfo から Huge Pages 情報を取得
///
/// Linux以外の環境やファイルアクセスに失敗した場合は
/// available=false を返します。
#[cfg(target_os = "linux")]
pub(crate) fn check_huge_pages_availability() -> HugePagesInfo {
    use std::fs::File as StdFile;
    use std::io::{BufRead, BufReader as StdBufReader};

    let mut info = HugePagesInfo {
        available: false,
        total: 0,
        free: 0,
        page_size_kb: 0,
    };

    let file = match StdFile::open("/proc/meminfo") {
        Ok(f) => f,
        Err(_) => return info,
    };

    let reader = StdBufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        if line.starts_with("HugePages_Total:") {
            if let Some(val) = line.split_whitespace().nth(1) {
                info.total = val.parse().unwrap_or(0);
            }
        } else if line.starts_with("HugePages_Free:") {
            if let Some(val) = line.split_whitespace().nth(1) {
                info.free = val.parse().unwrap_or(0);
            }
        } else if line.starts_with("Hugepagesize:") {
            if let Some(val) = line.split_whitespace().nth(1) {
                info.page_size_kb = val.parse().unwrap_or(0);
            }
        }
    }

    info.available = info.total > 0;
    info
}

/// Linux以外の環境ではHuge Pagesは利用不可
#[cfg(not(target_os = "linux"))]
pub(crate) fn check_huge_pages_availability() -> HugePagesInfo {
    HugePagesInfo {
        available: false,
        total: 0,
        free: 0,
        page_size_kb: 0,
    }
}

/// mimalloc の起動時オプション（B-101 / F-183）。
///
/// - `arena_eager_commit = 0`（B-101）: 既定（`2`: overcommit 環境で一括コミット）では、
///   解放済みページが purge で decommit されず、アイドル時でも約 25MB の匿名メモリが
///   RSS に残る。0 にするとアイドル RSS が約 11MB まで下がる（スループット差なし）。
/// - `purge_delay = 250`（F-183）: 既定 1000ms。空いたページを OS へ返すまでの遅延。
///   ワーカーのアイドル時回収（`alloc_tune::idle_tick` の `mi_collect`）と組み合わせ、
///   負荷後の RSS が約 4% 下がる（スループット差なし。`tools/perf/alloc_ab.sh` で計測）。
///
/// 最初のアリーナは最初の Rust アロケーションで作られるため、`main` より前
/// （ELF の `.init_array`）で設定する。環境変数 `MIMALLOC_ARENA_EAGER_COMMIT` /
/// `MIMALLOC_PURGE_DELAY` が明示されていればそちらを優先する。
#[cfg(all(feature = "mimalloc", target_os = "linux", not(veil_alloc_active)))]
mod mimalloc_early_options {
    // libmimalloc-sys は一部のオプション定数を公開していない。同梱の mimalloc v3 の
    // mi_option_e における列挙順（show_errors=0, show_stats=1, verbose=2,
    // deprecated_eager_commit=3, arena_eager_commit=4, …, deprecated_eager_commit_delay=14,
    // purge_delay=15）。
    const MI_OPTION_ARENA_EAGER_COMMIT: libmimalloc_sys::mi_option_t = 4;
    const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

    extern "C" fn set_early_options() {
        // main 前なので std::env（アロケーションする）は使わず libc::getenv で見る
        // SAFETY: NUL 終端の静的文字列。init_array 実行時点ではスレッドは 1 本で環境変数は不変。
        // mi_option_set はオプション値を書き換えるだけで、初期化前でも呼べる。
        unsafe {
            if libc::getenv(c"MIMALLOC_ARENA_EAGER_COMMIT".as_ptr()).is_null() {
                libmimalloc_sys::mi_option_set(MI_OPTION_ARENA_EAGER_COMMIT, 0);
            }
            if libc::getenv(c"MIMALLOC_PURGE_DELAY".as_ptr()).is_null() {
                libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 250);
            }
        }
    }

    // `.init_array` の関数は Rust ランタイム初期化（最初のアロケーション）より前に呼ばれる。
    #[used]
    #[unsafe(link_section = ".init_array")]
    static SET_EARLY_OPTIONS: extern "C" fn() = set_early_options;

    /// `.init_array` が実際に走り、列挙値の添字が正しいこと（添字のずれは黙って別の
    /// オプションを書き換えるので、値を読み戻して確かめる。B-103 の教訓）。
    #[test]
    fn early_options_are_applied() {
        // SAFETY: 読み取りのみ。
        unsafe {
            if libc::getenv(c"MIMALLOC_ARENA_EAGER_COMMIT".as_ptr()).is_null() {
                assert_eq!(
                    libmimalloc_sys::mi_option_get(MI_OPTION_ARENA_EAGER_COMMIT),
                    0
                );
            }
            if libc::getenv(c"MIMALLOC_PURGE_DELAY".as_ptr()).is_null() {
                assert_eq!(libmimalloc_sys::mi_option_get(MI_OPTION_PURGE_DELAY), 250);
            }
        }
    }
}

// ====================
// FreeBSD のシステム malloc（libc 内蔵 jemalloc）のチューニング（F-183）
// ====================

/// libc の jemalloc が起動時に読む既定設定（`malloc_conf` グローバル変数。jemalloc(3)）。
///
/// 環境変数 `MALLOC_CONF` と `/etc/malloc.conf` はこの後に読まれるので、運用側の指定が優先する。
/// 値は F-183 の計測で決めた（チケット参照）。
#[cfg(all(target_os = "freebsd", not(veil_alloc_active)))]
mod freebsd_malloc_conf {
    #[repr(transparent)]
    pub struct ConfPtr(*const u8);
    // SAFETY: 静的な読み取り専用文字列へのポインタ。
    unsafe impl Sync for ConfPtr {}

    #[no_mangle]
    #[used]
    pub static malloc_conf: ConfPtr = ConfPtr(super::FREEBSD_MALLOC_CONF.as_ptr());
}

/// - `dirty_decay_ms:1000`（既定 10000）: 空いたページを 1 秒で返す。
/// - `muzzy_decay_ms:0`: MADV_FREE 段階を経ずに返す。
/// - `retain:false`（既定 true）: decay したエクステントを `munmap` する。FreeBSD の
///   `madvise` では RSS が下がらない（ページはメモリ逼迫まで常駐したまま）ため、既定では
///   負荷後の RSS がピーク付近に張り付く。false で負荷後 RSS -49%（102 → 52MB）。
/// - `lg_tcache_max:16`（既定 15）: 64KiB までをスレッドキャッシュに載せる（64KiB の読み取り
///   バッファがアリーナのロックを通らない）。
///
/// 要求あたりの CPU 時間は既定と同等以下（-1〜-5%、`tools/perf/bsd/alloc_ab_bsd.sh`）。
#[cfg(all(target_os = "freebsd", not(veil_alloc_active)))]
const FREEBSD_MALLOC_CONF: &[u8] =
    b"dirty_decay_ms:1000,muzzy_decay_ms:0,retain:false,lg_tcache_max:16\0";

#[cfg(all(target_os = "freebsd", not(veil_alloc_active)))]
extern "C" {
    fn mallctl(
        name: *const libc::c_char,
        oldp: *mut libc::c_void,
        oldlenp: *mut libc::size_t,
        newp: *mut libc::c_void,
        newlen: libc::size_t,
    ) -> libc::c_int;
}

/// アイドル時の回収: スレッドキャッシュを flush し、全アリーナの decay を進める。
///
/// jemalloc の decay はアリーナへのアクセスのついでに進むため、確保が止まったワーカーの
/// アリーナは期限を過ぎても dirty ページを返さない。`arena.<MALLCTL_ARENAS_ALL>.decay` で
/// 期限切れの分だけを返させる（`purge` と違い、期限内のページは残す）。
#[cfg(all(target_os = "freebsd", not(veil_alloc_active)))]
pub(crate) fn freebsd_malloc_idle() {
    // SAFETY: 読み書きしない mallctl 呼び出し（名前は NUL 終端の静的文字列）。
    unsafe {
        mallctl(
            c"thread.tcache.flush".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
        // MALLCTL_ARENAS_ALL = 4096
        mallctl(
            c"arena.4096.decay".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
    }
}

/// mimalloc の Large OS Pages 設定を有効化し、状態をログ出力
///
/// Huge Pagesが利用可能な場合は有効化し、
/// 利用不可の場合は警告を出力して通常ページにフォールバックします。
pub(crate) fn configure_huge_pages(enabled: bool) {
    if !enabled {
        info!("Huge Pages: Disabled in configuration");
        return;
    }

    let hp_info = check_huge_pages_availability();

    if hp_info.available {
        // libmimalloc-sys を使用して Large OS Pages を有効化（mimalloc feature 有効時のみ）
        #[cfg(all(target_os = "linux", feature = "mimalloc"))]
        {
            unsafe {
                // mi_option_large_os_pages = 6 (2MiB large pages)
                libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_large_os_pages, 1);
            }
        }

        info!(
            "Huge Pages: Enabled (Total: {}, Free: {}, Size: {}KB)",
            hp_info.total, hp_info.free, hp_info.page_size_kb
        );
        info!("Huge Pages: TLB miss reduction active, expected 5-10% performance improvement");

        // 空きページが少ない場合は警告
        if hp_info.free < hp_info.total / 2 {
            warn!(
                "Huge Pages: Free pages running low ({}/{}), consider increasing nr_hugepages",
                hp_info.free, hp_info.total
            );
        }
    } else {
        warn!("Huge Pages: Requested but not available on this system");
        #[cfg(target_os = "linux")]
        {
            warn!("Huge Pages: To enable, run: echo 128 | sudo tee /proc/sys/vm/nr_hugepages");
            warn!("Huge Pages: In containers, ensure hugepages are allocated on the host");
        }
        #[cfg(not(target_os = "linux"))]
        {
            warn!("Huge Pages: Only supported on Linux");
        }
        info!("Huge Pages: Falling back to standard 4KB pages");
    }
}

// ====================
// RLIMIT_NOFILE 引き上げ（B-44 第4段）
// ====================

/// 起動時に RLIMIT_NOFILE の soft limit を hard limit まで引き上げる（B-44 第4段）。
///
/// nginx の `worker_rlimit_nofile` に相当する起動時処理。F-116 の HTTP/2 ストリーム
/// 多重化により、同時 1000 ストリーム（h2load `-c100 -m10` 相当）ではクライアント側
/// 100 fd + バックエンド側 ~1000 fd + ring/eventfd/リスナー等で **~1100 fd** を要求し、
/// コンテナ既定の soft limit 1024 を超過して EMFILE（Too many open files）が発生する
/// （hard は 524288 等で十分に大きいが、veil が soft を引き上げていなかった）。
/// soft を hard まで自動で引き上げることで、運用側は systemd の `LimitNOFILE` /
/// docker `--ulimit nofile` による hard の制御だけで fd 上限を管理できる。
///
/// 失敗時は warn ログを出して続行する（fail-open。権限がない環境でも起動は継続）。
/// ワーカー起動・seccomp 適用より前のコールドパスで 1 回だけ呼ぶこと
/// （`prlimit64` は seccomp 許可リストに含まれるが、起動時に完結させる）。
#[cfg(unix)]
pub fn raise_nofile_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: lim は有効なスタック上の rlimit 構造体で、getrlimit はそこへ書き込むのみ。
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        warn!(
            "RLIMIT_NOFILE: getrlimit failed: {} (continuing with current limit)",
            io::Error::last_os_error()
        );
        return;
    }
    if lim.rlim_cur >= lim.rlim_max {
        info!(
            "RLIMIT_NOFILE: soft limit already at hard limit ({})",
            lim.rlim_cur
        );
        return;
    }
    let old_soft = lim.rlim_cur;
    lim.rlim_cur = lim.rlim_max;
    // macOS は hard が既定で RLIM_INFINITY だが、soft に kern.maxfilesperproc を
    // 超える値（RLIM_INFINITY を含む）を渡すと setrlimit が EINVAL で失敗する
    // （setrlimit(2) の COMPATIBILITY 節）。丸めないと soft は既定の 256 のまま残り、
    // 数百接続で EMFILE になる（実機の単体テストで検出）。
    #[cfg(target_os = "macos")]
    if let Some(per_proc) = macos_maxfilesperproc() {
        lim.rlim_cur = lim.rlim_cur.min(per_proc);
        if lim.rlim_cur <= old_soft {
            return;
        }
    }
    // SAFETY: lim は初期化済みの rlimit 構造体で、setrlimit はそれを読み取るのみ。
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } != 0 {
        warn!(
            "RLIMIT_NOFILE: setrlimit failed: {} (continuing with soft limit {})",
            io::Error::last_os_error(),
            old_soft
        );
        return;
    }
    info!(
        "raised RLIMIT_NOFILE soft: {} -> {}",
        old_soft, lim.rlim_cur
    );
}

/// macOS の 1 プロセスあたりの fd 上限（`kern.maxfilesperproc`）を返す。
#[cfg(target_os = "macos")]
fn macos_maxfilesperproc() -> Option<libc::rlim_t> {
    let mut val: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: name は NUL 終端の静的文字列、val/len は有効なスタック変数で、
    // sysctlbyname は len バイト以内で val へ書き込むのみ。
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&mut val as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && val > 0).then_some(val as libc::rlim_t)
}

/// Windows には `RLIMIT_NOFILE`/`getrlimit`/`setrlimit` に相当する概念が無い
/// （ハンドル数上限はプロセス単位の固定値ではなく、システムリソースに応じて動的に
/// 変化する）。呼び出し側の起動シーケンスを崩さないよう no-op として提供する。
#[cfg(windows)]
pub fn raise_nofile_limit() {
    info!("RLIMIT_NOFILE: not applicable on Windows (no-op)");
}

// ====================
// Task-Level Panic Recovery (Layer 1)
// ====================
//
// runtime::spawn does NOT catch panics like Tokio does.
// A panic in a runtime::spawn task kills the entire runtime thread.
// This wrapper uses std::panic::catch_unwind to prevent thread death.
//
// Note: We cannot use FutureExt::catch_unwind from futures crate since
// it's not a dependency. Instead, we use a poll-based approach with
// std::panic::catch_unwind around each poll.

/// A future wrapper that catches panics during polling
///
/// F-46: ジェネリック化して内部の `Box<dyn Future>` を排除した（型付きタスクプール
/// [`crate::runtime::TaskPool`] にインライン格納できる）。pin 投影は
/// `Pin::new_unchecked` による構造的投影で行う（下記 SAFETY 参照）。
pub(crate) struct CatchUnwindFuture<F> {
    inner: Option<F>,
}

impl<F> CatchUnwindFuture<F>
where
    F: std::future::Future<Output = ()> + 'static,
{
    pub(crate) fn new(future: F) -> Self {
        Self {
            inner: Some(future),
        }
    }
}

impl<F> std::future::Future for CatchUnwindFuture<F>
where
    F: std::future::Future<Output = ()> + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: 構造的 pin 投影。`inner` の future は完了/パニック時に in-place で
        // `None` 化（drop）する以外にムーブしない（Drop 保証を満たす）。
        let this = unsafe { self.get_unchecked_mut() };
        let inner = match this.inner.as_mut() {
            Some(f) => f,
            None => return Poll::Ready(()),
        };
        // SAFETY: 上記のとおり inner はムーブしないため再ピン留めできる。
        let pinned = unsafe { Pin::new_unchecked(inner) };

        // Wrap the poll in catch_unwind to catch panics
        let result = catch_unwind(AssertUnwindSafe(|| pinned.poll(cx)));

        match result {
            Ok(Poll::Ready(())) => {
                this.inner = None;
                Poll::Ready(())
            }
            Ok(Poll::Pending) => Poll::Pending,
            Err(panic_info) => {
                // Panic caught - log and complete the future
                error!("Task panicked during poll: {:?}", panic_info);
                this.inner = None;
                Poll::Ready(())
            }
        }
    }
}

/// Spawn a task with panic catching
///
/// Unlike Tokio, veil's runtime (`src/runtime/`) does not catch panics in spawned tasks.
/// A panic in a runtime::spawn task kills the entire runtime thread,
/// causing all other connections on that worker to be lost.
///
/// This wrapper catches panics and logs them, preventing thread death.
/// The ConnectionGuard's Drop trait still runs on panic, ensuring
/// connection counters remain accurate.
pub(crate) fn spawn_with_panic_catch<F>(future: F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    crate::runtime::spawn(CatchUnwindFuture::new(future));
}

/// F-46: 型付きタスクプールへパニックキャッチ付きで spawn する。
///
/// `spawn_with_panic_catch` と異なり、`Box<dyn Future>` 確保を伴わない
/// （プールのスラブスロットへインライン格納。ウォームアップ後は malloc ゼロ）。
/// プールは spawn 呼び出しサイト（accept ループ等）で `TaskPool::new()` して使い回す。
pub(crate) fn spawn_pooled_with_panic_catch<F>(
    pool: &crate::runtime::TaskPool<CatchUnwindFuture<F>>,
    future: F,
) where
    F: std::future::Future<Output = ()> + 'static,
{
    pool.spawn(CatchUnwindFuture::new(future));
}

// ====================
// 権限降格機能
// ====================
//
// root権限で起動した後、非特権ユーザーに降格することで
// セキュリティを向上させます。
//
// 注意: 特権ポート（1024未満）を使用する場合は、
// リスナー作成後に権限降格を行う必要があります。
// 現在のSO_REUSEPORT設計では、各スレッドがリスナーを作成するため、
// CAP_NET_BIND_SERVICEケイパビリティを付与するか、
// 非特権ポート（1024以上）を使用することを推奨します。
//
// ケイパビリティ付与例:
//   sudo setcap 'cap_net_bind_service=+ep' ./target/release/veil
// ====================

/// ユーザー名から UID と主グループの GID を取得
///
/// `getpwnam(3)` は POSIX のため Linux/FreeBSD/OpenBSD 共通で使える（F-120 Phase 4 で
/// Linux 限定 cfg を撤去）。
#[cfg(unix)]
pub(crate) fn get_user_ids_by_name(username: &str) -> Option<(libc::uid_t, libc::gid_t)> {
    use std::ffi::CString;

    let username_cstr = CString::new(username).ok()?;

    unsafe {
        let pwd = libc::getpwnam(username_cstr.as_ptr());
        if pwd.is_null() {
            None
        } else {
            Some(((*pwd).pw_uid, (*pwd).pw_gid))
        }
    }
}

/// グループ名からGIDを取得（POSIX、全対応 OS 共通）
#[cfg(unix)]
pub(crate) fn get_gid_by_name(groupname: &str) -> Option<u32> {
    use std::ffi::CString;

    let groupname_cstr = CString::new(groupname).ok()?;

    unsafe {
        let grp = libc::getgrnam(groupname_cstr.as_ptr());
        if grp.is_null() {
            None
        } else {
            Some((*grp).gr_gid)
        }
    }
}

/// 降格先の利用者・グループ（名前と ID）。
///
/// 名前の解決（`getpwnam`/`getgrnam` = `/etc/passwd`・`/etc/group` の参照）は、chroot
/// （NetBSD の `chroot_dir`）やサンドボックスの適用**前**に [`resolve_privilege_ids`] で済ませる。
/// chroot 後に解決すると、chroot 内に `/etc/group` が無い限り「Group not found」で降格に
/// 失敗する（F-176 の NetBSD サンドボックス E2E で発見）。
#[cfg(unix)]
#[derive(Debug, Default)]
pub(crate) struct PrivilegeIds {
    group: Option<(String, libc::gid_t)>,
    user: Option<(String, libc::uid_t)>,
}

#[cfg(unix)]
impl PrivilegeIds {
    /// 降格先の（uid, gid）。降格しない（root でない・降格先の指定が無い）なら `None`
    #[cfg(any(feature = "acme", feature = "vds"))]
    pub(crate) fn drop_target(&self) -> Option<(Option<libc::uid_t>, Option<libc::gid_t>)> {
        if self.user.is_none() && self.group.is_none() {
            return None;
        }
        Some((
            self.user.as_ref().map(|(_, uid)| *uid),
            self.group.as_ref().map(|(_, gid)| *gid),
        ))
    }
}

/// 降格先の名前を ID へ解決する。root でなければ降格しないので何もしない。
#[cfg(unix)]
pub(crate) fn resolve_privilege_ids(
    security: &crate::GlobalSecurityConfig,
) -> io::Result<PrivilegeIds> {
    if unsafe { libc::getuid() } != 0 {
        return Ok(PrivilegeIds::default());
    }
    resolve_privilege_ids_as_root(security)
}

/// [`resolve_privilege_ids`] の root で起動したときの本体（root でない試験からも呼べるように分けた）
#[cfg(unix)]
fn resolve_privilege_ids_as_root(
    security: &crate::GlobalSecurityConfig,
) -> io::Result<PrivilegeIds> {
    let mut group = match security.drop_privileges_group.as_deref() {
        Some(name) => Some((
            name.to_string(),
            get_gid_by_name(name).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Group '{}' not found", name),
                )
            })?,
        )),
        None => None,
    };
    let user = match security.drop_privileges_user.as_deref() {
        Some(name) => {
            let (uid, primary_gid) = get_user_ids_by_name(name).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("User '{}' not found", name),
                )
            })?;
            // グループを指定せず利用者だけを指定したときは、その利用者の主グループへ下ろす
            // （setuid だけでは gid 0 のまま残り、root のグループで読めるものが読める。B-382）
            if group.is_none() {
                group = Some((format!("primary group of {}", name), primary_gid));
            }
            Some((name.to_string(), uid))
        }
        None => None,
    };
    Ok(PrivilegeIds { group, user })
}

/// 権限降格を実行（[`resolve_privilege_ids`] で解決済みの ID を使う）
///
/// グループ→ユーザーの順で降格する（逆順では失敗する可能性あり）。
/// `setgid`/`setgroups`/`setuid` は POSIX のため Linux/FreeBSD/OpenBSD/NetBSD 共通で動作する
/// （F-120 Phase 4 で Linux 限定 cfg とスタブを撤去）。
#[cfg(unix)]
pub(crate) fn drop_privileges(ids: &PrivilegeIds) -> io::Result<()> {
    // rootでない場合は何もしない
    if unsafe { libc::getuid() } != 0 {
        info!("Not running as root, skipping privilege drop");
        return Ok(());
    }

    if ids.user.is_none() && ids.group.is_none() {
        return Ok(());
    }

    // 補助グループ（root の wheel・operator 等）を先に外す。外せないまま降格すると root のグループの
    // 権限が残るので、外せなければ降格の失敗にする（以前は警告だけで、利用者だけを指定したときは
    // 外していなかった。B-382）
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(
            e.kind(),
            format!("failed to clear supplementary groups: {}", e),
        ));
    }

    // グループ降格（ユーザーより先に行う）
    if let Some((ref group_name, gid)) = ids.group {
        if unsafe { libc::setgid(gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        info!("Dropped group privileges to '{}' (gid={})", group_name, gid);
    }

    // ユーザー降格
    if let Some((ref user_name, uid)) = ids.user {
        if unsafe { libc::setuid(uid) } != 0 {
            return Err(io::Error::last_os_error());
        }

        info!("Dropped user privileges to '{}' (uid={})", user_name, uid);
    }

    // 降格成功の確認
    let current_uid = unsafe { libc::getuid() };
    let current_gid = unsafe { libc::getgid() };
    info!(
        "Current privileges: uid={}, gid={}",
        current_uid, current_gid
    );

    // root に戻れないことを確かめる。戻れるなら降格の失敗にする（以前は警告だけで続けていた。B-382）
    if let Some((_, uid)) = ids.user {
        if uid != 0 && unsafe { libc::setuid(0) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "privilege drop failed: the process can still regain root privileges",
            ));
        }
    }

    Ok(())
}

/// Windows には POSIX の uid/gid モデルが無いため、`drop_privileges_user`/
/// `drop_privileges_group` 設定は無視して警告のみ出す（best-effort。実機検証不可のため
/// 保守的に no-op とする。将来的には制限付きトークン/AppContainer での実装が課題）。
/// Windows では降格先を持たない（設定があれば `drop_privileges` が警告する）。
#[cfg(windows)]
pub(crate) struct PrivilegeIds {
    requested: bool,
}

#[cfg(windows)]
pub(crate) fn resolve_privilege_ids(
    security: &crate::GlobalSecurityConfig,
) -> io::Result<PrivilegeIds> {
    Ok(PrivilegeIds {
        requested: security.drop_privileges_user.is_some()
            || security.drop_privileges_group.is_some(),
    })
}

#[cfg(windows)]
pub(crate) fn drop_privileges(ids: &PrivilegeIds) -> io::Result<()> {
    if ids.requested {
        warn!(
            "drop_privileges_user/drop_privileges_group are not supported on Windows \
             (no POSIX uid/gid model); ignoring"
        );
    }
    Ok(())
}

// ====================
// サンドボックス設定構築
// ====================

/// GlobalSecurityConfigからSandboxConfigを構築
///
/// 設定ファイルのsandbox_*フィールドをsecurity::SandboxConfigに変換します。
pub(crate) fn build_sandbox_config(
    global_security: &crate::GlobalSecurityConfig,
) -> crate::security::SandboxConfig {
    // 読み取り専用バインドマウントのパース
    let ro_bind_mounts: Vec<crate::security::BindMount> = global_security
        .sandbox_ro_bind_mounts
        .iter()
        .filter_map(|s| {
            let parts: Vec<&str> = s.splitn(2, ':').collect();
            if parts.len() == 2 {
                Some(crate::security::BindMount::new(parts[0], parts[1]))
            } else if parts.len() == 1 && !parts[0].is_empty() {
                // source:dest が同じ場合は source のみでも可
                Some(crate::security::BindMount::new(parts[0], parts[0]))
            } else {
                warn!(
                    "Invalid ro-bind mount format: '{}' (expected 'source:dest')",
                    s
                );
                None
            }
        })
        .collect();

    // 読み書きバインドマウントのパース
    let rw_bind_mounts: Vec<crate::security::BindMount> = global_security
        .sandbox_rw_bind_mounts
        .iter()
        .filter_map(|s| {
            let parts: Vec<&str> = s.splitn(2, ':').collect();
            if parts.len() == 2 {
                Some(crate::security::BindMount::new(parts[0], parts[1]))
            } else if parts.len() == 1 && !parts[0].is_empty() {
                Some(crate::security::BindMount::new(parts[0], parts[0]))
            } else {
                warn!(
                    "Invalid rw-bind mount format: '{}' (expected 'source:dest')",
                    s
                );
                None
            }
        })
        .collect();

    crate::security::SandboxConfig {
        enabled: global_security.enable_sandbox,
        unshare_pid: global_security.sandbox_unshare_pid,
        unshare_mount: global_security.sandbox_unshare_mount,
        unshare_uts: global_security.sandbox_unshare_uts,
        unshare_ipc: global_security.sandbox_unshare_ipc,
        unshare_user: global_security.sandbox_unshare_user,
        unshare_net: global_security.sandbox_unshare_net,
        new_root: None,
        ro_bind_mounts,
        rw_bind_mounts,
        tmpfs_mounts: global_security.sandbox_tmpfs_mounts.clone(),
        mount_proc: global_security.sandbox_mount_proc,
        mount_dev: global_security.sandbox_mount_dev,
        drop_capabilities: global_security.sandbox_drop_capabilities.clone(),
        keep_capabilities: global_security.sandbox_keep_capabilities.clone(),
        hostname: global_security.sandbox_hostname.clone(),
        no_new_privs: global_security.sandbox_no_new_privs,
    }
}

/// 設定が求めるサンドボックスの名前空間（起動の最初に作ったものと、設定の読み込みの後の値を比べるのに使う）
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NamespaceRequest {
    pub mount: bool,
    pub uts: bool,
    pub ipc: bool,
    pub pid: bool,
    pub user: bool,
    pub net: bool,
}

#[cfg(target_os = "linux")]
impl From<&crate::GlobalSecurityConfig> for NamespaceRequest {
    fn from(sec: &crate::GlobalSecurityConfig) -> Self {
        Self {
            mount: sec.sandbox_unshare_mount,
            uts: sec.sandbox_unshare_uts,
            ipc: sec.sandbox_unshare_ipc,
            pid: sec.sandbox_unshare_pid,
            user: sec.sandbox_unshare_user,
            net: sec.sandbox_unshare_net,
        }
    }
}

/// 起動の最初（最初のスレッドより前）に名前空間を作った結果
#[cfg(target_os = "linux")]
pub(crate) enum EarlyNamespaces {
    /// サンドボックスが無効（または設定を先読みできなかった）
    NotRequested,
    /// 作った。`created` は作った名前空間の一覧の文（何も求めていなければ `None`）
    Created {
        requested: NamespaceRequest,
        created: Option<String>,
    },
    /// 作れなかったが `allow_security_failures = true` なので続ける（マウントとホスト名も行わない）
    Failed(String),
}

/// 名前空間を作るのに要る項目だけを入れた `SandboxConfig`（起動の最初は設定の先読みしか無い。マウント等は
/// 設定を読み込んだ後に [`build_sandbox_config`] で作る）
#[cfg(target_os = "linux")]
pub(crate) fn build_namespace_only_config(
    global_security: &crate::GlobalSecurityConfig,
) -> crate::security::SandboxConfig {
    crate::security::SandboxConfig {
        enabled: global_security.enable_sandbox,
        unshare_pid: global_security.sandbox_unshare_pid,
        unshare_mount: global_security.sandbox_unshare_mount,
        unshare_uts: global_security.sandbox_unshare_uts,
        unshare_ipc: global_security.sandbox_unshare_ipc,
        unshare_user: global_security.sandbox_unshare_user,
        unshare_net: global_security.sandbox_unshare_net,
        ..Default::default()
    }
}

// ====================
// セキュアなメモリ操作
// ====================

/// セキュアなバイト配列のゼロ化
///
/// メモリ上の機密データを安全にゼロ化します。
/// コンパイラによる最適化（デッドストア削除）を防ぐため、
/// volatile 書き込みを使用します。
// 使うのは HTTP/3 の証明書・鍵の平文と、VDS で受けた鍵（`vds_secrets`。F-390）
#[cfg(any(feature = "http3", feature = "vds"))]
pub(crate) fn secure_zero(data: &mut [u8]) {
    // volatile 書き込みで最適化を防止
    for byte in data.iter_mut() {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    // メモリバリアで確実に書き込みを完了
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// `Arc<Vec<u8>>` をセキュアにゼロ化して解放
///
/// Arc の参照カウントが 1（自分だけ）の場合、
/// 内部の Vec をゼロ化してからドロップします。
/// 参照カウントが 2 以上の場合は警告を出力します。
#[cfg(feature = "http3")]
pub(crate) fn secure_clear_arc_vec(arc: &mut Arc<Vec<u8>>, name: &str) {
    match Arc::get_mut(arc) {
        Some(vec) => {
            let len = vec.len();
            secure_zero(vec);
            vec.clear();
            vec.shrink_to_fit();
            info!("[Security] {} securely zeroed ({} bytes)", name, len);
        }
        None => {
            // 他の参照が存在する場合（通常は発生しない）
            warn!(
                "[Security] {} cannot be zeroed: other references exist",
                name
            );
        }
    }
}

// ====================
// SO_REUSEPORT CBPF 振り分け
// ====================

// classic BPF の "ancillary load"（拡張オフセット）関連定数。
// libc クレートには定義が無いため、Linux の
// include/uapi/linux/filter.h / net/core/filter.c (bpf_common.h) の値をそのまま持ち込む。
//
// `SO_ATTACH_REUSEPORT_CBPF` が受け取るのは **classic BPF**（`BPF_PROG_TYPE_SOCKET_FILTER`
// と同じ命令セット）であり、eBPF の `BPF_PROG_TYPE_SK_REUSEPORT` が使う
// `sk_reuseport_md`（オフセットでフィールドを読む構造体）とは全くの別物。
// 「`SKF_AD_OFF` 以降の絶対オフセットへの `BPF_LD | BPF_ABS` ロード」は
// カーネルが特別扱いする ancillary データへのアクセスであり、これを使わずに
// `LD A, [0]` のような素のオフセットで読むと、実行前に
// `run_bpf_filter`（net/core/sock_reuseport.c）が `pskb_pull(skb, hdr_len)` で
// データポインタをトランスポートヘッダの先（＝ TCP ペイロード）まで進めているため、
// リスナー選択が走る SYN パケット（ペイロード無し）では常に範囲外ロードとなり、
// classic BPF の仕様どおりプログラムが打ち切られて 0 が返る
// （＝ 全接続がワーカー 0 に固定される。B-76）。
/// ancillary データ用の絶対オフセットの基点
///
/// これらの定数は `create_reuseport_cbpf_program`（Linux 専用）でしか使わないため、
/// 関数と同じ `#[cfg(target_os = "linux")]` を付ける。付けないと非 Linux ターゲット
/// （FreeBSD/OpenBSD/NetBSD/macOS/Windows）のビルドで
/// `constant \`SKF_AD_OFF\` is never used` 等の警告になる。
#[cfg(target_os = "linux")]
const SKF_AD_OFF: i32 = -0x1000;
/// skb->hash（フロー 4 タプルの受信ハッシュ）を読むための ancillary オフセット
#[cfg(target_os = "linux")]
const SKF_AD_RXHASH: u32 = 32;
/// パケットを受信した CPU 番号を読むための ancillary オフセット
#[cfg(target_os = "linux")]
const SKF_AD_CPU: u32 = 36;

/// フローハッシュに基づく振り分けCBPFプログラムを生成
///
/// このBPFプログラムは、accept()時に呼び出され、
/// `skb->hash`（送信元/宛先 IP・ポートから計算されるフロー 4 タプルハッシュ）を
/// ワーカー数で割った余りをソケットインデックスとして返す。
/// 同一 TCP 接続（＝同一フロー）は常に同じ値になるため、常に同じワーカーへ
/// 振り分けられる（CPU キャッシュ効率・TLS セッション再開効率のための性質を維持）。
///
/// `skb->hash` が未計算（0）の場合は、受信 CPU 番号 (`SKF_AD_CPU`) にフォールバックする。
///
/// # 引数
/// * `num_workers` - ワーカースレッド数（0 は `1` として扱う）
///
/// # 戻り値
/// BPF命令列（sock_filter配列）
#[cfg(target_os = "linux")]
pub(crate) fn create_reuseport_cbpf_program(num_workers: u32) -> Vec<libc::sock_filter> {
    create_reuseport_cbpf_range_program(0, num_workers)
}

/// グループの添字 `base..base + count` へだけ振り分ける CBPF プログラムを生成する（`base + hash % count`）。
/// `base` が 0 のときは [`create_reuseport_cbpf_program`] の 5 命令と同じ（加算の命令を入れない）。
/// 接続の集約（F-303）が、増やしたワーカーへだけ新しい接続を受けさせるときに使う。
#[cfg(target_os = "linux")]
pub(crate) fn create_reuseport_cbpf_range_program(base: u32, count: u32) -> Vec<libc::sock_filter> {
    // 0 除算を避けるため、num_workers は最低 1 として扱う（呼び出し側では
    // ワーカー数 0 は発生しないはずだが、ここでも防御的にガードする）。
    let num_workers = count.max(1);

    let mut program = vec![
        // LD A, [SKF_AD_OFF + SKF_AD_RXHASH]: skb->hash（フロー4タプルハッシュ）を読み込み
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: (SKF_AD_OFF + SKF_AD_RXHASH as i32) as u32,
        },
        // JEQ A, #0: hash が 0（未計算）なら次の CPU フォールバック命令へ進み（jt=0）、
        // 非 0 ならフォールバック命令を 1 個読み飛ばす（jf=1）
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: 0,
        },
        // LD A, [SKF_AD_OFF + SKF_AD_CPU]: 受信CPU番号にフォールバック
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: (SKF_AD_OFF + SKF_AD_CPU as i32) as u32,
        },
        // ALU MOD #num_workers: A = A % num_workers
        libc::sock_filter {
            code: (libc::BPF_ALU | libc::BPF_MOD | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: num_workers,
        },
    ];
    // ALU ADD #base: A = A + base（範囲の先頭へずらす。F-303）
    if base > 0 {
        program.push(libc::sock_filter {
            code: (libc::BPF_ALU | libc::BPF_ADD | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: base,
        });
    }
    // RET A: Aレジスタの値（ソケットインデックス）を返す
    program.push(libc::sock_filter {
        code: (libc::BPF_RET | libc::BPF_A) as u16,
        jt: 0,
        jf: 0,
        k: 0,
    });
    program
}

/// CBPFプログラムをソケットにアタッチする
///
/// SO_ATTACH_REUSEPORT_CBPF を使用して、フローハッシュ（skb->hash、4タプル）ベースの
/// 振り分けロジックをカーネルに設定する
///
/// # 引数
/// * `fd` - ソケットファイルディスクリプタ
/// * `num_workers` - ワーカースレッド数
///
/// # 戻り値
/// 成功時はOk(()), 失敗時はエラー
#[cfg(target_os = "linux")]
pub(crate) fn attach_reuseport_cbpf(fd: i32, num_workers: usize) -> io::Result<()> {
    attach_cbpf_program(fd, &create_reuseport_cbpf_program(num_workers as u32))
}

/// グループの添字 `base..base + count` へだけ振り分ける CBPF プログラムをアタッチする（F-303）。
/// 付け替えはカーネルがプログラムを入れ替えるだけで、受理は止まらない
#[cfg(target_os = "linux")]
pub(crate) fn attach_reuseport_cbpf_range(fd: i32, base: usize, count: usize) -> io::Result<()> {
    attach_cbpf_program(
        fd,
        &create_reuseport_cbpf_range_program(base as u32, count as u32),
    )
}

#[cfg(target_os = "linux")]
fn attach_cbpf_program(fd: i32, program: &[libc::sock_filter]) -> io::Result<()> {
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const libc::sock_filter,
    }

    let prog = SockFprog {
        len: program.len() as u16,
        filter: program.as_ptr(),
    };

    // SO_ATTACH_REUSEPORT_CBPF の値（Linux 4.5+）
    // include/uapi/asm-generic/socket.h: #define SO_ATTACH_REUSEPORT_CBPF 51
    const SO_ATTACH_REUSEPORT_CBPF: libc::c_int = 51;

    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            SO_ATTACH_REUSEPORT_CBPF,
            &prog as *const _ as *const libc::c_void,
            std::mem::size_of::<SockFprog>() as libc::socklen_t,
        )
    };

    if result < 0 {
        let err = io::Error::last_os_error();
        warn!(
            "Failed to attach CBPF program: {} (errno: {})",
            err,
            err.raw_os_error().unwrap_or(-1)
        );
        return Err(err);
    }

    Ok(())
}

// テストはいずれも unix（rlimit）または Linux（cBPF）専用。Windows では空になり
// `use super::*` が未使用警告になるため、モジュールごと unix に限定する。
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// 利用者だけを指定したときは、その利用者の主グループへ下ろす（gid 0 のまま残さない。B-382）。
    /// グループを指定したときはそちらを使う
    #[test]
    fn user_only_privilege_drop_uses_the_users_primary_group() {
        let (uid, gid) = get_user_ids_by_name("root").expect("root user");
        let security = crate::GlobalSecurityConfig {
            drop_privileges_user: Some("root".to_string()),
            ..Default::default()
        };
        let ids = resolve_privilege_ids_as_root(&security).unwrap();
        assert_eq!(ids.user.as_ref().map(|u| u.1), Some(uid));
        assert_eq!(ids.group.as_ref().map(|g| g.1), Some(gid));

        let missing = crate::GlobalSecurityConfig {
            drop_privileges_user: Some("veil-no-such-user-b382".to_string()),
            ..Default::default()
        };
        assert!(resolve_privilege_ids_as_root(&missing).is_err());

        let none = resolve_privilege_ids_as_root(&crate::GlobalSecurityConfig::default()).unwrap();
        assert!(none.user.is_none() && none.group.is_none());
    }

    /// raise_nofile_limit が panic せず、soft limit が呼び出し前以上・hard 以下に
    /// なること（B-44 第4段）。到達値は環境（コンテナ/権限）依存のため、
    /// 非減少と上限内のみを検証する。Windows には rlimit が無い（no-op 実装）ため unix 限定。
    #[cfg(unix)]
    #[test]
    fn test_raise_nofile_limit_non_decreasing() {
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: 有効なスタック上の rlimit 構造体への書き込みのみ。
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
            0
        );

        raise_nofile_limit();

        let mut after = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: 同上。
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) },
            0
        );
        assert!(
            after.rlim_cur >= before.rlim_cur,
            "soft limit must not decrease"
        );
        assert!(after.rlim_cur <= after.rlim_max);
    }

    /// create_reuseport_cbpf_program が B-76 で定めた 5 命令
    /// （RXHASH ロード→0判定分岐→CPUフォールバック→MOD→RET）を生成することを確認する。
    #[cfg(target_os = "linux")]
    #[test]
    fn test_create_reuseport_cbpf_program_instructions() {
        let program = create_reuseport_cbpf_program(4);
        assert_eq!(program.len(), 5);

        // 命令0: LD A, [SKF_AD_OFF + SKF_AD_RXHASH]
        assert_eq!(
            program[0].code,
            (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16
        );
        assert_eq!(program[0].k, (SKF_AD_OFF + SKF_AD_RXHASH as i32) as u32);

        // 命令1: JEQ A, #0 (jt=0: hashが0ならCPUフォールバックへ, jf=1: 非0なら1個飛ばす)
        assert_eq!(
            program[1].code,
            (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16
        );
        assert_eq!(program[1].k, 0);
        assert_eq!(program[1].jt, 0);
        assert_eq!(program[1].jf, 1);

        // 命令2: LD A, [SKF_AD_OFF + SKF_AD_CPU]
        assert_eq!(
            program[2].code,
            (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16
        );
        assert_eq!(program[2].k, (SKF_AD_OFF + SKF_AD_CPU as i32) as u32);

        // 命令3: ALU MOD #num_workers
        assert_eq!(
            program[3].code,
            (libc::BPF_ALU | libc::BPF_MOD | libc::BPF_K) as u16
        );
        assert_eq!(program[3].k, 4);

        // 命令4: RET A
        assert_eq!(program[4].code, (libc::BPF_RET | libc::BPF_A) as u16);
    }

    /// 範囲の振り分け（F-303）は MOD の後に ADD #base を挟む。base 0 は従来の 5 命令と同じ
    #[cfg(target_os = "linux")]
    #[test]
    fn test_create_reuseport_cbpf_range_program_adds_base() {
        assert_eq!(
            create_reuseport_cbpf_range_program(0, 4)
                .iter()
                .map(|i| (i.code, i.k))
                .collect::<Vec<_>>(),
            create_reuseport_cbpf_program(4)
                .iter()
                .map(|i| (i.code, i.k))
                .collect::<Vec<_>>()
        );
        let program = create_reuseport_cbpf_range_program(4, 2);
        assert_eq!(program.len(), 6);
        assert_eq!(
            program[3].code,
            (libc::BPF_ALU | libc::BPF_MOD | libc::BPF_K) as u16
        );
        assert_eq!(program[3].k, 2);
        assert_eq!(
            program[4].code,
            (libc::BPF_ALU | libc::BPF_ADD | libc::BPF_K) as u16
        );
        assert_eq!(program[4].k, 4);
        assert_eq!(program[5].code, (libc::BPF_RET | libc::BPF_A) as u16);
    }

    /// num_workers == 0 は max(1) でガードされ、0除算にならないこと。
    #[cfg(target_os = "linux")]
    #[test]
    fn test_create_reuseport_cbpf_program_guards_zero_workers() {
        let program = create_reuseport_cbpf_program(0);
        assert_eq!(program[3].k, 1);
    }

    /// B-76 再発防止: 実際に SO_REUSEPORT リスナー4本へ200接続を流し、
    /// 受理したリスナーの分布が1本（例えばワーカー0）に100%偏らないことを検証する。
    /// カーネルが SO_ATTACH_REUSEPORT_CBPF を拒否する環境（コンテナの制限等）では
    /// アタッチが Err になるため、その場合はテストをスキップする。
    #[cfg(target_os = "linux")]
    #[test]
    // 理由付き allow: 単体テストのクライアント接続（同期 connect）とカーネルの
    // accept 分散待ち（sleep）。いずれもテストコードであり、データプレーンの
    // ホットパスではない（docs/dev/workflow-and-testing.md「コーディング規約」のテスト/ベンチは理由付き個別 allow）。
    #[allow(clippy::disallowed_methods)]
    fn test_reuseport_cbpf_accept_distribution_not_pinned_to_one_worker() {
        use std::net::{TcpListener as StdTcpListener, TcpStream};
        use std::os::unix::io::{AsRawFd, FromRawFd};

        const NUM_LISTENERS: usize = 4;
        const NUM_CONNECTIONS: usize = 200;

        // 依存を増やさないため、libc を直接叩いて SO_REUSEADDR + SO_REUSEPORT 付きの
        // リスナーを作る（`port == 0` を渡すとカーネルが空きポートを割り当てる）。
        fn make_reuseport_listener(port: u16) -> io::Result<StdTcpListener> {
            // SAFETY: 生成した fd はエラー時に確実に close し、成功時のみ所有権を
            // StdTcpListener へ渡す（二重解放・リーク無し）。
            unsafe {
                let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }

                let optval: libc::c_int = 1;
                let opt_size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_REUSEADDR,
                    &optval as *const _ as *const libc::c_void,
                    opt_size,
                ) < 0
                    || libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_REUSEPORT,
                        &optval as *const _ as *const libc::c_void,
                        opt_size,
                    ) < 0
                {
                    let e = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(e);
                }

                let mut sin: libc::sockaddr_in = std::mem::zeroed();
                sin.sin_family = libc::AF_INET as libc::sa_family_t;
                sin.sin_port = port.to_be();
                sin.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
                let ret = libc::bind(
                    fd,
                    &sin as *const _ as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                );
                if ret < 0 {
                    let e = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(e);
                }

                if libc::listen(fd, 1024) < 0 {
                    let e = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(e);
                }

                let listener = StdTcpListener::from_raw_fd(fd);
                listener.set_nonblocking(true)?;
                Ok(listener)
            }
        }

        // 1本目を port 0 で bind し、実際に割り当てられたポートを残り3本で共有する。
        let first = match make_reuseport_listener(0) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("skip: failed to create first SO_REUSEPORT listener: {e}");
                return;
            }
        };
        let addr = first.local_addr().expect("local_addr");

        let mut listeners = vec![first];
        for _ in 1..NUM_LISTENERS {
            match make_reuseport_listener(addr.port()) {
                Ok(l) => listeners.push(l),
                Err(e) => {
                    eprintln!("skip: failed to create additional SO_REUSEPORT listener: {e}");
                    return;
                }
            }
        }

        // 1本目にCBPFプログラムをアタッチする。
        if let Err(e) = attach_reuseport_cbpf(listeners[0].as_raw_fd(), NUM_LISTENERS) {
            eprintln!("skip: SO_ATTACH_REUSEPORT_CBPF not available in this environment: {e}");
            return;
        }

        // クライアント200本を接続する（サーバ側は非ブロッキングでaccept試行するのみ）。
        let mut clients = Vec::with_capacity(NUM_CONNECTIONS);
        for _ in 0..NUM_CONNECTIONS {
            match TcpStream::connect(addr) {
                Ok(s) => clients.push(s),
                Err(e) => panic!("failed to connect to {addr}: {e}"),
            }
        }

        // カーネルがバックログを処理する時間を与えつつ、各リスナーのaccept数を数える。
        let mut counts = [0usize; NUM_LISTENERS];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut accepted = 0usize;
        while accepted < NUM_CONNECTIONS && std::time::Instant::now() < deadline {
            for (i, l) in listeners.iter().enumerate() {
                while let Ok((_stream, _)) = l.accept() {
                    counts[i] += 1;
                    accepted += 1;
                }
            }
            if accepted < NUM_CONNECTIONS {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        drop(clients);

        let total: usize = counts.iter().sum();
        assert!(total > 0, "no connections were accepted at all");

        let max_share = counts.iter().copied().max().unwrap_or(0) as f64 / total as f64;
        assert!(
            max_share < 0.90,
            "accept distribution is pinned to one listener: {counts:?} (max share {max_share:.2})"
        );
    }
}
