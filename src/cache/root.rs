//! 静的配信のルートのハンドル（B-621）
//!
//! File のルート（`[[route]] action = { type = "File", path = ... }`）は、設定の読み込みのときにルートのディレクトリを
//! 開いた **変わらないハンドル**（[`StaticRoot`]: 開いた fd・id・どのディレクトリか）を持つ。要求はそのハンドルの下だけを
//! 開き（`resolve::RootDir`）、静的配信のキャッシュのエントリはハンドルの id で分ける（別のハンドルで開いたエントリを
//! 引かない）。パスでルートを選ぶ表・時間で消す仕組みは無い。
//!
//! - **スロット**（[`RootSlot`]）: 設定のルートの `path` ごとに 1 つ。最新のハンドルと版の番号を持つ。ディスクの監視が
//!   `path` の付け替えを捉えたとき（B-546・B-583）・開けていなかったルートを要求が初めて開いたときに、新しいハンドルを
//!   置いて版を進める（置いたハンドルは変えない。前のハンドルを持つ要求は前のディレクトリで最後まで応える）。
//! - **束縛**（[`RootBinding`]）: `Backend::SendFile` が持つ。ワーカーのルートの表（`upstream::route_match`）に置く値は、
//!   表を作ったときのハンドルと版を持つ（[`RootBinding::pin`]）。要求はハンドルを借り、スロットの版を 1 回読む（原子的な
//!   読み取り 1 回。書き込み・ロック・確保は無い）。版が違えば（付け替えの後の最初の要求）最新のハンドルを取り、この
//!   ワーカーの表からそのルートの値を外す（次の要求が作り直す）。トラフィック制御が要求ごとに作る `Backend` は表に無い
//!   ので、要求ごとに最新のハンドルを読む（ロックの無い読み取り）。
//! - **登録簿**: 設定を読み直すときに、同じ `path` で同じディレクトリを指すスロットを使い続ける（キャッシュのエントリを
//!   捨てない）。指す先が変わっていれば新しいスロットを作る（前の設定の要求は前のスロットで応える）。
//! - **掃除**: ハンドルが落ちるとき（どのワーカーの表・要求・offload も持たなくなったとき）は id を積むだけ（ロックしない。
//!   ワーカーの上で落ちることがある）。キャッシュから id のエントリを除くのは設定のリロードと監視のスレッドだけ。

use std::io;
use std::path::{Path, PathBuf};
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
    /// 1 つのファイルのルート: 開いたディレクトリの中のファイルの名前（設定の読み込みのときに正規化したファイルの名前）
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

    /// 同じディレクトリ（と同じファイルの名前）を指すか
    fn same_target(&self, other: &StaticRoot) -> bool {
        self.dir.same_dir(&other.dir) && self.file == other.file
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

/// キャッシュのキー `k`（先頭 8 バイトがルートの id）が `ids` のどれかのものか
#[inline]
pub fn key_has_id(k: &[u8], ids: &[u64]) -> bool {
    match k.get(..8) {
        Some(b) => <[u8; 8]>::try_from(b).is_ok_and(|b| ids.contains(&u64::from_le_bytes(b))),
        None => false,
    }
}

/// `ids` のエントリを静的配信の全部のキャッシュから除く（設定のリロード・監視のスレッドだけ。ワーカーで呼ばない）
fn sweep_ids(ids: &[u64]) {
    #[cfg(feature = "cache")]
    if !ids.is_empty() {
        super::file_cache::sweep_ids(ids);
        super::content_cache::sweep_ids(ids);
        super::compressed::sweep_ids(ids);
        super::precompressed::sweep_ids(ids);
    }
    // `cache` の無いビルドにはキャッシュが無い
    #[cfg(not(feature = "cache"))]
    let _ = ids;
}

/// 落ちたハンドルの id を掃除する（設定のリロード・監視のスレッド）
pub(crate) fn sweep_dead() {
    sweep_ids(&DEAD.take_all());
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

/// ルートのハンドルを開く（ディレクトリのルートはそのディレクトリ、1 つのファイルのルートは正規化したファイルの親と名前）
// 理由付き allow: 設定の読み込み・監視のスレッド・offload の中だけで呼ぶ（データプレーンのワーカーで呼ばない）
#[allow(clippy::disallowed_methods)]
fn open_root(configured: &Path, kind: RootKind) -> io::Result<StaticRoot> {
    match kind {
        RootKind::Dir => Ok(StaticRoot::new(RootDir::open(configured)?, None)),
        RootKind::File => {
            #[cfg(target_os = "freebsd")]
            let canonical = if crate::security::capsicum::is_capability_mode() {
                // capability mode では正規化できない（設定に書いたファイルの名前のまま。リンクはたどらない）
                configured.to_path_buf()
            } else {
                std::fs::canonicalize(configured)?
            };
            #[cfg(not(target_os = "freebsd"))]
            let canonical = std::fs::canonicalize(configured)?;
            let name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "the file name of a static root is not UTF-8",
                    )
                })?;
            let parent = match canonical.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            };
            Ok(StaticRoot::new(RootDir::open(&parent)?, Some(name.into())))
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
            Some(open_root(configured, kind).expect("open")),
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
        match open_root(&self.configured, self.kind) {
            Ok(root) => {
                let root = Arc::new(root);
                self.publish_locked(Arc::clone(&root));
                if !self.opened_logged.swap(true, Ordering::Relaxed) {
                    ftlog::info!(
                        "static files: opened static root {:?} ({:?})",
                        self.configured,
                        root.canonical()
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
    /// 指していれば新しいハンドルを置いて、前のハンドルの id のエントリをキャッシュから除く
    pub fn follow(&self) -> Follow {
        let _serial = self.lock();
        let fresh = match open_root(&self.configured, self.kind) {
            Ok(r) => r,
            Err(e) => return Follow::Failed(e),
        };
        if self
            .latest
            .load()
            .as_deref()
            .is_some_and(|cur| cur.same_target(&fresh))
        {
            return Follow::Unchanged;
        }
        let fresh = Arc::new(fresh);
        let old = self.publish_locked(Arc::clone(&fresh));
        ftlog::info!(
            "static files: static root {:?} now refers to {:?}; new requests are served from there",
            self.configured,
            fresh.canonical()
        );
        if let Some(old) = old {
            sweep_ids(&[old.id]);
        }
        sweep_dead();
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

/// 要求が使うハンドル（ワーカーの表から借りたもの・最新を読んだもの）
pub enum RootRef<'a> {
    Pinned(&'a Arc<StaticRoot>),
    Loaded(Arc<StaticRoot>),
}

impl std::ops::Deref for RootRef<'_> {
    type Target = Arc<StaticRoot>;
    #[inline]
    fn deref(&self) -> &Arc<StaticRoot> {
        match self {
            RootRef::Pinned(r) => r,
            RootRef::Loaded(r) => r,
        }
    }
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
            None => self.slot.latest.load_full().map(RootRef::Loaded),
        }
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

/// 要求が開くもの: ルートのハンドルとその下の名前（`/` で区切った相対の名前。空はルートそのもの）
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub root: &'a Arc<StaticRoot>,
    pub rel: &'a str,
}

/// キーをスタックに組み立てる大きさ（id 8 バイト + 名前。超えたらヒープ）
const KEY_STACK: usize = 256;

impl<'a> At<'a> {
    #[inline]
    pub fn new(root: &'a Arc<StaticRoot>, rel: &'a str) -> Self {
        Self { root, rel }
    }

    /// キャッシュのキー（id の 8 バイト ‖ 名前）をスタックに組み立てて `f` に渡す（名前が長ければヒープ）
    #[inline]
    pub fn with_key<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let id = self.root.id.to_le_bytes();
        let rel = self.rel.as_bytes();
        let len = 8 + rel.len();
        if len <= KEY_STACK {
            let mut buf = [0u8; KEY_STACK];
            buf[..8].copy_from_slice(&id);
            buf[8..len].copy_from_slice(rel);
            f(&buf[..len])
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

    /// offload へ渡す値（ハンドルの参照カウントの加算 1 回と名前の確保 1 回）
    pub(crate) fn owned(&self) -> (Arc<StaticRoot>, Box<str>) {
        (Arc::clone(self.root), self.rel.into())
    }

    /// 要求の名前から決める MIME タイプ（B-621: シンボリックリンクの先の名前ではなく要求の名前。nginx と同じ）
    pub fn mime(&self) -> Arc<str> {
        crate::static_response::intern_mime(
            mime_guess::from_path(self.rel)
                .first_or_octet_stream()
                .as_ref(),
        )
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
        let fresh = open_root(configured, kind);
        // 前の設定のスロットが別のディレクトリを指している（リンクを付け替えてリロードした）
        let mut moved = false;
        if let Ok(fresh) = &fresh {
            for r in self.entries.iter_mut() {
                if r.kind != kind || *r.configured != *configured {
                    continue;
                }
                let Some(slot) = r.slot.upgrade() else {
                    continue;
                };
                match slot.latest.load().as_deref() {
                    Some(cur) if cur.same_target(fresh) => {
                        // 開き直したもの（同じディレクトリ）は閉じる
                        r.load = load;
                        return slot;
                    }
                    Some(_) => moved = true,
                    None => {}
                }
            }
        }
        let slot = match fresh {
            Ok(root) => {
                if moved {
                    ftlog::info!(
                        "static files: static root {:?} now refers to {:?}; new requests are served from there",
                        configured,
                        root.canonical()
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
/// 同じ読み込みの中で同じパスはいちど確かめたスロットをそのまま返す。前の設定のスロットが今も同じディレクトリ
/// （1 つのファイルのルートは同じディレクトリと名前）を指していればそれを使い続ける（キャッシュのエントリを捨てない）。
/// 指す先が変わっていれば新しいスロットを作る（前の設定の要求は前のスロットで最後まで応える）。開けなければ開いていない
/// スロット（要求が開く。開けなければ 404）にして 1 回警告する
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
    sweep_ids(&ids);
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

    /// 1 つのファイルのルート: 正規化したファイルの親を開き、名前で開く
    #[cfg(unix)]
    #[test]
    fn file_root_is_the_parent_and_the_name() {
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("data")).unwrap();
        fs::write(base.join("data/robots-v2.txt"), "robots").unwrap();
        std::os::unix::fs::symlink("data/robots-v2.txt", base.join("robots.txt")).unwrap();
        let slot = RootSlot::opened_for_test(&base.join("robots.txt"), RootKind::File);
        let root = slot.latest().unwrap();
        assert_eq!(root.file_name(), Some("robots-v2.txt"));
        assert_eq!(read(&root, "robots-v2.txt").unwrap(), "robots");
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
