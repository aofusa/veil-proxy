//! 静的ファイル本体のインメモリキャッシュ（F-146）
//!
//! HTTP/2（`proxy.rs` `h2_sendfile`）・HTTP/3（`http3_server.rs` `handle_sendfile`）の
//! 静的配信は、リクエストごとに `crate::runtime::offload::offload(std::fs::read)` で
//! ファイル全体を毎回読み直していた。DTrace 実測（FreeBSD、54KB ファイル）で
//! open/read/close のシステムコールに加え、専用オフロードスレッドプールへの
//! クロススレッド往復（`_umtx_op`）と新規 `Vec` 確保が固定コストとして支配的で
//! あることが判明した（詳細は `docs/backlog/features/F-146-static-content-cache.md`）。
//!
//! HTTP/2・HTTP/3 はレスポンスを DATA フレーム / QUIC ストリームへ再フレーミングする
//! 必要があるため `sendfile(2)` によるカーネル内ゼロコピーが使えない
//! （HTTP/1.1 は `sendfile`/kTLS splice を使うため本モジュールの対象外）。
//! そこで代わりに **ファイル本体をユーザ空間メモリ（`bytes::Bytes`）に保持し、
//! 参照カウントクローンで配信する** ことでオフロード往復自体を消し去る。
//!
//! ## ホットパス（キャッシュヒット時）
//!
//! `DashMap` ルックアップ + TTL 判定 + `Bytes::clone()`（参照カウント増加のみ）。
//! システムコール・メモリアロケーション・オフロードは一切発生しない。
//!
//! ## キャッシュミス時
//!
//! `offload(|| std::fs::read(..))` で一度だけ読み込み、上限（後述）に収まる
//! 場合のみ挿入する。収まらない場合は挿入せず、以降も毎回オフロード読み込みへ
//! フォールバックし続ける（安全側・キャッシュ本体は破損しない）。
//!
//! ## mtime 再検証（`revalidate_mtime`、デフォルト `false`）
//!
//! true にするとキャッシュヒット時に毎回 `stat` を実行して mtime を比較する
//! （オフロード往復が復活し、ホットパスに 1 syscall が戻る）。false のままだと
//! ファイル更新は TTL（`valid_duration_secs`）が切れるまで反映されない。
//! デフォルトは syscall ゼロを優先して `false` とし、即時反映が必要な運用でのみ
//! 明示的に有効化する trade-off とした。
//!
//! ## 容量超過時の挙動（LRU を実装しない理由）
//!
//! `max_total_bytes`（キャッシュ本体の合計バイト数）を超える挿入は単純に
//! **拒否**する（admission control のみ）。LRU エビクションはエントリ間の
//! 「最近使われた度合い」を継続的に追跡・比較するコストを伴うが、静的ファイル
//! キャッシュは少数の高頻度アクセスファイル（CSS/JS/画像等）を想定しており、
//! 単純な admission control で実運用上十分な効果が得られる一方、追加のロックや
//! アトミック操作をホットパスへ持ち込まずに済む。

use bytes::Bytes;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use super::root::At;

/// 静的コンテンツキャッシュの解決済み設定（TOML `[static_file_cache]` グローバル
/// セクションと同じ形。ルートごとの上書き適用後の値を保持する具象型）。
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(default)]
pub struct StaticContentCacheConfig {
    /// キャッシュを有効化するか（デフォルト: 無効）
    pub enabled: bool,
    /// キャッシュエントリの有効期間（秒）
    pub valid_duration_secs: u64,
    /// 最大エントリ数
    pub max_entries: usize,
    /// キャッシュ対象とする最大ファイルサイズ（バイト）。超えるファイルは常に
    /// 直接読み込み（オフロード fallback）にフォールバックする。
    pub max_file_size_bytes: u64,
    /// キャッシュ本体（全エントリの `data` 合計）の最大バイト数
    pub max_total_bytes: u64,
    /// キャッシュヒット時に mtime を再検証するか（デフォルト: 無効、syscall ゼロ優先）
    pub revalidate_mtime: bool,
    /// ディスクの変更を通知で追従する（F-272。グローバルの既定値。ルートの解決にだけ使う）
    pub watch: bool,
    /// 監視しているルートの世代（ルートの設定から写す。グローバルの設定では常に None）
    #[serde(skip)]
    pub watch_gen: Option<super::watch::WatchGen>,
}

impl Default for StaticContentCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            valid_duration_secs: 60,
            max_entries: 1024,
            max_file_size_bytes: 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            revalidate_mtime: false,
            watch: false,
            watch_gen: None,
        }
    }
}

/// ルートごとの静的コンテンツキャッシュ上書き設定（`[route.static_file_cache]`）。
/// 各フィールド `None` はグローバル設定（[`StaticContentCacheConfig`]）を使用する
/// ことを意味する。`OpenFileCacheConfig` と同じ設計。
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct StaticContentCacheRouteConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, rename = "valid_duration_secs")]
    pub valid_duration_secs: Option<u64>,
    #[serde(default, rename = "max_entries")]
    pub max_entries: Option<usize>,
    #[serde(default, rename = "max_file_size_bytes")]
    pub max_file_size_bytes: Option<u64>,
    #[serde(default, rename = "max_total_bytes")]
    pub max_total_bytes: Option<u64>,
    #[serde(default, rename = "revalidate_mtime")]
    pub revalidate_mtime: Option<bool>,
    /// ディスクの変更を通知で追従する（F-272。None はグローバルの `[static_file_cache] watch`）
    #[serde(default)]
    pub watch: Option<bool>,
    /// 監視しているルートの世代（設定ロード時に解決。監視しないルートは None）
    #[serde(skip)]
    pub watch_gen: Option<super::watch::WatchGen>,
}

/// グローバルデフォルト（ロックフリー atomic。`configure_global_open_file_cache` と
/// 同じ設計）。
static GLOBAL_ENABLED: AtomicBool = AtomicBool::new(false);
static GLOBAL_VALID_DURATION_SECS: AtomicU64 = AtomicU64::new(60);
static GLOBAL_MAX_ENTRIES: AtomicUsize = AtomicUsize::new(1024);
static GLOBAL_MAX_FILE_SIZE_BYTES: AtomicU64 = AtomicU64::new(1024 * 1024);
static GLOBAL_MAX_TOTAL_BYTES: AtomicU64 = AtomicU64::new(64 * 1024 * 1024);
static GLOBAL_REVALIDATE_MTIME: AtomicBool = AtomicBool::new(false);
static GLOBAL_WATCH: AtomicBool = AtomicBool::new(false);

/// ルートの `static_file_cache` がディスクの変更を監視するか（設定ロード時。F-272）。
///
/// `global` は読み込み中の設定の `[static_file_cache] watch`（B-185: プロセス全体の値は、リロードが最後まで
/// 通ってから書き換えるので、ルートの解決には引数で渡す）
pub fn static_file_cache_watch_enabled(
    route: Option<&StaticContentCacheRouteConfig>,
    global: bool,
) -> bool {
    route.and_then(|r| r.watch).unwrap_or(global)
}

/// グローバル静的コンテンツキャッシュ設定を適用（起動時・SIGHUP リロード時）。
pub fn configure_global_static_content_cache(cfg: &StaticContentCacheConfig) {
    GLOBAL_ENABLED.store(cfg.enabled, Ordering::Relaxed);
    GLOBAL_VALID_DURATION_SECS.store(cfg.valid_duration_secs, Ordering::Relaxed);
    GLOBAL_MAX_ENTRIES.store(cfg.max_entries, Ordering::Relaxed);
    GLOBAL_MAX_FILE_SIZE_BYTES.store(cfg.max_file_size_bytes, Ordering::Relaxed);
    GLOBAL_MAX_TOTAL_BYTES.store(cfg.max_total_bytes, Ordering::Relaxed);
    GLOBAL_REVALIDATE_MTIME.store(cfg.revalidate_mtime, Ordering::Relaxed);
    GLOBAL_WATCH.store(cfg.watch, Ordering::Relaxed);
}

/// ルート上書きとグローバル設定をマージして解決済み設定を返す（アロケーション無し）。
#[inline]
pub fn effective_static_content_cache_config(
    route: Option<&StaticContentCacheRouteConfig>,
) -> StaticContentCacheConfig {
    StaticContentCacheConfig {
        enabled: route
            .and_then(|r| r.enabled)
            .unwrap_or_else(|| GLOBAL_ENABLED.load(Ordering::Relaxed)),
        valid_duration_secs: route
            .and_then(|r| r.valid_duration_secs)
            .unwrap_or_else(|| GLOBAL_VALID_DURATION_SECS.load(Ordering::Relaxed)),
        max_entries: route
            .and_then(|r| r.max_entries)
            .unwrap_or_else(|| GLOBAL_MAX_ENTRIES.load(Ordering::Relaxed)),
        max_file_size_bytes: route
            .and_then(|r| r.max_file_size_bytes)
            .unwrap_or_else(|| GLOBAL_MAX_FILE_SIZE_BYTES.load(Ordering::Relaxed)),
        max_total_bytes: route
            .and_then(|r| r.max_total_bytes)
            .unwrap_or_else(|| GLOBAL_MAX_TOTAL_BYTES.load(Ordering::Relaxed)),
        revalidate_mtime: route
            .and_then(|r| r.revalidate_mtime)
            .unwrap_or_else(|| GLOBAL_REVALIDATE_MTIME.load(Ordering::Relaxed)),
        watch: route
            .and_then(|r| r.watch)
            .unwrap_or_else(|| GLOBAL_WATCH.load(Ordering::Relaxed)),
        watch_gen: route.and_then(|r| r.watch_gen),
    }
}

/// キャッシュされたファイル本体
struct CachedContent {
    /// ファイル本体（参照カウント共有バッファ）
    data: Bytes,
    /// バイト数（`data.len()` と同じだが admission control で頻繁に読むため保持）
    len: u64,
    /// 読み込み時点の mtime（`revalidate_mtime` 用。取得しない場合は `None`）
    mtime: Option<SystemTime>,
    /// MIME タイプ（読み込み時に一度だけ推測し、ヒット時に使い回す）
    mime_type: Arc<str>,
    /// キャッシュ時刻
    cached_at: Instant,
    /// 読み込む前に読んだ監視の世代（F-272）
    stamp: Option<super::watch::Stamp>,
    /// どの版のファイルから読んだか（B-349）
    version: Option<super::FileVersion>,
}

struct ContentCache {
    /// キーはルートのハンドルの id とその下の名前（B-621）
    entries: DashMap<Box<[u8]>, CachedContent>,
    /// 現在キャッシュされている `data` の合計バイト数（admission control 用）
    total_bytes: AtomicU64,
    /// 当たり・外れの数（F-321: スレッドごとに行を分けて数える）
    hits: crate::striped::StripedCounter,
    misses: crate::striped::StripedCounter,
}

impl ContentCache {
    fn new() -> Self {
        Self {
            entries: DashMap::with_capacity(256),
            total_bytes: AtomicU64::new(0),
            hits: crate::striped::StripedCounter::new(),
            misses: crate::striped::StripedCounter::new(),
        }
    }

    /// 上限を満たす場合のみ挿入する（admission control）。既存キーへの上書きの
    /// 場合は古いエントリ分を先に `total_bytes` から差し引いて判定する。
    fn try_insert(&self, key: Box<[u8]>, content: CachedContent, cfg: &StaticContentCacheConfig) {
        // FreeBSD: 本体を共有メモリへ写す（h2c の DATA を sendfile(2) で送れるようにする。`super::shm` 参照）
        #[cfg(target_os = "freebsd")]
        let content = CachedContent {
            data: super::shm::to_shm(content.data),
            ..content
        };
        let new_len = content.len;
        // **`entry()` を呼ぶ前にエントリ数を読む**こと。`DashMap::entry()` は該当シャードの
        // write ロックを取得し、返り値の `Entry` が生きている間はそれを保持し続ける。
        // その状態で `DashMap::len()` を呼ぶと全シャードを read ロックしに行くため、
        // 既に write ロック済みの同一シャードで**自己デッドロック**する（RwLock は再入不可）。
        // 実測でユニットテストが 60 秒超ハングして発覚した。キャッシュ有効時は最初のミス
        // 挿入で必ず通る経路のため、本番でも同じくハングする（既定オフのため E2E では
        // 顕在化しなかった）。
        let current_entries = self.entries.len();
        match self.entries.entry(key) {
            Entry::Occupied(mut o) => {
                // B-496: 同じ版（大きさと更新時刻）の本体の入れ直しは、本体と圧縮結果を残して時刻と世代だけ更新する。
                // open_file_cache が当たらない間（有効期限切れ・ルートで無効）の静的配信は要求ごとに本体を読んで
                // ここへ来るので、無条件に圧縮結果を捨てると HTTP/2・HTTP/3 が要求ごとに圧縮し直していた。
                // 更新時刻の分からない版（`modified: None`）は同じとみなさない（同じ大きさの書き換えを見逃す）。
                if let Some(v) = content.version {
                    if v.modified.is_some() && o.get().version == Some(v) {
                        let e = o.get_mut();
                        e.cached_at = content.cached_at;
                        e.stamp = content.stamp;
                        return;
                    }
                }
                let old_len = o.get().len;
                let current = self.total_bytes.load(Ordering::Relaxed);
                let projected = current.saturating_sub(old_len).saturating_add(new_len);
                if projected > cfg.max_total_bytes {
                    // 上限超過: 既存の（古い）エントリを維持し、新しいデータは
                    // キャッシュせず呼び出し元へそのまま返す（呼び出し元は既に
                    // 読み込み済みのため配信自体は成功する）。
                    return;
                }
                self.total_bytes.fetch_sub(old_len, Ordering::Relaxed);
                self.total_bytes.fetch_add(new_len, Ordering::Relaxed);
                o.insert(content);
                let key: &[u8] = o.key();
                // F-169: 本体を上書きした（TTL 失効・mtime 再検証いずれの経路でも
                // ここを通る）ので、古い内容に対する圧縮結果を必ず道連れにする。
                // ここを通さず TTL だけに委ねると、`revalidate_mtime = true` の
                // 構成で「本体は即時反映されるが圧縮結果だけ古いまま」という
                // 不整合を生む（本改修で最も壊しやすい点）。
                super::compressed::invalidate(key);
            }
            Entry::Vacant(v) => {
                if current_entries >= cfg.max_entries {
                    return;
                }
                let projected = self
                    .total_bytes
                    .load(Ordering::Relaxed)
                    .saturating_add(new_len);
                if projected > cfg.max_total_bytes {
                    return;
                }
                self.total_bytes.fetch_add(new_len, Ordering::Relaxed);
                v.insert(content);
            }
        }
    }

    fn invalidate(&self, at: At<'_>) {
        at.with_key(|key| self.invalidate_key(key));
    }

    fn invalidate_key(&self, path: &[u8]) {
        if let Some((_, old)) = self.entries.remove(path) {
            self.total_bytes.fetch_sub(old.len, Ordering::Relaxed);
        }
        // F-169: 本体キャッシュの明示的な無効化（例: 読み込み失敗時の 404 フォール
        // バック）は、同じパスの圧縮結果も道連れにしないと「古い圧縮結果を返し続ける」
        // 不整合を生む。`super::compressed::invalidate` はパス未登録でも副作用が
        // 無いため、本体側に該当エントリが無かった場合も安全に呼べる。
        super::compressed::invalidate(path);
    }

    /// 全部のエントリを除く（圧縮結果は呼び出し元の公開の `clear()` が捨てる）。
    ///
    /// 除いた分だけ `total_bytes` から引く（B-621 の 7 回目: 以前は空にした後に 0 を書いた。`DashMap` はシャードを 1 つずつ
    /// 空にするので、空にした後のシャードへ並行して入ったエントリの分まで数から消え、そのエントリを後で除く `invalidate`・
    /// 掃除が引いて u64 の上限近くへ回り、プロセスの全部の挿入を断った）。数の増減は、挿入と同じくそのシャードの錠の中
    fn clear(&self) {
        self.entries.retain(|_, v| {
            self.total_bytes.fetch_sub(v.len, Ordering::Relaxed);
            false
        });
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ。圧縮結果は `compressed` が捨てる）
    fn sweep(&self, ids: &[u64]) {
        self.entries.retain(|k, v| {
            if !super::root::key_has_id(k, ids) {
                return true;
            }
            self.total_bytes.fetch_sub(v.len, Ordering::Relaxed);
            false
        });
    }

    /// キャッシュヒット判定のみを行う（ロードは一切行わない）。
    ///
    /// ヒット時はホットパス規則どおり syscall・アロケーション・オフロードを一切行わず `Bytes::clone()`
    /// （参照カウント増加）のみで返す（キーはスタックに組み立てる。`revalidate_mtime` 有効時のみ例外的に、ルートの
    /// ハンドルの下で開いて更新時刻を読む offload が入る）。
    async fn try_hit(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        want: Option<super::FileVersion>,
    ) -> Option<(Bytes, Arc<str>)> {
        if !cfg.enabled {
            return None;
        }
        let (data, mime, cached_mtime) = at.with_key(|key| {
            let entry = self.entries.get(key)?;
            // F-272: 監視しているルートが作った後に変わっていたら作り直す（原子変数の読み取り 1 回）
            if !super::watch::fresh(entry.stamp, cfg.watch_gen) {
                return None;
            }
            // B-349: 応答のヘッダを作ったエントリと違う版の本体は使わない（呼び出し元はその版を読み直す）
            if want.is_some() && entry.version != want {
                return None;
            }
            let ttl = Duration::from_secs(cfg.valid_duration_secs);
            if entry.cached_at.elapsed() >= ttl {
                return None;
            }
            Some((entry.data.clone(), entry.mime_type.clone(), entry.mtime))
        })?;
        if !cfg.revalidate_mtime {
            // ホットパス: DashMap ルックアップ + TTL 判定 + Bytes::clone() のみ。
            self.hits.incr();
            return Some((data, mime));
        }
        // revalidate_mtime = true: 明示的に選択された trade-off として毎回、ルートのハンドルの下で開いて更新時刻を読む
        // （モジュール doc 参照。B-621: パスでは読まない）
        let (root, rel) = at.owned();
        let current_mtime = crate::runtime::offload::offload(move || {
            root.open_file(&rel)
                .ok()
                .and_then(|(_, m)| m.modified().ok())
        })
        .await;
        if current_mtime.is_some() && current_mtime == cached_mtime {
            self.hits.incr();
            return Some((data, mime));
        }
        // mtime 不一致: 陳腐化しているため呼び出し元は再読み込みへフォールスルーする。
        None
    }

    /// キャッシュヒット時のみ内容を返す（F-150）。ミス時は一切ロードしない
    /// （呼び出し元が既に開いている fd から自前で読み込み、`insert_bytes` で登録する
    /// 設計を前提とする。HTTP/1.1 のユーザー空間 TLS 静的配信向け）。
    async fn get_cached(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        version: super::FileVersion,
    ) -> Option<Bytes> {
        match self.try_hit(at, cfg, Some(version)).await {
            Some((data, _mime)) => Some(data),
            None => {
                self.misses.incr();
                None
            }
        }
    }

    /// 既に読み込み済みのバイト列をキャッシュへ登録する（F-150）。
    ///
    /// `try_insert` は `DashMap::entry()` 保持中に `len()` を呼ばないよう構成済み（F-146 で修正済みの
    /// 自己デッドロックを再導入しない）。`revalidate_mtime` の比較に使う更新時刻は、読んだファイルの版の更新時刻。
    ///
    /// `stamp` は読む前に読んだ監視の世代（F-272）、`version` は読んだファイルの版（B-349）。退いたハンドル
    /// （切り替え・リロードの後）で読んだものは入れない（B-621。その id は掃除済み）。
    fn insert_bytes(
        &self,
        at: At<'_>,
        data: Bytes,
        mime: Arc<str>,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) {
        let len = data.len() as u64;
        if !cfg.enabled || len > cfg.max_file_size_bytes || !at.root.is_current() {
            return;
        }
        self.try_insert(
            at.key(),
            CachedContent {
                data,
                len,
                mtime: version.modified,
                mime_type: mime,
                cached_at: Instant::now(),
                stamp,
                version: Some(version),
            },
            cfg,
        );
        // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（読んでいる間に切り替え・リロードが退かせて掃除を済ませて
        // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
        if !at.root.is_current() {
            self.invalidate(at);
        }
    }
}

static CONTENT_CACHE: Lazy<ContentCache> = Lazy::new(ContentCache::new);

/// キャッシュヒット時のみ内容を返す（グローバルシングルトン、F-150）。
/// ミス時は一切ロードしない。詳細は `ContentCache::get_cached` 参照。
///
/// `version` は応答のヘッダを作った open_file_cache のエントリの版（B-349）。違う版の本体はミスにする。
pub async fn get_cached(
    at: At<'_>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
) -> Option<Bytes> {
    CONTENT_CACHE.get_cached(at, cfg, version).await
}

/// 既に読み込み済みのバイト列をキャッシュへ登録する（グローバルシングルトン、F-150）。
/// 詳細は `ContentCache::insert_bytes` 参照。
///
/// 監視しているルートの世代は登録の時点で読む（F-272。読む前に読んだ世代を持っている呼び出し元は
/// `insert_bytes_stamped` を使う）。`version` は `data` を読んだファイルの版（B-349）。
pub fn insert_bytes(
    at: At<'_>,
    data: Bytes,
    mime: Arc<str>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
) {
    let stamp = super::watch::stamp(cfg.watch_gen);
    CONTENT_CACHE.insert_bytes(at, data, mime, cfg, stamp, version);
}

/// [`insert_bytes`] の、読む前に読んだ監視の世代を付ける版（F-272。静的配信の高速経路）。
pub(crate) fn insert_bytes_stamped(
    at: At<'_>,
    data: Bytes,
    mime: Arc<str>,
    cfg: &StaticContentCacheConfig,
    stamp: Option<super::watch::Stamp>,
    version: super::FileVersion,
) {
    CONTENT_CACHE.insert_bytes(at, data, mime, cfg, stamp, version);
}

/// テスト用: 版を問わずにエントリがあるか
#[cfg(test)]
pub(crate) fn is_cached(at: At<'_>) -> bool {
    at.with_key(|k| CONTENT_CACHE.entries.contains_key(k))
}

/// 指定の名前のキャッシュエントリを無効化する（読み込み失敗時等に既存の
/// `cache::invalidate_file_cache` と併せて呼び出す）。
#[inline]
pub fn invalidate(at: At<'_>) {
    CONTENT_CACHE.invalidate(at);
}

/// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
pub(crate) fn sweep_ids(ids: &[u64]) {
    CONTENT_CACHE.sweep(ids);
}

/// キャッシュを全クリアする（同じ名前の圧縮結果も捨てる）。
#[inline]
pub fn clear() {
    CONTENT_CACHE.clear();
    super::compressed::clear();
}

/// キャッシュヒット数を取得
#[inline]
pub fn hits() -> u64 {
    CONTENT_CACHE.hits.get()
}

/// キャッシュミス数を取得
#[inline]
pub fn misses() -> u64 {
    CONTENT_CACHE.misses.get()
}

/// 現在のエントリ数を取得
#[inline]
pub fn len() -> usize {
    CONTENT_CACHE.entries.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::StaticRoot;
    use std::io::Write;
    use tempfile::tempdir;

    fn test_cfg() -> StaticContentCacheConfig {
        StaticContentCacheConfig {
            enabled: true,
            valid_duration_secs: 60,
            max_entries: 1024,
            max_file_size_bytes: 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            revalidate_mtime: false,
            watch: false,
            watch_gen: None,
        }
    }

    /// 本体の版（B-349。更新時刻の無い版）
    fn test_version(len: u64) -> crate::cache::FileVersion {
        crate::cache::FileVersion {
            len,
            modified: None,
            id: crate::cache::FileId::default(),
        }
    }

    /// 同じ版の本体を入れ直しても圧縮結果を残し、版が変われば捨てる（B-496）。
    // グローバル `COMPRESSED_CACHE` を経由するため #[serial]。
    #[test]
    #[serial_test::serial]
    fn reinsert_same_version_keeps_compressed_cache() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root, "same-version.js");
        let cfg = test_cfg();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let v1 = crate::cache::FileVersion {
            len: 2,
            modified: Some(t),
            id: crate::cache::FileId::for_test(1),
        };
        let mime: Arc<str> = Arc::from("text/javascript");
        cache.insert_bytes(
            path,
            Bytes::from_static(b"v1"),
            mime.clone(),
            &cfg,
            None,
            v1,
        );
        let calls = AtomicUsize::new(0);
        let compress = |out: &'static [u8]| {
            super::super::compressed::get_or_compress(
                path,
                crate::config::AcceptedEncoding::Zstd,
                3,
                Default::default(),
                Default::default(),
                &cfg,
                || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    out.to_vec()
                },
            )
        };
        assert_eq!(compress(b"c1"), Bytes::from_static(b"c1"));

        // 同じ版の入れ直し: 圧縮結果に当たる
        cache.insert_bytes(
            path,
            Bytes::from_static(b"v1"),
            mime.clone(),
            &cfg,
            None,
            v1,
        );
        assert_eq!(compress(b"recompressed"), Bytes::from_static(b"c1"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // 更新時刻が刻み 1 つでも違えば版が違う: 圧縮し直す（刻みは unix が 1 ns。Windows の `SystemTime` は FILETIME の
        // 100 ns 刻みで、1 ns を足しても同じ時刻になる。B-530）
        let tick = Duration::from_nanos(if cfg!(windows) { 100 } else { 1 });
        assert_ne!(t + tick, t, "the step must change the modification time");
        let v2 = crate::cache::FileVersion {
            len: 2,
            modified: Some(t + tick),
            id: crate::cache::FileId::for_test(1),
        };
        cache.insert_bytes(
            path,
            Bytes::from_static(b"v2"),
            mime.clone(),
            &cfg,
            None,
            v2,
        );
        assert_eq!(compress(b"c2"), Bytes::from_static(b"c2"));
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // 大きさと更新時刻が同じでも、別のファイル（シンボリックリンクを付け替えた先・名前の差し替えで置き換わったファイル）
        // なら版が違う: 前の本体を残さず、圧縮し直す（B-546）
        let other_file = crate::cache::FileVersion {
            id: crate::cache::FileId::for_test(2),
            ..v2
        };
        cache.insert_bytes(
            path,
            Bytes::from_static(b"v2-other-file"),
            mime.clone(),
            &cfg,
            None,
            other_file,
        );
        assert_eq!(compress(b"c2-other"), Bytes::from_static(b"c2-other"));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let body = block_on_fresh_thread(|| {
            futures::executor::block_on(cache.get_cached(path, &cfg, other_file))
        });
        assert_eq!(body, Some(Bytes::from_static(b"v2-other-file")));

        // 更新時刻の分からない版は同じとみなさない
        let v3 = crate::cache::FileVersion {
            len: 2,
            modified: None,
            id: crate::cache::FileId::for_test(1),
        };
        cache.insert_bytes(
            path,
            Bytes::from_static(b"v3"),
            mime.clone(),
            &cfg,
            None,
            v3,
        );
        assert_eq!(compress(b"c3"), Bytes::from_static(b"c3"));
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        cache.insert_bytes(path, Bytes::from_static(b"v3"), mime, &cfg, None, v3);
        assert_eq!(compress(b"c4"), Bytes::from_static(b"c4"));
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        path.with_key(super::super::compressed::invalidate);
    }

    fn write_file(dir: &tempfile::TempDir, name: &str, content: &[u8]) {
        let path = dir.path().join(name);
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(content).unwrap();
    }

    // 各テストは（並行実行される cargo test でも競合しないよう）グローバル
    // シングルトン `CONTENT_CACHE` を共有せず、ローカルな `ContentCache` インスタンスを
    // 使う（file_cache.rs のテストと同じ方針）。
    /// テスト用の同期ラッパ。
    ///
    /// **新しいスレッドを立てて、その上で待つ**のが要点。ミス時の読み込みは
    /// `runtime::offload` を経由するが、`offload` は「そのスレッドにランタイム
    /// ドライバがあるか」（`has_driver()`、**スレッドローカル**）で分岐する:
    ///
    /// - ドライバ有り → ジョブをプールへ投げ、完了を POLL_ADD 等で**非同期に**待つ。
    /// - ドライバ無し → その場で同期実行する（`offload` の doc 参照。単体テスト向け経路）。
    ///
    /// cargo test は複数のテストを同一スレッドで順に走らせるため、先行テストが
    /// そのスレッドで io_uring リングを初期化していると `has_driver()` が true になり、
    /// `futures::executor::block_on` では駆動できない非同期待機に入って**永久に
    /// ハングする**（実測: 3 テストが 60 秒超で応答しなくなった）。かといって
    /// `crate::runtime::block_on` は `'static` な Future を要求するため、借用を
    /// 含む本ヘルパでは使えない。
    ///
    /// 新規スレッドはリング未初期化が保証されるので `has_driver()` は必ず false になり、
    /// `offload` は同期実行へ落ちて `futures::executor::block_on` が即座に完了する。
    /// `std::thread::scope` を使うことで借用したまま実行できる。
    fn block_on_fresh_thread<T, F>(fut_fn: F) -> T
    where
        F: FnOnce() -> T + Send,
        T: Send,
    {
        std::thread::scope(|s| s.spawn(fut_fn).join().expect("test thread panicked"))
    }

    /// 静的配信と同じく、当たらなければルートのハンドルの下で開いて読み、その版として入れる
    fn get(cache: &ContentCache, at: At<'_>, cfg: &StaticContentCacheConfig) -> Option<Bytes> {
        block_on_fresh_thread(|| {
            futures::executor::block_on(async {
                if let Some((data, _)) = cache.try_hit(at, cfg, None).await {
                    return Some(data);
                }
                cache.misses.incr();
                let (mut f, meta) = at.root.open_file(at.rel).ok()?;
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).ok()?;
                let data = Bytes::from(buf);
                let version = crate::cache::FileVersion {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    id: crate::cache::FileId::of(&meta),
                };
                cache.insert_bytes(
                    at,
                    data.clone(),
                    Arc::from("application/octet-stream"),
                    cfg,
                    None,
                    version,
                );
                Some(data)
            })
        })
    }

    #[test]
    fn hit_and_miss() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "a.txt", b"hello world");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "a.txt");
        let cfg = test_cfg();

        let first = get(&cache, path, &cfg);
        assert_eq!(first.as_deref(), Some(&b"hello world"[..]));
        assert_eq!(cache.misses.get(), 1);
        assert_eq!(cache.hits.get(), 0);

        let second = get(&cache, path, &cfg);
        assert_eq!(second.as_deref(), Some(&b"hello world"[..]));
        assert_eq!(cache.misses.get(), 1);
        assert_eq!(cache.hits.get(), 1);

        // 参照カウント共有であることを確認（同一バイト列を指す）
        assert_eq!(first.unwrap(), second.unwrap());
    }

    #[test]
    fn disabled_never_caches() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "b.txt", b"data");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "b.txt");
        let mut cfg = test_cfg();
        cfg.enabled = false;

        let _ = get(&cache, path, &cfg);
        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.entries.len(), 0, "無効時はキャッシュへ挿入しない");
    }

    #[test]
    fn ttl_expiry_forces_reload() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "c.txt", b"v1");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "c.txt");
        let mut cfg = test_cfg();
        cfg.valid_duration_secs = 0; // 即座に期限切れ扱い

        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.misses.get(), 1);
        // 有効期間0秒なので次回アクセスは必ずミス（TTL切れ）扱いになる
        // 理由付き allow: 単体テストのみ（ホットパス外）。TTL 経過を確実にするための待機。
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(Duration::from_millis(5));
        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.misses.get(), 2);
        assert_eq!(cache.hits.get(), 0);
    }

    #[test]
    fn max_file_size_rejects_large_files() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "big.bin", &[0u8; 4096]);
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "big.bin");
        let mut cfg = test_cfg();
        cfg.max_file_size_bytes = 1024; // ファイルより小さい上限

        let data = get(&cache, path, &cfg);
        assert_eq!(
            data.map(|d| d.len()),
            Some(4096),
            "上限超過でも読み込み自体は成功する"
        );
        assert_eq!(
            cache.entries.len(),
            0,
            "上限を超えるファイルはキャッシュに挿入されない"
        );

        // 2回目も常にミス（キャッシュされていないため）
        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.misses.get(), 2);
    }

    #[test]
    fn max_total_bytes_admission_control() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "x.bin", &[1u8; 100]);
        write_file(&dir, "y.bin", &[2u8; 100]);
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path_a = At::new(&root_path, "x.bin");
        let path_b = At::new(&root_path, "y.bin");
        let mut cfg = test_cfg();
        cfg.max_total_bytes = 150; // 両方は入らない

        let _ = get(&cache, path_a, &cfg);
        assert_eq!(cache.entries.len(), 1);
        let _ = get(&cache, path_b, &cfg);
        // 合計上限を超えるため2件目は挿入されない
        assert_eq!(
            cache.entries.len(),
            1,
            "max_total_bytes を超える挿入は拒否される"
        );
    }

    #[test]
    fn invalidate_removes_entry_and_frees_budget() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "d.txt", b"payload");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "d.txt");
        let cfg = test_cfg();

        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.entries.len(), 1);

        cache.invalidate(path);
        assert_eq!(cache.entries.len(), 0);
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);

        let initial_misses = cache.misses.get();
        let _ = get(&cache, path, &cfg);
        assert_eq!(cache.misses.get(), initial_misses + 1);
    }

    /// F-169: 本体キャッシュの明示的な `invalidate` は、同じパスの圧縮結果キャッシュ
    /// （`super::compressed`）も道連れに破棄すること。本改修で最も壊しやすい点。
    ///
    /// `cache::compressed` はグローバルシングルトンなので、他のテストと衝突しない
    /// よう一時ディレクトリ由来のユニークなパスをキーに使う。
    // グローバル `COMPRESSED_CACHE`（src/cache/compressed.rs）を経由するため、並列
    // 実行だと他テスト（6 回目までは `public_api_smoke_test` の `clear()` も）に割り込まれて
    // フレーキーになる。`content_cache.rs`/`compressed.rs` 全体で同じ既定グループ
    // （引数なし `#[serial]`）に入れ、モジュールをまたいで直列化する。
    #[test]
    #[serial_test::serial]
    fn invalidate_also_drops_compressed_cache_variants() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "f169_invalidate.txt", b"payload");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "f169_invalidate.txt");
        let cfg = test_cfg();

        let _ = get(&cache, path, &cfg);

        // 圧縮結果キャッシュへ登録する（実運用ではプロキシ/HTTP3 層が
        // `cache::compressed::get_or_compress` 経由で行う）。
        let calls = AtomicUsize::new(0);
        let first = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"compressed-v1".to_vec()
            },
        );
        assert_eq!(first, Bytes::from_static(b"compressed-v1"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // ヒット確認（再圧縮されない）。
        let hit = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"should-not-run".to_vec()
            },
        );
        assert_eq!(hit, first);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // 本体キャッシュを明示的に無効化する（例: 読み込み失敗時の 404 フォール
        // バックが呼ぶ `cache::invalidate_content_cache` と同じ経路）。
        cache.invalidate(path);

        // 圧縮結果キャッシュも道連れに破棄されているはずなので、再度呼ぶと
        // 圧縮クロージャが再実行される。
        let second = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"compressed-v2".to_vec()
            },
        );
        assert_eq!(second, Bytes::from_static(b"compressed-v2"));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "invalidate 後は圧縮結果キャッシュも破棄され、再圧縮されること"
        );
    }

    /// F-169: `revalidate_mtime = true` で本体が mtime 不一致によりリロード
    /// （TTL はまだ切れていない）された場合も、圧縮結果キャッシュが道連れに
    /// 破棄されること。TTL だけに委ねていた場合に見逃す不整合
    /// （本体は即時反映されるが圧縮結果だけ古いまま）を防いでいることの確認。
    // グローバル `COMPRESSED_CACHE` を経由するため #[serial]（理由は上の
    // `invalidate_also_drops_compressed_cache_variants` と同じ）。
    #[test]
    #[serial_test::serial]
    fn mtime_revalidation_reload_also_invalidates_compressed_cache() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        write_file(&dir, "f169_mtime.txt", b"v1");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "f169_mtime.txt");
        let mut cfg = test_cfg();
        cfg.revalidate_mtime = true;
        // TTL 自体は長いままにしておく（TTL 失効ではなく mtime 変化のみで
        // 本体が入れ替わることを確認するため）。
        cfg.valid_duration_secs = 60;

        let _ = get(&cache, path, &cfg);

        let calls = AtomicUsize::new(0);
        let first = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"compressed-v1".to_vec()
            },
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // TTL がまだ残っている間はヒットする（再圧縮されない）ことも確認。
        let hit_before = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"should-not-run".to_vec()
            },
        );
        assert_eq!(hit_before, first);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // mtime を確実に進めるため 1.1 秒待ってから書き換える（秒単位分解能の
        // ファイルシステムでも変化を保証する。`tests/integration_tests.rs` の
        // `test_cert_mtime_changes_after_update` と同じ手法）。
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(Duration::from_millis(1100));
        {
            let mut f = std::fs::File::create(dir.path().join("f169_mtime.txt")).unwrap();
            f.write_all(b"v2").unwrap();
        }

        // revalidate_mtime = true なので、TTL が残っていても mtime 不一致で
        // リロードされる。
        let reloaded = get(&cache, path, &cfg);
        assert_eq!(reloaded.as_deref(), Some(&b"v2"[..]));

        // 圧縮結果キャッシュも道連れに破棄されているはず。
        let second = super::super::compressed::get_or_compress(
            path,
            crate::config::AcceptedEncoding::Zstd,
            3,
            Default::default(),
            Default::default(),
            &cfg,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                b"compressed-v2".to_vec()
            },
        );
        assert_eq!(second, Bytes::from_static(b"compressed-v2"));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "mtime 再検証によるリロード後は圧縮結果も再計算されること"
        );
    }

    /// F-150: `get_cached` はミス時にロードしないこと
    /// （存在するファイルパスを渡してもキャッシュに未登録なら `None` を返し、
    /// キャッシュ件数・ミスカウンタ以外の状態が増えないこと）。
    #[test]
    fn get_cached_does_not_load_on_miss() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        // 実在するファイルを用意するが、一度もロード/挿入していない。
        write_file(&dir, "uncached.txt", b"exists but not cached");
        let root_path = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root_path, "uncached.txt");
        let cfg = test_cfg();

        let result = block_on_fresh_thread(|| {
            futures::executor::block_on(cache.get_cached(path, &cfg, test_version(21)))
        });
        assert_eq!(result, None, "未登録なら実ファイルが存在してもミスになる");
        assert_eq!(
            cache.entries.len(),
            0,
            "get_cached はミス時にロード・挿入を一切行わない"
        );
    }

    /// F-150: `insert_bytes` → `get_cached` のラウンドトリップ。
    #[test]
    fn insert_bytes_then_get_cached_round_trip() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        // insert_bytes はパスをキーとしてのみ使うため、実ファイルの有無は問わない
        // （呼び出し元が既に読み込み済みのバイト列を渡す設計のため）。
        let root = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root, "in_memory_only.bin");
        let cfg = test_cfg();
        let payload = Bytes::from_static(b"round trip payload");
        let mime: Arc<str> = Arc::from("text/plain");

        let version = test_version(payload.len() as u64);
        cache.insert_bytes(path, payload.clone(), mime.clone(), &cfg, None, version);

        let hit = block_on_fresh_thread(|| {
            futures::executor::block_on(cache.get_cached(path, &cfg, version))
        });
        assert_eq!(
            hit,
            Some(payload),
            "insert_bytes で登録した内容がそのまま返る"
        );
        // B-349: 違う版（大きさ・更新時刻）を求められたら使わない
        for other in [
            test_version(version.len + 1),
            crate::cache::FileVersion {
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                ..version
            },
            // B-546: 大きさと更新時刻が同じ別のファイル
            crate::cache::FileVersion {
                id: crate::cache::FileId::for_test(9),
                ..version
            },
        ] {
            let miss = block_on_fresh_thread(|| {
                futures::executor::block_on(cache.get_cached(path, &cfg, other))
            });
            assert_eq!(miss, None, "{other:?}");
        }
    }

    /// F-150: `insert_bytes` は `max_file_size_bytes` 超過を拒否する。
    #[test]
    fn insert_bytes_rejects_oversized_payload() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root, "too_big.bin");
        let mut cfg = test_cfg();
        cfg.max_file_size_bytes = 4; // payload より小さい上限

        cache.insert_bytes(
            path,
            Bytes::from_static(b"too large"),
            Arc::from("text/plain"),
            &cfg,
            None,
            test_version(9),
        );

        assert_eq!(cache.entries.len(), 0, "上限を超えるバイト列は挿入されない");
        let hit = block_on_fresh_thread(|| {
            futures::executor::block_on(cache.get_cached(path, &cfg, test_version(9)))
        });
        assert_eq!(hit, None);
    }

    /// F-150: `cfg.enabled = false` のとき `insert_bytes` は登録しない。
    #[test]
    fn insert_bytes_noop_when_disabled() {
        let cache = ContentCache::new();
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let path = At::new(&root, "disabled.bin");
        let mut cfg = test_cfg();
        cfg.enabled = false;

        cache.insert_bytes(
            path,
            Bytes::from_static(b"data"),
            Arc::from("text/plain"),
            &cfg,
            None,
            test_version(4),
        );

        assert_eq!(cache.entries.len(), 0, "無効時は insert_bytes も何もしない");
    }

    /// グローバルシングルトン経由の公開 API（`insert_bytes`/`get_cached`/`invalidate`）が
    /// 正しく配線されていることの smoke test。
    // プロセスの本体キャッシュでは自分のキー（このハンドルの id）だけを触る。`clear` は自分の写しで確かめる（B-621 の
    // 7 回目: 以前はプロセスの本体キャッシュと圧縮結果を 2 回空にし、並列の試験が入れたエントリを消した〈6 回目に
    // `static_file` の試験が落ちた〉。並列の試験が入れても崩れないよう、全体の件数も見ない）
    #[test]
    fn public_api_smoke_test() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let at = At::new(&root, "smoke.txt");
        let cfg = test_cfg();
        let version = test_version(2);
        insert_bytes(
            at,
            Bytes::from_static(b"ok"),
            Arc::from("text/plain"),
            &cfg,
            version,
        );
        let data =
            block_on_fresh_thread(|| futures::executor::block_on(get_cached(at, &cfg, version)));
        assert_eq!(data.as_deref(), Some(&b"ok"[..]));
        assert!(is_cached(at));
        assert!(len() >= 1);

        // B-621: 閉じたルートの id の掃除はそのルートのエントリだけを捨てる
        let other = StaticRoot::open_dir_for_test(dir.path());
        insert_bytes(
            At::new(&other, "smoke.txt"),
            Bytes::from_static(b"ok"),
            Arc::from("text/plain"),
            &cfg,
            version,
        );
        sweep_ids(&[root.id()]);
        assert!(!is_cached(at));
        assert!(is_cached(At::new(&other, "smoke.txt")));

        invalidate(At::new(&other, "smoke.txt"));
        assert!(!is_cached(At::new(&other, "smoke.txt")));

        // `clear` は自分の写しで: 全部を除き、数も 0 に戻る
        let own = ContentCache::new();
        own.insert_bytes(
            at,
            Bytes::from_static(b"ok"),
            Arc::from("text/plain"),
            &cfg,
            None,
            version,
        );
        assert_eq!(own.entries.len(), 1);
        assert_eq!(own.total_bytes.load(Ordering::Relaxed), 2);
        own.clear();
        assert_eq!(own.entries.len(), 0);
        assert_eq!(own.total_bytes.load(Ordering::Relaxed), 0);
    }

    /// B-621 の 7 回目: `clear` と並行して入れても、数（`total_bytes`）はいつも残ったエントリの大きさの和で、残りを除いても
    /// 回らない（以前は空にした後に 0 を書いたので、空にした後のシャードへ入ったエントリの分が数から消えた）
    #[test]
    fn clear_keeps_the_byte_count_with_concurrent_inserts() {
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for t in 0..4u8 {
                let (cache, cfg, stop) = (&cache, &cfg, &stop);
                s.spawn(move || {
                    let mut i = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        // 先頭 8 バイトはルートの id（0 はどのハンドルも使わない）
                        let mut key = vec![0u8; 8];
                        key.extend_from_slice(format!("t{t}/f{}", i % 64).as_bytes());
                        let len = 1 + (i % 7) as usize;
                        cache.try_insert(
                            key.into_boxed_slice(),
                            CachedContent {
                                data: Bytes::from(vec![t; len]),
                                len: len as u64,
                                mtime: None,
                                mime_type: Arc::from("text/plain"),
                                cached_at: Instant::now(),
                                stamp: None,
                                version: None,
                            },
                            cfg,
                        );
                        i = i.wrapping_add(1);
                    }
                });
            }
            let end = Instant::now() + Duration::from_millis(300);
            while Instant::now() < end {
                cache.clear();
                std::thread::yield_now();
            }
            stop.store(true, Ordering::Relaxed);
        });
        let sum: u64 = cache.entries.iter().map(|e| e.value().len).sum();
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), sum);
        let keys: Vec<Box<[u8]>> = cache.entries.iter().map(|e| e.key().clone()).collect();
        for k in &keys {
            cache.invalidate_key(k);
        }
        assert_eq!(cache.entries.len(), 0);
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
    }
}
