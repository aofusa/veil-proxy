//! # プロキシキャッシュモジュール
//!
//! 頻繁にアクセスされるAPIや静的ファイルのバックエンド負荷を軽減するための
//! キャッシュ機能を提供します。
//!
//! ## 特徴
//!
//! - **インメモリインデックス**: DashMapによるロックフリーな並行アクセス（応答の本文もここに置く）
//! - **ストア**: 同じ `max_memory_size` のルートが 1 つのストアと上限を分け合う（B-494）
//! - **上限**: 入れると上限を超える応答は保存せず、掃除のスレッドが古い順に減らす（B-570）
//! - **Cache-Control対応**: TTL、Vary、ETagのサポート
//!
//! ディスクの層（`disk`。1 つの `disk_path` に 1 つ、層のスレッドがファイルを持つ）はまだデータプレーンで使わない
//! （試験のビルドだけにある。F-355 の第 1 段・第 1b 段）。
//! cache feature が無効の場合、スタブ実装を提供します。
//!
//! ## アーキテクチャ
//!
//! ```text
//! ルートの [route.cache]（CacheConfig.store）──┐
//!                                               ▼
//! ┌─────────────────────────────────────────┐
//! │  CacheManager（上限ごとのストア）       │
//! │  └─ CacheIndex (DashMap)                │← メタデータと本文
//! └─────────────────────────────────────────┘
//! ```
//!
//! ## 使用例
//!
//! ```toml
//! [route.cache]
//! enabled = true
//! max_memory_size = 104857600  # 100MB（このルートのストアの上限。同じ値のルートと分け合う）
//! default_ttl_secs = 300  # 5分
//! ```

// DashMap非依存モジュール（常時コンパイル）
mod config;
mod entry;
mod key;
mod policy;
// F-153・B-621: 静的配信のルートのハンドルの下だけを開く（canonicalize を使わないカーネル封じ込め）。
// `cache` feature の有無どちらでも静的配信自体は成立させる必要があるため常時コンパイル。
pub mod resolve;
// B-621: 静的配信のルートのハンドル（変わらない）・スロット（最新のハンドルと版）・束縛（ワーカーの表の値）
pub mod root;
// F-169: 静的配信の圧縮結果キャッシュ。`cache` feature の有無で内部実装が切り替わる
// （無効時は毎回圧縮のスタブ）ため、モジュール自体は常時コンパイルする
// （content_cache 等と違い `StaticContentCacheConfig` の型名を cfg 分岐なしで
// そのまま `super::StaticContentCacheConfig` として使い回せる）。
pub mod compressed;

// 事前圧縮した兄弟ファイル（`app.js.br` 等）を探す（F-294）
pub mod precompressed;

// 静的ファイルを丸ごと読んでいる量の上限（B-321・B-427。`cache` の有無で同じ）
mod inflight;

// F-361: 静的配信のキャッシュのワーカーごとの索引（共有の表のエントリへの、ワーカーの参照）
#[cfg(feature = "cache")]
pub(crate) mod local;

// DashMap依存モジュール（cache feature 有効時のみ）
#[cfg(feature = "cache")]
mod content_cache;
// プロキシのキャッシュのディスクの層（F-355）。第 1 段・第 1b 段は層の核だけで、試験からしか届かないので、試験のビルドだけで
// コンパイルする（`allow(dead_code)` を使わず、公開もしない）。第 2 段で Linux のデータプレーンへ配線するときに `test` を外す
#[cfg(all(test, feature = "cache", target_os = "linux"))]
mod disk;
#[cfg(feature = "cache")]
mod file_cache;
#[cfg(feature = "cache")]
mod index;
#[cfg(feature = "cache")]
mod manager;
#[cfg(feature = "cache")]
mod memory;
#[cfg(feature = "cache")]
mod revalidation;
// FreeBSD: 静的コンテンツキャッシュの本体を共有メモリに置き、h2c の DATA を sendfile(2) で送る（v0.8.0）
#[cfg(all(feature = "cache", target_os = "freebsd"))]
pub(crate) mod shm;
// F-272: 静的配信のキャッシュをディスクの変更に追従させる（通知 + 世代番号）
#[cfg(feature = "cache")]
pub mod watch;
// B-65: 静的配信のメタデータ+本体を1回のoffloadで取得する複合API。file_cache/content_cache
// の両方に依存するため cache feature 有効時のみコンパイルする。
#[cfg(feature = "cache")]
mod static_file;

// 常時公開 (DashMap 不要)
pub use config::{CacheConfig, CacheStoreRef, STALE_IF_ERROR_SECS, STALE_WHILE_REVALIDATE_SECS};
pub use entry::{CacheEntry, CacheStorage};
pub use key::{init_key_seed, CacheKey};
pub use policy::{CacheControl, CachePolicy, VaryResult};

pub use root::{At, RootBinding, RootKind, RootRef, RootSlot, StaticRoot};

/// 静的配信のキャッシュのワーカーの索引の鍵（ルートのハンドルの id と名前のハッシュ。スレッドごとの種で求め、そのスレッドの
/// 中だけで使う。F-361）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyHash(pub(crate) u64);

// cache feature 有効時のみ公開
#[cfg(feature = "cache")]
pub use content_cache::{
    clear as clear_content_cache, configure_global_static_content_cache,
    configure_static_index_bounds, effective_static_content_cache_config,
    get_cached as get_cached_content_cache, hits as content_cache_hits,
    insert_bytes as insert_content_cache_bytes, invalidate as invalidate_content_cache,
    len as content_cache_len, misses as content_cache_misses, static_file_cache_watch_enabled,
    StaticContentCacheConfig, StaticContentCacheRouteConfig,
};
#[cfg(all(test, feature = "cache"))]
pub(crate) use file_cache::global_max_entries as open_file_cache_global_max_entries;
#[cfg(feature = "cache")]
pub use file_cache::{
    configure_global_open_file_cache, get_file_cache, get_file_info_with_config,
    invalidate_file_cache, open_file_cache_watch_enabled, CachedFileInfo, FileEntry, OpenFileCache,
    OpenFileCacheConfig,
};
#[cfg(feature = "cache")]
pub use index::CacheIndex;
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) use inflight::exhaust_worker_stream_budget;

/// 試験用: 静的配信の読みを失敗させる・事前圧縮の兄弟を開いた回数と待たずに読む口を呼んだ回数を数える（どれもこのスレッドだけ。
/// ランタイムの無いスレッドでは offload もその場で動く）
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) mod test_hooks {
    use std::cell::Cell;
    thread_local! {
        static UNREADABLE: Cell<Option<u64>> = const { Cell::new(None) };
        static SIBLING_OPENS: Cell<u32> = const { Cell::new(0) };
        #[cfg(feature = "cache")]
        static WORKER_READS: Cell<u32> = const { Cell::new(0) };
    }

    /// この大きさのファイルの全体の読みを失敗させる
    pub(crate) fn fail_reads_of(len: Option<u64>) {
        UNREADABLE.set(len);
    }

    pub(super) fn unreadable(len: u64) -> bool {
        UNREADABLE.get() == Some(len)
    }

    pub(super) fn count_sibling_open() {
        SIBLING_OPENS.set(SIBLING_OPENS.get() + 1);
    }

    /// 事前圧縮の兄弟を開いた（開こうとした）回数
    pub(crate) fn sibling_opens() -> u32 {
        SIBLING_OPENS.get()
    }

    #[cfg(all(target_os = "linux", feature = "cache"))]
    pub(super) fn count_worker_read() {
        WORKER_READS.set(WORKER_READS.get() + 1);
    }

    /// 旗の無いスレッドで `path` を丸ごと返す時に数えるはずの `worker_reads`。イメージのビルドが使う overlayfs のように、
    /// ファイルシステムが待たない読みを受け付けるとは限らないので、その場で 1 回読んで決める（旗はスレッドごとなので、使い捨ての
    /// スレッドで読んで呼び出し側を汚さない）。読めれば 1、受け付けなければ 0（旗の有無で差が出ないので、空振りでないことは
    /// 確かめられない）、Linux 以外は 0。どちらとも決まらなければ（ページキャッシュに無い）`None`
    #[cfg(feature = "cache")]
    // 理由付き allow: テストのフィクスチャを開くだけ（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn expected_worker_reads(path: &std::path::Path) -> Option<u32> {
        #[cfg(target_os = "linux")]
        {
            let probe = || {
                let file = std::fs::File::open(path).expect("probe file opens");
                let len = file.metadata().expect("probe file has attributes").len();
                let len = usize::try_from(len).expect("probe file is small");
                if crate::runtime::io::read_cached_exact(&file, len).is_some() {
                    Some(1)
                } else if crate::runtime::io::read_cached_unsupported() {
                    Some(0)
                } else {
                    eprintln!("probe: not in the page cache, the worker read is not checked");
                    None
                }
            };
            std::thread::scope(|s| s.spawn(probe).join().expect("probe thread panicked"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Some(0)
        }
    }

    /// ワーカーの上の待たない読み（本体のバッファを確保する口）を呼んだ回数。Linux 以外は常に 0
    #[cfg(feature = "cache")]
    pub(crate) fn worker_reads() -> u32 {
        WORKER_READS.get()
    }
}
#[cfg(all(test, unix, feature = "http3"))]
pub(crate) use inflight::worker_stream_held;
#[cfg(feature = "http3")]
pub(crate) use inflight::WHOLE_READ_MAX;
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) use inflight::{add_stream_workers, read_midsize_file, STREAM_WHOLE_MAX};
#[cfg(any(feature = "http2", feature = "http3"))]
pub use inflight::{read_whole_file, WholeReadError};
#[cfg(feature = "cache")]
pub use manager::{
    live_stores, purge_stores, store_for, take_eviction_request, CacheManager, CacheStats,
    StoreLimits,
};
#[cfg(feature = "cache")]
pub use memory::MemoryCache;
#[cfg(feature = "cache")]
pub use revalidation::{
    active_revalidations, collapsed_request_count, finish_revalidation, try_start_revalidation,
};
#[cfg(all(feature = "cache", any(feature = "http2", feature = "http3")))]
pub use static_file::open_static_file;
#[cfg(feature = "cache")]
pub use static_file::{get_static_file_with_content, StaticFileOutcome};

// ====================
// cache feature 無効時のスタブ実装
// ====================

/// キャッシュ統計情報（スタブ）
#[cfg(not(feature = "cache"))]
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    pub entries: usize,
    pub memory_usage: usize,
    pub disk_usage: u64,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
    pub uptime_secs: u64,
}

/// キャッシュマネージャー（スタブ）
#[cfg(not(feature = "cache"))]
pub struct CacheManager;

#[cfg(not(feature = "cache"))]
impl CacheManager {
    pub fn stats(&self) -> CacheStats {
        CacheStats::default()
    }
    pub fn get(&self, _key: &CacheKey) -> Option<std::sync::Arc<CacheEntry>> {
        None
    }
    pub fn get_stale(
        &self,
        _key: &CacheKey,
        _max_stale_secs: u64,
    ) -> Option<std::sync::Arc<CacheEntry>> {
        None
    }
    pub async fn store_async(
        self: &std::sync::Arc<Self>,
        _route: &CacheConfig,
        _key: CacheKey,
        _status: u16,
        _hdrs: Vec<(Box<[u8]>, Box<[u8]>)>,
        _body: Vec<u8>,
        _vary: Option<Vec<String>>,
    ) -> Option<&'static str> {
        None
    }
    pub fn invalidate(&self, _key: &CacheKey) {}
}

/// open file cache 設定（cache feature 無効時）
#[cfg(not(feature = "cache"))]
#[derive(Clone, Debug, serde::Deserialize)]
pub struct OpenFileCacheConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, rename = "valid_duration_secs")]
    pub valid_duration_secs: Option<u64>,
    #[serde(default, rename = "max_entries")]
    pub max_entries: Option<usize>,
    /// F-272: `cache` 無効時はキャッシュが無いので常に最新（キーだけ受け付ける）
    #[serde(default)]
    pub watch: Option<bool>,
}

/// ファイルのどの版か（どのファイルか・大きさ・更新時刻）。静的コンテンツキャッシュの本体は、応答のヘッダ（`Content-Length`・
/// 検証子）を作った open_file_cache のエントリと同じ版のときだけ使う（B-349。2 つのキャッシュは別々に期限が切れるので、差し替えの
/// 後は違う版を持つことがある）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    pub id: FileId,
}

/// どのファイルか（装置と inode の番号）。
///
/// B-546: 大きさと更新時刻が同じでも、別のファイルを同じ版とみなさない。`path` のシンボリックリンクを付け替えた先の
/// 同じ名前のファイルは、大きさと更新時刻が前のリリースと同じことがある（同じ時刻に作ったリリース・更新時刻を揃える
/// 再現可能なビルド）。版を大きさと更新時刻だけで比べると、前のファイルの fd（B-348）・本体（B-496）を引き継ぎ、
/// 監視が付け替えを捉えた後も前のリリースの中身を返し続けた。inode の番号を取れない OS（Windows）は 0 のまま
/// （大きさと更新時刻だけで比べる。以前と同じ）
///
/// B-624: 変更時刻（ctime。秒とナノ秒）も持つ。ext4 等は消したファイルの inode の番号をすぐ次に作るファイルに使うので、
/// 消して同じ名前で作り直したファイル（`rm a.js && cp -p new.js a.js`）は、大きさと更新時刻が同じなら装置と inode まで
/// 前のファイルと同じになった。変更時刻は利用者が戻せない（作った時・属性を変えた時にカーネルが今の時刻にする）ので、
/// 作り直したファイルは別のファイルになる。値は開いたときの `fstat`・`statx` の結果にあり、syscall は増えない。
/// Windows は変更時刻の代わりに作成時刻（FILETIME）を持つ（NTFS は同じ名前を 15 秒の中で作り直すと前の作成時刻を
/// 引き継ぐので、その間の作り直しは見分けない）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
    /// 変更時刻の秒（unix の `st_ctime`。Windows は作成時刻の FILETIME〈100 ns 単位〉）
    changed_secs: i64,
    /// 変更時刻のナノ秒（unix の `st_ctime_nsec`。Windows は 0）
    changed_nsecs: u32,
}

impl FileId {
    /// 開いたファイルの属性から
    #[inline]
    pub fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                changed_secs: meta.ctime(),
                changed_nsecs: meta.ctime_nsec() as u32,
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                changed_secs: meta.creation_time() as i64,
                ..Self::default()
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = meta;
            Self::default()
        }
    }

    /// テスト用: inode の番号だけを決めた値
    #[cfg(all(test, feature = "cache"))]
    pub(crate) fn for_test(ino: u64) -> Self {
        Self {
            ino,
            ..Self::default()
        }
    }

    /// `statx(2)` の値から（[`Self::of`] と同じ値になるよう、装置の番号は `st_dev` と同じ形に組み立てる。変更時刻は
    /// `stx_ctime`）
    #[cfg(target_os = "linux")]
    #[inline]
    pub fn from_statx(
        dev_major: u32,
        dev_minor: u32,
        ino: u64,
        changed_secs: i64,
        changed_nsecs: u32,
    ) -> Self {
        Self {
            dev: libc::makedev(dev_major, dev_minor),
            ino,
            changed_secs,
            changed_nsecs,
        }
    }
}

// B-584: 静的配信の要求が本文を読む前に読む、ルートの監視の世代。以前は圧縮結果のキャッシュが本文を読んだ後に世代を
// 読んでいたので、差し替えと重なった要求が古い本文の圧縮結果を新しい世代で残し得た。事前圧縮の兄弟を使うかの確かめ
// （元のファイルを開く前から兄弟を開いた後までに世代が進んでいないか）にも使う
/// The watch generation of a static route, read before a file of the route is opened or read. It is empty when the
/// route is not watched (`watch = true`), and always empty without the `cache` feature.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadStamp {
    #[cfg(feature = "cache")]
    pub(crate) stamp: Option<watch::Stamp>,
}

impl ReadStamp {
    /// Reads the generation of the route that uses these cache settings (one atomic load when the route is watched;
    /// both caches of a route share one generation).
    #[inline]
    pub fn of_route(ofc: Option<&OpenFileCacheConfig>, content: &StaticContentCacheConfig) -> Self {
        #[cfg(feature = "cache")]
        {
            Self {
                stamp: watch::stamp(content.watch_gen.or_else(|| ofc.and_then(|c| c.watch_gen))),
            }
        }
        #[cfg(not(feature = "cache"))]
        {
            let _ = (ofc, content);
            Self {}
        }
    }

    /// The same as [`Self::of_route`], from the route's `[route.static_file_cache]` settings (without merging the
    /// global settings).
    #[inline]
    pub fn of_route_config(
        ofc: Option<&OpenFileCacheConfig>,
        content: Option<&StaticContentCacheRouteConfig>,
    ) -> Self {
        #[cfg(feature = "cache")]
        {
            Self {
                stamp: watch::stamp(
                    content
                        .and_then(|c| c.watch_gen)
                        .or_else(|| ofc.and_then(|c| c.watch_gen)),
                ),
            }
        }
        #[cfg(not(feature = "cache"))]
        {
            let _ = (ofc, content);
            Self {}
        }
    }

    /// Whether the route has not been switched or changed since the generation was read (always true for a route
    /// that is not watched).
    #[inline]
    pub fn unchanged(self) -> bool {
        #[cfg(feature = "cache")]
        {
            self.stamp.is_none_or(watch::Stamp::current)
        }
        #[cfg(not(feature = "cache"))]
        {
            true
        }
    }
}

/// キャッシュされたファイル情報（スタブ）
#[cfg(not(feature = "cache"))]
#[derive(Clone, Debug)]
pub struct CachedFileInfo {
    pub file_size: u64,
    pub mime_type: std::sync::Arc<str>,
    pub last_modified: Option<std::time::SystemTime>,
    pub validators: std::sync::Arc<crate::static_response::Validators>,
    pub is_file: bool,
    file_id: FileId,
    /// 開いた fd（通常ファイルのみ。HTTP/1.1 はこの fd で送る。B-621: 名前で開き直さない）
    shared_file: Option<std::sync::Arc<std::fs::File>>,
}

#[cfg(not(feature = "cache"))]
impl CachedFileInfo {
    /// 開いたファイルの属性から（MIME は要求の名前 `rel` から決める。B-621）
    fn from_attrs(
        rel: &str,
        len: u64,
        modified: Option<std::time::SystemTime>,
        is_file: bool,
        file_id: FileId,
        file: Option<std::fs::File>,
    ) -> Self {
        let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
            mime_guess::from_path(rel).first_or_octet_stream().as_ref(),
        );
        Self {
            file_size: len,
            validators: crate::static_response::Validators::shared_for_file(
                len, modified, &mime_type,
            ),
            mime_type,
            last_modified: modified,
            is_file,
            file_id,
            shared_file: file.filter(|_| is_file).map(std::sync::Arc::new),
        }
    }

    pub fn last_modified_rfc7231(&self) -> Option<String> {
        None
    }

    /// このエントリの版
    #[inline]
    pub fn version(&self) -> FileVersion {
        FileVersion {
            len: self.file_size,
            modified: self.last_modified,
            id: self.file_id,
        }
    }

    /// 開いた fd（通常ファイルのみ）
    #[inline]
    pub fn shared_file(&self) -> Option<&std::sync::Arc<std::fs::File>> {
        self.shared_file.as_ref()
    }

    /// HTTP/1.1 が送る fd（通常のファイルだけ。`cache` 版と同じ形）
    #[inline]
    pub fn io_file(&self) -> Option<crate::runtime::io::File> {
        self.shared_file
            .as_ref()
            .map(|f| crate::runtime::io::File::from_shared(std::sync::Arc::clone(f)))
    }
    pub fn is_valid(&self, _max_age: std::time::Duration) -> bool {
        false
    }
    pub fn etag(&self) -> Option<String> {
        None
    }
}

#[cfg(not(feature = "cache"))]
pub fn configure_global_open_file_cache(
    _enabled: bool,
    _valid_duration_secs: u64,
    _max_entries: usize,
) {
}

#[cfg(not(feature = "cache"))]
pub fn get_file_cache() -> Option<std::sync::Arc<()>> {
    None
}

/// ファイル情報取得（`cache` feature 無効時）
///
/// キャッシュは持たないが、静的ファイル配信（SendFile）はどの feature 構成でも成立させる必要があるため、ここで
/// **キャッシュせず** にルートのハンドルの下の名前を開く（開いた fd を配信に使う）。経路と属性がカーネルのキャッシュに
/// あれば（Linux）ワーカーの上で、無ければ `runtime::offload` の専用ワーカースレッドで開く（`cache` 有効時の
/// `fetch_file_info` と同じ設計）。
#[cfg(not(feature = "cache"))]
pub async fn get_file_info_with_config(
    at: At<'_>,
    _config: Option<&OpenFileCacheConfig>,
) -> Option<CachedFileInfo> {
    #[cfg(target_os = "linux")]
    if let Some(res) = at.root.open_cached(at.rel) {
        let (file, st) = res.ok()?;
        return Some(CachedFileInfo::from_attrs(
            at.rel,
            st.len,
            st.modified,
            st.is_file,
            st.id,
            Some(file),
        ));
    }
    let (root, rel) = at.owned();
    let info = crate::runtime::offload::offload(move || {
        let (file, meta) = root.open_file(&rel).ok()?;
        Some(CachedFileInfo::from_attrs(
            &rel,
            meta.len(),
            meta.modified().ok(),
            meta.is_file(),
            FileId::of(&meta),
            Some(file),
        ))
    })
    .await;
    info
}

/// B-65 続き: `cache` feature 無効時の解決結果（`feature = "cache"` 版の
/// `static_file::StaticFileOutcome` と同じ形。`CachedFileInfo` の実体が feature ごとに
/// 別定義のため、このスタブ側にも別途定義する）。
#[cfg(not(feature = "cache"))]
pub enum StaticFileOutcome {
    /// 通常ファイル: メタデータ + 本体。
    File(CachedFileInfo, bytes::Bytes),
    /// 1 単位（256 KiB）より大きい（か、丸ごと読む枠が尽きている・本体が要らないかもしれない要求の 64 KiB 超の）通常ファイル:
    /// メタデータだけ（必ず開いた fd を持つ。F-408・B-932・B-936）。`open_static_file` だけが返す
    Open(CachedFileInfo),
    /// `File` と同じで、受ける方式の事前圧縮の兄弟が無いことも確かめた（B-948）。`open_static_file` だけが返す
    Alone(CachedFileInfo, bytes::Bytes),
    /// `Open` と同じで、返す候補の兄弟も同じ仕事の中で開いた（B-948）。`open_static_file` だけが返す
    Sibling(CachedFileInfo, Box<precompressed::FoundSibling>),
    /// ディレクトリだった: index 解決が必要（本体は読んでいない）。
    Directory(CachedFileInfo),
    /// 読み込みの上限に達した（503 相当。B-321）
    Busy,
}

/// `cache` の無いビルドの静的配信の本体の読み込み。読む量はプロセス全体の上限（`cache` 版と同じ）に対して予約し、
/// 達していれば `Busy`（503）を返す。予約は本文を送り終えて落とすまで持つ
// B-427: 以前は数えておらず、HTTP/2・HTTP/3 で大きなファイルを多数のストリームから同時に要求すると、ストリームごとに
// 丸ごと読み込んで受信窓の閉じた相手を待つ間メモリに置いた
#[cfg(not(feature = "cache"))]
fn read_whole_charged<const STREAM: bool>(
    root: &StaticRoot,
    rel: &str,
    file: std::fs::File,
    mut info: CachedFileInfo,
    whole: Option<inflight::WholeRead>,
) -> Option<StaticFileOutcome> {
    // キャッシュが無いので、どの大きさもキャッシュに入らない（上限 0）
    let mut look = None;
    let mode = inflight::read_mode::<STREAM>(info.file_size, 0, || {
        let (budget, siblings) = whole?;
        look = siblings[0].map(|_| (budget, siblings));
        Some(budget)
    });
    let reserved = match mode {
        inflight::ReadMode::Whole(reserved) => reserved,
        inflight::ReadMode::Open => {
            info.shared_file = Some(std::sync::Arc::new(file));
            return Some(StaticFileOutcome::Open(info));
        }
        inflight::ReadMode::Busy => return Some(StaticFileOutcome::Busy),
    };
    let Some((budget, siblings)) = look else {
        let data = read_to_bytes(file, info.file_size)?;
        return Some(StaticFileOutcome::File(
            info,
            inflight::charge(data, reserved),
        ));
    };
    // B-948: 事前圧縮の兄弟を同じ仕事の中で探し、無ければ元のファイルを、有れば兄弟を読む
    let mtime = info.validators.mtime_secs;
    let Some((encoding, (sib, meta))) =
        precompressed::find_beside_blocking(root, rel, siblings, mtime)
    else {
        let data = read_to_bytes(file, info.file_size)?;
        return Some(StaticFileOutcome::Alone(
            info,
            inflight::charge(data, reserved),
        ));
    };
    drop(reserved);
    info.shared_file = Some(std::sync::Arc::new(file));
    let (len, modified, id) = (meta.len(), meta.modified().ok(), FileId::of(&meta));
    // 型は元のファイルの名前から決める（兄弟の応答の型は元のファイルの型）
    let mut entry = CachedFileInfo::from_attrs(rel, len, modified, true, id, None);
    let data = match inflight::read_mode::<true>(len, 0, || Some(budget)) {
        inflight::ReadMode::Whole(reserved) => match read_to_bytes(sib, len) {
            Some(data) => Some(inflight::charge(data, reserved)),
            // 兄弟が読めない: 開いただけにして、呼び出し側に任せる
            None => return Some(StaticFileOutcome::Open(info)),
        },
        // `STREAM` の `read_mode` は `Busy` を返さない
        inflight::ReadMode::Open | inflight::ReadMode::Busy => {
            entry.shared_file = Some(std::sync::Arc::new(sib));
            None
        }
    };
    let found = precompressed::FoundSibling {
        encoding,
        file: entry,
        data,
    };
    Some(StaticFileOutcome::Sibling(info, Box::new(found)))
}

/// 開いたファイルの全体（大きさは `len`）を読む（offload の中で呼ぶ）
#[cfg(not(feature = "cache"))]
fn read_to_bytes(mut file: std::fs::File, len: u64) -> Option<bytes::Bytes> {
    use std::io::Read;
    #[cfg(all(test, any(feature = "http2", feature = "http3")))]
    if test_hooks::unreadable(len) {
        return None;
    }
    let mut buf: Vec<u8> = Vec::with_capacity(len as usize);
    file.read_to_end(&mut buf).ok()?;
    Some(bytes::Bytes::from(buf))
}

/// B-65: `cache` feature 無効時のスタブ版 `get_static_file_with_content`。キャッシュは持たないため、毎回 1 回の offload
/// で、ルートのハンドルの下の名前を開いて同じ fd から属性と本体を読む（設定引数はキャッシュが無いため無視する）
#[cfg(not(feature = "cache"))]
pub async fn get_static_file_with_content(
    at: At<'_>,
    _ofc: Option<&OpenFileCacheConfig>,
    _content_cfg: &StaticContentCacheConfig,
) -> Option<StaticFileOutcome> {
    load_static_file::<false>(at, None).await
}

/// [`get_static_file_with_content`] の、大きいファイルを塊で送る呼び出し側の版（`cache` 版と同じ。F-408）
#[cfg(all(not(feature = "cache"), any(feature = "http2", feature = "http3")))]
pub async fn open_static_file(
    at: At<'_>,
    _ofc: Option<&OpenFileCacheConfig>,
    _content_cfg: &StaticContentCacheConfig,
    need: impl Fn(&str) -> crate::static_response::BodyNeed,
) -> Option<StaticFileOutcome> {
    use crate::static_response::BodyNeed;
    let siblings = match need(at.rel) {
        BodyNeed::Unlikely => None,
        BodyNeed::Likely => Some(Default::default()),
        BodyNeed::UnlessSibling(s) => Some(s),
    };
    // B-932: 枠はこのワーカーのもの（offload のスレッドのものではない）
    let whole = siblings.map(|s| (inflight::worker_stream_budget(), s));
    load_static_file::<true>(at, whole).await
}

/// [`get_static_file_with_content`] と `open_static_file`（`STREAM`）の本体
#[cfg(not(feature = "cache"))]
async fn load_static_file<const STREAM: bool>(
    at: At<'_>,
    whole: Option<inflight::WholeRead>,
) -> Option<StaticFileOutcome> {
    let (root, rel) = at.owned();
    let outcome = crate::runtime::offload::offload(move || {
        let (file, meta) = root.open_file(&rel).ok()?;
        let info = CachedFileInfo::from_attrs(
            &rel,
            meta.len(),
            meta.modified().ok(),
            meta.is_file(),
            FileId::of(&meta),
            None,
        );
        if !info.is_file {
            return Some(StaticFileOutcome::Directory(info));
        }
        read_whole_charged::<STREAM>(&root, &rel, file, info, whole)
    })
    .await;
    outcome
}

#[cfg(not(feature = "cache"))]
pub fn invalidate_file_cache(_at: At<'_>) {}

// ====================
// 静的コンテンツキャッシュ（F-146）スタブ（cache feature 無効時）
// ====================
//
// `cache` feature が無いビルドではキャッシュ本体（DashMap）を持たず、常に
// オフロード経由の直接読み込みへフォールバックする（`get_file_info_with_config`
// の無効時挙動と同じ設計：キャッシュしないだけで、静的配信自体は成立させる）。

/// 静的コンテンツキャッシュのグローバル設定（`cache` feature 無効時のスタブ）。
#[cfg(not(feature = "cache"))]
#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct StaticContentCacheConfig {
    pub enabled: bool,
    pub valid_duration_secs: u64,
    pub max_entries: usize,
    pub max_file_size_bytes: u64,
    pub max_total_bytes: u64,
    pub revalidate_mtime: bool,
    pub watch: bool,
}

/// ルートごとの静的コンテンツキャッシュ上書き設定（`cache` feature 無効時のスタブ）。
#[cfg(not(feature = "cache"))]
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct StaticContentCacheRouteConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub valid_duration_secs: Option<u64>,
    #[serde(default)]
    pub max_entries: Option<usize>,
    #[serde(default)]
    pub max_file_size_bytes: Option<u64>,
    #[serde(default)]
    pub max_total_bytes: Option<u64>,
    #[serde(default)]
    pub revalidate_mtime: Option<bool>,
    #[serde(default)]
    pub watch: Option<bool>,
}

#[cfg(not(feature = "cache"))]
pub fn configure_global_static_content_cache(_cfg: &StaticContentCacheConfig) {}

#[cfg(not(feature = "cache"))]
pub fn configure_static_index_bounds<'a>(
    _global: &StaticContentCacheConfig,
    _routes: impl IntoIterator<Item = &'a StaticContentCacheRouteConfig>,
) {
}

#[cfg(not(feature = "cache"))]
pub fn effective_static_content_cache_config(
    _route: Option<&StaticContentCacheRouteConfig>,
) -> StaticContentCacheConfig {
    StaticContentCacheConfig::default()
}

/// `cache` feature 無効時のスタブ: キャッシュ本体が無いため常に `None`
/// （呼び出し元はミス扱いとして自前で読み込みへフォールバックする）。
#[cfg(not(feature = "cache"))]
pub async fn get_cached_content_cache(
    _at: At<'_>,
    _cfg: &StaticContentCacheConfig,
    _version: FileVersion,
) -> Option<bytes::Bytes> {
    None
}

/// `cache` feature 無効時のスタブ: キャッシュ本体が無いため何もしない。
#[cfg(not(feature = "cache"))]
pub fn insert_content_cache_bytes(
    _at: At<'_>,
    _data: bytes::Bytes,
    _cfg: &StaticContentCacheConfig,
    _version: FileVersion,
) {
}

#[cfg(not(feature = "cache"))]
pub fn invalidate_content_cache(_at: At<'_>) {}

#[cfg(not(feature = "cache"))]
pub fn clear_content_cache() {}

#[cfg(not(feature = "cache"))]
pub fn content_cache_hits() -> u64 {
    0
}

#[cfg(not(feature = "cache"))]
pub fn content_cache_misses() -> u64 {
    0
}

#[cfg(not(feature = "cache"))]
pub fn content_cache_len() -> usize {
    0
}

/// 再検証スタブ（cache feature 無効時）
#[cfg(not(feature = "cache"))]
pub fn try_start_revalidation(_hash: u64) -> bool {
    false
}

#[cfg(not(feature = "cache"))]
pub fn finish_revalidation(_hash: u64) {}

#[cfg(not(feature = "cache"))]
pub fn active_revalidations() -> usize {
    0
}

#[cfg(not(feature = "cache"))]
pub fn collapsed_request_count() -> u64 {
    0
}

// B-14 回帰テスト: cache feature 無効時でも静的ファイルが解決できること
// （以前はスタブが None を返し全ての静的配信が 404 になっていた）
#[cfg(all(test, not(feature = "cache")))]
mod nocache_file_info_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn get_file_info_resolves_real_file_without_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("index.html");
        let mut f = std::fs::File::create(&file_path).unwrap();
        f.write_all(b"<html>hello</html>").unwrap();
        drop(f);
        let root = StaticRoot::open_dir_for_test(dir.path());

        // ring 未初期化のため offload は同期インライン実行され block_on が即完了する。
        let info = futures::executor::block_on(get_file_info_with_config(
            At::new(&root, "index.html"),
            None,
        ));
        assert!(info.is_some(), "cache 無効でもファイル情報を解決できるべき");
        let info = info.unwrap();
        assert!(info.is_file);
        assert_eq!(info.file_size, 18);
        assert!(info.mime_type.starts_with("text/html"));
        // B-621: 開いた fd を持つ（HTTP/1.1 は名前で開き直さない）
        assert!(info.shared_file().is_some());

        // 存在しないファイルは None
        let missing = futures::executor::block_on(get_file_info_with_config(
            At::new(&root, "nope.txt"),
            None,
        ));
        assert!(missing.is_none());
    }

    /// B-936: キャッシュの無いビルドでも、本体が要らないかもしれない要求では 64 KiB 超〜256 KiB のファイルを読まずに開く
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b936_midsize_files_follow_the_expectation_without_cache() {
        use crate::static_response::BodyNeed;
        let dir = tempfile::tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        for (len, plain, unlikely) in [
            (64 * 1024, true, true),
            (100 * 1024, true, false),
            (256 * 1024 + 1, false, false),
        ] {
            std::fs::write(dir.path().join("f.bin"), vec![b'n'; len]).unwrap();
            for (need, whole) in [(BodyNeed::Likely, plain), (BodyNeed::Unlikely, unlikely)] {
                let cfg = StaticContentCacheConfig::default();
                let f = open_static_file(At::new(&root, "f.bin"), None, &cfg, |_| need);
                match futures::executor::block_on(f).unwrap() {
                    StaticFileOutcome::File(_, data) => {
                        assert_eq!((data.len(), whole), (len, true))
                    }
                    StaticFileOutcome::Open(info) => {
                        assert!(info.shared_file().is_some() && !whole, "{len} {need:?}")
                    }
                    _ => panic!("unexpected outcome"),
                }
            }
        }
    }

    /// B-948: キャッシュの無いビルドでも、帯のファイルの事前圧縮の兄弟は、開くのと同じ仕事の中で探す
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b948_siblings_are_looked_up_in_the_same_job_without_cache() {
        use crate::config::AcceptedEncoding::{Brotli, Gzip};
        use crate::static_response::BodyNeed;
        let dir = tempfile::tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let write = |name: &str, len: usize| {
            std::fs::write(dir.path().join(name), vec![b'n'; len]).unwrap();
        };
        write("f.js", 100 * 1024);
        let cfg = StaticContentCacheConfig::default();
        let open = || {
            let need = BodyNeed::UnlessSibling([Some(Brotli), Some(Gzip), None]);
            let f = open_static_file(At::new(&root, "f.js"), None, &cfg, |_| need);
            futures::executor::block_on(f).unwrap()
        };
        let StaticFileOutcome::Alone(_, data) = open() else {
            panic!("there is no sibling");
        };
        assert_eq!(data.len(), 100 * 1024);
        for (len, whole) in [(1000, true), (100 * 1024, true), (256 * 1024 + 1, false)] {
            write("f.js.gz", len);
            let StaticFileOutcome::Sibling(info, found) = open() else {
                panic!("the sibling is found");
            };
            assert!(info.shared_file().is_some());
            assert_eq!(found.encoding, Gzip);
            assert_eq!(found.file.file_size, len as u64);
            assert_eq!(found.data.as_ref().map(|d| d.len()), whole.then_some(len));
            assert_eq!(found.file.shared_file().is_some(), !whole);
        }
    }
}
