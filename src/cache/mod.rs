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
//! ディスクキャッシュ（`disk`）はまだデータプレーンで使わない（試験だけ。F-355）。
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
// F-153: 静的配信のパス解決（canonicalize を使わないカーネル封じ込め）。
// `cache` feature の有無どちらでも静的配信自体は成立させる必要があるため常時コンパイル。
pub mod resolve;
// F-169: 静的配信の圧縮結果キャッシュ。`cache` feature の有無で内部実装が切り替わる
// （無効時は毎回圧縮のスタブ）ため、モジュール自体は常時コンパイルする
// （content_cache 等と違い `StaticContentCacheConfig` の型名を cfg 分岐なしで
// そのまま `super::StaticContentCacheConfig` として使い回せる）。
pub mod compressed;

// 事前圧縮した兄弟ファイル（`app.js.br` 等）を探す（F-294）
pub mod precompressed;

// 静的ファイルを丸ごと読んでいる量の上限（B-321・B-427。`cache` の有無で同じ）
mod inflight;

// DashMap依存モジュール（cache feature 有効時のみ）
#[cfg(feature = "cache")]
mod content_cache;
// FreeBSD: 静的コンテンツキャッシュの本体を共有メモリに置き、h2c の DATA を sendfile(2) で送る（v0.8.0）
#[cfg(feature = "cache")]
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

/// ディレクトリルート File バックエンドの封じ込め検査（F-145）。
///
/// 従来は毎リクエスト `get_file_info_with_config(base_path, ...)` をもう一度呼び、
/// その `canonical_path` と比較していた（`open_file_cache` 無効時は
/// `canonicalize`/`metadata` の再実行＝ `__realpathat`/`fstatat`/offload スレッド
/// 往復が 1 リクエストあたり追加で発生していた）。base_path はロード中の設定に対して
/// 不変なので、`canonical_base`（config ロード時に一度だけ解決した canonical 形、
/// `config::load_backend` 参照）を使い回すことでこの往復を排除する。
///
/// - `canonical_base` が `Some`: 事前解決済みの canonical パスと比較する
///   （挙動は解決前と同一）。
/// - `canonical_base` が `None`（load 時の解決失敗。ディレクトリ未作成等）:
///   生の `base_path` と比較する。`full_path` は常に `base_path` を起点に
///   join して構築されるため、この比較は恒真（許可）になる。従来もこの場合は
///   base 情報取得自体が失敗して封じ込め検査をスキップ（実質許可）していたため、
///   結果として同じ「許可」に帰着する（起動後にディレクトリが作成される運用でも
///   動作し続ける）。
///
/// FreeBSD では、登録済み静的ルートの dirfd 相対 `openat`/`fstatat`（F-123、
/// `O_RESOLVE_BENEATH`）で開けた場合の `file_info.canonical_path` は生パス
/// （`base_path` の join そのもの）になり、canonical 形の `canonical_base` とは
/// 一致しないことがある（`base_path` がシンボリックリンクを含む場合）。そのため
/// **生の `base_path` 配下であることも許可条件に加える**。dirfd 経路の生パスは
/// カーネルが封じ込めを保証済みで、従来経路（`canonicalize()`）の canonical パスは
/// シンボリックリンクを解決済みなので生の `base_path`（シンボリックリンクなら
/// canonical パスの接頭辞になり得ない）に一致するのはルート内に限られる。
///
/// 以前は `static_serving_active()` の間この比較を丸ごと省略して常に許可していたが、
/// それでは dirfd 経路を外れて従来経路へ落ちたパス（登録済みルート外・
/// `ENOTCAPABLE` の再判定。B-89）の封じ込めが効かない（BSD 実機の単体テストで検出）。
/// `cache` feature の有無に依存しないため feature ゲート外（このファイル）に置く。
///
/// B-160: Linux の openat2（F-153）で開けた場合も同じく生パスになる。`base_path` が相対パス
/// （`path = "examples/www/"`）だと canonical 形（絶対パス）とは決して一致せず、HTTP/1.1 の静的配信が
/// 全件 403 になっていた。生の `base_path` 配下の許可を FreeBSD だけでなく全 OS に広げる（上と同じ理由で安全）。
/// 先に canonical 形と比べ、外れたときだけ生パスと比べる（通常は 1 回の比較で済む）。
#[inline]
pub fn sendfile_base_contains(
    file_canonical_path: &std::path::Path,
    canonical_base: Option<&std::path::Path>,
    base_path: &std::path::Path,
) -> bool {
    let base = canonical_base.unwrap_or(base_path);
    path_has_prefix(file_canonical_path, base) || path_has_prefix(file_canonical_path, base_path)
}

/// `Path::starts_with` と同じ判定を、まずバイト列の前方一致（要素境界つき）で行う。
///
/// `Path::starts_with` は両方のパスを要素ごとに走査するため、毎リクエスト呼ぶと
/// 目立つ（FreeBSD のプロファイルで `Components::next` / `Path::starts_with` が上位）。
/// 静的配信のパスは常に base_path の join で組み立てられるので、ほぼ全件が
/// バイト列の一致で決着する。一致しない場合（`./` や重複区切りを含む等）だけ
/// 従来の要素比較で判定し、結果は `Path::starts_with` と変わらない。
#[inline]
fn path_has_prefix(path: &std::path::Path, base: &std::path::Path) -> bool {
    let p = path.as_os_str().as_encoded_bytes();
    let b = base.as_os_str().as_encoded_bytes();
    let b_trim = match b.last() {
        Some(&last) if b.len() > 1 && std::path::is_separator(last as char) => &b[..b.len() - 1],
        _ => b,
    };
    if p.len() >= b_trim.len()
        && &p[..b_trim.len()] == b_trim
        && (p.len() == b_trim.len()
            || std::path::is_separator(p[b_trim.len()] as char)
            || b_trim
                .last()
                .is_some_and(|&c| std::path::is_separator(c as char)))
    {
        return true;
    }
    path.starts_with(base)
}

#[cfg(test)]
mod path_prefix_tests {
    use super::path_has_prefix;
    use std::path::Path;

    /// バイト列の高速判定が `Path::starts_with` と常に同じ結論になること。
    #[test]
    fn matches_path_starts_with() {
        let cases = [
            ("/var/www/a.html", "/var/www"),
            ("/var/www/a.html", "/var/www/"),
            ("/var/www", "/var/www"),
            ("/var/wwwx/a", "/var/www"),
            ("/var/www/../etc/passwd", "/var/www"),
            ("/var//www/a", "/var/www"),
            ("./www/a", "www"),
            ("/a", "/"),
            ("/", "/"),
            ("/other", "/var/www"),
        ];
        for (p, b) in cases {
            assert_eq!(
                path_has_prefix(Path::new(p), Path::new(b)),
                Path::new(p).starts_with(Path::new(b)),
                "{p} vs {b}"
            );
        }
    }
}

/// ディレクトリルート File バックエンドの per-route 封じ込めパラメータ（F-154）。
///
/// `cache` feature の有無に関わらず同じ型を使う（`get_static_file_with_content` の
/// シグネチャを両 cfg で揃えるため、feature ゲート外のこのファイルに置く）。
///
/// - `root`: そのリクエストを処理しているルートの `base_path`。高速経路
///   （`resolve::open_beneath_in_root`/Linux）はこの `root` の dirfd に対して直接
///   `openat2(RESOLVE_BENEATH)` するため、**それ自体が per-route の封じ込め**になり、
///   `readlink` による事後検査が不要になる（B-65 が追加していた 1 回/リクエストの
///   `readlink` を削除できる＝本チケットの目的）。
/// - `canonical_base`: フォールバック経路（`canonicalize()` + `sendfile_base_contains`）
///   でのみ使う、config ロード時に解決済みの `root` の canonical 形。
#[derive(Clone, Copy)]
pub struct RouteContainment<'a> {
    pub root: &'a std::path::Path,
    pub canonical_base: Option<&'a std::path::Path>,
}

// cache feature 有効時のみ公開
#[cfg(feature = "cache")]
pub use content_cache::{
    clear as clear_content_cache, configure_global_static_content_cache,
    effective_static_content_cache_config, get_cached as get_cached_content_cache,
    get_or_load as get_or_load_content_cache,
    get_or_load_with_mime as get_or_load_content_cache_with_mime, hits as content_cache_hits,
    insert_bytes as insert_content_cache_bytes, invalidate as invalidate_content_cache,
    len as content_cache_len, misses as content_cache_misses, static_file_cache_watch_enabled,
    StaticContentCacheConfig, StaticContentCacheRouteConfig,
};
#[cfg(feature = "cache")]
pub use disk::DiskCache;
#[cfg(all(test, feature = "cache"))]
pub(crate) use file_cache::global_max_entries as open_file_cache_global_max_entries;
#[cfg(feature = "cache")]
pub use file_cache::{
    configure_global_open_file_cache, get_file_cache, get_file_info, get_file_info_with_config,
    invalidate_file_cache, open_file_cache_watch_enabled, CachedFileInfo, OpenFileCache,
    OpenFileCacheConfig,
};
#[cfg(feature = "cache")]
pub use index::CacheIndex;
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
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
            }
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            Self::default()
        }
    }

    /// テスト用: inode の番号だけを決めた値
    #[cfg(all(test, feature = "cache"))]
    pub(crate) fn for_test(ino: u64) -> Self {
        Self { dev: 0, ino }
    }

    /// `statx(2)` の値から（[`Self::of`] と同じ値になるよう、装置の番号は `st_dev` と同じ形に組み立てる）
    #[cfg(target_os = "linux")]
    #[inline]
    pub fn from_statx(dev_major: u32, dev_minor: u32, ino: u64) -> Self {
        Self {
            dev: libc::makedev(dev_major, dev_minor),
            ino,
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
    pub canonical_path: std::sync::Arc<std::path::Path>,
    pub file_size: u64,
    pub mime_type: std::sync::Arc<str>,
    pub last_modified: Option<std::time::SystemTime>,
    pub validators: std::sync::Arc<crate::static_response::Validators>,
    pub is_file: bool,
}

#[cfg(not(feature = "cache"))]
impl CachedFileInfo {
    pub fn last_modified_rfc7231(&self) -> Option<String> {
        None
    }

    /// このエントリの版（`cache` 無効時は fd を持たないので、どのファイルかは比べない）
    #[inline]
    pub fn version(&self) -> FileVersion {
        FileVersion {
            len: self.file_size,
            modified: self.last_modified,
            id: FileId::default(),
        }
    }

    /// `cache` 無効時は fd を保持しない（配信時に開く）。
    #[inline]
    pub fn shared_file(&self) -> Option<&std::sync::Arc<std::fs::File>> {
        None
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
/// キャッシュは持たないが、静的ファイル配信（SendFile）はどの feature 構成でも成立させる
/// 必要があるため、ここで **キャッシュせず** に実ファイルの解決（canonicalize + metadata +
/// MIME 推測）を行う。以前はスタブが `None` を返しており、`cache` を含まない構成
/// （例: default features）では全ての静的ファイルが 404 になっていた（回帰バグ）。
///
/// `canonicalize` / `metadata` は同期 syscall で io_uring 非対応のため、`runtime::offload`
/// の専用ワーカースレッドへ退避し、イベントループをブロックしない（`cache` 有効時の
/// `fetch_file_info` と同じ設計）。
#[cfg(not(feature = "cache"))]
async fn fetch_file_info_uncached(path: &std::path::Path) -> Option<CachedFileInfo> {
    // F-304: 経路と属性がカーネルのキャッシュにあれば offload を通らない（`file_cache.rs::fetch_file_info` と同じ）
    #[cfg(target_os = "linux")]
    if let Some(res) = crate::cache::resolve::open_cached_for_request(path) {
        let (_file, st) = res.ok()?;
        let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
            mime_guess::from_path(path).first_or_octet_stream().as_ref(),
        );
        return Some(CachedFileInfo {
            canonical_path: path.into(),
            file_size: st.len,
            validators: crate::static_response::Validators::shared_for_file(
                st.len,
                st.modified,
                &mime_type,
            ),
            mime_type,
            last_modified: st.modified,
            is_file: st.is_file,
        });
    }
    let path = path.to_path_buf();
    crate::runtime::offload::offload(move || {
        // F-153: カーネル封じ込め（openat2、Linux 専用）による解決を優先する。
        // `canonical_path` の互換性・フォールバック方針は `file_cache.rs::fetch_file_info`
        // のコメント参照（`cache` feature 有無に関わらず同じ設計）。
        if let Some(res) = crate::cache::resolve::open_beneath_for_request(&path) {
            return match res {
                Ok((_file, meta)) => {
                    let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
                        mime_guess::from_path(&path)
                            .first_or_octet_stream()
                            .as_ref(),
                    );
                    Some(CachedFileInfo {
                        canonical_path: path.into(),
                        file_size: meta.len(),
                        validators: crate::static_response::Validators::shared_for_file(
                            meta.len(),
                            meta.modified().ok(),
                            &mime_type,
                        ),
                        mime_type,
                        last_modified: meta.modified().ok(),
                        is_file: meta.is_file(),
                    })
                }
                Err(_) => None,
            };
        }
        // F-123: FreeBSD capability mode 下では canonicalize（絶対パス realpath）が
        // 禁止されるため、登録済みルート dirfd 相対の fstatat で代替する（O_RESOLVE_BENEATH
        // が封じ込めを担保。canonical_path は原パスのまま = 配信 open も同経路で相対化）。
        #[cfg(target_os = "freebsd")]
        if let Some(res) = crate::security::capsicum::stat_static(&path) {
            let st = res.ok()?;
            let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
                mime_guess::from_path(&path)
                    .first_or_octet_stream()
                    .as_ref(),
            );
            return Some(CachedFileInfo {
                canonical_path: path.into(),
                file_size: st.len,
                validators: crate::static_response::Validators::shared_for_file(
                    st.len, st.mtime, &mime_type,
                ),
                mime_type,
                last_modified: st.mtime,
                is_file: st.is_file,
            });
        }
        let canonical = path.canonicalize().ok()?;
        // 理由付き allow: offload の専用ワーカースレッド内であり、イベントループを
        // ブロックしない（docs/dev/workflow-and-testing.md「コーディング規約」がホットパス外の正当な同期 FS 利用として許可）。
        #[allow(clippy::disallowed_methods)]
        let metadata = std::fs::metadata(&canonical).ok()?;
        let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
            mime_guess::from_path(&canonical)
                .first_or_octet_stream()
                .as_ref(),
        );
        Some(CachedFileInfo {
            canonical_path: canonical.into(),
            file_size: metadata.len(),
            validators: crate::static_response::Validators::shared_for_file(
                metadata.len(),
                metadata.modified().ok(),
                &mime_type,
            ),
            mime_type,
            last_modified: metadata.modified().ok(),
            is_file: metadata.is_file(),
        })
    })
    .await
}

#[cfg(not(feature = "cache"))]
pub async fn get_file_info_with_config(
    path: &std::path::Path,
    _config: Option<&OpenFileCacheConfig>,
) -> Option<CachedFileInfo> {
    fetch_file_info_uncached(path).await
}

#[cfg(not(feature = "cache"))]
pub async fn get_file_info(path: &std::path::Path) -> Option<CachedFileInfo> {
    fetch_file_info_uncached(path).await
}

/// `cache` feature 無効時のスタブから使う: 開いた `File`+`Metadata` から
/// `CachedFileInfo` を直接構築する（`fetch_file_info_uncached` と同じ mime 推定ロジック）。
#[cfg(not(feature = "cache"))]
fn build_cached_file_info_uncached(
    path: &std::path::Path,
    meta: &std::fs::Metadata,
) -> CachedFileInfo {
    let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
        mime_guess::from_path(path).first_or_octet_stream().as_ref(),
    );
    CachedFileInfo {
        canonical_path: path.into(),
        file_size: meta.len(),
        validators: crate::static_response::Validators::shared_for_file(
            meta.len(),
            meta.modified().ok(),
            &mime_type,
        ),
        mime_type,
        last_modified: meta.modified().ok(),
        is_file: meta.is_file(),
    }
}

/// B-65 続き: `cache` feature 無効時の解決結果（`feature = "cache"` 版の
/// `static_file::StaticFileOutcome` と同じ形。`CachedFileInfo` の実体が feature ごとに
/// 別定義のため、このスタブ側にも別途定義する）。
#[cfg(not(feature = "cache"))]
pub enum StaticFileOutcome {
    /// 通常ファイル: メタデータ + 本体。
    File(CachedFileInfo, bytes::Bytes),
    /// ディレクトリだった: index 解決が必要（本体は読んでいない）。
    Directory(CachedFileInfo),
    /// per-route の封じ込め検査に失敗（403 相当）。**本体は読んでいない。**
    Forbidden,
    /// 読み込みの上限に達した（503 相当。B-321）
    Busy,
}

/// B-65: `cache` feature 無効時のスタブ（キャッシュは持たないが、メタデータ+本体を
/// **1 回の offload** で取得する。従来はこのスタブが存在せず呼び出し側が
/// `get_file_info_with_config` + `get_or_load_content_cache` を別々に呼んでおり
/// 2 回 offload していた）。
///
/// 登録済み静的ルート配下（`resolve::open_beneath_for_request`/
/// `security::capsicum::open_static_ro` が使える）であれば同じ fd から fstat と
/// 本体読み込みの両方を行う。それ以外は `canonicalize` + `File::open` + 読み込みへ
/// フォールバックする（`fetch_file_info_uncached` と同じ防御水準）。
///
/// `containment`（F-154）: ディレクトリルートの per-route 封じ込め検査。
/// `Some` の場合は `root`（= そのルートの `base_path`）の dirfd に対してのみ
/// `openat2`/`openat` するため、開けた時点でそれ自体が封じ込めの証明になり、
/// `readlink` による事後検査は不要（`RouteContainment` doc 参照。`cache` feature
/// 有無に関わらず同じ理由が当てはまる）。`None`（固定ファイルルート）の場合は
/// 「どれかの登録済みルート」探索（`open_beneath_for_request`）のままでよい
/// （`path` は常に config 由来の固定値でユーザ入力に左右されないため）。
#[cfg(not(feature = "cache"))]
fn open_and_read_uncached(
    path: &std::path::Path,
    containment: Option<(Option<std::path::PathBuf>, std::path::PathBuf)>,
) -> Option<StaticFileOutcome> {
    #[cfg(target_os = "linux")]
    {
        let opened = match containment.as_ref() {
            Some((_, root)) => crate::cache::resolve::open_beneath_in_root(root, path),
            None => crate::cache::resolve::open_beneath_for_request(path),
        };
        if let Some(res) = opened {
            return match res {
                Ok((mut file, meta)) => {
                    let info = build_cached_file_info_uncached(path, &meta);
                    if !info.is_file {
                        return Some(StaticFileOutcome::Directory(info));
                    }
                    read_whole_charged(&mut file, info, meta.len())
                }
                Err(_) => None,
            };
        }
    }
    #[cfg(target_os = "freebsd")]
    if let Some(res) = crate::security::capsicum::open_static_ro(path) {
        return match res {
            Ok(mut file) => {
                let meta = file.metadata().ok()?;
                if let Some((canonical_base, base_path)) = containment.as_ref() {
                    // dirfd 相対 openat（O_RESOLVE_BENEATH）で開けた生パスを渡す。
                    // `sendfile_base_contains` は生の base_path 配下も許可する
                    // （このファイル冒頭の doc 参照）ので、ルート内なら判定は真になる。
                    if !sendfile_base_contains(path, canonical_base.as_deref(), base_path) {
                        return Some(StaticFileOutcome::Forbidden);
                    }
                }
                let info = build_cached_file_info_uncached(path, &meta);
                if !info.is_file {
                    return Some(StaticFileOutcome::Directory(info));
                }
                read_whole_charged(&mut file, info, meta.len())
            }
            Err(_) => None,
        };
    }
    // フォールバック: canonicalize + open + read（`fetch_file_info_uncached` と同じ解決）。
    // ここは高速経路（openat2/capsicum）が使えなかった場合の経路であり、per-route の
    // 封じ込め検査を省略してはならない。
    let canonical = path.canonicalize().ok()?;
    read_canonical_uncached(&canonical, containment.as_ref())
}

/// `open_and_read_uncached` の canonicalize の経路: 正規化したパス `canonical` をルートの封じ込めで確かめてから、開いて
/// 読む（offload の中で呼ぶ）。
///
/// B-594: 以前は確かめた後に正規化したパスを名前で開き直したので、確かめてから開くまでの間に途中の段をルートの外を指す
/// シンボリックリンクへ入れ替えられると、ルートの外のファイルを読んで返した（B-432 が `cache` のあるビルドで直したのと同じ
/// 形）。設定の静的ルートの下は、ルートから 1 段ずつシンボリックリンクをたどらずに開く（`resolve::open_canonical`）
#[cfg(not(feature = "cache"))]
fn read_canonical_uncached(
    canonical: &std::path::Path,
    containment: Option<&(Option<std::path::PathBuf>, std::path::PathBuf)>,
) -> Option<StaticFileOutcome> {
    if let Some((canonical_base, base_path)) = containment {
        if !sendfile_base_contains(canonical, canonical_base.as_deref(), base_path) {
            return Some(StaticFileOutcome::Forbidden);
        }
    }
    #[cfg(unix)]
    let mut file = crate::cache::resolve::open_canonical(canonical).ok()?;
    // Windows は名前で開く（ルートから 1 段ずつシンボリックリンクをたどらずに開く手段をまだ持たない。B-594）。
    // 理由付き allow: offload の専用ワーカースレッド内であり、イベントループを
    // ブロックしない（呼び出し元 `get_static_file_with_content` が offload で包む）。
    #[cfg(not(unix))]
    #[allow(clippy::disallowed_methods)]
    let mut file = std::fs::File::open(canonical).ok()?;
    let meta = file.metadata().ok()?;
    let info = build_cached_file_info_uncached(canonical, &meta);
    if !info.is_file {
        return Some(StaticFileOutcome::Directory(info));
    }
    read_whole_charged(&mut file, info, meta.len())
}

/// `cache` の無いビルドの静的配信の本体の読み込み。読む量はプロセス全体の上限（`cache` 版と同じ）に対して予約し、
/// 達していれば `Busy`（503）を返す。予約は本文を送り終えて落とすまで持つ
// B-427: 以前は数えておらず、HTTP/2・HTTP/3 で大きなファイルを多数のストリームから同時に要求すると、ストリームごとに
// 丸ごと読み込んで受信窓の閉じた相手を待つ間メモリに置いた
#[cfg(not(feature = "cache"))]
fn read_whole_charged(
    file: &mut std::fs::File,
    info: CachedFileInfo,
    len: u64,
) -> Option<StaticFileOutcome> {
    use std::io::Read;
    let Some(reserved) = inflight::reserve_whole(len) else {
        return Some(StaticFileOutcome::Busy);
    };
    let mut buf: Vec<u8> = Vec::with_capacity(len as usize);
    file.read_to_end(&mut buf).ok()?;
    Some(StaticFileOutcome::File(
        info,
        inflight::charge(bytes::Bytes::from(buf), Some(reserved)),
    ))
}

/// B-65: `cache` feature 無効時のスタブ版 `get_static_file_with_content`。
/// キャッシュは持たないため、毎回 1 回の offload でメタデータ+本体を取得する
/// （従来の 2 回 offload から半減。設定引数はキャッシュが無いため無視する）。
///
/// `containment` の意味は `feature = "cache"` 版と同じ（ディレクトリルートのみ
/// `Some` を渡す。固定ファイルルートでは `None` で余分な確保をしない）。
#[cfg(not(feature = "cache"))]
pub async fn get_static_file_with_content(
    path: &std::path::Path,
    _ofc: Option<&OpenFileCacheConfig>,
    _content_cfg: &StaticContentCacheConfig,
    containment: Option<RouteContainment<'_>>,
) -> Option<StaticFileOutcome> {
    let owned = path.to_path_buf();
    let owned_containment: Option<(Option<std::path::PathBuf>, std::path::PathBuf)> = containment
        .map(|c| {
            (
                c.canonical_base.map(std::path::Path::to_path_buf),
                c.root.to_path_buf(),
            )
        });
    // 理由付き allow: offload 専用ワーカースレッド内で実行、イベントループ非ブロック。
    #[allow(clippy::disallowed_methods)]
    crate::runtime::offload::offload(move || open_and_read_uncached(&owned, owned_containment))
        .await
}

#[cfg(not(feature = "cache"))]
pub fn invalidate_file_cache(_path: &std::path::Path) {}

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
pub fn effective_static_content_cache_config(
    _route: Option<&StaticContentCacheRouteConfig>,
) -> StaticContentCacheConfig {
    StaticContentCacheConfig::default()
}

/// `cache` feature 無効時は常にオフロード経由で直接読み込む（キャッシュしない）。
#[cfg(not(feature = "cache"))]
pub async fn get_or_load_content_cache(
    path: &std::path::Path,
    _cfg: &StaticContentCacheConfig,
) -> Option<bytes::Bytes> {
    let load_path = path.to_path_buf();
    // 理由付き allow: offload 専用ワーカースレッド内で実行、イベントループ非ブロック。
    #[allow(clippy::disallowed_methods)]
    crate::runtime::offload::offload(move || std::fs::read(&load_path))
        .await
        .ok()
        .map(bytes::Bytes::from)
}

/// [`get_or_load_content_cache`] の MIME タイプ再利用版スタブ。
#[cfg(not(feature = "cache"))]
pub async fn get_or_load_content_cache_with_mime<F>(
    path: &std::path::Path,
    _cfg: &StaticContentCacheConfig,
    mime_fallback: F,
) -> Option<(bytes::Bytes, std::sync::Arc<str>)>
where
    F: FnOnce() -> std::sync::Arc<str>,
{
    let data = get_or_load_content_cache(path, _cfg).await?;
    Some((data, mime_fallback()))
}

/// `cache` feature 無効時のスタブ: キャッシュ本体が無いため常に `None`
/// （呼び出し元はミス扱いとして自前で読み込みへフォールバックする）。
#[cfg(not(feature = "cache"))]
pub async fn get_cached_content_cache(
    _path: &std::path::Path,
    _cfg: &StaticContentCacheConfig,
    _version: FileVersion,
) -> Option<bytes::Bytes> {
    None
}

/// `cache` feature 無効時のスタブ: キャッシュ本体が無いため何もしない。
#[cfg(not(feature = "cache"))]
pub fn insert_content_cache_bytes(
    _path: &std::path::Path,
    _data: bytes::Bytes,
    _mime: std::sync::Arc<str>,
    _cfg: &StaticContentCacheConfig,
    _version: FileVersion,
) {
}

#[cfg(not(feature = "cache"))]
pub fn invalidate_content_cache(_path: &std::path::Path) {}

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

        // ring 未初期化のため offload は同期インライン実行され block_on が即完了する。
        let info = futures::executor::block_on(get_file_info(&file_path));
        assert!(info.is_some(), "cache 無効でもファイル情報を解決できるべき");
        let info = info.unwrap();
        assert!(info.is_file);
        assert_eq!(info.file_size, 18);
        assert!(info.mime_type.starts_with("text/html"));

        // 存在しないファイルは None
        let missing = futures::executor::block_on(get_file_info(&dir.path().join("nope.txt")));
        assert!(missing.is_none());
    }

    /// B-594: HTTP/2・HTTP/3 の canonicalize の経路は、封じ込めを確かめた後に途中の段をルートの外を指すシンボリック
    /// リンクへ入れ替えられても外を読まない（以前は確かめた正規化したパスを名前で開き直して外のファイルを返した）。
    /// 静的ルートの一覧はプロセスに 1 つなので子プロセスで確かめる
    #[cfg(unix)]
    #[test]
    // 理由付き allow: 試験の木を作る同期の書き込み（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn b594_canonical_fallback_refuses_a_component_swapped_to_a_symlink() {
        const CHILD: &str = "VEIL_B594_FALLBACK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            crate::cache::resolve::run_test_in_child(
                "cache::nocache_file_info_tests::b594_canonical_fallback_refuses_a_component_swapped_to_a_symlink",
                CHILD,
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("d/f.txt"), b"inside").unwrap();
        std::fs::write(outside.join("f.txt"), b"outside").unwrap();
        crate::cache::resolve::set_canonical_roots_for_test(std::slice::from_ref(&root));
        let containment = (Some(root.canonicalize().unwrap()), root.clone());
        // 確かめる正規化したパス（`open_and_read_uncached` の canonicalize の結果）
        let canonical = root.join("d/f.txt").canonicalize().unwrap();
        match read_canonical_uncached(&canonical, Some(&containment)) {
            Some(StaticFileOutcome::File(_, body)) => assert_eq!(&body[..], b"inside"),
            _ => panic!("the file inside the root was not read"),
        }
        // 確かめた後で途中の段をルートの外を指すシンボリックリンクへ入れ替える
        std::fs::rename(root.join("d"), root.join("d.real")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("d")).unwrap();
        if let Some(StaticFileOutcome::File(_, body)) =
            read_canonical_uncached(&canonical, Some(&containment))
        {
            panic!("read {canonical:?} through the swapped component: {body:?}");
        }
    }
}

#[cfg(test)]
mod base_contains_tests {
    // B-160: 相対パスのルート（`path = "examples/www/"`）の配下は、canonical 形（絶対パス）と一致しなくても
    // 生パスで許可する。ルート外・`..` を含む比較は今までどおり拒む。
    use super::sendfile_base_contains;
    use std::path::Path;

    #[test]
    fn relative_root_allows_raw_paths_under_it() {
        let canonical = Path::new("/home/u/veil/examples/www");
        let base = Path::new("examples/www/");
        assert!(sendfile_base_contains(
            Path::new("examples/www/index.html"),
            Some(canonical),
            base
        ));
        assert!(sendfile_base_contains(
            Path::new("examples/www"),
            Some(canonical),
            base
        ));
        // canonicalize の経路の絶対パスも、canonical 形の配下なら許可
        assert!(sendfile_base_contains(
            Path::new("/home/u/veil/examples/www/a.css"),
            Some(canonical),
            base
        ));
    }

    #[test]
    fn outside_paths_are_still_rejected() {
        let canonical = Path::new("/home/u/veil/examples/www");
        let base = Path::new("examples/www/");
        assert!(!sendfile_base_contains(
            Path::new("/etc/passwd"),
            Some(canonical),
            base
        ));
        assert!(!sendfile_base_contains(
            Path::new("examples/wwwx/a"),
            Some(canonical),
            base
        ));
        assert!(!sendfile_base_contains(
            Path::new("examples/other"),
            Some(canonical),
            base
        ));
        let abs = Path::new("/var/www/");
        assert!(!sendfile_base_contains(
            Path::new("/var/wwwx/a"),
            Some(Path::new("/var/www")),
            abs
        ));
        assert!(sendfile_base_contains(
            Path::new("/var/www/a"),
            Some(Path::new("/var/www")),
            abs
        ));
    }
}
