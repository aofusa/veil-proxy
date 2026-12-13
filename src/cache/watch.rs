//! 静的配信のキャッシュをディスクの変更に追従させる（F-272、`watch = true`）。
//!
//! ## 世代番号
//!
//! 監視しているルート（`[[route]]` の File バックエンドの `path`）ごとに `AtomicU64` の世代を持つ。
//! `open_file_cache`・`static_file_cache`・圧縮結果のキャッシュのエントリは、作る前（ファイルを開く前）に読んだ
//! 世代（[`Stamp`]）を持ち、当たったときに `stamp.at == gen.load(Relaxed)` を比べるだけで使えるか決める
//! （ホットパスに増えるのは原子変数の読み取り 1 回だけ。syscall は無い）。通知で変更を知った専用スレッドが
//! そのルートの世代を 1 増やすと、そのルートのエントリは次の要求で作り直される（エントリを個別に探さない）。
//! 開く前に読んだ世代を付けるので、読み込みの途中で差し替えられても古い中身が新しい世代で残ることは無い。
//!
//! 有効期限（`valid_duration_secs`）の確認は今までどおり残す。通知が届かない（監視の上限に当たった・
//! 監視できない OS）ときも、期限までに追従する従来の動きに落ちる。
//!
//! ## 通知
//!
//! - Linux: inotify。ルートの配下のディレクトリを辿って付け、作られたディレクトリにも付ける。ルートの
//!   ディレクトリそのものの差し替え（`mv`・シンボリックリンクの付け替え）は親ディレクトリの監視で捉え、静的配信が
//!   使うルートのスロット（`cache::root`）に新しいハンドルを開いて置いてから付け直す（B-546・B-621）。開けない先
//!   （まだ無い等）は前のディレクトリのまま配信し、先が現れる場所を見てやり直す。通知が溢れた（`IN_Q_OVERFLOW`）ら
//!   ルートのスロットを確かめてから全部の世代を増やす。監視のスレッドは Landlock の中で動く（ルートを開き直すため）。
//! - FreeBSD・OpenBSD・NetBSD・macOS: kqueue の `EVFILT_VNODE`。ルートの配下のディレクトリと通常ファイルを
//!   監視スレッドが開いて付ける（ディレクトリの `NOTE_WRITE` で中身を読み直し、増えたものに付ける）。
//!   ファイルの fd で `rename` を伴わない上書きも捉える。開くのは設定ロード時（サンドボックスに入る前）と、
//!   既に持っているディレクトリの fd からの相対（`openat`）だけなので、capsicum・unveil の下でも動く。ルートそのものの
//!   差し替えでは、ルートのスロットに新しいハンドルを開いて置く（B-621。capability mode では起動時に開いたルートの下
//!   だけ）。
//!   持つ fd の数は `RLIMIT_NOFILE` の 1/4 と、`RLIMIT_NOFILE` から接続の分（`max_concurrent_connections` の
//!   2 倍 + 1024）を引いた数の小さい方までにし、超えたら警告する（B-191: 接続の受理が上限の前に EMFILE で
//!   失敗しないように）。使える数は起動時（と変わったリロード）に info で出す。
//! - Windows: `ReadDirectoryChangesW`（再帰）をルートごとの専用スレッドで待つ。親ディレクトリも見て
//!   ルートの差し替えでルートのスロットに新しいハンドルを置き（B-621）、付け直す。
//! - それ以外の OS: 監視しない（警告して有効期限だけの動きに戻す）。
//!
//! 監視の登録は設定のロード（起動・リロード）のときだけで、データプレーンからは呼ばない。設定から外れた
//! ルートの監視は外さない（プロセスが一度でも設定したルートの数で抑えられる。世代はリロードをまたいで
//! 使い回す）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::root::RootSlot;

/// 監視しているルートの世代（設定ロード時に [`register`] が返し、ルートの設定に持たせる）。
#[derive(Clone, Copy, Debug)]
pub struct WatchGen(&'static AtomicU64);

/// エントリを作る前に読んだ世代。
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    gen: &'static AtomicU64,
    at: u64,
}

impl WatchGen {
    /// 今の世代を読む（ファイルを開く前に呼ぶ）。
    #[inline]
    pub fn stamp(self) -> Stamp {
        Stamp {
            gen: self.0,
            at: self.0.load(Ordering::Acquire),
        }
    }

    fn bump(self) {
        self.0.fetch_add(1, Ordering::Release);
    }

    /// テスト用: 今の世代。
    #[cfg(all(test, target_os = "linux"))]
    fn current(self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// テスト用: 監視に付けない世代（ほかのモジュールの試験が世代を進める）
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        WatchGen(Box::leak(Box::new(AtomicU64::new(0))))
    }

    /// テスト用: 監視が変更を捉えたときと同じく世代を進める
    #[cfg(test)]
    pub(crate) fn bump_for_test(self) {
        self.bump();
    }
}

impl Stamp {
    /// Whether the route's generation is still the one this stamp read (nothing was switched or changed since).
    #[inline]
    pub fn current(self) -> bool {
        self.gen.load(Ordering::Relaxed) == self.at
    }
}

/// `gen` があれば今の世代を読む。
#[inline]
pub fn stamp(gen: Option<WatchGen>) -> Option<Stamp> {
    gen.map(WatchGen::stamp)
}

/// エントリが使えるか（有効期限の確認とは別）。
///
/// - 世代を持つエントリ: 作った後にルートが変わっていなければ使える（どのルートの要求からでも）。
/// - 世代を持たないエントリ: 監視しないルートの要求からだけ使える（監視するルートが当てたら作り直して
///   世代を付ける）。
#[inline]
pub fn fresh(stamp: Option<Stamp>, want: Option<WatchGen>) -> bool {
    match stamp {
        Some(s) => s.current(),
        None => want.is_none(),
    }
}

/// 監視しているルート
struct RootEntry {
    path: PathBuf,
    gen: WatchGen,
    /// 監視を付けられた（`false` は失敗して有効期限だけの動きに戻したルート。次のロードでやり直す）
    active: bool,
    /// このパスのルートのスロット（設定ごと。リロードの間は前の設定のものも残る。落ちたものは捨てる。B-621）
    slots: Vec<Weak<RootSlot>>,
    /// 1 つのファイルのルートか（B-621 の 2 回目: 監視は `path` の親ディレクトリのルートとして付け、中身はその 1 つの名前に
    /// 限る。ファイルの名前の差し替え・付け替えは世代を増やすだけで、開き直さない）
    file: bool,
    /// 監視が中身に付いているディレクトリの装置と inode（付けたときのディレクトリ。1 つのファイルのルートは親）。
    /// リロードがこれと別のディレクトリのハンドルを持ったら付け直す（N6）
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    tree: Option<(u64, u64)>,
    /// N6: 読み込みの登録（[`register`]）が、監視の付いているのと別のディレクトリのハンドル（か、ディレクトリとファイルの
    /// 別の変わった `path`）を見たスロット。付け直すのは設定を入れ替えた後（[`after_reload`]）だけ（読み込みが後の段で
    /// 失敗したら、動いている設定が配信するディレクトリを見続ける。B-621 の 2 回目）
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    moved: Option<Weak<RootSlot>>,
}

impl RootEntry {
    /// 監視を付けるディレクトリ（ディレクトリのルートは `path`、1 つのファイルのルートは `path` の親。字句のまま）
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos",
        windows
    ))]
    fn watch_dir(&self) -> &Path {
        if self.file {
            parent_dir(&self.path)
        } else {
            &self.path
        }
    }

    /// 配信している（最後に登録した生きているスロットの）ハンドル
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    fn live_handle(&self) -> Option<Arc<super::root::StaticRoot>> {
        self.slots
            .iter()
            .rev()
            .filter_map(Weak::upgrade)
            .find_map(|s| s.latest())
    }
}

/// `path` の親ディレクトリ（字句のまま。親の無いパスは `.`）
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
))]
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// ルートのスロットを今のパスで開き直した結果（B-546・B-621）
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
))]
enum Reopen {
    /// どれかのスロットに新しいハンドルを置いた
    Replaced,
    /// 今のパスも同じディレクトリを指す
    Unchanged,
    /// 開けない（前のハンドルのまま）
    Failed(std::io::Error),
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
))]
impl RootEntry {
    /// パスの指す先が変わったかもしれない: このパスの生きているスロットを開き直す（監視のスレッド・設定のリロード）。
    /// スロットが無ければ `None`
    fn follow_slots(&mut self) -> Option<Reopen> {
        self.slots.retain(|w| w.strong_count() > 0);
        let mut out = None;
        use super::root::Follow;
        for slot in self.slots.iter().filter_map(Weak::upgrade) {
            out = match (slot.follow(), out) {
                (_, Some(Reopen::Replaced)) | (Follow::Switched, _) => Some(Reopen::Replaced),
                (Follow::Failed(e), _) => Some(Reopen::Failed(e)),
                (Follow::Unchanged, prev @ Some(Reopen::Failed(_))) => prev,
                (Follow::Unchanged, _) => Some(Reopen::Unchanged),
            };
        }
        out
    }
}

struct State {
    roots: Vec<RootEntry>,
    #[cfg(target_os = "linux")]
    inotify: Option<linux::Inotify>,
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    kq: Option<kq::Kq>,
    /// 起動を待たせている監視スレッド（サンドボックスを掛けた後に [`release_threads`] で起動する。B-192）
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    held_threads: Vec<Box<dyn FnOnce() + Send>>,
    /// 最後に読み込んだ設定の `max_concurrent_connections`（kqueue の fd の予算。B-191）
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    max_connections: usize,
}

static STATE: Mutex<State> = Mutex::new(State {
    roots: Vec::new(),
    #[cfg(target_os = "linux")]
    inotify: None,
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    kq: None,
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    held_threads: Vec::new(),
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    max_connections: 0,
});

/// 監視スレッドの起動をサンドボックスの後まで待たせるか（B-192）
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
static HOLD_THREADS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// B-192: seccomp・Landlock は掛けたスレッドとその後に作ったスレッドにしか効かない（TSYNC を使わない）。
// 起動時の設定のロード（サンドボックスの前）で監視スレッドを作ると、そのスレッドだけ制限の外で動き続けるので、
// 起動の間は作らずに預かり、サンドボックスを掛けた後に作る。通知は fd に溜まるので取りこぼさない。
/// Defers starting the file watch thread until [`release_threads`] (call before loading the configuration at
/// startup, so that the thread is created after the sandbox is applied).
pub fn hold_threads() {
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    HOLD_THREADS.store(true, Ordering::Release);
}

/// Starts the file watch thread deferred by [`hold_threads`] (call after the sandbox is applied). Later
/// configuration loads start it right away.
pub fn release_threads() {
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    {
        let mut st = lock_state();
        HOLD_THREADS.store(false, Ordering::Release);
        for f in st.held_threads.drain(..) {
            if let Err(e) = std::thread::Builder::new()
                .name("veil-fswatch".into())
                .spawn(f)
            {
                ftlog::warn!(
                    "Static file watch could not start ({}); cached files follow disk changes only after valid_duration_secs",
                    e
                );
            }
        }
    }
}

/// 監視スレッドを作る（[`hold_threads`] の間は預かる）
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
fn spawn_watcher(st: &mut State, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    if HOLD_THREADS.load(Ordering::Acquire) {
        st.held_threads.push(Box::new(f));
        return Ok(());
    }
    std::thread::Builder::new()
        .name("veil-fswatch".into())
        .spawn(f)
        .map(drop)
}

fn lock_state() -> std::sync::MutexGuard<'static, State> {
    // 監視スレッドが panic しても登録は続けられるようにする（中身は表と fd だけ）
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// ルート（ディレクトリ、または 1 つのファイル）を監視して世代を返す（設定ロード時に呼ぶ）。
///
/// 監視を付けられなければ警告して `None`（そのルートは有効期限だけで追従する）。同じパスは同じ世代を返す。
///
/// `max_connections` は `[security] max_concurrent_connections`（0 は無制限）。kqueue の OS では、監視が持つ fd の
/// 数をこの分だけ接続に残して決める（B-191）。他の OS では使わない。
///
/// `slot` はこのパスのルートのスロット（B-621）。監視がパスの付け替えを捉えたら、スロットに新しいハンドルを置く。
pub fn register(root: &Path, slot: &Arc<RootSlot>, max_connections: usize) -> Option<WatchGen> {
    let mut st = lock_state();
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    {
        st.max_connections = max_connections;
    }
    #[cfg(not(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    )))]
    let _ = max_connections;
    let file = slot.kind() == super::root::RootKind::File;
    let idx = match st.roots.iter().position(|r| r.path == root) {
        Some(i) => i,
        None => {
            let gen = WatchGen(Box::leak(Box::new(AtomicU64::new(0))));
            st.roots.push(RootEntry {
                path: root.to_path_buf(),
                gen,
                active: false,
                slots: Vec::new(),
                file,
                #[cfg(any(
                    target_os = "linux",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd",
                    target_os = "macos"
                ))]
                tree: None,
                #[cfg(any(
                    target_os = "linux",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd",
                    target_os = "macos"
                ))]
                moved: None,
            });
            st.roots.len() - 1
        }
    };
    let entry = &mut st.roots[idx];
    entry.slots.retain(|w| w.strong_count() > 0);
    if !entry.slots.iter().any(|w| w.as_ptr() == Arc::as_ptr(slot)) {
        entry.slots.push(Arc::downgrade(slot));
    }
    if entry.active {
        // N6: リロードのスロットのハンドルが、監視が中身に付いているのと別のディレクトリを指す（監視が追わなかった付け
        // 替え: 途中の段のディレクトリの差し替え、Linux 以外の途中の段のリンク）か、`path` がディレクトリとファイルの間で
        // 変わった。記録するだけで、付け直すのは設定を入れ替えた後（`after_reload`。B-621 の 2 回目: 以前はここで付け
        // 直したので、後の段で失敗した読み込みが、動いている設定の配信するディレクトリから監視を外した）
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "macos"
        ))]
        if entry.file != file || tree_moved(entry, slot) {
            entry.moved = Some(Arc::downgrade(slot));
        }
        return Some(entry.gen);
    }
    // 付いていない（初めて・前に付けられなかった）: 今のスロットの形で付ける
    entry.file = file;
    match platform_watch(&mut st, idx) {
        Ok(()) => {
            st.roots[idx].active = true;
            // 監視を付ける前に作られたエントリを使わせない
            st.roots[idx].gen.bump();
            Some(st.roots[idx].gen)
        }
        Err(e) => {
            ftlog::warn!(
                "Static file watch for {} is unavailable ({}); cached files follow disk changes only after valid_duration_secs",
                root.display(),
                e
            );
            None
        }
    }
}

/// N6: スロットのハンドル（1 つのファイルのルートはファイルのあるディレクトリ）が、監視が中身に付いているディレクトリと
/// 別のものを指すか。開いていないスロット・付いているディレクトリが分からないときは `false`（開いたときに監視の付け替えの
/// 追跡・次のリロードが確かめる）
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
fn tree_moved(entry: &RootEntry, slot: &RootSlot) -> bool {
    match (entry.tree, slot.latest()) {
        (Some(tree), Some(handle)) => tree != handle.dir_ident(),
        _ => false,
    }
}

/// 監視を付けたディレクトリの装置と inode（パスをたどった先がディレクトリのときだけ。N6。Linux: inotify はパスで付ける）
#[cfg(target_os = "linux")]
// 理由付き allow: 設定の読み込み・監視のスレッドでだけ呼ぶ（データプレーンの外）。
#[allow(clippy::disallowed_methods)]
fn tree_of(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|m| (m.dev(), m.ino()))
}

/// N6: 監視を今のパスの中身へ付け直して世代を増やす（設定のリロード）
#[cfg(target_os = "linux")]
fn platform_reattach(st: &mut State, idx: usize) {
    linux::reattach(st, idx);
}

/// N6: 監視をスロットのハンドルのディレクトリへ付け直して世代を増やす（設定を入れ替えた後）。付けられなければ前の監視の
/// まま（付けてから外す。B-621 の 2 回目: 以前は外してから絶対パスで付け、capability mode では付けられずに監視を失った）
#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
fn platform_reattach(st: &mut State, idx: usize) {
    if let Err(e) = kq::reattach(st, idx) {
        warn_partial(st, idx, &e);
    }
    st.roots[idx].gen.bump();
}

/// 監視の途中（新しいディレクトリ・ファイル・ルートの付け直し）で付けられなかったことを知らせる
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
fn warn_partial(st: &State, root: usize, e: &std::io::Error) {
    if let Some(r) = st.roots.get(root) {
        warn_root(&r.path, e);
    }
}

/// ルートの監視の一部を付けられなかったことを知らせる
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
))]
fn warn_root(path: &Path, e: &std::io::Error) {
    ftlog::warn!(
        "Static file watch for {} could not follow a new directory or file ({}); changes there are picked up after valid_duration_secs",
        path.display(),
        e
    );
}

/// 監視しているルート `path` の指す先が変わったかもしれない: そのルートのスロットを開き直す（B-621。Windows の監視の
/// スレッドから。ほかの OS は状態を握った監視のスレッドが `RootEntry::follow_slots` を呼ぶ）
#[cfg(windows)]
fn follow_path(path: &Path) {
    let mut st = lock_state();
    let Some(r) = st.roots.iter_mut().find(|r| r.path == path) else {
        return;
    };
    if let Some(Reopen::Failed(e)) = r.follow_slots() {
        warn_switch_failed(path, &e);
    }
}

/// ルートの付け替えた先を開けない（前のディレクトリのまま配信を続ける）ことを知らせる
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
))]
fn warn_switch_failed(path: &Path, e: &std::io::Error) {
    ftlog::warn!(
        "Static file watch: {} was switched to a target that cannot be opened as a directory ({}); still serving the previous directory until it can (checked again when the target appears or changes, and on reload)",
        path.display(),
        e
    );
}

/// 全部のルートの世代を増やす（inotify の通知が溢れたとき）。
#[cfg(any(target_os = "linux", test))]
fn bump_all(st: &State) {
    for r in &st.roots {
        r.gen.bump();
    }
}

// B-546・B-621: 設定のリロードが入れ替えた後（`reload_config`）。読み込みが別のディレクトリのハンドルを持ったルートの
// 監視を付け直し（N6。`register` は記録するだけ）、開けなかった先を待っていたルートを確かめ直す。
// キャッシュのエントリはハンドルの id で分かれるので、ルートの先が変わったリロードでも捨てない（新しい先は新しい
// ハンドル・新しい id。前のハンドルの id は `cache::root::after_store` が掃除する）
/// Moves the watch of each route whose reloaded root now refers to another directory, and re-checks watched routes
/// that were waiting for their target to appear (after a configuration is stored, not the data plane).
pub fn after_reload() {
    let mut st = lock_state();
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos"
    ))]
    for idx in 0..st.roots.len() {
        // 記録したスロットが落ちていれば（その読み込みは失敗した）何もしない。生きていれば今の値で確かめ直す
        let Some(slot) = st.roots[idx].moved.take().and_then(|w| w.upgrade()) else {
            continue;
        };
        let file = slot.kind() == super::root::RootKind::File;
        let entry = &st.roots[idx];
        if entry.active && (entry.file != file || tree_moved(entry, &slot)) {
            st.roots[idx].file = file;
            platform_reattach(&mut st, idx);
        }
    }
    platform_after_reload(&mut st);
}

/// B-546: 開けなかった先を待っていたルートは、リロードが開き直していれば監視を付け直す
#[cfg(target_os = "linux")]
fn platform_after_reload(st: &mut State) {
    linux::after_reload(st);
}

#[cfg(not(target_os = "linux"))]
fn platform_after_reload(_st: &mut State) {}

/// 監視のために開く fd の上限を決める `RLIMIT_NOFILE`（ソフト）の割合の分母（kqueue）
#[cfg(any(
    test,
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
const FD_BUDGET_DIVISOR: u64 = 4;
/// 接続 1 本あたりに残す fd（クライアントと上流）
#[cfg(any(
    test,
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
const FDS_PER_CONNECTION: u64 = 2;
/// 接続の他に残す fd（リスナー・ログ・io_uring 以外の内部の fd・上流のプールの余り）
#[cfg(any(
    test,
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
const FD_RESERVE_EXTRA: u64 = 1024;

#[cfg(any(
    test,
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
/// 監視が持ってよい fd の数（B-191）。`nofile` は `RLIMIT_NOFILE` のソフト（無制限は `u64::MAX`）、
/// `max_connections` は `max_concurrent_connections`（0 は無制限で、接続の分を引かない）。
fn fd_budget_for(nofile: Option<u64>, max_connections: usize) -> usize {
    let Some(cur) = nofile else {
        return 256;
    };
    if cur == u64::MAX {
        return 65536;
    }
    let quarter = (cur / FD_BUDGET_DIVISOR).max(16);
    if max_connections == 0 {
        return quarter as usize;
    }
    let reserve = (max_connections as u64)
        .saturating_mul(FDS_PER_CONNECTION)
        .saturating_add(FD_RESERVE_EXTRA);
    quarter.min(cur.saturating_sub(reserve)) as usize
}

#[cfg(target_os = "linux")]
fn platform_watch(st: &mut State, idx: usize) -> std::io::Result<()> {
    linux::watch_root(st, idx)
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
fn platform_watch(st: &mut State, idx: usize) -> std::io::Result<()> {
    kq::watch_root(st, idx)
}

#[cfg(windows)]
fn platform_watch(st: &mut State, idx: usize) -> std::io::Result<()> {
    let r = &st.roots[idx];
    windows::watch_root(&r.path, r.watch_dir(), r.file, r.gen)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos",
    windows
)))]
fn platform_watch(st: &mut State, idx: usize) -> std::io::Result<()> {
    // 1 つのファイルのルートかは監視を付ける OS だけが使う
    let _ = st.roots[idx].file;
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file change notification is not implemented on this platform",
    ))
}

#[cfg(target_os = "linux")]
mod linux {
    //! inotify の監視（専用スレッドがブロッキングの `read` で受ける。io_uring は使わない）。
    use super::{bump_all, lock_state, warn_partial, Reopen, State};
    use std::collections::HashMap;
    use std::ffi::{CString, OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::RawFd;
    use std::path::{Path, PathBuf};

    /// 付ける通知（どの watch も同じマスクにする。同じ inode に付け直すとマスクが置き換わるため、
    /// 複数のルートが同じディレクトリを共有しても取りこぼさない）
    const MASK: u32 = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR;

    /// watch の持ち主
    #[derive(Clone, PartialEq, Eq, Debug)]
    enum Owner {
        /// ルートの配下のディレクトリ（ここでの変更はルートの世代を増やす）
        Dir { root: usize },
        /// 1 つのファイルのルートのファイルのあるディレクトリ（配下は見ない。ここでの変更〈ファイルの差し替え・名前の
        /// リンクの付け替えを含む〉は世代を増やすだけ。ファイルの名前は要求のときにだけ解決する。B-621 の 2 回目）
        FileDir { root: usize },
        /// ルートの親ディレクトリ（`name` の差し替えだけを見て、ルートのスロットを開き直し、監視を付け直す）
        Parent { root: usize, name: OsString },
        /// 付け替えた先を開けなかったルートの、先が現れる場所（ここで名前が増えたら開き直しをやり直す。B-546）
        Pending { root: usize },
        /// ルートの `path` の途中のシンボリックリンクのあるディレクトリ（`name` の差し替えだけを見て、`Parent` と同じく
        /// 開き直す。`/srv/current/public` の `current` と、リンクの先の中のリンク。B-583）
        Link { root: usize, name: OsString },
    }

    impl Owner {
        fn root(&self) -> usize {
            match self {
                Owner::Dir { root }
                | Owner::FileDir { root }
                | Owner::Parent { root, .. }
                | Owner::Pending { root }
                | Owner::Link { root, .. } => *root,
            }
        }
    }

    /// ルートのスロットを開き直すきっかけ（B-546）
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Trigger {
        /// 親ディレクトリでルートの名前が作られた・移されてきた（付け替え）
        Switch,
        /// 開けなかった先が現れる場所で名前が増えた（やり直し）
        Retry,
        /// 通知が溢れた（付け替えを取りこぼしたかもしれない）
        Overflow,
        /// 設定のリロードがスロットを作り直した（開けなかった先を待っていたルートだけ）
        Reload,
    }

    struct Watch {
        path: PathBuf,
        owners: Vec<Owner>,
    }

    pub(super) struct Inotify {
        fd: RawFd,
        watches: HashMap<i32, Watch>,
    }

    impl Inotify {
        /// `path` に付けて `owner` を足し、wd を返す（同じ inode には同じ wd が返る）
        fn add(&mut self, path: &Path, owner: Owner) -> io::Result<i32> {
            let c = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            // SAFETY: fd は inotify_init1 が返した fd、c は NUL 終端の C 文字列
            let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), MASK) };
            if wd < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ENOSPC) {
                    // 監視の上限（ENOSPC は「ディスクが一杯」と読めて紛らわしいので言い換える）
                    return Err(io::Error::other(
                        "inotify watch limit reached; raise fs.inotify.max_user_watches",
                    ));
                }
                return Err(e);
            }
            let w = self.watches.entry(wd).or_insert_with(|| Watch {
                path: path.to_path_buf(),
                owners: Vec::new(),
            });
            if !w.owners.contains(&owner) {
                w.owners.push(owner);
            }
            Ok(wd)
        }

        /// ルートの持つ watch を外す（他のルートも持つ watch は残す）
        fn remove_root(&mut self, root: usize) {
            self.remove_owners(|o| o.root() == root);
        }

        /// `drop` が真を返す持ち主を外し、持ち主の無くなった watch を外す
        fn remove_owners(&mut self, drop: impl Fn(&Owner) -> bool) {
            self.remove_owners_at(|_, o| drop(o));
        }

        /// `drop`（wd と持ち主を受ける）が真を返す持ち主を外し、持ち主の無くなった watch を外す
        fn remove_owners_at(&mut self, drop: impl Fn(i32, &Owner) -> bool) {
            let fd = self.fd;
            self.watches.retain(|wd, w| {
                w.owners.retain(|o| !drop(*wd, o));
                if w.owners.is_empty() {
                    // SAFETY: fd・wd は inotify が返した値（既に外れていても EINVAL が返るだけ）
                    unsafe { libc::inotify_rm_watch(fd, *wd) };
                    false
                } else {
                    true
                }
            });
        }

        /// ルートが開けなかった先を待っているか
        fn has_pending(&self, root: usize) -> bool {
            let want = Owner::Pending { root };
            self.watches.values().any(|w| w.owners.contains(&want))
        }

        /// `dir` とその配下のディレクトリ全部に付ける（シンボリックリンクのディレクトリは辿らない）
        // 理由付き allow: 設定ロード時・監視スレッドでだけ呼ぶ（データプレーンの外）。
        #[allow(clippy::disallowed_methods)]
        fn add_tree(&mut self, dir: &Path, root: usize) -> io::Result<()> {
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                match self.add(&d, Owner::Dir { root }) {
                    Ok(_) => {}
                    // 辿っている間に消えたディレクトリは飛ばす
                    Err(e) if e.raw_os_error() == Some(libc::ENOENT) && d != dir => continue,
                    Err(e) => return Err(e),
                }
                let Ok(rd) = std::fs::read_dir(&d) else {
                    continue;
                };
                for ent in rd.flatten() {
                    if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(ent.path());
                    }
                }
            }
            Ok(())
        }
    }

    fn ensure_inotify(st: &mut State) -> io::Result<&mut Inotify> {
        if st.inotify.is_none() {
            // SAFETY: 引数はフラグだけ。ブロッキングの fd（監視スレッドが read で待つ）
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
            if fd < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EMFILE) {
                    return Err(io::Error::other(
                        "inotify instance limit reached; raise fs.inotify.max_user_instances",
                    ));
                }
                return Err(e);
            }
            if let Err(e) = super::spawn_watcher(st, move || run(fd)) {
                // SAFETY: inotify_init1 が返した fd（誰も持っていない）
                unsafe { libc::close(fd) };
                return Err(e);
            }
            st.inotify = Some(Inotify {
                fd,
                watches: HashMap::new(),
            });
        }
        Ok(st.inotify.as_mut().expect("inotify is initialized above"))
    }

    // 理由付き allow: 設定ロード時に呼ぶ（データプレーンの外）。
    #[allow(clippy::disallowed_methods)]
    pub(super) fn watch_root(st: &mut State, idx: usize) -> io::Result<()> {
        let (dir, file) = {
            let r = &st.roots[idx];
            (r.watch_dir().to_path_buf(), r.file)
        };
        let ino = ensure_inotify(st)?;
        ino.remove_root(idx);
        let res = attach(ino, &dir, file, idx);
        if res.is_err() {
            ino.remove_root(idx);
        } else {
            st.roots[idx].tree = super::tree_of(&dir);
        }
        res
    }

    /// ルートの監視を付ける。`dir` は監視するディレクトリ（ディレクトリのルートは `path`、1 つのファイルのルートは `path`
    /// の親。B-621 の 2 回目: 1 つのファイルのルートは、ファイルのあるディレクトリのルートとして、途中のリンクと
    /// ディレクトリそのものの差し替えを見る。中身はそのディレクトリだけ〈配下は見ない〉）
    // 理由付き allow: 設定ロード時・監視スレッドでだけ呼ぶ（データプレーンの外）。
    #[allow(clippy::disallowed_methods)]
    fn attach(ino: &mut Inotify, dir: &Path, file: bool, idx: usize) -> io::Result<()> {
        let path = dir;
        // B-583: 途中のシンボリックリンクの段（付け替えたら開き直す）。ルートが今たどれなくても、たどれたところまで見る
        sync_links(ino, path, idx);
        let meta = std::fs::metadata(path)?;
        let parent = super::parent_dir(path);
        if meta.is_dir() {
            if file {
                ino.add(path, Owner::FileDir { root: idx })?;
            } else {
                ino.add_tree(path, idx)?;
            }
            // ルートのディレクトリそのものの差し替え（`mv`・シンボリックリンクの付け替え）を捉える。
            // 親を監視できなくても配下の監視は効くので失敗は無視する。
            if let Some(name) = path.file_name() {
                if let Ok(wd) = ino.add(
                    parent,
                    Owner::Parent {
                        root: idx,
                        name: name.to_os_string(),
                    },
                ) {
                    // B-583: 親が途中のシンボリックリンクの先にあると、その付け替えの後は別のディレクトリになる。前の親の
                    // 持ち主を外す（付けてから外すので、同じ親なら同じ wd のまま。間に届いた通知を落とさない。B-546）
                    ino.remove_owners_at(|w, o| {
                        w != wd && matches!(o, Owner::Parent { root, .. } if *root == idx)
                    });
                }
            }
        } else {
            // ディレクトリでない（ディレクトリのルートの `path` がファイルを指すようになった）: 親ディレクトリの変更で増やす
            ino.add(parent, Owner::FileDir { root: idx })?;
        }
        Ok(())
    }

    /// 監視スレッドの本体
    fn run(fd: RawFd) {
        // 起動時はサンドボックスの後に起動のスレッドが作るので Landlock の中にいる。リロードで初めて監視を付けたときは
        // リロードのスレッド（Landlock の外）が作るので、ここで自分に掛ける（このスレッドはルートの dirfd を開き直す。
        // B-546。Landlock が無ければ何もしない）
        crate::security::landlock_restrict_current_thread();
        // inotify_event は 4 バイト境界に置く
        let mut buf = vec![0u64; 8192];
        let cap = buf.len() * 8;
        loop {
            // SAFETY: buf は cap バイトの書き込み可能な領域
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), cap) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                ftlog::warn!(
                    "Static file watch stopped ({}); cached files follow disk changes only after valid_duration_secs",
                    e
                );
                return;
            }
            // SAFETY: read が書いた先頭 n バイト
            let bytes =
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
            let mut st = lock_state();
            for ev in parse(bytes) {
                handle(&mut st, ev);
            }
        }
    }

    /// 読み取った 1 件
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Event<'a> {
        pub(super) wd: i32,
        pub(super) mask: u32,
        pub(super) name: &'a [u8],
    }

    /// read で得た領域を通知の列にする
    pub(super) fn parse(bytes: &[u8]) -> Vec<Event<'_>> {
        let head = std::mem::size_of::<libc::inotify_event>();
        let mut out = Vec::new();
        let mut off = 0;
        while off + head <= bytes.len() {
            // SAFETY: off + head <= len を確かめた。境界を仮定しない読み取り
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(off).cast()) };
            let start = off + head;
            let end = (start + ev.len as usize).min(bytes.len());
            let raw = &bytes[start..end];
            let name = match raw.iter().position(|&b| b == 0) {
                Some(i) => &raw[..i],
                None => raw,
            };
            out.push(Event {
                wd: ev.wd,
                mask: ev.mask,
                name,
            });
            off = end;
        }
        out
    }

    pub(super) fn handle(st: &mut State, ev: Event<'_>) {
        if ev.mask & libc::IN_Q_OVERFLOW != 0 {
            // B-546: 溢れた分にルートの付け替えがあったかもしれない。スロットを持つルートは今のパスと比べて開き直す
            if st.inotify.is_some() {
                for root in 0..st.roots.len() {
                    follow_root(st, root, Trigger::Overflow);
                }
            }
            bump_all(st);
            return;
        }
        let Some(ino) = st.inotify.as_mut() else {
            return;
        };
        let Some(w) = ino.watches.get(&ev.wd) else {
            return;
        };
        let dir = w.path.clone();
        let owners = w.owners.clone();
        if ev.mask & libc::IN_IGNORED != 0 {
            // カーネルが外した（ディレクトリが消えた）
            ino.watches.remove(&ev.wd);
        }
        let name = OsStr::from_bytes(ev.name);
        let created_dir = ev.mask & libc::IN_ISDIR != 0
            && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
            && !ev.name.is_empty();
        // B-193: ルートの中でディレクトリが移った。watch は inode に付いたまま動くが、持っているパスは古いままなので
        // （その下に作ったディレクトリへ付けられず、外へ出たものは残る）、ルートの監視を付け直す
        let moved_dir = ev.mask & libc::IN_ISDIR != 0
            && ev.mask & (libc::IN_MOVED_FROM | libc::IN_MOVED_TO) != 0
            && !ev.name.is_empty();
        for owner in owners {
            match owner {
                Owner::Dir { root } => {
                    if let Some(r) = st.roots.get(root) {
                        r.gen.bump();
                    }
                    if moved_dir {
                        reattach(st, root);
                    } else if created_dir {
                        let ino = st.inotify.as_mut().expect("inotify exists");
                        if let Err(e) = ino.add_tree(&dir.join(name), root) {
                            warn_partial(st, root, &e);
                        }
                    }
                }
                Owner::FileDir { root } => {
                    if let Some(r) = st.roots.get(root) {
                        r.gen.bump();
                    }
                }
                Owner::Parent { root, name: want } => {
                    if name != want.as_os_str() {
                        continue;
                    }
                    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                        // ルートが差し替わった: スロットに新しいハンドルを置いてから新しいディレクトリに付け直し、世代を増やす
                        follow_root(st, root, Trigger::Switch);
                    } else if let Some(r) = st.roots.get(root) {
                        r.gen.bump();
                    }
                }
                Owner::Pending { root } => {
                    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ATTRIB) != 0 {
                        follow_root(st, root, Trigger::Retry);
                    }
                }
                // B-583: 途中のシンボリックリンクが差し替わった（`Parent` の差し替えと同じ）
                Owner::Link { root, name: want } => {
                    if name == want.as_os_str()
                        && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                    {
                        follow_root(st, root, Trigger::Switch);
                    }
                }
            }
        }
    }

    /// ルート `root` の名前が差し替わったかもしれないときに、ルートのスロットに今のパスが指すディレクトリの新しい
    /// ハンドルを置いてから監視を付け直す（B-546・B-621）。
    ///
    /// 新しいハンドルを置いた後の要求は新しいディレクトリだけを開き、前のハンドルを持つ要求は前のディレクトリで最後まで
    /// 応える（キャッシュのエントリはハンドルの id で分かれる）。世代はディレクトリの中の変更のために増やす（置いた直後と、
    /// `reattach` の最後）。
    ///
    /// 開けない（先がまだ無い・ディレクトリでない・Landlock の外）ときは、前のディレクトリのまま配信を続け（世代も
    /// 監視も変えない）、付け替え 1 回につき 1 回だけ警告する。先が現れる場所（`pending_anchor`）を見て、そこで名前が
    /// 増えたら開き直しをやり直す（次の付け替え・リロードでもやり直す）。スロットの無いルートは今までどおり付け直すだけ。
    fn follow_root(st: &mut State, root: usize, trigger: Trigger) {
        // 1 つのファイルのルートは、ファイルのあるディレクトリのルートとして追う（B-621 の 2 回目）
        let Some((path, active)) = st
            .roots
            .get(root)
            .map(|r| (r.watch_dir().to_path_buf(), r.active))
        else {
            return;
        };
        let pending = |o: &Owner| *o == Owner::Pending { root };
        let reopen = st.roots[root].follow_slots();
        let ino = st.inotify.as_mut().expect("inotify exists");
        match reopen {
            Some(Reopen::Failed(e)) => {
                // 警告は付け替え 1 回につき 1 回（待っている間のやり直しでは出さない。リロードは自分で警告する）
                let warn = match trigger {
                    Trigger::Switch => true,
                    Trigger::Overflow => !ino.has_pending(root),
                    Trigger::Retry | Trigger::Reload => false,
                };
                ino.remove_owners(pending);
                if let Some(anchor) = pending_anchor(&path) {
                    // 付けられなければ次の付け替え・リロードでやり直す
                    let _ = ino.add(&anchor, Owner::Pending { root });
                }
                // B-583: 付け替えた先の途中のリンクも見る（待っている間にその付け替えでも開き直しをやり直す。監視を
                // 付けられなかったルートには付けない）
                if active {
                    sync_links(ino, &path, root);
                }
                if warn {
                    super::warn_switch_failed(&path, &e);
                }
                // 見始める前に先が現れていたら通知は来ないので、見始めた後にもう一度だけ確かめる
                match st.roots[root].follow_slots() {
                    Some(Reopen::Replaced) => reopened(st, root),
                    Some(Reopen::Unchanged) => ino.remove_owners(pending),
                    Some(Reopen::Failed(_)) | None => {}
                }
            }
            Some(Reopen::Replaced) => reopened(st, root),
            // 付け替え: 今までどおり付け直す。リロード: 待っている間にリロードがスロットを作り直した
            Some(Reopen::Unchanged) | None
                if matches!(trigger, Trigger::Switch | Trigger::Reload) =>
            {
                reattach(st, root)
            }
            // 待っている間にパスが配信しているディレクトリへ戻った（溢れたときは確かめただけ）
            Some(Reopen::Unchanged) | None => {
                ino.remove_owners(pending);
                if active {
                    sync_links(ino, &path, root);
                }
            }
        }
    }

    /// ルート `root` のスロットに新しいハンドルを置いた: すぐに世代を増やしてから（B-584）、配下の監視を付け直す
    fn reopened(st: &mut State, root: usize) {
        if let Some(r) = st.roots.get(root) {
            r.gen.bump();
        }
        reattach(st, root);
    }

    /// 設定のリロードが入れ替えた後（`after_reload`）: 開けなかった先を待っていたルートを確かめ、リロードが開いていれば
    /// 待つのをやめて、配下の監視を今のディレクトリへ付け直す（B-546）
    pub(super) fn after_reload(st: &mut State) {
        let Some(ino) = st.inotify.as_ref() else {
            return;
        };
        let waiting: Vec<usize> = (0..st.roots.len())
            .filter(|&root| ino.has_pending(root))
            .collect();
        for root in waiting {
            follow_root(st, root, Trigger::Reload);
        }
    }

    /// 開けなかった先（`path` のシンボリックリンクを辿った先）が現れる場所: 先の祖先のうち、あるディレクトリの最も
    /// 深いもの（B-546）。B-583: 途中の段のリンクもたどる（`walk`。`current/public` の `current` の先が無ければ、その先へ
    /// 向かう途中のディレクトリ）
    // 理由付き allow: 監視スレッドでだけ呼ぶ（データプレーンの外）。
    #[allow(clippy::disallowed_methods)]
    pub(super) fn pending_anchor(path: &Path) -> Option<PathBuf> {
        let w = walk(path);
        // 最後までたどれた（先はあるがディレクトリとして開けない）なら先の親から、途中で止まったら止まったところから遡る
        let mut dir = if w.complete {
            w.resolved.parent()
        } else {
            Some(w.resolved.as_path())
        };
        while let Some(d) = dir {
            if d.as_os_str().is_empty() {
                return Some(PathBuf::from("."));
            }
            if std::fs::metadata(d).is_ok_and(|m| m.is_dir()) {
                return Some(d.to_path_buf());
            }
            dir = d.parent();
        }
        None
    }

    /// 1 つのパスでたどるシンボリックリンクの上限（カーネルの `MAXSYMLINKS` と同じ 40）
    const MAX_LINKS: usize = 40;

    /// `path` をカーネルと同じ順で 1 段ずつたどった結果（B-583）
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Walk {
        /// たどったシンボリックリンク: リンクのあるディレクトリ（シンボリックリンクを含まないパス）・リンクの名前・`path` の
        /// 最後の段か
        pub(super) links: Vec<(PathBuf, OsString, bool)>,
        /// たどれたところまで（シンボリックリンクを含まないパス）
        pub(super) resolved: PathBuf,
        /// 最後の段までたどれたか（途中が無い・ディレクトリでない・リンクが `MAX_LINKS` を超えたら `false`）
        pub(super) complete: bool,
    }

    /// `path` を、カーネルが開くときと同じ順で 1 段ずつたどる（段ごとに `symlink_metadata`、リンクなら `read_link` で先を
    /// 残りの段の前に差し込む。リンクの先の `..` はリンクの先から 1 段上）。リンクの先の中のリンクもたどる（合わせて
    /// `MAX_LINKS` まで）。設定の読み込みと監視のスレッドだけで呼ぶ（B-583）
    // 理由付き allow: 設定ロード時・監視スレッドでだけ呼ぶ（データプレーンの外）。
    #[allow(clippy::disallowed_methods)]
    pub(super) fn walk(path: &Path) -> Walk {
        // まだたどっていない段（末尾が次の段）。`true` は `path` の最後の段
        let mut todo: Vec<(OsString, bool)> = Vec::new();
        push_parts(&mut todo, path, true);
        let mut resolved = PathBuf::new();
        let mut links = Vec::new();
        let mut complete = true;
        while let Some((part, last)) = todo.pop() {
            if part == "/" {
                resolved = PathBuf::from("/");
                continue;
            }
            if part == "." {
                continue;
            }
            if part == ".." {
                // `resolved` はシンボリックリンクを含まないので 1 段上へ戻すだけ（相対のパスの先頭では `..` を残す）
                if resolved.as_os_str().is_empty() || resolved.ends_with("..") {
                    resolved.push("..");
                } else {
                    resolved.pop();
                }
                continue;
            }
            let next = resolved.join(&part);
            match std::fs::symlink_metadata(&next) {
                Ok(m) if m.file_type().is_symlink() => {
                    let Ok(target) = std::fs::read_link(&next) else {
                        complete = false;
                        break;
                    };
                    if links.len() == MAX_LINKS {
                        complete = false;
                        break;
                    }
                    let dir = if resolved.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        resolved.clone()
                    };
                    links.push((dir, part, last));
                    push_parts(&mut todo, &target, false);
                }
                Ok(_) => resolved = next,
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        Walk {
            links,
            resolved,
            complete,
        }
    }

    /// `path` の段を、先頭の段が `todo` の末尾に来る順で積む（`last` なら `path` の最後の段に印を付ける）
    fn push_parts(todo: &mut Vec<(OsString, bool)>, path: &Path, last: bool) {
        let start = todo.len();
        todo.extend(
            path.components()
                .map(|c| (c.as_os_str().to_os_string(), false)),
        );
        if last && todo.len() > start {
            if let Some(e) = todo.last_mut() {
                e.1 = true;
            }
        }
        todo[start..].reverse();
    }

    /// ルート `root` の `path` の途中のシンボリックリンク（最後の段より上の段と、リンクの先の中のリンク）を、リンクのある
    /// ディレクトリで見る（B-583）。今のたどり方に合わせて付け、要らなくなったものを外す（付けてから外すので、同じ
    /// ディレクトリなら wd は変わらず、その間の通知を落とさない）。最後の段は親の `Owner::Parent` が見る（`path` は監視する
    /// ディレクトリ: 1 つのファイルのルートはファイルのあるディレクトリ。ファイルの名前は見ない）。付けられないディレクトリ
    /// （消えた・読めない）は飛ばす（そのリンクの付け替えはリロードで反映する）
    fn sync_links(ino: &mut Inotify, path: &Path, root: usize) {
        let mut keep: Vec<(i32, OsString)> = Vec::new();
        for (dir, name, last) in walk(path).links {
            if last {
                continue;
            }
            if let Ok(wd) = ino.add(
                &dir,
                Owner::Link {
                    root,
                    name: name.clone(),
                },
            ) {
                keep.push((wd, name));
            }
        }
        ino.remove_owners_at(|wd, o| match o {
            Owner::Link { root: r, name } if *r == root => {
                !keep.iter().any(|(k, n)| *k == wd && n == name)
            }
            _ => false,
        });
    }

    /// ルート `root` の配下の監視を外して、今のパスで付け直す（付け直す間の変更を取りこぼさないよう世代を増やす）
    pub(super) fn reattach(st: &mut State, root: usize) {
        let Some((path, file)) = st
            .roots
            .get(root)
            .map(|r| (r.watch_dir().to_path_buf(), r.file))
        else {
            return;
        };
        let ino = st.inotify.as_mut().expect("inotify exists");
        // 親の監視（次の差し替えを捉える）は外さない。外して付け直すと wd が変わり、その間に届いた差し替えの通知を、
        // 外した wd のものとして捨ててしまう（B-546）。付け直しで同じ親に付けると同じ wd が返る
        ino.remove_owners(|o| {
            o.root() == root
                && matches!(
                    o,
                    Owner::Dir { .. } | Owner::FileDir { .. } | Owner::Pending { .. }
                )
        });
        if let Err(e) = attach(ino, &path, file, root) {
            warn_partial(st, root, &e);
        }
        if let Some(r) = st.roots.get_mut(root) {
            r.tree = super::tree_of(&path);
            r.gen.bump();
        }
    }

    /// テスト用: watch が持っているパスの一覧
    #[cfg(test)]
    pub(super) fn watched_paths(st: &State) -> Vec<PathBuf> {
        st.inotify
            .as_ref()
            .map(|i| i.watches.values().map(|w| w.path.clone()).collect())
            .unwrap_or_default()
    }

    /// テスト用: 通知の領域を組み立てる
    #[cfg(test)]
    pub(super) fn encode(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
        let mut padded = name.to_vec();
        padded.push(0);
        while !padded.len().is_multiple_of(4) {
            padded.push(0);
        }
        let ev = libc::inotify_event {
            wd,
            mask,
            cookie: 0,
            len: padded.len() as u32,
        };
        let mut out = Vec::new();
        // SAFETY: inotify_event は POD
        out.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                (&ev as *const libc::inotify_event).cast::<u8>(),
                std::mem::size_of::<libc::inotify_event>(),
            )
        });
        out.extend_from_slice(&padded);
        out
    }
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "macos"
))]
mod kq {
    //! kqueue の `EVFILT_VNODE` の監視（専用スレッドがブロッキングの `kevent` で受ける）。
    //!
    //! ルートの配下のディレクトリと通常ファイルを開いて付ける。ディレクトリの `NOTE_WRITE`（名前の追加・削除・
    //! 差し替え）でそのディレクトリを読み直し、増えた・inode が変わったものに付け直し、消えたものの fd を閉じる。
    //! ファイルの fd は `rename` を伴わない上書き（`NOTE_WRITE`・`NOTE_EXTEND`）を捉える。ルートの親ディレクトリも
    //! 見て、ルートそのものの差し替え（`mv`・シンボリックリンクの付け替え）で付け直す。
    //!
    //! 中身は、静的配信のルートのスロットのハンドル（開いたディレクトリ）の fd の複製から付ける（配信と監視が同じ
    //! ディレクトリを見る。B-621 の 2 回目）。1 つのファイルのルートは、ファイルのあるディレクトリをその 1 つの名前に
    //! 限って見る。開くのは、ルートの親ディレクトリ（capability mode の外の絶対パス）と、既に持っているディレクトリの fd
    //! からの相対（`openat`・`fstatat`・`fdopendir`）だけ。capsicum の capability mode・OpenBSD の unveil の下でも、
    //! 監視スレッドの読み直しと付け直しは動く（capability mode では親の監視を付け直さない）。
    use super::{lock_state, warn_partial, RootEntry, State};
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::RawFd;
    use std::path::Path;

    /// 付ける通知
    const FFLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_ATTRIB
        | libc::NOTE_EXTEND;

    /// (st_dev, st_ino)
    type FileId = (u64, u64);

    enum Kind {
        /// ルートの配下のディレクトリ（名前 → 子の添字）。`only` は 1 つのファイルのルートの中身（その名前の通常ファイル
        /// だけを見る。配下のディレクトリは見ない）
        Dir {
            children: HashMap<OsString, usize>,
            only: Option<OsString>,
        },
        /// ルートの配下の通常ファイル（1 つのファイルのルートもこれ）
        File,
        /// ルートの親ディレクトリ（`name` の差し替えだけを見る）
        Parent { name: OsString },
    }

    struct Node {
        fd: RawFd,
        root: usize,
        id: FileId,
        kind: Kind,
    }

    /// ルートごとの最上位の添字
    #[derive(Default, Clone, Copy)]
    struct Tops {
        content: Option<usize>,
        parent: Option<usize>,
    }

    pub(super) struct Kq {
        kq: RawFd,
        /// kevent の `udata` はこの添字
        nodes: Vec<Option<Node>>,
        free: Vec<usize>,
        tops: HashMap<usize, Tops>,
        /// 持っている fd の数
        held: usize,
        /// 持ってよい fd の数（設定ロードのたびに `fd_budget` で決め直す。B-191）
        budget: usize,
        /// 上限に当たったことを警告したルート
        limit_warned: Vec<usize>,
    }

    fn cstr(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    /// 監視用に開く（読み書きしない。macOS は `O_EVTONLY` でボリュームの取り外しを妨げない）
    fn open_flags(dir: bool) -> libc::c_int {
        #[cfg(target_os = "macos")]
        let base = libc::O_EVTONLY;
        #[cfg(not(target_os = "macos"))]
        let base = libc::O_RDONLY;
        base | libc::O_CLOEXEC | if dir { libc::O_DIRECTORY } else { 0 }
    }

    fn fstat_id(fd: RawFd) -> io::Result<(FileId, bool, bool)> {
        // SAFETY: stat は書き込み先。fd は呼び出し元が開いた fd
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stat_parts(&st))
    }

    /// (id, ディレクトリか, 通常ファイルか)
    // 理由付き allow: st_dev・st_ino の型は OS ごとに違う（macOS の st_dev は i32、FreeBSD は u64）
    #[allow(clippy::unnecessary_cast)]
    fn stat_parts(st: &libc::stat) -> (FileId, bool, bool) {
        let fmt = st.st_mode & libc::S_IFMT;
        (
            (st.st_dev as u64, st.st_ino as u64),
            fmt == libc::S_IFDIR,
            fmt == libc::S_IFREG,
        )
    }

    /// `dirfd` の中の `name` をシンボリックリンクを辿らずに調べる
    fn stat_at(dirfd: RawFd, name: &CStr) -> io::Result<(FileId, bool, bool)> {
        // SAFETY: name は NUL 終端、st は書き込み先
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stat_parts(&st))
    }

    fn close(fd: RawFd) {
        // SAFETY: 監視が開いて持っている fd（閉じると kqueue の登録も外れる）
        unsafe { libc::close(fd) };
    }

    /// ディレクトリの名前の一覧（`.`・`..` を除く）。fd を複製して読むので元の fd は閉じない
    fn list_dir(fd: RawFd) -> io::Result<Vec<OsString>> {
        // SAFETY: fd は開いているディレクトリの fd
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: dup は複製した fd（fdopendir が持ち主になり closedir で閉じる）
        let dir = unsafe { libc::fdopendir(dup) };
        if dir.is_null() {
            let e = io::Error::last_os_error();
            close(dup);
            return Err(e);
        }
        // 複製は元の fd と読み取り位置を共有するので先頭に戻す
        // SAFETY: dir は fdopendir が返した DIR
        unsafe { libc::rewinddir(dir) };
        let mut out = Vec::new();
        loop {
            // SAFETY: dir は有効な DIR。返る dirent は次の readdir まで有効
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                break;
            }
            // SAFETY: d_name は NUL 終端
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let b = name.to_bytes();
            if b == b"." || b == b".." {
                continue;
            }
            out.push(OsStr::from_bytes(b).to_os_string());
        }
        // SAFETY: fdopendir が返した DIR（dup も閉じる）
        unsafe { libc::closedir(dir) };
        Ok(out)
    }

    // 理由付き allow: rlim_t は OS ごとに違う（FreeBSD は i64、他は u64）
    #[allow(clippy::unnecessary_cast)]
    fn nofile_limit() -> Option<u64> {
        // SAFETY: rl は書き込み先
        let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
            return None;
        }
        if rl.rlim_cur == libc::RLIM_INFINITY {
            return Some(u64::MAX);
        }
        Some(rl.rlim_cur as u64)
    }

    fn fd_budget(max_connections: usize) -> usize {
        super::fd_budget_for(nofile_limit(), max_connections)
    }

    /// 絶対パスを開けるか（FreeBSD の capability mode の中は開けない）
    fn can_open_paths() -> bool {
        #[cfg(target_os = "freebsd")]
        return !crate::security::capsicum::is_capability_mode();
        #[cfg(not(target_os = "freebsd"))]
        true
    }

    /// 1 つのファイルのルートの中身で見る名前（ディレクトリのルートは `None`）
    fn content_only(r: &RootEntry) -> Option<OsString> {
        if r.file {
            r.path.file_name().map(OsStr::to_os_string)
        } else {
            None
        }
    }

    /// 登録する kevent の構造体を作る（`filter`・`flags` の型は OS ごとに違う（NetBSD は `u32`）が、
    /// libc の定数はそれぞれの型で定義されているのでそのまま入れる）
    fn vnode_kevent(fd: RawFd, udata: usize) -> libc::kevent {
        // SAFETY: kevent は POD
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        ev.ident = fd as libc::uintptr_t;
        ev.filter = libc::EVFILT_VNODE;
        ev.flags = libc::EV_ADD | libc::EV_CLEAR;
        ev.fflags = FFLAGS;
        ev.udata = udata as _;
        ev
    }

    #[cfg(target_os = "netbsd")]
    type KeventCount = libc::size_t;
    #[cfg(not(target_os = "netbsd"))]
    type KeventCount = libc::c_int;

    impl Kq {
        fn new() -> io::Result<Self> {
            // SAFETY: 引数なし
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: kq は開いた fd
            unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
            Ok(Self {
                kq,
                nodes: Vec::new(),
                free: Vec::new(),
                tops: HashMap::new(),
                held: 0,
                budget: 0,
                limit_warned: Vec::new(),
            })
        }

        /// 開いた fd を登録する（失敗したら fd を閉じる）
        fn add(&mut self, fd: RawFd, root: usize, id: FileId, kind: Kind) -> io::Result<usize> {
            self.add_node(fd, root, id, kind, false)
        }

        /// [`Self::add`] の本体。`over_budget` は上限を超えて 1 つ持ってよいか（付けた直後に前の中身を外すとき）
        fn add_node(
            &mut self,
            fd: RawFd,
            root: usize,
            id: FileId,
            kind: Kind,
            over_budget: bool,
        ) -> io::Result<usize> {
            if self.held >= self.budget && !over_budget {
                close(fd);
                return Err(io::Error::other(
                    "kqueue watch limit reached (the file descriptors left after max_concurrent_connections, at most a quarter of RLIMIT_NOFILE); raise the open file limit",
                ));
            }
            let idx = match self.free.pop() {
                Some(i) => i,
                None => {
                    self.nodes.push(None);
                    self.nodes.len() - 1
                }
            };
            let ev = vnode_kevent(fd, idx);
            // SAFETY: changelist は 1 件、eventlist は空（登録だけ。待たない）
            let r =
                unsafe { libc::kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if r < 0 {
                let e = io::Error::last_os_error();
                close(fd);
                self.free.push(idx);
                return Err(e);
            }
            self.nodes[idx] = Some(Node { fd, root, id, kind });
            self.held += 1;
            Ok(idx)
        }

        /// 添字の配下を全部閉じる
        fn close_tree(&mut self, idx: usize) {
            let mut stack = vec![idx];
            while let Some(i) = stack.pop() {
                let Some(node) = self.nodes.get_mut(i).and_then(Option::take) else {
                    continue;
                };
                if let Kind::Dir { children, .. } = node.kind {
                    stack.extend(children.into_values());
                }
                close(node.fd);
                self.held -= 1;
                self.free.push(i);
            }
        }

        fn remove_root(&mut self, root: usize) {
            if let Some(t) = self.tops.remove(&root) {
                for i in [t.content, t.parent].into_iter().flatten() {
                    self.close_tree(i);
                }
            }
        }

        /// ディレクトリ `idx` を読み直し、増えた・差し替わった子に付け、消えた子を閉じる（増えたディレクトリは
        /// 配下も辿る）。付けられなかったものがあれば最初のエラーを返す（他は続ける）。
        fn rescan(&mut self, idx: usize) -> io::Result<()> {
            let mut first_err: Option<io::Error> = None;
            let mut stack = vec![idx];
            while let Some(di) = stack.pop() {
                let Some(Node {
                    fd: dirfd, root, ..
                }) = self.nodes.get(di).and_then(Option::as_ref)
                else {
                    continue;
                };
                let (dirfd, root) = (*dirfd, *root);
                let names = match list_dir(dirfd) {
                    Ok(n) => n,
                    Err(e) => {
                        first_err.get_or_insert(e);
                        continue;
                    }
                };
                // 今の子（名前 → (添字, id)）と、見る名前（1 つのファイルのルート）
                let (old, only): (Vec<(OsString, usize)>, Option<OsString>) =
                    match self.nodes[di].as_ref().map(|n| &n.kind) {
                        Some(Kind::Dir { children, only }) => (
                            children.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                            only.clone(),
                        ),
                        _ => continue,
                    };
                let mut keep: HashMap<OsString, usize> = HashMap::with_capacity(names.len());
                for name in names {
                    if only.as_ref().is_some_and(|o| *o != name) {
                        continue;
                    }
                    let Ok(c) = cstr(&name) else { continue };
                    let Ok((id, is_dir, is_reg)) = stat_at(dirfd, &c) else {
                        continue;
                    };
                    if (!is_dir && !is_reg) || (is_dir && only.is_some()) {
                        // シンボリックリンク・特殊ファイルは辿らない（1 つのファイルのルートは、名前がディレクトリなら
                        // 見ない。要求は開けない）
                        continue;
                    }
                    if let Some(ci) = old.iter().find(|(n, _)| *n == name).map(|x| x.1) {
                        if self.nodes[ci].as_ref().is_some_and(|n| n.id == id) {
                            keep.insert(name, ci);
                            continue;
                        }
                    }
                    // SAFETY: c は NUL 終端の相対名、dirfd は持っているディレクトリの fd
                    let fd = unsafe {
                        libc::openat(dirfd, c.as_ptr(), open_flags(is_dir) | libc::O_NOFOLLOW)
                    };
                    if fd < 0 {
                        let e = io::Error::last_os_error();
                        // 読み直しの間に消えたものは飛ばす
                        if e.raw_os_error() != Some(libc::ENOENT) {
                            first_err.get_or_insert(e);
                        }
                        continue;
                    }
                    // 開いた後に差し替わっていたら開いたものの id を使う
                    let id = fstat_id(fd).map(|x| x.0).unwrap_or(id);
                    let kind = if is_dir {
                        Kind::Dir {
                            children: HashMap::new(),
                            only: None,
                        }
                    } else {
                        Kind::File
                    };
                    match self.add(fd, root, id, kind) {
                        Ok(ci) => {
                            if is_dir {
                                stack.push(ci);
                            }
                            keep.insert(name, ci);
                        }
                        Err(e) => {
                            first_err.get_or_insert(e);
                        }
                    }
                }
                // 残らなかった子（消えた・差し替わった）を閉じる
                for (name, ci) in old {
                    if keep.get(&name) != Some(&ci) {
                        self.close_tree(ci);
                    }
                }
                if let Some(Node {
                    kind: Kind::Dir { children, .. },
                    ..
                }) = self.nodes[di].as_mut()
                {
                    *children = keep;
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }

        /// ルート `root` の中身の監視を、開いたディレクトリ `fd`（スロットのハンドルの fd の複製）から付けてから、前の中身の
        /// 監視を外す（付けられなければ前の監視のまま。絶対パスを開かない）。`only` は 1 つのファイルのルートの名前。
        ///
        /// 付けられなければ `Err`。付けた後の読み直しで付けられなかったものがあれば `Ok(Some(最初のエラー))`（付けた分は残す）
        fn replace_content(
            &mut self,
            root: usize,
            fd: OwnedFd,
            only: Option<OsString>,
        ) -> io::Result<Option<io::Error>> {
            let (id, is_dir, _) = fstat_id(fd.as_raw_fd())?;
            if !is_dir {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            let old = self.tops.get(&root).and_then(|t| t.content);
            // 前の中身を外す前に付けるので、そのときだけ上限を 1 つ超えてよい
            let ci = self.add_node(
                fd.into_raw_fd(),
                root,
                id,
                Kind::Dir {
                    children: HashMap::new(),
                    only,
                },
                old.is_some(),
            )?;
            if let Some(oc) = old {
                self.close_tree(oc);
            }
            self.tops.entry(root).or_default().content = Some(ci);
            Ok(self.rescan(ci).err())
        }

        /// ルートのディレクトリ `dir` の親を絶対パスで開き、`dir` の名前の差し替えを見る（付けてから前の親を外す。開けなければ
        /// 前の親のまま。capability mode の中では呼ばない）
        fn replace_parent(&mut self, root: usize, dir: &Path) {
            let Some(name) = dir.file_name() else {
                return;
            };
            let Ok(c) = cstr(super::parent_dir(dir).as_os_str()) else {
                return;
            };
            // SAFETY: c は NUL 終端のパス
            let fd = unsafe { libc::open(c.as_ptr(), open_flags(true)) };
            if fd < 0 {
                return;
            }
            let Ok((id, _, _)) = fstat_id(fd) else {
                close(fd);
                return;
            };
            let Ok(pi) = self.add(
                fd,
                root,
                id,
                Kind::Parent {
                    name: name.to_os_string(),
                },
            ) else {
                return;
            };
            if let Some(old) = self.tops.entry(root).or_default().parent.replace(pi) {
                self.close_tree(old);
            }
        }
    }

    impl Kq {
        /// ルート `root` の中身がディレクトリなら、その装置と inode（N6）
        fn content_dir(&self, root: usize) -> Option<FileId> {
            let i = self.tops.get(&root)?.content?;
            match self.nodes.get(i)?.as_ref()? {
                Node {
                    id,
                    kind: Kind::Dir { .. },
                    ..
                } => Some(*id),
                _ => None,
            }
        }
    }

    fn ensure_kq(st: &mut State) -> io::Result<&mut Kq> {
        if st.kq.is_none() {
            let kq = Kq::new()?;
            let fd = kq.kq;
            if let Err(e) = super::spawn_watcher(st, move || run(fd)) {
                close(fd);
                return Err(e);
            }
            st.kq = Some(kq);
        }
        Ok(st.kq.as_mut().expect("kqueue is initialized above"))
    }

    /// ルートの監視を付ける（設定の読み込みで初めて付けるとき）。中身はスロットのハンドルのディレクトリから付ける
    /// （開いていないスロットには付けられない）。中身に付けられなかったものがあれば外して `Err`
    pub(super) fn watch_root(st: &mut State, idx: usize) -> io::Result<()> {
        let (dir, only, handle) = {
            let r = &st.roots[idx];
            (
                r.watch_dir().to_path_buf(),
                content_only(r),
                r.live_handle(),
            )
        };
        let budget = fd_budget(st.max_connections);
        let kq = ensure_kq(st)?;
        if kq.budget != budget {
            // B-191: 監視が接続の fd を食うことを運用者が見積もれるように出す（設定ロード時だけ）
            ftlog::info!(
                "Static file watch (kqueue) holds one file descriptor per watched file and directory, up to {}",
                budget
            );
            kq.budget = budget;
        }
        kq.remove_root(idx);
        let handle = handle.ok_or_else(|| io::Error::other("the static root is not open"))?;
        match handle
            .dup_dir_fd()
            .and_then(|fd| kq.replace_content(idx, fd, only))
        {
            Ok(None) => {}
            Ok(Some(e)) | Err(e) => {
                kq.remove_root(idx);
                return Err(e);
            }
        }
        // ルートのディレクトリそのものの差し替えを捉える（親を監視できなくても配下の監視は効くので失敗は無視する。
        // capability mode では絶対パスを開けないので付けない）
        if can_open_paths() {
            kq.replace_parent(idx, &dir);
        }
        st.roots[idx].tree = Some(handle.dir_ident());
        Ok(())
    }

    /// N6: 監視をスロットのハンドルのディレクトリへ付け直す（設定を入れ替えた後）。付けてから前の監視を外し、付けられ
    /// なければ前の監視のまま `Err`。親は capability mode の外だけ今のパスで付け直す（中では前の親のまま）
    pub(super) fn reattach(st: &mut State, idx: usize) -> io::Result<()> {
        let (dir, only, handle) = {
            let r = &st.roots[idx];
            (
                r.watch_dir().to_path_buf(),
                content_only(r),
                r.live_handle(),
            )
        };
        let handle = handle.ok_or_else(|| io::Error::other("the static root is not open"))?;
        let kq = ensure_kq(st)?;
        let partial = handle
            .dup_dir_fd()
            .and_then(|fd| kq.replace_content(idx, fd, only))?;
        if can_open_paths() {
            kq.replace_parent(idx, &dir);
        }
        st.roots[idx].tree = Some(handle.dir_ident());
        match partial {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 監視スレッドの本体
    fn run(kq: RawFd) {
        // SAFETY: kevent は POD
        let mut evs: Vec<libc::kevent> = vec![unsafe { std::mem::zeroed() }; 64];
        loop {
            // SAFETY: eventlist は evs の長さ分の書き込み可能な領域。timeout は無し（ブロッキング）
            let n = unsafe {
                libc::kevent(
                    kq,
                    std::ptr::null(),
                    0,
                    evs.as_mut_ptr(),
                    evs.len() as KeventCount,
                    std::ptr::null(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                ftlog::warn!(
                    "Static file watch stopped ({}); cached files follow disk changes only after valid_duration_secs",
                    e
                );
                return;
            }
            let mut st = lock_state();
            for ev in &evs[..n as usize] {
                if ev.flags & libc::EV_ERROR != 0 {
                    continue;
                }
                handle(&mut st, ev.udata as usize, ev.fflags);
            }
        }
    }

    fn handle(st: &mut State, idx: usize, fflags: u32) {
        let Some(kq) = st.kq.as_mut() else {
            return;
        };
        let Some(node) = kq.nodes.get(idx).and_then(Option::as_ref) else {
            return;
        };
        let (root, pfd) = (node.root, node.fd);
        let (is_dir, parent_name) = match &node.kind {
            Kind::File => (false, None),
            Kind::Dir { .. } => (true, None),
            Kind::Parent { name } => (false, Some(name.clone())),
        };
        let Some(name) = parent_name else {
            if let Some(r) = st.roots.get(root) {
                r.gen.bump();
            }
            if is_dir && fflags & libc::NOTE_WRITE != 0 {
                let res = kq.rescan(idx);
                // 読み直しの間の変更を取りこぼさない
                if let Some(r) = st.roots.get(root) {
                    r.gen.bump();
                }
                if let Err(e) = res {
                    warn_limit_once(st, root, &e);
                }
            }
            return;
        };
        let Ok(c) = cstr(&name) else { return };
        let now = stat_at(pfd, &c).ok().map(|x| x.0);
        let cur = kq.content_dir(root);
        if now == cur {
            return;
        }
        // ルートの名前が差し替わった（名前がリンクなら名前のあるディレクトリの変更のたびに来る）: スロットを開き直す
        // （同じディレクトリなら開いたものを閉じるだけ。B-621。消えたときは開けないので前のハンドルのまま）
        if now.is_some() {
            if let Some(r) = st.roots.get_mut(root) {
                if let Some(super::Reopen::Failed(e)) = r.follow_slots() {
                    super::warn_switch_failed(&r.path, &e);
                }
            }
        }
        // 中身の監視は、スロットのハンドルのディレクトリから付け直す（配信するディレクトリと見るディレクトリを分けない。
        // B-621 の 2 回目: 以前は名前を開き直して付けたので、開き直しの間にもう一度差し替えられると、配信は前の
        // ディレクトリのまま監視だけが次のディレクトリへ移り、次の通知を「変わっていない」と捨てた）
        let Some((only, handle)) = st
            .roots
            .get(root)
            .map(|r| (content_only(r), r.live_handle()))
        else {
            return;
        };
        let Some(handle) = handle else {
            return;
        };
        if Some(handle.dir_ident()) == cur {
            // 配信しているディレクトリは変わらない（名前がリンク・名前が消えた・開き直せなかった）
            return;
        }
        let res = handle
            .dup_dir_fd()
            .and_then(|fd| kq.replace_content(root, fd, only));
        if let Some(r) = st.roots.get_mut(root) {
            if res.is_ok() {
                r.tree = Some(handle.dir_ident());
            }
            r.gen.bump();
        }
        match res {
            Ok(None) => {}
            Ok(Some(e)) | Err(e) => warn_limit_once(st, root, &e),
        }
    }

    /// 付けられなかったことをルートごとに 1 回だけ知らせる（上限に当たると読み直しのたびに起きるため）
    fn warn_limit_once(st: &mut State, root: usize, e: &io::Error) {
        let Some(kq) = st.kq.as_mut() else { return };
        if kq.limit_warned.contains(&root) {
            return;
        }
        kq.limit_warned.push(root);
        warn_partial(st, root, e);
    }
}

#[cfg(windows)]
mod windows {
    //! `ReadDirectoryChangesW` の監視（ルートごとの専用スレッド）。
    //!
    //! ルートのディレクトリを配下ごと（`bWatchSubtree`）見て、何か届いたら世代を増やす（何が変わったかは見ない）。
    //! バッファが溢れた（0 バイトで完了）ときも増やす。ルートの親ディレクトリも見て、ルートと同じ名前の
    //! 追加・改名（`mv` の差し替え）で、ルートのハンドルを開き直す。1 つのファイルのルートは、ファイルのある
    //! ディレクトリのルートとして見る（中身はそのディレクトリだけ〈配下は見ない〉。ファイルの差し替えは世代を増やすだけ。
    //! ディレクトリそのものの差し替えで開き直す。B-621 の 2 回目）。
    use super::WatchGen;
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_RENAMED_NEW_NAME,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, INFINITE};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    /// 中身の変更として見る通知
    const CONTENT_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION;

    /// 1 回の読み取りの領域（`FILE_NOTIFY_INFORMATION` は 4 バイト境界に置く）
    const BUF_WORDS: usize = 8192;

    /// 1 つの `ReadDirectoryChangesW` の待ち（`OVERLAPPED` と領域は I/O の間に動かさない）
    struct Pending {
        handle: HANDLE,
        ov: Box<OVERLAPPED>,
        buf: Box<[u32; BUF_WORDS]>,
        subtree: bool,
        filter: u32,
        issued: bool,
    }

    // SAFETY: HANDLE は監視スレッドへ渡した後はそのスレッドだけが使う
    unsafe impl Send for Pending {}

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn open_dir(p: &Path) -> io::Result<HANDLE> {
        let w = wide(p);
        // SAFETY: w は NUL 終端の UTF-16。ディレクトリは FILE_FLAG_BACKUP_SEMANTICS で開く。
        // 共有に FILE_SHARE_DELETE を入れて、監視中もルートの改名・削除を妨げない
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(h)
    }

    impl Pending {
        fn new(handle: HANDLE, subtree: bool, filter: u32) -> io::Result<Self> {
            // SAFETY: 手動リセットのイベント（I/O の開始で非シグナルに戻る）
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: 開いたハンドル
                unsafe { CloseHandle(handle) };
                return Err(e);
            }
            // SAFETY: OVERLAPPED は POD
            let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
            ov.hEvent = ev;
            Ok(Self {
                handle,
                ov,
                buf: Box::new([0u32; BUF_WORDS]),
                subtree,
                filter,
                issued: false,
            })
        }

        fn issue(&mut self) -> io::Result<()> {
            // SAFETY: buf・ov は self が持ち、完了（または取り消しの完了）まで動かさない
            let ok = unsafe {
                ReadDirectoryChangesW(
                    self.handle,
                    self.buf.as_mut_ptr().cast(),
                    (BUF_WORDS * 4) as u32,
                    i32::from(self.subtree),
                    self.filter,
                    std::ptr::null_mut(),
                    &mut *self.ov,
                    None,
                )
            };
            // SAFETY: 引数なし
            if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                self.issued = false;
                return Err(io::Error::last_os_error());
            }
            self.issued = true;
            Ok(())
        }

        /// 完了した読み取りのバイト数（0 は溢れ）
        fn complete(&mut self) -> io::Result<u32> {
            self.issued = false;
            let mut n = 0u32;
            // SAFETY: 完了した（イベントがシグナルの）I/O の結果を読む
            if unsafe { GetOverlappedResult(self.handle, &*self.ov, &mut n, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n)
        }

        /// 読んだ領域の名前と動作の列
        fn entries(&self, n: u32) -> Vec<(u32, OsString)> {
            let bytes = (n as usize).min(BUF_WORDS * 4);
            let base = self.buf.as_ptr().cast::<u8>();
            let head = std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
            let mut out = Vec::new();
            let mut off = 0usize;
            while off + head <= bytes {
                // SAFETY: off + head <= bytes を確かめた。境界を仮定しない読み取り
                let info: FILE_NOTIFY_INFORMATION =
                    unsafe { std::ptr::read_unaligned(base.add(off).cast()) };
                let len =
                    (info.FileNameLength as usize / 2).min((bytes.saturating_sub(off + head)) / 2);
                let mut name = vec![0u16; len];
                // SAFETY: 名前は先頭から len 個の u16（上で領域内に収めた）
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        base.add(off + head),
                        name.as_mut_ptr().cast::<u8>(),
                        len * 2,
                    )
                };
                out.push((info.Action, OsString::from_wide(&name)));
                if info.NextEntryOffset == 0 {
                    break;
                }
                off += info.NextEntryOffset as usize;
            }
            out
        }

        /// 待っている I/O を取り消し、終わるのを待ってからハンドルを閉じる（イベントは残す）
        fn close_handle(&mut self) {
            if self.issued {
                let mut n = 0u32;
                // SAFETY: self.handle の self.ov の I/O を取り消し、完了を待つ（領域を手放す前に）
                unsafe {
                    CancelIoEx(self.handle, &*self.ov);
                    GetOverlappedResult(self.handle, &*self.ov, &mut n, 1);
                }
                self.issued = false;
            }
            if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                // SAFETY: 開いたハンドル
                unsafe { CloseHandle(self.handle) };
            }
            self.handle = INVALID_HANDLE_VALUE;
        }
    }

    impl Drop for Pending {
        fn drop(&mut self) {
            self.close_handle();
            // SAFETY: CreateEventW のイベント
            unsafe { CloseHandle(self.ov.hEvent) };
        }
    }

    /// ルートを監視するスレッドを立てる（最初の読み取りを始められたかを待って返す）。`dir` は監視するディレクトリ
    /// （ディレクトリのルートは `path`、1 つのファイルのルートは `path` の親）
    pub(super) fn watch_root(path: &Path, dir: &Path, file: bool, gen: WatchGen) -> io::Result<()> {
        // 1 つのファイルのルートはファイルのあるディレクトリの中だけを見る（配下は辿らない）
        let mut content = Pending::new(open_dir(dir)?, !file, CONTENT_FILTER)?;
        content.issue()?;
        // 監視するディレクトリそのものの差し替えを見る親（開けなくても中身の監視は効くので失敗は無視する）
        let parent_watch = dir.file_name().and_then(|name| {
            let h = open_dir(super::parent_dir(dir)).ok()?;
            let mut p = Pending::new(
                h,
                false,
                FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_FILE_NAME,
            )
            .ok()?;
            p.issue().ok()?;
            Some((p, name.to_string_lossy().to_lowercase()))
        });
        let root = path.to_path_buf();
        let dir = dir.to_path_buf();
        std::thread::Builder::new()
            .name("veil-fswatch".into())
            .spawn(move || run(root, dir, gen, content, parent_watch))?;
        Ok(())
    }

    /// `root` は監視しているルートの `path`（スロットを開き直す）、`dir` は中身を見るディレクトリ
    fn run(
        root: PathBuf,
        dir: PathBuf,
        gen: WatchGen,
        mut content: Pending,
        mut parent: Option<(Pending, String)>,
    ) {
        loop {
            let mut events: Vec<HANDLE> = Vec::with_capacity(2);
            if content.issued {
                events.push(content.ov.hEvent);
            }
            if let Some((p, _)) = parent.as_ref().filter(|(p, _)| p.issued) {
                events.push(p.ov.hEvent);
            }
            if events.is_empty() {
                ftlog::warn!(
                    "Static file watch for {} stopped; cached files follow disk changes only after valid_duration_secs",
                    root.display()
                );
                return;
            }
            // SAFETY: events は有効なイベントのハンドル
            let w = unsafe {
                WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, INFINITE)
            };
            let which = w.wrapping_sub(WAIT_OBJECT_0) as usize;
            if which >= events.len() {
                ftlog::warn!(
                    "Static file watch for {} stopped ({}); cached files follow disk changes only after valid_duration_secs",
                    root.display(),
                    io::Error::last_os_error()
                );
                return;
            }
            if events[which] == content.ov.hEvent {
                // 何が変わったかは見ない（溢れた 0 バイトの完了も含めて世代を増やす）
                let _ = content.complete();
                gen.bump();
                if content.issue().is_err() {
                    // ルートが消えた: 親が新しいルートを見つけたら開き直す
                    content.close_handle();
                }
                continue;
            }
            let Some((p, want)) = parent.as_mut() else {
                continue;
            };
            let n = p.complete().unwrap_or(0);
            let swapped = n == 0
                || p.entries(n).iter().any(|(action, name)| {
                    (*action == FILE_ACTION_ADDED || *action == FILE_ACTION_RENAMED_NEW_NAME)
                        && name.to_string_lossy().to_lowercase() == *want
                });
            if p.issue().is_err() {
                p.close_handle();
            }
            if !swapped {
                continue;
            }
            // ルートが差し替わった（かもしれない）: スロットに新しいハンドルを置いてから（B-621）、中身の監視を開き直す
            super::follow_path(&root);
            gen.bump();
            content.close_handle();
            match open_dir(&dir) {
                Ok(h) => {
                    content.handle = h;
                    if let Err(e) = content.issue() {
                        content.close_handle();
                        super::warn_root(&root, &e);
                    }
                }
                Err(e) => super::warn_root(&root, &e),
            }
            gen.bump();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-191: kqueue の監視の fd は、接続に残す分を引いた数を超えない
    #[test]
    fn kqueue_fd_budget_leaves_room_for_connections() {
        // 接続の上限なし: 従来どおり 1/4
        assert_eq!(fd_budget_for(Some(65536), 0), 16384);
        // 60000 接続（12 万 fd + 1024）を残すと 1/4 より少ない
        assert_eq!(fd_budget_for(Some(150_000), 60_000), 150_000 - 121_024);
        // 残りが 1/4 より多ければ 1/4
        assert_eq!(fd_budget_for(Some(200_000), 60_000), 50_000);
        // 接続で使い切るなら監視しない
        assert_eq!(fd_budget_for(Some(65536), 60_000), 0);
        // 余裕があれば 1/4 のまま
        assert_eq!(fd_budget_for(Some(65536), 100), 16384);
        assert_eq!(fd_budget_for(None, 100), 256);
        assert_eq!(fd_budget_for(Some(u64::MAX), 100), 65536);
    }

    fn leaked() -> WatchGen {
        WatchGen(Box::leak(Box::new(AtomicU64::new(7))))
    }

    #[test]
    fn stamp_is_fresh_until_bumped() {
        let g = leaked();
        let s = stamp(Some(g));
        assert!(fresh(s, Some(g)));
        // 監視しないルートの要求からも、作った後に変わっていなければ使える
        assert!(fresh(s, None));
        g.bump();
        assert!(!fresh(s, Some(g)));
        assert!(!fresh(s, None));
        // 作り直した（新しい世代を読んだ）エントリは使える
        assert!(fresh(stamp(Some(g)), Some(g)));
    }

    #[test]
    fn unstamped_entry_is_only_for_unwatched_routes() {
        let g = leaked();
        assert!(fresh(None, None));
        assert!(!fresh(None, Some(g)));
    }

    #[test]
    fn bump_all_invalidates_every_root() {
        let a = leaked();
        let b = leaked();
        let st = State {
            roots: vec![
                RootEntry {
                    path: PathBuf::from("/a"),
                    gen: a,
                    active: true,
                    slots: Vec::new(),
                    file: false,
                    #[cfg(any(
                        target_os = "linux",
                        target_os = "freebsd",
                        target_os = "openbsd",
                        target_os = "netbsd",
                        target_os = "macos"
                    ))]
                    tree: None,
                    #[cfg(any(
                        target_os = "linux",
                        target_os = "freebsd",
                        target_os = "openbsd",
                        target_os = "netbsd",
                        target_os = "macos"
                    ))]
                    moved: None,
                },
                RootEntry {
                    path: PathBuf::from("/b"),
                    gen: b,
                    active: true,
                    slots: Vec::new(),
                    file: false,
                    #[cfg(any(
                        target_os = "linux",
                        target_os = "freebsd",
                        target_os = "openbsd",
                        target_os = "netbsd",
                        target_os = "macos"
                    ))]
                    tree: None,
                    #[cfg(any(
                        target_os = "linux",
                        target_os = "freebsd",
                        target_os = "openbsd",
                        target_os = "netbsd",
                        target_os = "macos"
                    ))]
                    moved: None,
                },
            ],
            #[cfg(target_os = "linux")]
            inotify: None,
            #[cfg(any(
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "macos"
            ))]
            kq: None,
            #[cfg(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "macos"
            ))]
            held_threads: Vec::new(),
            #[cfg(any(
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "macos"
            ))]
            max_connections: 0,
        };
        let (sa, sb) = (a.stamp(), b.stamp());
        bump_all(&st);
        assert!(!fresh(Some(sa), Some(a)));
        assert!(!fresh(Some(sb), Some(b)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_reads_names_and_overflow_bumps_all() {
        let mut raw = linux::encode(3, libc::IN_MOVED_TO, b"index.html");
        raw.extend(linux::encode(-1, libc::IN_Q_OVERFLOW, b""));
        let evs = linux::parse(&raw);
        assert_eq!(evs.len(), 2);
        assert_eq!((evs[0].wd, evs[0].name), (3, &b"index.html"[..]));
        assert_eq!(evs[1].mask, libc::IN_Q_OVERFLOW);

        let a = leaked();
        let mut st = State {
            roots: vec![RootEntry {
                path: PathBuf::from("/a"),
                gen: a,
                active: true,
                slots: Vec::new(),
                file: false,
                tree: None,
                moved: None,
            }],
            inotify: None,
            held_threads: Vec::new(),
        };
        let before = a.current();
        for ev in evs {
            linux::handle(&mut st, ev);
        }
        assert_eq!(a.current(), before + 1);
    }

    /// B-546: 開けなかった付け替えの先を待つ場所は、リンクを辿った先へ向かう途中にある最も深い既存のディレクトリ
    #[cfg(target_os = "linux")]
    #[test]
    // 理由付き allow: テストの準備の同期 FS
    #[allow(clippy::disallowed_methods)]
    fn pending_anchor_is_the_deepest_existing_directory_on_the_way() {
        let base = tempfile::tempdir().unwrap();
        let b = base.path();
        std::fs::create_dir_all(b.join("releases")).unwrap();
        let current = b.join("current");
        let point = |target: &Path| {
            let _ = std::fs::remove_file(&current);
            std::os::unix::fs::symlink(target, &current).unwrap();
        };
        // 相対のリンクの先がまだ無い: 先を作るディレクトリ
        point(Path::new("releases/4"));
        assert_eq!(linux::pending_anchor(&current), Some(b.join("releases")));
        // 途中の段も無い: あるところまで遡る
        point(Path::new("releases/next/4"));
        assert_eq!(linux::pending_anchor(&current), Some(b.join("releases")));
        // リンクの先がさらにリンク（絶対のパス）
        let elsewhere = tempfile::tempdir().unwrap();
        let hop = b.join("hop");
        std::os::unix::fs::symlink(elsewhere.path().join("missing"), &hop).unwrap();
        point(&hop);
        assert_eq!(
            linux::pending_anchor(&current),
            Some(elsewhere.path().to_path_buf())
        );
        // 先がディレクトリでない（ファイル）: そのファイルのあるディレクトリ
        std::fs::write(b.join("releases").join("file"), b"x").unwrap();
        point(Path::new("releases/file"));
        assert_eq!(linux::pending_anchor(&current), Some(b.join("releases")));
    }

    /// B-583: `path` の途中のシンボリックリンクを、カーネルと同じ順でたどる（リンクのあるディレクトリ・名前・最後の段か）。
    /// 先が無いときの待つ場所（`pending_anchor`）も途中の段のリンクの先へ向かう
    #[cfg(target_os = "linux")]
    #[test]
    // 理由付き allow: テストの準備の同期 FS
    #[allow(clippy::disallowed_methods)]
    fn walk_follows_every_symlink_component_like_the_kernel() {
        use std::ffi::OsString;
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        // 一時ディレクトリの実体（たどった結果はシンボリックリンクを含まないパスになる）
        let b = base.path().canonicalize().unwrap();
        for n in ["1", "2"] {
            std::fs::create_dir_all(b.join("releases").join(n).join("public")).unwrap();
        }
        let link = |name: &str, last: bool| (b.clone(), OsString::from(name), last);
        // 途中の段のリンク（相対）
        symlink("releases/1", b.join("current")).unwrap();
        assert_eq!(
            linux::walk(&b.join("current/public")),
            linux::Walk {
                links: vec![link("current", false)],
                resolved: b.join("releases/1/public"),
                complete: true,
            }
        );
        // 最後の段のリンク（印が付く。監視は親の `Owner::Parent` が見る）
        let w = linux::walk(&b.join("current"));
        assert_eq!(w.links, vec![link("current", true)]);
        assert_eq!(w.resolved, b.join("releases/1"));
        // リンクの後の `..` はリンクの先から 1 段上（字面の `b/2` ではない）
        let w = linux::walk(&b.join("current/../2/public"));
        assert_eq!(w.links, vec![link("current", false)]);
        assert_eq!(w.resolved, b.join("releases/2/public"));
        assert!(w.complete);
        // リンクの先がリンク（絶対のパス）
        symlink(b.join("current"), b.join("hop")).unwrap();
        let w = linux::walk(&b.join("hop/public"));
        assert_eq!(w.links, vec![link("hop", false), link("current", false)]);
        assert_eq!(w.resolved, b.join("releases/1/public"));
        // リンクの先の中のリンク
        symlink("2", b.join("releases/next")).unwrap();
        symlink("releases/next", b.join("staged")).unwrap();
        let w = linux::walk(&b.join("staged/public"));
        assert_eq!(
            w.links,
            vec![
                link("staged", false),
                (b.join("releases"), OsString::from("next"), false)
            ]
        );
        assert_eq!(w.resolved, b.join("releases/2/public"));
        // 先がまだ無い: たどれたところまで。待つ場所はその先を作るディレクトリ
        symlink("releases/42", b.join("pending")).unwrap();
        let w = linux::walk(&b.join("pending/public"));
        assert_eq!(w.links, vec![link("pending", false)]);
        assert_eq!(w.resolved, b.join("releases"));
        assert!(!w.complete);
        assert_eq!(
            linux::pending_anchor(&b.join("pending/public")),
            Some(b.join("releases"))
        );
        // 循環するリンクはカーネルの上限（40）で止める
        symlink("loop2", b.join("loop1")).unwrap();
        symlink("loop1", b.join("loop2")).unwrap();
        let w = linux::walk(&b.join("loop1/public"));
        assert_eq!(w.links.len(), 40);
        assert!(!w.complete);
    }

    /// B-193: ルートの中でディレクトリを移した後も、移った先に作ったディレクトリの中の変更が届き、古いパスの
    /// watch が残らない
    #[cfg(target_os = "linux")]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn inotify_follows_directory_moved_inside_root() {
        use std::time::{Duration, Instant};
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("www");
        std::fs::create_dir_all(root.join("a")).unwrap();
        let slot = crate::cache::RootSlot::opened_for_test(&root, crate::cache::RootKind::Dir);
        let Some(g) = register(&root, &slot, 0) else {
            eprintln!("file change notification unavailable; skipping");
            return;
        };
        let wait_bump = |s: Stamp, what: &str| {
            let t = Instant::now();
            while fresh(Some(s), Some(g)) {
                assert!(
                    t.elapsed() < Duration::from_secs(5),
                    "no notification for {what}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let s = g.stamp();
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        wait_bump(s, "directory moved inside the root");
        std::thread::sleep(Duration::from_millis(100));
        let s = g.stamp();
        std::fs::create_dir(root.join("b").join("new")).unwrap();
        wait_bump(s, "directory created in the moved directory");
        std::thread::sleep(Duration::from_millis(100));
        let s = g.stamp();
        std::fs::write(root.join("b").join("new").join("x.txt"), b"x").unwrap();
        wait_bump(s, "file in a directory created after the move");
        let paths = linux::watched_paths(&lock_state());
        assert!(
            !paths.iter().any(|p| p.starts_with(root.join("a"))),
            "stale watch paths: {paths:?}"
        );
        assert!(paths.contains(&root.join("b").join("new")), "{paths:?}");
    }

    /// 実際の通知（inotify・kqueue・ReadDirectoryChangesW）: 同じサイズの `mv` の差し替え・中身の上書き・
    /// 後から作ったディレクトリ・ルートの差し替え
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos",
        windows
    ))]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn watcher_bumps_on_replace_overwrite_new_dir_and_root_swap() {
        use std::time::{Duration, Instant};
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("www");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"AAAA").unwrap();
        let slot = crate::cache::RootSlot::opened_for_test(&root, crate::cache::RootKind::Dir);
        let Some(g) = register(&root, &slot, 0) else {
            // 通知が使えない環境（監視の上限が 0 等）では試さない
            eprintln!("file change notification unavailable; skipping");
            return;
        };
        // 同じパスは同じ世代
        assert!(std::ptr::eq(register(&root, &slot, 0).unwrap().0, g.0));

        let wait_bump = |s: Stamp, what: &str| {
            let t = Instant::now();
            while fresh(Some(s), Some(g)) {
                assert!(
                    t.elapsed() < Duration::from_secs(5),
                    "no notification for {what}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        let s = g.stamp();
        std::fs::write(base.path().join("tmp.txt"), b"BBBB").unwrap();
        std::fs::rename(base.path().join("tmp.txt"), root.join("a.txt")).unwrap();
        wait_bump(s, "same-size mv replacement");

        let s = g.stamp();
        std::fs::write(root.join("a.txt"), b"CCCC").unwrap();
        wait_bump(s, "in-place overwrite");

        let s = g.stamp();
        std::fs::create_dir(root.join("sub")).unwrap();
        wait_bump(s, "new directory");
        // 新しいディレクトリの中の変更も届く（付け足しが済むまで少し待つ）
        std::thread::sleep(Duration::from_millis(100));
        let s = g.stamp();
        std::fs::write(root.join("sub").join("b.txt"), b"x").unwrap();
        wait_bump(s, "file in a new directory");

        // ルートのディレクトリそのものの差し替え
        let next = base.path().join("www.next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(next.join("a.txt"), b"DDDD").unwrap();
        let s = g.stamp();
        std::fs::rename(&root, base.path().join("www.old")).unwrap();
        std::fs::rename(&next, &root).unwrap();
        wait_bump(s, "root swap");
        // B-621: 監視がスロットに新しいハンドル（差し替えた後のディレクトリ）を置く。前のハンドルは前のディレクトリのまま
        let read_latest = || {
            use std::io::Read as _;
            let mut text = String::new();
            slot.latest()
                .and_then(|h| h.open_file("a.txt").ok())
                .and_then(|(mut f, _)| f.read_to_string(&mut text).ok())
                .map(|_| text)
        };
        let t = Instant::now();
        while read_latest().as_deref() != Some("DDDD") {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the slot did not follow the root swap: {:?}",
                read_latest()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let s = g.stamp();
        std::fs::write(root.join("a.txt"), b"EEEE").unwrap();
        wait_bump(s, "change in the swapped root");
    }

    /// B-621 の 2 回目: 1 つのファイルのルートの監視は、ファイルのあるディレクトリのルートとして付く（inotify・kqueue・
    /// ReadDirectoryChangesW）。ファイルの `mv` の差し替え・中身の上書きで世代を増やし、ディレクトリそのものの差し替えで
    /// スロットに新しいハンドル（新しいディレクトリと同じ名前）を置き、その後は新しいディレクトリの中の変更が届く。
    /// unix では、名前を同じディレクトリの中のリンクに替えると世代を増やし、次に開くときにリンクの先を開く
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "macos",
        windows
    ))]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn watcher_follows_a_single_file_root_through_its_directory() {
        use std::time::{Duration, Instant};
        let base = tempfile::tempdir().unwrap();
        let data = base.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let path = data.join("robots.txt");
        std::fs::write(&path, b"v1").unwrap();
        let slot = crate::cache::RootSlot::opened_for_test(&path, crate::cache::RootKind::File);
        let Some(g) = register(&path, &slot, 0) else {
            eprintln!("file change notification unavailable; skipping");
            return;
        };
        let wait_bump = |s: Stamp, what: &str| {
            let t = Instant::now();
            while fresh(Some(s), Some(g)) {
                assert!(
                    t.elapsed() < Duration::from_secs(5),
                    "no notification for {what}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let read_latest = || {
            use std::io::Read as _;
            let h = slot.latest()?;
            assert_eq!(h.file_name(), Some("robots.txt"));
            let (mut f, _) = h.open_file("robots.txt").ok()?;
            let mut text = String::new();
            f.read_to_string(&mut text).ok()?;
            Some(text)
        };
        assert_eq!(read_latest().as_deref(), Some("v1"));

        let s = g.stamp();
        std::fs::write(base.path().join("tmp.txt"), b"v2").unwrap();
        std::fs::rename(base.path().join("tmp.txt"), &path).unwrap();
        wait_bump(s, "same-size mv replacement of the file");
        std::thread::sleep(Duration::from_millis(100));

        let s = g.stamp();
        std::fs::write(&path, b"v3").unwrap();
        wait_bump(s, "in-place overwrite of the file");

        // ファイルのあるディレクトリそのものの差し替え
        let next = base.path().join("data.next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(next.join("robots.txt"), b"v4").unwrap();
        let s = g.stamp();
        std::fs::rename(&data, base.path().join("data.old")).unwrap();
        std::fs::rename(&next, &data).unwrap();
        wait_bump(s, "swap of the directory that holds the file");
        let t = Instant::now();
        while read_latest().as_deref() != Some("v4") {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the slot did not follow the directory swap: {:?}",
                read_latest()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let s = g.stamp();
        std::fs::write(&path, b"v5").unwrap();
        wait_bump(s, "in-place overwrite in the swapped directory");

        #[cfg(unix)]
        {
            std::fs::write(data.join("v6.txt"), b"v6").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let s = g.stamp();
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("v6.txt", &path).unwrap();
            wait_bump(s, "the name becoming a link inside the directory");
            assert_eq!(read_latest().as_deref(), Some("v6"));
        }
    }
}
