//! 静的配信のパス解決 — `canonicalize()` を使わないカーネル封じ込め解決（F-153）
//!
//! `std::fs::canonicalize()` はパスの全コンポーネントに `readlink(2)` を発行する
//! （深い静的ルートでは 1 リクエストあたり 7 回、しかも全件エラーになることを実測で
//! 確認済み: `docs/backlog/features/F-153-static-open-resolve-beneath.md`）。
//!
//! ここでは代わりに「解決してから検査する」ではなく「カーネルに封じ込めさせる」方式で
//! 静的ルート配下のファイルを開く。
//!
//! - **Linux 5.6+**: `openat2(2)` を `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS` 付きで
//!   直接 syscall する（`libc` に高レベルラッパが無いため `open_how` 相当の構造体を自前定義）。
//! - **FreeBSD**: F-123 で実装済みの `security::capsicum` モジュール（`O_RESOLVE_BENEATH`
//!   付き `openat`）をそのまま再利用する（capability mode 以外でも使えるようにする）。
//! - **その他 OS / 上記が使えない場合**: 従来どおり `canonicalize()` + `metadata()` +
//!   含有チェックへフォールバックする（防御水準は変えない）。
//!
//! `openat2` が `ENOSYS`（カーネル 5.6 未満）/`EPERM`（seccomp 等でブロック）を返した
//! 場合は必ずフォールバックへ落ち、一度観測したらプロセス全体で以後フォールバックする
//! （毎リクエスト失敗する syscall を撃ち続けない）。**検査なしで open する経路は作らない**
//! （フェイルオープン厳禁）。
//!
//! ホットパスからは `runtime::offload` の専用ワーカースレッド内でのみ呼び出すこと
//! （AGENTS.md ホットパス絶対規則。ここに定義する関数自体は同期関数であり、
//! イベントループから直接呼んではならない）。

use std::fs::{File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Once;

use ftlog::info;
// `warn!` は Linux（openat2 実行時フォールバック検知）と FreeBSD（capsicum 経路）の
// 警告ログでのみ使う。それ以外のターゲットでは参照されず unused import になるため、
// 存在自体を cfg で絞る（`#[allow(unused)]` は規約で禁止）。
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use ftlog::warn;

/// 起動時ログ（どちらの解決経路を使っているか）は 1 回だけ出す。
static STARTUP_LOG_ONCE: Once = Once::new();
/// 実行時に openat2 が使えないと判明した場合の警告も 1 回だけ出す
/// （毎リクエスト ENOSYS を撃ち続けるのを防ぐための memoization と対になっている）。
///
/// `openat2` の実行時フォールバック判定は Linux 経路にしか存在しない
/// （FreeBSD は `O_RESOLVE_BENEATH` が使えるかを起動時に確定させる）ため、
/// Linux 以外ではこの静的変数もロガーも参照されない。`#[allow(dead_code)]` は
/// docs/dev/workflow-and-testing.md（コーディング規約）で禁止されているので cfg で存在自体を絞る。
#[cfg(target_os = "linux")]
static RUNTIME_FALLBACK_LOG_ONCE: Once = Once::new();

fn log_registration_result(beneath_active: bool) {
    // F-153: 静的配信のパス解決の方式を起動時に 1 回だけ出す。
    STARTUP_LOG_ONCE.call_once(|| {
        if beneath_active {
            info!(
                "static files: resolving paths inside the kernel \
                 (openat2 RESOLVE_BENEATH / capsicum O_RESOLVE_BENEATH)"
            );
        } else {
            info!(
                "static files: resolving paths with canonicalize() \
                 (no static root registered, or not supported on this platform)"
            );
        }
    });
}

/// Linux 経路専用（上記 `RUNTIME_FALLBACK_LOG_ONCE` のコメント参照）。
#[cfg(target_os = "linux")]
fn log_runtime_fallback_engaged(reason: &str) {
    // F-153: プロセス全体で 1 回だけ判定し、以後は再試行しない。
    RUNTIME_FALLBACK_LOG_ONCE.call_once(|| {
        warn!(
            "static files: openat2(RESOLVE_BENEATH) is unavailable ({}); \
             using canonicalize() from now on",
            reason
        );
    });
}

/// 静的ルートを登録する（設定ロード時に 1 回だけ呼ぶコールドパス）。
///
/// - Linux: 各ルートを `O_DIRECTORY` で open し、dirfd を保持する。
/// - FreeBSD: F-123 の `security::capsicum::init_static_dirfds` を再利用する
///   （capability mode の `cap_enter` 前後どちらでも安全に呼べる。`cap_enter` していなくても
///   dirfd 相対化自体は有効化される）。
/// - その他 OS: 何もしない（常にフォールバック）。
///
/// 登録に失敗したルート（ディレクトリでない・open 不可等）は警告を出して個別にスキップし、
/// 他のルートの登録は継続する（1 件の失敗で全体を諦めない）。
pub fn register_static_roots(roots: &[PathBuf]) {
    #[cfg(target_os = "linux")]
    {
        linux_impl::register(roots);
        log_registration_result(linux_impl::is_active());
    }
    #[cfg(target_os = "freebsd")]
    {
        match crate::security::capsicum::init_static_dirfds(roots) {
            Ok(()) => log_registration_result(crate::security::capsicum::static_serving_active()),
            Err(e) => {
                warn!(
                    "static files: failed to register capsicum directory fds for static roots \
                     (using canonicalize() instead): {}",
                    e
                );
                log_registration_result(false);
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _ = roots;
        log_registration_result(false);
    }
    set_configured_roots(roots);
}

// B-431: 設定の File のルートのうち登録できていないもの（リロードで足した・起動時に開けなかった）。登録済みの
// ルートの下にあると、その下のパスを外側のルートの dirfd で開いて外側の封じ込めで許してしまい（内側のルートの外を
// 指すシンボリックリンクが、外側の別のルートの保護された場所へ届く）、内側のルートの検査は開いたパス（生のパス）を
// そのまま通していた。そうしたパスは外側の dirfd で開かず、canonicalize の経路（正規化したパスで封じ込めを判定）へ回す
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
static UNREGISTERED_ROOTS: arc_swap::ArcSwapOption<Vec<PathBuf>> =
    arc_swap::ArcSwapOption::const_empty();
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
static HAS_UNREGISTERED_ROOTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 設定ロード（起動・リロード）のたびに、その設定の File のルートを渡す（コールドパス）。
///
/// 次のどれかなら `true`（呼び出し側は静的配信のキャッシュを捨てる）:
/// - 登録されていないルートの集合が変わって空でない（外側のルートの dirfd で開いて入れたエントリを使わせない。B-431）
/// - ルートのパスが前の読み込みと別のディレクトリ（デバイス・inode）を指す（シンボリックリンクの付け替え・
///   ディレクトリの差し替え。古い先から入れたエントリを使わせない。B-522）
///
/// Linux は、登録済みのルートのパスが別のディレクトリを指すようになっていれば、dirfd をその場で開き直す（B-522）。
pub fn set_configured_roots(roots: &[PathBuf]) -> bool {
    // B-522: 以前は起動時に開いた dirfd を使い続け、リンクを付け替えてリロードしても再起動まで古い先を配信した
    #[cfg(target_os = "linux")]
    let reopened = linux_impl::reopen_replaced(roots);
    #[cfg(not(target_os = "linux"))]
    let reopened = false;
    #[cfg(unix)]
    let moved = note_root_identities(roots);
    #[cfg(not(unix))]
    let moved = false;
    #[cfg(unix)]
    set_canonical_roots(roots);
    set_unregistered_roots(roots) || reopened || moved
}

#[cfg(all(target_os = "linux", feature = "cache"))]
pub(crate) use linux_impl::Reopen;

/// ディスクの監視のスレッド（`cache::watch`）が、ルート `root` の名前の差し替え（作られた・移されてきた）を捉えたときに
/// 呼ぶ（コールドパス。差し替えの通知ごとに 1 回）。リロードと同じ開き直し（`linux_impl::reopen`）で、登録済みのルートの
/// dirfd を今のパスが指すディレクトリへ差し替える。dirfd の表に無いルート（リロードで足した・1 つのファイル・起動時に
/// 開けなかったルート。名前で開く）は `None`。
///
/// B-546: 以前は監視が世代を進めてキャッシュを作り直させても、作り直すエントリは起動時（か最後のリロード）に開いた
/// dirfd から開いていたので、`watch = true` でもリロードするまで古い先を配信した。
#[cfg(all(target_os = "linux", feature = "cache"))]
pub(crate) fn reopen_static_root(root: &Path) -> Option<Reopen> {
    linux_impl::reopen_root(root)
}

/// 登録されていないルート（B-431）を覚える。集合が変わって空でなければ `true`
fn set_unregistered_roots(roots: &[PathBuf]) -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::sync::atomic::Ordering;
        let mut unregistered: Vec<PathBuf> = Vec::new();
        for r in roots {
            if !root_in_table(r) && !unregistered.contains(r) {
                unregistered.push(r.clone());
            }
        }
        let changed = UNREGISTERED_ROOTS
            .load()
            .as_deref()
            .map_or(!unregistered.is_empty(), |old| *old != unregistered);
        if unregistered.is_empty() {
            HAS_UNREGISTERED_ROOTS.store(false, Ordering::Relaxed);
            UNREGISTERED_ROOTS.store(None);
            false
        } else {
            UNREGISTERED_ROOTS.store(Some(std::sync::Arc::new(unregistered)));
            HAS_UNREGISTERED_ROOTS.store(true, Ordering::Relaxed);
            changed
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _ = roots;
        false
    }
}

// B-432: 設定の File のルート（ディレクトリ）の正規化した形（深い順）。canonicalize の経路で開くファイルは、この
// ルートからどの段でもシンボリックリンクをたどらずに開く（`open_canonical`）
#[cfg(unix)]
static CANONICAL_ROOTS: arc_swap::ArcSwapOption<Vec<PathBuf>> =
    arc_swap::ArcSwapOption::const_empty();

#[cfg(unix)]
fn set_canonical_roots(roots: &[PathBuf]) {
    let mut canonical: Vec<PathBuf> = Vec::new();
    for r in roots {
        // 理由付き allow: 設定ロード（起動・リロード）のコールドパス。capability mode 等で解決できないルートは
        // 入れない（そのルートの下は従来どおり名前で開く）
        #[allow(clippy::disallowed_methods)]
        let Ok(c) = std::fs::canonicalize(r) else {
            continue;
        };
        if c.is_dir() && !canonical.contains(&c) {
            canonical.push(c);
        }
    }
    canonical.sort_by_key(|c| std::cmp::Reverse(c.components().count()));
    CANONICAL_ROOTS.store((!canonical.is_empty()).then(|| std::sync::Arc::new(canonical)));
}

// B-522: 設定の File のルートのパスが最後の読み込みで指していたもの（パス → デバイス・inode。シンボリックリンクを
// 辿った先）。設定から外れたルートも残す（数はプロセスが一度でも設定したルートの数で抑えられる）
#[cfg(unix)]
type RootIdentity = (PathBuf, (u64, u64));
#[cfg(unix)]
static ROOT_IDENTITIES: std::sync::Mutex<Vec<RootIdentity>> = std::sync::Mutex::new(Vec::new());

/// 各ルートのパスが指すもの（デバイス・inode）を記録し、前の読み込みと変わったものがあれば `true`（コールドパス）。
/// 調べられないルート（無い・capability mode 等）は比べない
#[cfg(unix)]
fn note_root_identities(roots: &[PathBuf]) -> bool {
    use std::os::unix::fs::MetadataExt;
    let mut known = ROOT_IDENTITIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = false;
    for r in roots {
        // 理由付き allow: 設定ロード（起動・リロード）のコールドパス
        #[allow(clippy::disallowed_methods)]
        let Ok(m) = std::fs::metadata(r) else {
            continue;
        };
        let id = (m.dev(), m.ino());
        match known.iter_mut().find(|(p, _)| p == r) {
            Some((_, old)) if *old != id => {
                info!(
                    "static files: {:?} now refers to a different directory or file; cached entries are dropped",
                    r
                );
                *old = id;
                changed = true;
            }
            Some(_) => {}
            None => known.push((r.clone(), id)),
        }
    }
    changed
}

/// ディスクの監視のスレッドが開き直したルート `root` の今の先（デバイス・inode）を記録する（B-584）。
///
/// 以前は記録を変えなかったので、監視が追った付け替えの後の最初のリロードが、同じ付け替えをもう一度「別のディレクトリを
/// 指すようになった」と数え、info を出して静的配信のキャッシュを全部捨て直した。呼び出し側は開き直しの排他（`REOPEN`）を
/// 握ったまま呼ぶ（ロックの順は `REOPEN` → `ROOT_IDENTITIES`。逆の順に取る箇所は無い）
#[cfg(all(target_os = "linux", feature = "cache"))]
fn record_root_identity(root: &Path, id: (u64, u64)) {
    let mut known = ROOT_IDENTITIES.lock().unwrap_or_else(|e| e.into_inner());
    match known.iter_mut().find(|(p, _)| p == root) {
        Some((_, old)) => *old = id,
        None => known.push((root.to_path_buf(), id)),
    }
}

/// canonicalize で得たパスを開く（canonicalize の経路の open。offload の中で呼ぶ）。設定の静的ルートの下なら、
/// ルートからどの段でもシンボリックリンクをたどらずに開く（`canonicalize` と open の間に途中の段をシンボリックリンクへ
/// 入れ替えられても外を開かない）。どのルートの下でもなければ名前で開く（呼び出し側の封じ込めの検査が断る）
// 呼び出し元は静的配信のファイルキャッシュ（`cache` feature）だけ
#[cfg(all(unix, feature = "cache"))]
pub(crate) fn open_canonical(canonical: &Path) -> io::Result<File> {
    let roots = CANONICAL_ROOTS.load();
    if let Some(root) = roots
        .as_deref()
        .and_then(|v| v.iter().find(|r| canonical.starts_with(r)))
    {
        return open_beneath_no_symlinks(root, canonical);
    }
    // 理由付き allow: offload の専用ワーカースレッド内。O_NONBLOCK: 名前付きパイプの open は相手を待って止まる
    // （以前は属性を見て通常ファイルだけを開いていた）。開いた後で外す
    use std::os::unix::fs::OpenOptionsExt;
    #[allow(clippy::disallowed_methods)]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(canonical)?;
    clear_nonblock(&file)?;
    Ok(file)
}

/// open で付けた O_NONBLOCK を外す（配信の sendfile・pread の振る舞いを従来の fd と揃える）
#[cfg(unix)]
fn clear_nonblock(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: fd は開いている有効な fd。F_GETFL・F_SETFL は状態フラグを読み書きするだけ
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `start`（正規化したディレクトリ）の下の正規化したパス `canonical` を、`openat(O_NOFOLLOW)` で 1 段ずつ開く（B-432）。
/// 途中の段も最後の段もシンボリックリンクならたどらずに失敗する
#[cfg(unix)]
fn open_beneath_no_symlinks(start: &Path, canonical: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let rel = canonical.strip_prefix(start).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path resolves outside of the configured static root",
        )
    })?;
    // 理由付き allow: offload の専用ワーカースレッド内（ルートは設定の値）
    #[allow(clippy::disallowed_methods)]
    let mut cur = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(start)?;
    let mut comps = rel.components().peekable();
    while let Some(c) = comps.next() {
        let std::path::Component::Normal(name) = c else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected component in a canonical path",
            ));
        };
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let last = comps.peek().is_none();
        // 最後の段は O_NONBLOCK で開く（名前付きパイプの open は相手を待って止まる）。開いた後で外す
        flags |= if last {
            libc::O_NONBLOCK
        } else {
            libc::O_DIRECTORY
        };
        // SAFETY: `cur` は開いているディレクトリの fd、`name` は NUL 終端の 1 段の名前
        let fd = unsafe { libc::openat(cur.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat が返した所有権のある有効な fd
        cur = unsafe { File::from_raw_fd(fd) };
        if last {
            clear_nonblock(&cur)?;
        }
    }
    Ok(cur)
}

/// `root` が登録済みのルート（dirfd の表にある）か
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn root_in_table(root: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_impl::in_table(root)
    }
    #[cfg(target_os = "freebsd")]
    {
        crate::security::capsicum::is_static_dir_root(root)
    }
}

/// 登録済みのルート `registered` の dirfd で `full_path` を開いてはいけないか: その間にある登録されていないルートの下
/// （そのルート自身は除く。ルートのパスは設定の値）なら開かない（Linux は canonicalize の経路へ回す）
#[cfg(target_os = "linux")]
pub(crate) fn below_unregistered_root(registered: &Path, full_path: &Path) -> bool {
    if !HAS_UNREGISTERED_ROOTS.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    UNREGISTERED_ROOTS
        .load()
        .as_deref()
        .is_some_and(|holes| deepest_shadowing(holes, registered, full_path).is_some())
}

/// 登録済みのルート `registered` と `full_path` の間にある登録されていないルートのうち最も深いものを `f` に渡す
/// （無ければ `None`）。FreeBSD はそのルートを `registered` の dirfd の下に開いてから、その下に開く（capability mode
/// では canonicalize の経路を使えない。`security::capsicum` の `resolve_in`）
#[cfg(target_os = "freebsd")]
pub(crate) fn with_unregistered_root_below<R>(
    registered: &Path,
    full_path: &Path,
    f: impl FnOnce(Option<&Path>) -> R,
) -> R {
    if !HAS_UNREGISTERED_ROOTS.load(std::sync::atomic::Ordering::Relaxed) {
        return f(None);
    }
    let holes = UNREGISTERED_ROOTS.load();
    f(holes
        .as_deref()
        .and_then(|holes| deepest_shadowing(holes, registered, full_path)))
}

/// `holes`（登録されていないルート）のうち、`registered` より深く `full_path` を含む（`full_path` 自身は除く）もので
/// 最も深いもの
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn deepest_shadowing<'a>(
    holes: &'a [PathBuf],
    registered: &Path,
    full_path: &Path,
) -> Option<&'a Path> {
    holes
        .iter()
        .map(PathBuf::as_path)
        .filter(|h| {
            *h != registered
                && h.starts_with(registered)
                && full_path.starts_with(h)
                && full_path != *h
        })
        .max_by_key(|h| h.components().count())
}

/// リクエスト処理中（`runtime::offload` のワーカースレッド内）から呼ぶ統合エントリ。
///
/// `full_path` が登録済み静的ルート配下と判定できた場合のみ `Some` を返す。
/// - `Some(Ok((file, meta)))`: カーネル封じ込め経由で開けた（`readlink` ゼロ）。
/// - `Some(Err(e))`: 登録済みルート配下だが open/stat が失敗した（404 相当）。
///   **この場合は呼び出し側は canonicalize フォールバックへ再試行しないこと**
///   （openat2 が既に権威ある判定を返しているため、二重に緩い経路を試すと
///   フェイルオープンの入り口になる）。ただし `EXDEV`/`ELOOP`（絶対シンボリックリンク等、
///   `openat2` が該当パスだけを安全側に拒否したケース）は、ここへ到達する前に
///   `linux_impl` 内部で `fallback_open_beneath` により 1 回だけ再判定済みであり、
///   その結果（許可 or 拒否）がそのまま `Some` に入る。呼び出し側から見れば
///   常に権威ある最終判定として扱ってよい。
/// - `None`: 対象外（未登録ルート・本プラットフォーム未対応・openat2 が恒久的に
///   利用不可と判明済み）。呼び出し側は従来どおり `canonicalize()` ベースの
///   フォールバックへ進むこと。
///
/// **Linux 専用**（FreeBSD は F-123 の `security::capsicum::stat_static`/`open_static_ro`
/// が既に fstatat オンリー・open オンリーの最小コストな専用経路を持っており、ここで
/// 「まず open して fstat する」形に統一すると FreeBSD の方が却って高コストになる
/// （F-123 の既存最適化を退化させてしまう）。そのため FreeBSD の呼び出し側は引き続き
/// 個別に `security::capsicum` を直接使う。その他 OS は常にフォールバック）。
pub fn open_beneath_for_request(full_path: &Path) -> Option<io::Result<(File, Metadata)>> {
    #[cfg(target_os = "linux")]
    {
        linux_impl::open_for_request(full_path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = full_path;
        None
    }
}

/// 開いたファイルの属性（[`open_cached_for_request`]。`statx(2)` の `AT_STATX_DONT_SYNC` で得る）
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub struct CachedStat {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    pub is_file: bool,
    /// どのファイルか（B-546。`std::fs::Metadata` から作る [`super::FileId::of`] と同じ値）
    pub id: super::FileId,
}

/// ワーカーの上でブロックせずに開く（F-304。Linux 5.12+）。
///
/// [`open_beneath_for_request`] と同じ登録済みルートの dirfd へ `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS |
/// RESOLVE_CACHED)` を発行する。`RESOLVE_CACHED` は経路の解決がカーネルのキャッシュ（dentry）だけで済まないとき
/// （ディスクの読み込み・再検証が要るとき）は `EAGAIN` を返すので、ブロックしない。属性は
/// `statx(AT_STATX_DONT_SYNC)`（ネットワークのファイルシステムでもサーバへ問い合わせない）。名前付きパイプ・デバイスの
/// open で相手を待たないよう `O_NONBLOCK` で開き、通常ファイルだけ開いた後で外す（返す fd の状態は従来の経路と同じ）。
///
/// - `Some(Ok(..))`: 開けた。`Some(Err(..))`: 登録済みルートの配下で、キャッシュだけで「無い」等と決まった（404 相当）。
/// - `None`: ここでは決められない（キャッシュに無い・古いカーネル・未登録のルート・`EXDEV` 等で再判定が要る）。
///   呼び出し側は従来の offload の経路（[`open_beneath_for_request`]）へ進むこと。
#[cfg(target_os = "linux")]
pub fn open_cached_for_request(full_path: &Path) -> Option<io::Result<(File, CachedStat)>> {
    linux_impl::open_cached(None, full_path)
}

/// [`open_cached_for_request`] のルート指定版（F-154 の [`open_beneath_in_root`] と同じく、`root` の dirfd だけで開く）
#[cfg(target_os = "linux")]
pub fn open_cached_in_root(
    root: &Path,
    full_path: &Path,
) -> Option<io::Result<(File, CachedStat)>> {
    linux_impl::open_cached(Some(root), full_path)
}

/// 「このルートの」dirfd に対して相対 open する（F-154）。
///
/// `open_beneath_for_request` と異なり、探索対象を **呼び出し側が指定した `root` 一つ**
/// に限定する。`root` が指す dirfd に対して `openat2(RESOLVE_BENEATH)` を発行するため、
/// **カーネルがそのまま per-route の封じ込めになる**（`root` 以外のルート配下へは
/// 構造的に出られない）。呼び出し側は結果を得た後に「実際にどのルート配下へ解決されたか」
/// を `readlink` 等で再検査する必要が一切ない（B-65 が抱えていた `readlink` 1 回/リクエスト
/// を丸ごと削除できる）。
///
/// - `root` が登録済みルートで**ない**場合、または `full_path` が `root` の配下でない
///   場合（`strip_prefix` 失敗）は `None`（呼び出し側は `canonicalize` フォールバックへ）。
/// - `Some(Ok(..))`/`Some(Err(..))` の意味・EXDEV/ELOOP 時の 1 リクエスト限りの
///   フォールバック挙動は `open_beneath_for_request` と同じ（`fallback_open_beneath` を
///   `root`/`rel` に対して呼ぶため、これも per-route のまま維持される）。
///
/// Linux 専用（FreeBSD は `security::capsicum` が「どれかの登録済みルート」方式のまま
/// だが、`cache::sendfile_base_contains` が cap_enter 下で常に `true` を返す設計のため
/// そもそも `readlink` 相当の検査を行っておらず、本チケットが解消しようとしている問題が
/// 存在しない。FreeBSD 側の per-route 化は別途の検証環境が必要なため本チケットの範囲外
/// とする）。
pub fn open_beneath_in_root(root: &Path, full_path: &Path) -> Option<io::Result<(File, Metadata)>> {
    #[cfg(target_os = "linux")]
    {
        linux_impl::open_in_root(root, full_path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, full_path);
        None
    }
}

/// `open_beneath_in_root` が実際に高速経路（`root` が登録済み＋openat2 利用可）を
/// 使えるかどうかを **syscall を一切発行せず** 事前判定する（F-154、`has_fast_path` の
/// ルート指定版）。
pub fn has_fast_path_in_root(root: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_impl::is_registered_root(root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        false
    }
}

/// `root` が `full_path` を含む登録済みルートのうち最も深いもの（`open_beneath_for_request` が選ぶもの）か。
///
/// B-321: 外側のルートの dirfd で開いたエントリは、内側のルートの封じ込め（内側の外を指すシンボリックリンクの
/// 拒否）を経ていない。共有のキャッシュへ入れると、内側のルートの要求がヒットしてそのまま配っていた（F50）。
/// 共有してよいのは最も深いルートで開いたものだけ。Linux 以外は per-route の dirfd を使わないので常に true
pub fn is_strictest_root(root: &Path, full_path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_impl::strictest_root(full_path).is_none_or(|r| r == root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, full_path);
        true
    }
}

/// `open_beneath_for_request` が実際に高速経路（登録済みルート＋openat2 利用可）を
/// 使えるかどうかを **syscall を一切発行せず** 事前判定する（B-65）。
///
/// 静的配信のメタデータ+本体を 1 回の offload で取得する複合 API
/// （`cache::get_static_file_with_content`）が「1 回の offload で済む高速経路」か
/// 「従来どおり 2 回 offload するフォールバック経路」かを、offload を起動する **前**に
/// 決めるために使う（該当しない場合に offload を 1 回無駄撃ちしてからフォールバックすると
/// 往復が 3 回に増えてしまうため、この事前判定が必須）。
///
/// Linux 専用（FreeBSD は `security::capsicum::is_registered_static_root` を使う）。
pub fn has_fast_path(full_path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_impl::is_registered(full_path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = full_path;
        false
    }
}

/// 単発の封じ込め付き open（ルート dirfd を毎回新規 open する汎用版）。
///
/// `register_static_roots` による事前登録を必要としないため、テストや
/// アドホックな呼び出しに向く。ホットパスでは `open_beneath_for_request`
/// （登録済み dirfd を再利用する高速経路）を使うこと — こちらは呼び出しごとに
/// ルートディレクトリを開き直す分コストが高い。
///
/// 実装の分岐:
/// 1. Linux 5.6+: `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`。
/// 2. FreeBSD 13+: `openat(O_RESOLVE_BENEATH)`。
/// 3. 上記が使えない（古いカーネル・他 OS・ENOSYS/EPERM 観測後）:
///    `canonicalize()` + 含有チェック（従来どおりの防御）。
pub fn open_beneath(root: &Path, rel: &Path) -> io::Result<(File, Metadata)> {
    #[cfg(target_os = "linux")]
    if let Some(result) = linux_impl::open_beneath_fresh(root, rel) {
        return result;
    }
    #[cfg(target_os = "freebsd")]
    if let Some(result) = freebsd_impl::open_beneath_fresh(root, rel) {
        // O_RESOLVE_BENEATH は絶対シンボリックリンクを（リンク先がルート内でも）
        // ENOTCAPABLE で拒否する。Linux の EXDEV と同じく、この場合だけ従来経路で
        // 再判定する（`security::capsicum::retry_outside_capmode` と同じ方針）。
        match result {
            Err(ref e) if e.raw_os_error() == Some(libc::ENOTCAPABLE) => {}
            other => return other,
        }
    }
    fallback_open_beneath(root, rel)
}

/// フォールバック実装: `canonicalize()` + 含有チェック（従来の静的配信と同じ防御）。
///
/// `root` 自体も `canonicalize()` する（シンボリックリンクを含むルート設定でも
/// 正しく比較できるようにするため。cf. `cache::sendfile_base_contains` の
/// `canonical_base` と同じ考え方）。
fn fallback_open_beneath(root: &Path, rel: &Path) -> io::Result<(File, Metadata)> {
    let full = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let canonical_root = root.canonicalize()?;
    let canonical_full = full.canonicalize()?;
    if !canonical_full.starts_with(&canonical_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path resolves outside of the configured static root",
        ));
    }
    // B-432: 正規化したパスを名前で開き直さない（canonicalize と open の間に途中の段をシンボリックリンクへ入れ替えると、
    // 判定したのと別の、ルートの外のファイルを開いていた）。正規化したルートから 1 段ずつシンボリックリンクをたどらずに
    // 開く（フォールバック経路は offload の専用ワーカースレッド内から呼ばれる）
    #[cfg(unix)]
    let file = open_beneath_no_symlinks(&canonical_root, &canonical_full)?;
    // Windows の CreateFileW はディレクトリを FILE_FLAG_BACKUP_SEMANTICS 無しでは
    // 開けず ERROR_ACCESS_DENIED を返す。静的ルート直下（`rel` が空）や
    // ディレクトリ URL の解決が PermissionDenied になってしまうため付与する
    // （通常ファイルの open には影響しないフラグ）。
    #[allow(clippy::disallowed_methods)]
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&canonical_full)?
    };
    let meta = file.metadata()?;
    Ok((file, meta))
}

/// テスト専用: openat2/capsicum を経由せず、必ずフォールバック経路を通す。
/// 実装が openat2 経路と同じ判定を返すことを検証するために使う。
#[cfg(test)]
pub(crate) fn open_beneath_force_fallback(root: &Path, rel: &Path) -> io::Result<(File, Metadata)> {
    fallback_open_beneath(root, rel)
}

// ============================================================================
// Linux: openat2(2) 実装
// ============================================================================
#[cfg(target_os = "linux")]
mod linux_impl {
    use super::{fallback_open_beneath, info, log_runtime_fallback_engaged, warn};
    use ftlog::debug;
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{FromRawFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    /// `<linux/openat2.h>` の `struct open_how`。glibc/musl の `libc` クレートに
    /// 非 `#[non_exhaustive]` な形での公開が無いため自前定義する（ABI は安定済み）。
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    /// 登録済み静的ルート（config に書かれたパス原形 → ディレクトリ fd）。
    ///
    /// キーは **canonicalize しない生のパス**（capsicum::STATIC_DIRS と同じ設計）。
    /// 配信側の `full_path` は常にこの生の base_path を起点に join して構築されるため、
    /// `strip_prefix` による前方一致がここでは常に成立する。dirfd を開くための
    /// `libc::open` はプロセスの CWD 相対でも絶対でもどちらでも正しく動く。
    struct LinuxRoot {
        root: PathBuf,
        dirfd: RawFd,
    }

    static LINUX_ROOTS: OnceLock<Vec<LinuxRoot>> = OnceLock::new();
    /// 静的ルートの dirfd を開くフラグ（起動時の登録と開き直しで同じにする。開き直しは `dup3` に `O_CLOEXEC` を渡す）
    const ROOT_OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    /// openat2 が恒久的に使えないと判明したか（ENOSYS/EPERM を一度でも観測したら true）。
    static OPENAT2_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    pub(super) fn is_active() -> bool {
        LINUX_ROOTS.get().is_some_and(|v| !v.is_empty()) && !openat2_unavailable()
    }

    fn openat2_unavailable() -> bool {
        OPENAT2_UNAVAILABLE.load(Ordering::Relaxed)
    }

    fn mark_openat2_unavailable(reason: &str) {
        OPENAT2_UNAVAILABLE.store(true, Ordering::Relaxed);
        log_runtime_fallback_engaged(reason);
    }

    pub(super) fn register(roots: &[std::path::PathBuf]) {
        let mut dirs: Vec<LinuxRoot> = Vec::new();
        for root in roots {
            if dirs.iter().any(|d| &d.root == root) {
                continue;
            }
            let cpath = match CString::new(root.as_os_str().as_bytes()) {
                Ok(c) => c,
                Err(_) => {
                    warn_skip(root, "path contains NUL byte");
                    continue;
                }
            };
            // 理由付き allow: 起動時コールドパス（設定ロード時に 1 回だけ）。
            #[allow(clippy::disallowed_methods)]
            let fd = unsafe { libc::open(cpath.as_ptr(), ROOT_OPEN_FLAGS) };
            if fd < 0 {
                let e = io::Error::last_os_error();
                // 1 ファイルのルート（`path` がファイル）はディレクトリの封じ込めが要らない（B-280。以前は警告していた）
                if e.raw_os_error() == Some(libc::ENOTDIR) {
                    debug!(
                        "static files: {:?} is a file, not registered as a static root",
                        root
                    );
                } else {
                    warn_skip(root, &e.to_string());
                }
                continue;
            }
            info!(
                "static files: registered static root {:?} (dirfd={}, resolved with openat2 RESOLVE_BENEATH)",
                root, fd
            );
            dirs.push(LinuxRoot {
                root: root.clone(),
                dirfd: fd,
            });
        }
        // 入れ子のルート（`/srv` と `/srv/public`）では内側を先に見る（B-305）。パスが前方一致した最初のルートの
        // dirfd で開くので、外側が先だと内側のルートの相対シンボリックリンク（`../private/x`）を外側の封じ込めで
        // 許してしまい、別のルート（認証・IP 制限付き）配下のファイルを配れた
        dirs.sort_by_key(|r| std::cmp::Reverse(r.root.components().count()));
        // 複数回呼ばれても 2 回目以降は無視される（設定ロードは通常起動時 1 回のみ）。リロードは登録済みのルートの
        // dirfd を開き直すだけで、表そのものは作り直さない（`reopen_replaced`）
        let _ = LINUX_ROOTS.set(dirs);
    }

    /// 開いている fd が指すもの（デバイス・inode）
    fn fd_identity(fd: RawFd) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: fd は呼び出し側が持つ開いている fd。`ManuallyDrop` で包み、ここでは閉じない
        let file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        let m = file.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    /// 1 つのルートの開き直しの結果
    pub(crate) enum Reopen {
        /// 今のパスも dirfd と同じディレクトリを指す
        Unchanged,
        /// dirfd を今のパスが指すディレクトリへ差し替えた
        Replaced,
        /// 開けない・差し替えられない（dirfd は前のディレクトリのまま）
        Failed(io::Error),
    }

    /// 開き直しを順に行う（設定のリロード〈SIGHUP と VDS は同時に走り得る〉とディスクの監視のスレッド。B-546）
    static REOPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_reopen() -> std::sync::MutexGuard<'static, ()> {
        REOPEN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 登録済みのルート `r` のパスを開き直し、今のパスが dirfd と別のディレクトリ（デバイス・inode）を指していれば、
    /// dirfd を新しいディレクトリへ差し替える（コールドパス。呼び出し側は `REOPEN` を握る）。
    ///
    /// B-522: 以前は起動時に開いた dirfd を使い続け、`path` のシンボリックリンクを付け替えて（`ln -sfn`）リロードしても、
    /// 再起動するまで古い先を配信した。B-546: ディスクの監視（`watch = true`）がルートの差し替えを捉えたときも、同じこの
    /// 関数で開き直す（以前は監視が世代を進めても、作り直すエントリは古い dirfd から開いていた）。
    ///
    /// 差し替えは `dup3(新しい fd, dirfd, O_CLOEXEC)` で、dirfd の番号はそのまま指す先だけを原子的に替える（開くフラグは
    /// 起動時と同じ `ROOT_OPEN_FLAGS`）。要求の経路は表の番号を読むだけなので、読むもの・syscall・ロックは増えない。番号は
    /// プロセスの終わりまで閉じない（閉じた番号を別の open が再利用して、走っている要求が別のファイルを基点にすることは
    /// 起きない）。`openat2` を発行中の要求は、カーネルがその呼び出しの間だけ古いディレクトリの参照を持つので、差し替えと
    /// 重なっても古い先か新しい先のどちらか一方で解決する（1 回の open の中で混ざらない）。古いディレクトリは、その参照
    /// （と開いたファイル）が無くなったときにカーネルが閉じる。差し替えの前に開いたファイルで応えている要求は、そのファイルを
    /// 最後まで使う。
    ///
    /// 開けないルート（消えた・ディレクトリでなくなった・呼んだスレッドの Landlock の外）は前の dirfd のまま（`Failed`）。
    fn reopen(r: &LinuxRoot) -> Reopen {
        let cpath = match CString::new(r.root.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => {
                return Reopen::Failed(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains NUL byte",
                ))
            }
        };
        // SAFETY: cpath は NUL 終端のパス（設定ロード・監視のスレッドのコールドパス）
        let fd = unsafe { libc::open(cpath.as_ptr(), ROOT_OPEN_FLAGS) };
        if fd < 0 {
            return Reopen::Failed(io::Error::last_os_error());
        }
        let result = match fd_identity(fd) {
            Err(e) => Reopen::Failed(e),
            Ok(fresh) if fd_identity(r.dirfd).is_ok_and(|old| old == fresh) => Reopen::Unchanged,
            // SAFETY: fd は上で開いた fd、r.dirfd は表が持つ開いている fd（番号は閉じない）。dup3 は r.dirfd が指す
            // ものを fd と同じディレクトリへ原子的に置き換える
            Ok(_) if unsafe { libc::dup3(fd, r.dirfd, libc::O_CLOEXEC) } < 0 => {
                Reopen::Failed(io::Error::last_os_error())
            }
            Ok(_) => {
                info!(
                    "static files: static root {:?} now refers to a different directory; reopened (dirfd={})",
                    r.root, r.dirfd
                );
                Reopen::Replaced
            }
        };
        // SAFETY: fd は上で開いた fd（dup3 の後も別の番号として残っている）
        unsafe { libc::close(fd) };
        result
    }

    /// 登録済みの全部のルートを開き直す（設定ロードのたび。コールドパス）。差し替えたものがあれば `true`。
    ///
    /// 開けないルートは前の dirfd のまま（設定のルートなら警告する。設定から外れた登録済みのルートは記録だけ）。
    pub(super) fn reopen_replaced(configured: &[std::path::PathBuf]) -> bool {
        let Some(roots) = LINUX_ROOTS.get() else {
            return false;
        };
        let _serial = lock_reopen();
        let mut replaced = false;
        for r in roots {
            match reopen(r) {
                Reopen::Replaced => replaced = true,
                Reopen::Unchanged => {}
                Reopen::Failed(e) if configured.contains(&r.root) => warn!(
                    "static files: could not reopen static root {:?} ({}); serving the directory opened before",
                    r.root, e
                ),
                Reopen::Failed(e) => debug!(
                    "static files: could not reopen static root {:?} that is no longer configured: {}",
                    r.root, e
                ),
            }
        }
        replaced
    }

    /// 登録済みのルート `root`（パスの文字列が表と一致するもの）だけを開き直す（ディスクの監視のスレッド。B-546）。
    /// 表に無ければ `None`
    #[cfg(feature = "cache")]
    pub(super) fn reopen_root(root: &Path) -> Option<Reopen> {
        let r = LINUX_ROOTS.get()?.iter().find(|r| r.root == root)?;
        let _serial = lock_reopen();
        let result = reopen(r);
        // B-584: 次のリロードが同じ付け替えを数え直さないよう、今の先を記録する（開き直しの排他の中で）
        if matches!(result, Reopen::Replaced) {
            if let Ok(id) = fd_identity(r.dirfd) {
                super::record_root_identity(&r.root, id);
            }
        }
        Some(result)
    }

    fn warn_skip(root: &Path, reason: &str) {
        warn!(
            "static files: could not open static root {:?} as a directory; \
             this root is resolved with canonicalize() instead: {}",
            root, reason
        );
    }

    /// `open_how` を用いた raw `openat2(2)` 呼び出し。
    ///
    /// SAFETY: `dirfd` は呼び出し元が所有する有効なディレクトリ fd（登録済み dirfd、
    /// または呼び出し元が直前に open した一時 dirfd）であること。`rel`/`how` は
    /// syscall 実行中のみ有効なスタック上の値。
    fn raw_openat2(dirfd: RawFd, rel: &std::ffi::CStr) -> io::Result<RawFd> {
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS,
        };
        let ret = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dirfd,
                rel.as_ptr(),
                &how as *const OpenHow as *const libc::c_void,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ret as RawFd)
        }
    }

    /// `openat2` 自体が恒久的に使えない（カーネルが対応していない・seccomp 等で
    /// ブロックされている）ことを示すエラー。これを観測したら `OPENAT2_UNAVAILABLE`
    /// をメモ化し、以後は毎リクエスト失敗する syscall を撃たずフォールバックへ回る。
    fn is_unsupported(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EOPNOTSUPP)
        )
    }

    /// `openat2` は使えるが、**この特定のパスだけ** `RESOLVE_BENEATH` が安全側に倒して
    /// 拒否したことを示すエラー。恒久フォールバックへは倒さず、このリクエスト限りで
    /// `fallback_open_beneath`（`canonicalize()` + 含有チェック）にもう一度だけ判定させる。
    ///
    /// - `EXDEV`: `RESOLVE_BENEATH` は**絶対パスを指すシンボリックリンク**を、
    ///   リンク先がルート内かどうかに関わらず一律拒否する仕様
    ///   （`openat2(2)`: "This causes absolute symbolic links ... to be rejected"）。
    ///   `/var/www/current -> /var/www/releases/vNNN` のような、デプロイで極めて一般的な
    ///   絶対シンボリックリンクが `canonicalize()` では従来問題なく配信できていたため、
    ///   ここで一律 404 にすると回帰になる。フォールバックの含有チェックが最終防御を担う
    ///   （「速い経路で弾かれたものだけ安全な遅い経路で確認し直す」構造であり、
    ///   フェイルオープンではない）。
    /// - `ELOOP`: `RESOLVE_NO_MAGICLINKS` がマジックリンク（`/proc/self/fd/N` 等の
    ///   非通常シンボリックリンク）や過度なシンボリックリンクの入れ子を拒否した際にも
    ///   返り得る。`openat2` そのものが使えないわけではなく該当パス固有の事情のため、
    ///   `EXDEV` と同様に扱う（防御的措置。実際に観測された報告は無いが、
    ///   フォールバックの含有チェックが最終判定を行うため安全側に倒しても害はない）。
    fn is_retry_fallback(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ELOOP))
    }

    fn path_to_rel_cstring(rel: &Path) -> io::Result<CString> {
        if rel.as_os_str().is_empty() {
            Ok(CString::new(".").unwrap())
        } else {
            CString::new(rel.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
        }
    }

    fn finish(fd: RawFd) -> io::Result<(File, std::fs::Metadata)> {
        // SAFETY: openat2 が返した所有権のある有効な fd。
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        Ok((file, meta))
    }

    /// `root` が dirfd の表にあるか（openat2 の可否は見ない。B-431）
    pub(super) fn in_table(root: &Path) -> bool {
        LINUX_ROOTS
            .get()
            .is_some_and(|roots| roots.iter().any(|r| r.root == root))
    }

    /// `full_path` を開くのに使う登録済みのルート（前方一致した最初の = 最も深いもの）。その間にある登録されて
    /// いないルートの下なら使わない（B-431）
    fn any_root(full_path: &Path) -> Option<&'static LinuxRoot> {
        let r = LINUX_ROOTS
            .get()?
            .iter()
            .find(|r| full_path.starts_with(&r.root))?;
        (!super::below_unregistered_root(&r.root, full_path)).then_some(r)
    }

    /// `full_path` が登録済み静的ルート配下かどうかを syscall なしで判定する（B-65）。
    pub(super) fn is_registered(full_path: &Path) -> bool {
        if openat2_unavailable() {
            return false;
        }
        any_root(full_path).is_some()
    }

    /// `root` が登録済みルートかどうかを syscall なしで判定する（F-154）。
    pub(super) fn is_registered_root(root: &Path) -> bool {
        if openat2_unavailable() {
            return false;
        }
        match LINUX_ROOTS.get() {
            Some(roots) => roots.iter().any(|r| r.root == root),
            None => false,
        }
    }

    /// `root` の登録済み dirfd に対してのみ相対 open する高速経路（F-154）。
    /// `open_for_request` と異なり、`root` 以外のルートは一切探索しない
    /// （呼び出し側が「このリクエストを処理しているルート」を明示するため、
    /// カーネルの `RESOLVE_BENEATH` がそのまま per-route の封じ込めになる）。
    pub(super) fn open_in_root(
        root: &Path,
        full_path: &Path,
    ) -> Option<io::Result<(File, std::fs::Metadata)>> {
        if openat2_unavailable() {
            return None;
        }
        let roots = LINUX_ROOTS.get()?;
        let r = roots.iter().find(|r| r.root == root)?;
        let rel = full_path.strip_prefix(root).ok()?;
        let rel_c = match path_to_rel_cstring(rel) {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        Some(match raw_openat2(r.dirfd, &rel_c) {
            Ok(fd) => finish(fd),
            Err(e) if is_unsupported(&e) => {
                mark_openat2_unavailable(&e.to_string());
                return None;
            }
            // EXDEV/ELOOP: このパスだけ openat2 が安全側に拒否した。1 リクエスト限りで
            // canonicalize + 含有チェックへ再判定させる（`root`/`rel` を渡すため、
            // この再判定も per-route のまま維持される）。
            Err(e) if is_retry_fallback(&e) => fallback_open_beneath(root, rel),
            Err(e) => Err(e),
        })
    }

    /// 登録済み dirfd を使う高速経路（ホットパス用。ルート open をやり直さない）。
    /// `full_path` を含む登録済みルートのうち最も深いもの（ルートは深い順に並ぶ）
    pub(super) fn strictest_root(full_path: &Path) -> Option<&'static Path> {
        LINUX_ROOTS
            .get()?
            .iter()
            .find(|r| full_path.starts_with(&r.root))
            .map(|r| r.root.as_path())
    }

    pub(super) fn open_for_request(
        full_path: &Path,
    ) -> Option<io::Result<(File, std::fs::Metadata)>> {
        if openat2_unavailable() {
            return None;
        }
        let r = any_root(full_path)?;
        let rel = full_path.strip_prefix(&r.root).ok()?;
        let rel_c = match path_to_rel_cstring(rel) {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        Some(match raw_openat2(r.dirfd, &rel_c) {
            Ok(fd) => finish(fd),
            Err(e) if is_unsupported(&e) => {
                mark_openat2_unavailable(&e.to_string());
                return None;
            }
            // EXDEV/ELOOP: このパスだけ openat2 が安全側に拒否した（絶対
            // シンボリックリンク等）。恒久フォールバックへは倒さず、1 リクエスト
            // 限りで canonicalize + 含有チェックにもう一度だけ判定させる
            // （`is_retry_fallback` のコメント参照。フェイルオープンではない）。
            Err(e) if is_retry_fallback(&e) => fallback_open_beneath(&r.root, rel),
            Err(e) => Err(e),
        })
    }

    /// `RESOLVE_CACHED`（Linux 5.12+）が使えないと分かったか（`EINVAL` を一度でも観測したら true）
    static RESOLVE_CACHED_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    /// `<linux/openat2.h>` の `RESOLVE_CACHED`
    const RESOLVE_CACHED: u64 = 0x20;
    /// `<linux/fcntl.h>` の `AT_STATX_DONT_SYNC`（キャッシュの属性をそのまま返す）
    const AT_STATX_DONT_SYNC: libc::c_int = 0x4000;
    /// `<linux/stat.h>` の `STATX_TYPE | STATX_MODE | STATX_MTIME | STATX_INO | STATX_SIZE`
    const STATX_WANTED: u32 = 0x1 | 0x2 | 0x40 | 0x100 | 0x200;
    const STATX_MTIME: u32 = 0x40;

    /// `<linux/stat.h>` の `struct statx_timestamp`
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct StatxTimestamp {
        tv_sec: i64,
        tv_nsec: u32,
        reserved: i32,
    }

    /// `<linux/stat.h>` の `struct statx`（256 バイト。`libc` クレートの定義は glibc と musl で揃っていないので
    /// 自前で持つ。ABI は安定。読むのは mask・mode・ino・size・mtime・dev だけで、残りはカーネルが書く領域として持つ）
    #[repr(C)]
    #[derive(Default)]
    struct Statx {
        mask: u32,
        blksize: u32,
        attributes: u64,
        nlink: u32,
        uid: u32,
        gid: u32,
        mode: u16,
        spare0: u16,
        ino: u64,
        size: u64,
        blocks: u64,
        attributes_mask: u64,
        atime: StatxTimestamp,
        btime: StatxTimestamp,
        ctime: StatxTimestamp,
        mtime: StatxTimestamp,
        rdev_major: u32,
        rdev_minor: u32,
        dev_major: u32,
        dev_minor: u32,
        rest: [u64; 14],
    }

    const _: () = assert!(std::mem::size_of::<Statx>() == 256);

    /// 開いている fd の属性をキャッシュから読む（ブロックしない）
    fn statx_dont_sync(fd: RawFd) -> io::Result<super::CachedStat> {
        let mut st = Statx::default();
        // SAFETY: fd は呼び出し側が持つ有効な fd。パスは空の C 文字列（AT_EMPTY_PATH で fd 自身を指す）、
        // st は 256 バイトの書き込み先
        let ret = unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | AT_STATX_DONT_SYNC,
                STATX_WANTED,
                &mut st as *mut Statx as *mut libc::c_void,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(super::CachedStat {
            len: st.size,
            modified: (st.mask & STATX_MTIME != 0)
                .then(|| statx_time(st.mtime))
                .flatten(),
            is_file: u32::from(st.mode) & libc::S_IFMT == libc::S_IFREG,
            // ino と装置の番号は mask を見ずに読む（`std::fs::Metadata` も同じ。どちらの経路で作ったエントリも同じ値にする）
            id: super::super::FileId::from_statx(st.dev_major, st.dev_minor, st.ino),
        })
    }

    /// `statx_timestamp` を `SystemTime` へ（`std::fs::Metadata::modified` と同じ値）
    fn statx_time(t: StatxTimestamp) -> Option<std::time::SystemTime> {
        let nanos = std::time::Duration::from_nanos(u64::from(t.tv_nsec));
        if t.tv_sec >= 0 {
            std::time::SystemTime::UNIX_EPOCH
                .checked_add(std::time::Duration::from_secs(t.tv_sec as u64))?
                .checked_add(nanos)
        } else {
            std::time::SystemTime::UNIX_EPOCH
                .checked_sub(std::time::Duration::from_secs(t.tv_sec.unsigned_abs()))?
                .checked_add(nanos)
        }
    }

    /// [`super::open_cached_for_request`]・[`super::open_cached_in_root`] の Linux 実装（F-304）。要求ごとに確保しない
    /// （パスはスタックへ写す）
    pub(super) fn open_cached(
        root: Option<&Path>,
        full_path: &Path,
    ) -> Option<io::Result<(File, super::CachedStat)>> {
        if openat2_unavailable() || RESOLVE_CACHED_UNAVAILABLE.load(Ordering::Relaxed) {
            return None;
        }
        let r = match root {
            // ルート指定（`open_in_root` と同じ。そのルートの dirfd だけ）
            Some(root) => LINUX_ROOTS.get()?.iter().find(|r| r.root == root)?,
            // `open_for_request` と同じルート（前方一致した最初の = 最も深いもの。B-431）
            None => any_root(full_path)?,
        };
        let rel = full_path.strip_prefix(&r.root).ok()?.as_os_str().as_bytes();
        let rel = if rel.is_empty() { b".".as_slice() } else { rel };
        let mut buf = [0u8; 1024];
        // 長いパス・NUL を含むパスは従来の経路で扱う
        if rel.len() >= buf.len() || rel.contains(&0) {
            return None;
        }
        buf[..rel.len()].copy_from_slice(rel);
        // O_NONBLOCK: 名前付きパイプ・デバイスの open は相手を待って止まる（RESOLVE_CACHED は経路の解決だけを縛る）。
        // 通常ファイルは開いた後で外す（配信の sendfile・pread の振る舞いを従来の fd と揃える）
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64,
            mode: 0,
            resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS | RESOLVE_CACHED,
        };
        // SAFETY: dirfd は登録済みのルートの fd（プロセスの終わりまで開いている）。buf は NUL 終端の
        // パス（上で長さを確かめた）、how はこの呼び出しの間だけ有効なスタックの値
        let ret = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                r.dirfd,
                buf.as_ptr(),
                &how as *const OpenHow as *const libc::c_void,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if ret < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                // 解決にディスクの読み込み・再検証が要る: offload の経路で開く
                Some(libc::EAGAIN) => None,
                // RESOLVE_CACHED を知らないカーネル（5.12 未満）。以後は試さない
                Some(libc::EINVAL) => {
                    RESOLVE_CACHED_UNAVAILABLE.store(true, Ordering::Relaxed);
                    None
                }
                // openat2 が使えない・このパスだけ再判定が要る（EXDEV/ELOOP）: offload の経路が判定と記録をする
                _ if is_unsupported(&e) || is_retry_fallback(&e) => None,
                _ => Some(Err(e)),
            };
        }
        let fd = ret as RawFd;
        // SAFETY: openat2 が返した所有権のある有効な fd
        let file = unsafe { File::from_raw_fd(fd) };
        let st = match statx_dont_sync(fd) {
            Ok(st) => st,
            // 属性が読めない: 閉じて従来の経路へ
            Err(_) => return None,
        };
        // SAFETY: fd は上で開いた有効な fd。F_SETFL の 0 は O_NONBLOCK を外す（他の状態フラグは付けていない）
        if st.is_file && unsafe { libc::fcntl(fd, libc::F_SETFL, 0) } < 0 {
            return None;
        }
        Some(Ok((file, st)))
    }

    /// ルートを毎回新規 open する汎用版（テスト・アドホック呼び出し向け）。
    pub(super) fn open_beneath_fresh(
        root: &Path,
        rel: &Path,
    ) -> Option<io::Result<(File, std::fs::Metadata)>> {
        if openat2_unavailable() {
            return None;
        }
        let root_c = match CString::new(root.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => {
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "root path contains NUL byte",
                )))
            }
        };
        // 理由付き allow: テスト・アドホック呼び出し専用の低頻度経路（ホットパスは
        // `open_for_request` の登録済み dirfd を使う）。
        #[allow(clippy::disallowed_methods)]
        let dirfd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dirfd < 0 {
            return Some(Err(io::Error::last_os_error()));
        }
        let rel_c = match path_to_rel_cstring(rel) {
            Ok(c) => c,
            Err(e) => {
                unsafe { libc::close(dirfd) };
                return Some(Err(e));
            }
        };
        let result = match raw_openat2(dirfd, &rel_c) {
            Ok(fd) => Some(finish(fd)),
            Err(e) if is_unsupported(&e) => {
                mark_openat2_unavailable(&e.to_string());
                None
            }
            // EXDEV/ELOOP: このパスだけ openat2 が安全側に拒否した。dirfd はここで
            // 不要になった（フォールバックは root を自前で canonicalize して開き直す）
            // ので先に close してから 1 リクエスト限りの再判定を行う。
            Err(e) if is_retry_fallback(&e) => {
                unsafe { libc::close(dirfd) };
                return Some(fallback_open_beneath(root, rel));
            }
            Err(e) => Some(Err(e)),
        };
        unsafe { libc::close(dirfd) };
        result
    }

    #[cfg(test)]
    pub(super) fn reset_for_test() {
        OPENAT2_UNAVAILABLE.store(false, Ordering::Relaxed);
    }
}

// ============================================================================
// FreeBSD: capsicum（F-123）の O_RESOLVE_BENEATH を使った汎用版
// ============================================================================
#[cfg(target_os = "freebsd")]
mod freebsd_impl {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;
    use std::path::Path;

    /// ルートを毎回新規 open する汎用版（テスト・アドホック呼び出し向け）。
    /// 登録済み dirfd を使うホットパスは `security::capsicum::open_static_ro`
    /// （`open_beneath_for_request` から直接呼ぶ）を使う。
    pub(super) fn open_beneath_fresh(
        root: &Path,
        rel: &Path,
    ) -> Option<io::Result<(File, std::fs::Metadata)>> {
        let root_c = CString::new(root.as_os_str().as_bytes()).ok()?;
        // 理由付き allow: テスト・アドホック呼び出し専用の低頻度経路。
        #[allow(clippy::disallowed_methods)]
        let dirfd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dirfd < 0 {
            return Some(Err(io::Error::last_os_error()));
        }
        let rel_c = if rel.as_os_str().is_empty() {
            CString::new(".").unwrap()
        } else {
            match CString::new(rel.as_os_str().as_bytes()) {
                Ok(c) => c,
                Err(_) => {
                    unsafe { libc::close(dirfd) };
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "rel path contains NUL byte",
                    )));
                }
            }
        };
        let fd = unsafe {
            libc::openat(
                dirfd,
                rel_c.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_RESOLVE_BENEATH,
            )
        };
        let result = if fd < 0 {
            Some(Err(io::Error::last_os_error()))
        } else {
            // SAFETY: openat が返した所有権のある有効な fd。
            let file = unsafe { File::from_raw_fd(fd) };
            Some(file.metadata().map(|meta| (file, meta)))
        };
        unsafe { libc::close(dirfd) };
        result
    }
}

// 理由付き allow: テストのフィクスチャ作成（一時ファイル書き込み）であり、データプレーン
// ではない（docs/dev/workflow-and-testing.md「コーディング規約」がホットパス外の正当な同期 FS 利用として許可する用途）。
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::tempdir;

    /// B-431: 登録されていない内側のルートの下（そのルート自身は除く）は、外側の登録済みのルートの dirfd で開かない
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn unregistered_nested_root_shadows_outer_dirfd() {
        let holes = vec![PathBuf::from("/srv/public")];
        let srv = Path::new("/srv");
        let shadowed = |registered: &Path, full: &str| {
            deepest_shadowing(&holes, registered, Path::new(full)).is_some()
        };
        assert!(shadowed(srv, "/srv/public/shared/secret.txt"));
        assert!(!shadowed(srv, "/srv/public"));
        assert!(!shadowed(srv, "/srv/private/x"));
        assert!(!shadowed(srv, "/srv/publicity/x"));
        // 内側のより深い登録済みのルートで開くとき・別の木のルートは関係ない
        assert!(!shadowed(
            Path::new("/srv/public/deeper"),
            "/srv/public/deeper/x"
        ));
        assert!(!shadowed(Path::new("/var/www"), "/var/www/x"));
        // 入れ子の登録されていないルートは最も深いものを選ぶ（FreeBSD はそのルートの下へ封じ込めて開く）
        let nested = vec![
            PathBuf::from("/srv/public"),
            PathBuf::from("/srv/public/shared"),
            PathBuf::from("/srv/other"),
        ];
        assert_eq!(
            deepest_shadowing(&nested, srv, Path::new("/srv/public/shared/x")),
            Some(Path::new("/srv/public/shared"))
        );
        assert_eq!(
            deepest_shadowing(&nested, srv, Path::new("/srv/public/y")),
            Some(Path::new("/srv/public"))
        );
    }

    #[cfg(target_os = "linux")]
    fn reset_openat2_memoization() {
        linux_impl::reset_for_test();
    }
    #[cfg(not(target_os = "linux"))]
    fn reset_openat2_memoization() {}

    /// 1〜5 のシナリオを openat2/capsicum 経路とフォールバック経路の両方で実行し、
    /// 「成功/失敗」の判定が一致することを検証する共通ヘルパ。
    fn assert_same_verdict(root: &Path, rel: &Path) {
        reset_openat2_memoization();
        let primary = open_beneath(root, rel);
        let fallback = open_beneath_force_fallback(root, rel);
        assert_eq!(
            primary.is_ok(),
            fallback.is_ok(),
            "openat2/capsicum 経路とフォールバック経路で判定が食い違った: root={:?} rel={:?} \
             primary={:?} fallback={:?}",
            root,
            rel,
            primary.as_ref().err(),
            fallback.as_ref().err()
        );
    }

    #[test]
    fn opens_regular_file_under_root() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("hello.txt");
        {
            let mut f = fs::File::create(&file_path).unwrap();
            f.write_all(b"hello, world").unwrap();
        }

        let rel = Path::new("hello.txt");
        let (mut file, meta) = open_beneath(dir.path(), rel).expect("should open");
        assert_eq!(meta.len(), 12);
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut file, &mut buf).unwrap();
        assert_eq!(buf, "hello, world");

        assert_same_verdict(dir.path(), rel);
    }

    #[test]
    fn rejects_dot_dot_escape() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        // ルート外の秘密ファイル（tempdir の親、つまり root の外）。
        let outside_dir = tempdir().unwrap();
        let secret = outside_dir.path().join("secret.txt");
        fs::write(&secret, b"top secret").unwrap();

        // sub/../../<outside>/secret.txt 相当のトラバーサル。
        let escape_count = dir.path().components().count() + 2;
        let mut rel = PathBuf::new();
        rel.push("sub");
        for _ in 0..escape_count {
            rel.push("..");
        }
        for comp in secret.strip_prefix("/").unwrap_or(&secret).components() {
            rel.push(comp);
        }

        let result = open_beneath(dir.path(), &rel);
        assert!(result.is_err(), "'..' でルート外へ出るパスは拒否されるべき");

        assert_same_verdict(dir.path(), &rel);
    }

    /// 最重要テスト: ルート外を指す**絶対**シンボリックリンクが拒否されること。
    ///
    /// `openat2(RESOLVE_BENEATH)` は絶対パスを指すシンボリックリンクをリンク先に
    /// 関わらず一律 `EXDEV` で拒否する。`open_beneath`/`open_for_request` はこの
    /// `EXDEV` を観測すると（`OPENAT2_UNAVAILABLE` をメモ化せず）このリクエスト限りで
    /// `fallback_open_beneath`（`canonicalize()` + 含有チェック）に再判定させる設計
    /// （`is_retry_fallback` のコメント参照）。このテストはその再判定経路が実際に
    /// 「ルート外を指す絶対シンボリックリンクを拒否する」という結論に正しく到達する
    /// ことを検証する（EXDEV → フォールバック → 含有チェックで拒否、を実地で通す）。
    #[cfg(unix)] // シンボリックリンク作成に std::os::unix を使う
    #[test]
    fn rejects_absolute_symlink_escaping_root() {
        let dir = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();
        let secret = outside_dir.path().join("secret.txt");
        fs::write(&secret, b"top secret").unwrap();

        // secret は tempdir() が返す絶対パスなので、これは絶対シンボリックリンクになる。
        let link_path = dir.path().join("escape_link");
        std::os::unix::fs::symlink(&secret, &link_path).unwrap();
        assert!(secret.is_absolute());

        let rel = Path::new("escape_link");
        let result = open_beneath(dir.path(), rel);
        assert!(
            result.is_err(),
            "ルート外を指す絶対シンボリックリンクは拒否されるべき（EXDEV → フォールバック \
             含有チェックで最終的に拒否されること）"
        );

        assert_same_verdict(dir.path(), rel);
    }

    /// 絶対シンボリックリンク（デプロイでの `current -> releases/vNNN` のような形）が
    /// リンク先がルート**内**であれば従来どおり配信できること（回帰防止）。
    ///
    /// `openat2` はこのケースでも `EXDEV` を返す（絶対リンクは一律拒否のため）が、
    /// 1 リクエスト限りのフォールバック（`canonicalize()` + 含有チェック）がリンク先を
    /// 正しく解決し、ルート内であることを確認した上で許可する。
    #[cfg(unix)] // シンボリックリンク作成に std::os::unix を使う
    #[test]
    fn allows_symlink_within_root() {
        let dir = tempdir().unwrap();
        let target_path = dir.path().join("real.txt");
        fs::write(&target_path, b"inside root").unwrap();
        let link_path = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target_path, &link_path).unwrap();

        let rel = Path::new("link.txt");
        let (_file, meta) = open_beneath(dir.path(), rel)
            .expect("ルート内で完結するシンボリックリンクは許可されるべき");
        assert_eq!(meta.len(), 11);

        assert_same_verdict(dir.path(), rel);
    }

    /// 相対シンボリックリンク（`symlink("real.txt", link)`）はルート内で完結する限り
    /// `openat2` の高速経路（`RESOLVE_NO_MAGICLINKS` のみに抵触、`EXDEV` にはならない）
    /// でそのまま解決されるべきこと。絶対リンクの `allows_symlink_within_root`
    /// （フォールバック経由）と対になる、高速経路そのものの回帰防止テスト。
    #[cfg(unix)] // シンボリックリンク作成に std::os::unix を使う
    #[test]
    fn allows_relative_symlink_within_root() {
        let dir = tempdir().unwrap();
        let target_path = dir.path().join("real.txt");
        fs::write(&target_path, b"inside root").unwrap();
        let link_path = dir.path().join("rel_link.txt");
        // ターゲットは相対パスで指定する（絶対パスにしない）。
        std::os::unix::fs::symlink("real.txt", &link_path).unwrap();

        let rel = Path::new("rel_link.txt");
        let (_file, meta) = open_beneath(dir.path(), rel)
            .expect("ルート内で完結する相対シンボリックリンクは許可されるべき");
        assert_eq!(meta.len(), 11);

        assert_same_verdict(dir.path(), rel);
    }

    /// B-432: 正規化したパスは 1 段ずつシンボリックリンクをたどらずに開く（判定の後で途中の段をシンボリックリンクへ
    /// 入れ替えても外を開かない）。名前付きパイプの open で止まらない
    #[cfg(unix)]
    #[test]
    fn open_beneath_no_symlinks_refuses_swapped_components() {
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("d/f.txt"), b"inside").unwrap();
        fs::write(outside.join("f.txt"), b"outside").unwrap();
        let root = root.canonicalize().unwrap();
        let target = root.join("d/f.txt");
        let mut text = String::new();
        open_beneath_no_symlinks(&root, &target)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "inside");
        // 判定の後で途中の段をシンボリックリンクへ入れ替える
        fs::rename(root.join("d"), root.join("d.real")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("d")).unwrap();
        assert!(open_beneath_no_symlinks(&root, &target).is_err());
        // 最後の段のシンボリックリンクもたどらない
        std::os::unix::fs::symlink(outside.join("f.txt"), root.join("last")).unwrap();
        assert!(open_beneath_no_symlinks(&root, &root.join("last")).is_err());
        // ルートの外は開かない
        assert!(open_beneath_no_symlinks(&root, &outside.join("f.txt")).is_err());
        // 名前付きパイプの open で止まらない
        let fifo = root.join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c は NUL 終端のパス
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(open_beneath_no_symlinks(&root, &fifo).is_ok());
    }

    #[test]
    fn nonexistent_file_is_not_found() {
        let dir = tempdir().unwrap();
        let rel = Path::new("does_not_exist.txt");
        let err = open_beneath(dir.path(), rel).expect_err("存在しないファイルは Err");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let fallback_err = open_beneath_force_fallback(dir.path(), rel)
            .expect_err("フォールバック経路も同様に Err");
        assert_eq!(fallback_err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn empty_rel_opens_root_itself() {
        let dir = tempdir().unwrap();
        let (_file, meta) = open_beneath(dir.path(), Path::new("")).expect("root 自身を開ける");
        assert!(meta.is_dir());
    }
}
