//! 静的配信のルートのディレクトリを開き、その下のファイルを開く（B-621）
//!
//! File のルートは、設定の読み込み・ディスクの監視の付け替え・遅れて開くときに、ルートのディレクトリを 1 回だけ開いて
//! `RootDir` にする（`cache::root::StaticRoot` が持つ）。要求はそのルートのディレクトリの下だけを開く。パスでルートを
//! 選ぶ表・正規化したパスの文字列での封じ込めの検査・名前で開き直す経路は無い。
//!
//! - **Linux**: `openat2(2)`（`RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`）。ワーカーの上では `RESOLVE_CACHED` を足して、
//!   カーネルのキャッシュで済むときだけ開く（F-304）。`openat2` が使えない（`ENOSYS`・`EPERM`）ときは 1 段ずつ開く。
//!   `RESOLVE_CACHED` の無い `openat2` の `EAGAIN`（`..` の確かめが名前の付け替え・マウントの変化と重なった）は、その場で
//!   数回やり直し、続けば下の fd からリンクを解決する経路で開く（B-753）。
//! - **FreeBSD**: `openat(2)` の `O_RESOLVE_BENEATH`。
//! - **macOS・OpenBSD・NetBSD**: 1 段ずつ `O_NOFOLLOW` で開く。
//! - **Windows**: 正規化したルートの下で、正規化したパスを名前で開く（以前と同じ。B-623）。
//!
//! カーネルが断ったリンク（ルートの中を指す絶対シンボリックリンク `current -> /srv/www/releases/5` は
//! `RESOLVE_BENEATH`・`O_RESOLVE_BENEATH` が断り、1 段ずつ開く OS はどのリンクでも `O_NOFOLLOW` が断る）と、
//! Linux で `EAGAIN` がやり直しの後も続いたもの（ルートの中にとどまる `..` のリンクも。B-753）は、そのときだけ
//! **fd からリンクを解決する経路**（unix の `resolve_beneath`。B-621 の 3 回目）で開き直す: ルートの fd から名前を 1 つずつ
//! `O_NOFOLLOW` で開き、リンクに当たったら、そのリンクのあるディレクトリの fd から `readlinkat` で先を読んで残りの前へ
//! つなぐ。`..` は開いたディレクトリの fd の積み重ねを 1 つ戻す（ルートより上へは出ない）。絶対の先は、ルートを開いたときに
//! 正規化したパスで始まるときだけ、その前置きを字句のまま外してルートの fd からやり直す（前置きは名前で引かない）。
//! それ以外は断る。名前・パスでは何も開かない（途中で入れ替えられても、開いた fd の下だけを開く）。どの OS でも、
//! FreeBSD の capability mode の中でも同じ経路。
//!
//! ここの関数は同期の syscall を出す。要求の経路からは `runtime::offload` の中で呼ぶ（`RootDir::open_cached` だけは
//! ワーカーの上で呼べる）。

use std::fs::{File, Metadata};
use std::io;

/// ルートの外へ出るので断った（`..` がルートより上へ出る・絶対リンクの先がルートを開いたときに正規化したパスで始まらない・
/// Windows で正規化したパスがルートの下に無い）。`io::Error`（`PermissionDenied`）の中身にして、ほかの断り（無い・読めない・
/// ループ）と見分ける（設定の読み込みの検査が要求と同じ結論を出すため。B-621 の 3 回目）
#[derive(Debug)]
pub struct LeavesRoot;

impl std::fmt::Display for LeavesRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the path resolves outside of the static root")
    }
}

impl std::error::Error for LeavesRoot {}

/// ルートの外へ出るので断った誤り（コールドパス: 断るときだけ作る）
pub(crate) fn leaves_root() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, LeavesRoot)
}

/// ルートの外へ出るので断った誤り（`leaves_root` が作るもの）か
pub fn is_leaves_root(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<LeavesRoot>())
}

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
/// FreeBSD の capability mode の中で、起動のときに登録したルートの fd の下を確かめる・読む・リロードで足したルートの
/// ディレクトリを開く（`security::capsicum`）
#[cfg(target_os = "freebsd")]
pub(crate) use unix::{resolve_beneath, resolve_dir_beneath};

#[cfg(unix)]
mod unix {
    use super::{check_rel, leaves_root, File, Metadata};
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// 静的ルートのディレクトリ（開いた fd・開いたときに正規化したパス・どのディレクトリか）。fd は落とすときに閉じる
    pub(crate) struct RootDir {
        fd: OwnedFd,
        /// 開いたときの実体のパス（`canonicalize`。FreeBSD の capability mode の中でリロードが開いたルートは、起動時に
        /// 登録したルートの実体のパスに、そこから fd でたどった名前をつないだもの。`resolve_dir_beneath`。たどれなければ空で、
        /// そのルートは絶対リンクをたどらない。B-621 の 6 回目）。ルートの中を指す絶対シンボリックリンクの先から字句のまま
        /// 外す前置きと、ログ・メッセージにだけ使う（名前で引かない。[`resolve_beneath`]）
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

    /// `O_NOFOLLOW` の open が名前のシンボリックリンクを断ったかもしれない errno: 最後の段は Linux・OpenBSD・macOS が
    /// `ELOOP`、FreeBSD が `EMLINK`、NetBSD が `EFTYPE`。`O_DIRECTORY` の段は Linux（`O_PATH` と `O_NOFOLLOW` はリンク
    /// そのものを開けるので `O_DIRECTORY` が断る）と macOS（`O_DIRECTORY` を先に確かめる）が `ENOTDIR`。どれもリンクでない
    /// 理由でも返る（`ENOTDIR` はファイルの下を求めた・`ELOOP` は入れ子が深すぎる）ので、[`is_link_at`] で確かめる
    fn may_be_link(e: &io::Error) -> bool {
        match e.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => true,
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

    /// ディレクトリの fd `dir` の下の名前 `name`（`/` を含まない）がシンボリックリンクか（`fstatat(AT_SYMLINK_NOFOLLOW)`。
    /// たどらない）
    fn is_link_at(dir: RawFd, name: &CStr) -> io::Result<bool> {
        // SAFETY: stat はこの呼び出しの間だけ書かれる領域
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: dir は開いているディレクトリの fd、name は NUL 終端の C 文字列、st は書き込める領域
        if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((st.st_mode & libc::S_IFMT) == libc::S_IFLNK)
    }

    /// リンクの先を読む領域の長さ（Linux の `PATH_MAX`。BSD・macOS は 1024 なのでどの OS の先も入る）
    const LINK_BUF: usize = 4096;

    /// ディレクトリの fd `dir` の下のシンボリックリンク `name` の先を `buf` へ読み、長さを返す（`readlinkat`）。入り切ら
    /// ないもの（切り詰められたかもしれない）・空のものは開かない
    fn read_link_at(dir: RawFd, name: &CStr, buf: &mut [u8; LINK_BUF]) -> io::Result<usize> {
        // SAFETY: dir は開いているディレクトリの fd、name は NUL 終端の C 文字列、buf は LINK_BUF バイトの書き込める領域
        // （書くのは返した長さまで。NUL は付かない）
        let n = unsafe { libc::readlinkat(dir, name.as_ptr(), buf.as_mut_ptr().cast(), LINK_BUF) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n >= LINK_BUF {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        if n == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        Ok(n)
    }

    /// リンクを展開する回数の上限（Linux の `MAXSYMLINKS` と同じ。超えたら `ELOOP`）
    const MAX_LINKS: u32 = 40;
    /// 開いたままにするディレクトリの fd の数（ルートからの深さ）の上限（超えたら `ENAMETOOLONG`）
    const MAX_DEPTH: usize = 128;

    /// `path[pos..]` の次の名前の範囲（空の名前と `.` は飛ばす）。無ければ `None`
    fn next_component(path: &[u8], mut pos: usize) -> Option<(usize, usize)> {
        loop {
            while path.get(pos) == Some(&b'/') {
                pos += 1;
            }
            if pos >= path.len() {
                return None;
            }
            let end = path[pos..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(path.len(), |i| pos + i);
            if path[pos..end] != *b"." {
                return Some((pos, end));
            }
            pos = end;
        }
    }

    /// 絶対リンクの先 `target` から、ルートを開いたときに正規化したパス `canonical` を名前の単位の前置きとして外した
    /// 残り（前置きでなければ `None`）。字句だけで比べる（`.` と重なった `/` は飛ばし、`..` はそのまま残すので、残りの
    /// `..` はルートの上へ出るとき断られる）。前置きを名前で引くことはしない。
    ///
    /// FreeBSD: 空の `canonical` は「実体のパスが分からない」（capability mode の中でリロードが開いたルートで、途中に読めず
    /// 検索だけ許すディレクトリがあったもの。`security::capsicum` の `open_dir_with_real_path`）。前置きが無いので、絶対
    /// リンクはどれも断る（空のパスはどの絶対パスの前置きにもなるので、ここで先に断る。B-621 の 6 回目）
    fn strip_root<'a>(canonical: &Path, target: &'a [u8]) -> Option<&'a [u8]> {
        #[cfg(target_os = "freebsd")]
        if canonical.as_os_str().is_empty() {
            return None;
        }
        let target = Path::new(std::ffi::OsStr::from_bytes(target));
        target
            .strip_prefix(canonical)
            .ok()
            .map(|rest| rest.as_os_str().as_bytes())
    }

    #[cfg(test)]
    thread_local! {
        /// 試験用: [`resolve_beneath`] が途中の段のディレクトリを開いた直後に呼ぶ（その深さ）。解決の途中で名前を入れ替える
        /// 試験が使う
        pub(super) static AFTER_STEP: std::cell::RefCell<Option<Box<dyn FnMut(usize)>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// ルートの fd `root` の下の `rel` を、ディレクトリの fd に対する `*at()` だけで開く（B-621 の 3 回目。fd からリンクを
    /// 解決する経路）。カーネルの封じ込め（`openat2` の `RESOLVE_BENEATH`・FreeBSD の `O_RESOLVE_BENEATH`）がリンクを
    /// 断ったとき・`openat2` の `EAGAIN` がやり直しの後も続いたとき（`linux::retry_races`。B-753）・1 段ずつ開く OS でリンクに
    /// 当たったときに呼ぶ（offload の中。設定の読み込みの検査も同じ関数で確かめる）。
    ///
    /// - 名前を 1 つずつ `O_NOFOLLOW` で開く。途中の段はディレクトリとして開いて積み重ねる（`..` は 1 つ戻す。ルートより上は
    ///   [`leaves_root`] で断る）。
    /// - 名前がシンボリックリンクなら（[`may_be_link`] の errno を [`is_link_at`] で確かめる）、そのリンクのあるディレクトリの
    ///   fd から `readlinkat` で先を読む。相対の先は残りの前へつなぐ。絶対の先は、`canonical`（ルートを開いたときに
    ///   正規化したパス）を名前の単位の前置きとして字句のまま外して残りの前へつなぎ、ルートの fd からやり直す（前置きは
    ///   名前で引かない）。前置きでなければ [`leaves_root`] で断る。展開は [`MAX_LINKS`] 回まで（超えたら `ELOOP`）。
    /// - 最後の `/`（リンクの先の最後の `/` も）はディレクトリを求める。最後の段のフラグは 1 段ずつ開く経路と同じ。
    ///
    /// 名前・パスでは何も開かない: 解決の途中で名前が入れ替えられても、開いた fd の下だけを開き、入れ替えた後のリンクは
    /// そのリンクのあるディレクトリの fd から読む
    pub(crate) fn resolve_beneath(
        root: RawFd,
        canonical: &Path,
        rel: &[u8],
    ) -> io::Result<(File, Metadata)> {
        resolve_with(root, canonical, rel, &mut ())
    }

    /// 解決がたどった名前（リンクを展開した後の、ルートから開いた段の名前）を覚えるもの。要求の経路（[`resolve_beneath`]）
    /// は覚えない `()`（何もしないので、要求の経路の解決は覚える前と同じ）。覚えるのはリロードで足したルートを capability
    /// mode の中で開くときだけ（`resolve_dir_beneath`。B-621 の 4 回目）
    trait Trail {
        /// 段 `name` を開いて下りた
        fn enter(&mut self, name: &[u8]);
        /// `..` で 1 段戻った
        fn leave(&mut self);
        /// 絶対の先でルートからやり直す
        fn restart(&mut self);
    }

    impl Trail for () {
        #[inline(always)]
        fn enter(&mut self, _: &[u8]) {}
        #[inline(always)]
        fn leave(&mut self) {}
        #[inline(always)]
        fn restart(&mut self) {}
    }

    #[cfg(any(target_os = "freebsd", test))]
    impl Trail for Vec<Vec<u8>> {
        fn enter(&mut self, name: &[u8]) {
            self.push(name.to_vec());
        }
        fn leave(&mut self) {
            self.pop();
        }
        fn restart(&mut self) {
            self.clear();
        }
    }

    /// [`resolve_beneath`] の本体（`trail` がたどった名前を覚える）
    fn resolve_with<T: Trail>(
        root: RawFd,
        canonical: &Path,
        rel: &[u8],
        trail: &mut T,
    ) -> io::Result<(File, Metadata)> {
        // 残りのパス（`path[pos..]`）。リンクの先はこの前へつなぐ
        let mut path: Vec<u8> = rel.to_vec();
        let mut pos = 0usize;
        // ルートの下の開いたディレクトリ（空ならルートにいる）
        let mut stack: Vec<OwnedFd> = Vec::new();
        let mut links = 0u32;
        let mut target = [0u8; LINK_BUF];
        loop {
            let cur = stack.last().map_or(root, |f| f.as_raw_fd());
            let Some((start, end)) = next_component(&path, pos) else {
                // 名前が尽きた: 今いるディレクトリそのもの
                let fd = with_cstr(b".", |c| {
                    openat(cur, c, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
                })?;
                return finish(fd);
            };
            let name = &path[start..end];
            if name == b".." {
                if stack.pop().is_none() {
                    return Err(leaves_root());
                }
                trail.leave();
                pos = end;
                continue;
            }
            let last = next_component(&path, end).is_none();
            // 最後の名前の後ろに `/`（`/.` も）が残っていればディレクトリを求める
            let want_dir = last && end < path.len();
            let flags = if !last {
                STEP_FLAGS
            } else if want_dir {
                LAST_FLAGS | libc::O_DIRECTORY
            } else {
                LAST_FLAGS
            };
            let opened = with_cstr(name, |c| match openat(cur, c, flags) {
                Ok(fd) => Ok(Some(fd)),
                Err(e) if may_be_link(&e) && is_link_at(cur, c).unwrap_or(false) => Ok(None),
                Err(e) => Err(e),
            })?;
            match opened {
                Some(fd) if last => {
                    trail.enter(name);
                    return finish(fd);
                }
                Some(fd) => {
                    if stack.len() >= MAX_DEPTH {
                        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
                    }
                    stack.push(fd);
                    trail.enter(name);
                    pos = end;
                    #[cfg(test)]
                    AFTER_STEP.with(|h| {
                        if let Some(f) = h.borrow_mut().as_mut() {
                            f(stack.len());
                        }
                    });
                }
                None => {
                    links += 1;
                    if links > MAX_LINKS {
                        return Err(io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    let n = with_cstr(name, |c| read_link_at(cur, c, &mut target))?;
                    let t = &target[..n];
                    let (head, restart) = if t[0] == b'/' {
                        (strip_root(canonical, t).ok_or_else(leaves_root)?, true)
                    } else {
                        (t, false)
                    };
                    let tail = &path[end..];
                    let mut next = Vec::with_capacity(head.len() + tail.len() + 1);
                    next.extend_from_slice(head);
                    // 先の最後の `/`・`/.` はディレクトリを求める（`strip_root` は名前の単位で外すので、絶対の先の最後の
                    // `/` と `.` を落とす。`/` を残す。相対の先は `/.` のまま残り、`next_component` が `.` を飛ばしても
                    // その前の名前をディレクトリとして開く。B-621 の 4 回目）
                    if restart
                        && (t.ends_with(b"/") || t.ends_with(b"/."))
                        && !head.is_empty()
                        && !head.ends_with(b"/")
                    {
                        next.push(b'/');
                    }
                    next.extend_from_slice(tail);
                    if restart {
                        stack.clear();
                        trail.restart();
                    }
                    path = next;
                    pos = 0;
                }
            }
        }
    }

    /// ルートの fd `root` の下のディレクトリ `rel` を fd からリンクを解決する経路で開き、たどった名前（リンクを展開した後
    /// の、ルートから開いた段の名前を `/` でつないだもの。ルートそのものなら空）を返す。`canonical` がルートの実体のパス
    /// なら、`canonical` にこれをつないだものがそのディレクトリの実体のパス（解決の間に名前が入れ替えられなければ）。
    ///
    /// FreeBSD の capability mode の中で、リロードで足したルートを起動時に登録したルートの下に開くときに使う（絶対パスを
    /// 引けないので、実体のパスをこれで求める。以前は設定に書いた残りを字句のままつないだので、途中のリンク〈`current ->
    /// releases/7`〉を通るルートは、実体のパスで書いた絶対リンクを断った。B-621 の 4 回目）
    #[cfg(any(target_os = "freebsd", test))]
    pub(crate) fn resolve_dir_beneath(
        root: RawFd,
        canonical: &Path,
        rel: &[u8],
    ) -> io::Result<(File, std::path::PathBuf)> {
        // 最後の `/` でディレクトリを求める（最後の段がディレクトリへのリンクでも、たどった先の名前を覚える）
        let mut want = rel.to_vec();
        if !want.is_empty() && !want.ends_with(b"/") {
            want.push(b'/');
        }
        let mut names: Vec<Vec<u8>> = Vec::new();
        let (dir, meta) = resolve_with(root, canonical, &want, &mut names)?;
        if !meta.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let mut real = std::path::PathBuf::new();
        for name in &names {
            real.push(std::ffi::OsStr::from_bytes(name));
        }
        Ok((dir, real))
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
                    Err(e) if super::linux::is_retry_hint(&e) => self.resolve(rel),
                    other => other,
                };
            }
            #[cfg(not(target_os = "freebsd"))]
            self.walk_or_resolve(rel)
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
            // O_RESOLVE_BENEATH はルートの中を指す絶対シンボリックリンクも、ルートの上へ出て戻る `..` も ENOTCAPABLE で
            // 断る（Linux の EXDEV と同じ）。fd からリンクを解決する経路で確かめ直す（capability mode の中でも外でも。
            // 使う syscall は openat・fstatat・readlinkat で、どれもルートの fd の権利 CAP_LOOKUP・CAP_FSTAT の内。
            // B-621 の 3 回目）
            match res {
                Err(e) if e.raw_os_error() == Some(libc::ENOTCAPABLE) => self.resolve(rel),
                other => other,
            }
        }

        /// fd からリンクを解決する経路（[`resolve_beneath`]）でこのルートの下の `rel`（確かめ済み）を開く
        fn resolve(&self, rel: &str) -> io::Result<(File, Metadata)> {
            resolve_beneath(self.fd.as_raw_fd(), &self.canonical, rel.as_bytes())
        }

        /// テスト用: 1 段ずつ `O_NOFOLLOW` で開く経路（openat2 の無い OS・使えないときの経路。テストはどの OS でも）
        #[cfg(test)]
        pub(crate) fn open_walk(&self, rel: &str) -> io::Result<(File, Metadata)> {
            check_rel(rel)?;
            self.walk_or_resolve(rel)
        }

        /// テスト用: 初めから fd からリンクを解決する経路で開く（カーネルの封じ込めが通す形も、この経路の結論を確かめる）
        #[cfg(test)]
        pub(crate) fn open_resolved(&self, rel: &str) -> io::Result<(File, Metadata)> {
            check_rel(rel)?;
            self.resolve(rel)
        }

        /// テスト用: このルートの下のディレクトリを [`resolve_dir_beneath`] で開き、たどった名前を返す
        #[cfg(test)]
        pub(crate) fn open_dir_resolved(
            &self,
            rel: &str,
        ) -> io::Result<(File, std::path::PathBuf)> {
            resolve_dir_beneath(self.fd.as_raw_fd(), &self.canonical, rel.as_bytes())
        }

        /// 1 段ずつ開き、リンクに当たったかもしれなければ（[`may_be_link`]）fd からリンクを解決する経路で開き直す（`rel` は
        /// 確かめ済み。リンクでなかったときは、その経路も同じ誤りで断る）
        #[cfg(any(test, not(target_os = "freebsd")))]
        fn walk_or_resolve(&self, rel: &str) -> io::Result<(File, Metadata)> {
            match self.walk(rel.as_bytes()) {
                Err(e) if may_be_link(&e) => self.resolve(rel),
                other => other,
            }
        }

        /// `rel`（確かめ済み）を 1 段ずつ開く。シンボリックリンクは途中の段も最後の段もたどらない（リンクの無い木の速い
        /// 経路。確保しない）
        #[cfg(any(test, not(target_os = "freebsd")))]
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
    pub(super) const RESOLVE: u64 = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;

    pub(super) fn openat2(dirfd: RawFd, rel: &std::ffi::CStr, resolve: u64) -> io::Result<OwnedFd> {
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
    pub(super) fn is_unsupported(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EOPNOTSUPP)
        )
    }

    /// このパスだけ `RESOLVE_BENEATH` が安全側に断った（`EXDEV`: 絶対シンボリックリンクはリンク先によらず断る。`ELOOP`:
    /// マジックリンク・入れ子が深すぎるリンク。`EAGAIN`: `..` の確かめの競合が [`retry_races`] の後も続いた。B-753）。
    /// fd からリンクを解決する経路（`unix::resolve_beneath`）で確かめ直す
    pub(super) fn is_retry_hint(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::EXDEV) | Some(libc::ELOOP) | Some(libc::EAGAIN)
        )
    }

    /// [`retry_races`] がやり直す回数の上限（最初の 1 回は含まない）
    pub(super) const RACE_RETRIES: u32 = 8;

    /// `RESOLVE_CACHED` の無い `openat2`（`open`）を、`EAGAIN` の間だけ [`RACE_RETRIES`] 回までその場でやり直す（B-753）。
    ///
    /// `RESOLVE_BENEATH` の解決が `..` を通る間に、システムのどこかで名前の付け替え・マウントの変化があると、カーネルは
    /// ルートの外へ出ていないと言い切れずに `EAGAIN` を返す（付け替えの世代はシステムに 1 つで、関係の無いディレクトリの
    /// rename でも起きる）。競合は一瞬なので待たない。続けば `EAGAIN` のまま返し、呼び出し側が [`is_retry_hint`] で
    /// fd からリンクを解決する経路へ回す（その経路は `..` をカーネルに確かめさせないので、この競合が無い）
    pub(super) fn retry_races<T>(mut open: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let mut left = RACE_RETRIES;
        loop {
            match open() {
                Err(e) if left > 0 && e.raw_os_error() == Some(libc::EAGAIN) => left -= 1,
                other => return other,
            }
        }
    }

    /// ルートの fd の下の `rel`（確かめ済み）を `openat2` で開く。`openat2` が使えなければ `None`（1 段ずつ開く）。
    /// [`is_retry_hint`] の誤りは、呼び出し側が fd からリンクを解決する経路で開き直す
    pub(super) fn open_beneath(dirfd: RawFd, rel: &str) -> Option<io::Result<(File, Metadata)>> {
        if OPENAT2_UNAVAILABLE.load(Ordering::Relaxed) {
            return None;
        }
        match with_cstr(rel.as_bytes(), |c| {
            retry_races(|| openat2(dirfd, c, RESOLVE))
        }) {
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
    /// `<linux/stat.h>` の `STATX_TYPE | STATX_MODE | STATX_MTIME | STATX_CTIME | STATX_INO | STATX_SIZE`（変更時刻は
    /// どのファイルかの一部。B-624）
    const STATX_WANTED: u32 = 0x1 | 0x2 | 0x40 | 0x80 | 0x100 | 0x200;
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
            // ino・装置の番号・変更時刻は mask を見ずに読む（`std::fs::Metadata` も同じ。どちらの経路で作ったエントリも
            // 同じ値にする。B-624）
            id: super::super::FileId::from_statx(
                st.dev_major,
                st.dev_minor,
                st.ino,
                st.ctime.tv_sec,
                st.ctime.tv_nsec,
            ),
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
                    // 解決にディスクの読み込み・再検証が要る（`..` の確かめの競合も同じ errno）: ワーカーの上ではやり直さず、
                    // offload の経路で開く
                    Some(libc::EAGAIN) => {
                        #[cfg(all(test, any(feature = "http2", feature = "http3")))]
                        crate::cache::test_hooks::EAGAINS
                            .set(crate::cache::test_hooks::EAGAINS.get() + 1);
                        None
                    }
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
    use super::{check_rel, leaves_root, File, Metadata};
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
                return Err(leaves_root());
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
    /// openat2 の経路と 1 段ずつの経路（openat2 の無い OS は名前のリンクを fd からリンクを解決する経路で開く）で同じ結論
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

    /// B-621 の 4 回目（R4-3）: リロードで足したルートを登録済みのルートの下で開くとき、途中のリンク（`current ->
    /// releases/7`。相対・絶対・最後の段・`..`）を展開した後の実体の名前を返す（capability mode の中のルートの実体の
    /// パスはこれを起動時のルートの実体のパスへつないだもの）。ディレクトリでなければ `ENOTDIR`、ルートの外は断る
    #[cfg(unix)]
    #[test]
    fn dir_resolution_returns_the_real_names_it_opened() {
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        fs::create_dir_all(root.join("releases/7/sub")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(root.join("releases/7/f.txt"), "f").unwrap();
        symlink("releases/7", root.join("current")).unwrap();
        symlink(root.join("releases/7"), root.join("abs_current")).unwrap();
        symlink("current/sub", root.join("chain")).unwrap();
        symlink("../outside", root.join("out")).unwrap();
        let dir = open_dir_for_test(&root);
        for (rel, want) in [
            ("", ""),
            ("releases/7/sub", "releases/7/sub"),
            ("current", "releases/7"),
            ("current/", "releases/7"),
            ("current/sub", "releases/7/sub"),
            ("abs_current/sub", "releases/7/sub"),
            ("chain", "releases/7/sub"),
            ("current/../7/./sub", "releases/7/sub"),
        ] {
            let (f, real) = dir
                .open_dir_resolved(rel)
                .unwrap_or_else(|e| panic!("{rel:?}: {e}"));
            assert_eq!(real, PathBuf::from(want), "{rel:?}");
            assert!(f.metadata().unwrap().is_dir(), "{rel:?}");
            // つないだパスが、名前で引いた実体のパスと同じ
            assert_eq!(
                root.join(&real),
                root.join(rel).canonicalize().unwrap(),
                "{rel:?}"
            );
        }
        let err = dir.open_dir_resolved("current/f.txt").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR), "{err}");
        assert!(dir.open_dir_resolved("nope").is_err());
        for rel in ["out", "..", "current/../../.."] {
            let err = dir.open_dir_resolved(rel).unwrap_err();
            assert!(is_leaves_root(&err), "{rel:?}: {err}");
        }
    }

    /// fd からリンクを解決する経路だけで開く（カーネルの封じ込めが通す形もこの経路の結論を確かめる）
    #[cfg(unix)]
    fn read_resolved(dir: &RootDir, rel: &str) -> io::Result<String> {
        let (mut f, meta) = dir.open_resolved(rel)?;
        if !meta.is_file() {
            return Ok(String::from("<dir>"));
        }
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    /// どの経路で開いたか（試験の表の名前）と、その結果
    #[cfg(unix)]
    fn read_all(dir: &RootDir, rel: &str) -> Vec<(&'static str, io::Result<String>)> {
        vec![
            ("open_file", read(dir, rel)),
            ("walk", read_walk(dir, rel)),
            ("resolve", read_resolved(dir, rel)),
        ]
    }

    /// 表の 1 行の期待（配る中身・ルートの外へ出るので断る・ほかの理由で断る・無い）
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy)]
    enum Want {
        Serves(&'static str),
        Leaves,
        Refused,
        NotFound,
    }

    /// 表の行をどの経路でも確かめる
    #[cfg(unix)]
    fn check_rows(dir: &RootDir, rows: &[(&str, &str, Want)]) {
        for (shape, rel, want) in rows {
            for (how, got) in read_all(dir, rel) {
                match (want, &got) {
                    (Want::Serves(s), Ok(body)) if body == s => {}
                    (Want::Leaves, Err(e)) if is_leaves_root(e) => {}
                    (Want::Refused, Err(e))
                        if e.kind() != io::ErrorKind::NotFound && !is_leaves_root(e) => {}
                    (Want::NotFound, Err(e)) if e.kind() == io::ErrorKind::NotFound => {}
                    _ => panic!("{shape} ({rel:?}) via {how}: want {want:?}, got {got:?}"),
                }
            }
        }
    }

    /// B-621 の 3 回目（R3-A）: リンクの形ごとの結論。ルートの中にとどまるリンク（隣・下のディレクトリ・連なり・ConfigMap・
    /// ルートの中での `..`・ルートの正規化したパスで始まる絶対リンク・ディレクトリへのリンク）はたどり、ルートの上へ出る
    /// `..`（出て戻るものも）・ルートの外の絶対リンク・文字列としてだけルートのパスで始まる絶対リンク・ループは断る。
    /// 先の無いリンクは無い（404）。ファイルの名前に `/` を付けた要求は開かない
    #[cfg(unix)]
    #[test]
    fn link_shapes_resolve_beneath_the_root_only() {
        use std::os::unix::fs::symlink;
        use std::path::Path;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("cm/..ts1")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::create_dir_all(base.join("rootx")).unwrap();
        fs::write(root.join("x.txt"), "x").unwrap();
        fs::write(root.join("sub/y.txt"), "y").unwrap();
        fs::write(root.join("sub/z.txt"), "z").unwrap();
        fs::write(root.join("cm/..ts1/robots.txt"), "cm").unwrap();
        fs::write(base.join("outside/secret.txt"), "secret").unwrap();
        fs::write(base.join("rootx/secret.txt"), "secret-x").unwrap();
        let link = |target: &Path, name: &str| symlink(target, root.join(name)).unwrap();
        let rel = |target: &str, name: &str| symlink(target, root.join(name)).unwrap();
        rel("x.txt", "sibling.txt");
        rel("sub/y.txt", "into_sub.txt");
        rel("chain2", "chain1");
        rel("chain3.txt", "chain2");
        rel("x.txt", "chain3.txt");
        rel("..ts1", "cm/..data");
        rel("..data/robots.txt", "cm/robots.txt");
        rel("../x.txt", "sub/up.txt");
        rel("../outside/secret.txt", "esc.txt");
        rel("../root/x.txt", "esc_back.txt");
        link(&root.join("x.txt"), "abs_in.txt");
        link(&root, "abs_root");
        link(&base.join("outside/secret.txt"), "abs_out.txt");
        link(&base.join("rootx/secret.txt"), "abs_prefix.txt");
        link(&root.join("../outside/secret.txt"), "abs_dotdot.txt");
        rel("loop_b", "loop_a");
        rel("loop_a", "loop_b");
        rel("self", "self");
        rel("nope.txt", "dangling.txt");
        rel("sub", "dir_link");
        rel("sub/", "dir_link_slash");
        link(&root.join("sub/"), "abs_sub_slash");
        link(&root.join("x.txt/"), "abs_file_slash");
        // B-621 の 4 回目（R4-4）: 先が `/.` で終わる（`Path` は最後の `.` を落とすので、絶対の先も落とさずに確かめる）
        let dot = |p: &Path| std::path::PathBuf::from(format!("{}/.", p.display()));
        link(&dot(&root.join("sub")), "abs_sub_dot");
        link(&dot(&root.join("x.txt")), "abs_file_dot");
        rel("x.txt/.", "file_dot");
        // R4-10: ルートの別名（ルートを指すリンク）を通る絶対リンクは、実体のパスで始まらないので断る（macOS の一時
        // ディレクトリ `/var/...` と `/private/var/...` と同じ形）
        symlink(&root, base.join("alias")).unwrap();
        link(&base.join("alias/x.txt"), "abs_alias.txt");
        let dir = open_dir_for_test(&root);
        check_rows(
            &dir,
            &[
                ("sibling", "sibling.txt", Want::Serves("x")),
                ("into a subdirectory", "into_sub.txt", Want::Serves("y")),
                ("chain", "chain1", Want::Serves("x")),
                ("ConfigMap", "cm/robots.txt", Want::Serves("cm")),
                (".. inside the root", "sub/up.txt", Want::Serves("x")),
                (".. escaping", "esc.txt", Want::Leaves),
                (".. leaving and coming back", "esc_back.txt", Want::Leaves),
                ("absolute inside", "abs_in.txt", Want::Serves("x")),
                (
                    "absolute to the root",
                    "abs_root/sub/z.txt",
                    Want::Serves("z"),
                ),
                ("absolute outside", "abs_out.txt", Want::Leaves),
                (
                    "absolute, a string prefix only",
                    "abs_prefix.txt",
                    Want::Leaves,
                ),
                ("absolute through ..", "abs_dotdot.txt", Want::Leaves),
                ("loop", "loop_a", Want::Refused),
                ("self loop", "self", Want::Refused),
                ("dangling", "dangling.txt", Want::NotFound),
                ("link to a directory", "dir_link", Want::Serves("<dir>")),
                ("link to a directory, /", "dir_link/", Want::Serves("<dir>")),
                (
                    "through a link to a directory",
                    "dir_link/z.txt",
                    Want::Serves("z"),
                ),
                (
                    "target ending in /",
                    "dir_link_slash/z.txt",
                    Want::Serves("z"),
                ),
                (
                    "absolute target ending in /",
                    "abs_sub_slash/z.txt",
                    Want::Serves("z"),
                ),
                (
                    "absolute target ending in /, a directory",
                    "abs_sub_slash",
                    Want::Serves("<dir>"),
                ),
                (
                    "absolute target ending in /, a file",
                    "abs_file_slash",
                    Want::Refused,
                ),
                (
                    "absolute target ending in /., a directory",
                    "abs_sub_dot",
                    Want::Serves("<dir>"),
                ),
                (
                    "absolute target ending in /., below",
                    "abs_sub_dot/z.txt",
                    Want::Serves("z"),
                ),
                (
                    "absolute target ending in /., a file",
                    "abs_file_dot",
                    Want::Refused,
                ),
                ("target ending in /., a file", "file_dot", Want::Refused),
                (
                    "absolute through an alias of the root",
                    "abs_alias.txt",
                    Want::Leaves,
                ),
                ("a file with /", "sibling.txt/", Want::Refused),
                ("a file with / (no link)", "x.txt/", Want::Refused),
            ],
        );
    }

    /// B-753: `openat2` の `EAGAIN`（`..` の確かめの競合）だけを決まった回数までやり直し、続けば fd からリンクを解決する
    /// 経路へ回す誤りとして返す。ほかの誤りと成功ではやり直さない（成功する経路のシステムコールは 1 回のまま）
    #[cfg(target_os = "linux")]
    #[test]
    fn openat2_races_are_retried_a_bounded_number_of_times() {
        use super::linux::{is_retry_hint, retry_races, RACE_RETRIES};
        let errno = |n: i32| io::Error::from_raw_os_error(n);
        for races in 0..=RACE_RETRIES {
            let mut calls = 0;
            let got = retry_races(|| {
                calls += 1;
                if calls <= races {
                    Err(errno(libc::EAGAIN))
                } else {
                    Ok(calls)
                }
            });
            assert_eq!(got.unwrap(), races + 1, "{races} races, then success");
        }
        let mut calls = 0;
        let err = retry_races(|| -> io::Result<()> {
            calls += 1;
            Err(errno(libc::EAGAIN))
        })
        .unwrap_err();
        assert_eq!(calls, RACE_RETRIES + 1, "retries are bounded");
        assert!(
            is_retry_hint(&err),
            "a race that does not end must go to the descriptor walk: {err}"
        );
        for other in [libc::ENOENT, libc::EXDEV, libc::ELOOP, libc::EACCES] {
            let mut calls = 0;
            let err = retry_races(|| -> io::Result<()> {
                calls += 1;
                Err(errno(other))
            })
            .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(other));
            assert_eq!(calls, 1, "errno {other} is not a race");
        }
    }

    /// B-753: 関係の無いディレクトリで名前の付け替えが続いていても、`..` を通るリンクの先を必ず開ける。生の `openat2` が
    /// `EAGAIN` を返したことを数え、1 回も起こせなければ失敗にする（競合の無いまま通ったことにしない）。同じ競合の中で、
    /// ルートの外へ出るリンクは毎回断る（やり直しと回り道が封じ込めを緩めない）。
    ///
    /// 長いリンク（`..` を 101 回通る）は解決に時間が掛かるので競合に当たりやすく、やり直しの上限を超えて fd から解決する
    /// 経路へ回る場合も踏む。その回数は出力するだけで断言しない（競合の起きにくい機械で偽の赤にしない）。続いた `EAGAIN` が
    /// 回り道へ回す誤りになることは、上の回数の試験が必ず見る（`open_file` が実際に回り道で開くことは、ここで踏んだときに見る）
    #[cfg(target_os = "linux")]
    #[test]
    fn dot_dot_links_open_while_unrelated_names_are_renamed() {
        use super::linux::{is_retry_hint, is_unsupported, open_beneath, openat2, RESOLVE};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        /// 落とすときに付け替えのスレッドを止める（断言が落ちたときも。止めないと scope の合流で止まる）
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        const LIMIT: Duration = Duration::from_secs(20);
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("x.txt"), "x").unwrap();
        symlink("../x.txt", root.join("sub/up.txt")).unwrap();
        let long = format!("{}../x.txt", "../sub/".repeat(100));
        symlink(long, root.join("sub/up_long.txt")).unwrap();
        // ルートの外へ出るリンク（短いものと、競合に当たりやすい長いもの）
        fs::write(base.join("secret.txt"), "secret").unwrap();
        symlink("../../secret.txt", root.join("sub/esc.txt")).unwrap();
        let long = format!("{}../../secret.txt", "../sub/".repeat(100));
        symlink(long, root.join("sub/esc_long.txt")).unwrap();
        let dir = open_dir_for_test(&root);
        let root_fd = fs::File::open(&root).unwrap();
        let raw = |rel: &std::ffi::CStr| openat2(root_fd.as_raw_fd(), rel, RESOLVE);
        if let Err(e) = raw(c"x.txt") {
            assert!(is_unsupported(&e), "{e}");
            eprintln!("skipped: openat2 is not available here ({e})");
            return;
        }

        let stop = AtomicBool::new(false);
        // 生の openat2 の EAGAIN の数・やり直しの上限を超えた数・開いた回数
        let (mut raced, mut gave_up, mut opens) = (0u32, 0u32, 0u32);
        // 外へ出るリンクで生の openat2 が EAGAIN を返した数（出力だけ）
        let mut escapes_raced = 0u32;
        let start = Instant::now();
        std::thread::scope(|s| {
            let _stop = StopOnDrop(&stop);
            for i in 0..2 {
                // 付け替えるのは静的ルートの外の、開くファイルと関係の無いディレクトリ
                let noise = base.join(format!("noise{i}"));
                fs::create_dir(&noise).unwrap();
                fs::write(noise.join("a"), "").unwrap();
                let stop = &stop;
                s.spawn(move || {
                    let (a, b) = (noise.join("a"), noise.join("b"));
                    while !stop.load(Ordering::Relaxed) {
                        fs::rename(&a, &b).unwrap();
                        fs::rename(&b, &a).unwrap();
                    }
                });
            }
            while (opens < 2000 || raced < 100 || gave_up == 0) && start.elapsed() < LIMIT {
                for (c, rel) in [
                    (c"sub/up.txt", "sub/up.txt"),
                    (c"sub/up_long.txt", "sub/up_long.txt"),
                ] {
                    match raw(c) {
                        Ok(_) => {}
                        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => raced += 1,
                        Err(e) => panic!("{rel}: openat2: {e}"),
                    }
                    match open_beneath(root_fd.as_raw_fd(), rel).expect("openat2 is available") {
                        Ok(_) => {}
                        Err(e) if is_retry_hint(&e) => gave_up += 1,
                        Err(e) => panic!("{rel}: open_beneath: {e}"),
                    }
                    let got = read(&dir, rel);
                    assert!(
                        matches!(&got, Ok(s) if s == "x"),
                        "{rel}: open_file failed during unrelated renames: {got:?} (after {opens} opens, {raced} raw EAGAIN)"
                    );
                    opens += 1;
                }
                for (c, rel) in [
                    (c"sub/esc.txt", "sub/esc.txt"),
                    (c"sub/esc_long.txt", "sub/esc_long.txt"),
                ] {
                    match raw(c) {
                        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => escapes_raced += 1,
                        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                        other => panic!("{rel}: openat2: {other:?}"),
                    }
                    let got = read(&dir, rel);
                    assert!(
                        matches!(&got, Err(e) if is_leaves_root(e)),
                        "{rel}: a link out of the root must be refused during unrelated renames: {got:?}"
                    );
                }
            }
        });
        eprintln!(
            "B-753: {opens} opens in {:?}: {raced} raw EAGAIN, {gave_up} past the retries; {escapes_raced} raw EAGAIN on links out of the root",
            start.elapsed()
        );
        assert!(
            raced > 0,
            "not exercised: openat2 never returned EAGAIN in {opens} opens over {LIMIT:?} (the renames must run in parallel with the opens; this needs at least 2 CPUs)"
        );
    }

    /// B-621 の 3 回目（R3-A。見直しの single-file-containment-3）: 開いたルートのディレクトリを名前ごと入れ替えられても
    /// （`www` を `www.x` へ移し、別の `www` を作る）、リンクは開いたディレクトリの中のものを、開いたディレクトリの fd から
    /// 読んで解決する。新しい `www` のリンクを読んで、古いディレクトリの別のファイル（`secret.key`）を配らない。
    ///
    /// 以前（2 回目まで）の手掛かりの経路は、開いたときに正規化したパスを名前で `canonicalize` したので、新しい `www` の
    /// リンクの先の名前（`secret.key`）を古いディレクトリの fd の下で開いた
    #[cfg(unix)]
    #[test]
    fn replaced_directory_never_serves_another_file_of_the_old_directory() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let www = base.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("robots-v2.txt"), "robots-v2").unwrap();
        fs::write(www.join("secret.key"), "old-secret").unwrap();
        symlink(www.join("robots-v2.txt"), www.join("robots.txt")).unwrap();
        symlink("robots-v2.txt", www.join("rel_robots.txt")).unwrap();
        let dir = open_dir_for_test(&www);
        for rel in ["robots.txt", "rel_robots.txt"] {
            for (how, got) in read_all(&dir, rel) {
                assert_eq!(got.unwrap(), "robots-v2", "{rel} via {how} before");
            }
        }
        // 名前ごと入れ替える（fd は元のディレクトリのまま）
        fs::rename(&www, base.join("www.x")).unwrap();
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("secret.key"), "").unwrap();
        symlink(www.join("secret.key"), www.join("robots.txt")).unwrap();
        symlink("secret.key", www.join("rel_robots.txt")).unwrap();
        for rel in ["robots.txt", "rel_robots.txt"] {
            for (how, got) in read_all(&dir, rel) {
                assert!(
                    matches!(&got, Ok(s) if s == "robots-v2"),
                    "{rel} via {how} after the directory was replaced: {got:?} (want the old directory's own link target)"
                );
            }
        }
    }

    /// B-621 の 3 回目（R3-A）: 解決の途中で名前を入れ替える（試験の掛け金 `AFTER_STEP` が、途中の段のディレクトリを開いた
    /// 直後に入れ替える）。次の段をルートの外への絶対・相対のリンクに替えても外は開かない（そのリンクは開いたディレクトリの
    /// fd から読み、ルートの外なので断る）。中への別のリンクに替えればそちらを開く。開いた段のディレクトリそのものを名前ごと
    /// 入れ替えても、開いた fd の下だけを開く（新しいディレクトリの中身を混ぜない）
    #[cfg(unix)]
    #[test]
    fn component_swapped_for_a_link_mid_walk_never_leaves_the_root() {
        use std::os::unix::fs::symlink;
        use std::path::{Path, PathBuf};
        fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
            let tmp = tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let root = base.join("root");
            fs::create_dir_all(root.join("a/b")).unwrap();
            fs::create_dir_all(root.join("a/b2")).unwrap();
            fs::create_dir_all(base.join("outside/b")).unwrap();
            fs::write(root.join("a/b/c.txt"), "inside").unwrap();
            fs::write(root.join("a/b2/c.txt"), "inside-b2").unwrap();
            fs::write(base.join("outside/b/c.txt"), "secret").unwrap();
            symlink("a", root.join("lnk")).unwrap();
            (tmp, base, root)
        }
        /// 深さ `at` の段を開いた直後に 1 回だけ `swap` を呼んで、`rel` を fd からリンクを解決する経路で開く
        fn run(
            root: &Path,
            rel: &str,
            at: usize,
            swap: impl FnOnce() + 'static,
        ) -> io::Result<String> {
            let dir = open_dir_for_test(root);
            let mut swap = Some(swap);
            super::unix::AFTER_STEP.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |depth| {
                    if depth == at {
                        if let Some(f) = swap.take() {
                            f();
                        }
                    }
                }))
            });
            let got = read_resolved(&dir, rel);
            super::unix::AFTER_STEP.with(|h| *h.borrow_mut() = None);
            got
        }
        let swap_b = |root: &Path, target: PathBuf| {
            let root = root.to_path_buf();
            move || {
                fs::rename(root.join("a/b"), root.join("a/b.real")).unwrap();
                symlink(&target, root.join("a/b")).unwrap();
            }
        };
        // 次の段を外への絶対リンクに
        let (_t, base, root) = fixture();
        let got = run(
            &root,
            "lnk/b/c.txt",
            1,
            swap_b(&root, base.join("outside/b")),
        );
        assert!(
            matches!(&got, Err(e) if is_leaves_root(e)),
            "absolute: {got:?}"
        );
        // 外への相対リンクに
        let (_t, _base, root) = fixture();
        let got = run(
            &root,
            "lnk/b/c.txt",
            1,
            swap_b(&root, PathBuf::from("../../outside/b")),
        );
        assert!(
            matches!(&got, Err(e) if is_leaves_root(e)),
            "relative: {got:?}"
        );
        // 中の別のディレクトリへのリンクに
        let (_t, _base, root) = fixture();
        let got = run(&root, "lnk/b/c.txt", 1, swap_b(&root, PathBuf::from("b2")));
        assert_eq!(got.unwrap(), "inside-b2", "a link inside");
        // 開いた段（a）を名前ごと入れ替える: 古い a の fd の下を開き続ける
        let (_t, _base, root) = fixture();
        let r = root.clone();
        let got = run(&root, "lnk/b/c.txt", 1, move || {
            fs::rename(r.join("a"), r.join("a.old")).unwrap();
            fs::create_dir_all(r.join("a/b")).unwrap();
            fs::write(r.join("a/b/c.txt"), "replaced").unwrap();
        });
        assert_eq!(got.unwrap(), "inside", "the opened directory was replaced");
    }

    /// B-621 の 3 回目（R3-A）: リンクの展開は 40 回まで（連なりの 40 本目までは開き、41 本目で `ELOOP`）
    #[cfg(unix)]
    #[test]
    fn link_expansions_are_bounded() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("end.txt"), "end").unwrap();
        // l0 -> l1 -> ... -> l40 -> end.txt（l0 から数えて 41 本）
        symlink("end.txt", root.join("l40")).unwrap();
        for i in (0..40).rev() {
            symlink(format!("l{}", i + 1), root.join(format!("l{i}"))).unwrap();
        }
        let dir = open_dir_for_test(&root);
        assert_eq!(read_resolved(&dir, "l1").unwrap(), "end", "40 links");
        let got = read_resolved(&dir, "l0");
        assert_eq!(
            got.as_ref().err().and_then(|e| e.raw_os_error()),
            Some(libc::ELOOP),
            "41 links: {got:?}"
        );
    }

    /// B-432・T4（B-621）: 開いた後で途中の段をルートの外へのシンボリックリンクへ入れ替えても外を開かない（fd からリンクを
    /// 解決する経路も名前で開かず、同じ fd から 1 段ずつ開き、リンクはそのリンクのあるディレクトリの fd から読む）。設定から
    /// 外れたルートの手元のハンドルでも同じ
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
