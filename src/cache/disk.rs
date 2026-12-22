//! プロキシのキャッシュのディスクの層（F-355）。
//!
//! 1 つの `disk_path`（ディレクトリ）に 1 つの層。層は起動時に作り、プロセスの終わりまで生きる。ファイルを作る・書く・
//! 名前を変える・消すのは層のスレッド（`veil-cache-disk-N`）だけで、ワーカーはディスクを待たない（書き込みは列へ渡して
//! 戻る。列に溜まったまま書いていないバイトには上限があり、溢れる保存はやめる）。
//!
//! - ファイルは本文だけ（chunked の枠を解いた生の本文を先頭から）。メタデータ（キー・状態・ヘッダ・期限）はメモリの
//!   `CacheEntry` に置き、ディスクのものは読まない（作り直さない）。
//! - 名前はプロセスごとの乱数の世代のディレクトリ（`live-<16 桁>`）の下の、層の数え上げ（`ab/<16 桁>`。`ab` は数の下位の
//!   1 バイト）。要求のデータ（キー・ホスト・パス）から作らない。
//! - ファイルは 0600、ディレクトリは 0700。書きかけは `.w-<16 桁>` に `O_CREAT|O_EXCL|O_NOFOLLOW` で作り、書き終えて大きさを
//!   確かめてから名前を変える。受け取る先（[`DiskWrite::commit`] の `publish`。第 2 段は索引）へ渡すのはその後なので、
//!   書きかけは返らない。
//! - 大きさ（[`PAGE`] 単位に切り上げ）とファイルの数は、作る前に予約し、上限を超える予約は断り、消し終えてから返す。
//!   予約は比べて交換する（[`reserve`]）ので、数そのものが `max_disk_size` とファイルの数の上限をどの瞬間にも超えない
//!   （超え得るのは、消せない前の世代の残りを数えたときだけ。そのときは新しい予約が入らない）。
//! - 起動は空から始める。前の世代（とルートの中の錠のほかの名前）は、層を使い始める前に層のスレッドが消す。
//! - 当たりは層のルートの fd の下で開き、開くたびに（装置, inode, 大きさ）を公開したときの値と比べる（[`DiskBody::open`]）。
//!   切り詰められた・差し替えられた・ほかの者が置いたファイルは返さない。
//!
//! **第 1 段（今）**: 層そのもの（準備の検査・錠・層のスレッド・予約・書き込みの仕事・[`DiskBody`]）。試験からしか届かない
//! ので、Linux の試験のビルドだけでコンパイルする（`cache/mod.rs`）。データプレーンのストアはまだ層を持たない
//! （`disk_path` は警告してメモリに置く。B-494）。第 2 段で Linux のデータプレーンへ配線し、第 3 段でほかの OS の
//! ファイルの操作（`sys`）を足す。

use super::entry::CacheEntry;
use bytes::Bytes;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// ファイルの大きさを数える単位（ファイルごとに切り上げる）。ファイルの数の上限は `max_disk_size / PAGE`
pub(crate) const PAGE: u64 = 4096;
/// 長さの分からない本文の予約の刻み
const STEP: u64 = 1 << 20;
/// 層のスレッドへ渡して書き終えていないバイトの上限の既定（層ごと）
pub(crate) const QUEUE_MAX: u64 = 64 << 20;
/// 書き込みの誤りの後、新しい保存がディスクを使わない時間の既定
pub(crate) const BACKOFF: Duration = Duration::from_secs(10);
/// 消せなかったファイル（と前の世代の残り）を消し直す間隔の既定
const RETRY: Duration = Duration::from_secs(1);
/// [`DiskTier::stop`] が、期限の後に層のスレッドが抜けるのを待つ分
const STOP_GRACE: Duration = Duration::from_millis(500);
/// 世代のディレクトリの名前の長さ（`live-` + 16 桁）
const GEN_LEN: usize = 21;
/// 層のルートからの、公開したファイルの名前の長さ（`live-<16>/ab/<16>` + NUL）
pub(crate) const NAME_LEN: usize = 42;
/// 世代のディレクトリからの公開した名前（`ab/<16>` + NUL）
const REL_LEN: usize = 20;
/// 世代のディレクトリからの書きかけの名前（`ab/.w-<16>` + NUL）
const TEMP_LEN: usize = 23;

/// 層の状態（[`DiskTier::state`]）
const STARTING: u8 = 0;
const READY: u8 = 1;
const BACKING_OFF: u8 = 2;
const STOPPING: u8 = 3;

/// 試験の失敗の注入のビット（[`DiskTier::inject`]。試験の無いビルドでは見ない）
const INJECT_CREATE: u8 = 1;
const INJECT_WRITE: u8 = 2;
const INJECT_RENAME: u8 = 4;
const INJECT_UNLINK: u8 = 8;
const INJECT_DELETE_OLD: u8 = 16;

/// `n` を `unit` の倍数へ切り上げる
#[inline]
fn round_up(n: u64, unit: u64) -> u64 {
    n.div_ceil(unit).saturating_mul(unit)
}

/// `total` に `n` を上限 `max` の中で予約する。比べて交換するので、数そのものが上限を超える瞬間も無い（足した後が上限を
/// 超えるなら何も変えずに偽。足してから戻す形〈B-690〉と違い、ほかの予約が戻す前の値を見て断られることも無い）
#[inline]
fn reserve(total: &AtomicU64, n: u64, max: u64) -> bool {
    let mut cur = total.load(Ordering::Relaxed);
    loop {
        let Some(next) = cur.checked_add(n).filter(|&v| v <= max) else {
            return false;
        };
        match total.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// 16 進の小文字で `v` を 16 桁書く
fn hex16(out: &mut [u8], v: u64) {
    for (i, b) in out[..16].iter_mut().enumerate() {
        *b = HEX[((v >> (60 - 4 * i)) & 0xf) as usize];
    }
}

/// シャードの名前（数の下位の 1 バイトの 16 進 2 桁）
fn hex2(out: &mut [u8], v: u8) {
    out[0] = HEX[(v >> 4) as usize];
    out[1] = HEX[(v & 0xf) as usize];
}

/// 世代のディレクトリからの公開した名前（`ab/<16>` + NUL）
fn rel_final(id: u64) -> [u8; REL_LEN] {
    let mut b = [0u8; REL_LEN];
    hex2(&mut b[0..2], id as u8);
    b[2] = b'/';
    hex16(&mut b[3..19], id);
    b
}

/// 世代のディレクトリからの書きかけの名前（`ab/.w-<16>` + NUL）
fn rel_temp(id: u64) -> [u8; TEMP_LEN] {
    let mut b = [0u8; TEMP_LEN];
    hex2(&mut b[0..2], id as u8);
    b[2..6].copy_from_slice(b"/.w-");
    hex16(&mut b[6..22], id);
    b
}

/// 層のルートからの公開した名前（`live-<16>/ab/<16>` + NUL）
fn full_name(gen: &[u8; GEN_LEN], id: u64) -> [u8; NAME_LEN] {
    let mut b = [0u8; NAME_LEN];
    b[..GEN_LEN].copy_from_slice(gen);
    b[GEN_LEN] = b'/';
    b[GEN_LEN + 1..].copy_from_slice(&rel_final(id));
    b
}

/// 層のルートからの書きかけの名前（消し直しの列に置くとき）
fn full_temp(gen: &[u8; GEN_LEN], id: u64) -> CString {
    let mut v = Vec::with_capacity(GEN_LEN + TEMP_LEN);
    v.extend_from_slice(gen);
    v.push(b'/');
    v.extend_from_slice(&rel_temp(id)[..TEMP_LEN - 1]);
    CString::new(v).unwrap_or_default()
}

/// 世代のディレクトリの名前（+ NUL）
fn gen_cstr(gen: &[u8; GEN_LEN]) -> [u8; GEN_LEN + 1] {
    let mut b = [0u8; GEN_LEN + 1];
    b[..GEN_LEN].copy_from_slice(gen);
    b
}

/// NUL で終わる名前の配列を `CStr` として見る（作ったのはこのファイルで、途中に NUL は無い）
fn as_cstr(b: &[u8]) -> &CStr {
    CStr::from_bytes_with_nul(b).unwrap_or_default()
}

/// この起動の世代の名前（`live-` + OS の乱数から作った 16 桁）
fn new_gen() -> [u8; GEN_LEN] {
    use std::hash::{BuildHasher, Hasher};
    // `RandomState` の鍵は OS の乱数から作られる（同じプロセスの次の呼び出しは鍵を 1 つ進める）。時刻も混ぜる
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    let mut g = [0u8; GEN_LEN];
    g[..5].copy_from_slice(b"live-");
    hex16(&mut g[5..], h.finish());
    g
}

/// ディスクに置かなかった理由（`veil_proxy_cache_disk_skipped_total{reason}`。メトリクスへは第 4 段で出す）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skip {
    /// 層がまだ使えない（前の世代を消している）・止めている
    NotReady,
    /// 書き込みの誤りの後で、ディスクを使わない間
    Backoff,
    /// 層のスレッドへ渡して書いていないバイトが上限に達した
    Busy,
    /// 同じキーをほかの保存が書いている
    InFlight,
    /// 大きさかファイルの数の予約が上限に入らない
    Reserve,
    /// 本文がディスクの 1 エントリの上限（`max_disk_size / 8`）を超える
    TooLarge,
}

impl Skip {
    const COUNT: usize = 6;

    /// メトリクスのラベル
    pub(crate) fn label(self) -> &'static str {
        match self {
            Skip::NotReady => "not_ready",
            Skip::Backoff => "backoff",
            Skip::Busy => "busy",
            Skip::InFlight => "in_flight",
            Skip::Reserve => "reserve",
            Skip::TooLarge => "too_large",
        }
    }
}

/// 誤りの数を分ける操作（`veil_proxy_cache_disk_errors_total{op}`。メトリクスへは第 4 段で出す）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Open,
    Read,
    Write,
    Rename,
    Unlink,
    DeleteOld,
}

impl Op {
    const COUNT: usize = 6;

    /// メトリクスのラベル
    pub(crate) fn label(self) -> &'static str {
        match self {
            Op::Open => "open",
            Op::Read => "read",
            Op::Write => "write",
            Op::Rename => "rename",
            Op::Unlink => "unlink",
            Op::DeleteOld => "delete_old",
        }
    }
}

/// 層の上限と間隔（`max_disk_size`・`memory_threshold` と、試験が短くする間隔）
#[derive(Clone, Copy, Debug)]
pub(crate) struct TierLimits {
    /// 予約の合計の上限（`max_disk_size`。ファイルの数の上限はこれを [`PAGE`] で割ったもの、1 エントリの上限は 8 で
    /// 割ったもの）
    pub(crate) max_bytes: u64,
    /// これより大きい本文をディスクへ置く（`memory_threshold`。第 2 段の取り込みが使う）
    pub(crate) threshold: u64,
    /// 層のスレッドへ渡して書いていないバイトの上限
    pub(crate) queue_max: u64,
    /// 書き込みの誤りの後、ディスクを使わない時間
    pub(crate) backoff: Duration,
    /// 消せなかったものを消し直す間隔
    pub(crate) retry: Duration,
}

impl TierLimits {
    /// 設定の値から（列・間隔は既定）
    pub(crate) fn new(max_bytes: u64, threshold: u64) -> Self {
        Self {
            max_bytes,
            threshold,
            queue_max: QUEUE_MAX,
            backoff: BACKOFF,
            retry: RETRY,
        }
    }
}

/// 書き終えたファイルを受け取る先（第 2 段はストアの索引へ入れる。試験は受け取って調べる）。層のスレッドで呼ぶ
pub(crate) type Publish = Box<dyn FnOnce(Option<DiskBody>) + Send>;

/// 層のスレッドへ渡す仕事。層のスレッドは届いた順に 1 つずつ行う
enum Job {
    /// 書きかけのファイルを作る
    Create { id: u64 },
    /// 書きかけのファイルの続きに書く（書いたら `queued_bytes` から引く）
    Append { id: u64, data: Bytes },
    /// 書き終えた。長さが `len` なら確かめて名前を変え、[`DiskBody`] を `publish` へ渡す（だめなら消して `None`）
    Commit {
        id: u64,
        reserved: u64,
        len: u64,
        key_hash: u64,
        publish: Publish,
    },
    /// 書くのをやめた（書きかけを消して予約を返す）
    Abort {
        id: u64,
        reserved: u64,
        key_hash: u64,
    },
    /// 公開したファイルを消して、消せたら予約を返す（[`DiskBody`] の drop）
    Unlink { name: [u8; NAME_LEN], charge: u64 },
    /// 索引から外したエントリをまとめて層のスレッドで落とす（PURGE・掃除。最後の参照ならそのファイルを消す）
    Drop(Vec<Arc<CacheEntry>>),
    /// 前の世代（とルートの中のほかの名前）を消してから、層を使えるようにする（起こしたときに 1 回）
    DeleteOld,
    /// 止まる。期限までにこの世代のファイルを消す
    Stop { deadline: Instant },
    /// 試験用: ここまでの仕事を終えたら知らせる（真なら消し直しも今行う）
    #[cfg(test)]
    Flush(mpsc::Sender<()>, bool),
}

/// 消せずに残った分（前の世代の残り・消せなかったファイル）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Left {
    /// 消せなかったファイルの大きさ（[`PAGE`] 単位に切り上げた合計）
    bytes: u64,
    /// 消せなかったファイルの数
    files: u64,
    /// 消せなかったディレクトリがある（数えない。消し直す）
    dirs: bool,
}

impl Left {
    fn is_empty(&self) -> bool {
        self.bytes == 0 && self.files == 0 && !self.dirs
    }

    fn add(&mut self, o: Left) {
        self.bytes += o.bytes;
        self.files += o.files;
        self.dirs |= o.dirs;
    }
}

/// プロキシのキャッシュのディスクの層（1 つのディレクトリに 1 つ）。
///
/// 起動の準備（[`DiskTier::prepare`]）で作り、プロセスの終わりまで動かない場所（`&'static`）に置いてから層のスレッドを
/// 起こす（[`DiskTier::spawn`]）。予約の数と状態は原子の値で、錠は取らない（同じキーの書き込みの表を触るのは、外れの
/// 経路で本文が閾値を越えたときだけ）
pub(crate) struct DiskTier {
    /// 設定に書いたディレクトリ（ログ・メッセージ）
    path: Box<Path>,
    /// 層のルートの fd（当たりが開くときに使う）。持ち主は層のスレッドで、スレッドが終わるときに -1 にしてから閉じる
    /// （閉じた後に同じ番号が使い回されても、開いたファイルの同一性の検査が通らない）
    root: AtomicI32,
    /// この起動の世代のディレクトリの名前
    gen: [u8; GEN_LEN],
    /// 予約の合計の上限（`max_disk_size`。第 4 段でリロードが変え得る）
    max_bytes: AtomicU64,
    /// これより大きい本文をディスクへ置く（`memory_threshold`）
    threshold: AtomicU64,
    /// 層のスレッドへ渡して書いていないバイトの上限
    queue_max: u64,
    /// 書き込みの誤りの後、ディスクを使わない時間
    backoff: Duration,
    /// 消せなかったものを消し直す間隔
    retry: Duration,
    /// 予約した大きさ（書いている途中の予約 + 消し終えていないファイルの大きさ + 消せない前の世代の残り）
    used_bytes: AtomicU64,
    /// 予約したファイルの数（同じ数え方）
    used_files: AtomicU64,
    /// 層のスレッドへ渡して書き終えていないバイト
    queued_bytes: AtomicU64,
    /// 前回の掃除から、上限で断った予約のうち最大のもの（第 2 段の掃除が、これが入るところまで減らす）
    need: AtomicU64,
    /// `STARTING`・`READY`・`BACKING_OFF`・`STOPPING`
    state: AtomicU8,
    /// `BACKING_OFF` が終わる時刻（`born` からのミリ秒）
    backoff_until_ms: AtomicU64,
    /// 層を作った時刻（`backoff_until_ms` の起点）
    born: Instant,
    /// ファイルの名前の数え上げ
    next: AtomicU64,
    /// 書いている途中のキー（のハッシュ）。同じキーの外れが重なっても 1 つだけ書く（ハッシュの衝突は 1 つの保存を
    /// ディスクに置かないだけ）
    writing: DashMap<u64, ()>,
    /// 層のスレッドへの列
    tx: mpsc::Sender<Job>,
    /// 起こす前の列の受け手と、準備で開いた fd（[`DiskTier::spawn`] が層のスレッドへ渡す）
    start: Mutex<Option<(mpsc::Receiver<Job>, sys::Owned)>>,
    /// 層のスレッド
    thread: Mutex<Option<JoinHandle<()>>>,
    /// 層のスレッドが終わった（fd を閉じた）
    exited: AtomicBool,
    /// 操作ごとの誤りの数（[`Op`]）
    errors: [AtomicU64; Op::COUNT],
    /// 理由ごとのディスクに置かなかった数（[`Skip`]）
    skipped: [AtomicU64; Skip::COUNT],
    /// 消せずに数えている前の世代の残りの大きさ
    orphan_bytes: AtomicU64,
    /// 試験用: 次の操作を 1 回だけ失敗させる（`INJECT_*` のビット）
    #[cfg(test)]
    inject: AtomicU8,
}

impl DiskTier {
    /// 起動の準備（特権のあるうち、サンドボックスの前）。ディレクトリを確かめて開き（無ければ最後の段だけ 0700 で作る）、
    /// 錠を取る。
    ///
    /// `run_as` は降格先の（uid, gid）。降格しないなら `None`（今の実効の uid で確かめる）。作ったディレクトリと錠の
    /// ファイルは降格先へ渡す（既にあったものの持ち主は変えない）。使えないディレクトリは誤り（メッセージは
    /// `[route.cache] disk_path "…": …`）
    pub(crate) fn prepare(
        path: &Path,
        run_as: Option<(u32, u32)>,
        limits: TierLimits,
    ) -> Result<Self, String> {
        // 末尾の `/`・途中の `.` を除く（末尾の `/` は最後の段のシンボリックリンクを辿らせる）
        let norm: PathBuf = path.components().collect();
        let owned = sys::prepare(&norm, run_as)?;
        let root = owned.root_fd();
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            path: norm.into(),
            root: AtomicI32::new(root),
            gen: new_gen(),
            max_bytes: AtomicU64::new(limits.max_bytes),
            threshold: AtomicU64::new(limits.threshold),
            queue_max: limits.queue_max,
            backoff: limits.backoff,
            retry: limits.retry,
            used_bytes: AtomicU64::new(0),
            used_files: AtomicU64::new(0),
            queued_bytes: AtomicU64::new(0),
            need: AtomicU64::new(0),
            state: AtomicU8::new(STARTING),
            backoff_until_ms: AtomicU64::new(0),
            born: Instant::now(),
            next: AtomicU64::new(0),
            writing: DashMap::new(),
            tx,
            start: Mutex::new(Some((rx, owned))),
            thread: Mutex::new(None),
            exited: AtomicBool::new(false),
            errors: Default::default(),
            skipped: Default::default(),
            orphan_bytes: AtomicU64::new(0),
            #[cfg(test)]
            inject: AtomicU8::new(0),
        })
    }

    /// 層のスレッドを起こす（Landlock・seccomp を掛けた後、FreeBSD の capability mode の前。スレッドはそれを受け継ぐ）。
    /// 最初の仕事は前の世代を消すことで、消し終えるまで層は使えない（保存はメモリへ）
    pub(crate) fn spawn(&'static self, n: usize) -> io::Result<()> {
        let Some((rx, owned)) = self
            .start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return Ok(());
        };
        let _ = self.tx.send(Job::DeleteOld);
        let spawned = std::thread::Builder::new()
            .name(format!("veil-cache-disk-{n}"))
            .spawn(move || run(self, rx, owned));
        let handle = match spawned {
            Ok(h) => h,
            Err(e) => {
                // 渡すはずだった fd は閉包と一緒に閉じた。層は終わったものとして扱う（`stop` は待たずに戻る）
                self.root.store(-1, Ordering::Release);
                self.state.store(STOPPING, Ordering::Release);
                self.exited.store(true, Ordering::Release);
                return Err(e);
            }
        };
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        Ok(())
    }

    /// 止める（ワーカーが抜けた後）。層のスレッドは書きかけを消し、`deadline` までにこの世代のファイルを消して抜ける
    /// （残りは次の起動が消す）。期限を少し過ぎても抜けなければ待たずに偽
    pub(crate) fn stop(&self, deadline: Instant) -> bool {
        self.state.store(STOPPING, Ordering::Release);
        // 起こしていない層: 準備で開いた fd を閉じて終わる
        let unstarted = self
            .start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(start) = unstarted {
            self.root.store(-1, Ordering::Release);
            drop(start);
            self.exited.store(true, Ordering::Release);
            return true;
        }
        if !self.exited.load(Ordering::Acquire) {
            let _ = self.tx.send(Job::Stop { deadline });
        }
        while !self.exited.load(Ordering::Acquire) {
            if Instant::now() >= deadline + STOP_GRACE {
                return false;
            }
            crate::server::cap_safe_sleep(Duration::from_millis(2));
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        true
    }

    /// 閾値を越えた本文をディスクへ書き始める（外れの経路。ディスクを待たない）。`len` は分かっていれば本文の長さ、
    /// `key_hash` は同じキーの書き込みを 1 つにするためのキーのハッシュ。置かないなら理由（数える）
    pub(crate) fn begin(&'static self, len: Option<u64>, key_hash: u64) -> Result<DiskWrite, Skip> {
        let r = self.try_begin(len, key_hash);
        if let Err(s) = r {
            self.skipped[s as usize].fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    fn try_begin(&'static self, len: Option<u64>, key_hash: u64) -> Result<DiskWrite, Skip> {
        self.usable()?;
        let max = self.max_bytes.load(Ordering::Relaxed);
        if len.is_some_and(|n| n > max / 8) {
            return Err(Skip::TooLarge);
        }
        match self.writing.entry(key_hash) {
            Entry::Occupied(_) => return Err(Skip::InFlight),
            Entry::Vacant(v) => {
                v.insert(());
            }
        }
        if !reserve(&self.used_files, 1, max / PAGE) {
            self.writing.remove(&key_hash);
            self.need.fetch_max(PAGE, Ordering::Relaxed);
            return Err(Skip::Reserve);
        }
        let reserved = len.map_or(0, |n| round_up(n, PAGE));
        if !reserve(&self.used_bytes, reserved, max) {
            // 先に取ったファイルの予約を戻す
            self.used_files.fetch_sub(1, Ordering::Relaxed);
            self.writing.remove(&key_hash);
            self.need.fetch_max(reserved, Ordering::Relaxed);
            return Err(Skip::Reserve);
        }
        let w = DiskWrite {
            tier: self,
            id: self.next.fetch_add(1, Ordering::Relaxed),
            key_hash,
            reserved,
            sent: 0,
            len,
            broken: None,
            open: true,
        };
        if self.tx.send(Job::Create { id: w.id }).is_err() {
            // 層のスレッドが終わっている（`w` の drop がここで予約を返す）
            return Err(Skip::NotReady);
        }
        Ok(w)
    }

    /// 新しい保存にディスクを使えるか（`BACKING_OFF` は期限を過ぎたら戻す）
    fn usable(&self) -> Result<(), Skip> {
        match self.state.load(Ordering::Acquire) {
            READY => Ok(()),
            BACKING_OFF => {
                if self.now_ms() < self.backoff_until_ms.load(Ordering::Relaxed) {
                    return Err(Skip::Backoff);
                }
                let _ = self.state.compare_exchange(
                    BACKING_OFF,
                    READY,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                Ok(())
            }
            _ => Err(Skip::NotReady),
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.born.elapsed().as_millis() as u64
    }

    /// 索引から外したエントリをまとめて層のスレッドで落とす（PURGE・掃除。層が止まっていれば呼んだスレッドで落とす）
    pub(crate) fn release_entries(&self, entries: Vec<Arc<CacheEntry>>) {
        if entries.is_empty() {
            return;
        }
        let _ = self.tx.send(Job::Drop(entries));
    }

    /// 書き込みの誤りの後、新しい保存がディスクを使わない間にする（層のスレッド）。入ったら真
    fn enter_backoff(&self) -> bool {
        self.backoff_until_ms.store(
            self.now_ms() + self.backoff.as_millis() as u64,
            Ordering::Relaxed,
        );
        self.state
            .compare_exchange(READY, BACKING_OFF, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// 予約を返す（層のスレッドと、層が止まった後の [`DiskWrite`]）
    #[inline]
    fn release(&self, bytes: u64, files: u64) {
        self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
        self.used_files.fetch_sub(files, Ordering::Relaxed);
    }

    /// 設定に書いたディレクトリ（末尾の `/` と途中の `.` を除いたもの）
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// この起動の世代のディレクトリの名前
    pub(crate) fn generation(&self) -> &str {
        std::str::from_utf8(&self.gen).unwrap_or_default()
    }

    /// 新しい保存にディスクを使える（前の世代を消し終え、書き込みの誤りの後の間でも止めている最中でもない）
    pub(crate) fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == READY
    }

    /// これより大きい本文をディスクへ置く
    pub(crate) fn threshold(&self) -> u64 {
        self.threshold.load(Ordering::Relaxed)
    }

    /// 予約の合計の上限
    pub(crate) fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// 予約した大きさ（バイト）
    pub(crate) fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// 予約したファイルの数
    pub(crate) fn used_files(&self) -> u64 {
        self.used_files.load(Ordering::Relaxed)
    }

    /// 層のスレッドへ渡して書き終えていないバイト
    pub(crate) fn queued_bytes(&self) -> u64 {
        self.queued_bytes.load(Ordering::Relaxed)
    }

    /// 消せずに数えている前の世代の残りの大きさ
    pub(crate) fn orphan_bytes(&self) -> u64 {
        self.orphan_bytes.load(Ordering::Relaxed)
    }

    /// 上限で断った予約のうち最大のもの（取り出すと 0 に戻す）
    pub(crate) fn take_need(&self) -> u64 {
        self.need.swap(0, Ordering::Relaxed)
    }

    /// 理由ごとのディスクに置かなかった数
    pub(crate) fn skipped(&self, s: Skip) -> u64 {
        self.skipped[s as usize].load(Ordering::Relaxed)
    }

    /// 操作ごとの誤りの数
    pub(crate) fn errors(&self, op: Op) -> u64 {
        self.errors[op as usize].load(Ordering::Relaxed)
    }

    /// 試験用: 層のスレッドの次の操作（`INJECT_*`）を 1 回だけ失敗させる
    #[cfg(test)]
    pub(crate) fn inject(&self, bits: u8) {
        self.inject.fetch_or(bits, Ordering::Relaxed);
    }

    /// 試験用: ここまでに渡した仕事を層のスレッドが終えるまで待つ（`retry` なら消し直しも今行う）
    #[cfg(test)]
    pub(crate) fn flush(&self, retry: bool) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Job::Flush(tx, retry)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(30));
        }
    }

    /// 試験用: 仕事が生んだ仕事（層のスレッドで落ちた [`DiskBody`] の `Unlink`）まで終えるまで待つ（消し直しはしない）
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.flush(false);
        self.flush(false);
    }
}

/// 試験の失敗の注入（`bit` が立っていれば下ろして誤り）
#[cfg(test)]
fn injected(t: &DiskTier, bit: u8) -> io::Result<()> {
    if t.inject.fetch_and(!bit, Ordering::Relaxed) & bit != 0 {
        return Err(io::Error::other("injected failure"));
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
fn injected(_t: &DiskTier, _bit: u8) -> io::Result<()> {
    Ok(())
}

/// 書いている途中の本文（外れの経路の取り込みが持つ）。落とすと書くのをやめる（層のスレッドが書きかけを消して予約を返す）
pub(crate) struct DiskWrite {
    tier: &'static DiskTier,
    id: u64,
    key_hash: u64,
    /// 予約した大きさ（[`PAGE`] の倍数。渡した分を切り上げたもの以上）
    reserved: u64,
    /// 層のスレッドへ渡したバイト
    sent: u64,
    /// 分かっていれば本文の長さ（`Content-Length`）。渡した分がこれと違えば公開しない
    len: Option<u64>,
    /// 置けなくなった理由（続きが抜けた本文を公開しない。以後の `append` は同じ理由を返し、`commit` は公開しない）
    broken: Option<Skip>,
    /// まだ公開もやめもしていない
    open: bool,
}

impl DiskWrite {
    /// 続きの本文を層のスレッドへ渡す（ディスクを待たない）。置けなくなったら理由（呼び出し側は落としてやめる）
    pub(crate) fn append(&mut self, data: Bytes) -> Result<(), Skip> {
        if let Some(s) = self.broken {
            return Err(s);
        }
        let r = self.try_append(data);
        if let Err(s) = r {
            self.broken = Some(s);
            self.tier.skipped[s as usize].fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    fn try_append(&mut self, data: Bytes) -> Result<(), Skip> {
        let n = data.len() as u64;
        if n == 0 {
            return Ok(());
        }
        let t = self.tier;
        let sent = self.sent + n;
        let max = t.max_bytes.load(Ordering::Relaxed);
        if sent > max / 8 || self.len.is_some_and(|l| sent > l) {
            return Err(Skip::TooLarge);
        }
        let need = round_up(sent, PAGE);
        if need > self.reserved {
            // 長さが分からない本文: 1 MiB ずつ（1 エントリの上限まで）予約する
            let target = round_up(need, STEP).min(round_up(max / 8, PAGE)).max(need);
            if !reserve(&t.used_bytes, target - self.reserved, max) {
                t.need.fetch_max(target, Ordering::Relaxed);
                return Err(Skip::Reserve);
            }
            self.reserved = target;
        }
        if !reserve(&t.queued_bytes, n, t.queue_max) {
            return Err(Skip::Busy);
        }
        if t.tx.send(Job::Append { id: self.id, data }).is_err() {
            t.queued_bytes.fetch_sub(n, Ordering::Relaxed);
            return Err(Skip::NotReady);
        }
        self.sent = sent;
        Ok(())
    }

    /// 層のスレッドへ渡したバイト
    pub(crate) fn sent(&self) -> u64 {
        self.sent
    }

    /// 書いているファイルの数え上げの番号（試験が名前を調べる）
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// 書き終えた（ワーカーは待たない）。層のスレッドが書き終えたのを確かめて名前を変え、[`DiskBody`] を `publish` へ
    /// 渡す（層のスレッドで呼ぶ）。確かめられなければファイルを消して予約を返し、`publish(None)`
    /// （層を止めている最中に列に残った分は、呼ばずに落とす。`publish` が持つものはそのとき落ちる）
    pub(crate) fn commit(mut self, publish: impl FnOnce(Option<DiskBody>) + Send + 'static) {
        self.open = false;
        let job = Job::Commit {
            id: self.id,
            reserved: self.reserved,
            // 途中の抜けた本文は、長さの分からないときも公開しない（長さ 0 は公開しない）
            len: match self.broken {
                Some(_) => 0,
                None => self.len.unwrap_or(self.sent),
            },
            key_hash: self.key_hash,
            publish: Box::new(publish),
        };
        if let Err(mpsc::SendError(Job::Commit { publish, .. })) = self.tier.tx.send(job) {
            // 層のスレッドが終わっている（書きかけは次の起動が消す）
            self.release_here();
            publish(None);
        }
    }

    /// 層が止まった後: 予約をここで返す
    fn release_here(&self) {
        self.tier.release(self.reserved, 1);
        self.tier.writing.remove(&self.key_hash);
    }
}

impl Drop for DiskWrite {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let job = Job::Abort {
            id: self.id,
            reserved: self.reserved,
            key_hash: self.key_hash,
        };
        if self.tier.tx.send(job).is_err() {
            self.release_here();
        }
    }
}

/// ディスクに置いた本文（`CacheStorage::Disk`。公開した後は変わらない）。最後の参照が落ちるとファイルを消す（消すのは
/// 層のスレッドで、消し終えてから予約を返す。当たりが持っている間は消えない）
///
/// `pub` なのは、公開の列挙 `CacheStorage` の中身だから（`private_interfaces`）。モジュール `disk` は非公開で、再公開も
/// しないので、クレートの外からは名前で届かない
pub struct DiskBody {
    /// 層（プロセスの終わりまで動かない場所にある。当たりは参照を数えずに使う）
    tier: &'static DiskTier,
    /// 層のルートからの名前（`live-<16>/ab/<16>` + NUL。当たりごとに作らない）
    name: [u8; NAME_LEN],
    /// 本文のバイト数（返す `Content-Length`）
    len: u64,
    /// 予約している大きさ（`len` を [`PAGE`] に切り上げたもの）
    charge: u64,
    /// 公開したときのファイルの装置と inode（開くたびに比べる）
    dev: u64,
    ino: u64,
}

impl DiskBody {
    /// 本文のバイト数
    #[inline]
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// 予約している大きさ
    #[inline]
    pub(crate) fn charge(&self) -> u64 {
        self.charge
    }

    /// 層のルートからの名前
    pub(crate) fn name(&self) -> &str {
        std::str::from_utf8(&self.name[..NAME_LEN - 1]).unwrap_or_default()
    }

    /// 読むために開く（層のルートの fd の下だけ・シンボリックリンクを辿らない）。開いたファイルの（装置, inode, 大きさ）が
    /// 公開したときと違えば誤り（切り詰められた・差し替えられた・ほかの者が置いたファイル）。ブロックし得るので、
    /// ワーカーからは `offload` の中で呼ぶ
    pub(crate) fn open(&self) -> io::Result<std::fs::File> {
        let f = sys::open_body(self.tier.root.load(Ordering::Acquire), as_cstr(&self.name))?;
        if sys::file_identity(&f)? != (self.dev, self.ino, self.len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the cached file changed on disk",
            ));
        }
        Ok(f)
    }

    /// 全部読む（試験が中身を比べる。第 2 段の当たりは少しずつ読む）。長さが違えば誤り
    pub(crate) fn read_all(&self) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let f = self.open()?;
        let mut v = Vec::with_capacity(self.len as usize);
        f.take(self.len + 1).read_to_end(&mut v)?;
        if v.len() as u64 != self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the cached file has a different length",
            ));
        }
        Ok(v)
    }
}

impl std::fmt::Debug for DiskBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskBody")
            .field("name", &self.name())
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for DiskBody {
    fn drop(&mut self) {
        // 列へ渡すだけ（ブロックしない）。層のスレッドで落ちたときも列へ渡し、同じスレッドが次に消す。層が止まって
        // いれば消さない（次の起動が消す）
        let _ = self.tier.tx.send(Job::Unlink {
            name: self.name,
            charge: self.charge,
        });
    }
}

/// 層のスレッドが持つ書きかけ
struct Temp {
    file: Option<sys::TempFile>,
    /// このスレッドが作った名前がある（作れなかった・もう消した名前は消さない）
    created: bool,
    /// 書いたバイト（書けなかった分も足す。途中まで書いて失敗した分もファイルにあり得るので、消せなかったときに
    /// 数えておく大きさが実際より小さくならない）
    written: u64,
    failed: bool,
}

/// 層のスレッドの状態
struct Worker {
    tier: &'static DiskTier,
    fs: sys::ThreadFs,
    temps: HashMap<u64, Temp>,
    /// 消せなかった公開のファイル・書きかけ（ルートからの名前と、まだ数えている大きさ）
    unlinks: Vec<(CString, u64)>,
    /// 消せなかった前の世代の残り（ルートの中の名前と、数えている分）
    orphans: Vec<(CString, Left)>,
    /// 前の世代を調べられなかった（調べて消し終えるまで層は `STARTING` のまま）
    old_pending: bool,
    next_retry: Instant,
}

impl Drop for Worker {
    /// 層のスレッドが終わる（panic でも）: 新しい保存を断り、当たりがルートの fd を使わないようにしてから、fd を閉じる
    /// （`fs` はこの後に落ちる）
    fn drop(&mut self) {
        self.tier.state.store(STOPPING, Ordering::Release);
        self.tier.root.store(-1, Ordering::Release);
    }
}

/// 層のスレッドの最後に「終わった」を立てる（panic でも。[`DiskTier::stop`] が期限まで待たない）
struct Exited(&'static DiskTier);

impl Drop for Exited {
    fn drop(&mut self) {
        self.0.exited.store(true, Ordering::Release);
    }
}

/// 層のスレッドの本体
fn run(tier: &'static DiskTier, rx: mpsc::Receiver<Job>, owned: sys::Owned) {
    // 先に作ったものほど後に落ちる（panic のときも、列と fd の後に立つ）
    let _exited = Exited(tier);
    let rx = rx;
    let fs = match sys::ThreadFs::start(owned, &tier.gen) {
        Ok(fs) => fs,
        Err(e) => {
            tier.errors[Op::Write as usize].fetch_add(1, Ordering::Relaxed);
            ftlog::warn!(
                "cache disk {}: cannot create the directories of this start ({}); responses stay in memory",
                tier.path.display(),
                e
            );
            // 層は使えないまま（`STARTING`）。止めるのを待つ
            for job in rx.iter() {
                match job {
                    Job::Stop { .. } => break,
                    #[cfg(test)]
                    Job::Flush(done, _) => {
                        let _ = done.send(());
                    }
                    _ => {}
                }
            }
            tier.root.store(-1, Ordering::Release);
            return;
        }
    };
    let mut w = Worker {
        tier,
        fs,
        temps: HashMap::new(),
        unlinks: Vec::new(),
        orphans: Vec::new(),
        old_pending: false,
        next_retry: Instant::now(),
    };
    loop {
        let job = if !w.pending() {
            match rx.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(w.next_retry.saturating_duration_since(Instant::now())) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    w.retry(false);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        if let Job::Stop { deadline } = job {
            w.stop(deadline);
            break;
        }
        w.handle(job);
        w.retry(false);
    }
    // 残った仕事を落とし、以後の仕事を断ってから fd を閉じる
    drop(rx);
    drop(w);
}

impl Worker {
    /// 誤りを数える。書き込み・名前の変更の誤りの後は、新しい保存にしばらくディスクを使わない
    fn fail(&self, op: Op, e: &io::Error) {
        let t = self.tier;
        t.errors[op as usize].fetch_add(1, Ordering::Relaxed);
        if matches!(op, Op::Write | Op::Rename) && t.enter_backoff() {
            ftlog::warn!(
                "cache disk {}: {} failed ({}); new responses are not stored on disk for {} s",
                t.path.display(),
                op.label(),
                e,
                t.backoff.as_secs()
            );
        }
    }

    /// 仕事を 1 つ行う
    fn handle(&mut self, job: Job) {
        let t = self.tier;
        match job {
            Job::Create { id } => {
                let r = injected(t, INJECT_CREATE).and_then(|()| self.fs.create_temp(id));
                let temp = match r {
                    Ok(file) => Temp {
                        file: Some(file),
                        created: true,
                        written: 0,
                        failed: false,
                    },
                    Err(e) => {
                        self.fail(Op::Write, &e);
                        Temp {
                            file: None,
                            created: false,
                            written: 0,
                            failed: true,
                        }
                    }
                };
                self.temps.insert(id, temp);
            }
            Job::Append { id, data } => {
                let n = data.len() as u64;
                let mut failed = None;
                if let Some(temp) = self.temps.get_mut(&id) {
                    if let (false, Some(file)) = (temp.failed, temp.file.as_ref()) {
                        let r = injected(t, INJECT_WRITE)
                            .and_then(|()| sys::write_at(file, &data, temp.written));
                        if r.is_ok() {
                            temp.written += n;
                        }
                        if let Err(e) = r {
                            temp.failed = true;
                            failed = Some(e);
                        }
                    }
                }
                if let Some(e) = failed {
                    self.fail(Op::Write, &e);
                    // 書けなかった書きかけは今消す（ディスクを早く空ける。予約は Commit・Abort が返す）
                    if let Some(temp) = self.temps.get_mut(&id) {
                        temp.file = None;
                        if self.fs.unlink_temp(id).is_ok() {
                            temp.created = false;
                        }
                    }
                }
                t.queued_bytes.fetch_sub(n, Ordering::Relaxed);
            }
            Job::Commit {
                id,
                reserved,
                len,
                key_hash,
                publish,
            } => {
                match self.temps.remove(&id) {
                    Some(temp) if !temp.failed && temp.written == len && len > 0 => {
                        self.publish(id, temp, len, reserved, publish)
                    }
                    Some(temp) => {
                        self.discard(id, temp, reserved);
                        publish(None);
                    }
                    None => {
                        t.release(reserved, 1);
                        publish(None);
                    }
                }
                // 受け取る先（第 2 段は索引）へ渡してから、同じキーの次の書き込みを許す
                t.writing.remove(&key_hash);
            }
            Job::Abort {
                id,
                reserved,
                key_hash,
            } => {
                match self.temps.remove(&id) {
                    Some(temp) => self.discard(id, temp, reserved),
                    None => t.release(reserved, 1),
                }
                t.writing.remove(&key_hash);
            }
            Job::Unlink { name, charge } => self.unlink(as_cstr(&name), charge),
            Job::Drop(entries) => drop(entries),
            Job::DeleteOld => self.delete_old(),
            Job::Stop { .. } => {}
            #[cfg(test)]
            Job::Flush(done, retry) => {
                if retry {
                    self.retry(true);
                }
                let _ = done.send(());
            }
        }
    }

    /// 書き終えたファイルを確かめて閉じ、名前を変えてから [`DiskBody`] にして `publish` へ渡す（だめなら消して予約を
    /// 返し、`publish(None)`）。受け取る先へ渡すのは名前を変えた後だけ
    fn publish(&mut self, id: u64, mut temp: Temp, len: u64, reserved: u64, publish: Publish) {
        let t = self.tier;
        let checked = temp.file.as_ref().map(sys::temp_identity);
        let (dev, ino) = match checked {
            Some(Ok((dev, ino, size))) if size == len => (dev, ino),
            Some(Ok(_)) => {
                self.fail(
                    Op::Write,
                    &io::Error::other("the written file has a different length"),
                );
                self.discard(id, temp, reserved);
                return publish(None);
            }
            Some(Err(e)) => {
                self.fail(Op::Write, &e);
                self.discard(id, temp, reserved);
                return publish(None);
            }
            None => {
                self.discard(id, temp, reserved);
                return publish(None);
            }
        };
        // 閉じてから名前を変える（書き込みの fd を残さない）
        temp.file = None;
        if let Err(e) = injected(t, INJECT_RENAME).and_then(|()| self.fs.publish(id)) {
            self.fail(Op::Rename, &e);
            self.discard(id, temp, reserved);
            return publish(None);
        }
        let charge = round_up(len, PAGE);
        debug_assert!(reserved >= charge);
        // 使わなかった予約を返す（ファイルの数はファイルを消すまで返さない）
        t.release(reserved.saturating_sub(charge), 0);
        publish(Some(DiskBody {
            tier: t,
            name: full_name(&t.gen, id),
            len,
            charge,
            dev,
            ino,
        }));
    }

    /// 公開しない書きかけを消して予約を返す。消せなければ書いた分だけ数えたまま消し直す
    fn discard(&mut self, id: u64, temp: Temp, reserved: u64) {
        let t = self.tier;
        drop(temp.file);
        if !temp.created {
            t.release(reserved, 1);
            return;
        }
        match self.fs.unlink_temp(id) {
            Ok(()) => t.release(reserved, 1),
            Err(e) if e.kind() == io::ErrorKind::NotFound => t.release(reserved, 1),
            Err(e) => {
                self.fail(Op::Unlink, &e);
                let kept = round_up(temp.written, PAGE).min(reserved);
                t.release(reserved - kept, 0);
                self.schedule_retry();
                self.unlinks.push((full_temp(&t.gen, id), kept));
            }
        }
    }

    /// 公開したファイルを消し、消せたら（無くなっていても）予約を返す。消せなければ数えたまま消し直す
    fn unlink(&mut self, name: &CStr, charge: u64) {
        match injected(self.tier, INJECT_UNLINK).and_then(|()| self.fs.unlink(name)) {
            Ok(()) => self.tier.release(charge, 1),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.tier.release(charge, 1),
            Err(e) => {
                self.fail(Op::Unlink, &e);
                self.schedule_retry();
                self.unlinks.push((name.to_owned(), charge));
            }
        }
    }

    /// 前の世代（とルートの中のほかの名前）を消し、消せない分を数えてから、層を使えるようにする。ルートを調べられなければ
    /// 使えるようにせずに、後でやり直す（数えていない前の世代の上に新しい保存を重ねると、実際の大きさが上限を超える）
    fn delete_old(&mut self) {
        let t = self.tier;
        let kept = match injected(t, INJECT_DELETE_OLD).and_then(|()| self.fs.delete_old(&t.gen)) {
            Ok(kept) => kept,
            Err(e) => {
                t.errors[Op::DeleteOld as usize].fetch_add(1, Ordering::Relaxed);
                if !self.old_pending {
                    ftlog::warn!(
                        "cache disk {}: cannot list the directory to delete the files of an earlier start ({}); responses stay in memory until it can be read",
                        t.path.display(),
                        e
                    );
                }
                self.schedule_retry();
                self.old_pending = true;
                return;
            }
        };
        self.old_pending = false;
        if !kept.is_empty() {
            ftlog::warn!(
                "cache disk {}: some files of an earlier start could not be deleted; they count against max_disk_size until they are",
                t.path.display()
            );
        }
        for (name, left) in kept {
            t.errors[Op::DeleteOld as usize].fetch_add(1, Ordering::Relaxed);
            self.recount_orphan(Left::default(), left);
            self.schedule_retry();
            self.orphans.push((name, left));
        }
        let _ = t
            .state
            .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// 数えている前の世代の残りを `before` から `left` へ変える（最初は `before` が 0。上限を超えて数え得る。消せるまで
    /// 新しい保存の予約が入らない）。差だけを足し引きする: 全部返してから数え直すと、その間に入った予約の分だけ上限を超える
    fn recount_orphan(&self, before: Left, left: Left) {
        fn adjust(total: &AtomicU64, from: u64, to: u64) {
            if to >= from {
                total.fetch_add(to - from, Ordering::Relaxed);
            } else {
                total.fetch_sub(from - to, Ordering::Relaxed);
            }
        }
        let t = self.tier;
        adjust(&t.used_bytes, before.bytes, left.bytes);
        adjust(&t.used_files, before.files, left.files);
        adjust(&t.orphan_bytes, before.bytes, left.bytes);
    }

    /// 消し直す・調べ直すものが残っている
    fn pending(&self) -> bool {
        self.old_pending || !self.unlinks.is_empty() || !self.orphans.is_empty()
    }

    /// 消し直す列が空のときに何かを入れる前に呼ぶ: 最初の消し直しを `retry` の間隔の後にする（呼ばないと、
    /// 仕事の後の `retry(false)` が、消せなかった直後にすぐ消し直す）
    fn schedule_retry(&mut self) {
        if !self.pending() {
            self.next_retry = Instant::now() + self.tier.retry;
        }
    }

    /// 消せなかったものを消し直す（`retry` の間隔ごと。`force` なら今）
    fn retry(&mut self, force: bool) {
        if !self.pending() {
            return;
        }
        let now = Instant::now();
        if !force && now < self.next_retry {
            return;
        }
        self.next_retry = now + self.tier.retry;
        for (name, charge) in std::mem::take(&mut self.unlinks) {
            self.unlink(&name, charge);
        }
        for (name, before) in std::mem::take(&mut self.orphans) {
            let left = self.fs.remove(&name, None);
            self.recount_orphan(before, left);
            if !left.is_empty() {
                self.schedule_retry();
                self.orphans.push((name, left));
            }
        }
        if self.old_pending {
            self.delete_old();
        }
    }

    /// 止まる: 書きかけを消し、期限までにこの世代のファイルを消す（残りは次の起動が消す）
    fn stop(&mut self, deadline: Instant) {
        self.tier.state.store(STOPPING, Ordering::Release);
        for (id, temp) in std::mem::take(&mut self.temps) {
            drop(temp.file);
            if temp.created {
                let _ = self.fs.unlink_temp(id);
            }
        }
        let gen = gen_cstr(&self.tier.gen);
        let _ = self.fs.remove(as_cstr(&gen), Some(deadline));
    }
}

// ============================================================================
// ファイルの操作（Linux。ほかの OS は第 3 段で足す）
// ============================================================================
mod sys {
    use super::{as_cstr, gen_cstr, rel_final, rel_temp, round_up, Left, GEN_LEN, PAGE};
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::path::Path;
    use std::time::Instant;

    /// ルートの下を消すときに降りる深さ（世代・シャード・ファイル）
    const DEPTH: u32 = 3;

    /// 準備で開いた fd（層のスレッドへ渡す）
    pub(super) struct Owned {
        root: OwnedFd,
        lock: OwnedFd,
    }

    impl Owned {
        pub(super) fn root_fd(&self) -> RawFd {
            self.root.as_raw_fd()
        }
    }

    /// 層のスレッドが持つ fd（ルート・錠・この起動の世代のディレクトリ。スレッドが終わるときに閉じる）
    pub(super) struct ThreadFs {
        root: OwnedFd,
        _lock: OwnedFd,
        gen: OwnedFd,
    }

    /// 書きかけのファイル
    pub(super) type TempFile = File;

    /// 準備の誤りのメッセージ
    fn msg(path: &Path, what: impl std::fmt::Display) -> String {
        format!("[route.cache] disk_path \"{}\": {what}", path.display())
    }

    /// `dirfd` の下の `name` をディレクトリとして開く（最後の段のシンボリックリンクは辿らない）
    fn open_dir(dirfd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: name は NUL 終端、dirfd は開いている fd か AT_FDCWD
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat が返した、ほかに持ち主の無い fd
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn mkdir_at(dirfd: RawFd, name: &CStr) -> io::Result<()> {
        // SAFETY: name は NUL 終端、dirfd は開いている fd
        if unsafe { libc::mkdirat(dirfd, name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 開いた fd の（種類と許可のビット, 持ち主の uid）
    fn mode_owner(fd: &OwnedFd) -> io::Result<(u32, u32)> {
        // SAFETY: 書き込み先の stat はゼロで初期化した値、fd は開いている fd
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((st.st_mode, st.st_uid))
    }

    /// 作ったディレクトリ・ファイルを降格先へ渡す（`acme::hand_over_created` と同じく fd で）
    fn hand_over(fd: &OwnedFd, run_as: Option<(u32, u32)>) -> io::Result<()> {
        let Some((uid, gid)) = run_as else {
            return Ok(());
        };
        // SAFETY: fd は開いている fd
        if unsafe { libc::fchown(fd.as_raw_fd(), uid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 親のディレクトリ（実体のパス）の全部の段が、root か実行の利用者の持ち物で、ほかの利用者が書けない（スティッキーの
    /// ディレクトリは除く）。ほかの利用者がディレクトリを入れ替えられないこと
    // 理由付き allow: 起動の準備だけ（層を作るとき。ワーカーの外）
    #[allow(clippy::disallowed_methods)]
    fn check_parents(path: &Path, uid: u32) -> Result<(), String> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("cannot read the working directory: {e}"))?
                .join(path)
        };
        let Some(parent) = abs.parent() else {
            return Ok(());
        };
        let parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("cannot resolve the parent \"{}\": {e}", parent.display()))?;
        for dir in parent.ancestors() {
            let m = std::fs::metadata(dir)
                .map_err(|e| format!("cannot inspect the parent \"{}\": {e}", dir.display()))?;
            let (owner, mode) = (m.uid(), m.mode());
            if owner != 0 && owner != uid {
                return Err(format!(
                    "the parent \"{}\" is owned by uid {owner}, who could replace the directory; use a parent owned by root or by uid {uid}",
                    dir.display()
                ));
            }
            if mode & 0o022 != 0 && mode & 0o1000 == 0 {
                return Err(format!(
                    "the parent \"{}\" is writable by other users",
                    dir.display()
                ));
            }
        }
        Ok(())
    }

    /// 開けなかったディレクトリの理由（`O_DIRECTORY|O_NOFOLLOW` はリンクに ELOOP か ENOTDIR を返す。どちらかは
    /// メッセージのためだけにリンクの属性で見分ける）
    fn open_error(path: &Path, e: &io::Error) -> String {
        if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
                return msg(
                    path,
                    "is a symbolic link; set disk_path to the directory itself",
                );
            }
            if e.raw_os_error() == Some(libc::ENOTDIR) {
                return msg(path, "is not a directory");
            }
        }
        msg(path, format!("cannot open the directory: {e}"))
    }

    pub(super) fn prepare(path: &Path, run_as: Option<(u32, u32)>) -> Result<Owned, String> {
        // SAFETY: 引数の無い読み取りだけの呼び出し
        let uid = run_as.map_or_else(|| unsafe { libc::geteuid() }, |(u, _)| u);
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| msg(path, "contains a NUL byte"))?;
        let mut created = false;
        let root = match open_dir(libc::AT_FDCWD, &c) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                // 作る前に親を確かめる。作るのは最後の段だけ（root で作った 0700 の親は降格した利用者が辿れない）
                check_parents(path, uid).map_err(|e| msg(path, e))?;
                // SAFETY: c は NUL 終端
                if unsafe { libc::mkdir(c.as_ptr(), 0o700) } == 0 {
                    created = true;
                } else {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EEXIST) {
                        return Err(msg(path, format!("cannot create the directory: {e}")));
                    }
                }
                open_dir(libc::AT_FDCWD, &c).map_err(|e| open_error(path, &e))?
            }
            Err(e) => return Err(open_error(path, &e)),
        };
        if created {
            hand_over(&root, run_as).map_err(|e| {
                msg(
                    path,
                    format!("cannot hand the created directory over to the user veil runs as: {e}"),
                )
            })?;
        }
        let (mode, owner) =
            mode_owner(&root).map_err(|e| msg(path, format!("cannot inspect: {e}")))?;
        if mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(msg(path, "is not a directory"));
        }
        if owner != uid {
            return Err(msg(
                path,
                format!(
                    "the directory is owned by uid {owner} but veil runs as uid {uid}; change its owner or remove it so that veil creates it"
                ),
            ));
        }
        if mode & 0o077 != 0 {
            return Err(msg(
                path,
                format!(
                    "mode {:04o} lets other users read cached responses; use 0700",
                    mode & 0o7777
                ),
            ));
        }
        if !created {
            check_parents(path, uid).map_err(|e| msg(path, e))?;
        }
        let lock = open_lock(&root, run_as).map_err(|e| msg(path, e))?;
        // SAFETY: lock は開いている fd
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            let at = path.join(".lock");
            if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(msg(
                    path,
                    format!(
                        "already in use by another veil process (lock on \"{}\")",
                        at.display()
                    ),
                ));
            }
            return Err(msg(path, format!("cannot lock \"{}\": {e}", at.display())));
        }
        Ok(Owned { root, lock })
    }

    /// 錠のファイル（`.lock`、0600）を開く（無ければ作って降格先へ渡す）
    fn open_lock(root: &OwnedFd, run_as: Option<(u32, u32)>) -> Result<OwnedFd, String> {
        let name = as_cstr(b".lock\0");
        let base = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: name は NUL 終端、root は開いている fd
        let fd = unsafe {
            libc::openat(
                root.as_raw_fd(),
                name.as_ptr(),
                base | libc::O_CREAT | libc::O_EXCL,
                0o600 as libc::c_uint,
            )
        };
        let (fd, created) = if fd >= 0 {
            (fd, true)
        } else {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(format!("cannot create the lock file: {e}"));
            }
            // SAFETY: 同上
            let fd = unsafe { libc::openat(root.as_raw_fd(), name.as_ptr(), base) };
            if fd < 0 {
                return Err(format!(
                    "cannot open the lock file: {}",
                    io::Error::last_os_error()
                ));
            }
            (fd, false)
        };
        // SAFETY: openat が返した、ほかに持ち主の無い fd
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if created {
            hand_over(&fd, run_as).map_err(|e| {
                format!("cannot hand the lock file over to the user veil runs as: {e}")
            })?;
        }
        let (mode, _) =
            mode_owner(&fd).map_err(|e| format!("cannot inspect the lock file: {e}"))?;
        if mode & libc::S_IFMT != libc::S_IFREG {
            return Err("the lock file is not a regular file".into());
        }
        Ok(fd)
    }

    /// `<linux/openat2.h>` の `struct open_how`
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    /// 本文のファイルを層のルートの下で開く（`RESOLVE_BENEATH`・シンボリックリンクを辿らない・別の装置へ出ない）
    pub(super) fn open_body(root: RawFd, name: &CStr) -> io::Result<File> {
        if root < 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the disk cache is stopped",
            ));
        }
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV,
        };
        // SAFETY: root は層のルートの fd、name は NUL 終端、how はこの呼び出しの間だけ使うスタックの値
        let ret = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root,
                name.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        let fd = if ret >= 0 {
            ret as RawFd
        } else {
            let e = io::Error::last_os_error();
            if !matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EPERM)) {
                return Err(e);
            }
            // openat2 の無い核（5.6 より前）: 途中の段はこの層が 0700 のディレクトリの中に作ったもの（ほかの利用者は
            // 名前を作れない）。最後の段だけリンクを辿らない
            // SAFETY: 同上
            let fd = unsafe {
                libc::openat(
                    root,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            fd
        };
        // SAFETY: openat2・openat が返した、ほかに持ち主の無い fd
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// 開いたファイルの（装置, inode, 大きさ）
    pub(super) fn file_identity(f: &File) -> io::Result<(u64, u64, u64)> {
        let m = f.metadata()?;
        Ok((m.dev(), m.ino(), m.len()))
    }

    /// 書きかけの（装置, inode, 大きさ）
    pub(super) fn temp_identity(f: &TempFile) -> io::Result<(u64, u64, u64)> {
        file_identity(f)
    }

    /// 書きかけの `off` から全部書く
    pub(super) fn write_at(f: &TempFile, data: &[u8], off: u64) -> io::Result<()> {
        f.write_all_at(data, off)
    }

    /// ディレクトリの中の名前（`.`・`..` を除く）。fd を複製して読む（元の fd は閉じない）
    fn list_dir(fd: &OwnedFd) -> io::Result<Vec<CString>> {
        // SAFETY: fd は開いているディレクトリの fd
        let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: dup は複製した fd（成功すれば DIR が持ち主になり closedir が閉じる）
        let dir = unsafe { libc::fdopendir(dup) };
        if dir.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: fdopendir が持ち主にならなかった dup
            unsafe { libc::close(dup) };
            return Err(e);
        }
        // 複製は元の fd と読む位置を分け合うので先頭へ戻す
        // SAFETY: dir は fdopendir が返した DIR
        unsafe { libc::rewinddir(dir) };
        let mut out = Vec::new();
        let mut failed = None;
        loop {
            // 終わりと誤りはどちらも NULL で返り、errno だけで見分けられる（途中の誤りを終わりと読むと、残った名前を
            // 消さず、数えもしない）
            // SAFETY: このスレッドの errno を 0 にするだけ
            unsafe { *libc::__errno_location() = 0 };
            // SAFETY: dir は有効な DIR。返る dirent は次の readdir まで有効
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(0) {
                    failed = Some(e);
                }
                break;
            }
            // SAFETY: d_name は NUL 終端
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            out.push(name.to_owned());
        }
        // SAFETY: fdopendir が返した DIR（dup も閉じる）
        unsafe { libc::closedir(dir) };
        match failed {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// `dirfd` の中の `name` の大きさ（シンボリックリンクは辿らない。調べられなければ 0）
    fn size_at(dirfd: RawFd, name: &CStr) -> u64 {
        // SAFETY: 書き込み先の stat はゼロで初期化した値、name は NUL 終端
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return 0;
        }
        st.st_size.max(0) as u64
    }

    /// `dirfd` の中の `name` を消す。ディレクトリなら `depth` 段まで中を消してから消す（リンクは辿らない。期限を過ぎたら
    /// やめる）。消せなかった分
    fn remove_tree(dirfd: RawFd, name: &CStr, depth: u32, deadline: Option<Instant>) -> Left {
        // SAFETY: name は NUL 終端、dirfd は開いている fd
        if unsafe { libc::unlinkat(dirfd, name.as_ptr(), 0) } == 0 {
            return Left::default();
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => return Left::default(),
            Some(libc::EISDIR) if depth > 0 => {}
            Some(libc::EISDIR) => {
                return Left {
                    dirs: true,
                    ..Left::default()
                }
            }
            _ => {
                return Left {
                    bytes: round_up(size_at(dirfd, name), PAGE),
                    files: 1,
                    dirs: false,
                }
            }
        }
        let mut left = Left::default();
        match open_dir(dirfd, name).and_then(|d| list_dir(&d).map(|names| (d, names))) {
            Ok((sub, names)) => {
                for child in &names {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        left.dirs = true;
                        break;
                    }
                    left.add(remove_tree(sub.as_raw_fd(), child, depth - 1, deadline));
                }
            }
            Err(_) => left.dirs = true,
        }
        if left.is_empty() {
            // SAFETY: 同上
            if unsafe { libc::unlinkat(dirfd, name.as_ptr(), libc::AT_REMOVEDIR) } != 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT)
            {
                left.dirs = true;
            }
        }
        left
    }

    impl ThreadFs {
        /// この起動の世代のディレクトリと 256 のシャードを 0700 で作る（層のスレッド。実行の利用者として）
        pub(super) fn start(owned: Owned, gen: &[u8; GEN_LEN]) -> io::Result<ThreadFs> {
            let g = gen_cstr(gen);
            mkdir_at(owned.root.as_raw_fd(), as_cstr(&g))?;
            let gen_fd = open_dir(owned.root.as_raw_fd(), as_cstr(&g))?;
            for s in 0..=255u8 {
                let mut n = [0u8; 3];
                super::hex2(&mut n[..2], s);
                mkdir_at(gen_fd.as_raw_fd(), as_cstr(&n))?;
            }
            Ok(ThreadFs {
                root: owned.root,
                _lock: owned.lock,
                gen: gen_fd,
            })
        }

        /// 書きかけ（`ab/.w-<16>`）を 0600 で作る。既にある名前（リンクを含む）には書かない
        pub(super) fn create_temp(&self, id: u64) -> io::Result<TempFile> {
            let rel = rel_temp(id);
            // SAFETY: rel は NUL 終端、gen は開いている fd
            let fd = unsafe {
                libc::openat(
                    self.gen.as_raw_fd(),
                    as_cstr(&rel).as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat が返した、ほかに持ち主の無い fd
            Ok(unsafe { File::from_raw_fd(fd) })
        }

        /// 書きかけの名前を公開の名前へ変える（同じシャードの中）
        pub(super) fn publish(&self, id: u64) -> io::Result<()> {
            let (from, to) = (rel_temp(id), rel_final(id));
            let g = self.gen.as_raw_fd();
            // SAFETY: 名前は NUL 終端、g は開いている fd
            if unsafe { libc::renameat(g, as_cstr(&from).as_ptr(), g, as_cstr(&to).as_ptr()) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// 書きかけを消す
        pub(super) fn unlink_temp(&self, id: u64) -> io::Result<()> {
            let rel = rel_temp(id);
            // SAFETY: rel は NUL 終端、gen は開いている fd
            if unsafe { libc::unlinkat(self.gen.as_raw_fd(), as_cstr(&rel).as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// ルートからの名前のファイルを消す
        pub(super) fn unlink(&self, name: &CStr) -> io::Result<()> {
            // SAFETY: name は NUL 終端、root は開いている fd
            if unsafe { libc::unlinkat(self.root.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// ルートの中の、錠とこの起動の世代のほかの名前を全部消す（3 段まで。リンクは辿らない）。消せなかったもの
        /// （ルートを調べられなければ誤り）
        pub(super) fn delete_old(&self, gen: &[u8; GEN_LEN]) -> io::Result<Vec<(CString, Left)>> {
            let names = list_dir(&self.root)?;
            let mut out = Vec::new();
            for name in names {
                let b = name.to_bytes();
                if b == b".lock" || b == &gen[..] {
                    continue;
                }
                let left = remove_tree(self.root.as_raw_fd(), &name, DEPTH, None);
                if !left.is_empty() {
                    out.push((name, left));
                }
            }
            Ok(out)
        }

        /// ルートの中の `name` を（ディレクトリなら中も）消す。消せなかった分
        pub(super) fn remove(&self, name: &CStr, deadline: Option<Instant>) -> Left {
            remove_tree(self.root.as_raw_fd(), name, DEPTH, deadline)
        }
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
