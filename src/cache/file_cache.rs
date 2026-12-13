//! ファイル情報キャッシュ（OpenFileCache）
//!
//! SendFile処理における頻繁なファイルシステムコール（canonicalize、exists、metadata）を
//! 削減するためのファイルメタデータキャッシュを提供します。
//!
//! Nginxの`open_file_cache`に相当する機能で、以下を実現します:
//! - パス正規化結果のキャッシュ
//! - ファイルメタデータのキャッシュ
//! - MIMEタイプのキャッシュ
//!
//! ## パフォーマンス効果
//!
//! 1リクエストあたり3〜6回のシステムコールを1回に削減可能

use dashmap::DashMap;
use once_cell::sync::Lazy;

use super::root::At;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// ファイル情報キャッシュのグローバルインスタンス
static OPEN_FILE_CACHE: Lazy<OpenFileCache> = Lazy::new(OpenFileCache::new);

/// OpenFileCacheの設定（ルーティングごと）
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct OpenFileCacheConfig {
    /// 有効化フラグ（Noneの場合はグローバル設定を使用）
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 有効期間（Noneの場合はグローバル設定を使用）
    #[serde(default, rename = "valid_duration_secs")]
    pub valid_duration_secs: Option<u64>,
    /// 最大エントリ数（Noneの場合はグローバル設定を使用）
    #[serde(default, rename = "max_entries")]
    pub max_entries: Option<usize>,
    /// ディスクの変更を通知で追従する（F-272。None は `[performance] open_file_cache_watch`）
    #[serde(default)]
    pub watch: Option<bool>,
    /// 監視しているルートの世代（設定ロード時に解決。監視しないルートは None）
    #[serde(skip)]
    pub watch_gen: Option<super::watch::WatchGen>,
}

/// OpenFileCacheのグローバル設定（デフォルト値）
static OPEN_FILE_CACHE_GLOBAL_ENABLED: AtomicBool = AtomicBool::new(false);
/// グローバル有効期間（ナノ秒、ロックフリー）。デフォルト 60 秒。
static OPEN_FILE_CACHE_GLOBAL_VALID_DURATION_NANOS: AtomicU64 = AtomicU64::new(60_000_000_000);
/// グローバル最大エントリ数（ロックフリー）。デフォルト 10000。
static OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES: AtomicUsize = AtomicUsize::new(10_000);
/// ルートの `open_file_cache` がディスクの変更を監視するか（設定ロード時）。
///
/// `global` は読み込み中の設定の `[performance] open_file_cache_watch`（B-185: プロセス全体の値は、リロードが
/// 最後まで通ってから書き換えるので、ルートの解決には引数で渡す）
pub fn open_file_cache_watch_enabled(config: Option<&OpenFileCacheConfig>, global: bool) -> bool {
    config.and_then(|c| c.watch).unwrap_or(global)
}

/// テスト用: グローバルの最大エントリ数
#[cfg(test)]
pub(crate) fn global_max_entries() -> usize {
    OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES.load(Ordering::Relaxed)
}

/// グローバルOpenFileCache設定を適用
pub fn configure_global_open_file_cache(
    enabled: bool,
    valid_duration_secs: u64,
    max_entries: usize,
) {
    OPEN_FILE_CACHE_GLOBAL_ENABLED.store(enabled, Ordering::Relaxed);
    let valid_nanos = valid_duration_secs.saturating_mul(1_000_000_000);
    OPEN_FILE_CACHE_GLOBAL_VALID_DURATION_NANOS.store(valid_nanos, Ordering::Relaxed);
    OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES.store(max_entries, Ordering::Relaxed);

    // キャッシュ本体の設定も更新（すべてロックフリー atomic）
    OPEN_FILE_CACHE
        .valid_duration_nanos
        .store(valid_nanos, Ordering::Relaxed);
    OPEN_FILE_CACHE
        .max_entries
        .store(max_entries, Ordering::Relaxed);
}

/// キャッシュされたファイル情報（B-621: キーはルートのハンドルの id とその下の名前。正規化したパスは持たない）
#[derive(Clone, Debug)]
pub struct CachedFileInfo {
    /// ファイルサイズ（バイト）
    pub file_size: u64,
    /// MIMEタイプ文字列（同上の理由で `Arc` 共有）
    pub mime_type: std::sync::Arc<str>,
    /// 最終更新時刻
    pub last_modified: Option<SystemTime>,
    /// `ETag`・`Last-Modified`（F-287。エントリを作るときに 1 回だけ組み立て、ヒットでは参照カウントだけ）
    pub validators: std::sync::Arc<crate::static_response::Validators>,
    /// ファイルかどうか（ディレクトリでない）
    pub is_file: bool,
    /// どのファイルか（B-546。版の比較に使う）
    file_id: super::FileId,
    /// メタデータ取得時に開いた fd（通常ファイルのみ）。nginx の `open_file_cache` と同じく
    /// キャッシュの有効期間中は fd を保持し、HTTP/1.1 静的配信の open/close を毎リクエスト
    /// 行わずに済ませる（FreeBSD の DTrace 実測で openat + close が 2 syscall/req）。
    /// 読み取りは `pread`/`sendfile` のオフセット指定 API だけなので共有しても安全。
    shared_file: Option<std::sync::Arc<std::fs::File>>,
    /// キャッシュ時刻
    cached_at: Instant,
    /// 作る前に読んだ監視の世代（F-272。監視しないルートで作ったものは None）
    stamp: Option<super::watch::Stamp>,
}

/// 開き直したファイルの情報に前のエントリから引き継ぐ値（MIME・検証子。参照カウントだけで渡す）
pub(crate) struct ReusableFileInfo {
    mime_type: std::sync::Arc<str>,
    validators: std::sync::Arc<crate::static_response::Validators>,
    file_size: u64,
    last_modified: Option<SystemTime>,
    file_id: super::FileId,
    /// 前のエントリが配信に使う fd（B-348）
    shared_file: Option<std::sync::Arc<std::fs::File>>,
}

impl ReusableFileInfo {
    /// 開き直したファイルが前のエントリと同じファイルの同じ版か（どのファイルか・大きさ・更新時刻。B-546: 大きさと更新時刻が
    /// 同じ別のファイルの fd を引き継がない）
    #[inline]
    fn same_version(&self, len: u64, modified: Option<SystemTime>, id: super::FileId) -> bool {
        self.file_size == len && self.last_modified == modified && self.file_id == id
    }

    /// 開き直したファイル（大きさ `len`・更新時刻 `modified`・`id`）が前のエントリと同じ版なら、前のエントリの fd（B-348）
    #[inline]
    pub(crate) fn fd_of_same_version(
        &self,
        len: u64,
        modified: Option<SystemTime>,
        id: super::FileId,
    ) -> Option<std::sync::Arc<std::fs::File>> {
        if self.same_version(len, modified, id) {
            self.shared_file.clone()
        } else {
            None
        }
    }
}

impl CachedFileInfo {
    /// 開いた File の `Metadata` から直接構築する（B-65）。MIME は要求の名前 `rel` から決める（B-621）
    pub(crate) fn from_open_metadata(
        rel: &str,
        meta: &std::fs::Metadata,
        prev: Option<&ReusableFileInfo>,
    ) -> Self {
        Self::from_open_attrs(
            rel,
            meta.len(),
            meta.modified().ok(),
            meta.is_file(),
            super::FileId::of(meta),
            prev,
        )
    }

    /// 開いたファイルの属性（大きさ・更新時刻・通常ファイルか）から構築する（[`Self::from_open_metadata`] の本体。
    /// F-304 の `statx` の値からも作る）
    pub(crate) fn from_open_attrs(
        rel: &str,
        len: u64,
        modified: Option<SystemTime>,
        is_file: bool,
        file_id: super::FileId,
        prev: Option<&ReusableFileInfo>,
    ) -> Self {
        // 同じ名前の前のエントリがあれば MIME はそのまま、検証子は大きさと更新時刻が同じならそのまま使う
        // （open_file_cache だけのルートは要求ごとにここを通る。作り直すと MIME の推測と検証子の組み立てが毎回走る）
        let (mime_type, validators) = match prev {
            Some(p) if p.same_version(len, modified, file_id) => {
                (p.mime_type.clone(), p.validators.clone())
            }
            Some(p) => (
                p.mime_type.clone(),
                crate::static_response::Validators::shared_for_file(len, modified, &p.mime_type),
            ),
            None => {
                let mime_type: std::sync::Arc<str> = crate::static_response::intern_mime(
                    mime_guess::from_path(rel).first_or_octet_stream().as_ref(),
                );
                let validators =
                    crate::static_response::Validators::shared_for_file(len, modified, &mime_type);
                (mime_type, validators)
            }
        };
        Self {
            file_size: len,
            validators,
            mime_type,
            last_modified: modified,
            is_file,
            file_id,
            shared_file: None,
            cached_at: Instant::now(),
            stamp: None,
        }
    }

    /// [`Self::from_open_metadata`] が同じ名前を開き直すときに引き継ぐ値
    pub(crate) fn reusable(&self) -> ReusableFileInfo {
        ReusableFileInfo {
            mime_type: self.mime_type.clone(),
            validators: self.validators.clone(),
            file_size: self.file_size,
            last_modified: self.last_modified,
            file_id: self.file_id,
            shared_file: self.shared_file.clone(),
        }
    }

    /// エントリに配信用の fd を持たせる（B-348: HTTP/1.1 はこの fd で送る）
    #[inline]
    pub(crate) fn set_shared_file(&mut self, file: std::sync::Arc<std::fs::File>) {
        self.shared_file = Some(file);
    }

    /// メタデータ取得時に開いた fd（キャッシュと共有）。無ければ呼び出し側が開く。
    #[inline]
    pub fn shared_file(&self) -> Option<&std::sync::Arc<std::fs::File>> {
        self.shared_file.as_ref()
    }

    /// このエントリの版（B-349。静的コンテンツキャッシュの本体がこれと同じ版のときだけ使う）
    #[inline]
    pub fn version(&self) -> super::FileVersion {
        super::FileVersion {
            len: self.file_size,
            modified: self.last_modified,
            id: self.file_id,
        }
    }

    /// キャッシュが有効かどうかをチェック
    #[inline]
    pub fn is_valid(&self, max_age: Duration) -> bool {
        // 毎ヒットで呼ばれるため、reactor では起床ごとに 1 回読む粗い時計を使う
        // （有効期間は秒単位なので誤差は問題にならない）。
        crate::runtime::time::coarse_now().saturating_duration_since(self.cached_at) < max_age
    }

    /// 有効期限内で、監視しているルートが作った後に変わっていないか（F-272。原子変数の読み取り 1 回）
    #[inline]
    fn usable(&self, max_age: Duration, gen: Option<super::watch::WatchGen>) -> bool {
        super::watch::fresh(self.stamp, gen) && self.is_valid(max_age)
    }

    /// 作る前に読んだ監視の世代を付ける（F-272）
    #[inline]
    pub(crate) fn set_stamp(&mut self, stamp: Option<super::watch::Stamp>) {
        self.stamp = stamp;
    }

    /// HTTP Last-Modified ヘッダー用のRFC 7231形式文字列を生成
    pub fn last_modified_rfc7231(&self) -> Option<String> {
        self.last_modified.map(|time| {
            use std::time::UNIX_EPOCH;
            let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
            let secs = duration.as_secs();

            // 簡易的なRFC 7231フォーマット（曜日と月は英語固定）
            let days_since_epoch = secs / 86400;
            let day_of_week = (days_since_epoch + 4) % 7; // 1970-01-01 was Thursday (4)
            let weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
            let weekday = weekdays[day_of_week as usize];

            // グレゴリオ暦計算
            let (year, month, day, hour, min, sec) = unix_timestamp_to_date(secs as i64);
            let months = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let month_str = months[(month - 1) as usize];

            format!(
                "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
                weekday, day, month_str, year, hour, min, sec
            )
        })
    }
}

/// Unix タイムスタンプを年月日時分秒に変換
fn unix_timestamp_to_date(timestamp: i64) -> (i32, u32, u32, u32, u32, u32) {
    const DAYS_PER_400_YEARS: i64 = 146097;

    let sec = (timestamp % 60) as u32;
    let timestamp = timestamp / 60;
    let min = (timestamp % 60) as u32;
    let timestamp = timestamp / 60;
    let hour = (timestamp % 24) as u32;
    let days = timestamp / 24 + 719468; // days from year 0

    let era = if days >= 0 {
        days
    } else {
        days - DAYS_PER_400_YEARS + 1
    } / DAYS_PER_400_YEARS;
    let doe = (days - era * DAYS_PER_400_YEARS) as i32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let year = yoe + (era as i32) * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };

    (year, month, day, hour, min, sec)
}

/// ルートの下の名前を開いてエントリを作る（キャッシュを見ない）。
///
/// F-304: 経路と属性がカーネルのキャッシュにあれば（Linux。静的配信のほぼ全部）ワーカーの上でブロックせずに開く。
/// I/O が要るときだけ offload で開く（B-621: どちらもそのルートのハンドルの下だけを開く。開いた fd を配信に使う）
pub(crate) async fn fetch_file_info(at: At<'_>) -> Option<CachedFileInfo> {
    #[cfg(target_os = "linux")]
    if let Some(res) = at.root.open_cached(at.rel) {
        let (file, st) = res.ok()?;
        let mut info =
            CachedFileInfo::from_open_attrs(at.rel, st.len, st.modified, st.is_file, st.id, None);
        if st.is_file {
            info.set_shared_file(std::sync::Arc::new(file));
        }
        return Some(info);
    }
    let (root, rel) = at.owned();
    crate::runtime::offload::offload(move || {
        let (file, meta) = root.open_file(&rel).ok()?;
        let mut info = CachedFileInfo::from_open_metadata(&rel, &meta, None);
        if meta.is_file() {
            info.set_shared_file(std::sync::Arc::new(file));
        }
        Some(info)
    })
    .await
}

/// キーのハッシャ。キーは実在するファイルのパスに限られる（存在しないパスは挿入しない）が、
/// 念のためプロセスごとに乱数シードを変える（foldhash）。xxh3 のストリーミング版ハッシャ
/// （`Xxh3Builder`）は短いキーでは遅い（FreeBSD のプロファイルで `xxh3_stateful_update` /
/// `digest` が上位に出た）ので使わない。
fn path_key_hasher() -> foldhash::quality::RandomState {
    foldhash::quality::RandomState::default()
}

/// ファイル情報キャッシュ
///
/// DashMapベースのスレッドセーフなキャッシュ実装
pub struct OpenFileCache {
    /// キャッシュエントリ（パス → ファイル情報）。DashMap は内部シャーディングにより
    /// グローバルロックを持たない。
    entries: DashMap<Box<[u8]>, CachedFileInfo, foldhash::quality::RandomState>,
    /// キャッシュエントリの有効期間（ナノ秒、ロックフリー atomic）
    valid_duration_nanos: AtomicU64,
    /// キャッシュヒット数（F-321: スレッドごとに行を分けて数える。要求ごとに全ワーカーが同じ行へ書かない）
    hits: crate::striped::StripedCounter,
    /// キャッシュミス数
    misses: crate::striped::StripedCounter,
    /// 最大エントリ数（ロックフリー atomic）
    max_entries: AtomicUsize,
}

impl OpenFileCache {
    /// 新しいキャッシュを作成
    fn new() -> Self {
        Self {
            entries: DashMap::with_capacity_and_hasher(1024, path_key_hasher()),
            valid_duration_nanos: AtomicU64::new(60_000_000_000), // デフォルト60秒
            hits: crate::striped::StripedCounter::new(),
            misses: crate::striped::StripedCounter::new(),
            max_entries: AtomicUsize::new(10_000),
        }
    }

    /// 古いエントリを削除して `limit` 件未満にする（`limit` の 10% か、上限を超えた分の多い方。最低 1 件）。
    /// 以前は全体の上限の 10% だけを消していたので、上限が 10 件未満（`limit / 10 == 0`）だと何も消さずに
    /// 全エントリの走査と確保だけを挿入のたびに繰り返し、エントリは増え続けた（B-495）
    fn evict_oldest(&self, limit: usize) {
        let to_remove = (limit / 10).max(self.entries.len().saturating_sub(limit) + 1);
        let mut removed = 0;

        // 最も古いエントリから削除
        let mut oldest: Vec<(Box<[u8]>, Instant)> = self
            .entries
            .iter()
            .map(|e| (e.key().clone(), e.value().cached_at))
            .collect();

        oldest.sort_by_key(|(_, time)| *time);

        for (path, _) in oldest.into_iter().take(to_remove) {
            self.entries.remove(&*path);
            removed += 1;
            if removed >= to_remove {
                break;
            }
        }
    }

    /// キャッシュをクリア
    pub fn clear(&self) {
        super::precompressed::clear();
        self.entries.clear();
    }

    /// 特定の名前をキャッシュから削除
    pub fn invalidate(&self, at: At<'_>) {
        at.with_key(|k| self.entries.remove(k));
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
    fn sweep(&self, ids: &[u64]) {
        self.entries.retain(|k, _| !super::root::key_has_id(k, ids));
    }

    /// キャッシュヒット数を取得
    #[inline]
    pub fn hits(&self) -> u64 {
        self.hits.get()
    }

    /// キャッシュミス数を取得
    #[inline]
    pub fn misses(&self) -> u64 {
        self.misses.get()
    }

    /// ヒット率を取得（パーセンテージ）
    pub fn hit_rate(&self) -> f64 {
        let hits = self.hits() as f64;
        let total = hits + self.misses() as f64;
        if total > 0.0 {
            (hits / total) * 100.0
        } else {
            0.0
        }
    }

    /// 現在のエントリ数を取得
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// キャッシュが空かどうか
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 統計情報をリセット
    pub fn reset_stats(&self) {
        self.hits.reset();
        self.misses.reset();
    }

    /// 設定を考慮したヒット判定のみ（フェッチしない・syscall/offload 一切なし、B-65）。
    ///
    /// `cache::get_static_file_with_content`（メタデータ+本体の複合取得 API）が、
    /// 「両方のキャッシュがヒットする場合は offload を 1 回も呼ばない」という条件を
    /// 満たすために使う。ミス時はここでは何もフェッチせず `None` を返すだけ
    /// （フェッチは呼び出し元が別途 offload 経由で行う）。
    pub(crate) fn peek_with_config(
        &self,
        at: At<'_>,
        config: Option<&OpenFileCacheConfig>,
    ) -> Option<CachedFileInfo> {
        let enabled = config
            .and_then(|c| c.enabled)
            .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_ENABLED.load(Ordering::Relaxed));
        if !enabled {
            return None;
        }
        let valid_duration = config
            .and_then(|c| c.valid_duration_secs)
            .map(Duration::from_secs)
            .unwrap_or_else(|| {
                Duration::from_nanos(
                    OPEN_FILE_CACHE_GLOBAL_VALID_DURATION_NANOS.load(Ordering::Relaxed),
                )
            });
        at.with_key(|k| {
            let entry = self.entries.get(k)?;
            if entry.usable(valid_duration, config.and_then(|c| c.watch_gen)) {
                self.hits.incr();
                Some(entry.clone())
            } else {
                None
            }
        })
    }

    /// 設定を考慮した挿入（B-65）。`get_or_fetch_with_config` の挿入部分と同じ
    /// admission control（最大エントリ数超過時は `evict_oldest`）を使う。
    /// 複合取得 API がオフロードで既に得たメタデータをキャッシュへ登録する用途。
    ///
    /// 退いたハンドル（切り替え・リロードの後）で開いたものは入れない（B-621。その id は掃除済み）
    pub(crate) fn insert_with_config(
        &self,
        at: At<'_>,
        info: CachedFileInfo,
        config: Option<&OpenFileCacheConfig>,
    ) {
        if !at.root.is_current() {
            return;
        }
        let enabled = config
            .and_then(|c| c.enabled)
            .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_ENABLED.load(Ordering::Relaxed));
        if !enabled {
            return;
        }
        let max_entries = config
            .and_then(|c| c.max_entries)
            .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES.load(Ordering::Relaxed));
        let limit = max_entries.min(self.max_entries.load(Ordering::Relaxed));
        // 上限 0 は「入れない」（B-495）
        if limit == 0 {
            return;
        }
        if self.entries.len() >= limit {
            self.evict_oldest(limit);
        }
        self.entries.insert(at.key(), info);
        self.drop_if_retired(at);
    }

    /// 入れた後にハンドルが退いていたら除く（B-621 の 2 回目: 開いている間に切り替え・リロードが退かせて掃除を済ませて
    /// いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
    #[inline]
    fn drop_if_retired(&self, at: At<'_>) {
        if !at.root.is_current() {
            self.invalidate(at);
        }
    }

    /// 設定を考慮してファイル情報を取得
    pub async fn get_or_fetch_with_config(
        &self,
        at: At<'_>,
        valid_duration: Duration,
        max_entries: usize,
        watch_gen: Option<super::watch::WatchGen>,
    ) -> Option<CachedFileInfo> {
        // まずキャッシュから検索（ヒット時は非同期待機なし。キーはスタックに組み立てる）
        let hit = at.with_key(|k| {
            let entry = self.entries.get(k)?;
            // ルーティングごとの有効期間で判定
            entry
                .usable(valid_duration, watch_gen)
                .then(|| entry.clone())
        });
        if let Some(info) = hit {
            self.hits.incr();
            return Some(info);
        }

        // キャッシュミス: ファイルシステムから取得（オフロードで非同期）
        self.misses.incr();

        // F-272: 開く前に世代を読む（読み込み中の差し替えを新しい世代で残さない）
        let stamp = super::watch::stamp(watch_gen);
        let mut info = fetch_file_info(at).await?;
        info.stamp = stamp;

        // ルーティングごとの最大エントリ数で判定（上限 0 は「入れない」。B-495）。退いたハンドルで開いたものは入れない
        let limit = max_entries.min(self.max_entries.load(Ordering::Relaxed));
        if limit == 0 || !at.root.is_current() {
            return Some(info);
        }
        if self.entries.len() >= limit {
            self.evict_oldest(limit);
        }

        self.entries.insert(at.key(), info.clone());
        self.drop_if_retired(at);
        Some(info)
    }
}

/// グローバルファイル情報キャッシュを取得
#[inline]
pub fn get_file_cache() -> &'static OpenFileCache {
    &OPEN_FILE_CACHE
}

/// ルーティングごとの設定を考慮してファイル情報を取得（ルートのハンドルの下の名前 `at`）
pub async fn get_file_info_with_config(
    at: At<'_>,
    config: Option<&OpenFileCacheConfig>,
) -> Option<CachedFileInfo> {
    // ルーティング設定がある場合はそれを使用、ない場合はグローバル設定を使用
    let enabled = config
        .and_then(|c| c.enabled)
        .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_ENABLED.load(Ordering::Relaxed));

    if !enabled {
        // キャッシュ無効時は直接フェッチ（キャッシュしない）
        return fetch_file_info(at).await;
    }

    // 有効期間と最大エントリ数も同様に処理
    let valid_duration = config
        .and_then(|c| c.valid_duration_secs)
        .map(Duration::from_secs)
        .unwrap_or_else(|| {
            Duration::from_nanos(
                OPEN_FILE_CACHE_GLOBAL_VALID_DURATION_NANOS.load(Ordering::Relaxed),
            )
        });

    let max_entries = config
        .and_then(|c| c.max_entries)
        .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES.load(Ordering::Relaxed));

    // キャッシュから取得（有効期間と最大エントリ数を考慮）
    OPEN_FILE_CACHE
        .get_or_fetch_with_config(
            at,
            valid_duration,
            max_entries,
            config.and_then(|c| c.watch_gen),
        )
        .await
}

/// ルートの open_file_cache が有効なら、その有効期間・最大エントリ数・監視の世代（無効なら None）。
/// 事前圧縮の兄弟の有無の表（F-294）が同じ寿命で持つために使う
pub(crate) fn effective_params(
    config: Option<&OpenFileCacheConfig>,
) -> Option<(Duration, usize, Option<super::watch::WatchGen>)> {
    let enabled = config
        .and_then(|c| c.enabled)
        .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_ENABLED.load(Ordering::Relaxed));
    if !enabled {
        return None;
    }
    let valid_duration = config
        .and_then(|c| c.valid_duration_secs)
        .map(Duration::from_secs)
        .unwrap_or_else(|| {
            Duration::from_nanos(
                OPEN_FILE_CACHE_GLOBAL_VALID_DURATION_NANOS.load(Ordering::Relaxed),
            )
        });
    let max_entries = config
        .and_then(|c| c.max_entries)
        .unwrap_or_else(|| OPEN_FILE_CACHE_GLOBAL_MAX_ENTRIES.load(Ordering::Relaxed));
    Some((
        valid_duration,
        max_entries,
        config.and_then(|c| c.watch_gen),
    ))
}

/// 指定の名前のキャッシュを無効化
#[inline]
pub fn invalidate_file_cache(at: At<'_>) {
    OPEN_FILE_CACHE.invalidate(at);
}

/// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
pub(crate) fn sweep_ids(ids: &[u64]) {
    OPEN_FILE_CACHE.sweep(ids);
}

#[cfg(test)]
// 理由付き allow: テストコード（一時ファイルの作成に同期 FS を使う。データプレーン非経由）。
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::cache::StaticRoot;
    #[cfg(unix)]
    use std::sync::Arc;
    use tempfile::tempdir;

    fn fetch(cache: &OpenFileCache, at: At<'_>, limit: usize) -> Option<CachedFileInfo> {
        futures::executor::block_on(cache.get_or_fetch_with_config(
            at,
            Duration::from_secs(60),
            limit,
            None,
        ))
    }

    /// 上限 0 は何も入れず、上限が 10 件未満でも上限を超えない（B-495。以前は `limit / 10 == 0` 件を消して増え続けた）
    #[test]
    fn test_insert_with_config_small_and_zero_limits() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let info = |name: &str| {
            std::fs::write(dir.path().join(name), b"x").unwrap();
            futures::executor::block_on(fetch_file_info(At::new(&root, name))).unwrap()
        };
        let zero = OpenFileCacheConfig {
            enabled: Some(true),
            max_entries: Some(0),
            ..Default::default()
        };
        cache.insert_with_config(At::new(&root, "z"), info("z"), Some(&zero));
        assert_eq!(cache.len(), 0, "max_entries = 0 caches nothing");

        let five = OpenFileCacheConfig {
            enabled: Some(true),
            max_entries: Some(5),
            ..Default::default()
        };
        for i in 0..20 {
            let name = format!("f{i}");
            cache.insert_with_config(At::new(&root, &name), info(&name), Some(&five));
            assert!(cache.len() <= 5, "len {} exceeds the limit", cache.len());
        }
        // 最後に入れたものは残る（古い方から消す）
        assert!(cache.entries.contains_key(&At::new(&root, "f19").key()));
    }

    /// `get_or_fetch_with_config` の挿入でも、上限 0 は何も入れず、上限が 10 件未満でも上限を超えない（B-495）
    #[test]
    fn test_get_or_fetch_with_config_small_and_zero_limits() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let put = |name: &str, limit: usize| {
            std::fs::write(dir.path().join(name), b"x").unwrap();
            fetch(&cache, At::new(&root, name), limit).expect("file info");
        };
        put("z", 0);
        assert_eq!(cache.len(), 0, "max_entries = 0 caches nothing");

        for i in 0..20 {
            put(&format!("f{i}"), 5);
            assert!(cache.len() <= 5, "len {} exceeds the limit", cache.len());
        }
        assert!(cache.entries.contains_key(&At::new(&root, "f19").key()));
    }

    #[test]
    fn test_file_cache_hit() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("test.txt"), "Hello, World!\n").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let at = At::new(&root, "test.txt");

        // 最初のアクセス（キャッシュミス）。ring 未初期化のため offload は同期インライン実行され、
        // futures::executor::block_on が即座に完了する。
        let info1 = fetch(&cache, at, 100);
        assert!(info1.is_some());
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);

        // 2回目のアクセス（キャッシュヒット）
        let info2 = fetch(&cache, at, 100);
        assert!(info2.is_some());
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 1);

        let info1 = info1.unwrap();
        let info2 = info2.unwrap();
        assert_eq!(info1.file_size, info2.file_size);
        assert_eq!(info1.mime_type, info2.mime_type);
    }

    /// 通常ファイルはメタデータ取得時に開いた fd をキャッシュが保持し、ヒット時は
    /// 同じ fd を共有すること（HTTP/1.1 静的配信が毎リクエスト open/close しないため）。
    /// ディレクトリは fd を保持しない。
    #[cfg(unix)] // FileExt::read_exact_at（pread）を使う
    #[test]
    fn test_file_cache_keeps_shared_fd_for_regular_files() {
        use std::os::unix::fs::FileExt;
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("fd.txt"), b"shared-fd").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());

        let cache = OpenFileCache::new();
        let info1 = fetch(&cache, At::new(&root, "fd.txt"), 100).unwrap();
        let info2 = fetch(&cache, At::new(&root, "fd.txt"), 100).unwrap();
        let f1 = info1.shared_file().expect("regular file must keep an fd");
        let f2 = info2.shared_file().expect("cache hit must share the fd");
        assert!(Arc::ptr_eq(f1, f2), "hit must not reopen the file");
        let mut buf = [0u8; 9];
        f1.read_exact_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"shared-fd");

        let dinfo = fetch(&cache, At::new(&root, ""), 100).unwrap();
        assert!(!dinfo.is_file);
        assert!(
            dinfo.shared_file().is_none(),
            "directories must not keep an fd"
        );
    }

    /// MIME は要求の名前から決める（B-621: シンボリックリンクの先の名前ではない）
    #[test]
    fn test_mime_type_detection() {
        let dir = tempdir().unwrap();
        for name in ["index.html", "style.css", "app.js"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let root = StaticRoot::open_dir_for_test(dir.path());
        let mime = |rel: &str| {
            futures::executor::block_on(fetch_file_info(At::new(&root, rel)))
                .unwrap()
                .mime_type
        };
        assert!(mime("index.html").starts_with("text/html"));
        assert!(mime("style.css").starts_with("text/css"));
        assert!(mime("app.js").contains("javascript"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("app.js", dir.path().join("page.html")).unwrap();
            assert!(mime("page.html").starts_with("text/html"));
        }
    }

    #[test]
    fn test_invalidate() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("test.txt"), "").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let at = At::new(&root, "test.txt");

        let _ = fetch(&cache, at, 100);
        assert_eq!(cache.len(), 1);
        cache.invalidate(at);

        let initial_misses = cache.misses();
        let _ = fetch(&cache, at, 100);
        assert_eq!(cache.misses(), initial_misses + 1);
    }

    #[test]
    fn test_nonexistent_file() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        assert!(fetch(&cache, At::new(&root, "nonexistent/file.txt"), 100).is_none());
    }

    /// T2（B-621）: ルートのハンドルごとにエントリを分ける。外側のルートで開いて入れたエントリを、同じファイルを指す
    /// 内側のルートの要求は引かない。閉じたハンドルの id の掃除はそのハンドルのエントリだけを捨てる。退いたハンドルで
    /// 開いたものは入れない
    #[test]
    fn entries_are_bound_to_the_handle_they_were_opened_through() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("public")).unwrap();
        std::fs::write(dir.path().join("public/x"), "x").unwrap();
        let outer = StaticRoot::open_dir_for_test(dir.path());
        let inner = StaticRoot::open_dir_for_test(&dir.path().join("public"));
        let cache = OpenFileCache::new();
        let cfg = OpenFileCacheConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let info = fetch(&cache, At::new(&outer, "public/x"), 100).unwrap();
        cache.insert_with_config(At::new(&outer, "public/x"), info, Some(&cfg));
        assert!(cache
            .peek_with_config(At::new(&outer, "public/x"), Some(&cfg))
            .is_some());
        assert!(cache
            .peek_with_config(At::new(&inner, "x"), Some(&cfg))
            .is_none());
        let _ = fetch(&cache, At::new(&inner, "x"), 100).unwrap();
        cache.sweep(&[outer.id()]);
        assert!(cache
            .peek_with_config(At::new(&outer, "public/x"), Some(&cfg))
            .is_none());
        assert!(cache
            .peek_with_config(At::new(&inner, "x"), Some(&cfg))
            .is_some());
    }
}
