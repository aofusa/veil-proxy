//! 事前圧縮した兄弟ファイル（`app.js.br`・`app.js.gz`・`app.js.zst`）を探す（F-294。nginx の `gzip_static` /
//! `brotli_static` 相当）。
//!
//! - 兄弟は配信するファイルの名前に拡張子を足したもの。元のファイルと同じルートのハンドルの下で、open_file_cache を
//!   通して開く（B-621）。通常のファイルで、元のファイルより新しいか同じ更新時刻のものだけ使う（古い兄弟で古い内容を
//!   返さない）。
//! - 兄弟が有るか無いかは元のファイル（ルートのハンドルと名前）ごとに表で覚える（open_file_cache と同じ有効期間・監視の世代。
//!   元のファイルの大きさ・更新時刻が変わったら探し直す）。無い兄弟を要求ごとに探さない（offload を増やさない）。
//!   open_file_cache が無効なルートは表を持たず、要求ごとに探す（設定のロード時に警告する）。
//! - 兄弟の検証子は強い ETag（`"<mtime>-<size>-br"`）で、`Content-Encoding` を持つ（`static_response::Validators`）。
//! - F-361: 表のエントリはプロセスに 1 つの共有の表に置き、データプレーンのワーカーは自分の索引（`cache::local`）に参照を
//!   1 つずつ持つ。当たった要求は兄弟の名前・検証子をその参照から借りる（参照カウントに触れない）。兄弟の open_file_cache の
//!   鍵は、元のファイルの鍵のハッシュに兄弟の番号を混ぜた値（要求ごとにハッシュを 1 回だけ求める）。
//!   ワーカーの参照は兄弟ごとに open_file_cache のエントリ（このワーカーの索引の参照）も覚え、使える間は兄弟の
//!   open_file_cache を引き直さない（F-361 の見直し 6）
//! - 有効期間の切れた表のエントリは、探し直した結果で `cached_at` を今にして作り直す（ほかの兄弟は探し直す。F-361 の
//!   見直し 3: 以前は切れた時刻を写し、切れたまま要求ごとに置き換えていた）

use std::cell::Cell;
use std::sync::Arc;
use std::time::SystemTime;

use crate::config::{AcceptedEncoding, CompressionConfig, Precompressed};
use crate::static_response::Validators;

use super::compressed::FileIdent;
use super::root::At;
use super::{CachedFileInfo, FileId, OpenFileCacheConfig, ReadStamp};

/// 選んだ兄弟
pub struct Sibling {
    /// open_file_cache のエントリ（大きさ・共有 fd）
    pub info: CachedFileInfo,
    /// 兄弟の名前と検証子のありか
    src: Source,
    /// 兄弟の番号（`Precompressed::slot`。兄弟の鍵を混ぜるのに使う）
    slot: u8,
}

/// 兄弟の名前（元のファイルと同じルートのハンドルの下。本体を読むときに使う）と検証子（`Content-Encoding` を持つ）のありか
enum Source {
    /// このワーカーの索引の表のエントリ（その番号の兄弟）
    #[cfg(feature = "cache")]
    Local(std::rc::Rc<imp::TableHold>, u8),
    /// 共有の表のエントリ（索引を持たないスレッド）
    #[cfg(feature = "cache")]
    Shared(Arc<imp::Entry>, u8),
    /// 表に無いもの（探した・作り直した）
    Owned {
        rel: Arc<str>,
        validators: Arc<Validators>,
    },
}

impl Sibling {
    /// 兄弟の名前
    #[inline]
    pub fn rel(&self) -> &str {
        match &self.src {
            #[cfg(feature = "cache")]
            Source::Local(e, i) => e.present(*i).0,
            #[cfg(feature = "cache")]
            Source::Shared(e, i) => e.present(*i).0,
            Source::Owned { rel, .. } => rel,
        }
    }

    /// 兄弟の検証子
    #[inline]
    pub fn validators(&self) -> &Validators {
        match &self.src {
            #[cfg(feature = "cache")]
            Source::Local(e, i) => e.present(*i).1,
            #[cfg(feature = "cache")]
            Source::Shared(e, i) => e.present(*i).1,
            Source::Owned { validators, .. } => validators,
        }
    }

    /// 兄弟の名前の鍵（`original` は選んだときの元のファイル。open_file_cache・本体のキャッシュと同じ鍵）
    #[inline]
    pub fn at<'a>(&'a self, original: At<'a>) -> At<'a> {
        sibling_at(original, self.rel(), usize::from(self.slot))
    }

    fn owned(
        info: CachedFileInfo,
        rel: Arc<str>,
        validators: Arc<Validators>,
        slot: usize,
    ) -> Self {
        Self {
            info,
            src: Source::Owned { rel, validators },
            slot: slot as u8,
        }
    }
}

/// この要求に返す兄弟を選ぶ（無ければ None。その場の圧縮か元のファイルを返す）。
///
/// `original` は配信するファイル（インデックス解決後。ルートのハンドルとその下の名前）、`original_validators` はその検証子（更新時刻と型を使う）、
/// `original_id` はどのファイルか、`read` は元のファイルを開く前に読んだルートの監視の世代。
///
/// B-584: 兄弟を開いた後で世代が `read` から進んでいたら（元のファイルを開いてから兄弟を開くまでの間にルートが
/// 差し替わったかもしれない）、兄弟を使わない（元のファイルの経路で返す）。以前は付け替えと重なった要求が、前の
/// リリースの元のファイルの検証子（更新時刻）で新しいリリースの兄弟を返し得た。何も変わっていなければ原子変数の
/// 読み取りが 1 回増えるだけ（syscall は増えない）
#[allow(clippy::too_many_arguments)]
pub async fn select(
    original: At<'_>,
    original_size: u64,
    original_validators: &Validators,
    original_id: FileId,
    read: ReadStamp,
    mime: &str,
    accept_encoding: Option<&[u8]>,
    pre: Precompressed,
    compression: &CompressionConfig,
    ofc: Option<&OpenFileCacheConfig>,
) -> Option<Sibling> {
    let candidates = crate::static_response::precompressed_candidates(
        accept_encoding,
        pre,
        compression,
        mime,
        original_size,
    );
    candidates[0]?;
    let ident =
        super::compressed::file_ident(original_size, original_validators.mtime_secs, original_id);
    for enc in candidates.into_iter().map_while(|e| e) {
        if let Some(s) = imp::lookup(original, ident, original_validators, mime, enc, ofc).await {
            return read.unchanged().then_some(s);
        }
    }
    None
}

/// 兄弟の名前（`original` の名前 + 拡張子。表に無いときだけ作る）
fn sibling_rel(original: At<'_>, enc: AcceptedEncoding) -> Option<Arc<str>> {
    let ext = Precompressed::extension(enc)?;
    let mut p = String::with_capacity(original.rel.len() + ext.len());
    p.push_str(original.rel);
    p.push_str(ext);
    Some(p.into())
}

/// `original` の `enc` の兄弟の名前を `f` に渡す（確保する。本体のキャッシュへ入れる時だけ）
#[cfg(feature = "cache")]
pub(super) fn with_sibling_at(original: At<'_>, enc: AcceptedEncoding, f: impl FnOnce(At<'_>)) {
    if let (Some(rel), Some(slot)) = (sibling_rel(original, enc), Precompressed::slot(enc)) {
        f(sibling_at(original, &rel, slot));
    }
}

/// 兄弟の名前の鍵（元のファイルの鍵のハッシュに兄弟の番号を混ぜる。F-361。`cache` の無いビルドでは使わない）
#[inline]
fn sibling_at<'a>(original: At<'a>, rel: &'a str, slot: usize) -> At<'a> {
    #[cfg(feature = "cache")]
    {
        let h = original.key_hash();
        let h = if h.0 == 0 {
            h
        } else {
            super::local::mix(h, 0x5_1B00 + slot as u64)
        };
        At::with_hash(original.root, rel, h)
    }
    #[cfg(not(feature = "cache"))]
    {
        let _ = slot;
        At::new(original.root, rel)
    }
}

/// 兄弟を開いて使えるか確かめる（通常のファイル・元のファイルより古くない）。元のファイルと同じルートのハンドルの下で開く
async fn probe(
    at: At<'_>,
    original_mtime_secs: Option<u64>,
    ofc: Option<&OpenFileCacheConfig>,
) -> Option<CachedFileInfo> {
    #[cfg(all(test, any(feature = "http2", feature = "http3")))]
    super::test_hooks::count_sibling_open();
    let info = super::get_file_info_with_config(at, ofc).await?;
    usable(&info, original_mtime_secs).then_some(info)
}

fn usable(info: &CachedFileInfo, original_mtime_secs: Option<u64>) -> bool {
    usable_attrs(
        info.is_file,
        info.validators.mtime_secs,
        original_mtime_secs,
    )
}

/// 兄弟に使えるか（通常のファイルで、元のファイルより古くない）
fn usable_attrs(is_file: bool, mtime_secs: Option<u64>, original_mtime_secs: Option<u64>) -> bool {
    if !is_file {
        return false;
    }
    match (original_mtime_secs, mtime_secs) {
        (Some(o), Some(s)) => s >= o,
        // 更新時刻が分からなければ新しさを確かめられないので使わない
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// 試す方式の並び（先頭から詰める。空は「探さない」）
pub(super) type Encodings = [Option<AcceptedEncoding>; 3];

/// 元のファイルを開いたのと同じ仕事の中で見つけた兄弟（B-948）。使うかは [`accept_found`] が決める
pub struct FoundSibling {
    pub encoding: AcceptedEncoding,
    pub file: FoundFile,
    /// 本体。`None` は開いただけ（`file` が fd を持つ。分かれ目は `open_static_file` と同じ）
    pub data: Option<bytes::Bytes>,
}

/// [`FoundSibling`] の属性と fd（offload のスレッドから返せる形）
#[cfg(feature = "cache")]
pub type FoundFile = super::FileEntry;
/// [`FoundSibling`] の属性と fd
#[cfg(not(feature = "cache"))]
pub type FoundFile = CachedFileInfo;

/// `rel` の兄弟を `encodings` の順に開き、最初の使えるもの（元のファイルより古くない通常のファイル）を返す（B-948）。
///
/// `open` は名前を開いて、開いたものと（通常のファイルか, 更新時刻）を返す。`Some(None)` は開けない、`None` は「ここでは
/// ブロックせずに決められない」で、その時はこの関数も `None`。表を見ず・入れない（open_file_cache の無いルートだけが使う）
///
/// 名前はスレッドごとに使い回す領域に作る（兄弟の無い要求で確保しない）
pub(super) fn find_beside<T>(
    rel: &str,
    encodings: Encodings,
    original_mtime_secs: Option<u64>,
    mut open: impl FnMut(&str) -> Option<Option<(T, bool, Option<SystemTime>)>>,
) -> Option<Option<(AcceptedEncoding, T)>> {
    thread_local! {
        static NAME: Cell<String> = const { Cell::new(String::new()) };
    }
    let mut name = NAME.take();
    name.clear();
    name.push_str(rel);
    let mut result = Some(None);
    for enc in encodings.into_iter().map_while(|e| e) {
        let Some(ext) = Precompressed::extension(enc) else {
            continue;
        };
        name.truncate(rel.len());
        name.push_str(ext);
        #[cfg(all(test, any(feature = "http2", feature = "http3")))]
        super::test_hooks::count_sibling_open();
        match open(&name) {
            None => {
                result = None;
                break;
            }
            Some(Some((file, is_file, modified))) => {
                let secs = modified
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                if usable_attrs(is_file, secs, original_mtime_secs) {
                    result = Some(Some((enc, file)));
                    break;
                }
            }
            Some(None) => {}
        }
    }
    NAME.set(name);
    result
}

/// [`find_beside`] の、ブロックし得る版（offload の中で呼ぶ）
pub(super) fn find_beside_blocking(
    root: &super::StaticRoot,
    rel: &str,
    encodings: Encodings,
    original_mtime_secs: Option<u64>,
) -> Option<(AcceptedEncoding, (std::fs::File, std::fs::Metadata))> {
    find_beside(rel, encodings, original_mtime_secs, |name| {
        Some(root.open_file(name).ok().map(|(file, meta)| {
            let (is_file, modified) = (meta.is_file(), meta.modified().ok());
            ((file, meta), is_file, modified)
        }))
    })
    .flatten()
}

fn sibling_validators(
    info: &CachedFileInfo,
    original: &Validators,
    mime: &str,
    enc: AcceptedEncoding,
) -> Arc<Validators> {
    Arc::new(Validators::for_sibling(
        info.file_size,
        info.last_modified,
        original.mtime_secs,
        mime,
        enc,
    ))
}

#[cfg(feature = "cache")]
mod imp {
    use super::*;
    use crate::cache::file_cache::{self, FileEntry};
    use crate::cache::local::{self, Dead, Grave, Held, Hold, Local, LocalAccess, ThisThread};
    use crate::cache::KeyHash;
    use dashmap::mapref::entry::Entry as MapEntry;
    use dashmap::DashMap;
    use once_cell::sync::Lazy;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// 兄弟 1 つの状態
    #[derive(Clone)]
    pub(super) enum Slot {
        /// まだ探していない
        Unknown,
        /// 無い（使えない）
        Absent,
        /// 有る。`size`・`mtime_secs` が変わったら検証子を作り直す
        Present {
            rel: Arc<str>,
            size: u64,
            mtime_secs: Option<u64>,
            validators: Arc<Validators>,
        },
    }

    /// 元のファイル 1 つの兄弟の表（F-361: 共有の表に入れた後は変わらない。兄弟の結果を書き換えるときは、前のものを写した
    /// 新しいエントリに置き換える）
    pub(crate) struct Entry {
        /// 元のファイルの大きさ・更新時刻・どのファイルか（変わったら探し直す）
        ident: FileIdent,
        slots: [Slot; 3],
        cached_at: Instant,
        stamp: Option<crate::cache::watch::Stamp>,
        /// 共有の表のキー
        key: Arc<[u8]>,
        /// 共有の表から除いた（F-361）
        dead: Dead,
    }

    impl Entry {
        /// 番号 `i` の兄弟（`Present` のものだけを [`Sibling`] にする）の名前と検証子
        #[inline]
        pub(super) fn present(&self, i: u8) -> (&str, &Validators) {
            match &self.slots[i as usize] {
                Slot::Present {
                    rel, validators, ..
                } => (rel, validators),
                _ => unreachable!("a sibling refers only to a present slot"),
            }
        }

        #[inline]
        fn fresh(
            &self,
            now: Instant,
            ident: FileIdent,
            ttl: Duration,
            gen: Option<crate::cache::watch::WatchGen>,
        ) -> bool {
            self.ident == ident
                && crate::cache::watch::fresh(self.stamp, gen)
                && now.saturating_duration_since(self.cached_at) < ttl
        }
    }

    /// 共有の表のエントリへの、このワーカーの参照 1 つ（要求には `Rc` で貸す）。兄弟ごとに、その兄弟の open_file_cache の
    /// エントリ（このワーカーの索引と同じ参照）を覚える（F-361 の見直し 6。このスレッドだけが読み書きする）
    pub(crate) struct TableHold {
        e: Arc<Entry>,
        files: [Cell<Option<Rc<Hold<FileEntry>>>>; 3],
        /// 索引から外れた（要求がまだ持っている。覚えたものは手放し、これ以上覚えない。F-361 の 3 回目のレビュー c2-1）
        detached: Cell<bool>,
    }

    impl std::ops::Deref for TableHold {
        type Target = Entry;
        #[inline]
        fn deref(&self) -> &Entry {
            &self.e
        }
    }

    impl TableHold {
        fn new(e: Arc<Entry>) -> Self {
            Self {
                e,
                files: [Cell::new(None), Cell::new(None), Cell::new(None)],
                detached: Cell::new(false),
            }
        }

        /// 試験用: 覚えている兄弟のエントリの数
        #[cfg(test)]
        fn remembered(&self) -> usize {
            self.files
                .iter()
                .filter(|c| {
                    let f = c.take();
                    let some = f.is_some();
                    c.set(f);
                    some
                })
                .count()
        }

        /// 覚えた兄弟のエントリが共有の表から除かれたか
        fn file_dead(&self) -> bool {
            self.files.iter().any(|c| {
                let f = c.take();
                let dead = f.as_ref().is_some_and(|f| f.is_dead());
                c.set(f);
                dead
            })
        }

        /// 覚えた兄弟 `i` のエントリを、引き直さずに使う（使える間だけ。open_file_cache の当たりと同じ確かめ方）
        #[inline]
        fn reuse(
            &self,
            i: usize,
            now: Instant,
            ttl: Duration,
            gen: Option<crate::cache::watch::WatchGen>,
        ) -> Option<CachedFileInfo> {
            let f = self.files[i].take();
            let info = f
                .as_ref()
                .and_then(|rc| file_cache::reuse_local(rc, now, ttl, gen));
            self.files[i].set(f);
            info
        }

        /// 兄弟 `i` の open_file_cache のエントリを覚える（このワーカーの索引の参照のときだけ。この表の参照が索引から外れて
        /// いたら覚えない = 外れた参照を持つ要求の間、fd を持たない）。前に覚えたものは手放す
        fn remember(&self, l: &Local, i: usize, info: &CachedFileInfo) {
            if self.detached.get() {
                return;
            }
            let Some(rc) = info.local_rc() else {
                return;
            };
            if let Some(old) = self.files[i].replace(Some(Rc::clone(rc))) {
                file_cache::retire_handle(l, old);
            }
        }
    }

    /// ワーカーの索引に置くもの（共有の表のエントリへの、このワーカーの参照）
    pub(crate) struct LocalTable(Rc<TableHold>);

    impl Held for LocalTable {
        /// 表のエントリか、覚えた兄弟のエントリが除かれた（覚えたものの fd を持ち続けないよう、見回りが一緒に外す）
        #[inline]
        fn dead(&self) -> bool {
            self.0.e.dead.get() || self.0.file_dead()
        }
        /// 覚えた兄弟のエントリは、要求がまだこの表の参照を持っていても手放す（外れた参照が、その要求の間ほかの兄弟の fd を
        /// 持ち続け、要求の終わりにワーカーで閉じることのないよう。要求が使う兄弟のエントリは、要求が自分の参照を持つ。
        /// c2-1）。表のエントリ（小さい `Arc` の数個）はその場で落とす（プールへ渡さない。c2-4）
        fn retire(self, grave: &mut Grave) {
            match Rc::try_unwrap(self.0) {
                Ok(t) => {
                    for f in t.files {
                        if let Some(rc) = f.into_inner() {
                            file_cache::retire_file(rc, grave);
                        }
                    }
                }
                Err(t) => {
                    t.detached.set(true);
                    for c in &t.files {
                        if let Some(rc) = c.take() {
                            file_cache::retire_file(rc, grave);
                        }
                    }
                }
            }
        }
    }

    /// キーは元のファイルのルートのハンドルの id と名前（B-621）
    static TABLE: Lazy<DashMap<Arc<[u8]>, Arc<Entry>>> = Lazy::new(DashMap::new);
    /// 表にあるエントリの数（入れる側が表の錠の中で上限と比べて足し、除く側が錠の中で引く）
    static COUNT: AtomicUsize = AtomicUsize::new(0);

    /// 引いた表のエントリ（このワーカーの索引の参照か、共有の表の参照）
    enum Found {
        Local(Rc<TableHold>),
        Shared(Arc<Entry>),
    }

    impl Found {
        fn entry(&self) -> &Entry {
            match self {
                Found::Local(e) => e,
                Found::Shared(e) => e,
            }
        }

        fn sibling(self, info: CachedFileInfo, slot_i: usize) -> Sibling {
            let i = slot_i as u8;
            Sibling {
                info,
                src: match self {
                    Found::Local(e) => Source::Local(e, i),
                    Found::Shared(e) => Source::Shared(e, i),
                },
                slot: i,
            }
        }
    }

    /// 表を引く（使える〈元のファイルが同じ・世代・期限〉ものだけ。ワーカーは自分の索引を引き、無ければ共有の表を引いて
    /// 索引に入れる。`limit` は要求のルートの上限〈0 なら索引に入れない〉）
    fn find(
        l: &Local,
        original: At<'_>,
        ident: FileIdent,
        ttl: Duration,
        gen: Option<crate::cache::watch::WatchGen>,
        limit: usize,
    ) -> Option<Found> {
        let now = crate::runtime::time::coarse_now();
        if !l.is_worker() {
            let e = original.with_key(|k| TABLE.get(k).map(|r| Arc::clone(r.value())))?;
            return e.fresh(now, ident, ttl, gen).then_some(Found::Shared(e));
        }
        l.tick(now);
        let h = l.key_of(original);
        let (hit, stale) = {
            let idx = l.siblings.borrow();
            match idx.get(h) {
                Some(t) if original.matches(&t.0.key) => {
                    // 覚えた兄弟のエントリは使うときに確かめる（ここでは表のエントリだけ）
                    if !t.0.e.dead.get() && t.0.fresh(now, ident, ttl, gen) {
                        (Some(Rc::clone(&t.0)), false)
                    } else {
                        (None, true)
                    }
                }
                _ => (None, false),
            }
        };
        if let Some(e) = hit {
            return Some(Found::Local(e));
        }
        if stale {
            // 借用を終えてから手放す（最後の参照ならプールが解放する）
            let old = l.siblings.borrow_mut().remove(h);
            if let Some(old) = old {
                l.retire(old);
            }
        }
        let e = original.with_key(|k| TABLE.get(k).map(|r| Arc::clone(r.value())))?;
        if e.dead.get() || !e.fresh(now, ident, ttl, gen) {
            return None;
        }
        if limit == 0 {
            // このルートは入れない（索引に入れず、ほかのルートの索引も外さない）
            return Some(Found::Shared(e));
        }
        Some(Found::Local(adopt(l, h, e)))
    }

    /// 共有の表のエントリをワーカーの索引に入れる（冷たい経路。索引の上限は open_file_cache と同じプロセス全体の値。
    /// 外したもの・置き換えたものは借用を終えてから手放す）
    fn adopt(l: &Local, h: KeyHash, e: Arc<Entry>) -> Rc<TableHold> {
        let rc = Rc::new(TableHold::new(e));
        let mut out = Vec::new();
        let old = {
            let mut idx = l.siblings.borrow_mut();
            if idx.get(h).is_none() {
                l.make_room(
                    &mut idx,
                    file_cache::index_bound().max(1),
                    u64::MAX,
                    0,
                    &mut out,
                );
            }
            idx.insert(h, LocalTable(Rc::clone(&rc)))
        };
        l.retire_all(old.into_iter().chain(out));
        rc
    }

    /// 入れた表のエントリを、ワーカーなら索引に入れる（次に引く要求が索引で当たる。F-361 の見直し 3）
    fn adopt_stored<L: LocalAccess>(l: L, original: At<'_>, e: Option<Arc<Entry>>, limit: usize) {
        let Some(e) = e else {
            return;
        };
        if limit == 0 {
            return;
        }
        l.with(|l| {
            if l.is_worker() {
                drop(adopt(l, l.key_of(original), e));
            }
        });
    }

    /// 渡した方式の兄弟が全部「無い」と表で分かっているか（引くだけで探さない。有効期間・監視の世代・元のファイルの同一性は
    /// ふつうの引きと同じに確かめる。B-948）
    #[cfg(any(feature = "http2", feature = "http3"))]
    pub(crate) fn known_absent<L: LocalAccess>(
        l: L,
        original: At<'_>,
        ident: FileIdent,
        encodings: super::Encodings,
        ofc: Option<&OpenFileCacheConfig>,
    ) -> bool {
        let Some((ttl, max_entries, watch_gen)) = file_cache::effective_params(ofc) else {
            return false;
        };
        let max_entries = max_entries.min(file_cache::index_bound());
        l.with(|l| find(l, original, ident, ttl, watch_gen, max_entries))
            .is_some_and(|f| {
                encodings.into_iter().map_while(|e| e).all(|enc| {
                    Precompressed::slot(enc)
                        .is_some_and(|i| matches!(f.entry().slots[i], Slot::Absent))
                })
            })
    }

    pub(super) async fn lookup(
        original: At<'_>,
        ident: FileIdent,
        original_validators: &Validators,
        mime: &str,
        enc: AcceptedEncoding,
        ofc: Option<&OpenFileCacheConfig>,
    ) -> Option<Sibling> {
        lookup_in(
            ThisThread,
            original,
            ident,
            original_validators,
            mime,
            enc,
            ofc,
        )
        .await
    }

    /// [`lookup`] の、使う索引を選べる版
    pub(super) async fn lookup_in<L: LocalAccess>(
        l: L,
        original: At<'_>,
        ident: FileIdent,
        original_validators: &Validators,
        mime: &str,
        enc: AcceptedEncoding,
        ofc: Option<&OpenFileCacheConfig>,
    ) -> Option<Sibling> {
        let slot_i = Precompressed::slot(enc)?;
        let Some((ttl, max_entries, watch_gen)) = crate::cache::file_cache::effective_params(ofc)
        else {
            // open_file_cache が無効: 表を持たず毎回探す
            let rel = sibling_rel(original, enc)?;
            let info = probe(
                sibling_at(original, &rel, slot_i),
                original_validators.mtime_secs,
                ofc,
            )
            .await?;
            let validators = sibling_validators(&info, original_validators, mime, enc);
            return Some(Sibling::owned(info, rel, validators, slot_i));
        };

        // 表の上限は open_file_cache と同じく、ルートの値とプロセス全体の値の小さい方（ワーカーの索引はプロセス全体の値。
        // F-361 の見直し 4）
        let max_entries = max_entries.min(file_cache::index_bound());
        // 表を引く（ヒットでは確保しない・共有の参照カウントに触れない）
        let known = l.with(|l| find(l, original, ident, ttl, watch_gen, max_entries));
        let state = known.as_ref().map(|f| match &f.entry().slots[slot_i] {
            Slot::Unknown => None,
            Slot::Absent => Some(None),
            Slot::Present {
                size, mtime_secs, ..
            } => Some(Some((*size, *mtime_secs))),
        });
        match state {
            Some(Some(None)) => return None,
            Some(Some(Some((size, mtime_secs)))) => {
                // 兄弟の名前は表のエントリから借りる（共有の参照カウントに触れない）
                let found = known.expect("the state came from the entry");
                // F-361 の見直し 6: このワーカーが覚えた兄弟のエントリが使えれば、兄弟の open_file_cache を引き直さない
                if let Found::Local(t) = &found {
                    let now = crate::runtime::time::coarse_now();
                    if let Some(info) = t.reuse(slot_i, now, ttl, watch_gen) {
                        if usable(&info, original_validators.mtime_secs)
                            && info.file_size == size
                            && info.validators.mtime_secs == mtime_secs
                        {
                            return Some(found.sibling(info, slot_i));
                        }
                    }
                }
                let probed = {
                    let rel = found.entry().present(slot_i as u8).0;
                    probe(
                        sibling_at(original, rel, slot_i),
                        original_validators.mtime_secs,
                        ofc,
                    )
                    .await
                };
                match probed {
                    Some(info)
                        if info.file_size == size && info.validators.mtime_secs == mtime_secs =>
                    {
                        if let Found::Local(t) = &found {
                            l.with(|l| t.remember(l, slot_i, &info));
                        }
                        return Some(found.sibling(info, slot_i));
                    }
                    Some(info) => {
                        // 兄弟が書き換わった: 検証子を作り直して表を更新する
                        let rel = Arc::<str>::from(found.entry().present(slot_i as u8).0);
                        drop(found);
                        let validators = sibling_validators(&info, original_validators, mime, enc);
                        let stored = store(
                            original,
                            ident,
                            slot_i,
                            Slot::Present {
                                rel: rel.clone(),
                                size: info.file_size,
                                mtime_secs: info.validators.mtime_secs,
                                validators: validators.clone(),
                            },
                            watch_gen,
                            ttl,
                            max_entries,
                        );
                        adopt_stored(l, original, stored, max_entries);
                        return Some(Sibling::owned(info, rel, validators, slot_i));
                    }
                    None => {
                        // 消えた・使えなくなった
                        drop(found);
                        let stored = store(
                            original,
                            ident,
                            slot_i,
                            Slot::Absent,
                            watch_gen,
                            ttl,
                            max_entries,
                        );
                        adopt_stored(l, original, stored, max_entries);
                        return None;
                    }
                }
            }
            Some(None) | None => {}
        }
        drop(known);

        // 探す（表に無い・期限切れ・元のファイルが変わった）
        let stamp = crate::cache::watch::stamp(watch_gen);
        let rel = sibling_rel(original, enc)?;
        let found = probe(
            sibling_at(original, &rel, slot_i),
            original_validators.mtime_secs,
            ofc,
        )
        .await;
        let (slot, ret) = match found {
            Some(info) => {
                let validators = sibling_validators(&info, original_validators, mime, enc);
                (
                    Slot::Present {
                        rel: rel.clone(),
                        size: info.file_size,
                        mtime_secs: info.validators.mtime_secs,
                        validators: validators.clone(),
                    },
                    Some(Sibling::owned(info, rel, validators, slot_i)),
                )
            }
            None => (Slot::Absent, None),
        };
        let stored = store_stamped(
            original,
            ident,
            slot_i,
            slot,
            stamp,
            watch_gen,
            ttl,
            max_entries,
        );
        adopt_stored(l, original, stored, max_entries);
        ret
    }

    fn store(
        original: At<'_>,
        ident: FileIdent,
        slot_i: usize,
        slot: Slot,
        watch_gen: Option<crate::cache::watch::WatchGen>,
        ttl: Duration,
        max_entries: usize,
    ) -> Option<Arc<Entry>> {
        let stamp = crate::cache::watch::stamp(watch_gen);
        store_stamped(
            original,
            ident,
            slot_i,
            slot,
            stamp,
            watch_gen,
            ttl,
            max_entries,
        )
    }

    /// 表に入れる（入れたエントリを返す。入れなかった・入れた後に除いたものは None）
    fn store_stamped(
        original: At<'_>,
        ident: FileIdent,
        slot_i: usize,
        slot: Slot,
        stamp: Option<crate::cache::watch::Stamp>,
        watch_gen: Option<crate::cache::watch::WatchGen>,
        ttl: Duration,
        max_entries: usize,
    ) -> Option<Arc<Entry>> {
        // 退いたハンドル（切り替え・リロードの後）で調べたものは入れない（B-621。その id は掃除済み）
        if !original.root.is_current() {
            return None;
        }
        let stored = store_entry(
            original,
            ident,
            slot_i,
            slot,
            stamp,
            watch_gen,
            ttl,
            max_entries,
        );
        // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（調べている間に切り替え・リロードが退かせて掃除を済ませて
        // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）
        if !original.root.is_current() {
            original.with_key(remove_key);
            return None;
        }
        stored
    }

    /// [`store_stamped`] の本体（表に入れる・前のエントリを写して書き換えたものに置き換える）。数は表の錠の中で上限と
    /// 比べて足す（並行して入れても上限を超えない）。上限に達していれば錠を出て 1 割を除き、1 回だけやり直す。
    ///
    /// 前のエントリの元のファイルが違う・監視の世代が変わった・有効期間〈`ttl`〉が切れたときは、ほかの兄弟の結果を捨てて
    /// `cached_at` を今にする（F-361 の見直し 3: 切れた時刻を写すと、入れたものが初めから切れていて、要求ごとに探して
    /// 置き換えていた）
    fn store_entry(
        original: At<'_>,
        ident: FileIdent,
        slot_i: usize,
        slot: Slot,
        stamp: Option<crate::cache::watch::Stamp>,
        watch_gen: Option<crate::cache::watch::WatchGen>,
        ttl: Duration,
        max_entries: usize,
    ) -> Option<Arc<Entry>> {
        let now = crate::runtime::time::coarse_now();
        let key = original.shared_key();
        let limit = max_entries.max(1);
        let mut evicted = false;
        loop {
            match TABLE.entry(Arc::clone(&key)) {
                MapEntry::Occupied(mut o) => {
                    let cur = o.get();
                    // 同じ元のファイルの表で期限の中なら他の兄弟の結果は残す（世代が変わった・切れたなら捨てる）
                    let (mut slots, e_stamp, cached_at) = if cur.ident != ident
                        || !crate::cache::watch::fresh(cur.stamp, watch_gen)
                        || now.saturating_duration_since(cur.cached_at) >= ttl
                    {
                        ([Slot::Unknown, Slot::Unknown, Slot::Unknown], stamp, now)
                    } else {
                        (cur.slots.clone(), cur.stamp, cur.cached_at)
                    };
                    slots[slot_i] = slot;
                    let new = Arc::new(Entry {
                        ident,
                        slots,
                        cached_at,
                        stamp: e_stamp,
                        key,
                        dead: Dead::default(),
                    });
                    let old = o.insert(Arc::clone(&new));
                    old.dead.set();
                    drop(o);
                    local::note_death();
                    return Some(new);
                }
                MapEntry::Vacant(v) => {
                    if COUNT.fetch_add(1, Ordering::Relaxed) < limit {
                        let mut slots = [Slot::Unknown, Slot::Unknown, Slot::Unknown];
                        slots[slot_i] = slot;
                        let new = Arc::new(Entry {
                            ident,
                            slots,
                            cached_at: now,
                            stamp,
                            key,
                            dead: Dead::default(),
                        });
                        v.insert(Arc::clone(&new));
                        return Some(new);
                    }
                    COUNT.fetch_sub(1, Ordering::Relaxed);
                    drop(v);
                    if evicted {
                        return None;
                    }
                    // 上限: 1 割を捨てる（open_file_cache と同じ考え方。順序は問わない）
                    let drop_n = (max_entries / 10).max(1);
                    let victims: Vec<Arc<[u8]>> = TABLE
                        .iter()
                        .take(drop_n)
                        .map(|e| Arc::clone(e.key()))
                        .collect();
                    for k in victims {
                        remove_key(&k);
                    }
                    evicted = true;
                }
            }
        }
    }

    /// キーのエントリを除く（数は表の錠の中で引き、`dead` を立てる）
    fn remove_key(k: &[u8]) {
        let removed = TABLE.remove_if(k, |_, e| {
            e.dead.set();
            COUNT.fetch_sub(1, Ordering::Relaxed);
            true
        });
        if removed.is_some() {
            local::note_death();
        }
    }

    /// `keep` が偽のエントリを除く
    fn retain(keep: impl Fn(&[u8]) -> bool) {
        let mut killed = false;
        TABLE.retain(|k, e| {
            if keep(k) {
                return true;
            }
            e.dead.set();
            COUNT.fetch_sub(1, Ordering::Relaxed);
            killed = true;
            false
        });
        if killed {
            local::note_death();
        }
    }

    /// 表を空にする（open_file_cache を空にするときに一緒に）
    pub(crate) fn clear() {
        retain(|_| false);
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
    pub(crate) fn sweep_ids(ids: &[u64]) {
        retain(|k| !crate::cache::root::key_has_id(k, ids));
    }

    /// 試験用: 表にあるエントリの数と、数えた数
    #[cfg(test)]
    pub(crate) fn counts() -> (usize, usize) {
        (TABLE.len(), COUNT.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    mod worker_tests {
        use super::*;

        fn worker(seed: u64) -> Local {
            let l = Local::new();
            l.make_worker(seed);
            l
        }

        fn stored(original: At<'_>) -> Option<Arc<Entry>> {
            original.with_key(|k| TABLE.get(k).map(|r| Arc::clone(r.value())))
        }

        /// F-361: ワーカーは表のエントリを自分の索引に入れて使い（要求ごとの複製はこのワーカーの参照カウントだけ）、別の
        /// ワーカーも同じエントリを使う。空にした表のエントリは次に引けば使わず、アイドル点で手放す
        #[test]
        #[serial_test::serial]
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        fn workers_adopt_the_table_entry_and_release_it_at_the_idle_point() {
            clear();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("app.js"), b"console.log(1);").unwrap();
            std::fs::write(dir.path().join("app.js.br"), b"BR").unwrap();
            let meta = std::fs::metadata(dir.path().join("app.js")).unwrap();
            let mime = "application/javascript";
            let validators = Validators::for_file(meta.len(), meta.modified().ok(), mime);
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let original = At::new(&root, "app.js");
            let ofc = OpenFileCacheConfig {
                enabled: Some(true),
                valid_duration_secs: Some(60),
                max_entries: Some(100),
                ..Default::default()
            };
            let ident = crate::cache::compressed::file_ident(
                meta.len(),
                validators.mtime_secs,
                FileId::of(&meta),
            );
            let (w1, w2) = (worker(1), worker(2));
            let pick = |w: &Local| {
                futures::executor::block_on(lookup_in(
                    w,
                    original,
                    ident,
                    &validators,
                    mime,
                    AcceptedEncoding::Brotli,
                    Some(&ofc),
                ))
                .map(|s| (s.rel().to_string(), matches!(s.src, Source::Local(..))))
            };
            let br = |local: bool| Some(("app.js.br".to_string(), local));
            // 1 回目は探して表に入れ、w1 の索引にも入れる（F-361 の見直し 3）
            assert_eq!(pick(&w1), br(false));
            let e = stored(original).unwrap();
            assert_eq!(Arc::strong_count(&e), 3);
            assert_eq!(pick(&w1), br(true));
            assert_eq!(pick(&w1), br(true));
            assert_eq!(Arc::strong_count(&e), 3, "w1 holds one reference");
            assert_eq!(pick(&w2), br(true));
            assert_eq!(Arc::strong_count(&e), 4);

            clear();
            assert!(e.dead.get());
            // w1 は自分の索引の死んだものを使わず探し直す
            assert_eq!(pick(&w1), br(false));
            assert_eq!(Arc::strong_count(&e), 2, "w1 dropped its stale reference");
            w2.sweep_idle();
            assert_eq!(Arc::strong_count(&e), 1, "w2 released it at the idle point");
            clear();
        }

        /// 元のファイル 1 つの試験の材料（`name` と `name.br`）
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        fn fixture(dir: &std::path::Path, name: &str, br: &[u8]) -> (Validators, FileIdent) {
            std::fs::write(dir.join(name), b"console.log(1);").unwrap();
            std::fs::write(dir.join(format!("{name}.br")), br).unwrap();
            let meta = std::fs::metadata(dir.join(name)).unwrap();
            let validators =
                Validators::for_file(meta.len(), meta.modified().ok(), "application/javascript");
            let ident = crate::cache::compressed::file_ident(
                meta.len(),
                validators.mtime_secs,
                FileId::of(&meta),
            );
            (validators, ident)
        }

        fn ofc(ttl: u64, max_entries: usize) -> OpenFileCacheConfig {
            OpenFileCacheConfig {
                enabled: Some(true),
                valid_duration_secs: Some(ttl),
                max_entries: Some(max_entries),
                ..Default::default()
            }
        }

        /// 兄弟の名前と、このワーカーの索引の表から借りたか
        fn pick_in<L: LocalAccess>(
            l: L,
            original: At<'_>,
            ident: FileIdent,
            validators: &Validators,
            ofc: &OpenFileCacheConfig,
        ) -> Option<(String, bool)> {
            futures::executor::block_on(lookup_in(
                l,
                original,
                ident,
                validators,
                "application/javascript",
                AcceptedEncoding::Brotli,
                Some(ofc),
            ))
            .map(|s| (s.rel().to_string(), matches!(s.src, Source::Local(..))))
        }

        /// 有効期間の切れた表のエントリは、探し直した結果で今の時刻のエントリに作り直し、索引にも入れる。次の要求は索引で
        /// 当たり、表のエントリを置き換えず、死んだ数を動かさない（F-361 の見直し 3）
        #[test]
        #[serial_test::serial]
        // 理由付き allow: 単体テストのみ（ホットパス外）。有効期間の経過を待つ
        #[allow(clippy::disallowed_methods)]
        fn an_expired_table_entry_is_renewed_and_the_next_request_is_an_index_hit() {
            clear();
            let dir = tempfile::tempdir().unwrap();
            let (validators, ident) = fixture(dir.path(), "ttl.js", b"BR");
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let original = At::new(&root, "ttl.js");
            let cfg = ofc(1, 100);
            let w = worker(41);
            let pick = || pick_in(&w, original, ident, &validators, &cfg);
            let br = |local: bool| Some(("ttl.js.br".to_string(), local));
            assert_eq!(pick(), br(false));
            assert_eq!(pick(), br(true));
            std::thread::sleep(Duration::from_millis(1100));
            // 切れた: 探し直して作り直す
            assert_eq!(pick(), br(false));
            let renewed = stored(original).unwrap();
            let deaths = local::deaths_noted_here();
            for _ in 0..3 {
                assert_eq!(pick(), br(true), "an index hit after the renewal");
            }
            assert!(Arc::ptr_eq(&stored(original).unwrap(), &renewed));
            assert_eq!(local::deaths_noted_here() - deaths, 0, "no replacement");
            clear();
        }

        /// 2 つの元のファイルの名前のハッシュが索引の同じ位置になっても、引いた名前と違う名前の兄弟の表を返さない（元の
        /// ファイルの同一性が同じでも〈同じファイルへのハードリンク〉。実際に引く関数で。F-361 の見直し 7）
        #[test]
        #[serial_test::serial]
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        fn two_originals_on_one_index_hash_never_return_each_others_siblings() {
            clear();
            let dir = tempfile::tempdir().unwrap();
            let (validators, ident) = fixture(dir.path(), "a.js", b"BR-A");
            std::fs::write(dir.path().join("b.js.br"), b"BR-B").unwrap();
            std::fs::hard_link(dir.path().join("a.js"), dir.path().join("b.js")).unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let h = KeyHash(42);
            let (a, b) = (
                At::with_hash(&root, "a.js", h),
                At::with_hash(&root, "b.js", h),
            );
            let cfg = ofc(60, 100);
            let w = worker(42);
            let pick = |at| pick_in(&w, at, ident, &validators, &cfg).map(|(rel, _)| rel);
            assert_eq!(pick(a).as_deref(), Some("a.js.br"));
            assert_eq!(pick(a).as_deref(), Some("a.js.br"));
            for _ in 0..2 {
                assert_eq!(pick(b).as_deref(), Some("b.js.br"));
                assert_eq!(pick(a).as_deref(), Some("a.js.br"));
            }
            assert_eq!(w.siblings.borrow().len(), 1);
            clear();
        }

        /// ワーカーの索引はルートに共通で、上限はプロセス全体の値（open_file_cache と同じ）。上限の小さいルートの要求は
        /// ほかのルートが入れた表を外さず、上限 0 のルートの要求は索引に入れず、索引を空にもしない（F-361 の見直し 4）
        #[test]
        #[serial_test::serial]
        fn a_route_with_a_small_or_zero_limit_does_not_evict_another_routes_tables() {
            clear();
            let dir = tempfile::tempdir().unwrap();
            let names: Vec<String> = (0..52).map(|i| format!("o{i}.js")).collect();
            let fixtures: Vec<_> = names
                .iter()
                .map(|n| fixture(dir.path(), n, b"BR"))
                .collect();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let (big, small, none) = (ofc(60, 100), ofc(60, 2), ofc(60, 0));
            // 表に入れる（ほかのワーカー）
            let other = worker(43);
            for (n, (v, id)) in names.iter().zip(&fixtures) {
                assert!(pick_in(&other, At::new(&root, n), *id, v, &big).is_some());
            }
            let w = worker(44);
            for (n, (v, id)) in names.iter().zip(&fixtures).take(50) {
                assert_eq!(
                    pick_in(&w, At::new(&root, n), *id, v, &big).map(|(_, l)| l),
                    Some(true)
                );
            }
            assert_eq!(w.siblings.borrow().len(), 50);
            let (v, id) = &fixtures[50];
            assert_eq!(
                pick_in(&w, At::new(&root, &names[50]), *id, v, &small).map(|(_, l)| l),
                Some(true)
            );
            assert_eq!(
                w.siblings.borrow().len(),
                51,
                "the small route evicted nothing"
            );
            let (v, id) = &fixtures[51];
            assert_eq!(
                pick_in(&w, At::new(&root, &names[51]), *id, v, &none).map(|(_, l)| l),
                Some(false)
            );
            assert_eq!(
                w.siblings.borrow().len(),
                51,
                "the zero route left the index alone"
            );
            clear();
        }

        /// ワーカーの表の参照は兄弟の open_file_cache のエントリを覚え、使える間は兄弟の open_file_cache を引き直さない。
        /// 兄弟のエントリが除かれたら覚えたものを使わず、引き直して覚え直す（F-361 の見直し 6）
        #[test]
        #[serial_test::serial]
        fn a_worker_reuses_the_remembered_sibling_handle() {
            clear();
            let dir = tempfile::tempdir().unwrap();
            let (validators, ident) = fixture(dir.path(), "app.js", b"BR");
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let cfg = ofc(60, 100);
            std::thread::scope(|s| {
                s.spawn(|| {
                    local::enter_worker();
                    let original = At::new(&root, "app.js").hashed();
                    let select = || {
                        futures::executor::block_on(lookup_in(
                            ThisThread,
                            original,
                            ident,
                            &validators,
                            "application/javascript",
                            AcceptedEncoding::Brotli,
                            Some(&cfg),
                        ))
                        .unwrap()
                    };
                    let lookups = crate::cache::file_cache::index_lookups_here;
                    drop(select());
                    // 表は索引で当たり、兄弟は open_file_cache の索引で当たる（覚える）
                    let s2 = select();
                    assert!(matches!(s2.src, Source::Local(..)) && s2.info.is_local());
                    drop(s2);
                    for _ in 0..3 {
                        let before = lookups();
                        let s3 = select();
                        assert_eq!(lookups() - before, 0, "the sibling was not looked up again");
                        assert!(s3.info.is_local());
                        assert_eq!(s3.rel(), "app.js.br");
                    }
                    // 兄弟の open_file_cache のエントリを除く: 覚えたものを使わず、引き直して覚え直す
                    let slot = Precompressed::slot(AcceptedEncoding::Brotli).unwrap();
                    crate::cache::file_cache::invalidate_file_cache(sibling_at(
                        original,
                        "app.js.br",
                        slot,
                    ));
                    let before = lookups();
                    let s4 = select();
                    assert!(lookups() - before >= 1, "looked up again");
                    assert!(s4.info.is_local() && !s4.info.stored().unwrap().is_dead());
                    drop(s4);
                    let before = lookups();
                    assert_eq!(select().rel(), "app.js.br");
                    assert_eq!(lookups() - before, 0, "remembered again");
                });
            });
            clear();
        }

        /// 要求がまだ持っている表の参照が索引から外れても、覚えたほかの兄弟のエントリはその場で手放す（外れた参照がその
        /// 要求の間 fd を持ち続け、要求の終わりにワーカーで閉じることのないよう。最後の参照なら中身は FS のプールへ渡す
        /// 側へ移る）。外れた参照には、それ以上覚えない（F-361 の 3 回目のレビュー c2-1）
        #[test]
        #[serial_test::serial]
        // 理由付き allow: 単体テストのみ（ホットパス外）。兄弟のファイルを書く
        #[allow(clippy::disallowed_methods)]
        fn a_table_handle_held_by_a_response_lets_go_of_the_other_siblings_when_it_leaves_the_index(
        ) {
            clear();
            let dir = tempfile::tempdir().unwrap();
            let (validators, ident) = fixture(dir.path(), "app.js", b"BR");
            std::fs::write(dir.path().join("app.js.gz"), b"GZ").unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let cfg = ofc(60, 100);
            std::thread::scope(|s| {
                s.spawn(|| {
                    local::enter_worker();
                    let original = At::new(&root, "app.js").hashed();
                    let select = |enc| {
                        futures::executor::block_on(lookup_in(
                            ThisThread,
                            original,
                            ident,
                            &validators,
                            "application/javascript",
                            enc,
                            Some(&cfg),
                        ))
                        .unwrap()
                    };
                    // 表の参照が br と gz の兄弟のエントリを覚える
                    for enc in [AcceptedEncoding::Brotli, AcceptedEncoding::Gzip] {
                        for _ in 0..2 {
                            drop(select(enc));
                        }
                    }
                    // br の応答が表の参照を持ったまま（送っている途中）
                    let br = select(AcceptedEncoding::Brotli);
                    let Source::Local(t, _) = &br.src else {
                        panic!("the table was an index hit");
                    };
                    let t = Rc::clone(t);
                    assert_eq!(t.remembered(), 2);
                    // gz の兄弟の open_file_cache のエントリが除かれる（有効期限の後の作り直し・上限・配置の変更）
                    let gz_slot = Precompressed::slot(AcceptedEncoding::Gzip).unwrap();
                    let gz_at = sibling_at(original, "app.js.gz", gz_slot);
                    let gz =
                        Arc::downgrade(&file_cache::get_file_cache().stored_entry(gz_at).unwrap());
                    // 渡していないものが無い状態から数える（除く前に空にし、渡すのを止めてから除く）
                    local::release_dead();
                    assert_eq!(local::with(|l| l.graved()), Some(0));
                    let hold = local::HoldReleasesGuard::on();
                    file_cache::invalidate_file_cache(gz_at);
                    local::release_dead();
                    // 表の参照は索引から外れ、覚えたものを手放した。gz のエントリの最後の参照は、このスレッドで閉じずに
                    // 渡す側へ移った（`Arc` は無い）。br の応答が使う兄弟のエントリは、応答が自分の参照を持つ
                    assert_eq!(
                        t.remembered(),
                        0,
                        "the response keeps no other sibling's fd"
                    );
                    assert!(gz.upgrade().is_none(), "the last reference left the Arc");
                    assert_eq!(local::with(|l| l.graved()), Some(1));
                    assert!(br.info.is_local() && !br.info.stored().unwrap().is_dead());
                    // 外れた参照には覚えない
                    let gz_now = select(AcceptedEncoding::Gzip);
                    local::with(|l| t.remember(l, gz_slot, &gz_now.info));
                    assert_eq!(t.remembered(), 0, "a detached handle remembers nothing");
                    drop(gz_now);
                    drop((br, t));
                    drop(hold);
                    local::release_dead();
                    assert_eq!(local::with(|l| l.graved()), Some(0));
                });
            });
            clear();
        }

        /// 上限で並行して入れても、表の件数は上限を超えず、数は表と一致する
        #[test]
        #[serial_test::serial]
        fn the_table_limit_holds_when_threads_insert_at_the_limit_together() {
            const LIMIT: usize = 16;
            clear();
            let dir = tempfile::tempdir().unwrap();
            let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
            let names: Vec<String> = (0..8 * 64).map(|i| format!("o{i}")).collect();
            std::thread::scope(|s| {
                for chunk in names.chunks(64) {
                    let root = &root;
                    s.spawn(move || {
                        for n in chunk {
                            store_entry(
                                At::new(root, n),
                                FileIdent::default(),
                                0,
                                Slot::Absent,
                                None,
                                None,
                                Duration::from_secs(60),
                                LIMIT,
                            );
                        }
                    });
                }
            });
            let (len, count) = counts();
            assert!(len <= LIMIT, "{len} entries");
            assert_eq!(len, count);
            clear();
            assert_eq!(counts(), (0, 0));
        }
    }
}

#[cfg(not(feature = "cache"))]
mod imp {
    use super::*;

    /// `cache` 無効時は表を持たず毎回探す
    pub(super) async fn lookup(
        original: At<'_>,
        _ident: FileIdent,
        original_validators: &Validators,
        mime: &str,
        enc: AcceptedEncoding,
        ofc: Option<&OpenFileCacheConfig>,
    ) -> Option<Sibling> {
        let slot = Precompressed::slot(enc)?;
        let rel = sibling_rel(original, enc)?;
        let info = probe(
            At::new(original.root, &rel),
            original_validators.mtime_secs,
            ofc,
        )
        .await?;
        let validators = sibling_validators(&info, original_validators, mime, enc);
        Some(Sibling::owned(info, rel, validators, slot))
    }
}

#[cfg(all(feature = "cache", any(feature = "http2", feature = "http3")))]
pub(crate) use imp::known_absent;
#[cfg(feature = "cache")]
pub(crate) use imp::{clear, sweep_ids, LocalTable};

/// [`select_to_stream`] が選んだ兄弟
#[cfg(any(feature = "http2", feature = "http3"))]
pub enum SiblingContent {
    /// 本体まで読んだ
    Whole(bytes::Bytes, SiblingHead),
    /// 大きいので開いただけ（[`Sibling::info`] でなく、ここのエントリの fd から塊で読む。F-408）
    Open(CachedFileInfo, SiblingHead),
}

/// 送る兄弟の検証子のありか
#[cfg(any(feature = "http2", feature = "http3"))]
pub enum SiblingHead {
    /// [`select`] が選んだもの
    Selected(Sibling),
    /// 元のファイルを開いた時に見つけたもの（[`accept_found`]。送るのに名前は要らないので、確保して持たない。B-948）
    Found(Arc<Validators>),
}

#[cfg(any(feature = "http2", feature = "http3"))]
impl SiblingHead {
    /// 兄弟の検証子（`Content-Encoding` を持つ）
    #[inline]
    pub fn validators(&self) -> &Validators {
        match self {
            SiblingHead::Selected(s) => s.validators(),
            SiblingHead::Found(v) => v,
        }
    }
}

/// HTTP/2・HTTP/3 用: 兄弟を選んで、小さければ本体まで読み、大きければ開く（F-408。分かれ目は `open_static_file` と同じ）。
/// 開いた後にも世代が `read` から進んでいないかを確かめる（B-584）。HEAD・範囲つき・条件つきの要求では、64 KiB 超の兄弟も開くだけ
/// （B-936）
#[cfg(any(feature = "http2", feature = "http3"))]
#[allow(clippy::too_many_arguments)]
pub async fn select_to_stream(
    original: At<'_>,
    original_size: u64,
    original_validators: &Validators,
    original_id: FileId,
    read: ReadStamp,
    mime: &str,
    sreq: &crate::static_response::StaticRequest<'_>,
    pre: Precompressed,
    compression: &CompressionConfig,
    ofc: Option<&OpenFileCacheConfig>,
    content_cfg: &super::StaticContentCacheConfig,
) -> Option<SiblingContent> {
    let sib = select(
        original,
        original_size,
        original_validators,
        original_id,
        read,
        mime,
        sreq.accept_encoding,
        pre,
        compression,
        ofc,
    )
    .await?;
    let at = sib.at(original);
    // 兄弟の兄弟は無い
    let need = |rel: &str| sreq.body_need(Precompressed::default(), compression, rel);
    match super::open_static_file(at, ofc, content_cfg, need).await? {
        super::StaticFileOutcome::File(info, data)
            if info.file_size == sib.info.file_size
                && data.len() as u64 == info.file_size
                && read.unchanged() =>
        {
            Some(SiblingContent::Whole(data, SiblingHead::Selected(sib)))
        }
        super::StaticFileOutcome::Open(info)
            if info.file_size == sib.info.file_size && read.unchanged() =>
        {
            Some(SiblingContent::Open(info, SiblingHead::Selected(sib)))
        }
        _ => None,
    }
}

/// 元のファイル `info` と同じ仕事で見つけた兄弟を、応答に使う形にする（B-948）。`None` は使わない（元のファイルを返す）: その場の
/// 圧縮の方がよい・元のファイルを開く前からルートが変わった（B-584）・読む間に長さが変わった。
///
/// 見つけた順は [`precompressed_candidates`](crate::static_response::precompressed_candidates) の順で、その場の圧縮との比べが
/// 外すのは並びの後ろだけなので、見つけたものが外れるなら、選べる兄弟はほかに無い
#[cfg(any(feature = "http2", feature = "http3"))]
pub fn accept_found(
    info: &CachedFileInfo,
    read: ReadStamp,
    accept_encoding: Option<&[u8]>,
    pre: Precompressed,
    compression: &CompressionConfig,
    found: FoundSibling,
) -> Option<SiblingContent> {
    let FoundSibling {
        encoding,
        file,
        data,
    } = found;
    let chosen = !compression.enabled
        || crate::static_response::precompressed_candidates(
            accept_encoding,
            pre,
            compression,
            &info.mime_type,
            info.file_size,
        )
        .contains(&Some(encoding));
    if !chosen || !read.unchanged() {
        return None;
    }
    #[cfg(feature = "cache")]
    let file = CachedFileInfo::owned(file);
    if data
        .as_ref()
        .is_some_and(|d| d.len() as u64 != file.file_size)
    {
        return None;
    }
    let validators = sibling_validators(&file, &info.validators, &info.mime_type, encoding);
    let name: Arc<str> = format!("{}.br", info.mime_type).into();
    std::hint::black_box(&name);
    let head = SiblingHead::Found(validators);
    Some(match data {
        Some(d) => SiblingContent::Whole(d, head),
        None => SiblingContent::Open(file, head),
    })
}

#[cfg(all(test, feature = "cache"))]
mod tests {
    use super::*;

    /// 新しいスレッドで動かす（ランタイムの無いスレッドでは offload がその場で動く。`static_file.rs` の試験と同じ）
    fn block_on_fresh_thread<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| s.spawn(f).join().expect("test thread panicked"))
    }

    /// B-584: 元のファイルを開く前に読んだ世代から、兄弟を開いた後までに世代が進んでいたら（ルートが差し替わったかもしれない）
    /// 兄弟を使わない。以前は世代を見ずに兄弟を返したので、付け替えと重なった要求が、前のリリースの元のファイルの検証子で
    /// 新しいリリースの兄弟を返し得た（この試験の 2 回目の選択が兄弟を返した）
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn sibling_is_not_used_when_the_route_changed_after_the_original_was_opened() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("app.js");
        std::fs::write(&original, b"console.log('original');").unwrap();
        std::fs::write(dir.path().join("app.js.br"), b"BROTLI").unwrap();
        let meta = std::fs::metadata(&original).unwrap();
        let mime = "application/javascript";
        let validators = Validators::for_file(meta.len(), meta.modified().ok(), mime);
        let pre = Precompressed::parse(&["br"]).unwrap();
        let compression = CompressionConfig::default();
        let gen = crate::cache::watch::WatchGen::for_test();
        let content = crate::cache::StaticContentCacheConfig {
            watch: true,
            watch_gen: Some(gen),
            ..Default::default()
        };
        let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
        let pick = |read: ReadStamp| {
            block_on_fresh_thread(|| {
                futures::executor::block_on(select(
                    At::new(&root, "app.js"),
                    meta.len(),
                    &validators,
                    FileId::of(&meta),
                    read,
                    mime,
                    Some(b"br"),
                    pre,
                    &compression,
                    None,
                ))
                .map(|s| s.rel().to_string())
            })
        };
        // 何も変わっていなければ兄弟を使う
        let read = ReadStamp::of_route(None, &content);
        assert_eq!(pick(read).as_deref(), Some("app.js.br"));
        // 世代を読んで元のファイルを開いた後、兄弟を開くまでに監視が差し替えを捉えた
        let read = ReadStamp::of_route(None, &content);
        gen.bump_for_test();
        assert_eq!(pick(read), None);
        // 次の要求（差し替えの後に世代を読む）は兄弟を使う
        let read = ReadStamp::of_route(None, &content);
        assert_eq!(pick(read).as_deref(), Some("app.js.br"));
    }
}
