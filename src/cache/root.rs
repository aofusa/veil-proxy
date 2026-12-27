//! 静的配信のルートのハンドル（B-621）
//!
//! File のルート（`[[route]] action = { type = "File", path = ... }`）は、設定の読み込みのときにルートのディレクトリを
//! 開いた **変わらないハンドル**（[`StaticRoot`]: 開いた fd・id・どのディレクトリか）を持つ。要求はそのハンドルの下だけを
//! 開き（`resolve::RootDir`）、静的配信のキャッシュのエントリはハンドルの id で分ける（別のハンドルで開いたエントリを
//! 引かない）。パスでルートを選ぶ表・時間で消す仕組みは無い。
//!
//! 1 つのファイルのルート（`path` がファイル）は、**ファイルのあるディレクトリのルートを、その 1 つの名前に限ったもの**
//! （B-621 の 2 回目）。ハンドルは `path` の親ディレクトリ（途中のリンクはたどる）を開き、名前は設定に書いた名前のまま
//! 持つ。最後の段（ファイルの名前）は要求のたびに、そのハンドルの下で開くときにだけ解決する（ディレクトリの中に
//! とどまるリンクはたどり、外へ出るリンクは開かない）。読み込み・監視・遅れて開くときにファイルの名前を解決しない
//! （以前は `path` を正規化してリンクの先の親と名前を持ったので、ディレクトリに書ける者がリンクで先を外へ向けられた）。
//!
//! - **スロット**（[`RootSlot`]）: 設定のルートの `path` ごとに 1 つ。最新のハンドルと版の番号を持つ。ディスクの監視が
//!   `path` の付け替えを捉えたとき（B-546・B-583）・開けていなかったルートを要求が初めて開いたときに、新しいハンドルを
//!   置いて版を進める（置いたハンドルは変えない。前のハンドルを持つ要求は前のディレクトリで最後まで応える）。
//! - **束縛**（[`RootBinding`]）: `Backend::SendFile` が持つ。ワーカーのルートの表（`upstream::route_match`）に置く値は、
//!   表を作ったときのハンドルと版を持つ（`RootBinding::pin`）。要求はハンドルを借り、スロットの版を 1 回読む（原子的な
//!   読み取り 1 回。書き込み・ロック・確保は無い）。版が違えば（付け替えの後の最初の要求）最新のハンドルを取り、この
//!   ワーカーの表からそのルートの値を外す（次の要求が作り直す）。トラフィック制御が要求ごとに作る `Backend` は表に無い
//!   ので、ワーカーごとの写し（スレッドローカルの `Rc`）からハンドルを借りる（版の読み取り 1 回と、スレッドローカルの
//!   表の照合。ワーカーの間で共有する書き込みは無い。B-621 の 2 回目: 以前は要求ごとに共有の参照カウントを増減した）。
//! - **登録簿**: 設定を読み直すときに、同じ `path` で同じディレクトリを指すスロットを使い続ける（キャッシュのエントリを
//!   捨てない）。指す先が変わっていれば新しいスロットを作る（前の設定の要求は前のスロットで応える）。
//! - **掃除**: ハンドルが落ちるとき（どのワーカーの表・要求・offload も持たなくなったとき）は id を積むだけ（ロックしない。
//!   ワーカーの上で落ちることがある）。キャッシュから id のエントリを除くのは設定のリロードと監視のスレッドだけ。

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use arc_swap::ArcSwapOption;

use super::resolve::RootDir;

/// ハンドルの id（プロセスの中で使い回さない。0 は使わない）
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 静的配信のルートのハンドル: 開いたディレクトリ 1 つ（変わらない）。落とすときに fd を閉じ、id を掃除の列へ積む
pub struct StaticRoot {
    id: u64,
    dir: RootDir,
    /// 1 つのファイルのルート: 開いたディレクトリの中のファイルの名前（設定に書いた `path` の最後の段のまま。解決しない）
    file: Option<Box<str>>,
    /// 新しい要求には使わなくなった（スロットに新しいハンドルを置いた・ルートが設定から外れた）。立てた後は、このハンドル
    /// で作ったエントリをキャッシュへ入れない（id の掃除を最後にする）
    retired: AtomicBool,
}

impl StaticRoot {
    fn new(dir: RootDir, file: Option<Box<str>>) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            dir,
            file,
            retired: AtomicBool::new(false),
        }
    }

    /// プロセスの中で一意な id（キャッシュのキーの先頭）
    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 1 つのファイルのルートのファイルの名前（ディレクトリのルートは `None`）
    #[inline]
    pub fn file_name(&self) -> Option<&str> {
        self.file.as_deref()
    }

    /// 開いたディレクトリの正規化したパス（ログ用）
    pub fn canonical(&self) -> &Path {
        self.dir.canonical()
    }

    /// ログに出す実体のパス。分からない（空。FreeBSD の capability mode の中で、読めず検索だけ許すディレクトリの下に足した
    /// ルート）ときは `""` でなく決まった言い方にする（B-621 の 7 回目）
    fn logged_real_path(&self) -> LoggedRealPath<'_> {
        LoggedRealPath(self.dir.canonical())
    }

    /// 開いたディレクトリの装置と inode の番号（ディスクの監視が付いているディレクトリと比べる。N6）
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
    pub(crate) fn dir_ident(&self) -> (u64, u64) {
        self.dir.ident()
    }

    /// まだ新しい要求に使うハンドルか（キャッシュへ入れるかの判定。ミスの経路だけで読む）
    #[inline]
    pub fn is_current(&self) -> bool {
        !self.retired.load(Ordering::Relaxed)
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
    }

    /// 試験用: このハンドルを退かせる
    #[cfg(all(test, feature = "cache"))]
    pub(crate) fn retire_for_test(&self) {
        self.retire();
    }

    /// 開いたもの（まだハンドルにしていないディレクトリと名前）と同じディレクトリ・同じファイルの名前か
    fn same_as(&self, target: &Target) -> bool {
        self.dir.same_dir(&target.dir) && self.file == target.file
    }

    /// 開いたディレクトリの fd の複製（ディスクの監視が中身をこのディレクトリから付ける。監視と配信が同じディレクトリを
    /// 見る。B-621 の 2 回目）
    #[cfg(all(
        feature = "cache",
        any(
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "macos"
        )
    ))]
    pub(crate) fn dup_dir_fd(&self) -> io::Result<std::os::fd::OwnedFd> {
        self.dir.dup_fd()
    }

    /// ルートの下の `rel` を開く（ブロックし得る。offload の中で呼ぶ）
    pub(crate) fn open_file(&self, rel: &str) -> io::Result<(std::fs::File, std::fs::Metadata)> {
        self.dir.open_file(rel)
    }

    /// ワーカーの上でブロックせずに開く（Linux。カーネルのキャッシュで済まなければ `None`）
    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn open_cached(
        &self,
        rel: &str,
    ) -> Option<io::Result<(std::fs::File, super::resolve::CachedStat)>> {
        self.dir.open_cached(rel)
    }

    /// テスト用: ディレクトリ `path` のハンドル
    #[cfg(test)]
    pub(crate) fn open_dir_for_test(path: &Path) -> Arc<StaticRoot> {
        Arc::new(StaticRoot::new(
            RootDir::open(path).expect("open the test root"),
            None,
        ))
    }
}

impl Drop for StaticRoot {
    fn drop(&mut self) {
        // fd は `dir` が閉じる。id は掃除の列へ積むだけ（ワーカーの上で落ちることがある: ロック・掃除をしない）
        DEAD.push(self.id);
    }
}

/// `StaticRoot::logged_real_path` の表示（`{:?}` で出す。分かるときはパスの `Debug` のまま）
struct LoggedRealPath<'a>(&'a Path);

impl std::fmt::Debug for LoggedRealPath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.as_os_str().is_empty() {
            f.write_str("<real path unknown: a directory on the way cannot be read>")
        } else {
            std::fmt::Debug::fmt(self.0, f)
        }
    }
}

impl std::fmt::Debug for StaticRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticRoot")
            .field("id", &self.id)
            .field("canonical", &self.dir.canonical())
            .field("file", &self.file)
            .finish()
    }
}

// ============================================================================
// 落ちたハンドルの id の列（ロックの無いスタック。積むのはどのスレッドでも、取り出すのは掃除のスレッドだけ）
// ============================================================================

struct DeadNode {
    id: u64,
    next: *mut DeadNode,
}

struct DeadIds {
    head: AtomicPtr<DeadNode>,
}

impl DeadIds {
    /// 積む（CAS。取り出しは全部をまとめて取るだけなので、ABA は起きても害が無い: 比べた値を次に繋ぐ）
    fn push(&self, id: u64) {
        let node = Box::into_raw(Box::new(DeadNode {
            id,
            next: std::ptr::null_mut(),
        }));
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            // SAFETY: node は上で作ったまだ公開していないノード
            unsafe { (*node).next = head };
            match self
                .head
                .compare_exchange_weak(head, node, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(h) => head = h,
            }
        }
    }

    /// 積まれた id を全部取り出す
    fn take_all(&self) -> Vec<u64> {
        let mut p = self.head.swap(std::ptr::null_mut(), Ordering::Acquire);
        let mut ids = Vec::new();
        while !p.is_null() {
            // SAFETY: p は push が Box::into_raw で作り、swap でこのスレッドだけが持つようになったノード
            let node = unsafe { Box::from_raw(p) };
            ids.push(node.id);
            p = node.next;
        }
        ids
    }
}

static DEAD: DeadIds = DeadIds {
    head: AtomicPtr::new(std::ptr::null_mut()),
};

/// キャッシュのキー `k`（先頭 8 バイトがルートの id）が `sorted_ids`（昇順・重複なし）のどれかのものか（二分探索。
/// 掃除はシャードを書き込みで握ったままエントリごとに呼ぶので、id の数に比例させない。B-621 の 2 回目）
#[inline]
pub fn key_has_id(k: &[u8], sorted_ids: &[u64]) -> bool {
    match k.get(..8) {
        Some(b) => <[u8; 8]>::try_from(b)
            .is_ok_and(|b| sorted_ids.binary_search(&u64::from_le_bytes(b)).is_ok()),
        None => false,
    }
}

/// `ids` のエントリを静的配信の全部のキャッシュから除く（設定のリロード・監視のスレッドだけ。ワーカーで呼ばない）
fn sweep_ids(mut ids: Vec<u64>) {
    ids.sort_unstable();
    ids.dedup();
    #[cfg(feature = "cache")]
    if !ids.is_empty() {
        super::file_cache::sweep_ids(&ids);
        super::content_cache::sweep_ids(&ids);
        super::compressed::sweep_ids(&ids);
        super::precompressed::sweep_ids(&ids);
    }
    // `cache` の無いビルドにはキャッシュが無い
    #[cfg(not(feature = "cache"))]
    let _ = ids;
}

// ============================================================================
// スロット
// ============================================================================

/// ルートがディレクトリか 1 つのファイルか（設定の読み込みで決める）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootKind {
    Dir,
    File,
}

/// 監視の付け替えの結果（[`RootSlot::follow`]）
pub enum Follow {
    /// 今のパスも同じディレクトリを指す
    Unchanged,
    /// 新しいハンドルを置いた
    Switched,
    /// 開けない（前のハンドルのまま）
    Failed(io::Error),
}

/// 設定のルートの `path` ごとのスロット（最新のハンドルと版）
pub struct RootSlot {
    configured: Box<Path>,
    kind: RootKind,
    /// 新しいハンドルを置くたびに 1 進む
    version: AtomicU64,
    latest: ArcSwapOption<StaticRoot>,
    /// 置く側を順に（監視のスレッド・遅れて開く offload。コールドパス）
    publish: Mutex<()>,
    /// 遅れて開けたことを 1 回だけ知らせる
    opened_logged: AtomicBool,
}

impl std::fmt::Debug for RootSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootSlot")
            .field("configured", &self.configured)
            .field("kind", &self.kind)
            .field("version", &self.version.load(Ordering::Relaxed))
            .finish()
    }
}

/// 開いたルートのディレクトリと、1 つのファイルのルートのファイルの名前（まだハンドルにしていない。id を持たない）
struct Target {
    dir: RootDir,
    file: Option<Box<str>>,
}

impl Target {
    /// ハンドルにする（新しい id を取る。置くときだけ）
    fn into_root(self) -> StaticRoot {
        StaticRoot::new(self.dir, self.file)
    }
}

/// 1 つのファイルのルート `path` のディレクトリ（`path` の親。字句のまま）と名前（`path` の最後の段のまま）。どちらも
/// 解決しない（B-621 の 2 回目）
pub(crate) fn file_root_parts(configured: &Path) -> io::Result<(PathBuf, Box<str>)> {
    let name = configured
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the file name of a static root is missing or not UTF-8",
            )
        })?;
    let parent = match configured.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((parent, name.into()))
}

/// `path` がディレクトリ `dir`（設定に書いた形・[`file_root_parts`] の形）の下にあれば、その下の部分（字句だけで比べる。
/// syscall を出さない）。[`file_root_parts`] は裸の名前（`robots.txt`）のディレクトリを `.` にするので、`.` の下には `./` の
/// 付かない相対パスも入れる（`..` で始まるものは入れない）。FreeBSD の capability mode の中のリロードが、起動のときに登録した
/// ルートの下にあるかを見るのに使う（B-621 の 3 回目。以前は `Path::starts_with` だけで、裸の名前の 1 つのファイルの
/// ルートを含むリロードを「登録していない」と断った）
#[cfg(any(target_os = "freebsd", test))]
pub(crate) fn path_below<'a>(path: &'a Path, dir: &Path) -> Option<&'a Path> {
    if let Ok(rest) = path.strip_prefix(dir) {
        return Some(rest);
    }
    let bare_relative = matches!(
        path.components().next(),
        Some(std::path::Component::Normal(_))
    );
    (dir == Path::new(".") && bare_relative).then_some(path)
}

/// ディレクトリ `dir` の名前の段の数（`.`・`/` は数えない）。[`most_specific_root`] が深いルートを選ぶのに使う
/// （`.` は 0 で、裸の名前の 1 つのファイルのルートが登録した `.` は最後の手段になる。B-621 の 4 回目）
#[cfg(any(target_os = "freebsd", test))]
pub(crate) fn root_specificity(dir: &Path) -> usize {
    dir.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count()
}

/// `roots` のうち `path` を含む（[`path_below`]）最も深いもの（名前の段の数。[`root_specificity`]。同じなら先のもの）
/// と、その下の部分。FreeBSD の capability mode の中のリロードが、起動のときに登録したルートのどれの下に開くかを
/// 選ぶ（B-621 の 4 回目: 並びの順・`components()` の数〈`.` も 1 つと数える〉で選んだので、`path = "robots.txt"`
/// の 1 つのファイルのルートが登録した `.` が、後に書いたディレクトリのルート `www` の下も取り、`www` が作業
/// ディレクトリの外へのリンクのとき、変えていない設定のリロードがルートの外として断られた）
#[cfg(any(target_os = "freebsd", test))]
pub(crate) fn most_specific_root<'a, 'r, R>(
    path: &'a Path,
    roots: &'r [R],
    dir_of: impl Fn(&R) -> &Path,
) -> Option<(&'a Path, &'r R)> {
    let mut best: Option<(usize, &'a Path, &'r R)> = None;
    for root in roots {
        let dir = dir_of(root);
        let Some(rest) = path_below(path, dir) else {
            continue;
        };
        let depth = root_specificity(dir);
        if let Some((d, _, _)) = best {
            if d >= depth {
                continue;
            }
        }
        best = Some((depth, rest, root));
    }
    best.map(|(_, rest, root)| (rest, root))
}

/// 1 つのファイルのルート `configured` のディレクトリ（[`file_root_parts`]）がファイルシステムの根 `/` か（B-621 の
/// 3 回目。R3-B）。親を解決してから比べる: `/robots.txt`・`/./robots.txt`・`/` へのリンクの下の名前・作業ディレクトリが
/// `/` のときの裸の名前は、どれも根。解決できない（無い）ときは字句で比べる。設定の読み込み・起動のとき（サンドボックスの
/// 前）だけ呼ぶ
// 理由付き allow: 設定の読み込み・起動のときだけ（データプレーンの外）
#[allow(clippy::disallowed_methods)]
pub(crate) fn file_root_dir_is_filesystem_root(configured: &Path) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let dir = match file_root_parts(configured) {
        Ok((dir, _)) => dir,
        Err(_) => match configured.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        },
    };
    match std::fs::canonicalize(&dir) {
        Ok(c) => c == Path::new("/"),
        Err(_) => {
            dir.has_root()
                && dir.components().all(|c| {
                    matches!(
                        c,
                        std::path::Component::RootDir | std::path::Component::CurDir
                    )
                })
        }
    }
}

/// ルートのディレクトリを開く（ディレクトリのルートはそのディレクトリ、1 つのファイルのルートは `path` の親と、設定に
/// 書いた名前）。1 つのファイルのルートのファイルの名前はここで解決しない（要求が開くときだけ。B-621 の 2 回目）
fn open_target(configured: &Path, kind: RootKind) -> io::Result<Target> {
    match kind {
        RootKind::Dir => Ok(Target {
            dir: RootDir::open(configured)?,
            file: None,
        }),
        RootKind::File => {
            let (parent, name) = file_root_parts(configured)?;
            Ok(Target {
                dir: RootDir::open(&parent)?,
                file: Some(name),
            })
        }
    }
}

impl RootSlot {
    fn new(configured: &Path, kind: RootKind, first: Option<StaticRoot>) -> Arc<Self> {
        Arc::new(Self {
            configured: configured.into(),
            kind,
            version: AtomicU64::new(0),
            latest: ArcSwapOption::new(first.map(Arc::new)),
            publish: Mutex::new(()),
            opened_logged: AtomicBool::new(false),
        })
    }

    /// 開かずに作る（`veil -t`・テスト）
    pub(crate) fn unopened(configured: &Path, kind: RootKind) -> Arc<Self> {
        Self::new(configured, kind, None)
    }

    /// テスト用: 開いたハンドルを置いたスロット
    #[cfg(test)]
    pub(crate) fn opened_for_test(configured: &Path, kind: RootKind) -> Arc<Self> {
        Self::new(
            configured,
            kind,
            Some(open_target(configured, kind).expect("open").into_root()),
        )
    }

    /// 設定に書いたパス
    pub fn configured(&self) -> &Path {
        &self.configured
    }

    pub fn kind(&self) -> RootKind {
        self.kind
    }

    /// 最新のハンドル（参照カウントの加算 1 回）
    pub fn latest(&self) -> Option<Arc<StaticRoot>> {
        self.latest.load_full()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publish.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 新しいハンドルを置いて版を進める（`publish` を握って呼ぶ）。前のハンドルを返す
    fn publish_locked(&self, new: Arc<StaticRoot>) -> Option<Arc<StaticRoot>> {
        let old = self.latest.swap(Some(new));
        // 読む側は版を読んでからハンドルを読む（版が新しければハンドルも新しい）
        self.version.fetch_add(1, Ordering::Release);
        if let Some(old) = &old {
            old.retire();
        }
        old
    }

    /// まだ開いていないルートを開く（要求の offload の中。開けなければ `None` で、要求は 404）。ほかの要求・監視が先に
    /// 開いていればそれを返す
    pub(crate) fn open_lazily(&self) -> Option<Arc<StaticRoot>> {
        let _serial = self.lock();
        if let Some(cur) = self.latest.load_full() {
            return Some(cur);
        }
        match open_target(&self.configured, self.kind) {
            Ok(target) => {
                let root = Arc::new(target.into_root());
                self.publish_locked(Arc::clone(&root));
                if !self.opened_logged.swap(true, Ordering::Relaxed) {
                    ftlog::info!(
                        "static files: opened static root {:?} ({:?})",
                        self.configured,
                        root.logged_real_path()
                    );
                }
                Some(root)
            }
            Err(e) => {
                ftlog::debug!(
                    "static files: static root {:?} cannot be opened yet: {}",
                    self.configured,
                    e
                );
                None
            }
        }
    }

    /// パスの指す先が変わったかもしれないとき（ディスクの監視のスレッド。B-546・B-583）: 開き直し、別のディレクトリを
    /// 指していれば新しいハンドルを置いて、前のハンドルの id のエントリをキャッシュから除く。同じディレクトリなら開いた
    /// ものを閉じるだけ（id を取らない・掃除の列へ積まない。B-621 の 2 回目）
    pub fn follow(&self) -> Follow {
        let _serial = self.lock();
        let target = match open_target(&self.configured, self.kind) {
            Ok(t) => t,
            Err(e) => return Follow::Failed(e),
        };
        if self
            .latest
            .load()
            .as_deref()
            .is_some_and(|cur| cur.same_as(&target))
        {
            return Follow::Unchanged;
        }
        let fresh = Arc::new(target.into_root());
        let old = self.publish_locked(Arc::clone(&fresh));
        ftlog::info!(
            "static files: static root {:?} now refers to {:?}; new requests are served from there",
            self.configured,
            fresh.logged_real_path()
        );
        let mut ids = DEAD.take_all();
        if let Some(old) = old {
            ids.push(old.id);
        }
        sweep_ids(ids);
        Follow::Switched
    }
}

// ============================================================================
// 束縛
// ============================================================================

/// `Backend::SendFile` が持つルート（スロットと、ワーカーの表の値なら表を作ったときのハンドルと版）
#[derive(Clone)]
pub struct RootBinding {
    slot: Arc<RootSlot>,
    /// ワーカーの表の値（[`Self::pin`]）: 作ったときのスロットの版とハンドル（開いていなければ `None`）
    pinned: Option<(u64, Option<Arc<StaticRoot>>)>,
}

impl std::fmt::Debug for RootBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootBinding")
            .field("slot", &self.slot)
            .field("pinned", &self.pinned.as_ref().map(|(v, _)| *v))
            .finish()
    }
}

/// 要求が使うハンドル（ワーカーの表から借りたもの・ワーカーごとの写しから借りたもの・最新を読んだもの）
pub enum RootRef<'a> {
    Pinned(&'a Arc<StaticRoot>),
    /// 表の外の束縛（トラフィック制御が要求ごとに選ぶ `Backend`）: ワーカーごとの写し（`LOCAL_PINS`。`Rc` の複製は
    /// このスレッドの中だけの書き込み）
    Local(Rc<Arc<StaticRoot>>),
    Loaded(Arc<StaticRoot>),
}

impl std::ops::Deref for RootRef<'_> {
    type Target = Arc<StaticRoot>;
    #[inline]
    fn deref(&self) -> &Arc<StaticRoot> {
        match self {
            RootRef::Pinned(r) => r,
            RootRef::Local(r) => r,
            RootRef::Loaded(r) => r,
        }
    }
}

/// 表の外の束縛のハンドルのワーカーごとの写し（B-621 の 2 回目）
// 理由付き allow: `Rc<Arc<_>>` は意図したもの（要求が複製するのはこのスレッドの中だけの `Rc`。`Arc` の複製は全ワーカー共有の
// 参照カウントへの原子的な書き込みになる）
#[allow(clippy::redundant_allocation)]
struct LocalPin {
    /// どのスロットか（`Weak` が割り当てを残すので、落ちたスロットの番地に別のスロットが作られて取り違えることは無い）
    slot: Weak<RootSlot>,
    /// 写したときのスロットの版
    version: u64,
    root: Option<Rc<Arc<StaticRoot>>>,
}

thread_local! {
    /// 表の外の束縛（トラフィック制御が要求ごとに選ぶ `Backend`。ルートの数だけ）のハンドルの、このワーカーの写し。
    /// 要求はここから借りる（以前は要求ごとに最新のハンドルの `Arc` を全ワーカー共有の参照カウントで増減した。arc_swap の
    /// Guard は `.await` をまたいで持てないので使わない: B-501）。
    ///
    /// 置き換えられた写しを手放すとき（B-621 の 3 回目。見直しの handles-caches-hotpath-1）: スロットに新しいハンドルが
    /// 置かれても（監視の付け替え・リロード）、写しはすぐには落ちない。手放すのは、(1) このワーカーがそのスロットを次に
    /// 引いたとき（版の違いで外れ、`RootBinding::current_local_miss` が同じスロットの前の写しを捨てて新しいものを写す）と、
    /// (2) このワーカーの次のアイドル点（`upstream::release_stale_worker_routes` → `release_local_pins`。版の古い写しと
    /// 落ちたスロットの写しを捨てる）。なので休まず働き続けるワーカーは、そのスロットを引かない間、置き換えられた
    /// ディレクトリの fd を**スロットごとに 1 つまで**開いたままにする（2 つ目は (1) が前のものを捨ててから写すので無い）。
    /// ルートを外したリロードの後の落ちたスロットの写しも、(1)（別のスロットを引いて外れたとき）か (2) まで残る。
    /// リロード（ワーカーの表の世代が変わったとき）に捨てても、監視の付け替え（世代は変わらない）の写しは残るので、
    /// 足していない（正確に閉じるには要求の経路に共有の読み取りを足すことになる）
    static LOCAL_PINS: RefCell<Vec<LocalPin>> = const { RefCell::new(Vec::new()) };
}

/// このワーカーの写しのうち、落ちたスロットのもの（`all` なら全部）を手放す（ワーカーのアイドル点・スレッドの終わり。
/// 版の古い写しも手放す: 置き換えた後に要求の来ないワーカーが前のディレクトリを開いたままにしない）
pub(crate) fn release_local_pins(all: bool) {
    let _ = LOCAL_PINS.try_with(|pins| {
        let Ok(mut pins) = pins.try_borrow_mut() else {
            return;
        };
        if all {
            pins.clear();
        } else {
            pins.retain(|p| {
                p.slot
                    .upgrade()
                    .is_some_and(|s| s.version.load(Ordering::Acquire) == p.version)
            });
        }
    });
}

impl RootBinding {
    pub(crate) fn new(slot: Arc<RootSlot>) -> Self {
        Self { slot, pinned: None }
    }

    /// ワーカーのルートの表に置く値にする（今の版とハンドルを持つ。`Backend::for_worker`）
    pub(crate) fn pin(self) -> Self {
        // 版を先に読む（読んだ後に置かれたハンドルを読んでも、次の要求が版の違いで作り直す）
        let v = self.slot.version.load(Ordering::Acquire);
        let root = self.slot.latest.load_full();
        Self {
            slot: self.slot,
            pinned: Some((v, root)),
        }
    }

    pub fn slot(&self) -> &Arc<RootSlot> {
        &self.slot
    }

    /// 要求が使うハンドル。開いていなければ `None`（呼び出し側は [`Self::open_closed`] で開く）
    #[inline]
    pub fn current(&self) -> Option<RootRef<'_>> {
        match &self.pinned {
            Some((v, root)) if self.slot.version.load(Ordering::Acquire) == *v => {
                root.as_ref().map(RootRef::Pinned)
            }
            Some(_) => self.current_after_switch(),
            None => self.current_local(),
        }
    }

    /// 表の外の束縛: このワーカーの写しから借りる（版を 1 回読み、スレッドローカルの表を照合する。共有の書き込みは無い）
    #[inline]
    fn current_local(&self) -> Option<RootRef<'_>> {
        let v = self.slot.version.load(Ordering::Acquire);
        let want = Arc::as_ptr(&self.slot);
        let hit = LOCAL_PINS.try_with(|pins| {
            let pins = pins.try_borrow().ok()?;
            pins.iter()
                .find(|p| p.version == v && std::ptr::eq(p.slot.as_ptr(), want))
                .map(|p| p.root.clone())
        });
        match hit {
            Ok(Some(root)) => root.map(RootRef::Local),
            _ => self.current_local_miss(v),
        }
    }

    /// このワーカーで初めて引いた・版が変わった: 最新のハンドルを写す（同じスロットの前の写しと、落ちたスロットの写しは
    /// 捨てる）。スレッドローカルの表を使えない（スレッドの終わり）ときは最新を読むだけ
    #[cold]
    #[inline(never)]
    fn current_local_miss(&self, v: u64) -> Option<RootRef<'_>> {
        // 版を先に読んだので、読んだハンドルは版と同じかそれより新しい（新しければ次の要求が版の違いで写し直す）
        let root = self.slot.latest.load_full();
        let local = root.map(Rc::new);
        let want = Arc::as_ptr(&self.slot);
        let _ = LOCAL_PINS.try_with(|pins| {
            let Ok(mut pins) = pins.try_borrow_mut() else {
                return;
            };
            pins.retain(|p| p.slot.strong_count() > 0 && !std::ptr::eq(p.slot.as_ptr(), want));
            pins.push(LocalPin {
                slot: Arc::downgrade(&self.slot),
                version: v,
                root: local.clone(),
            });
        });
        local.map(RootRef::Local)
    }

    /// 表を作った後にスロットに新しいハンドルが置かれた: 最新を読み、このワーカーの表からこのスロットのルートの値を外す
    /// （次の要求が新しいハンドルで作り直す）
    #[cold]
    #[inline(never)]
    fn current_after_switch(&self) -> Option<RootRef<'_>> {
        crate::upstream::forget_worker_routes_with_slot(&self.slot);
        self.slot.latest.load_full().map(RootRef::Loaded)
    }

    /// まだ開いていないルートを開く（offload。設定の読み込みで開けなかったルート・後から現れたルート）。開けなければ `None`
    pub async fn open_closed(&self) -> Option<RootRef<'_>> {
        let slot = Arc::clone(&self.slot);
        // ルートのディレクトリを開く同期の syscall を offload の中で行う（ワーカーを塞がない）
        crate::runtime::offload::offload(move || slot.open_lazily())
            .await
            .map(RootRef::Loaded)
    }
}

// ============================================================================
// ルートの下の名前（キャッシュのキー・offload へ渡す値）
// ============================================================================

/// 要求が開くもの: ルートのハンドルとその下の名前（`/` で区切った相対の名前。空はルートそのもの）。
///
/// F-361: 静的配信のキャッシュのワーカーの索引を引くハッシュ（[`super::KeyHash`]）も運ぶ。要求は [`At::hashed`] で
/// 1 回だけ求め、同じ要求の 4 つのキャッシュ（圧縮結果・事前圧縮の兄弟はそれに混ぜた値）で使い回す
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub root: &'a Arc<StaticRoot>,
    pub rel: &'a str,
    /// 鍵のハッシュ（0 はまだ求めていない）
    #[cfg(feature = "cache")]
    pub(crate) h: super::KeyHash,
}

/// キーをスタックに組み立てる大きさ（id 8 バイト + 名前。超えたらヒープ）。名前はワーカーの上で開ける長さ
/// （`resolve` がスタックに置ける 1024 バイト未満）まで確保しない（B-621 の 2 回目: 以前は 248 バイトを超える名前で
/// 引くたびに確保した）
const KEY_STACK: usize = 8 + 1024;

impl<'a> At<'a> {
    #[inline]
    pub fn new(root: &'a Arc<StaticRoot>, rel: &'a str) -> Self {
        Self {
            root,
            rel,
            #[cfg(feature = "cache")]
            h: super::KeyHash(0),
        }
    }

    /// ハッシュを決めた値（事前圧縮の兄弟は元のファイルのハッシュに混ぜた値。F-361）
    #[cfg(feature = "cache")]
    #[inline]
    pub(crate) fn with_hash(root: &'a Arc<StaticRoot>, rel: &'a str, h: super::KeyHash) -> Self {
        Self { root, rel, h }
    }

    /// 鍵のハッシュを求めた値（要求ごとに 1 回。静的配信のキャッシュの索引を持たないスレッド・`cache` の無いビルドでは
    /// 何もしない。F-361）
    #[inline]
    pub fn hashed(self) -> Self {
        #[cfg(feature = "cache")]
        {
            Self {
                h: super::local::hash(self),
                ..self
            }
        }
        #[cfg(not(feature = "cache"))]
        {
            self
        }
    }

    /// 鍵のハッシュ（求めていなければここで求める）
    #[cfg(feature = "cache")]
    #[inline]
    pub(crate) fn key_hash(&self) -> super::KeyHash {
        if self.h.0 != 0 {
            self.h
        } else {
            super::local::hash(*self)
        }
    }

    /// 共有の表のキー（id の 8 バイト ‖ 名前）がこの名前のものか（索引のハッシュが同じ別の名前を引かない。F-361）
    #[cfg(feature = "cache")]
    #[inline]
    pub(crate) fn matches(&self, key: &[u8]) -> bool {
        let rel = self.rel.as_bytes();
        key.len() == 8 + rel.len() && key[..8] == self.root.id.to_le_bytes() && key[8..] == *rel
    }

    /// キャッシュのキー（id の 8 バイト ‖ 名前）をスタックに組み立てて `f` に渡す（名前が長ければヒープ）。領域は 0 で
    /// 埋めない（引くたびに書くのはキーの長さだけ。B-621 の 2 回目）
    #[inline]
    pub fn with_key<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let id = self.root.id.to_le_bytes();
        let rel = self.rel.as_bytes();
        let len = 8 + rel.len();
        if len <= KEY_STACK {
            let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); KEY_STACK];
            let p = buf.as_mut_ptr().cast::<u8>();
            // SAFETY: len <= KEY_STACK なので buf[..len] は buf の中。その範囲だけを id と名前で書いてから、その範囲
            // だけを読む
            let key = unsafe {
                std::ptr::copy_nonoverlapping(id.as_ptr(), p, 8);
                std::ptr::copy_nonoverlapping(rel.as_ptr(), p.add(8), rel.len());
                std::slice::from_raw_parts(p, len)
            };
            f(key)
        } else {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(&id);
            v.extend_from_slice(rel);
            f(&v)
        }
    }

    /// 入れるときのキー（確保する。ミスの経路だけ）
    pub fn key(&self) -> Box<[u8]> {
        let mut v = Vec::with_capacity(8 + self.rel.len());
        v.extend_from_slice(&self.root.id.to_le_bytes());
        v.extend_from_slice(self.rel.as_bytes());
        v.into_boxed_slice()
    }

    /// 共有の表に入れるキー（エントリと表が 1 つの確保を分け合う。ミスの経路だけ。F-361）
    #[cfg(feature = "cache")]
    pub(crate) fn shared_key(&self) -> Arc<[u8]> {
        self.with_key(|k| Arc::from(k))
    }

    /// offload へ渡す値（ハンドルの参照カウントの加算 1 回と名前の確保 1 回）
    pub(crate) fn owned(&self) -> (Arc<StaticRoot>, Box<str>) {
        (Arc::clone(self.root), self.rel.into())
    }
}

// ============================================================================
// 設定の読み込みの登録簿
// ============================================================================

struct Registered {
    configured: Box<Path>,
    kind: RootKind,
    slot: Weak<RootSlot>,
    /// 最後にこのスロットを使った読み込み（[`begin_load`] の番号）
    load: u64,
}

/// 生きているスロット（設定を読み直すときに使い続ける）
struct Registry {
    entries: Vec<Registered>,
}

impl Registry {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// [`slot_for_load`] の本体
    fn slot_for_load(&mut self, load: u64, configured: &Path, kind: RootKind) -> Arc<RootSlot> {
        self.entries.retain(|r| r.slot.strong_count() > 0);
        // この読み込みで確かめ済み
        if let Some(slot) = self
            .entries
            .iter()
            .filter(|r| r.load == load && r.kind == kind && *r.configured == *configured)
            .find_map(|r| r.slot.upgrade())
        {
            return slot;
        }
        let fresh = open_target(configured, kind);
        // 前の設定のスロットが別のディレクトリを指している（リンクを付け替えてリロードした）。前の設定のスロットを使い
        // 続けるのはディレクトリのルートだけ。1 つのファイルのルートは読み込みのたびに新しいハンドルにする（ファイルの名前は
        // 要求のときにだけ解決するので、名前のリンクを付け替えてリロードしたら、前のハンドルの id で入れたエントリ〈前の先の
        // fd・本体〉を使わせない。捨てるのはそのファイルの分だけ。B-621 の 2 回目）
        let mut moved = false;
        if let (Ok(fresh), RootKind::Dir) = (&fresh, kind) {
            for r in self.entries.iter_mut() {
                if r.kind != kind || *r.configured != *configured {
                    continue;
                }
                let Some(slot) = r.slot.upgrade() else {
                    continue;
                };
                match slot.latest.load().as_deref() {
                    Some(cur) if cur.same_as(fresh) => {
                        // 開き直したもの（同じディレクトリ）は閉じる（id を取らない）
                        r.load = load;
                        return slot;
                    }
                    Some(_) => moved = true,
                    None => {}
                }
            }
        }
        let slot = match fresh {
            Ok(target) => {
                let root = target.into_root();
                if moved {
                    ftlog::info!(
                        "static files: static root {:?} now refers to {:?}; new requests are served from there",
                        configured,
                        root.logged_real_path()
                    );
                }
                RootSlot::new(configured, kind, Some(root))
            }
            Err(e) => {
                ftlog::warn!(
                    "static files: cannot open static root {:?} ({}); requests to it get 404 until it can be opened",
                    configured,
                    e
                );
                RootSlot::new(configured, kind, None)
            }
        };
        self.entries.push(Registered {
            configured: configured.into(),
            kind,
            slot: Arc::downgrade(&slot),
            load,
        });
        slot
    }

    /// [`after_store`] の本体: 読み込み `load` で使わなかったスロットを外し、そのハンドルを退かせて id を返す
    fn retire_unused(&mut self, load: u64) -> Vec<u64> {
        let mut retired = Vec::new();
        self.entries.retain(|r| {
            let Some(slot) = r.slot.upgrade() else {
                return false;
            };
            if r.load == load {
                return true;
            }
            if let Some(root) = slot.latest.load_full() {
                root.retire();
                retired.push(root.id);
            }
            false
        });
        retired
    }
}

/// 生きているスロットの登録簿（コールドパスだけで握る）
static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());
/// 設定の読み込みの番号（[`begin_load`] が進める。1 回の読み込みの中では同じパスを 1 回だけ確かめる）
static LOAD: AtomicU64 = AtomicU64::new(1);

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// 設定の読み込みを始める（`resolve_routes` の最初。起動・リロード）
pub(crate) fn begin_load() {
    LOAD.fetch_add(1, Ordering::Relaxed);
}

/// 登録簿を空にする（NetBSD の chroot の後の組み立て直し: chroot の前に開いたディレクトリを使い続けない）
#[cfg(any(target_os = "netbsd", test))]
pub(crate) fn forget_registry() {
    registry().entries.clear();
}

/// 設定の読み込みでルート `configured` のスロットを得る（起動・リロード）。
///
/// 同じ読み込みの中で同じパスはいちど確かめたスロットをそのまま返す。前の設定のスロットが今も同じディレクトリを
/// 指していればそれを使い続ける（キャッシュのエントリを捨てない。ディレクトリのルートだけ。1 つのファイルのルートは
/// 読み込みのたびに新しいスロット）。指す先が変わっていれば新しいスロットを作る（前の設定の要求は前のスロットで最後まで
/// 応える）。開けなければ開いていないスロット（要求が開く。開けなければ 404）にして 1 回警告する
pub(crate) fn slot_for_load(configured: &Path, kind: RootKind) -> Arc<RootSlot> {
    let load = LOAD.load(Ordering::Relaxed);
    registry().slot_for_load(load, configured, kind)
}

/// 設定を入れ替えた後（リロード）: この読み込みで使わなかったスロットのハンドルを退かせて、その id と落ちたハンドルの id
/// のエントリをキャッシュから除く（設定のリロードのスレッド）
pub(crate) fn after_store() {
    let load = LOAD.load(Ordering::Relaxed);
    let mut ids = registry().retire_unused(load);
    ids.extend(DEAD.take_all());
    sweep_ids(ids);
}

#[cfg(test)]
// 理由付き allow: テストのフィクスチャ作成（一時ファイル・シンボリックリンク）であり、データプレーンではない
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read as _;
    use tempfile::tempdir;

    fn read(root: &StaticRoot, rel: &str) -> io::Result<String> {
        let (mut f, _) = root.open_file(rel)?;
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    /// B-621 の 7 回目: 実体のパスが分からない（空の）ルートは、ログに `""` でなく決まった言い方で出す
    #[test]
    fn an_unknown_real_path_is_logged_as_a_phrase() {
        assert_eq!(
            format!("{:?}", LoggedRealPath(Path::new(""))),
            "<real path unknown: a directory on the way cannot be read>"
        );
        let tmp = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(tmp.path());
        assert_eq!(
            format!("{:?}", root.logged_real_path()),
            format!("{:?}", root.canonical())
        );
    }

    #[test]
    fn dead_ids_are_taken_once() {
        let d = DeadIds {
            head: AtomicPtr::new(std::ptr::null_mut()),
        };
        d.push(3);
        d.push(5);
        let mut got = d.take_all();
        got.sort_unstable();
        assert_eq!(got, vec![3, 5]);
        assert!(d.take_all().is_empty());
    }

    #[test]
    fn key_has_id_reads_the_prefix() {
        let tmp = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(tmp.path());
        let at = At::new(&root, "a/b.txt");
        let key = at.key();
        at.with_key(|k| assert_eq!(k, &*key));
        assert!(key_has_id(&key, &[root.id()]));
        assert!(!key_has_id(&key, &[root.id() + 1]));
        assert!(!key_has_id(b"short", &[root.id()]));
        // 長い名前（ヒープの経路）も同じキー
        let long = "x".repeat(400);
        let at = At::new(&root, &long);
        let key = at.key();
        at.with_key(|k| assert_eq!(k, &*key));
    }

    /// T6（B-621）: 付け替えの後も、前に取ったハンドルで開くものは前のディレクトリ、最新のハンドルで開くものは新しい
    /// ディレクトリ。前のハンドルは置き換えた後に退く（キャッシュへ入れない）
    #[cfg(unix)]
    #[test]
    fn switch_publishes_a_new_handle_and_old_requests_keep_the_old_one() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("releases/1")).unwrap();
        fs::create_dir_all(base.join("releases/2")).unwrap();
        fs::write(base.join("releases/1/app.txt"), "one").unwrap();
        fs::write(base.join("releases/2/app.txt"), "two").unwrap();
        std::os::unix::fs::symlink("releases/1", base.join("current")).unwrap();
        let slot = RootSlot::opened_for_test(&base.join("current"), RootKind::Dir);
        let pinned = RootBinding::new(Arc::clone(&slot)).pin();
        let held = pinned.current().map(|r| Arc::clone(&r)).unwrap();
        assert_eq!(read(&held, "app.txt").unwrap(), "one");
        assert!(matches!(slot.follow(), Follow::Unchanged));
        // 付け替える
        fs::remove_file(base.join("current")).unwrap();
        std::os::unix::fs::symlink("releases/2", base.join("current")).unwrap();
        assert!(matches!(slot.follow(), Follow::Switched));
        assert_eq!(read(&held, "app.txt").unwrap(), "one", "the old handle");
        assert!(!held.is_current());
        let now = slot.latest().unwrap();
        assert_eq!(read(&now, "app.txt").unwrap(), "two");
        assert!(now.is_current());
        assert_ne!(now.id(), held.id());
        // 表に置いた値は版の違いで最新を読む（表の外の値は常に最新）
        assert_eq!(read(&pinned.current().unwrap(), "app.txt").unwrap(), "two");
        let unpinned = RootBinding::new(Arc::clone(&slot));
        assert_eq!(
            read(&unpinned.current().unwrap(), "app.txt").unwrap(),
            "two"
        );
        // 開けない先へ付け替えても前のハンドルのまま
        fs::remove_file(base.join("current")).unwrap();
        std::os::unix::fs::symlink("releases/missing", base.join("current")).unwrap();
        assert!(matches!(slot.follow(), Follow::Failed(_)));
        assert_eq!(read(&slot.latest().unwrap(), "app.txt").unwrap(), "two");
    }

    /// T4（B-621。C5）: 設定から外したルートのハンドル（処理中の要求が持っている）でも、そのディレクトリの下だけを開く。
    /// 途中のディレクトリ `d` をルートの外へのシンボリックリンク（相対・絶対）に差し替えても `d/passwd` は開かない。名前で
    /// 開き直す経路は無い。
    ///
    /// 以前（取り下げた表の方式）は、外したルートを正規化したパスで名前から開いたので、差し替えた `d` の先を読めた
    #[cfg(unix)]
    #[test]
    fn a_held_handle_of_a_removed_route_never_opens_outside_after_a_swap() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        let uploads = base.join("uploads");
        fs::create_dir_all(uploads.join("d")).unwrap();
        fs::write(uploads.join("d/own.txt"), "own").unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(base.join("outside/passwd"), "secret").unwrap();
        let slot = RootSlot::opened_for_test(&uploads, RootKind::Dir);
        let held = RootBinding::new(Arc::clone(&slot))
            .pin()
            .current()
            .map(|r| Arc::clone(&r))
            .unwrap();
        // 設定から外した（スロットを落とした。要求はハンドルを持ち続ける）
        drop(slot);
        assert_eq!(read(&held, "d/own.txt").unwrap(), "own");
        for target in [Path::new("../outside").to_path_buf(), base.join("outside")] {
            let _ = fs::remove_dir_all(uploads.join("d"));
            let _ = fs::remove_file(uploads.join("d"));
            std::os::unix::fs::symlink(&target, uploads.join("d")).unwrap();
            assert!(
                read(&held, "d/passwd").is_err(),
                "{target:?}: a held handle opened outside its directory"
            );
        }
    }

    /// 開けていないルートは開かずに `None`（ほかのルートを借りない）。後から現れたら要求が開く
    #[test]
    fn unopened_root_opens_lazily() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("later");
        let slot = RootSlot::unopened(&path, RootKind::Dir);
        let binding = RootBinding::new(Arc::clone(&slot)).pin();
        assert!(binding.current().is_none());
        assert!(slot.open_lazily().is_none());
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("a.txt"), "a").unwrap();
        let opened = slot.open_lazily().unwrap();
        assert_eq!(read(&opened, "a.txt").unwrap(), "a");
        // 2 回目は同じハンドル
        assert_eq!(slot.open_lazily().unwrap().id(), opened.id());
    }

    /// B-621 の 3 回目（R3-D。見直しの single-file-containment-5）: 裸の名前（`robots.txt`）の 1 つのファイルのルートは
    /// `.` を登録するので、`.` の下に数える（`./robots.txt` と同じ）。`..` で始まるもの・絶対パスは入れない。ほかの
    /// ディレクトリは名前の単位の前置き
    #[test]
    fn bare_relative_name_is_below_the_current_directory() {
        let p = Path::new;
        assert_eq!(path_below(p("robots.txt"), p(".")), Some(p("robots.txt")));
        assert_eq!(path_below(p("./robots.txt"), p(".")), Some(p("robots.txt")));
        assert_eq!(path_below(p("sub/x.txt"), p(".")), Some(p("sub/x.txt")));
        assert_eq!(path_below(p("."), p(".")), Some(p("")));
        assert_eq!(path_below(p("../robots.txt"), p(".")), None);
        assert_eq!(path_below(p("/srv/robots.txt"), p(".")), None);
        assert_eq!(path_below(p("/srv/www/x"), p("/srv/www")), Some(p("x")));
        assert_eq!(path_below(p("/srv/wwwx/x"), p("/srv/www")), None);
        assert_eq!(path_below(p("robots.txt"), p("/srv/www")), None);
        // `file_root_parts` の形と揃う
        let (dir, _) = file_root_parts(p("robots.txt")).unwrap();
        assert_eq!(dir, p("."));
        assert!(path_below(p("robots.txt"), &dir).is_some());
    }

    /// B-621 の 4 回目（R4-2）: 起動のときに登録したルートは、並びの順に依らず最も深いものを選ぶ。裸の名前の 1 つの
    /// ファイルのルートが登録した `.` は、ほかのどれも含まないときだけ（`path = "robots.txt"` を `path = "www"` の
    /// ディレクトリのルートより先に書いても、`www` の下は `www` の下に開く）
    #[test]
    fn the_most_specific_registered_root_wins_and_dot_is_the_last_resort() {
        let p = Path::new;
        let pick = |path: &str, roots: &[&str]| {
            let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
            most_specific_root(p(path), &roots, |r| r.as_path())
                .map(|(rest, root)| (root.display().to_string(), rest.display().to_string()))
        };
        let got = |root: &str, rest: &str| Some((root.to_string(), rest.to_string()));
        for roots in [[".", "www"], ["www", "."]] {
            assert_eq!(pick("www", &roots), got("www", ""), "{roots:?}");
            assert_eq!(pick("www/sub", &roots), got("www", "sub"), "{roots:?}");
            assert_eq!(
                pick("robots.txt", &roots),
                got(".", "robots.txt"),
                "{roots:?}"
            );
            assert_eq!(pick("wwwx/a", &roots), got(".", "wwwx/a"), "{roots:?}");
            assert_eq!(pick("/srv/www", &roots), None, "{roots:?}");
        }
        for roots in [
            ["/srv", "/srv/www", "/srv/www/assets"],
            ["/srv/www/assets", "/srv", "/srv/www"],
            ["/srv/www", "/srv/www/assets", "/srv"],
        ] {
            assert_eq!(
                pick("/srv/www/assets/a.css", &roots),
                got("/srv/www/assets", "a.css")
            );
            assert_eq!(pick("/srv/www/b", &roots), got("/srv/www", "b"));
            assert_eq!(pick("/srv/c", &roots), got("/srv", "c"));
            assert_eq!(pick("www", &roots), None);
        }
        assert_eq!(root_specificity(p(".")), 0);
        assert_eq!(root_specificity(p("/")), 0);
        assert_eq!(root_specificity(p("./www/.")), 1);
    }

    /// B-621 の 3 回目（R3-B）: 1 つのファイルのルートのディレクトリがファイルシステムの根か（親を解決して比べる）
    #[cfg(unix)]
    #[test]
    fn file_root_directory_in_the_filesystem_root_is_detected() {
        let tmp = tempdir().unwrap();
        let link = tmp.path().join("rootlink");
        std::os::unix::fs::symlink("/", &link).unwrap();
        for path in [
            Path::new("/veil-no-such-file.txt").to_path_buf(),
            Path::new("/./veil-no-such-file.txt").to_path_buf(),
            link.join("veil-no-such-file.txt"),
        ] {
            assert!(file_root_dir_is_filesystem_root(&path), "{path:?}");
        }
        for path in [
            tmp.path().join("robots.txt"),
            tmp.path().join("sub/robots.txt"),
        ] {
            assert!(!file_root_dir_is_filesystem_root(&path), "{path:?}");
        }
    }

    /// B-621 の 2 回目: 1 つのファイルのルートは、ファイルのあるディレクトリ（途中のリンクはたどる）と設定に書いた名前。
    /// 名前は開くときだけ解決する: ディレクトリの中のリンクはたどり、その付け替えは同じハンドルのまま次に開くときに見え、
    /// 外へ出るリンクは開かない。名前の付け替えではハンドルを置き換えない。遅れて開くときも名前を解決しない。
    ///
    /// 以前は `path` を正規化してリンクの先の親と名前を持った（ディレクトリに書ける者がリンクで先を外へ向けられた）
    #[cfg(unix)]
    #[test]
    fn file_root_is_the_directory_and_the_configured_name() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("data")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(base.join("data/robots-v2.txt"), "v2").unwrap();
        fs::write(base.join("data/robots-v3.txt"), "v3").unwrap();
        fs::write(base.join("outside/secret.txt"), "secret").unwrap();
        let name = base.join("data/robots.txt");
        std::os::unix::fs::symlink("robots-v2.txt", &name).unwrap();
        let slot = RootSlot::opened_for_test(&name, RootKind::File);
        let root = slot.latest().unwrap();
        assert_eq!(root.file_name(), Some("robots.txt"));
        assert_eq!(
            root.canonical(),
            fs::canonicalize(base.join("data")).unwrap()
        );
        assert_eq!(read(&root, "robots.txt").unwrap(), "v2");
        // ディレクトリの中の付け替え: 同じハンドルで次に開くときに見える（ハンドルは置き換えない）
        fs::remove_file(&name).unwrap();
        std::os::unix::fs::symlink("robots-v3.txt", &name).unwrap();
        assert!(matches!(slot.follow(), Follow::Unchanged));
        assert_eq!(slot.latest().unwrap().id(), root.id());
        assert_eq!(read(&root, "robots.txt").unwrap(), "v3");
        // 外へ出るリンク（相対・絶対）は開かない
        for target in [
            Path::new("../outside/secret.txt").to_path_buf(),
            base.join("outside/secret.txt"),
        ] {
            fs::remove_file(&name).unwrap();
            std::os::unix::fs::symlink(&target, &name).unwrap();
            assert!(
                read(&root, "robots.txt").is_err(),
                "{target:?}: a single-file route opened a link that leaves its directory"
            );
            assert!(matches!(slot.follow(), Follow::Unchanged));
            // 遅れて開くときも名前を解決しない（開くのはディレクトリ）
            let lazy = RootSlot::unopened(&name, RootKind::File);
            let opened = lazy.open_lazily().unwrap();
            assert_eq!(opened.file_name(), Some("robots.txt"));
            assert!(read(&opened, "robots.txt").is_err());
        }
    }

    /// B-621 の 2 回目: 変わっていない確かめ（監視の通知のたびに来る）はハンドルの id を取らない（以前は開くたびに id を
    /// 取ってハンドルを作り、捨てて掃除の列へ積んだ）
    #[test]
    fn an_unchanged_probe_takes_no_id() {
        let tmp = tempdir().unwrap();
        let slot = RootSlot::opened_for_test(tmp.path(), RootKind::Dir);
        let id = slot.latest().unwrap().id();
        let before = NEXT_ID.load(Ordering::Relaxed);
        for _ in 0..1000 {
            assert!(matches!(slot.follow(), Follow::Unchanged));
        }
        // 並行するほかの試験が取る分は数十まで
        let drawn = NEXT_ID.load(Ordering::Relaxed) - before;
        assert!(drawn < 500, "1000 unchanged probes drew {drawn} handle ids");
        assert_eq!(slot.latest().unwrap().id(), id);
    }

    /// 掃除の id の照合（並べた id の二分探索）
    #[test]
    fn key_has_id_finds_an_id_among_many() {
        let tmp = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(tmp.path());
        let key = At::new(&root, "a.txt").key();
        let mut ids: Vec<u64> = (0..64).map(|i| root.id() + 1 + i).collect();
        ids.push(1);
        assert!(!key_has_id(&key, &{
            let mut v = ids.clone();
            v.sort_unstable();
            v
        }));
        ids.push(root.id());
        ids.sort_unstable();
        assert!(key_has_id(&key, &ids));
    }

    /// 表の外の束縛（トラフィック制御の `Backend`）: このワーカーの写しから借り、付け替えの後は新しいハンドルを写す。
    /// 版の古い写しはアイドル点で手放す
    #[cfg(unix)]
    #[test]
    fn unpinned_bindings_borrow_the_worker_copy() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        for n in ["1", "2"] {
            fs::create_dir_all(base.join(n)).unwrap();
            fs::write(base.join(n).join("a.txt"), n).unwrap();
        }
        let cur = base.join("cur");
        std::os::unix::fs::symlink("1", &cur).unwrap();
        let slot = RootSlot::opened_for_test(&cur, RootKind::Dir);
        let a = RootBinding::new(Arc::clone(&slot));
        let b = RootBinding::new(Arc::clone(&slot));
        let first = a.current().unwrap();
        assert!(matches!(first, RootRef::Local(_)));
        let id = first.id();
        drop(first);
        // 同じスロットの別の束縛も同じ写し
        assert_eq!(b.current().unwrap().id(), id);
        let pins = || LOCAL_PINS.with(|p| p.borrow().len());
        assert_eq!(pins(), 1);
        fs::remove_file(&cur).unwrap();
        std::os::unix::fs::symlink("2", &cur).unwrap();
        assert!(matches!(slot.follow(), Follow::Switched));
        // 要求の来ないワーカーは版の古い写しを手放す（前のディレクトリを開いたままにしない）
        release_local_pins(false);
        assert_eq!(pins(), 0);
        let now = a.current().unwrap();
        assert_ne!(now.id(), id);
        assert_eq!(read(&now, "a.txt").unwrap(), "2");
        drop(now);
        assert_eq!(pins(), 1);
        drop(slot);
        drop(a);
        drop(b);
        release_local_pins(false);
        assert_eq!(pins(), 0);
    }

    /// 登録簿: 同じパスで同じディレクトリなら同じスロット（キャッシュのエントリを使い続ける）。指す先が変わっていれば
    /// 新しいスロット（前のスロットのハンドルはそのまま）。使わなくなったスロットのハンドルはリロードの後に退く
    #[cfg(unix)]
    #[test]
    fn registry_reuses_a_slot_while_the_directory_is_the_same() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("r1")).unwrap();
        fs::create_dir_all(base.join("r2")).unwrap();
        fs::create_dir_all(base.join("other")).unwrap();
        std::os::unix::fs::symlink("r1", base.join("cur")).unwrap();
        let cur = base.join("cur");
        let other = base.join("other");
        let mut reg = Registry::new();
        let a = reg.slot_for_load(1, &cur, RootKind::Dir);
        let b = reg.slot_for_load(1, &other, RootKind::Dir);
        assert!(Arc::ptr_eq(&a, &reg.slot_for_load(1, &cur, RootKind::Dir)));
        let a_root = a.latest().unwrap();
        // 同じ先のまま読み直す
        let a2 = reg.slot_for_load(2, &cur, RootKind::Dir);
        assert!(Arc::ptr_eq(&a, &a2));
        // 付け替えてから読み直す: 新しいスロット
        fs::remove_file(&cur).unwrap();
        std::os::unix::fs::symlink("r2", &cur).unwrap();
        let a3 = reg.slot_for_load(3, &cur, RootKind::Dir);
        assert!(!Arc::ptr_eq(&a, &a3));
        assert!(a_root.is_current());
        // この読み込みで使わなかった（b・a）ハンドルはリロードの後に退く
        let retired = reg.retire_unused(3);
        assert!(retired.contains(&a_root.id()));
        assert!(!a_root.is_current());
        assert!(!b.latest().unwrap().is_current());
        assert!(a3.latest().unwrap().is_current());
        // 開けないパスは開いていないスロット
        let missing = reg.slot_for_load(3, &base.join("missing"), RootKind::Dir);
        assert!(missing.latest().is_none());
    }
}
