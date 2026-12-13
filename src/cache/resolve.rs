//! 静的配信のルートのディレクトリを開き、その下のファイルを開く（B-621）
//!
//! File のルートは、設定の読み込み・ディスクの監視の付け替え・遅れて開くときに、ルートのディレクトリを 1 回だけ開いて
//! `RootDir` にする（`cache::root::StaticRoot` が持つ）。要求はそのルートのディレクトリの下だけを開く。パスでルートを
//! 選ぶ表・正規化したパスの文字列での封じ込めの検査・名前で開き直す経路は無い。
//!
//! - **Linux**: `openat2(2)`（`RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`）。ワーカーの上では `RESOLVE_CACHED` を足して、
//!   カーネルのキャッシュで済むときだけ開く（F-304）。`openat2` が使えない（`ENOSYS`・`EPERM`）ときは 1 段ずつ開く。
//! - **FreeBSD**: `openat(2)` の `O_RESOLVE_BENEATH`。
//! - **macOS・OpenBSD・NetBSD**: 1 段ずつ `O_NOFOLLOW` で開く。
//! - **Windows**: 正規化したルートの下で、正規化したパスを名前で開く（以前と同じ。B-623）。
//!
//! ルートの中を指す絶対シンボリックリンク（`current -> /srv/www/releases/5`）は `RESOLVE_BENEATH`・`O_RESOLVE_BENEATH`・
//! `O_NOFOLLOW` が断るので、そのときだけ「手掛かりの経路」で開き直す: ルートを開いたときに正規化したパスの下で
//! `canonicalize` し、結果がそのパスの下にあることを確かめてから、残りを**同じ fd から** 1 段ずつシンボリックリンクを
//! たどらずに開く。名前では開かない（途中で入れ替えられたら開けずに 404）。
//!
//! ここの関数は同期の syscall を出す。要求の経路からは `runtime::offload` の中で呼ぶ（`RootDir::open_cached` だけは
//! ワーカーの上で呼べる）。

use std::fs::{File, Metadata};
use std::io;

/// 開いたファイルの属性（`RootDir::open_cached`。`statx(2)` の `AT_STATX_DONT_SYNC` で得る）
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub struct CachedStat {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    pub is_file: bool,
    /// どのファイルか（B-546。`std::fs::Metadata` から作る [`super::FileId::of`] と同じ値）
    pub id: super::FileId,
}

/// 要求のパスのうちルートの下の部分（`rel`）を確かめる: 空（ルートそのもの）か、`/` で区切った名前の並びで、どの名前も
/// 空・`.`・`..` でなく NUL を含まないこと。絶対パス（`/` で始まる。Windows は `\`・ドライブも）は断る。最後の `/` は 1 つ
/// だけ許す（ディレクトリであることを求める）。
///
/// 呼び出し側（HTTP/1.1・HTTP/2・HTTP/3）も `..` 等を断っているが、ルートの下を開く関数そのものが断る（どの OS でも。
/// 断った名前は開かない）
pub fn check_rel(rel: &str) -> io::Result<()> {
    if rel.is_empty() {
        return Ok(());
    }
    let refuse = |why: &'static str| Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    if rel.starts_with('/') {
        return refuse("the path below a static root is absolute");
    }
    #[cfg(windows)]
    if rel.starts_with('\\') || rel.contains(':') {
        return refuse("the path below a static root is absolute");
    }
    let body = rel.strip_suffix('/').unwrap_or(rel);
    #[cfg(windows)]
    let mut parts = body.split(['/', '\\']);
    #[cfg(not(windows))]
    let mut parts = body.split('/');
    if parts.any(|c| c.is_empty() || c == "." || c == ".." || c.contains('\0')) {
        return refuse("the path below a static root has an empty, '.' or '..' component");
    }
    Ok(())
}

// ============================================================================
// unix
// ============================================================================

#[cfg(unix)]
pub(crate) use unix::RootDir;

#[cfg(unix)]
mod unix {
    use super::{check_rel, File, Metadata};
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    /// 静的ルートのディレクトリ（開いた fd・開いたときに正規化したパス・どのディレクトリか）。fd は落とすときに閉じる
    pub(crate) struct RootDir {
        fd: OwnedFd,
        /// 開いたときに正規化したパス（ルートの中を指す絶対シンボリックリンクの手掛かりにだけ使う）
        canonical: Box<Path>,
        /// 装置と inode の番号
        ident: (u64, u64),
    }

    /// ルートのディレクトリを開くフラグ。読み取りで開く（Landlock の `READ_DIR` が呼んだスレッドの許可で掛かる。監視の
    /// スレッドは許可の外のディレクトリへの付け替えに追わず、前のディレクトリで配信を続ける。B-546）
    const ROOT_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

    /// 1 段ずつ開くときの途中の段のフラグ。Linux は `O_PATH`（探索の権限だけで開ける。B-604）。ほかの OS は読み取り
    /// （探索だけで開くフラグは確かめていない）
    #[cfg(target_os = "linux")]
    const STEP_FLAGS: libc::c_int =
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    const STEP_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    /// 最後の段のフラグ。`O_NONBLOCK`: 名前付きパイプ・デバイスの open は相手を待って止まる（通常ファイルは開いた後で
    /// 外す）
    const LAST_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;

    /// [`with_cstr`] がスタックに置ける名前の長さ（NUL 込み）。超える名前はヒープに置く（offload の経路だけ。ワーカーの上の
    /// `open_cached` は超える名前を先に offload へ回す）
    pub(super) const CSTR_STACK: usize = 1024;

    /// `rel` を NUL 終端にしてスタックへ置く（空はルートそのもの `.`。長いものだけヒープ）。NUL を含むものは断る。
    /// 領域は 0 で埋めない（要求ごとに 1 KiB を書かない。写した名前と NUL だけを書いて読む。B-621 の 2 回目）
    pub(super) fn with_cstr<R>(
        rel: &[u8],
        f: impl FnOnce(&CStr) -> io::Result<R>,
    ) -> io::Result<R> {
        let src: &[u8] = if rel.is_empty() { b"." } else { rel };
        if src.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the path below a static root contains NUL",
            ));
        }
        if src.len() >= CSTR_STACK {
            let c = std::ffi::CString::new(src)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            return f(&c);
        }
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); CSTR_STACK];
        let p = buf.as_mut_ptr().cast::<u8>();
        // SAFETY: src.len() < CSTR_STACK なので buf[..=src.len()] は buf の中。その範囲だけを（NUL を含まない src と末尾の
        // 0 で）書いてから、その範囲だけを読む
        let c = unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len());
            p.add(src.len()).write(0);
            CStr::from_bytes_with_nul_unchecked(std::slice::from_raw_parts(p, src.len() + 1))
        };
        f(c)
    }

    fn openat(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: dirfd は開いている fd、name は NUL 終端の C 文字列
        let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat が返した所有権のある有効な fd
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn fd_ident(fd: RawFd) -> io::Result<(u64, u64)> {
        // SAFETY: stat はこの呼び出しの間だけ書かれる領域
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd は開いている fd
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)]
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    /// 開いた fd をファイルにして属性を読む。通常ファイルは `O_NONBLOCK` を外す（配信の `sendfile`・`pread` の振る舞いを
    /// 以前の fd と揃える）
    pub(super) fn finish(fd: OwnedFd) -> io::Result<(File, Metadata)> {
        let file = File::from(fd);
        let meta = file.metadata()?;
        if meta.is_file() {
            clear_nonblock(file.as_raw_fd())?;
        }
        Ok((file, meta))
    }

    /// `O_NONBLOCK` を外す（offload の経路。開いたフラグの分からない fd もあるので読んでから書く。ワーカーの上の
    /// `open_cached` はフラグが決まっているので `F_SETFL` 1 回だけ）
    pub(super) fn clear_nonblock(fd: RawFd) -> io::Result<()> {
        // SAFETY: fd は開いている有効な fd。F_GETFL・F_SETFL は状態フラグを読み書きするだけ
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `O_NOFOLLOW` がシンボリックリンクを断ったときの errno（Linux・OpenBSD・macOS は `ELOOP`、FreeBSD は `EMLINK`、
    /// NetBSD は `EFTYPE`）
    #[cfg(any(test, not(target_os = "freebsd")))]
    fn is_symlink_refusal(e: &io::Error) -> bool {
        match e.raw_os_error() {
            Some(libc::ELOOP) => true,
            #[cfg(any(
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "macos"
            ))]
            Some(libc::EMLINK) | Some(libc::EFTYPE) => true,
            _ => false,
        }
    }

    impl RootDir {
        /// ルートのディレクトリ `path` を開く（設定の読み込み・監視のスレッド・offload。コールドパス）。
        ///
        /// 正規化したパスは開いた後で求め、同じディレクトリを指すことを確かめる（間で付け替えられたら数回やり直す）
        // 理由付き allow: 設定の読み込み・監視のスレッド・offload の中だけで呼ぶ（データプレーンのワーカーで呼ばない）
        #[allow(clippy::disallowed_methods)]
        pub(crate) fn open(path: &Path) -> io::Result<RootDir> {
            #[cfg(target_os = "freebsd")]
            if crate::security::capsicum::is_capability_mode() {
                // capability mode では絶対パスを開けない。起動時に開いたルートの下で開く（無ければ開けない）
                let (fd, canonical) = crate::security::capsicum::open_dir_below_startup_root(path)?;
                let ident = fd_ident(fd.as_raw_fd())?;
                return Ok(RootDir {
                    fd,
                    canonical: canonical.into_boxed_path(),
                    ident,
                });
            }
            let c = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
            let mut last = None;
            for _ in 0..3 {
                // SAFETY: c は NUL 終端のパス
                let raw = unsafe { libc::open(c.as_ptr(), ROOT_FLAGS) };
                if raw < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: open が返した所有権のある有効な fd
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                let ident = fd_ident(fd.as_raw_fd())?;
                let canonical = std::fs::canonicalize(path)?;
                let now = std::fs::metadata(&canonical)?;
                {
                    use std::os::unix::fs::MetadataExt;
                    if (now.dev(), now.ino()) != ident {
                        // 開いてから正規化するまでの間に付け替えられた: やり直す
                        last = Some(io::Error::other(
                            "the static root was switched while it was being opened",
                        ));
                        continue;
                    }
                }
                #[cfg(target_os = "freebsd")]
                {
                    // capability mode に入っても、この fd からは下を開いて読むことだけができるようにする（F-123）
                    crate::security::capsicum::limit_static_dir_rights(fd.as_raw_fd())?;
                }
                return Ok(RootDir {
                    fd,
                    canonical: canonical.into_boxed_path(),
                    ident,
                });
            }
            Err(last.unwrap_or_else(|| io::Error::other("cannot open the static root")))
        }

        /// 同じディレクトリか（装置と inode）
        #[inline]
        pub(crate) fn same_dir(&self, other: &RootDir) -> bool {
            self.ident == other.ident
        }

        /// 装置と inode の番号（監視が付いているディレクトリと比べる。N6）
        #[cfg(all(
            feature = "cache",
            any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "macos"
            )
        ))]
        #[inline]
        pub(crate) fn ident(&self) -> (u64, u64) {
            self.ident
        }

        /// 開いたときに正規化したパス
        #[inline]
        pub(crate) fn canonical(&self) -> &Path {
            &self.canonical
        }

        /// fd の複製（`F_DUPFD_CLOEXEC`。capsicum の権利もそのまま。kqueue の監視が中身をこのディレクトリから付ける）
        #[cfg(all(
            feature = "cache",
            any(
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "macos"
            )
        ))]
        pub(crate) fn dup_fd(&self) -> io::Result<OwnedFd> {
            self.fd.try_clone()
        }

        /// ルートの下の `rel` を開く（ブロックし得る。offload の中で呼ぶ）
        pub(crate) fn open_file(&self, rel: &str) -> io::Result<(File, Metadata)> {
            check_rel(rel)?;
            #[cfg(target_os = "freebsd")]
            return self.open_resolve_beneath(rel);
            #[cfg(target_os = "linux")]
            if let Some(res) = super::linux::open_beneath(self.fd.as_raw_fd(), rel) {
                return match res {
                    Err(e) if super::linux::is_retry_hint(&e) => self.open_by_hint(rel),
                    other => other,
                };
            }
            #[cfg(not(target_os = "freebsd"))]
            self.walk_or_hint(rel)
        }

        /// FreeBSD: `openat(2)` の `O_RESOLVE_BENEATH`
        #[cfg(target_os = "freebsd")]
        fn open_resolve_beneath(&self, rel: &str) -> io::Result<(File, Metadata)> {
            let res = with_cstr(rel.as_bytes(), |c| {
                openat(
                    self.fd.as_raw_fd(),
                    c,
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_RESOLVE_BENEATH,
                )
            })
            .and_then(finish);
            // O_RESOLVE_BENEATH はルートの中を指す絶対シンボリックリンクも ENOTCAPABLE で断る（Linux の EXDEV と同じ）。
            // capability mode の外だけ手掛かりの経路で開き直す（中では canonicalize できない）
            match res {
                Err(e)
                    if e.raw_os_error() == Some(libc::ENOTCAPABLE)
                        && !crate::security::capsicum::is_capability_mode() =>
                {
                    self.open_by_hint(rel)
                }
                other => other,
            }
        }

        /// テスト用: 1 段ずつ `O_NOFOLLOW` で開く経路（openat2 の無い OS・使えないときの経路。テストはどの OS でも）
        #[cfg(test)]
        pub(crate) fn open_walk(&self, rel: &str) -> io::Result<(File, Metadata)> {
            check_rel(rel)?;
            self.walk_or_hint(rel)
        }

        /// 1 段ずつ開き、シンボリックリンクに当たったら手掛かりの経路で開き直す（`rel` は確かめ済み）
        #[cfg(any(test, not(target_os = "freebsd")))]
        fn walk_or_hint(&self, rel: &str) -> io::Result<(File, Metadata)> {
            match self.walk(rel.as_bytes()) {
                Err(e) if is_symlink_refusal(&e) || step_hit_link(&e) => self.open_by_hint(rel),
                other => other,
            }
        }

        /// 手掛かりの経路: 開いたときに正規化したパスの下で `rel` を正規化し、その下にあることを確かめてから、残りを同じ
        /// fd から 1 段ずつシンボリックリンクをたどらずに開く（ルートの中を指す絶対シンボリックリンク。名前では開かない）。
        ///
        /// 最後の `/`（ディレクトリを求める）は正規化で消えるので、開いたものがディレクトリかを確かめる（B-621 の 2 回目:
        /// ファイルの名前に `/` を付けた要求を、正規化が `/` を落とす OS でファイルとして開かない）
        // 理由付き allow: offload の中だけで呼ぶ（`open_file` と同じ）
        #[allow(clippy::disallowed_methods)]
        fn open_by_hint(&self, rel: &str) -> io::Result<(File, Metadata)> {
            let outside = || {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the path resolves outside of the static root",
                )
            };
            let full: PathBuf = if rel.is_empty() {
                self.canonical.to_path_buf()
            } else {
                self.canonical.join(rel)
            };
            let resolved = std::fs::canonicalize(&full)?;
            let rest = resolved
                .strip_prefix(&self.canonical)
                .map_err(|_| outside())?;
            // 正規化したパスの残りにシンボリックリンクは無いはず（あれば入れ替えられた: 開かない）
            let (file, meta) = self.walk(rest.as_os_str().as_bytes())?;
            if rel.ends_with('/') && !meta.is_dir() {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            Ok((file, meta))
        }

        /// `rel`（確かめ済み・正規化済み）を 1 段ずつ開く。シンボリックリンクは途中の段も最後の段もたどらない
        fn walk(&self, rel: &[u8]) -> io::Result<(File, Metadata)> {
            let (body, want_dir) = match rel.strip_suffix(b"/") {
                Some(b) => (b, true),
                None => (rel, false),
            };
            if body.is_empty() {
                let fd = with_cstr(b".", |c| {
                    openat(
                        self.fd.as_raw_fd(),
                        c,
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                })?;
                return finish(fd);
            }
            let mut cur: Option<OwnedFd> = None;
            let mut parts = body.split(|&b| b == b'/').peekable();
            while let Some(name) = parts.next() {
                let at = cur.as_ref().map_or(self.fd.as_raw_fd(), |f| f.as_raw_fd());
                let last = parts.peek().is_none();
                let flags = if !last {
                    STEP_FLAGS
                } else if want_dir {
                    LAST_FLAGS | libc::O_DIRECTORY
                } else {
                    LAST_FLAGS
                };
                let fd = with_cstr(name, |c| openat(at, c, flags))?;
                cur = Some(fd);
            }
            finish(cur.expect("at least one component"))
        }
    }

    /// `O_DIRECTORY | O_NOFOLLOW` の段がシンボリックリンクに当たると `ENOTDIR` を返す OS がある: Linux の途中の段
    /// （`O_PATH` と `O_NOFOLLOW` はリンクそのものを開けるので `O_DIRECTORY` が断る）と、macOS（`O_DIRECTORY` を
    /// `O_NOFOLLOW` より先に確かめる。B-621 の 2 回目: macOS の単体試験で、ルートの中を指す途中のリンク
    /// `current/css/a.css` と `current/` が `ENOTDIR` のまま 404 になっていた）。どの OS でも手掛かりの経路で確かめ直す
    /// （ファイルの下を求めたときも同じ errno なので、そのときは手掛かりの経路も開けずに断る）
    #[cfg(any(test, not(target_os = "freebsd")))]
    fn step_hit_link(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::ENOTDIR)
    }

    #[cfg(target_os = "linux")]
    impl RootDir {
        /// ワーカーの上でブロックせずに開く（F-304。Linux 5.12+）。`openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS |
        /// RESOLVE_CACHED)` で、経路の解決がカーネルのキャッシュだけで済まないときは `None`（呼び出し側は offload で
        /// [`Self::open_file`] を呼ぶ）。属性は `statx(AT_STATX_DONT_SYNC)`。要求ごとに確保しない（パスはスタックへ写す）
        #[inline]
        pub(crate) fn open_cached(
            &self,
            rel: &str,
        ) -> Option<io::Result<(File, super::CachedStat)>> {
            if let Err(e) = check_rel(rel) {
                return Some(Err(e));
            }
            super::linux::open_cached(self.fd.as_raw_fd(), rel)
        }
    }
}

// ============================================================================
// Linux: openat2(2)
// ============================================================================
#[cfg(target_os = "linux")]
mod linux {
    use super::unix::{finish, with_cstr, CSTR_STACK};
    use ftlog::warn;
    use std::fs::{File, Metadata};
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `<linux/openat2.h>` の `struct open_how`（`libc` に使える形の公開が無いので自前で持つ。ABI は安定）
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    /// openat2 が恒久的に使えないと分かったか（ENOSYS/EPERM を一度でも見たら true。以後は 1 段ずつ開く）
    static OPENAT2_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
    /// `RESOLVE_CACHED`（Linux 5.12+）が使えないと分かったか（`EINVAL` を一度でも見たら true）
    static RESOLVE_CACHED_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
    static FALLBACK_LOG_ONCE: std::sync::Once = std::sync::Once::new();

    /// `<linux/openat2.h>` の `RESOLVE_CACHED`
    const RESOLVE_CACHED: u64 = 0x20;
    /// 最後の段のフラグ（`O_NONBLOCK` は `unix::LAST_FLAGS` と同じ理由。RESOLVE_NO_MAGICLINKS が `/proc` のリンクを断る）
    const FLAGS: u64 = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
    const RESOLVE: u64 = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;

    fn openat2(dirfd: RawFd, rel: &std::ffi::CStr, resolve: u64) -> io::Result<OwnedFd> {
        let how = OpenHow {
            flags: FLAGS,
            mode: 0,
            resolve,
        };
        // SAFETY: dirfd はルートの開いている fd、rel は NUL 終端の C 文字列、how はこの呼び出しの間だけ有効なスタックの値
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
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat2 が返した所有権のある有効な fd
        Ok(unsafe { OwnedFd::from_raw_fd(ret as RawFd) })
    }

    /// `openat2` そのものが使えない（カーネルが古い・seccomp が断る）
    fn is_unsupported(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EOPNOTSUPP)
        )
    }

    /// このパスだけ `RESOLVE_BENEATH` が安全側に断った（`EXDEV`: 絶対シンボリックリンクはリンク先によらず断る。`ELOOP`:
    /// マジックリンク・入れ子が深すぎるリンク）。手掛かりの経路で確かめ直す
    pub(super) fn is_retry_hint(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ELOOP))
    }

    /// ルートの fd の下の `rel`（確かめ済み）を `openat2` で開く。`openat2` が使えなければ `None`（1 段ずつ開く）
    pub(super) fn open_beneath(dirfd: RawFd, rel: &str) -> Option<io::Result<(File, Metadata)>> {
        if OPENAT2_UNAVAILABLE.load(Ordering::Relaxed) {
            return None;
        }
        match with_cstr(rel.as_bytes(), |c| openat2(dirfd, c, RESOLVE)) {
            Ok(fd) => Some(finish(fd)),
            Err(e) if is_unsupported(&e) => {
                OPENAT2_UNAVAILABLE.store(true, Ordering::Relaxed);
                FALLBACK_LOG_ONCE.call_once(|| {
                    warn!(
                        "static files: openat2(RESOLVE_BENEATH) is unavailable ({}); opening files below the static roots one component at a time",
                        e
                    );
                });
                None
            }
            Err(e) => Some(Err(e)),
        }
    }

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

    /// [`super::RootDir::open_cached`] の本体
    pub(super) fn open_cached(
        dirfd: RawFd,
        rel: &str,
    ) -> Option<io::Result<(File, super::CachedStat)>> {
        // スタックに置けない長い名前は offload の経路へ（ワーカーの上で名前を確保しない。B-621 の 2 回目）
        if OPENAT2_UNAVAILABLE.load(Ordering::Relaxed)
            || RESOLVE_CACHED_UNAVAILABLE.load(Ordering::Relaxed)
            || rel.len() >= CSTR_STACK
        {
            return None;
        }
        let fd = match with_cstr(rel.as_bytes(), |c| {
            openat2(dirfd, c, RESOLVE | RESOLVE_CACHED)
        }) {
            Ok(fd) => fd,
            Err(e) => {
                return match e.raw_os_error() {
                    // 解決にディスクの読み込み・再検証が要る: offload の経路で開く
                    Some(libc::EAGAIN) => None,
                    // RESOLVE_CACHED を知らないカーネル（5.12 未満）。以後は試さない
                    Some(libc::EINVAL) => {
                        RESOLVE_CACHED_UNAVAILABLE.store(true, Ordering::Relaxed);
                        None
                    }
                    // openat2 が使えない・このパスだけ確かめ直しが要る（EXDEV/ELOOP）・長すぎる: offload の経路が判定する
                    _ if is_unsupported(&e)
                        || is_retry_hint(&e)
                        || e.kind() == io::ErrorKind::InvalidInput =>
                    {
                        None
                    }
                    _ => Some(Err(e)),
                };
            }
        };
        let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
        let st = match statx_dont_sync(raw) {
            Ok(st) => st,
            // 属性が読めない: 閉じて offload の経路へ
            Err(_) => return None,
        };
        // O_NONBLOCK を外す（配信の sendfile・pread を以前の fd と揃える）。状態フラグは FLAGS で開いたもの
        // （`O_NONBLOCK` だけ。`O_CLOEXEC` は fd のフラグで `F_SETFL` は触らない）なので、`F_GETFL` で読まずに 0 を書く
        // （要求ごとの syscall を 1 回に保つ。B-621 の 2 回目: 読んでから書く形にして 1 回増えていた）
        // SAFETY: raw は上で開いた有効な fd。F_SETFL は状態フラグを書くだけ
        if st.is_file && unsafe { libc::fcntl(raw, libc::F_SETFL, 0) } < 0 {
            return None;
        }
        Some(Ok((File::from(fd), st)))
    }
}

// ============================================================================
// Windows（と unix でない OS）: 正規化したルートの下で名前で開く（以前と同じ。B-623）
// ============================================================================

#[cfg(not(unix))]
pub(crate) use other::RootDir;

#[cfg(not(unix))]
mod other {
    use super::{check_rel, File, Metadata};
    use std::io;
    use std::path::Path;

    /// 静的ルートのディレクトリ（正規化したパスだけを持つ。fd は持たない）
    pub(crate) struct RootDir {
        canonical: Box<Path>,
    }

    impl RootDir {
        // 理由付き allow: 設定の読み込み・監視のスレッド・offload の中だけで呼ぶ
        #[allow(clippy::disallowed_methods)]
        pub(crate) fn open(path: &Path) -> io::Result<RootDir> {
            let canonical = std::fs::canonicalize(path)?;
            if !std::fs::metadata(&canonical)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the static root is not a directory",
                ));
            }
            Ok(RootDir {
                canonical: canonical.into_boxed_path(),
            })
        }

        /// 同じディレクトリか（Windows は正規化したパスで比べる）
        #[inline]
        pub(crate) fn same_dir(&self, other: &RootDir) -> bool {
            self.canonical == other.canonical
        }

        #[inline]
        pub(crate) fn canonical(&self) -> &Path {
            &self.canonical
        }

        /// ルートの下の `rel` を開く: 正規化して、ルートの下にあることを確かめてから名前で開く（確かめてから開くまでの
        /// 間の入れ替えは防げない。B-623）
        // 理由付き allow: offload の中だけで呼ぶ
        #[allow(clippy::disallowed_methods)]
        pub(crate) fn open_file(&self, rel: &str) -> io::Result<(File, Metadata)> {
            check_rel(rel)?;
            let full = if rel.is_empty() {
                self.canonical.to_path_buf()
            } else {
                self.canonical.join(rel)
            };
            let resolved = std::fs::canonicalize(&full)?;
            if !resolved.starts_with(&self.canonical) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the path resolves outside of the static root",
                ));
            }
            // CreateFileW はディレクトリを FILE_FLAG_BACKUP_SEMANTICS 無しでは開けない（ルートそのもの・ディレクトリの
            // URL のため。通常ファイルの open には影響しない）
            #[cfg(windows)]
            let file = {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(&resolved)?
            };
            #[cfg(not(windows))]
            let file = std::fs::File::open(&resolved)?;
            let meta = file.metadata()?;
            // 最後の `/` はディレクトリを求める。Windows のパスの正規化は末尾の区切りを落とすので、開いたものを確かめる
            // （B-621 の 2 回目: `in.txt/` がファイルを開いていた。unix は `ENOTDIR` で開けない）
            if rel.ends_with('/') && !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "a file was requested with a trailing '/'",
                ));
            }
            Ok((file, meta))
        }

        /// Windows は 1 段ずつ開く経路を持たない（[`Self::open_file`] と同じ）
        #[cfg(test)]
        pub(crate) fn open_walk(&self, rel: &str) -> io::Result<(File, Metadata)> {
            self.open_file(rel)
        }
    }
}

/// テスト用: パスのディレクトリを開く
#[cfg(test)]
pub(crate) fn open_dir_for_test(path: &std::path::Path) -> RootDir {
    RootDir::open(path).expect("open the test root")
}

// 理由付き allow: テストのフィクスチャ作成（一時ファイル書き込み）であり、データプレーンではない
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read as _;
    use tempfile::tempdir;

    fn read(dir: &RootDir, rel: &str) -> io::Result<String> {
        let (mut f, meta) = dir.open_file(rel)?;
        if !meta.is_file() {
            return Ok(String::from("<dir>"));
        }
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    /// 1 段ずつ開く経路（openat2 の無い OS・使えないとき）でも同じ結論になること
    fn read_walk(dir: &RootDir, rel: &str) -> io::Result<String> {
        let (mut f, meta) = dir.open_walk(rel)?;
        if !meta.is_file() {
            return Ok(String::from("<dir>"));
        }
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    /// B-621: ルートの下を開く関数そのものが `..`・`.`・空の名前・絶対パスを断る（どの OS でも。断った名前は開かない）
    #[test]
    fn check_rel_refuses_dot_dot_dot_empty_and_absolute_components() {
        for ok in [
            "", "a", "a/b.txt", "a/b/", "dir/", "x..y", ".hidden", "a/.b/c",
        ] {
            assert!(check_rel(ok).is_ok(), "{ok:?} must be accepted");
        }
        for bad in [
            "/",
            "/etc/passwd",
            "..",
            "../x",
            "a/..",
            "a/../b",
            ".",
            "./a",
            "a/./b",
            "a//b",
            "a/b//",
            "//",
            "a\0b",
        ] {
            assert!(check_rel(bad).is_err(), "{bad:?} must be refused");
        }
        #[cfg(windows)]
        for bad in ["\\x", "C:\\x", "a\\..\\b", "c:x"] {
            assert!(check_rel(bad).is_err(), "{bad:?} must be refused");
        }
        // 断った名前は開かない（ルートの外のファイルが在っても）
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(tmp.path().join("secret.txt"), "secret").unwrap();
        fs::write(root.join("in.txt"), "in").unwrap();
        let dir = open_dir_for_test(&root);
        for bad in [
            "../secret.txt",
            "sub/../../secret.txt",
            "sub/../in.txt",
            "./in.txt",
        ] {
            assert!(read(&dir, bad).is_err(), "{bad:?}");
            assert!(read_walk(&dir, bad).is_err(), "{bad:?} (walk)");
        }
        let abs = tmp.path().join("secret.txt");
        assert!(read(&dir, abs.to_str().unwrap()).is_err());
        assert_eq!(read(&dir, "in.txt").unwrap(), "in");
        assert_eq!(read(&dir, "").unwrap(), "<dir>");
        assert_eq!(read(&dir, "sub/").unwrap(), "<dir>");
        assert!(read(&dir, "in.txt/").is_err(), "a file is not a directory");
        assert_eq!(read_walk(&dir, "in.txt").unwrap(), "in");
        assert_eq!(read_walk(&dir, "").unwrap(), "<dir>");
        assert_eq!(read_walk(&dir, "sub/").unwrap(), "<dir>");
        assert!(
            read_walk(&dir, "in.txt/").is_err(),
            "a file is not a directory"
        );
    }

    /// B-621 の 2 回目（見直し S2）: Kubernetes の ConfigMap・Secret のボリュームの形（`..ts1/robots.txt`、
    /// `..data -> ..ts1`、`robots.txt -> ..data/robots.txt`）。`..` で始まる名前は `..` そのものではないので断らない
    /// （断るのはちょうど `..` の名前だけ。ここで固定する）。名前のリンクは中のリンク（`..data`）をたどって開け、kubelet と
    /// 同じ更新（`..ts2` に書き、`..data_tmp -> ..ts2` を `..data` の上へ差し替え、`..ts1` を消す）の後は新しい版を開く。
    /// openat2 の経路と 1 段ずつの経路（openat2 の無い OS は手掛かりの経路 `open_by_hint` を通る）で同じ結論
    #[cfg(unix)]
    #[test]
    fn kubernetes_configmap_volume_layout_opens_through_dot_dot_data() {
        use std::os::unix::fs::symlink;
        for ok in [
            "..data",
            "..data/",
            "..ts1/robots.txt",
            "..data/robots.txt",
            "...",
            "a/..b",
            "..2026_12_13_00_00_00.000000001/robots.txt",
        ] {
            assert!(check_rel(ok).is_ok(), "{ok:?} must be accepted");
        }
        let tmp = tempdir().unwrap();
        let cm = tmp.path().join("cm");
        fs::create_dir_all(cm.join("..ts1")).unwrap();
        fs::write(cm.join("..ts1/robots.txt"), "configmap-v1").unwrap();
        symlink("..ts1", cm.join("..data")).unwrap();
        symlink("..data/robots.txt", cm.join("robots.txt")).unwrap();
        let dir = open_dir_for_test(&cm);
        for rel in ["robots.txt", "..data/robots.txt"] {
            assert_eq!(read(&dir, rel).unwrap(), "configmap-v1", "{rel}");
            assert_eq!(
                read_walk(&dir, rel).unwrap(),
                "configmap-v1",
                "{rel} (walk)"
            );
        }
        // kubelet の更新
        fs::create_dir_all(cm.join("..ts2")).unwrap();
        fs::write(cm.join("..ts2/robots.txt"), "configmap-v2").unwrap();
        symlink("..ts2", cm.join("..data_tmp")).unwrap();
        fs::rename(cm.join("..data_tmp"), cm.join("..data")).unwrap();
        fs::remove_dir_all(cm.join("..ts1")).unwrap();
        for rel in ["robots.txt", "..data/robots.txt"] {
            assert_eq!(read(&dir, rel).unwrap(), "configmap-v2", "{rel}");
            assert_eq!(
                read_walk(&dir, rel).unwrap(),
                "configmap-v2",
                "{rel} (walk)"
            );
        }
    }

    #[test]
    fn nonexistent_file_is_not_found() {
        let tmp = tempdir().unwrap();
        let dir = open_dir_for_test(tmp.path());
        assert_eq!(
            dir.open_file("nope.txt").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            dir.open_walk("nope.txt").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// シンボリックリンク: ルートの中を指すもの（相対・絶対、途中の段・最後の段）は開け、外を指すもの（相対・絶対）は
    /// 開かない。openat2 の経路と 1 段ずつの経路で同じ結論
    #[cfg(unix)]
    #[test]
    fn walk_follows_links_inside_the_root_and_refuses_links_outside() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        fs::create_dir_all(root.join("releases/5/css")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(root.join("releases/5/css/a.css"), "a").unwrap();
        fs::write(base.join("outside/secret.txt"), "secret").unwrap();
        // 相対・絶対のリンク（途中の段）
        symlink("releases/5", root.join("current")).unwrap();
        symlink(root.join("releases/5"), root.join("abs_current")).unwrap();
        // 最後の段のリンク
        symlink("releases/5/css/a.css", root.join("rel_a.css")).unwrap();
        symlink(root.join("releases/5/css/a.css"), root.join("abs_a.css")).unwrap();
        // 外を指すリンク
        symlink("../outside", root.join("out_rel")).unwrap();
        symlink(base.join("outside"), root.join("out_abs")).unwrap();
        symlink(base.join("outside/secret.txt"), root.join("secret_abs.txt")).unwrap();
        symlink("../outside/secret.txt", root.join("secret_rel.txt")).unwrap();
        let dir = open_dir_for_test(&root);
        for (rel, want) in [
            ("current/css/a.css", "a"),
            ("abs_current/css/a.css", "a"),
            ("rel_a.css", "a"),
            ("abs_a.css", "a"),
            ("current/", "<dir>"),
        ] {
            assert_eq!(read(&dir, rel).unwrap(), want, "{rel}");
            assert_eq!(read_walk(&dir, rel).unwrap(), want, "{rel} (walk)");
        }
        for rel in [
            "out_rel/secret.txt",
            "out_abs/secret.txt",
            "secret_abs.txt",
            "secret_rel.txt",
        ] {
            assert!(read(&dir, rel).is_err(), "{rel}");
            assert!(read_walk(&dir, rel).is_err(), "{rel} (walk)");
        }
    }

    /// B-432・T4（B-621）: 開いた後で途中の段をルートの外へのシンボリックリンクへ入れ替えても外を開かない（手掛かりの
    /// 経路は名前で開かず、同じ fd から 1 段ずつたどらずに開く）。設定から外れたルートの手元のハンドルでも同じ
    #[cfg(unix)]
    #[test]
    fn swapped_component_never_opens_outside() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("uploads");
        let outside = base.join("etc");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("d/passwd"), "inside").unwrap();
        fs::write(outside.join("passwd"), "outside").unwrap();
        let dir = open_dir_for_test(&root);
        assert_eq!(read(&dir, "d/passwd").unwrap(), "inside");
        // 入れ替える（相対・絶対のどちらでも）
        fs::rename(root.join("d"), root.join("d.real")).unwrap();
        symlink(&outside, root.join("d")).unwrap();
        assert!(read(&dir, "d/passwd").is_err());
        assert!(read_walk(&dir, "d/passwd").is_err());
        fs::remove_file(root.join("d")).unwrap();
        symlink("../etc", root.join("d")).unwrap();
        assert!(read(&dir, "d/passwd").is_err());
        assert!(read_walk(&dir, "d/passwd").is_err());
        // ルートそのものを入れ替えても、開いたディレクトリの下だけを開く
        fs::rename(&root, base.join("uploads.old")).unwrap();
        symlink(&outside, &root).unwrap();
        assert!(read(&dir, "passwd").is_err());
        assert_eq!(read(&dir, "d.real/passwd").unwrap(), "inside");
    }

    /// 名前付きパイプの open で止まらない（`O_NONBLOCK` で開く）
    #[cfg(unix)]
    #[test]
    fn fifo_open_does_not_block() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = tempdir().unwrap();
        let fifo = tmp.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c は NUL 終端のパス
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let dir = open_dir_for_test(tmp.path());
        assert!(dir.open_file("fifo").is_ok());
        assert!(dir.open_walk("fifo").is_ok());
    }

    /// B-604: 探索の権限だけのディレクトリの下のファイルを、1 段ずつ開く経路でも開ける（Linux は途中の段を `O_PATH` で
    /// 開く）。試験は持ち主として動くので `0111`（持ち主でない利用者から見た `0711` と同じ）。root では権限が効かないので飛ばす
    #[cfg(target_os = "linux")]
    #[test]
    fn search_only_directory_is_passed_through() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: 引数の無い問い合わせ
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: running as root (permissions are not enforced)");
            return;
        }
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("home/user/public")).unwrap();
        fs::write(root.join("home/user/public/index.html"), "hello").unwrap();
        fs::set_permissions(root.join("home/user"), fs::Permissions::from_mode(0o111)).unwrap();
        let dir = open_dir_for_test(&root);
        let got = (
            read(&dir, "home/user/public/index.html"),
            read_walk(&dir, "home/user/public/index.html"),
        );
        fs::set_permissions(root.join("home/user"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got.0.unwrap(), "hello");
        assert_eq!(got.1.unwrap(), "hello");
    }

    /// Linux: ワーカーの上で開く経路（`RESOLVE_CACHED`）も同じ封じ込め（外は開かない・中は開く）。カーネルのキャッシュに
    /// 無ければ `None`（offload へ回す）で、`Err` になるのは決まった失敗だけ
    #[cfg(target_os = "linux")]
    #[test]
    fn open_cached_keeps_containment() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(base.join("secret.txt"), "secret").unwrap();
        symlink("../secret.txt", root.join("out.txt")).unwrap();
        let dir = open_dir_for_test(&root);
        // 温める
        let _ = read(&dir, "a.txt");
        if let Some(r) = dir.open_cached("a.txt") {
            let (_f, st) = r.unwrap();
            assert!(st.is_file);
            assert_eq!(st.len, 1);
        }
        assert!(
            !matches!(dir.open_cached("out.txt"), Some(Ok(_))),
            "a link out of the root must not open"
        );
        assert!(matches!(dir.open_cached("../secret.txt"), Some(Err(_))));
    }
}
