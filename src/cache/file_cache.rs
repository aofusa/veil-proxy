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

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use once_cell::sync::Lazy;

use super::local::{self, Dead, Grave, Held, Hold, Local, LocalAccess, ThisThread};
use super::root::At;
use super::KeyHash;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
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

/// テスト用: グローバルの最大エントリ数（使うのは平文のリスナーの設定で組む試験だけ）
#[cfg(all(test, feature = "http2"))]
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

/// open_file_cache のエントリ（開いたファイルの属性と fd。B-621: キーはルートのハンドルの id とその下の名前。正規化したパスは
/// 持たない）。
///
/// F-361: 共有の表に入れた後は変わらない（変わるのは共有の表から除いたときに立てる `dead` だけ）。要求は
/// [`CachedFileInfo`]（このワーカーの索引の参照・共有の表の参照・表に入れなかったもの）を通して読む
pub struct FileEntry {
    /// ファイルサイズ（バイト）
    pub file_size: u64,
    /// MIMEタイプ文字列
    pub mime_type: Arc<str>,
    /// 最終更新時刻
    pub last_modified: Option<SystemTime>,
    /// `ETag`・`Last-Modified`（F-287。エントリを作るときに 1 回だけ組み立てる）
    pub validators: Arc<crate::static_response::Validators>,
    /// ファイルかどうか（ディレクトリでない）
    pub is_file: bool,
    /// どのファイルか（B-546。版の比較に使う）
    file_id: super::FileId,
    /// メタデータ取得時に開いた fd（通常ファイルのみ）。nginx の `open_file_cache` と同じく
    /// キャッシュの有効期間中は fd を保持し、HTTP/1.1 静的配信の open/close を毎リクエスト
    /// 行わずに済ませる（FreeBSD の DTrace 実測で openat + close が 2 syscall/req）。
    /// 読み取りは `pread`/`sendfile` のオフセット指定 API だけなので共有しても安全。
    shared_file: Option<Arc<std::fs::File>>,
    /// キャッシュ時刻
    cached_at: Instant,
    /// 作る前に読んだ監視の世代（F-272。監視しないルートで作ったものは None）
    stamp: Option<super::watch::Stamp>,
    /// 共有の表のキー（表に入れたものだけ。ワーカーの索引がハッシュの同じ別の名前を引かないよう比べる）
    key: Option<Arc<[u8]>>,
    /// 共有の表から除いた（F-361）
    dead: Dead,
}

impl std::fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileEntry")
            .field("file_size", &self.file_size)
            .field("mime_type", &self.mime_type)
            .field("is_file", &self.is_file)
            .field("dead", &self.dead)
            .finish_non_exhaustive()
    }
}

/// 開き直したファイルの情報に前のエントリから引き継ぐ値（MIME・検証子。参照カウントだけで渡す）
pub(crate) struct ReusableFileInfo {
    mime_type: Arc<str>,
    validators: Arc<crate::static_response::Validators>,
    file_size: u64,
    last_modified: Option<SystemTime>,
    file_id: super::FileId,
    /// 前のエントリが配信に使う fd（B-348）
    shared_file: Option<Arc<std::fs::File>>,
}

impl ReusableFileInfo {
    /// 前のエントリの、兄弟の表が比べる元のファイルとしての同一性（[`FileEntry::ident`]）
    #[inline]
    pub(crate) fn ident(&self) -> super::compressed::FileIdent {
        super::compressed::file_ident(self.file_size, self.validators.mtime_secs, self.file_id)
    }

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
    ) -> Option<Arc<std::fs::File>> {
        if self.same_version(len, modified, id) {
            self.shared_file.clone()
        } else {
            None
        }
    }
}

impl FileEntry {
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
                let mime_type: Arc<str> = crate::static_response::intern_mime(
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
            key: None,
            dead: Dead::default(),
        }
    }

    /// 表に入れていない写し（参照カウントの加算だけ。表に入れなかったものの複製に使う）
    fn duplicate(&self) -> Self {
        Self {
            file_size: self.file_size,
            mime_type: self.mime_type.clone(),
            last_modified: self.last_modified,
            validators: self.validators.clone(),
            is_file: self.is_file,
            file_id: self.file_id,
            shared_file: self.shared_file.clone(),
            cached_at: self.cached_at,
            stamp: self.stamp,
            key: None,
            dead: Dead::default(),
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
    pub(crate) fn set_shared_file(&mut self, file: Arc<std::fs::File>) {
        self.shared_file = Some(file);
    }

    /// メタデータ取得時に開いた fd（キャッシュと共有）。無ければ呼び出し側が開く。
    #[inline]
    pub fn shared_file(&self) -> Option<&Arc<std::fs::File>> {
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

    /// 兄弟の表が比べる、元のファイルとしての同一性
    #[inline]
    pub(crate) fn ident(&self) -> super::compressed::FileIdent {
        super::compressed::file_ident(self.file_size, self.validators.mtime_secs, self.file_id)
    }

    /// キャッシュが有効かどうかをチェック
    #[inline]
    pub fn is_valid(&self, max_age: Duration) -> bool {
        // 毎ヒットで呼ばれるため、reactor では起床ごとに 1 回読む粗い時計を使う
        // （有効期間は秒単位なので誤差は問題にならない）。
        self.is_valid_at(crate::runtime::time::coarse_now(), max_age)
    }

    #[inline]
    fn is_valid_at(&self, now: Instant, max_age: Duration) -> bool {
        now.saturating_duration_since(self.cached_at) < max_age
    }

    /// 有効期限内で、監視しているルートが作った後に変わっていないか（F-272。原子変数の読み取り 1 回）
    #[inline]
    fn usable_at(
        &self,
        now: Instant,
        max_age: Duration,
        gen: Option<super::watch::WatchGen>,
    ) -> bool {
        super::watch::fresh(self.stamp, gen) && self.is_valid_at(now, max_age)
    }

    /// 共有の表から除かれたか（兄弟の表が覚えた参照を確かめる。F-361 の見直し 6）
    #[inline]
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.get()
    }

    /// 作る前に読んだ監視の世代を付ける（F-272）
    #[inline]
    pub(crate) fn set_stamp(&mut self, stamp: Option<super::watch::Stamp>) {
        self.stamp = stamp;
    }

    /// 共有の表のキー（表に入れたものだけ）
    #[inline]
    fn key(&self) -> &[u8] {
        self.key.as_deref().unwrap_or_default()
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

/// HTTP/1.1 が送る fd を、ワーカーの索引のエントリから借りる（F-361。`runtime::io::File` の複製はこのスレッドの参照カウント
/// だけ。表のエントリの参照カウントには触れない）
impl crate::runtime::io::LocalFd for Hold<FileEntry> {
    #[inline]
    fn file(&self) -> &std::fs::File {
        // `CachedFileInfo::io_file` は fd を持つエントリだけをこの形にする
        match &self.shared_file {
            Some(f) => f,
            None => unreachable!("io_file wraps only entries with an fd"),
        }
    }

    fn shared(&self) -> Arc<std::fs::File> {
        match &self.shared_file {
            Some(f) => Arc::clone(f),
            None => unreachable!("io_file wraps only entries with an fd"),
        }
    }
}

/// 要求が持つ open_file_cache のエントリ（F-361）。
///
/// - データプレーンのワーカー: そのワーカーの索引の参照（`Rc`。複製はこのスレッドの参照カウントだけ）
/// - ほかのスレッド・表の中身を引いたが索引に入れないとき: 共有の表のエントリの参照（`Arc`）
/// - 表に入れなかったもの（キャッシュが無効・上限・退いたハンドル）: エントリそのもの
///
/// フィールドは [`FileEntry`] として読む（`Deref`）
pub struct CachedFileInfo {
    h: Handle,
}

enum Handle {
    Local(Rc<Hold<FileEntry>>),
    Shared(Arc<FileEntry>),
    Owned(FileEntry),
}

impl Clone for CachedFileInfo {
    fn clone(&self) -> Self {
        Self {
            h: match &self.h {
                Handle::Local(r) => Handle::Local(Rc::clone(r)),
                Handle::Shared(a) => Handle::Shared(Arc::clone(a)),
                Handle::Owned(e) => Handle::Owned(e.duplicate()),
            },
        }
    }
}

impl std::ops::Deref for CachedFileInfo {
    type Target = FileEntry;
    #[inline]
    fn deref(&self) -> &FileEntry {
        match &self.h {
            Handle::Local(r) => r,
            Handle::Shared(a) => a,
            Handle::Owned(e) => e,
        }
    }
}

impl std::fmt::Debug for CachedFileInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.h {
            Handle::Local(_) => "local",
            Handle::Shared(_) => "shared",
            Handle::Owned(_) => "owned",
        };
        f.debug_tuple("CachedFileInfo")
            .field(&kind)
            .field(&**self)
            .finish()
    }
}

impl CachedFileInfo {
    /// 表に入れないエントリ
    #[inline]
    pub(crate) fn owned(e: FileEntry) -> Self {
        Self {
            h: Handle::Owned(e),
        }
    }

    /// HTTP/1.1 が送る fd（通常のファイルだけ）。ワーカーの索引のエントリはこのスレッドの参照カウントだけで渡す
    /// （共有の fd の参照カウントに触れない。F-361）
    #[inline]
    pub fn io_file(&self) -> Option<crate::runtime::io::File> {
        match &self.h {
            Handle::Local(r) if r.shared_file.is_some() => {
                let fd: Rc<dyn crate::runtime::io::LocalFd> = Rc::clone(r) as _;
                Some(crate::runtime::io::File::from_local(fd))
            }
            _ => self
                .shared_file()
                .map(|f| crate::runtime::io::File::from_shared(Arc::clone(f))),
        }
    }

    /// 試験用: 表のエントリ（表に入れなかったものは包む）。新しいスレッドで得た値を試験のスレッドへ渡す
    #[cfg(test)]
    pub(crate) fn into_entry(self) -> Arc<FileEntry> {
        match self.h {
            Handle::Local(r) => Arc::clone(&r.0),
            Handle::Shared(a) => a,
            Handle::Owned(e) => Arc::new(e),
        }
    }

    /// 試験用: このワーカーの索引の参照か
    #[cfg(test)]
    pub(crate) fn is_local(&self) -> bool {
        matches!(self.h, Handle::Local(_))
    }

    /// このワーカーの索引の参照（兄弟の表が覚える。F-361 の見直し 6）
    #[inline]
    pub(crate) fn local_rc(&self) -> Option<&Rc<Hold<FileEntry>>> {
        match &self.h {
            Handle::Local(r) => Some(r),
            _ => None,
        }
    }

    /// 試験用: 共有の表のエントリ（表に入れなかったものは None）
    #[cfg(test)]
    pub(crate) fn stored(&self) -> Option<&Arc<FileEntry>> {
        match &self.h {
            Handle::Local(r) => Some(&r.0),
            Handle::Shared(a) => Some(a),
            Handle::Owned(_) => None,
        }
    }
}

/// ワーカーの索引に置くもの（共有の表のエントリへの、このワーカーの参照）
pub(crate) struct LocalFile(Rc<Hold<FileEntry>>);

impl Held for LocalFile {
    #[inline]
    fn dead(&self) -> bool {
        self.0.dead.get()
    }
    fn retire(self, grave: &mut Grave) {
        retire_file(self.0, grave);
    }
}

/// このワーカーの参照を手放す。最後の参照ならエントリ（fd を持つ）を `grave` へ移す（このスレッドでは fd を閉じない）。
/// 要求がまだ持っていれば（`Rc` の複製）、その要求が手放すまで残る
pub(crate) fn retire_file(rc: Rc<Hold<FileEntry>>, grave: &mut Grave) {
    if let Ok(Hold(arc)) = Rc::try_unwrap(rc) {
        if let Some(e) = Arc::into_inner(arc) {
            grave.files.push(e);
        }
    }
}

/// 兄弟の表が覚えていた兄弟のエントリ（このワーカーの参照）を手放す（借用の外で）
pub(crate) fn retire_handle(l: &Local, rc: Rc<Hold<FileEntry>>) {
    l.retire(LocalFile(rc));
}

/// 兄弟の表が覚えた兄弟のエントリ（このワーカーの索引の参照）を、引き直さずに使う（使える〈除かれていない・有効期限・
/// 監視の世代〉ときだけ。当たりとして数える。F-361 の見直し 6）
#[inline]
pub(crate) fn reuse_local(
    rc: &Rc<Hold<FileEntry>>,
    now: Instant,
    ttl: Duration,
    gen: Option<super::watch::WatchGen>,
) -> Option<CachedFileInfo> {
    if rc.dead.get() || !rc.usable_at(now, ttl, gen) {
        return None;
    }
    OPEN_FILE_CACHE.hits.incr();
    Some(CachedFileInfo {
        h: Handle::Local(Rc::clone(rc)),
    })
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドのワーカーが open_file_cache の索引を引いた回数
    static INDEX_LOOKUPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 試験用: このスレッドのワーカーが open_file_cache の索引を引いた回数
#[cfg(test)]
pub(crate) fn index_lookups_here() -> u64 {
    INDEX_LOOKUPS.with(std::cell::Cell::get)
}

/// ワーカーの索引の件数の上限（プロセス全体の値 = `open_file_cache_max_entries`。ルートの上限はこれとの小さい方なので、
/// 共有の表はこれより多くを持たない。引いた要求のルートの上限では外さない。F-361 の見直し 4）
#[inline]
pub(crate) fn index_bound() -> usize {
    OPEN_FILE_CACHE.max_entries.load(Ordering::Relaxed)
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
pub(crate) async fn fetch_entry(at: At<'_>) -> Option<FileEntry> {
    #[cfg(target_os = "linux")]
    if let Some(res) = at.root.open_cached(at.rel) {
        let (file, st) = res.ok()?;
        let mut e =
            FileEntry::from_open_attrs(at.rel, st.len, st.modified, st.is_file, st.id, None);
        if st.is_file {
            e.set_shared_file(Arc::new(file));
        }
        return Some(e);
    }
    let (root, rel) = at.owned();
    crate::runtime::offload::offload(move || {
        let (file, meta) = root.open_file(&rel).ok()?;
        let mut e = FileEntry::from_open_metadata(&rel, &meta, None);
        if meta.is_file() {
            e.set_shared_file(Arc::new(file));
        }
        Some(e)
    })
    .await
}

/// [`fetch_entry`] の、表に入れない [`CachedFileInfo`] を返す版
pub(crate) async fn fetch_file_info(at: At<'_>) -> Option<CachedFileInfo> {
    fetch_entry(at).await.map(CachedFileInfo::owned)
}

/// キーのハッシャ。キーは実在するファイルのパスに限られる（存在しないパスは挿入しない）が、
/// 念のためプロセスごとに乱数シードを変える（foldhash）。xxh3 のストリーミング版ハッシャ
/// （`Xxh3Builder`）は短いキーでは遅い（FreeBSD のプロファイルで `xxh3_stateful_update` /
/// `digest` が上位に出た）ので使わない。
fn path_key_hasher() -> foldhash::quality::RandomState {
    foldhash::quality::RandomState::default()
}

/// ファイル情報キャッシュの共有の表（F-361: ミスの経路・掃除・統計だけが触る。要求が当たるのはワーカーの索引）
pub struct OpenFileCache {
    /// キャッシュエントリ（キー → エントリ。キーはエントリの `key` と同じ確保）
    entries: DashMap<Arc<[u8]>, Arc<FileEntry>, foldhash::quality::RandomState>,
    /// 表にあるエントリの数（入れる側が表の錠の中で上限と比べて足し、除く側が錠の中で引く）
    count: AtomicUsize,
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
    pub(crate) fn new() -> Self {
        Self {
            entries: DashMap::with_capacity_and_hasher(1024, path_key_hasher()),
            count: AtomicUsize::new(0),
            valid_duration_nanos: AtomicU64::new(60_000_000_000), // デフォルト60秒
            hits: crate::striped::StripedCounter::new(),
            misses: crate::striped::StripedCounter::new(),
            max_entries: AtomicUsize::new(10_000),
        }
    }

    /// 古いエントリを削除して `limit` 件未満にする（`limit` の 10% か、上限を超えた分の多い方。最低 1 件）。
    /// 以前は全体の上限の 10% だけを消していたので、上限が 10 件未満（`limit / 10 == 0`）だと何も消さずに
    /// 全エントリの走査と確保だけを挿入のたびに繰り返し、エントリは増え続けた（B-495）。
    ///
    /// 表の錠を持たずに呼ぶ（全部のシャードを読む）
    fn evict_oldest(&self, limit: usize) {
        let held = self.count.load(Ordering::Relaxed);
        let to_remove = (limit / 10).max(held.saturating_sub(limit) + 1);

        // 最も古いエントリから削除
        let mut oldest: Vec<(Arc<[u8]>, Instant)> = self
            .entries
            .iter()
            .map(|e| (Arc::clone(e.key()), e.value().cached_at))
            .collect();

        oldest.sort_by_key(|(_, time)| *time);

        for (path, _) in oldest.into_iter().take(to_remove) {
            self.remove_key(&path);
        }
    }

    /// キーのエントリを除く（数は表の錠の中で引き、`dead` を立てる）
    fn remove_key(&self, k: &[u8]) -> bool {
        let removed = self
            .entries
            .remove_if(k, |_, e| {
                e.dead.set();
                self.count.fetch_sub(1, Ordering::Relaxed);
                true
            })
            .is_some();
        if removed {
            local::note_death();
        }
        removed
    }

    /// `keep` が偽のエントリを除く（数は表の錠の中で引き、`dead` を立てる）
    fn retain(&self, keep: impl Fn(&[u8]) -> bool) {
        let mut killed = false;
        self.entries.retain(|k, e| {
            if keep(k) {
                return true;
            }
            e.dead.set();
            self.count.fetch_sub(1, Ordering::Relaxed);
            killed = true;
            false
        });
        if killed {
            local::note_death();
        }
    }

    /// キャッシュをクリア
    pub fn clear(&self) {
        super::precompressed::clear();
        self.retain(|_| false);
    }

    /// 特定の名前をキャッシュから削除
    pub fn invalidate(&self, at: At<'_>) {
        at.with_key(|k| self.remove_key(k));
    }

    /// 閉じたルートの id のエントリを捨てる（B-621。設定のリロード・監視のスレッドだけ）
    fn sweep(&self, ids: &[u64]) {
        self.retain(|k| !super::root::key_has_id(k, ids));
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

    /// 試験用: 表にあるエントリの数（数え方の確かめ）
    #[cfg(test)]
    pub(crate) fn counted(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// 試験用: キーの表のエントリ
    #[cfg(test)]
    pub(crate) fn stored_entry(&self, at: At<'_>) -> Option<Arc<FileEntry>> {
        at.with_key(|k| self.entries.get(k).map(|r| Arc::clone(r.value())))
    }

    /// 当たりだけを引く（I/O をしない）。ワーカーは自分の索引を引き、無ければ共有の表を引いてそのエントリを索引に入れる。
    /// ほかのスレッドは共有の表だけを引く。`limit` は要求のルートの上限（0 なら索引に入れず、共有の表のエントリを貸す）
    fn lookup(
        &self,
        l: &Local,
        at: At<'_>,
        ttl: Duration,
        gen: Option<super::watch::WatchGen>,
        limit: usize,
    ) -> Option<CachedFileInfo> {
        let now = crate::runtime::time::coarse_now();
        if !l.is_worker() {
            let e = at.with_key(|k| self.entries.get(k).map(|r| Arc::clone(r.value())))?;
            if !e.usable_at(now, ttl, gen) {
                return None;
            }
            self.hits.incr();
            return Some(CachedFileInfo {
                h: Handle::Shared(e),
            });
        }
        l.tick(now);
        #[cfg(test)]
        INDEX_LOOKUPS.with(|n| n.set(n.get() + 1));
        let h = l.key_of(at);
        let (hit, stale) = {
            let idx = l.files.borrow();
            match idx.get(h) {
                Some(e) if at.matches(e.0.key()) => {
                    if !e.dead() && e.0.usable_at(now, ttl, gen) {
                        (Some(Rc::clone(&e.0)), false)
                    } else {
                        (None, true)
                    }
                }
                _ => (None, false),
            }
        };
        if let Some(rc) = hit {
            self.hits.incr();
            return Some(CachedFileInfo {
                h: Handle::Local(rc),
            });
        }
        if stale {
            // 借用を終えてから手放す（最後の参照ならプールが閉じる）
            let old = l.files.borrow_mut().remove(h);
            if let Some(old) = old {
                l.retire(old);
            }
        }
        // 冷たい経路: 共有の表を引き、使えれば索引に入れる（I/O 無し）
        let e = at.with_key(|k| self.entries.get(k).map(|r| Arc::clone(r.value())))?;
        if e.dead.get() || !e.usable_at(now, ttl, gen) {
            return None;
        }
        self.hits.incr();
        if limit == 0 {
            // このルートは入れない（索引に入れず、ほかのルートの索引も外さない）
            return Some(CachedFileInfo {
                h: Handle::Shared(e),
            });
        }
        Some(adopt(l, h, e, self.max_entries.load(Ordering::Relaxed)))
    }

    /// 開いたエントリを表へ入れて、要求が持つ値を返す（入れる・同じ版の使えるエントリが既にあればそれを使う・入れない）。
    ///
    /// 上限（`limit`）は表の錠の中で数と比べて足す（並行して入れても上限を超えない）。上限に達していれば錠を出て古いものを
    /// 除き、1 回だけやり直す（それでも空かなければ入れない）。退いたハンドル（切り替え・リロードの後）で開いたものは入れない
    /// （B-621。その id は掃除済み）
    fn admit(
        &self,
        l: &Local,
        at: At<'_>,
        e: FileEntry,
        limit: usize,
        ttl: Duration,
        gen: Option<super::watch::WatchGen>,
    ) -> CachedFileInfo {
        // 上限 0 は「入れない」（B-495）
        if limit == 0 || !at.root.is_current() {
            return CachedFileInfo::owned(e);
        }
        let stored = match self.store(at, e, limit, ttl, gen) {
            Stored::In(stored) => stored,
            Stored::Refused(e) => return CachedFileInfo::owned(e),
        };
        // B-621 の 2 回目: 入れた後にハンドルが退いていたら除く（開いている間に切り替え・リロードが退かせて掃除を済ませて
        // いた。掃除は退かせた後に走るので、入れた後に退いていなければ、残ったエントリは掃除が除く）。ミスの経路だけ
        if !at.root.is_current() {
            self.invalidate(at);
            return CachedFileInfo {
                h: Handle::Shared(stored),
            };
        }
        if l.is_worker() {
            adopt(
                l,
                l.key_of(at),
                stored,
                self.max_entries.load(Ordering::Relaxed),
            )
        } else {
            CachedFileInfo {
                h: Handle::Shared(stored),
            }
        }
    }

    /// [`Self::admit`] の表の部分。入れた（または既にあった同じ版の使える）エントリ。入れなかったらエントリを返す
    fn store(
        &self,
        at: At<'_>,
        e: FileEntry,
        limit: usize,
        ttl: Duration,
        gen: Option<super::watch::WatchGen>,
    ) -> Stored {
        let key = at.shared_key();
        let mut e = e;
        let mut evicted = false;
        loop {
            match self.entries.entry(Arc::clone(&key)) {
                Entry::Occupied(mut o) => {
                    let cur = o.get();
                    if !cur.dead.get()
                        && cur.is_file == e.is_file
                        && cur.version() == e.version()
                        && cur.usable_at(crate::runtime::time::coarse_now(), ttl, gen)
                    {
                        // 並行して開いた同じ版が先に入っていた: それを使う（開いた fd は錠を出てから閉じる）
                        let cur = Arc::clone(cur);
                        drop(o);
                        drop(e);
                        return Stored::In(cur);
                    }
                    e.key = Some(key);
                    let new = Arc::new(e);
                    let old = o.insert(Arc::clone(&new));
                    // 置き換えは数を変えない
                    old.dead.set();
                    drop(o);
                    local::note_death();
                    drop(old);
                    return Stored::In(new);
                }
                Entry::Vacant(v) => {
                    if self.count.fetch_add(1, Ordering::Relaxed) < limit {
                        e.key = Some(key);
                        let new = Arc::new(e);
                        v.insert(Arc::clone(&new));
                        return Stored::In(new);
                    }
                    self.count.fetch_sub(1, Ordering::Relaxed);
                    drop(v);
                    if evicted {
                        return Stored::Refused(e);
                    }
                    self.evict_oldest(limit);
                    evicted = true;
                }
            }
        }
    }

    /// 設定を考慮したヒット判定のみ（フェッチしない・syscall/offload 一切なし、B-65）。
    ///
    /// `cache::open_static_file`（メタデータ+本体の複合取得 API）が、
    /// 「両方のキャッシュがヒットする場合は offload を 1 回も呼ばない」という条件を
    /// 満たすために使う。ミス時はここでは何もフェッチせず `None` を返すだけ
    /// （フェッチは呼び出し元が別途 offload 経由で行う）。
    #[cfg(test)]
    pub(crate) fn peek_with_config(
        &self,
        at: At<'_>,
        config: Option<&OpenFileCacheConfig>,
    ) -> Option<CachedFileInfo> {
        self.peek_in(ThisThread, at, config)
    }

    /// [`Self::peek_with_config`] の、使う索引を選べる版
    pub(crate) fn peek_in<L: LocalAccess>(
        &self,
        l: L,
        at: At<'_>,
        config: Option<&OpenFileCacheConfig>,
    ) -> Option<CachedFileInfo> {
        let (ttl, max_entries, gen) = effective_params(config)?;
        let limit = max_entries.min(self.max_entries.load(Ordering::Relaxed));
        l.with(|l| self.lookup(l, at, ttl, gen, limit))
    }

    /// 設定を考慮した挿入（B-65）。`get_or_fetch_with_config` の挿入部分と同じ
    /// admission control（最大エントリ数超過時は `evict_oldest`）を使う。
    /// 複合取得 API がオフロードで既に得たメタデータをキャッシュへ登録する用途。要求が持つ値を返す
    #[cfg(test)]
    pub(crate) fn insert_with_config(
        &self,
        at: At<'_>,
        e: FileEntry,
        config: Option<&OpenFileCacheConfig>,
    ) -> CachedFileInfo {
        self.insert_in(ThisThread, at, e, config)
    }

    /// [`Self::insert_with_config`] の、使う索引を選べる版
    pub(crate) fn insert_in<L: LocalAccess>(
        &self,
        l: L,
        at: At<'_>,
        e: FileEntry,
        config: Option<&OpenFileCacheConfig>,
    ) -> CachedFileInfo {
        let Some((ttl, max_entries, gen)) = effective_params(config) else {
            return CachedFileInfo::owned(e);
        };
        let limit = max_entries.min(self.max_entries.load(Ordering::Relaxed));
        l.with(|l| self.admit(l, at, e, limit, ttl, gen))
    }

    /// 設定を考慮してファイル情報を取得
    pub async fn get_or_fetch_with_config(
        &self,
        at: At<'_>,
        valid_duration: Duration,
        max_entries: usize,
        watch_gen: Option<super::watch::WatchGen>,
    ) -> Option<CachedFileInfo> {
        self.get_or_fetch_in(ThisThread, at, valid_duration, max_entries, watch_gen)
            .await
    }

    /// [`Self::get_or_fetch_with_config`] の、使う索引を選べる版
    pub(crate) async fn get_or_fetch_in<L: LocalAccess>(
        &self,
        l: L,
        at: At<'_>,
        valid_duration: Duration,
        max_entries: usize,
        watch_gen: Option<super::watch::WatchGen>,
    ) -> Option<CachedFileInfo> {
        // ルーティングごとの最大エントリ数（上限 0 は「入れない」。B-495）
        let limit = max_entries.min(self.max_entries.load(Ordering::Relaxed));
        // まずキャッシュから検索（ヒット時は非同期待機なし）
        if let Some(hit) = l.with(|l| self.lookup(l, at, valid_duration, watch_gen, limit)) {
            return Some(hit);
        }

        // キャッシュミス: ファイルシステムから取得（オフロードで非同期）
        self.misses.incr();

        // F-272: 開く前に世代を読む（読み込み中の差し替えを新しい世代で残さない）
        let stamp = super::watch::stamp(watch_gen);
        let mut e = fetch_entry(at).await?;
        e.stamp = stamp;
        Some(l.with(|l| self.admit(l, at, e, limit, valid_duration, watch_gen)))
    }
}

/// [`OpenFileCache::store`] の結果
enum Stored {
    /// 入れた（または既にあった同じ版の使える）エントリ
    In(Arc<FileEntry>),
    /// 入れなかった（上限）
    Refused(FileEntry),
}

impl Stored {
    /// 試験用: 入れたか
    #[cfg(test)]
    fn is_in(&self) -> bool {
        matches!(self, Stored::In(_))
    }
}

/// 共有の表のエントリをワーカーの索引に入れて、要求が持つ値を返す（冷たい経路。索引がプロセス全体の上限〈`bound` =
/// `open_file_cache_max_entries`。[`index_bound`]〉に達していれば決まった順で外す。引いた要求のルートの上限では外さない。
/// 外したもの・置き換えたものは借用を終えてから手放す）
fn adopt(l: &Local, h: KeyHash, e: Arc<FileEntry>, bound: usize) -> CachedFileInfo {
    let rc = Rc::new(Hold(e));
    let mut out = Vec::new();
    let old = {
        let mut idx = l.files.borrow_mut();
        if idx.get(h).is_none() {
            l.make_room(&mut idx, bound.max(1), u64::MAX, 0, &mut out);
        }
        idx.insert(h, LocalFile(Rc::clone(&rc)))
    };
    l.retire_all(old.into_iter().chain(out));
    CachedFileInfo {
        h: Handle::Local(rc),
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
    let Some((valid_duration, max_entries, watch_gen)) = effective_params(config) else {
        // キャッシュ無効時は直接フェッチ（キャッシュしない）
        return fetch_file_info(at).await;
    };
    // キャッシュから取得（有効期間と最大エントリ数を考慮）
    OPEN_FILE_CACHE
        .get_or_fetch_in(ThisThread, at, valid_duration, max_entries, watch_gen)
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
    use crate::cache::watch::WatchGen;
    use crate::cache::{FileId, StaticRoot};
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
            futures::executor::block_on(fetch_entry(At::new(&root, name))).unwrap()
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
        assert!(cache.entries.contains_key(&*At::new(&root, "f19").key()));
        assert_eq!(cache.counted(), cache.len());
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
        assert!(cache.entries.contains_key(&*At::new(&root, "f19").key()));
        assert_eq!(cache.counted(), cache.len());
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
                .clone()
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
        let e = futures::executor::block_on(fetch_entry(At::new(&outer, "public/x"))).unwrap();
        cache.insert_with_config(At::new(&outer, "public/x"), e, Some(&cfg));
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

    // ---- F-361: ワーカーの索引 ----

    /// 試験のワーカー（自分で作った索引。種を変えると別のワーカー）
    fn worker(seed: u64) -> Local {
        let l = Local::new();
        l.make_worker(seed);
        l
    }

    fn get_in(
        cache: &OpenFileCache,
        l: &Local,
        at: At<'_>,
        limit: usize,
        gen: Option<WatchGen>,
    ) -> Option<CachedFileInfo> {
        futures::executor::block_on(cache.get_or_fetch_in(
            l,
            at,
            Duration::from_secs(60),
            limit,
            gen,
        ))
    }

    /// ワーカーは当たりを自分の索引から返し、要求ごとの複製は表のエントリの参照カウントに触れない。別のワーカーは表の
    /// エントリを自分の索引に入れる（開き直さない）。索引を捨てると、その参照を手放す
    #[test]
    fn a_worker_hits_its_own_index_and_another_worker_adopts_the_stored_entry() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let (w1, w2) = (worker(1), worker(2));
        let at = At::new(&root, "a.txt");

        let first = get_in(&cache, &w1, at, 100, None).unwrap();
        assert!(first.is_local());
        assert_eq!((cache.hits(), cache.misses()), (0, 1));
        let stored = cache.stored_entry(at).unwrap();
        assert!(Arc::ptr_eq(first.stored().unwrap(), &stored));
        // 表・w1 の索引・この試験の写し
        assert_eq!(Arc::strong_count(&stored), 3);

        let hits: Vec<_> = (0..4)
            .map(|_| get_in(&cache, &w1, at, 100, None).unwrap())
            .collect();
        let copies: Vec<_> = hits.to_vec();
        assert!(hits
            .iter()
            .chain(&copies)
            .all(|h| h.is_local() && Arc::ptr_eq(h.stored().unwrap(), &stored)));
        assert_eq!(Arc::strong_count(&stored), 3, "hits share w1's reference");
        assert_eq!((cache.hits(), cache.misses()), (4, 1));

        let other = get_in(&cache, &w2, at, 100, None).unwrap();
        assert!(other.is_local() && Arc::ptr_eq(other.stored().unwrap(), &stored));
        assert_eq!(Arc::strong_count(&stored), 4);
        assert_eq!((cache.hits(), cache.misses()), (5, 1));

        drop((first, hits, copies, other));
        drop(w1);
        drop(w2);
        assert_eq!(Arc::strong_count(&stored), 2);
    }

    /// 別のワーカーが上限で除いたエントリは、次に引けば使わず（ミス）、アイドル点で手放す。表は上限を超えない
    #[test]
    fn an_entry_evicted_by_another_worker_is_not_used_and_is_released_at_the_idle_point() {
        let dir = tempdir().unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(dir.path().join(n), n).unwrap();
        }
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let (w1, w2) = (worker(1), worker(2));
        let at = |n: &'static str| At::new(&root, n);

        drop(get_in(&cache, &w1, at("a"), 2, None).unwrap());
        // 古い順を決める（エントリの時刻で古いものから除く）
        std::thread::sleep(Duration::from_millis(5));
        drop(get_in(&cache, &w1, at("b"), 2, None).unwrap());
        std::thread::sleep(Duration::from_millis(5));
        let old_a = cache.stored_entry(at("a")).unwrap();

        // w2 が 3 件目を入れる: 表は上限 2 のまま、いちばん古い a を除く
        drop(get_in(&cache, &w2, at("c"), 2, None).unwrap());
        assert_eq!((cache.len(), cache.counted()), (2, 2));
        assert!(cache.stored_entry(at("a")).is_none() && old_a.dead.get());
        // w1 の索引はまだ a を持つ（見回り・アイドル点の前）
        assert_eq!(w1.files.borrow().len(), 2);
        assert_eq!(Arc::strong_count(&old_a), 2);

        // 引けば使わない（死んだ印を見てミスにし、開き直す。表は b を除いて a を入れ直す）
        let misses = cache.misses();
        let again = get_in(&cache, &w1, at("a"), 2, None).unwrap();
        assert_eq!(cache.misses(), misses + 1, "a dead entry is not a hit");
        assert!(!Arc::ptr_eq(again.stored().unwrap(), &old_a));
        assert_eq!(
            Arc::strong_count(&old_a),
            1,
            "the stale reference was dropped"
        );
        assert_eq!((cache.len(), cache.counted()), (2, 2));

        // アイドル点: w1 の索引の死んだ b を手放す（新しい a は残る）
        drop(again);
        assert_eq!(w1.files.borrow().len(), 2, "the new a and the dead b");
        w1.sweep_idle();
        assert_eq!(w1.files.borrow().len(), 1);
        assert!(get_in(&cache, &w1, at("a"), 2, None).unwrap().is_local());
    }

    /// 空にする（管理の API の purge）・閉じたルートの掃除（リロード）で除いたエントリへのワーカーの参照は、アイドル点で
    /// 手放す。それまでは引いても使わない
    #[test]
    fn purge_and_retired_roots_release_worker_references_at_the_idle_point() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("p"), b"p").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let w = worker(3);
        let at = At::new(&root, "p");
        for purge in ["clear", "sweep"] {
            drop(get_in(&cache, &w, at, 100, None).unwrap());
            let stored = cache.stored_entry(at).unwrap();
            assert_eq!(Arc::strong_count(&stored), 3, "{purge}");
            match purge {
                "clear" => cache.clear(),
                _ => cache.sweep(&[root.id()]),
            }
            assert!(stored.dead.get() && cache.is_empty(), "{purge}");
            assert_eq!(cache.counted(), 0, "{purge}");
            // アイドル点の前はワーカーが持ち続ける
            assert_eq!(Arc::strong_count(&stored), 2, "{purge}");
            w.sweep_idle();
            assert_eq!(
                Arc::strong_count(&stored),
                1,
                "{purge}: released at the idle point"
            );
            assert_eq!(w.files.borrow().len(), 0, "{purge}");
        }
    }

    /// 監視しているルートの世代が進むと、どのワーカーの索引のエントリも使わない（開き直して入れ直したものを使う）
    #[test]
    fn a_watch_generation_change_is_a_miss_in_every_worker() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("w"), b"w").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let gen = WatchGen::for_test();
        let (w1, w2) = (worker(4), worker(5));
        let at = At::new(&root, "w");
        let old = get_in(&cache, &w1, at, 100, Some(gen)).unwrap();
        assert!(get_in(&cache, &w2, at, 100, Some(gen)).unwrap().is_local());
        assert_eq!((cache.hits(), cache.misses()), (1, 1));

        gen.bump_for_test();
        let new = get_in(&cache, &w1, at, 100, Some(gen)).unwrap();
        assert_eq!(cache.misses(), 2, "the old generation is not a hit");
        assert!(!Arc::ptr_eq(new.stored().unwrap(), old.stored().unwrap()));
        assert!(
            old.stored().unwrap().dead.get(),
            "the replaced entry is dead"
        );
        // w2 は自分の索引の古いものを使わず、表の新しいものを入れる
        let seen = get_in(&cache, &w2, at, 100, Some(gen)).unwrap();
        assert!(Arc::ptr_eq(seen.stored().unwrap(), new.stored().unwrap()));
        assert_eq!((cache.hits(), cache.misses()), (2, 2));
    }

    /// 上限で並行して入れても、表の件数は上限を超えず、数は表と一致する（数は表の錠の中で上限と比べて足す）
    #[test]
    fn the_entry_limit_holds_when_threads_insert_at_the_limit_together() {
        const LIMIT: usize = 16;
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let names: Vec<String> = (0..8 * 64).map(|i| format!("n{i}")).collect();
        let stored = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for chunk in names.chunks(64) {
                let (cache, root, stored) = (&cache, &root, &stored);
                s.spawn(move || {
                    for name in chunk {
                        let e = FileEntry::from_open_attrs(
                            name,
                            1,
                            None,
                            true,
                            FileId::default(),
                            None,
                        );
                        let at = At::new(root, name);
                        if cache
                            .store(at, e, LIMIT, Duration::from_secs(60), None)
                            .is_in()
                        {
                            stored.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert!(cache.len() <= LIMIT, "{} entries", cache.len());
        assert_eq!(cache.counted(), cache.len());
        assert!(stored.load(Ordering::Relaxed) >= LIMIT);
    }

    /// 1 つのスレッドの中で、引く（見回りが死んだものを外す）→ 入れる、を続けても索引の借用が重ならない
    #[test]
    fn lookup_sweep_and_insert_on_one_thread_do_not_overlap_borrows() {
        let dir = tempdir().unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let names: Vec<String> = (0..40).map(|i| format!("r{i}")).collect();
        for n in &names {
            std::fs::write(dir.path().join(n), n).unwrap();
        }
        let cache = OpenFileCache::new();
        let w = worker(6);
        for round in 0..3 {
            for n in &names {
                assert!(
                    get_in(&cache, &w, At::new(&root, n), 8, None).is_some(),
                    "{round}"
                );
            }
            // 半分を除いて、次の引きで見回りを走らせる（引く → 見回り → 入れる、が 1 回の呼び出しの中で続く）
            for n in names.iter().step_by(2) {
                cache.invalidate(At::new(&root, n));
            }
            w.expire_tick_for_test();
        }
        // 索引の上限はプロセス全体の値（ルートの上限 8 では外さない。F-361 の見直し 4）。見回りが死んだものを外した後は、
        // 表にあるものだけが残る
        w.sweep_idle();
        assert!(w.files.borrow().len() <= cache.len());
        assert!(cache.len() <= 8);
    }

    /// リロードで索引の上限（`open_file_cache_max_entries`）が下がった後に入れる要求が外すのは [`EVICT_STEP`] 件まで
    /// （2 回目の作りは超えた分を全部外していた）。残りは次に引く要求の見回りの点が削る（実際に引く経路で。大きな件数での
    /// 予算〈1 回の引きに `SCAN_STEP` 件〉は `cache::local` の試験が fd を持たない索引で見る。この試験が開いたままにする fd は
    /// 30 件ほど: OpenBSD の既定のソフトの上限 128 の中。F-361 の 3 回目のレビュー c2-2）
    #[test]
    fn a_lowered_bound_evicts_a_bounded_number_on_insert_and_the_next_lookup_trims_the_rest() {
        use crate::cache::local::EVICT_STEP;
        const N: usize = 30;
        const BOUND: usize = 10;
        let dir = tempdir().unwrap();
        let names: Vec<String> = (0..N).map(|i| format!("f{i}")).collect();
        for n in names.iter().map(String::as_str).chain(["new"]) {
            std::fs::write(dir.path().join(n), n).unwrap();
        }
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let w = worker(14);
        for n in &names {
            drop(get_in(&cache, &w, At::new(&root, n), 1000, None).unwrap());
        }
        assert_eq!(w.files.borrow().len(), N);
        // 見回りの点を今済ませる（次の引きで見回りが走らない = 外すのは入れるときの分だけ）
        w.tick(Instant::now());
        // リロードで上限が 10 に下がった
        cache.max_entries.store(BOUND, Ordering::Relaxed);
        let at = At::new(&root, "new");
        drop(get_in(&cache, &w, at, BOUND, None).unwrap());
        assert_eq!(
            w.files.borrow().len(),
            N + 1 - EVICT_STEP,
            "the insert evicted EVICT_STEP entries, not the whole excess"
        );
        // 次に引く要求の見回りの点が上限まで削る
        drop(get_in(&cache, &w, at, BOUND, None).unwrap());
        assert!(w.files.borrow().len() <= BOUND);
        assert!(get_in(&cache, &w, at, BOUND, None).unwrap().is_local());
    }

    /// ワーカーの索引はルートに共通で、上限はプロセス全体の値（`open_file_cache_max_entries`）。上限の小さいルートの要求は
    /// ほかのルートが入れた参照を外さず、上限 0 のルート（何もキャッシュしない）の要求は索引に入れず、索引を空にもしない
    /// （F-361 の見直し 4）
    #[test]
    fn a_route_with_a_small_or_zero_limit_does_not_evict_another_routes_handles() {
        let dir = tempdir().unwrap();
        let names: Vec<String> = (0..50).map(|i| format!("f{i}")).collect();
        for n in names.iter().map(String::as_str).chain(["x", "y"]) {
            std::fs::write(dir.path().join(n), n).unwrap();
        }
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let (w, other) = (worker(11), worker(12));
        for n in &names {
            assert!(get_in(&cache, &w, At::new(&root, n), 100, None)
                .unwrap()
                .is_local());
        }
        assert_eq!(w.files.borrow().len(), 50);
        // 表にあって w の索引に無いもの（ほかのワーカーが上限 100 のルートで入れた）
        for n in ["x", "y"] {
            drop(get_in(&cache, &other, At::new(&root, n), 100, None).unwrap());
        }
        // 上限 2 のルートの要求が x を索引に入れる: ほかのルートの 50 件を外さない
        let x = get_in(&cache, &w, At::new(&root, "x"), 2, None).unwrap();
        assert!(x.is_local());
        assert_eq!(
            w.files.borrow().len(),
            51,
            "the small route evicted nothing"
        );
        // 上限 0 のルートの要求: 表のエントリを貸すが、索引に入れず、索引を空にしない
        let y = get_in(&cache, &w, At::new(&root, "y"), 0, None).unwrap();
        assert!(!y.is_local());
        assert!(Arc::ptr_eq(
            y.stored().unwrap(),
            &cache.stored_entry(At::new(&root, "y")).unwrap()
        ));
        assert_eq!(
            w.files.borrow().len(),
            51,
            "the zero route left the index alone"
        );
        // それまでに入れたものは、上限の大きいルートからも索引で当たる
        let hits = cache.hits();
        for n in &names {
            assert!(get_in(&cache, &w, At::new(&root, n), 100, None)
                .unwrap()
                .is_local());
        }
        assert_eq!(cache.hits(), hits + 50);
    }

    /// 2 つの名前のハッシュが索引の同じ位置になっても、引いた名前と違う名前のエントリを返さない（実際に引く関数で。
    /// F-361 の見直し 7）
    #[test]
    fn two_names_on_one_index_hash_never_return_each_other() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"a").unwrap();
        std::fs::write(dir.path().join("b"), b"bb").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let w = worker(13);
        let h = crate::cache::KeyHash(42);
        let (a, b) = (At::with_hash(&root, "a", h), At::with_hash(&root, "b", h));
        let size = |i: &CachedFileInfo| i.file_size;
        assert_eq!(get_in(&cache, &w, a, 100, None).map(|i| size(&i)), Some(1));
        assert_eq!(w.files.borrow().len(), 1);
        // 索引の位置 42 には a がある。b を引いても a を返さない（表に無いので開く）
        let peek = |at| {
            let cfg = OpenFileCacheConfig {
                enabled: Some(true),
                valid_duration_secs: Some(60),
                max_entries: Some(100),
                ..Default::default()
            };
            cache.peek_in(&w, at, Some(&cfg)).map(|i| size(&i))
        };
        assert_eq!(peek(b), None, "only a is cached, at b's position");
        assert_eq!(get_in(&cache, &w, b, 100, None).map(|i| size(&i)), Some(2));
        // 今は b が位置 42 にあり、a は表にある（索引で当たらず、表から入れ直す）
        assert_eq!(peek(a), Some(1));
        assert_eq!(peek(b), Some(2));
        assert_eq!(peek(a), Some(1));
        assert_eq!(w.files.borrow().len(), 1);
    }

    /// ワーカーのスレッドが終わると、そのスレッドの索引の参照は手放される（表の参照だけが残る）
    #[test]
    fn a_worker_thread_releases_its_references_when_it_exits() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("x"), b"x").unwrap();
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let at = At::new(&root, "x");
        std::thread::scope(|s| {
            s.spawn(|| {
                local::enter_worker();
                let info = futures::executor::block_on(cache.get_or_fetch_in(
                    ThisThread,
                    at,
                    Duration::from_secs(60),
                    100,
                    None,
                ))
                .unwrap();
                assert!(info.is_local());
                // 表・この索引・試験の写し
                assert_eq!(Arc::strong_count(&cache.stored_entry(at).unwrap()), 3);
            })
            .join()
            .unwrap();
        });
        // 表・試験の写し
        assert_eq!(Arc::strong_count(&cache.stored_entry(at).unwrap()), 2);
    }

    /// HTTP/1.1 が送る fd（`runtime::io::File`）と offload へ渡す共有の参照は、エントリが表から除かれ、ワーカーの索引が
    /// 手放した後も、同じファイルの fd のまま読める。両方を落とすと fd は閉じる（条件 5）
    #[cfg(unix)]
    #[test]
    // 理由付き allow: `stat` の型は OS で違う（macOS の st_dev は i32）
    #[allow(clippy::unnecessary_cast)]
    fn an_io_file_from_a_cached_handle_keeps_the_fd_until_it_is_dropped() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        use std::os::unix::io::AsRawFd;
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("fd.txt"), b"held-fd").unwrap();
        let meta = std::fs::metadata(dir.path().join("fd.txt")).unwrap();
        let ident = (meta.dev(), meta.ino());
        let fstat = |fd: i32| {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: st は fstat が書く領域
            let r = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
            // SAFETY: r == 0 なら fstat が書いた
            (r == 0).then(|| unsafe {
                let st = st.assume_init();
                (st.st_dev as u64, st.st_ino as u64)
            })
        };
        let root = StaticRoot::open_dir_for_test(dir.path());
        let cache = OpenFileCache::new();
        let w = worker(7);
        let at = At::new(&root, "fd.txt");

        let info = get_in(&cache, &w, at, 100, None).unwrap();
        let entry = Arc::downgrade(info.stored().unwrap());
        // HTTP/1.1 の送る fd（このワーカーの参照）と、offload へ渡す共有の参照
        let io = info.io_file().unwrap();
        let Handle::Local(rc) = &info.h else {
            panic!("a worker's handle is local");
        };
        let off = crate::runtime::io::LocalFd::shared(&**rc);
        drop(info);

        cache.invalidate(at);
        w.sweep_idle();
        assert_eq!((cache.len(), w.files.borrow().len()), (0, 0));
        assert!(entry.upgrade().is_some(), "the io::File keeps the entry");
        assert_eq!(fstat(io.as_raw_fd()), Some(ident));
        let (n, buf) = futures::executor::block_on(io.read_at(Vec::with_capacity(16), 0));
        assert_eq!((n.unwrap(), &buf[..]), (7, &b"held-fd"[..]));

        drop(io);
        assert!(
            entry.upgrade().is_none(),
            "the entry is gone with the io::File"
        );
        assert_eq!(fstat(off.as_raw_fd()), Some(ident));
        let mut buf = [0u8; 7];
        off.read_exact_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"held-fd");

        let fd = off.as_raw_fd();
        drop(off);
        // 閉じた（番号がほかの試験で使い回されても、このファイルではない）
        assert_ne!(fstat(fd), Some(ident), "the fd is closed");
    }
}
