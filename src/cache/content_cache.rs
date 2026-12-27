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
//! ファイルを開いて版が分かった後、**読む前に** [`room`] で見極める（B-1198）: 同じ版の本体が在ればそれを使い、
//! 上限（後述）に空きが在れば場所（[`Place`]）を取ってから読んで入れる。応答は入れた本体を分け合い、大きさは本体の持ち主
//! （[`Charge`]）が数えるので、読んでいる間も送っている間も、表から除いた後も、メモリは `max_total_bytes` の数えの中に在る。
//! 空きが無ければ読まずに、キャッシュに入らない大きさと同じに扱う（64 KiB を超える本体は、ワーカーの枠で数えるか、塊で送る）。
//!
//! 有効期限が切れた・監視の世代が変わった本体は、ファイルが同じ版のままでも、読み直して中身を比べてから使い続ける（[`Stale`]。
//! B-1220）。
//!
//! ## mtime 再検証（`revalidate_mtime`、デフォルト `false`）
//!
//! true にするとキャッシュヒット時に毎回 `stat` を実行して mtime を比較する
//! （オフロード往復が復活し、ホットパスに 1 syscall が戻る）。false のままだと
//! ファイル更新は TTL（`valid_duration_secs`。変わったばかりのファイルは [`RECENT_SECS`] まで）が切れるまで反映されない。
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

use super::local::{self, Dead, Grave, Held, Local, LocalAccess, ThisThread};
use super::root::At;
use super::KeyHash;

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

impl StaticContentCacheConfig {
    /// `len` バイトの本体が、空のキャッシュになら入るか
    // F-408: 合計の上限より大きいファイル・件数の上限が 0 のキャッシュには入ることがない
    #[inline]
    pub(super) fn admits(&self, len: u64) -> bool {
        self.enabled
            && self.max_entries != 0
            && len <= self.max_file_size_bytes
            && len <= self.max_total_bytes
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

/// ワーカーの索引（本体と圧縮結果）の上限（プロセス全体の値。設定の読み込みで、`[static_file_cache]` と全ルートの
/// `[route.static_file_cache]` の上限の大きい方にする。ルートの上限はグローバルより大きくできるので、共有の表はどのルートの
/// 上限よりも多くは持たない。引いた要求のルートの上限では外さない。F-361 の見直し 4）
static INDEX_MAX_ENTRIES: AtomicUsize = AtomicUsize::new(1024);
static INDEX_MAX_BYTES: AtomicU64 = AtomicU64::new(64 * 1024 * 1024);

/// ワーカーの索引の上限を決める（設定の読み込みの最後。`global` は `[static_file_cache]`、`routes` は File のルートの上書き）
pub fn configure_static_index_bounds<'a>(
    global: &StaticContentCacheConfig,
    routes: impl IntoIterator<Item = &'a StaticContentCacheRouteConfig>,
) {
    let (mut entries, mut bytes) = (global.max_entries, global.max_total_bytes);
    for r in routes {
        entries = entries.max(r.max_entries.unwrap_or(0));
        bytes = bytes.max(r.max_total_bytes.unwrap_or(0));
    }
    INDEX_MAX_ENTRIES.store(entries, Ordering::Relaxed);
    INDEX_MAX_BYTES.store(bytes, Ordering::Relaxed);
}

/// ワーカーの索引（本体・圧縮結果）の上限（件数, 大きさ）
#[inline]
pub(crate) fn index_bounds() -> (usize, u64) {
    (
        INDEX_MAX_ENTRIES.load(Ordering::Relaxed),
        INDEX_MAX_BYTES.load(Ordering::Relaxed),
    )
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

/// キャッシュされたファイル本体（F-361: 共有の表に入れた後は変わらない。変わるのは表から除いたときに立てる `dead` と、
/// 同じ版の入れ直しが延ばす有効期限〈`renewed_ns`〉だけ）
pub(crate) struct CachedContent {
    /// ファイル本体（参照カウント共有バッファ）
    data: Bytes,
    /// バイト数（`data.len()` と同じ）
    len: u64,
    /// 読み込み時点の mtime（`revalidate_mtime` 用。取得しない場合は `None`）
    mtime: Option<SystemTime>,
    /// キャッシュ時刻
    cached_at: Instant,
    /// 同じ版の入れ直し（B-496）が延ばした分（`cached_at` からのナノ秒）。書くのは有効期限の切れた後の同じ版の入れ直しだけ
    /// （有効期間に 1 回まで）で、当たりは読むだけ（F-361 の見直し 1・2）
    renewed_ns: AtomicU64,
    /// 設定の有効期間に掛ける上限（秒。[`max_age_secs`]。`u32::MAX` は上限なし。B-1220）
    // `u32` にすると `dead` の後ろの詰め物に入り、エントリが大きくならない
    max_age_secs: u32,
    /// 読み込む前に読んだ監視の世代（F-272）
    stamp: Option<super::watch::Stamp>,
    /// どの版のファイルから読んだか（B-349）
    version: Option<super::FileVersion>,
    /// 共有の表のキー（入れるときに付ける。ワーカーの索引がハッシュの同じ別の名前を引かないよう比べる）
    key: Option<Arc<[u8]>>,
    /// 共有の表から除いた（F-361）
    dead: Dead,
}

impl CachedContent {
    /// 当たりとして使えるか（監視の世代・版・有効期限）
    #[inline]
    fn usable(
        &self,
        now: Instant,
        cfg: &StaticContentCacheConfig,
        want: Option<super::FileVersion>,
    ) -> bool {
        // F-272: 監視しているルートが作った後に変わっていたら作り直す（原子変数の読み取り 1 回）
        super::watch::fresh(self.stamp, cfg.watch_gen)
            // B-349: 応答のヘッダを作ったエントリと違う版の本体は使わない（呼び出し元はその版を読み直す）
            && (want.is_none() || self.version == want)
            && self.alive_at(now, cfg)
    }

    /// 有効期限の中か（同じ版の入れ直しが延ばした分を足す）
    // 当たる要求ごとに通る。ナノ秒の整数 1 つずつで比べる（`Duration` を作ると、割り算と桁借りの分かれが要る）
    #[inline]
    fn alive_at(&self, now: Instant, cfg: &StaticContentCacheConfig) -> bool {
        const NANOS: u64 = 1_000_000_000;
        let age = now.saturating_duration_since(self.cached_at);
        let age = age.as_secs() * NANOS + u64::from(age.subsec_nanos());
        // 上限なし（`u32::MAX`）は、`u32` の秒（約 136 年）より長い設定をそこへ丸める（経過は届かないので期限なしのまま）
        let limit = cfg.valid_duration_secs.min(u64::from(self.max_age_secs));
        age.saturating_sub(self.renewed_ns.load(Ordering::Relaxed)) < limit.saturating_mul(NANOS)
    }

    /// 中身を確かめた同じ版（B-496・B-1220）: エントリ（本体・大きさ・`Arc`）はそのまま、有効期限が切れていれば延ばす（切れて
    /// いなければ何も書かない）。置き換えでも死でもない（ワーカーの索引の参照はそのまま使える）
    #[inline]
    fn renew(&self, now: Instant, cfg: &StaticContentCacheConfig) {
        if !self.alive_at(now, cfg) {
            let ns = now.saturating_duration_since(self.cached_at).as_nanos();
            self.renewed_ns
                .store(u64::try_from(ns).unwrap_or(u64::MAX), Ordering::Relaxed);
        }
    }

    /// 中身を確かめ直さずに使えるか（有効期限の中で、監視の世代も今のもの）
    #[inline]
    fn current(&self, now: Instant, cfg: &StaticContentCacheConfig) -> bool {
        super::watch::fresh(self.stamp, cfg.watch_gen) && self.alive_at(now, cfg)
    }

    /// 同じ版か（更新時刻の分からない版は、同じ大きさの書き換えを見分けられないので、同じとみなさない）
    #[inline]
    fn same_file(&self, version: super::FileVersion) -> bool {
        version.modified.is_some() && self.version == Some(version)
    }

    #[inline]
    fn key(&self) -> &[u8] {
        self.key.as_deref().unwrap_or_default()
    }
}

/// 変わったばかりのファイルの本体を、中身を確かめ直さずに使う秒数（B-1220）。
///
/// 大きさを変えない上書きの途中で読むと、書き終わったファイルも同じ版（大きさ・更新時刻・変更時刻）になり得る: 時刻はカーネルの
/// 刻み（数 ms）か、ファイルシステムの刻み（粗いもので 1〜2 秒）でしか進まない。版の時刻から刻みの分だけ過ぎた後に読んだ本体なら、
/// その後の書き込みは版を変える。それより早く読んだ本体は、この秒数で読み直して比べる
const RECENT_SECS: u32 = 2;

/// 版 `version` の本体を今から読む時の、有効期間の上限（秒）。版の時刻（更新時刻と変更時刻の新しい方）が今から
/// [`RECENT_SECS`] より前なら上限なし
// 今の時刻は、読む前のもの（読むのに時間が掛かっても、読んだ中身がその版で落ち着いたものとみなさない）
fn max_age_secs(version: super::FileVersion) -> u32 {
    let settled = match version.modified.max(version.id.changed_at()) {
        Some(at) => wall_clock()
            .duration_since(at)
            .is_ok_and(|age| age >= Duration::from_secs(u64::from(RECENT_SECS))),
        // 時刻の分からない版は同じ版とみなされないので、当たらなくなれば必ず読み直す
        None => true,
    };
    if settled {
        u32::MAX
    } else {
        RECENT_SECS
    }
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドの止めた時計（[`clock`]・[`wall_clock`] の答え）
    static STOPPED: std::cell::Cell<Option<(Instant, SystemTime)>> =
        const { std::cell::Cell::new(None) };
    /// 試験用: このスレッドで場所が戻った回数（入れずに落とした・取りかけて戻した）
    static SLOTS_RETURNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 試験用: このスレッドが [`ContentCache::lookup`] を呼んだ回数
    static LOOKUPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 試験用: 次に入れた直後に退かせるハンドル（入れた後の確かめを通す）
    static RETIRE_ON_INSERT: std::cell::RefCell<Option<Arc<super::StaticRoot>>> =
        const { std::cell::RefCell::new(None) };
}

/// 試験用: このスレッドの時計を、ファイルの時刻と比べる側が `wall` の所で止める
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) fn stop_clock_at(wall: SystemTime) {
    STOPPED.set(Some((crate::runtime::time::coarse_now(), wall)));
}

/// 試験用: このスレッドの時計を進めて止める（実際には待たない）
#[cfg(test)]
pub(crate) fn advance_clock(by: Duration) {
    let (now, wall) = (clock(), wall_clock());
    STOPPED.set(Some((now + by, wall + by)));
}

/// 有効期限の時計
#[inline]
fn clock() -> Instant {
    #[cfg(test)]
    if let Some((now, _)) = STOPPED.get() {
        return now;
    }
    crate::runtime::time::coarse_now()
}

/// ファイルの時刻と比べる時計（当たらなかった要求だけが読む）
fn wall_clock() -> SystemTime {
    #[cfg(test)]
    if let Some((_, now)) = STOPPED.get() {
        return now;
    }
    SystemTime::now()
}

/// [`room`] の答え（B-1198）
pub(super) enum Room<'c> {
    /// 使える同じ版の本体が在った（読まずに、これを送る）
    Stored(Bytes),
    /// 入る場所を取った（読んで [`Place::fill`] へ渡す）
    Reserved(Place<'c>),
    /// 入らない（無効・大きすぎる・満杯・退いたハンドル）
    Full,
}

/// 同じ版だが、有効期限が切れているか監視の世代の変わった本体（B-1220）。呼び出し側はファイルを読んで [`Self::body`] と比べ、
/// 答えを [`Self::settle`] へ渡す
// 以前は、同じ版なら読まずに期限を延ばしたので、上書きの途中で読んだ本体を、ファイルが次に変わるまで返し続けた
pub(crate) struct Stale<'c> {
    cache: &'c ContentCache,
    body: Bytes,
    /// 見つけた時刻と、その時に決めた有効期間の上限（どちらもファイルを読む前）
    found: Instant,
    max_age_secs: u32,
}

impl<'c> Stale<'c> {
    /// 表の本体（ファイルの中身と比べる）
    #[inline]
    pub(crate) fn body(&self) -> &[u8] {
        &self.body
    }

    /// 比べた答え `same` で決める: 同じなら期限を延ばして使い、違えば表から（圧縮結果も）除いて、読む場所を取る
    /// （読み直した本体は、版の時刻に依らず [`RECENT_SECS`] 秒で確かめ直す）。`stamp` はファイルを開く前に読んだ監視の世代
    pub(super) fn settle(
        self,
        same: bool,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) -> Room<'c> {
        let cache = self.cache;
        // 比べている間に、ほかの要求が入れ替えたエントリには触れない
        let start = self.body.as_ptr();
        let same_body = |e: &CachedContent| e.data.as_ptr() == start && e.same_file(version);
        if same {
            cache.confirm(at, cfg, stamp, self.found, self.max_age_secs, same_body);
            return Room::Stored(self.body);
        }
        at.with_key(|k| cache.remove(k, same_body));
        // 前の本体の数えを（ほかに持つ者が居なければ）戻してから、場所を取る
        drop(self.body);
        let mut room = cache.reserve(version, cfg);
        // 同じ版で中身が違うのは、書き換わっている最中の印。開いたファイルのキャッシュの古い版で読むと時刻は落ち着いて
        // 見えるので、版の時刻で決めずに短くする（もう 1 度比べて同じなら、設定の期限に戻る）
        if let Room::Reserved(place) = &mut room {
            place.max_age_secs = RECENT_SECS;
        }
        room
    }
}

/// 表の件数の 1 つ（表に入れれば、除く側が戻す）
struct Slot<'c>(&'c AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        #[cfg(test)]
        SLOTS_RETURNED.with(|n| n.set(n.get() + 1));
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 本体のキャッシュの合計に数えた `len` バイト（落とすと戻る）。本体の持ち主が持つので、表から除いた後も、最後の応答が本体を
/// 手放すまで数えに残る（B-1219）
// 以前は表のエントリが数えを持ち、除いた時に戻した: 書き換わり続けるファイルを読まずに求め続けるクライアントが、前の版の本体を
// 上限の外でいくつでも持てた
struct Charge {
    total: &'static AtomicU64,
    len: u64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.total.fetch_sub(self.len, Ordering::Relaxed);
    }
}

impl Charge {
    /// `data` の寿命に付ける（確保 1 回。返した `Bytes` の複製・切り出しは数えに触れず、最後の 1 つが落ちた時に 1 回だけ戻す）
    fn on(self, data: Bytes) -> Bytes {
        Bytes::from_owner(Charged {
            data,
            _charge: self,
        })
    }
}

/// 数えの付いた本体
struct Charged {
    data: Bytes,
    _charge: Charge,
}

impl AsRef<[u8]> for Charged {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// 本体を読む前に取った、表の 1 件と `len` バイト（B-1198）。入れずに落とすと戻る
pub(crate) struct Place<'c> {
    cache: &'c ContentCache,
    slot: Slot<'c>,
    charge: Charge,
    max_age_secs: u32,
}

impl Place<'_> {
    /// 読んだ本体を表に入れ、応答に使う本体（表と分け合うもの）を返す。
    ///
    /// 入れられなければ（読む間にハンドルが退いた・ファイルの長さが変わった）、取ったバイト数を本体の寿命に付けて返す: 分け合えない
    /// 本体も、送り終えるまで数えの中に在る（64 KiB までは数えない）
    pub(super) fn fill(
        self,
        at: At<'_>,
        data: Bytes,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) -> Bytes {
        let cache = self.cache;
        match cache.fill(self, at, data, cfg, stamp, version) {
            Ok(shared) => shared,
            Err((data, _)) if data.len() as u64 <= super::inflight::WHOLE_READ_MAX => data,
            Err((data, charge)) => charge.on(data),
        }
    }
}

/// ワーカーの索引に置くもの（共有の表のエントリと、このワーカーが要求に貸す本体。本体の `Bytes` は表のエントリの本体を
/// 持ち主にしてこのワーカーが作ったもので、要求ごとの複製はこのワーカーの参照カウントだけ。F-361）
pub(crate) struct LocalContent {
    e: Arc<CachedContent>,
    data: Bytes,
}

impl Held for LocalContent {
    #[inline]
    fn dead(&self) -> bool {
        self.e.dead.get()
    }
    #[inline]
    fn bytes(&self) -> u64 {
        self.e.len
    }
    fn retire(self, grave: &mut Grave) {
        // このワーカーが作った本体を先に手放す（エントリが本体を持っているので、ここで本体は解放されない）
        drop(self.data);
        if let Some(c) = Arc::into_inner(self.e) {
            grave.contents.push(c);
        }
    }
}

/// 静的コンテンツキャッシュの共有の表（F-361: ミスの経路・掃除・統計だけが触る。要求が当たるのはワーカーの索引）
struct ContentCache {
    /// キーはルートのハンドルの id とその下の名前（B-621。エントリの `key` と同じ確保）
    entries: DashMap<Arc<[u8]>, Arc<CachedContent>>,
    /// 本体の合計バイト数（読む前に [`Self::take`] が上限と比べて足し、本体の持ち主〈[`Charge`]〉が落ちた時に引く。表に在る本体と、
    /// 除いた後も応答・ワーカーの索引が持っている本体。B-1219）
    total_bytes: &'static AtomicU64,
    /// 表にあるエントリの数（読む前に取った場所を含む。除く側が錠の中で引く。`DashMap::len()` は全シャードを読むので使わない）
    count: AtomicUsize,
    /// 当たり・外れの数（F-321: スレッドごとに行を分けて数える）
    hits: crate::striped::StripedCounter,
    misses: crate::striped::StripedCounter,
}

impl ContentCache {
    /// 試験用: 自分だけの表と数え
    #[cfg(test)]
    fn new() -> Self {
        Self::with_total(Box::leak(Box::new(AtomicU64::new(0))))
    }

    fn with_total(total_bytes: &'static AtomicU64) -> Self {
        Self {
            entries: DashMap::with_capacity(256),
            total_bytes,
            count: AtomicUsize::new(0),
            hits: crate::striped::StripedCounter::new(),
            misses: crate::striped::StripedCounter::new(),
        }
    }

    /// 1 件と `len` バイトを取る（上限を超えるなら取らない）
    // 満杯の時に共有の行へ書かないよう、足してから戻すのでなく、件数も合計も比べてから足す（書いてから戻すのは、比べた後に
    // ほかの要求が先に取った時だけ）
    fn take(&self, len: u64, cfg: &StaticContentCacheConfig) -> Option<(Slot<'_>, Charge)> {
        const RELAXED: Ordering = Ordering::Relaxed;
        let with = |total: u64| {
            total
                .checked_add(len)
                .filter(|sum| *sum <= cfg.max_total_bytes)
        };
        let mut total = self.total_bytes.load(RELAXED);
        with(total)?;
        // `fetch_update` は新しい版の Rust で名前が変わった（古い名前は非推奨、新しい名前は MSRV に無い）ので使わない
        let mut n = self.count.load(RELAXED);
        let slot = loop {
            if n >= cfg.max_entries {
                return None;
            }
            match self.count.compare_exchange_weak(n, n + 1, RELAXED, RELAXED) {
                Ok(_) => break Slot(&self.count),
                Err(now) => n = now,
            }
        };
        loop {
            match self
                .total_bytes
                .compare_exchange_weak(total, with(total)?, RELAXED, RELAXED)
            {
                Ok(_) => break,
                Err(now) => total = now,
            }
        }
        let total = self.total_bytes;
        Some((slot, Charge { total, len }))
    }

    /// 版 `version` の本体を読む場所を取る
    fn reserve(&self, version: super::FileVersion, cfg: &StaticContentCacheConfig) -> Room<'_> {
        match self.take(version.len, cfg) {
            Some((slot, charge)) => Room::Reserved(Place {
                cache: self,
                slot,
                charge,
                max_age_secs: max_age_secs(version),
            }),
            None => Room::Full,
        }
    }

    /// 中身を確かめた本体（`same_body` が真のエントリ）を、`now` から使えるようにする
    fn confirm(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        now: Instant,
        max_age_secs: u32,
        same_body: impl Fn(&CachedContent) -> bool,
    ) {
        // 監視の世代も有効期間の上限も同じなら、期限を延ばすだけ（B-496・F-361 の見直し 1・2: 鍵もエントリも作らない）
        let replace = at.with_key(|k| {
            self.entries.get(k).is_some_and(|r| {
                let cur = r.value();
                if !same_body(cur) {
                    return false;
                }
                let in_place = super::watch::fresh(cur.stamp, cfg.watch_gen)
                    && cur.max_age_secs == max_age_secs;
                if in_place {
                    cur.renew(now, cfg);
                }
                !in_place
            })
        });
        if replace {
            if let Entry::Occupied(o) = self.entries.entry(at.shared_key()) {
                if same_body(o.get()) {
                    restamp(o, stamp, now, max_age_secs);
                }
            }
        }
    }

    /// 取った場所へ入れて、表にある本体を返す（`content.len` は取ったバイト数）。使える同じ版が先に入っていれば、入れずに場所を
    /// 戻し、先に入っていた本体を返す
    fn insert(
        &self,
        key: Arc<[u8]>,
        mut content: CachedContent,
        (slot, charge): (Slot<'_>, Charge),
        cfg: &StaticContentCacheConfig,
    ) -> Bytes {
        debug_assert_eq!(content.len, charge.len);
        // FreeBSD: 本体を共有メモリへ写す（h2c の DATA を sendfile(2) で送れるようにする。`super::shm` 参照）。返すのは写した
        // 方（読んだ方はここで手放す）
        #[cfg(target_os = "freebsd")]
        {
            content.data = super::shm::to_shm(content.data);
        }
        content.data = charge.on(content.data);
        content.key = Some(Arc::clone(&key));
        let body = content.data.clone();
        // **`entry()` が返す値を持っている間は `self.entries` のほかの操作（`len()` 等）を呼ばない**（シャードの write
        // ロックを持ったまま同じシャードを読みに行き、自己デッドロックする。F-146 で実測）
        match self.entries.entry(key) {
            Entry::Occupied(mut o) => {
                // [`Self::room`] が読む前に見るので、使える同じ版が在るのは同時に読んだ要求だけ。先のものを使う（エントリも
                // 圧縮結果もそのまま。B-496）。期限切れ・前の世代のものは中身を確かめていないので、今読んだもので置き換える
                if let Some(v) = content.version {
                    let cur = o.get();
                    if cur.same_file(v) && cur.current(clock(), cfg) {
                        return cur.data.clone();
                    }
                }
                let old = o.insert(Arc::new(content));
                // 件数は新しいエントリのもの。前のエントリの分を戻す（前の本体の大きさは、最後に持つ者が手放した時に戻る）
                std::mem::forget(slot);
                self.count.fetch_sub(1, Ordering::Relaxed);
                old.dead.set();
                // F-169: 本体を上書きしたので、古い内容に対する圧縮結果を必ず道連れにする。TTL だけに委ねると、
                // `revalidate_mtime = true` の構成で「本体は即時反映されるが圧縮結果だけ古いまま」という不整合を生む
                // （本改修で最も壊しやすい点）。錠を出てから捨てる
                let key = Arc::clone(o.key());
                drop(o);
                local::note_death();
                drop(old);
                super::compressed::invalidate(&key);
            }
            Entry::Vacant(v) => {
                v.insert(Arc::new(content));
                std::mem::forget(slot);
            }
        }
        body
    }

    /// 開いたファイル（版は `version`）の本体を、読む前に見極める（B-1198）。当たらなかった要求だけが呼ぶ。
    ///
    /// 使える同じ版が在ればその本体を返し、期限の切れた・監視の世代の変わった同じ版は [`Stale`] で返す（呼び出し側が中身を
    /// 比べる）。違う版が在れば、もう当たらないので先に除く。`opened` は `version` が今開いたファイルのものか（偽なら、開いた
    /// ファイルのキャッシュから借りた版。使える同じ版が在るのに当たらなかったのは、`revalidate_mtime` が今のファイルは違うと
    /// 見た時なので、在る本体を返さない）
    fn room(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        version: super::FileVersion,
        opened: bool,
    ) -> Result<Room<'_>, Stale<'_>> {
        if !cfg.admits(version.len) || !at.root.is_current() {
            return Ok(Room::Full);
        }
        let now = clock();
        // 有るか。有れば、同じ版の本体（`None` は違う版）と、そのまま使えるか
        let found = at.with_key(|k| {
            self.entries.get(k).map(|r| {
                let cur = r.value();
                cur.same_file(version)
                    .then(|| (cur.data.clone(), cur.current(now, cfg)))
            })
        });
        match found {
            Some(Some((data, true))) => {
                return Ok(if opened || !cfg.revalidate_mtime {
                    Room::Stored(data)
                } else {
                    Room::Full
                });
            }
            Some(Some((body, false))) => {
                return Err(Stale {
                    cache: self,
                    body,
                    found: now,
                    max_age_secs: max_age_secs(version),
                });
            }
            Some(None) => at.with_key(|k| self.remove(k, |old| !old.same_file(version))),
            None => {}
        }
        Ok(self.reserve(version, cfg))
    }

    /// 取った場所 `place` へ、読んだ本体を入れる。入れられなければ本体と、取ったバイト数を返す（件数は戻す）。
    ///
    /// 退いたハンドル（切り替え・リロードの後）で読んだものは入れない（B-621。その id は掃除済み）。表に入れるだけで、ワーカーの
    /// 索引には次に当たったときに入る
    fn fill(
        &self,
        place: Place<'_>,
        at: At<'_>,
        data: Bytes,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) -> Result<Bytes, (Bytes, Charge)> {
        let Place {
            slot,
            charge,
            max_age_secs,
            ..
        } = place;
        // 読む間に長さが変わったファイルは入れない（見出しの長さと食い違う本体を、後の要求へ返さない）
        if data.len() as u64 != charge.len || !at.root.is_current() {
            return Err((data, charge));
        }
        #[cfg(test)]
        SLOW_PUTS.with(|n| n.set(n.get() + 1));
        let content = CachedContent {
            data,
            len: charge.len,
            // `revalidate_mtime` の比較に使う更新時刻は、読んだファイルの版の更新時刻
            mtime: version.modified,
            cached_at: clock(),
            renewed_ns: AtomicU64::new(0),
            max_age_secs,
            stamp,
            version: Some(version),
            key: None,
            dead: Dead::default(),
        };
        let body = self.insert(at.shared_key(), content, (slot, charge), cfg);
        #[cfg(test)]
        if let Some(root) = RETIRE_ON_INSERT.with(|r| r.borrow_mut().take()) {
            root.retire_for_test();
        }
        // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（読んでいる間に切り替え・リロードが退かせて掃除を済ませて
        // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
        if !at.root.is_current() {
            self.invalidate(at);
        }
        Ok(body)
    }

    fn invalidate(&self, at: At<'_>) {
        at.with_key(|key| self.invalidate_key(key));
    }

    fn invalidate_key(&self, path: &[u8]) {
        self.remove(path, |_| true);
    }

    /// `path` のエントリを、`gone` が真なら除く（件数だけを引く。大きさは本体の持ち主が落ちた時に戻る）
    fn remove(&self, path: &[u8], gone: impl Fn(&CachedContent) -> bool) {
        let removed = self.entries.remove_if(path, |_, old| {
            if !gone(old) {
                return false;
            }
            old.dead.set();
            self.count.fetch_sub(1, Ordering::Relaxed);
            true
        });
        if removed.is_some() {
            local::note_death();
        }
        drop(removed);
        // F-169: 本体キャッシュの明示的な無効化（例: 読み込み失敗時の 404 フォール
        // バック）は、同じパスの圧縮結果も道連れにしないと「古い圧縮結果を返し続ける」
        // 不整合を生む。`super::compressed::invalidate` はパス未登録でも副作用が
        // 無いため、本体側に該当エントリが無かった場合も安全に呼べる。
        super::compressed::invalidate(path);
    }

    /// `keep` が偽のエントリを除く。数は除くシャードの錠の中で引く（B-621 の 7 回目: 以前は空にした後に 0 を書いた。
    /// `DashMap` はシャードを 1 つずつ空にするので、空にした後のシャードへ並行して入ったエントリの分まで数から消え、
    /// そのエントリを後で除く `invalidate`・掃除が引いて u64 の上限近くへ回り、プロセスの全部の挿入を断った）
    fn retain(&self, keep: impl Fn(&[u8]) -> bool) {
        let mut killed = false;
        self.entries.retain(|k, v| {
            if keep(k) {
                return true;
            }
            v.dead.set();
            self.count.fetch_sub(1, Ordering::Relaxed);
            killed = true;
            false
        });
        if killed {
            local::note_death();
        }
    }

    /// 全部のエントリを除く（圧縮結果は呼び出し元の公開の `clear()` が捨てる）
    fn clear(&self) {
        self.retain(|_| false);
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ。圧縮結果は `compressed` が捨てる）
    fn sweep(&self, ids: &[u64]) {
        self.retain(|k| !super::root::key_has_id(k, ids));
    }

    /// 当たりだけを引く（I/O をしない）。ワーカーは自分の索引を引き（このワーカーの参照カウントの加算だけ）、無ければ
    /// 共有の表を引いてそのエントリを索引に入れる。ほかのスレッドは共有の表だけを引く。本体と、`revalidate_mtime` の
    /// 比べに使う更新時刻を返す
    fn lookup(
        &self,
        l: &Local,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        want: Option<super::FileVersion>,
    ) -> Option<(Bytes, Option<SystemTime>)> {
        #[cfg(test)]
        LOOKUPS.with(|n| n.set(n.get() + 1));
        let now = clock();
        if !l.is_worker() {
            let e = at.with_key(|k| self.entries.get(k).map(|r| Arc::clone(r.value())))?;
            return e.usable(now, cfg, want).then(|| (e.data.clone(), e.mtime));
        }
        l.tick(now);
        let h = l.key_of(at);
        let (hit, stale) = {
            let idx = l.contents.borrow();
            match idx.get(h) {
                Some(c) if at.matches(c.e.key()) => {
                    if !c.dead() && c.e.usable(now, cfg, want) {
                        (Some((c.data.clone(), c.e.mtime)), false)
                    } else {
                        (None, true)
                    }
                }
                _ => (None, false),
            }
        };
        if hit.is_some() {
            return hit;
        }
        if stale {
            // 借用を終えてから手放す（最後の参照ならプールが解放する）
            let old = l.contents.borrow_mut().remove(h);
            if let Some(old) = old {
                l.retire(old);
            }
        }
        // 冷たい経路: 共有の表を引き、使えれば索引に入れる
        let e = at.with_key(|k| self.entries.get(k).map(|r| Arc::clone(r.value())))?;
        if e.dead.get() || !e.usable(now, cfg, want) {
            return None;
        }
        let mtime = e.mtime;
        if cfg.max_entries == 0 || cfg.max_total_bytes == 0 {
            // このルートは入れない（索引に入れず、ほかのルートの索引も外さない）
            return Some((e.data.clone(), mtime));
        }
        let data = adopt(l, h, e);
        Some((data, mtime))
    }

    /// キャッシュヒット判定のみを行う（ロードは一切行わない）。
    ///
    /// ヒット時はホットパス規則どおり syscall・アロケーション・オフロードを一切行わず、ワーカーの索引の本体の
    /// `Bytes::clone()`（このワーカーの参照カウントの加算）のみで返す（`revalidate_mtime` 有効時のみ例外的に、ルートの
    /// ハンドルの下で開いて更新時刻を読む offload が入る）。
    async fn try_hit_in<L: LocalAccess>(
        &self,
        l: L,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        want: Option<super::FileVersion>,
    ) -> Option<Bytes> {
        if !cfg.enabled {
            return None;
        }
        let (data, cached_mtime) = l.with(|l| self.lookup(l, at, cfg, want))?;
        if !cfg.revalidate_mtime {
            self.hits.incr();
            return Some(data);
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
            return Some(data);
        }
        // mtime 不一致: 陳腐化しているため呼び出し元は再読み込みへフォールスルーする。
        None
    }

    /// 試験用: [`Self::try_hit_in`] をこのスレッドの索引で（以前の形: 本体と、捨てられていた MIME の代わりの `()`）
    #[cfg(test)]
    async fn try_hit(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        want: Option<super::FileVersion>,
    ) -> Option<(Bytes, ())> {
        self.try_hit_in(ThisThread, at, cfg, want)
            .await
            .map(|d| (d, ()))
    }

    /// キャッシュヒット時のみ内容を返す（F-150）。ミス時は一切ロードしない
    /// （呼び出し元が既に開いている fd から自前で読み込み、`insert_bytes` で登録する
    /// 設計を前提とする。HTTP/1.1 のユーザー空間 TLS 静的配信向け）。
    async fn get_cached_in<L: LocalAccess>(
        &self,
        l: L,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        version: super::FileVersion,
    ) -> Option<Bytes> {
        match self.try_hit_in(l, at, cfg, Some(version)).await {
            Some(data) => Some(data),
            None => {
                self.misses.incr();
                None
            }
        }
    }

    /// 試験用: [`Self::get_cached_in`] をこのスレッドの索引で
    #[cfg(test)]
    async fn get_cached(
        &self,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        version: super::FileVersion,
    ) -> Option<Bytes> {
        self.get_cached_in(ThisThread, at, cfg, version).await
    }

    /// 試験用: 読み込み済みのバイト列を入れる（静的配信と同じく、[`Self::room`] で見極めてから [`Self::fill`] で入れる）
    #[cfg(test)]
    fn put(
        &self,
        at: At<'_>,
        data: Bytes,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) {
        let room = self.room(at, cfg, version, true).unwrap_or_else(|old| {
            let same = old.body() == &data[..];
            old.settle(same, at, cfg, stamp, version)
        });
        if let Room::Reserved(place) = room {
            let _ = self.fill(place, at, data, cfg, stamp, version);
        }
    }

    /// 試験用: 見極めずに入れる（同時に読んだ要求の経路）
    #[cfg(test)]
    fn try_insert(&self, key: Arc<[u8]>, content: CachedContent, cfg: &StaticContentCacheConfig) {
        if let Some(taken) = self.take(content.len, cfg) {
            self.insert(key, content, taken, cfg);
        }
    }

    /// 試験用: 以前の形の [`Self::put`]（MIME は使わない）
    #[cfg(test)]
    fn insert_bytes(
        &self,
        at: At<'_>,
        data: Bytes,
        _mime: Arc<str>,
        cfg: &StaticContentCacheConfig,
        stamp: Option<super::watch::Stamp>,
        version: super::FileVersion,
    ) {
        self.put(at, data, cfg, stamp, version);
    }
}

/// 中身を確かめた同じ版のエントリを、本体と大きさはそのまま、新しい監視の世代・有効期間の上限のものに置き換える（世代の変わった
/// エントリはどのワーカーも使わないので、置き換えは要る。数は動かない）
fn restamp(
    mut o: dashmap::mapref::entry::OccupiedEntry<'_, Arc<[u8]>, Arc<CachedContent>>,
    stamp: Option<super::watch::Stamp>,
    now: Instant,
    max_age_secs: u32,
) {
    let cur = o.get();
    let refreshed = CachedContent {
        data: cur.data.clone(),
        len: cur.len,
        mtime: cur.mtime,
        cached_at: now,
        renewed_ns: AtomicU64::new(0),
        max_age_secs,
        stamp,
        version: cur.version,
        key: cur.key.clone(),
        dead: Dead::default(),
    };
    let old = o.insert(Arc::new(refreshed));
    old.dead.set();
    drop(o);
    local::note_death();
    // 本体は新しいエントリが持つので、ここで解放されるのはエントリの入れ物だけ
    drop(old);
}

/// 共有の表のエントリをワーカーの索引に入れて、要求に貸す本体を返す（冷たい経路。本体はエントリの本体を持ち主にして
/// このワーカーが作る。索引がプロセス全体の上限〈[`index_bounds`]。件数・大きさ〉に達していれば決まった順で外す。外したもの・
/// 置き換えたものは借用を終えてから手放す）
fn adopt(l: &Local, h: KeyHash, e: Arc<CachedContent>) -> Bytes {
    let data = Bytes::from_owner(e.data.clone());
    let len = e.len;
    let (max_entries, max_bytes) = index_bounds();
    let mut out = Vec::new();
    let old = {
        let mut idx = l.contents.borrow_mut();
        if idx.get(h).is_none() {
            l.make_room(&mut idx, max_entries.max(1), max_bytes, len, &mut out);
        }
        idx.insert(
            h,
            LocalContent {
                e,
                data: data.clone(),
            },
        )
    };
    l.retire_all(old.into_iter().chain(out));
    data
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドの [`ContentCache::fill`] がエントリを作った（鍵とエントリを確保した）回数
    static SLOW_PUTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 試験用: このスレッドの `fill` がエントリを作った回数
#[cfg(test)]
pub(crate) fn slow_puts_here() -> u64 {
    SLOW_PUTS.with(std::cell::Cell::get)
}

#[cfg(test)]
impl CachedContent {
    /// 試験用: 入れるエントリ（`try_insert` を直接呼ぶ。同時に入れた要求の経路）
    fn for_test(data: Bytes, version: super::FileVersion) -> Self {
        Self {
            len: data.len() as u64,
            data,
            mtime: version.modified,
            cached_at: clock(),
            renewed_ns: AtomicU64::new(0),
            max_age_secs: u32::MAX,
            stamp: None,
            version: Some(version),
            key: None,
            dead: Dead::default(),
        }
    }
}

static CONTENT_CACHE: Lazy<ContentCache> = Lazy::new(|| {
    /// 隣の行（要求ごとに読む設定の値など）と混ざらない数え
    #[repr(align(128))]
    struct Total(AtomicU64);
    static TOTAL: Total = Total(AtomicU64::new(0));
    ContentCache::with_total(&TOTAL.0)
});

/// キャッシュヒット時のみ内容を返す（グローバルシングルトン、F-150）。
/// ミス時は一切ロードしない。詳細は `ContentCache::get_cached` 参照。
///
/// `version` は応答のヘッダを作った open_file_cache のエントリの版（B-349）。違う版の本体はミスにする。
pub async fn get_cached(
    at: At<'_>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
) -> Option<Bytes> {
    CONTENT_CACHE
        .get_cached_in(ThisThread, at, cfg, version)
        .await
}

/// [`get_cached`] の、使う索引を選べる版
pub(crate) async fn get_cached_in<L: LocalAccess>(
    l: L,
    at: At<'_>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
) -> Option<Bytes> {
    CONTENT_CACHE.get_cached_in(l, at, cfg, version).await
}

/// 開いたファイルの本体を、読む前に見極める（詳細は `ContentCache::room`。B-1198）
pub(super) fn room(
    at: At<'_>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
    opened: bool,
) -> Result<Room<'static>, Stale<'static>> {
    CONTENT_CACHE.room(at, cfg, version, opened)
}

/// 今開いたファイルと同じ版の本体が当たればそれを返す（I/O をしない。ワーカーは自分の索引から。B-1198）。`revalidate_mtime`
/// でも開き直さない（版は今開いて読んだもの）
#[cfg(target_os = "linux")]
pub(super) fn hit_opened<L: LocalAccess>(
    l: L,
    at: At<'_>,
    cfg: &StaticContentCacheConfig,
    version: super::FileVersion,
) -> Option<Bytes> {
    // 入ることの無い大きさのファイルでは、索引も表も引かない。更新時刻の分からない版は、同じ大きさの書き換えを見分けられない
    if !cfg.admits(version.len) || version.modified.is_none() {
        return None;
    }
    match l.with(|l| CONTENT_CACHE.lookup(l, at, cfg, Some(version))) {
        Some((data, _)) => {
            CONTENT_CACHE.hits.incr();
            Some(data)
        }
        None => {
            CONTENT_CACHE.misses.incr();
            None
        }
    }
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
            .expect("there is room")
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
        // なら版が違う: 前の本体を残さず、圧縮し直す（B-546）。本体は版と同じ長さにする（違えば入れない。B-1198）
        let other_file = crate::cache::FileVersion {
            id: crate::cache::FileId::for_test(2),
            ..v2
        };
        cache.insert_bytes(
            path,
            Bytes::from_static(b"V2"),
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
        assert_eq!(body, Some(Bytes::from_static(b"V2")));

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
            // 作ったばかりのファイルも落ち着いたものとして扱う（遅い機械で 2 秒の期限が切れない。B-1220）
            advance_clock(Duration::from_secs(60));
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
        assert_eq!(first.as_deref(), Some(&b"compressed-v1"[..]));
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
        assert_eq!(second.as_deref(), Some(&b"compressed-v2"[..]));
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
        assert_eq!(second.as_deref(), Some(&b"compressed-v2"[..]));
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
        CONTENT_CACHE.put(at, Bytes::from_static(b"ok"), &cfg, None, version);
        let data =
            block_on_fresh_thread(|| futures::executor::block_on(get_cached(at, &cfg, version)));
        assert_eq!(data.as_deref(), Some(&b"ok"[..]));
        assert!(is_cached(at));
        assert!(len() >= 1);

        // B-621: 閉じたルートの id の掃除はそのルートのエントリだけを捨てる
        let other = StaticRoot::open_dir_for_test(dir.path());
        CONTENT_CACHE.put(
            At::new(&other, "smoke.txt"),
            Bytes::from_static(b"ok"),
            &cfg,
            None,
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
                            Arc::from(key),
                            CachedContent {
                                data: Bytes::from(vec![t; len]),
                                len: len as u64,
                                mtime: None,
                                cached_at: Instant::now(),
                                renewed_ns: AtomicU64::new(0),
                                max_age_secs: u32::MAX,
                                stamp: None,
                                version: None,
                                key: None,
                                dead: Dead::default(),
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
        let keys: Vec<Arc<[u8]>> = cache.entries.iter().map(|e| e.key().clone()).collect();
        for k in &keys {
            cache.invalidate_key(k);
        }
        assert_eq!(cache.entries.len(), 0);
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
    }

    // ---- F-361: ワーカーの索引 ----

    fn worker(seed: u64) -> Local {
        let l = Local::new();
        l.make_worker(seed);
        l
    }

    fn hit_in(
        cache: &ContentCache,
        l: &Local,
        at: At<'_>,
        cfg: &StaticContentCacheConfig,
        want: crate::cache::FileVersion,
    ) -> Option<Bytes> {
        futures::executor::block_on(cache.get_cached_in(l, at, cfg, want))
    }

    fn stored(cache: &ContentCache, at: At<'_>) -> Option<Arc<CachedContent>> {
        at.with_key(|k| cache.entries.get(k).map(|r| Arc::clone(r.value())))
    }

    fn version(len: u64, id: u64) -> crate::cache::FileVersion {
        crate::cache::FileVersion {
            len,
            modified: None,
            id: crate::cache::FileId::for_test(id),
        }
    }

    /// ワーカーは自分の索引の本体（表の本体を持ち主にしたこのワーカーの `Bytes`。コピーしない）を返し、要求ごとの複製は
    /// 表のエントリの参照カウントに触れない。別のワーカーは表のエントリを自分の索引に入れる
    #[test]
    fn a_worker_hits_its_own_body_and_another_worker_adopts_the_stored_body() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let at = At::new(&root, "a.css");
        let v = version(6, 1);
        let (w1, w2) = (worker(1), worker(2));
        assert!(hit_in(&cache, &w1, at, &cfg, v).is_none());
        cache.put(at, Bytes::from(b"body-1".to_vec()), &cfg, None, v);
        let e = stored(&cache, at).unwrap();
        assert_eq!(Arc::strong_count(&e), 2);

        let first = hit_in(&cache, &w1, at, &cfg, v).unwrap();
        assert_eq!(
            (&first[..], first.as_ptr()),
            (&b"body-1"[..], e.data.as_ptr())
        );
        assert_eq!(Arc::strong_count(&e), 3);
        let more: Vec<_> = (0..4)
            .map(|_| hit_in(&cache, &w1, at, &cfg, v).unwrap())
            .collect();
        assert!(more.iter().all(|b| b.as_ptr() == e.data.as_ptr()));
        assert_eq!(Arc::strong_count(&e), 3, "hits share w1's reference");
        assert!(hit_in(&cache, &w2, at, &cfg, v).is_some());
        assert_eq!(Arc::strong_count(&e), 4);
        assert_eq!((hits_of(&cache), cache.misses.get()), (6, 1));
        drop((first, more));
        drop(w1);
        drop(w2);
        assert_eq!(Arc::strong_count(&e), 2);
    }

    fn hits_of(cache: &ContentCache) -> u64 {
        cache.hits.get()
    }

    /// 別のワーカーが置き換えた・除いた本体は、次に引けば使わず、アイドル点で手放す。索引の大きさの上限はプロセス全体の値
    /// （[`index_bounds`]）で、引いた要求の設定の上限（25 バイト）ではない（F-361 の見直し 4。死んだ b はアイドル点まで
    /// 索引に残ってよい）。索引が持つ間、死んだ本体も合計に数える（B-1219）
    #[test]
    fn a_replaced_or_removed_body_is_not_used_and_is_released_at_the_idle_point() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        // 引く側の上限は 25 バイト、入れる側は既定
        let cfg = StaticContentCacheConfig {
            max_total_bytes: 25,
            ..test_cfg()
        };
        let big = test_cfg();
        let w = worker(3);
        let (a, b, c) = (
            At::new(&root, "a"),
            At::new(&root, "b"),
            At::new(&root, "c"),
        );
        let (v1, v2) = (version(10, 1), version(10, 2));
        cache.put(a, Bytes::from(vec![b'1'; 10]), &big, None, v1);
        cache.put(b, Bytes::from(vec![b'b'; 10]), &big, None, v1);
        assert!(hit_in(&cache, &w, a, &cfg, v1).is_some());
        assert!(hit_in(&cache, &w, b, &cfg, v1).is_some());
        let old = stored(&cache, a).unwrap();

        // 別の版で置き換える（ほかのワーカーのミスの経路）: 前のものは死に、引けば新しいものを使う
        cache.put(a, Bytes::from(vec![b'2'; 10]), &big, None, v2);
        assert!(old.dead.get());
        assert_eq!(Arc::strong_count(&old), 2, "w still holds it");
        assert_eq!(
            &hit_in(&cache, &w, a, &cfg, v2).unwrap()[..],
            &[b'2'; 10][..]
        );
        assert_eq!(
            Arc::strong_count(&old),
            1,
            "the stale reference was dropped"
        );

        // 除いて別の名前を入れる: 索引は死んだ b を持ったまま c を入れる（プロセス全体の上限の中）。死んだ b は引いても
        // 使わず、アイドル点で手放す
        let eb = stored(&cache, b).unwrap();
        cache.invalidate(b);
        cache.put(c, Bytes::from(vec![b'c'; 10]), &big, None, v1);
        assert!(hit_in(&cache, &w, c, &cfg, v1).is_some());
        {
            let (max_entries, max_bytes) = index_bounds();
            let idx = w.contents.borrow();
            assert_eq!(
                (idx.len(), idx.held_bytes()),
                (3, 30),
                "a, the dead b and c"
            );
            assert!(idx.len() <= max_entries && idx.held_bytes() <= max_bytes);
        }
        assert!(eb.dead.get());
        assert_eq!(Arc::strong_count(&eb), 2, "w still holds the dead b");
        w.sweep_idle();
        assert_eq!(Arc::strong_count(&eb), 1, "released at the idle point");
        assert_eq!(
            (w.contents.borrow().len(), w.contents.borrow().held_bytes()),
            (2, 20)
        );
        assert!(
            hit_in(&cache, &w, b, &cfg, v1).is_none(),
            "the dead b is not used"
        );
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 40);
        drop((old, eb));
        assert_eq!(
            (
                cache.count.load(Ordering::Relaxed),
                cache.total_bytes.load(Ordering::Relaxed)
            ),
            (2, 20)
        );

        // 空にする・閉じたルートの掃除: アイドル点で手放す
        for purge in ["clear", "sweep"] {
            cache.put(a, Bytes::from(vec![b'2'; 10]), &big, None, v2);
            assert!(hit_in(&cache, &w, a, &cfg, v2).is_some(), "{purge}");
            let e = stored(&cache, a).unwrap();
            match purge {
                "clear" => cache.clear(),
                _ => cache.sweep(&[root.id()]),
            }
            assert!(e.dead.get() && cache.entries.is_empty(), "{purge}");
            assert!(hit_in(&cache, &w, a, &cfg, v2).is_none(), "{purge}");
            w.sweep_idle();
            assert_eq!(Arc::strong_count(&e), 1, "{purge}");
            assert_eq!(w.contents.borrow().len(), 0, "{purge}");
        }
    }

    /// 監視しているルートの世代が進むと、どのワーカーの索引の本体も使わない
    #[test]
    fn a_watch_generation_change_is_a_miss_in_every_worker() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let gen = crate::cache::watch::WatchGen::for_test();
        let cfg = StaticContentCacheConfig {
            watch_gen: Some(gen),
            ..test_cfg()
        };
        let at = At::new(&root, "w");
        let v = version(1, 1);
        let (w1, w2) = (worker(4), worker(5));
        cache.put(
            at,
            Bytes::from_static(b"w"),
            &cfg,
            super::super::watch::stamp(Some(gen)),
            v,
        );
        assert!(hit_in(&cache, &w1, at, &cfg, v).is_some());
        assert!(hit_in(&cache, &w2, at, &cfg, v).is_some());
        gen.bump_for_test();
        assert!(hit_in(&cache, &w1, at, &cfg, v).is_none());
        assert!(hit_in(&cache, &w2, at, &cfg, v).is_none());
        assert_eq!(w1.contents.borrow().len(), 0, "the stale body was dropped");
    }

    /// 件数・大きさの上限で並行して入れても、表はちょうど上限まで入り、数は表と一致する（数は表の錠の中で上限と比べて
    /// 足す。B-690 と同じ形）
    #[test]
    fn limits_hold_exactly_when_threads_insert_at_the_limit_together() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        for (max_entries, max_total_bytes) in [(16, u64::MAX), (usize::MAX, 160)] {
            let cache = ContentCache::new();
            let cfg = StaticContentCacheConfig {
                max_entries,
                max_total_bytes,
                ..test_cfg()
            };
            std::thread::scope(|s| {
                for t in 0..8 {
                    let (cache, cfg, root) = (&cache, &cfg, &root);
                    s.spawn(move || {
                        for i in 0..64 {
                            let name = format!("t{t}-{i}");
                            cache.put(
                                At::new(root, &name),
                                Bytes::from_static(b"0123456789"),
                                cfg,
                                None,
                                version(10, 1),
                            );
                        }
                    });
                }
            });
            assert_eq!(
                (
                    cache.entries.len(),
                    cache.count.load(Ordering::Relaxed),
                    cache.total_bytes.load(Ordering::Relaxed)
                ),
                (16, 16, 160),
                "max_entries {max_entries} max_total_bytes {max_total_bytes}"
            );
        }
    }

    /// 更新時刻のある版（同じ版の入れ直しの比べに使う）
    fn dated_version(len: u64, id: u64) -> crate::cache::FileVersion {
        crate::cache::FileVersion {
            len,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000)),
            id: crate::cache::FileId::for_test(id),
        }
    }

    fn sum_of_lengths(cache: &ContentCache) -> u64 {
        cache.entries.iter().map(|e| e.value().len).sum()
    }

    /// 監視しているルートで世代が進んだ後の、同じ版の入れ直し: 前の世代のエントリは使えないので、中身が同じなら、本体はそのままで
    /// 新しい世代のエントリに置き換える（F-361 の 3 回目のレビュー c2-3）。同じ版でも中身が違えば、読んだ本体に替える（B-1220）。
    /// 大きさの数は表の長さの和と一致し、除けば 0 に戻る
    #[test]
    fn a_watched_same_version_refresh_after_a_generation_bump_keeps_the_byte_count() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let gen = crate::cache::watch::WatchGen::for_test();
        let cfg = StaticContentCacheConfig {
            watch_gen: Some(gen),
            ..test_cfg()
        };
        let stamp = || super::super::watch::stamp(Some(gen));
        let at = At::new(&root, "watched.js");
        let v = dated_version(100, 2);
        let total = |c: &ContentCache| c.total_bytes.load(Ordering::Relaxed);
        cache.put(at, Bytes::from(vec![b'a'; 100]), &cfg, stamp(), v);
        let first = stored(&cache, at).unwrap();
        gen.bump_for_test();
        let deaths = local::deaths_noted_here();
        cache.put(at, Bytes::from(vec![b'a'; 100]), &cfg, stamp(), v);
        let second = stored(&cache, at).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "replaced with the new generation"
        );
        assert!(first.dead.get());
        assert_eq!(local::deaths_noted_here() - deaths, 1);
        assert_eq!(second.data.as_ptr(), first.data.as_ptr(), "the same body");
        drop(first);
        assert_eq!((total(&cache), sum_of_lengths(&cache)), (100, 100));
        let w = worker(62);
        assert_eq!(
            hit_in(&cache, &w, at, &cfg, v).as_deref(),
            Some(&[b'a'; 100][..])
        );
        drop((w, second));
        gen.bump_for_test();
        cache.put(at, Bytes::from(vec![b'b'; 100]), &cfg, stamp(), v);
        let third = stored(&cache, at).unwrap();
        assert_eq!(&third.data[..], &[b'b'; 100][..], "read again");
        drop(third);
        assert_eq!((total(&cache), sum_of_lengths(&cache)), (100, 100));
        cache.invalidate(at);
        assert_eq!(
            (
                cache.entries.len(),
                cache.count.load(Ordering::Relaxed),
                total(&cache)
            ),
            (0, 0, 0),
            "the count went back to zero"
        );
    }

    /// 除いた本体の最後の参照を見回りが外すとき、FS のプールへ渡すのは見回りが終わったときの 1 回（N 件で
    /// ⌊N / GRAVE_FLUSH⌋ + 1 回まで）。見回りの途中の要求は、当たりも外れも渡さない（F-361 の 3 回目のレビュー c2-4）
    #[test]
    fn a_purge_hands_its_releases_to_the_pool_once_per_scan_not_once_per_step() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let w = worker(63);
        let v = version(1, 1);
        let names: Vec<String> = (0..600).map(|i| format!("p{i}")).collect();
        for n in &names {
            let at = At::new(&root, n);
            cache.put(at, Bytes::from_static(b"p"), &cfg, None, v);
            assert!(hit_in(&cache, &w, at, &cfg, v).is_some());
        }
        let keep = At::new(&root, "keep");
        assert_eq!(w.contents.borrow().len(), 600);
        // ほかの試験の死んだ数で始まった見回りがあれば終えておく（数えるのはこの試験の見回りだけ）
        w.sweep_idle();
        cache.clear();
        cache.put(keep, Bytes::from_static(b"k"), &cfg, None, v);
        assert!(hit_in(&cache, &w, keep, &cfg, v).is_some());
        let flushes = local::flushes_here();
        w.expire_tick_for_test();
        let mut lookups = 0;
        while w.contents.borrow().len() > 1 {
            assert!(hit_in(&cache, &w, keep, &cfg, v).is_some());
            lookups += 1;
            assert!(lookups <= 5, "the scan ends");
            if w.contents.borrow().len() > 1 {
                assert_eq!(
                    local::flushes_here(),
                    flushes,
                    "lookup {lookups}: no submission in the middle of the scan"
                );
                assert!(w.graved() > 0);
            }
        }
        assert!(lookups >= 2, "the scan took several lookups");
        assert_eq!(
            local::flushes_here() - flushes,
            1,
            "one submission for the scan"
        );
        assert_eq!(w.graved(), 0);
    }

    /// 同じ版を、読んだ長さの違う本体で入れ直しても（読む間の書き換え。fstat の後の `read_to_end` と正確な読み方の差）、
    /// 表のエントリは前のまま（本体・長さ）で、大きさの数は表の長さの和と一致し、除けば 0 に戻る。同時に入れた要求の経路
    /// （`try_insert` が錠の中で同じ版を見つける）でも同じ（F-361 の見直し 1）
    #[test]
    fn a_same_version_refresh_with_another_read_length_keeps_the_byte_count() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let at = At::new(&root, "grow.js");
        let v = dated_version(100, 1);
        let total = |c: &ContentCache| c.total_bytes.load(Ordering::Relaxed);
        cache.put(at, Bytes::from(vec![b'a'; 100]), &cfg, None, v);
        assert_eq!((total(&cache), sum_of_lengths(&cache)), (100, 100));
        cache.put(at, Bytes::from(vec![b'b'; 90]), &cfg, None, v);
        assert_eq!(total(&cache), sum_of_lengths(&cache), "put");
        cache.try_insert(
            at.shared_key(),
            CachedContent::for_test(Bytes::from(vec![b'c'; 80]), v),
            &cfg,
        );
        assert_eq!(total(&cache), sum_of_lengths(&cache), "try_insert");
        cache.try_insert(
            at.shared_key(),
            CachedContent::for_test(Bytes::from(vec![b'd'; 120]), v),
            &cfg,
        );
        assert_eq!(total(&cache), sum_of_lengths(&cache), "a longer read");
        cache.invalidate(at);
        assert_eq!(
            (
                cache.entries.len(),
                cache.count.load(Ordering::Relaxed),
                total(&cache)
            ),
            (0, 0, 0),
            "the count went back to zero"
        );
    }

    /// 変わらないファイルを要求ごとに入れ直しても（open_file_cache の当たらないルートの HTTP/2・HTTP/3）、鍵もエントリも
    /// 作らず（確保しない）、置き換えず（同じ `Arc`）、死んだ数を動かさない。有効期間が切れた後の入れ直しは期限を延ばす
    /// だけで、やはり置き換えず、ワーカーはまた当たる（F-361 の見直し 2）
    #[test]
    fn re_putting_an_unchanged_file_builds_nothing_and_kills_nothing() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = StaticContentCacheConfig {
            valid_duration_secs: 1,
            ..test_cfg()
        };
        let at = At::new(&root, "same.js");
        let v = dated_version(4, 1);
        advance_clock(Duration::ZERO);
        cache.put(at, Bytes::from_static(b"same"), &cfg, None, v);
        let e = stored(&cache, at).unwrap();
        let (deaths, built) = (local::deaths_noted_here(), slow_puts_here());
        for _ in 0..1000 {
            cache.put(at, Bytes::from_static(b"same"), &cfg, None, v);
        }
        assert!(
            Arc::ptr_eq(&stored(&cache, at).unwrap(), &e),
            "not replaced"
        );
        assert_eq!(local::deaths_noted_here() - deaths, 0, "no death");
        assert_eq!(slow_puts_here() - built, 0, "no key or entry was built");

        // 有効期間の後: 当たらない。入れ直しは期限を延ばすだけ（置き換えない・死なない・作らない）で、また当たる
        let w = worker(21);
        assert!(hit_in(&cache, &w, at, &cfg, v).is_some());
        advance_clock(Duration::from_secs(1));
        assert!(hit_in(&cache, &w, at, &cfg, v).is_none(), "expired");
        cache.put(at, Bytes::from_static(b"same"), &cfg, None, v);
        assert!(
            Arc::ptr_eq(&stored(&cache, at).unwrap(), &e),
            "renewed in place"
        );
        assert_eq!(
            local::deaths_noted_here() - deaths,
            0,
            "no death after expiry"
        );
        assert_eq!(slow_puts_here() - built, 0, "nothing built after expiry");
        assert!(hit_in(&cache, &w, at, &cfg, v).is_some(), "a hit again");
        assert_eq!(
            (
                cache.count.load(Ordering::Relaxed),
                cache.total_bytes.load(Ordering::Relaxed)
            ),
            (1, 4)
        );
    }

    /// B-1198: 読む前に場所を取り、入れた本体を応答と分け合う。同時に読んだ要求は、先に入った本体を使って場所を戻す。空きが
    /// 無ければ場所を取れず、読まずに落とした場所は戻る
    #[test]
    fn b1198_a_place_is_taken_before_the_read_and_the_stored_body_is_shared() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = StaticContentCacheConfig {
            max_total_bytes: 250,
            max_entries: 2,
            ..test_cfg()
        };
        let counts = || {
            (
                cache.count.load(Ordering::Relaxed),
                cache.total_bytes.load(Ordering::Relaxed),
            )
        };
        let v = dated_version(100, 1);
        let (a, b) = (At::new(&root, "a.js"), At::new(&root, "b.js"));
        let take = |at| match cache.room(at, &cfg, v, true) {
            Ok(Room::Reserved(place)) => Some(place),
            Ok(Room::Full) => None,
            _ => panic!("nothing is stored yet"),
        };
        let (first, second) = (take(a).expect("free"), take(a).expect("free"));
        assert_eq!(counts(), (2, 200), "counted before the read");
        assert!(take(b).is_none(), "no room is left while they read");
        let body = |c: u8| Bytes::from(vec![c; 100]);
        let one = cache
            .fill(first, a, body(b'1'), &cfg, None, v)
            .ok()
            .unwrap();
        let two = cache.fill(second, a, body(b'2'), &cfg, None, v);
        let two = two.ok().unwrap();
        let e = stored(&cache, a).unwrap();
        assert_eq!(one.as_ptr(), e.data.as_ptr(), "the response shares it");
        assert_eq!(two.as_ptr(), e.data.as_ptr(), "the late reader shares it");
        assert_eq!(counts(), (1, 100));
        drop(take(b).expect("room for one more"));
        assert_eq!(counts(), (1, 100), "an unread place is returned");
        // 同じ版は読まずに得る。借りた版（開いたファイルのキャッシュ）でも、`revalidate_mtime` のルートでなければ
        let again = |cfg, opened| match cache.room(a, cfg, v, opened) {
            Ok(Room::Stored(data)) => Some(data),
            Ok(Room::Full) => None,
            _ => panic!("the stored body is current"),
        };
        assert_eq!(again(&cfg, true).unwrap().as_ptr(), e.data.as_ptr());
        assert!(again(&cfg, false).is_some());
        let revalidate = StaticContentCacheConfig {
            revalidate_mtime: true,
            ..cfg
        };
        assert!(again(&revalidate, true).is_some());
        assert!(again(&revalidate, false).is_none());
        // 違う版は、もう当たらない前の版を先に除くので、満杯に近いキャッシュでも入れ替わる
        drop((one, two));
        assert_eq!(Arc::strong_count(&e), 2);
        let dead = Arc::downgrade(&e);
        drop(e);
        let v2 = dated_version(200, 2);
        let place = cache.room(a, &cfg, v2, true).ok().unwrap();
        assert!(dead.upgrade().is_none(), "the old version was dropped");
        assert_eq!(counts(), (1, 200));
        assert!(matches!(place, Room::Reserved(_)));
        drop(place);
        assert_eq!(counts(), (0, 0));
    }

    /// B-1198: 満杯（合計・件数のどちらでも）なら、取りかけて戻すことをせずに断る（共有の行へ書かない）
    #[test]
    fn b1198_a_full_cache_refuses_without_writing() {
        let cache = ContentCache::new();
        let cfg = StaticContentCacheConfig {
            max_total_bytes: 100,
            max_entries: 2,
            ..test_cfg()
        };
        let held = cache.take(60, &cfg).expect("free");
        let returned = || SLOTS_RETURNED.with(std::cell::Cell::get);
        let before = returned();
        assert!(cache.take(41, &cfg).is_none(), "over the total");
        let second = cache.take(40, &cfg).expect("up to the total");
        assert!(cache.take(0, &cfg).is_none(), "over the entries");
        assert_eq!(returned(), before, "nothing was taken and put back");
        drop((held, second));
        assert_eq!(returned() - before, 2);
    }

    /// B-1198: 入ることの無い大きさのファイルでは、索引も表も引かない（`open_file_cache` の無いルートは要求ごとに通る）
    #[cfg(target_os = "linux")]
    #[test]
    fn b1198_files_that_never_fit_do_not_look_up_the_cache() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let at = At::new(&root, "large.bin");
        let cfg = StaticContentCacheConfig {
            max_file_size_bytes: 1000,
            ..test_cfg()
        };
        let lookups = |len| {
            let before = LOOKUPS.get();
            assert!(hit_opened(ThisThread, at, &cfg, dated_version(len, 1)).is_none());
            LOOKUPS.get() - before
        };
        assert_eq!(lookups(1001), 0);
        assert_eq!(lookups(1000), 1, "one that fits is looked up");
    }

    /// B-1219: 表から除いた本体は、最後に持つ者が手放すまで `max_total_bytes` に数える（違う版への置き換え・無効化・期限切れの
    /// 読み直しで中身が違った時・空にする・閉じたルートの掃除）。握られている間、入りきらない新しい版は入らず、手放せば入る。
    /// どの道でも、戻すのは 1 回だけ
    #[test]
    fn b1219_a_removed_body_counts_until_its_last_holder_drops_it() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cfg = StaticContentCacheConfig {
            max_total_bytes: 250,
            ..test_cfg()
        };
        let at = At::new(&root, "log.txt");
        let (v1, v2) = (dated_version(100, 1), dated_version(200, 2));
        let body = |c: u8, len: usize| Bytes::from(vec![c; len]);
        for way in ["replaced", "removed", "expired", "cleared", "swept"] {
            let cache = ContentCache::new();
            let counts = || {
                (
                    cache.entries.len(),
                    cache.count.load(Ordering::Relaxed),
                    cache.total_bytes.load(Ordering::Relaxed),
                )
            };
            cache.put(at, body(b'1', 100), &cfg, None, v1);
            let held = stored(&cache, at).unwrap().data.clone();
            let part = held.slice(10..20);
            assert_eq!(counts(), (1, 1, 100), "{way}");
            match way {
                // 200 は、握られている 100 と合わせると入らない
                "replaced" => {
                    cache.put(at, body(b'2', 200), &cfg, None, v2);
                    assert!(matches!(cache.room(at, &cfg, v2, true), Ok(Room::Full)));
                }
                "removed" => cache.invalidate(at),
                // 同じ版の、違う中身（合わせて 200 なので入る）
                "expired" => {
                    advance_clock(Duration::from_secs(60));
                    cache.put(at, body(b'3', 100), &cfg, None, v1);
                    assert_eq!(counts(), (1, 1, 200), "{way}: both are counted");
                    assert_eq!(stored(&cache, at).unwrap().data[0], b'3');
                    cache.invalidate(at);
                }
                "cleared" => cache.clear(),
                _ => cache.sweep(&[root.id()]),
            }
            assert_eq!(counts(), (0, 0, 100), "{way}: still held");
            drop(held);
            assert_eq!(counts(), (0, 0, 100), "{way}: a part is still held");
            drop(part);
            assert_eq!(counts(), (0, 0, 0), "{way}");
            cache.put(at, body(b'2', 200), &cfg, None, v2);
            assert_eq!(counts(), (1, 1, 200), "{way}: it fits now");
        }
    }

    /// B-1219: 除いた本体を上限まで握られたら、次の版は入らない（呼び出し側は塊で送る）
    #[test]
    fn b1219_held_versions_fill_the_cache_up_to_its_limit() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = StaticContentCacheConfig {
            max_total_bytes: 1000,
            ..test_cfg()
        };
        let at = At::new(&root, "log.txt");
        let mut held = Vec::new();
        for id in 1..=20 {
            let v = dated_version(100, id);
            if let Ok(Room::Reserved(place)) = cache.room(at, &cfg, v, true) {
                held.push(place.fill(at, Bytes::from(vec![b'x'; 100]), &cfg, None, v));
            }
            assert!(cache.total_bytes.load(Ordering::Relaxed) <= 1000);
        }
        assert_eq!(held.len(), 10);
        held.pop();
        let v = dated_version(100, 30);
        assert!(matches!(
            cache.room(at, &cfg, v, true),
            Ok(Room::Reserved(_))
        ));
        drop(held);
        assert_eq!(cache.total_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(cache.count.load(Ordering::Relaxed), 0);
    }

    /// B-1219: 読む間・入れた直後にルートのハンドルが退いた本体は、表に残らず、取った場所は戻る（本体を持つ間は大きさだけが残る）
    #[test]
    fn b1219_a_root_retired_during_the_read_gets_its_place_back() {
        const LEN: usize = 100 * 1024;
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let v = dated_version(LEN as u64, 1);
        let counts = || {
            (
                cache.entries.len(),
                cache.count.load(Ordering::Relaxed),
                cache.total_bytes.load(Ordering::Relaxed),
            )
        };
        for after_insert in [false, true] {
            let dir = tempdir().unwrap();
            let root = StaticRoot::open_dir_for_test(dir.path());
            let at = At::new(&root, "gone.js");
            let Ok(Room::Reserved(place)) = cache.room(at, &cfg, v, true) else {
                panic!("the cache is empty");
            };
            assert_eq!(counts(), (0, 1, LEN as u64));
            if after_insert {
                RETIRE_ON_INSERT.with(|r| *r.borrow_mut() = Some(Arc::clone(&root)));
            } else {
                root.retire_for_test();
            }
            let body = place.fill(at, Bytes::from(vec![b'g'; LEN]), &cfg, None, v);
            assert!(!root.is_current());
            assert_eq!(body.len(), LEN);
            assert_eq!(counts(), (0, 0, LEN as u64), "{after_insert}: being sent");
            drop(body);
            assert_eq!(counts(), (0, 0, 0), "{after_insert}");
        }
    }

    /// B-1220: 有効期間の上限が付くのは、時刻（更新時刻か変更時刻）が今から 2 秒以内か未来の版だけ。設定の方が短ければ設定どおり
    #[test]
    // 理由付き allow: テストのフィクスチャの属性を読むだけ（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b1220_only_a_recent_version_gets_the_short_lifetime() {
        advance_clock(Duration::ZERO);
        let now = wall_clock();
        let at = |modified: SystemTime| crate::cache::FileVersion {
            len: 1,
            modified: Some(modified),
            id: crate::cache::FileId::default(),
        };
        let old = at(now - Duration::from_secs(3600));
        assert_eq!(max_age_secs(old), u32::MAX);
        assert_eq!(max_age_secs(at(now)), RECENT_SECS);
        let future = at(now + Duration::from_secs(3600));
        assert_eq!(max_age_secs(future), RECENT_SECS);
        // 更新時刻を戻しても、変更時刻が新しい（unix）
        #[cfg(unix)]
        {
            let dir = tempdir().unwrap();
            write_file(&dir, "touched", b"x");
            let meta = std::fs::metadata(dir.path().join("touched")).unwrap();
            let id = crate::cache::FileId::of(&meta);
            let touched = crate::cache::FileVersion { id, ..old };
            assert_eq!(max_age_secs(touched), RECENT_SECS);
            advance_clock(Duration::from_secs(60));
            assert_eq!(max_age_secs(touched), u32::MAX);
        }

        let content = |max_age_secs| CachedContent {
            max_age_secs,
            ..CachedContent::for_test(Bytes::from_static(b"x"), old)
        };
        let alive = |e: &CachedContent, valid_duration_secs, after_ms| {
            let cfg = StaticContentCacheConfig {
                valid_duration_secs,
                ..test_cfg()
            };
            e.alive_at(e.cached_at + Duration::from_millis(after_ms), &cfg)
        };
        let recent = content(RECENT_SECS);
        for valid in [60, u64::MAX] {
            assert!(alive(&recent, valid, 1999) && !alive(&recent, valid, 2000));
        }
        assert!(alive(&recent, 1, 999) && !alive(&recent, 1, 1000));
        let settled = content(u32::MAX);
        assert!(alive(&settled, 60, 59_999) && !alive(&settled, 60, 60_000));
        assert!(alive(&settled, u64::MAX, 1 << 40) && !alive(&settled, 0, 0));
    }

    /// B-1220: 同じ版で中身の違った本体を読み直したら、版の時刻が古くても 2 秒で比べ直す（開いたファイルのキャッシュの古い版で
    /// 書きかけを読んだ形）。比べて同じなら、設定の期限に戻る
    #[test]
    fn b1220_a_body_that_differed_is_compared_again_after_two_seconds() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let at = At::new(&root, "page.html");
        let v = dated_version(4, 1);
        advance_clock(Duration::ZERO);
        assert_eq!(max_age_secs(v), u32::MAX, "the version has settled");
        cache.put(at, Bytes::from_static(b"old!"), &cfg, None, v);
        advance_clock(Duration::from_secs(cfg.valid_duration_secs));
        // 期限の切れた本体と中身が違ったので、読み直して入れる
        cache.put(at, Bytes::from_static(b"half"), &cfg, None, v);
        let valid = || matches!(cache.room(at, &cfg, v, true), Ok(Room::Stored(_)));
        advance_clock(Duration::from_millis(1999));
        assert!(valid(), "within two seconds the body is reused");
        advance_clock(Duration::from_millis(1));
        let Err(stale) = cache.room(at, &cfg, v, true) else {
            panic!("compared again after two seconds");
        };
        assert!(matches!(
            stale.settle(true, at, &cfg, None, v),
            Room::Stored(_)
        ));
        advance_clock(Duration::from_secs(cfg.valid_duration_secs - 1));
        assert!(valid(), "the configured lifetime again");
        advance_clock(Duration::from_secs(1));
        assert!(cache.room(at, &cfg, v, true).is_err());
    }

    /// B-1220: 有効期間の上限の欄は `dead` の後ろの詰め物に入り、エントリは欄が無い形より大きくならない
    // `SystemTime` が 8 バイトに揃わない OS（Windows）では詰め物の形が違うので見ない
    #[cfg(unix)]
    #[test]
    fn b1220_the_lifetime_cap_does_not_grow_the_entry() {
        // `CachedContent` から `max_age_secs` を除いた欄（大きさだけを比べる）
        let without = std::mem::size_of::<(
            Bytes,
            u64,
            Option<SystemTime>,
            Instant,
            AtomicU64,
            Option<crate::cache::watch::Stamp>,
            Option<crate::cache::FileVersion>,
            Option<Arc<[u8]>>,
            Dead,
        )>();
        assert_eq!(std::mem::size_of::<CachedContent>(), without);
    }

    /// B-1198: 入れられなかった本体は、送り終えるまで（最後の複製が落ちるまで）取った場所を持つ。64 KiB までは持たない
    #[test]
    fn b1198_a_body_that_was_not_stored_keeps_its_place_until_it_is_dropped() {
        const LEN: u64 = 100 * 1024;
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let at = At::new(&root, "short.js");
        let v = dated_version(LEN, 1);
        let total = || cache.total_bytes.load(Ordering::Relaxed);
        let read = |len: usize| match cache.room(at, &cfg, v, true) {
            Ok(Room::Reserved(place)) => {
                place.fill(at, Bytes::from(vec![b's'; len]), &cfg, None, v)
            }
            _ => panic!("the cache is empty"),
        };
        // 読む間に 1 バイト縮んだ
        let body = read(LEN as usize - 1);
        assert_eq!(body.len() as u64, LEN - 1);
        assert_eq!((cache.entries.len(), total()), (0, LEN));
        let part = body.slice(..10);
        drop(body);
        assert_eq!(total(), LEN, "a part of the body is still being sent");
        drop(part);
        assert_eq!(total(), 0);
        let small = read(1000);
        assert_eq!((small.len(), total()), (1000, 0));
    }

    /// F-408・B-1198: 入ることのある大きさ（1 件・合計の上限のどちらもちょうどまで）
    #[test]
    fn b1198_admits_up_to_both_limits() {
        let cfg = StaticContentCacheConfig {
            max_file_size_bytes: 100,
            max_total_bytes: 200,
            ..test_cfg()
        };
        assert!(cfg.admits(0) && cfg.admits(100) && !cfg.admits(101));
        let small = StaticContentCacheConfig {
            max_total_bytes: 50,
            ..cfg
        };
        assert!(small.admits(50) && !small.admits(51));
        let none = StaticContentCacheConfig {
            max_entries: 0,
            ..cfg
        };
        let off = StaticContentCacheConfig {
            enabled: false,
            ..cfg
        };
        assert!(!none.admits(0) && !off.admits(0));
    }

    /// ワーカーの索引はルートに共通で、上限はプロセス全体の値（全ルートと `[static_file_cache]` の大きい方）。上限の小さい
    /// ルートの要求はほかのルートが入れた本体を外さず、上限 0 のルートの要求は索引に入れず、索引を空にもしない
    /// （F-361 の見直し 4）
    #[test]
    fn a_route_with_a_small_or_zero_limit_does_not_evict_another_routes_bodies() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let big = test_cfg();
        let small = StaticContentCacheConfig {
            max_entries: 2,
            max_total_bytes: 20,
            ..test_cfg()
        };
        let none = StaticContentCacheConfig {
            max_entries: 0,
            ..test_cfg()
        };
        let v = version(10, 1);
        let names: Vec<String> = (0..52).map(|i| format!("b{i}")).collect();
        for n in &names {
            cache.put(
                At::new(&root, n),
                Bytes::from(vec![b'x'; 10]),
                &big,
                None,
                v,
            );
        }
        let w = worker(22);
        for n in &names[..50] {
            assert!(hit_in(&cache, &w, At::new(&root, n), &big, v).is_some());
        }
        assert_eq!(w.contents.borrow().len(), 50);
        // 上限 2 件・20 バイトのルートの要求が 51 件目を索引に入れる: ほかのルートの 50 件を外さない
        assert!(hit_in(&cache, &w, At::new(&root, &names[50]), &small, v).is_some());
        assert_eq!(
            w.contents.borrow().len(),
            51,
            "the small route evicted nothing"
        );
        // 上限 0 のルートの要求: 表の本体を返すが、索引に入れず、索引を空にしない
        assert!(hit_in(&cache, &w, At::new(&root, &names[51]), &none, v).is_some());
        assert_eq!(
            w.contents.borrow().len(),
            51,
            "the zero route left the index alone"
        );
    }

    /// 2 つの名前のハッシュが索引の同じ位置になっても、引いた名前と違う名前の本体を返さない（実際に引く関数で。
    /// F-361 の見直し 7）
    #[test]
    fn two_names_on_one_index_hash_never_return_each_others_body() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let w = worker(23);
        let h = crate::cache::KeyHash(42);
        let (a, b) = (At::with_hash(&root, "a", h), At::with_hash(&root, "b", h));
        let v = version(1, 1);
        cache.put(a, Bytes::from_static(b"A"), &cfg, None, v);
        assert_eq!(hit_in(&cache, &w, a, &cfg, v).as_deref(), Some(&b"A"[..]));
        // 位置 42 には a がある。表に無い b を引いても a を返さない
        assert_eq!(hit_in(&cache, &w, b, &cfg, v), None, "b is not cached");
        cache.put(b, Bytes::from_static(b"B"), &cfg, None, v);
        for _ in 0..2 {
            assert_eq!(hit_in(&cache, &w, b, &cfg, v).as_deref(), Some(&b"B"[..]));
            assert_eq!(hit_in(&cache, &w, a, &cfg, v).as_deref(), Some(&b"A"[..]));
        }
        assert_eq!(w.contents.borrow().len(), 1);
    }

    /// 本体の持ち主が捨てられたスレッドを覚える（試験用）
    #[cfg(not(target_os = "freebsd"))]
    struct DropProbe(Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>);

    #[cfg(not(target_os = "freebsd"))]
    impl AsRef<[u8]> for DropProbe {
        fn as_ref(&self) -> &[u8] {
            b"probe"
        }
    }

    #[cfg(not(target_os = "freebsd"))]
    impl Drop for DropProbe {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = Some(std::thread::current().id());
        }
    }

    /// 表から除いた本体の最後の参照が、ワーカーの見回り（要求の引き・アイドル点）で外れても、本体はそのワーカーでは
    /// 解放されない（FS のプールが解放する。F-361 の見直し 5）。FreeBSD は本体を共有メモリへ写すので、元の持ち主は入れる
    /// ときに捨てられる（この試験は使えない）
    #[test]
    #[cfg(not(target_os = "freebsd"))]
    // 理由付き allow: 単体テストのみ（ホットパス外）。プールが捨てるのを待つ
    #[allow(clippy::disallowed_methods)]
    fn a_released_body_is_freed_off_the_worker_thread() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let v = version(5, 1);
        let other = At::new(&root, "other");
        cache.put(other, Bytes::from_static(b"other"), &cfg, None, v);
        let w = worker(24);
        assert!(hit_in(&cache, &w, other, &cfg, v).is_some());
        for path in ["lookup", "idle"] {
            let at = At::new(&root, path);
            let seen = Arc::new(std::sync::Mutex::new(None));
            cache.put(
                at,
                Bytes::from_owner(DropProbe(Arc::clone(&seen))),
                &cfg,
                None,
                v,
            );
            assert!(hit_in(&cache, &w, at, &cfg, v).is_some(), "{path}");
            // 除く（管理の API の purge・監視）: 表の参照を捨てる。最後の参照は w の索引
            cache.invalidate(at);
            assert!(seen.lock().unwrap().is_none(), "{path}: w still holds it");
            match path {
                "lookup" => {
                    // 要求の引き（ほかの名前）の見回りが外す
                    w.expire_tick_for_test();
                    assert!(hit_in(&cache, &w, other, &cfg, v).is_some());
                }
                _ => w.sweep_idle(),
            }
            assert_eq!(w.contents.borrow().len(), 1, "{path}: only other is left");
            let end = Instant::now() + Duration::from_secs(10);
            while seen.lock().unwrap().is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            let freed_on = (*seen.lock().unwrap()).expect("the body was freed");
            assert_ne!(
                freed_on,
                std::thread::current().id(),
                "{path}: the worker freed the body"
            );
        }
    }

    /// ワーカーのスレッドが終わると、そのスレッドの索引の参照は手放される
    #[test]
    fn a_worker_thread_releases_its_bodies_when_it_exits() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = ContentCache::new();
        let cfg = test_cfg();
        let at = At::new(&root, "x");
        let v = version(1, 1);
        cache.put(at, Bytes::from_static(b"x"), &cfg, None, v);
        let e = stored(&cache, at).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                crate::cache::local::enter_worker();
                let body =
                    futures::executor::block_on(cache.get_cached_in(ThisThread, at, &cfg, v));
                assert!(body.is_some());
                assert_eq!(Arc::strong_count(&e), 3);
            })
            .join()
            .unwrap();
        });
        assert_eq!(Arc::strong_count(&e), 2);
    }
}
