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
//!   予約は比べて交換する（[`reserve`]）ので、数そのものが `max_disk_size` とファイルの数の上限をどの瞬間にも超えない。
//! - 起動は空から始める。層のスレッドが前の世代を消し、それからこの起動の世代を作り、どちらも終えてから層を使い始める
//!   （満杯のディスクでも、前の世代を消した空きで始められる）。どちらかが終わらなければ使わずにやり直す（残り物を
//!   数えないまま使うと、上限を超える）。
//! - 消すのは層が作る形の名前だけ（`live-<16 桁>` の世代・`ab` のシャード・`<16 桁>` と `.w-<16 桁>` の普通のファイル。同じ
//!   ファイルシステムの中）。ほかの名前が 1 つでもあるディレクトリは、何も消さず・作らずに準備で断る（書き間違えた
//!   `disk_path` の中身を消さない）。
//! - 信用するのは `disk_path` のディレクトリそのものだけ（リンクを辿らずに開いた fd の持ち主と許可のビットを確かめ、
//!   以後は全部その fd の下で操作する）。親に書けるほかの利用者は、別の名前へ移してキャッシュを使えなくはできるが、
//!   中身は読めず、差し替えられない。
//! - 当たりは層のルートの fd の下で開き、開くたびに（装置, inode, 大きさ）を公開したときの値と比べる（[`DiskBody::open`]）。
//!   切り詰められた・差し替えられた・ほかの者が置いたファイルは返さない。
//!
//! **第 1 段・第 1b 段（今）**: 層そのもの（準備の検査・錠・層のスレッド・予約・書き込みの仕事・[`DiskBody`]）。試験からしか届かない
//! ので、Linux の試験のビルドだけでコンパイルする（`cache/mod.rs`）。データプレーンのストアはまだ層を持たない
//! （`disk_path` は警告してメモリに置く。B-494）。第 2 段で Linux のデータプレーンへ配線し、第 3 段でほかの OS の
//! ファイルの操作（`sys`）を足す。

use super::entry::CacheEntry;
use bytes::Bytes;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::io;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU32;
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
/// 層のスレッドへ渡して終えていない書き込みの仕事の数の上限の既定（層ごと。小さい切れ端の多い本文でも、列そのものの
/// 大きさが決まる）
pub(crate) const QUEUE_JOBS: u64 = 16_384;
/// 書き込みの誤りの後、新しい保存がディスクを使わない時間の既定
pub(crate) const BACKOFF: Duration = Duration::from_secs(10);
/// 消せなかったファイルを消し直す・使い始めるまでの段（前の世代を消す・この世代を作る）をやり直す間隔の既定
const RETRY: Duration = Duration::from_secs(1);
/// 続けて失敗しても [`RETRY`] の間隔でやり直す回数（使い始めるまでの段・消し直し）。その後は [`RETRY_SLOWDOWN`] 倍の間隔に
/// する（諦めはしない: 運用者が場所を空ける・許可を直せば、起動し直さなくても使える）
const RETRY_TRIES: u32 = 60;
const RETRY_SLOWDOWN: u32 = 60;
/// 1 巡で消し直すファイルの数の既定（読み取り専用に変わったファイルシステムで何十万件が残っても、1 巡は短く終わる）
const RETRY_BATCH: usize = 1024;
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
const STOPPING: u8 = 2;

/// 試験の失敗の注入のビット（[`DiskTier::inject`]。試験の無いビルドでは見ない）
const INJECT_CREATE: u32 = 1;
const INJECT_WRITE: u32 = 2;
const INJECT_RENAME: u32 = 4;
const INJECT_UNLINK: u32 = 8;
const INJECT_DELETE_OLD: u32 = 16;
const INJECT_MAKE_GEN: u32 = 32;
/// 前の世代が残っている間は、この世代を作るのが `ENOSPC` で失敗する（満杯のディスク。1 回で下りない）
#[cfg(test)]
const INJECT_FULL: u32 = 64;
/// 次の仕事で層のスレッドが panic する
#[cfg(test)]
const INJECT_PANIC: u32 = 128;
/// 公開したファイルを消すのが `EROFS` で失敗する（読み取り専用に変わったファイルシステム。1 回で下りない）
#[cfg(test)]
const INJECT_READ_ONLY: u32 = 256;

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
    /// 層がまだ使えない（前の世代を消している・この世代を作れない）・止めている
    NotReady,
    /// 書き込みの誤りの後で、ディスクを使わない間
    Backoff,
    /// 層のスレッドへ渡して書いていない本文の大きさか、仕事の数が上限に達した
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
    /// 層のスレッドへ渡して書いていない本文が掴むメモリの上限
    pub(crate) queue_max: u64,
    /// 層のスレッドへ渡して終えていない書き込みの仕事の数の上限
    pub(crate) queue_jobs: u64,
    /// 書き込みの誤りの後、ディスクを使わない時間
    pub(crate) backoff: Duration,
    /// 消せなかったものを消し直す間隔
    pub(crate) retry: Duration,
    /// 1 巡で消し直すファイルの数
    pub(crate) retry_batch: usize,
}

impl TierLimits {
    /// 設定の値から（列・間隔は既定）
    pub(crate) fn new(max_bytes: u64, threshold: u64) -> Self {
        Self {
            max_bytes,
            threshold,
            queue_max: QUEUE_MAX,
            queue_jobs: QUEUE_JOBS,
            backoff: BACKOFF,
            retry: RETRY,
            retry_batch: RETRY_BATCH,
        }
    }
}

/// 書き終えたファイルを受け取る先（第 2 段はストアの索引へ入れる。試験は受け取って調べる）。層のスレッドで呼ぶ
pub(crate) type Publish = Box<dyn FnOnce(Option<DiskBody>) + Send>;

/// 層のスレッドへ渡す仕事。層のスレッドは届いた順に 1 つずつ行う（止めている間は、`Stop` のほかは行わずに落とす）。
///
/// 列に溜まる数: `Create`・`Append`・`Commit`・`Abort` は `queue_jobs` の中（終わりの 1 つは始めるときに一緒に取るので、
/// 断られない）。`Unlink` は公開したファイル 1 つに 1 つなので、ファイルの数の上限の中。`Drop` は掃除が 1 回に 1 つ
enum Job {
    /// 書きかけのファイルを作る
    Create { id: u64 },
    /// 書きかけのファイルの続きに書く（書いて `data` を離したら `cost` を `queued_bytes` から引く）
    Append { id: u64, data: Bytes, cost: u64 },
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
    /// 止まる。期限までにこの世代のファイルを消す
    Stop { deadline: Instant },
    /// 試験用: ここまでの仕事を終えたら知らせる（真なら消し直しも今行う）
    #[cfg(test)]
    Flush(mpsc::Sender<()>, bool),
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
    /// 層のスレッドへ渡して書いていない本文が掴むメモリの上限
    queue_max: u64,
    /// 層のスレッドへ渡して終えていない書き込みの仕事の数の上限
    queue_jobs: u64,
    /// 書き込みの誤りの後、ディスクを使わない時間
    backoff: Duration,
    /// 消せなかったものを消し直す・使い始めるまでの段をやり直す間隔
    retry: Duration,
    /// 1 巡で消し直すファイルの数
    retry_batch: usize,
    /// 予約した大きさ（書いている途中の予約 + 消し終えていないファイルの大きさ）
    used_bytes: AtomicU64,
    /// 予約したファイルの数（同じ数え方）
    used_files: AtomicU64,
    /// 層のスレッドへ渡して書き終えていない本文が掴むメモリ（切れ端は、呼び出し側が言う元の実体の大きさで数える）
    queued_bytes: AtomicU64,
    /// 層のスレッドへ渡して終えていない書き込みの仕事と、始めた書き込みの終わりの 1 つ
    queued_jobs: AtomicU64,
    /// 前回の掃除から、上限で断った予約のうち最大のもの（第 2 段の掃除が、これが入るところまで減らす）
    need: AtomicU64,
    /// `STARTING`・`READY`・`STOPPING`
    state: AtomicU8,
    /// 書き込みの誤りの後、新しい保存がディスクを使わない間の終わり（`born` からのミリ秒。状態と別に持ち、戻す操作を
    /// しない: 状態に混ぜると、期限を過ぎたのを見て戻すワーカーが、同時に起きた次の誤りの分まで消す）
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
    /// 試験用: 次の操作を 1 回だけ失敗させる（`INJECT_*` のビット）
    #[cfg(test)]
    inject: AtomicU32,
    /// 試験用: 層のスレッドが使い始めるまでの段・消し直しを 1 巡終えるたびに、次までの間隔を知らせる先
    #[cfg(test)]
    retried: Mutex<Option<mpsc::Sender<Duration>>>,
    /// 試験用: 記録に出した文（`disk_path` の後）
    #[cfg(test)]
    notices: Mutex<Vec<String>>,
}

impl DiskTier {
    /// 起動の準備（特権のあるうち、サンドボックスの前）。全部の層のディレクトリを確かめて開き（無ければ最後の段だけ
    /// 0700 で作る）、錠を取る。
    ///
    /// `run_as` は降格先の（uid, gid）。降格しないなら `None`（今の実効の uid で確かめる）。作ったディレクトリと錠の
    /// ファイルは降格先へ渡す（既にあったものの持ち主は変えない）。使えないディレクトリは誤り（メッセージは
    /// `[route.cache] disk_path "…": …`）。同じディレクトリを指す 2 つの書き方・ほかの層の中の層は、全部を開いてから
    /// 断るので、1 度に全部を渡す
    pub(crate) fn prepare_all(
        tiers: &[(PathBuf, TierLimits)],
        run_as: Option<(u32, u32)>,
    ) -> Result<Vec<Self>, String> {
        let mut paths = Vec::with_capacity(tiers.len());
        for (path, _) in tiers {
            // `..` の指す先は途中のリンクで変わる（書いた字面の親とは限らない）
            if path.components().any(|c| c == Component::ParentDir) {
                return Err(format!(
                    "[route.cache] disk_path \"{}\": contains \"..\"; write the path of the directory itself",
                    path.display()
                ));
            }
            // 末尾の `/`・途中の `.` を除く（末尾の `/` は最後の段のシンボリックリンクを辿らせる）
            paths.push(path.components().collect::<PathBuf>());
        }
        let owned = sys::prepare(&paths, run_as)?;
        Ok(paths
            .into_iter()
            .zip(owned)
            .zip(tiers)
            .map(|((path, owned), (_, limits))| Self::new(path, owned, *limits))
            .collect())
    }

    /// 1 つの層だけの [`DiskTier::prepare_all`]
    pub(crate) fn prepare(
        path: &Path,
        run_as: Option<(u32, u32)>,
        limits: TierLimits,
    ) -> Result<Self, String> {
        let mut v = Self::prepare_all(&[(path.to_path_buf(), limits)], run_as)?;
        v.pop()
            .ok_or_else(|| "[route.cache] disk_path: no directory was prepared".to_owned())
    }

    fn new(path: PathBuf, owned: sys::Owned, limits: TierLimits) -> Self {
        let root = owned.root_fd();
        let (tx, rx) = mpsc::channel();
        Self {
            path: path.into(),
            root: AtomicI32::new(root),
            gen: new_gen(),
            max_bytes: AtomicU64::new(limits.max_bytes),
            threshold: AtomicU64::new(limits.threshold),
            queue_max: limits.queue_max,
            queue_jobs: limits.queue_jobs,
            backoff: limits.backoff,
            retry: limits.retry,
            retry_batch: limits.retry_batch,
            used_bytes: AtomicU64::new(0),
            used_files: AtomicU64::new(0),
            queued_bytes: AtomicU64::new(0),
            queued_jobs: AtomicU64::new(0),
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
            #[cfg(test)]
            inject: AtomicU32::new(0),
            #[cfg(test)]
            retried: Mutex::new(None),
            #[cfg(test)]
            notices: Mutex::new(Vec::new()),
        }
    }

    /// 層のスレッドを起こす（Landlock・seccomp を掛けた後、FreeBSD の capability mode の前。スレッドはそれを受け継ぐ）。
    /// 層のスレッドは先に前の世代を消してこの世代を作り、終えるまで層は使えない（保存はメモリへ）
    pub(crate) fn spawn(&'static self, n: usize) -> io::Result<()> {
        let Some((rx, owned)) = self
            .start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return Ok(());
        };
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

    /// 止める（ワーカーが抜けた後）。層のスレッドは列に残った仕事をせずに落とし（書いてもこの後すぐ消す。止める時間が
    /// 列の長さで決まらない）、`deadline` までにこの世代のファイルを消して抜ける（残りは次の起動が消す）。期限を少し
    /// 過ぎても抜けなければ待たずに偽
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
        // この書き込みの始まりと終わり（終わりは断れないので、今取っておく）
        if !reserve(&self.queued_jobs, 2, self.queue_jobs) {
            return Err(Skip::Busy);
        }
        let reserved = len.map_or(0, |n| round_up(n, PAGE));
        if let Err(s) = self.reserve_entry(reserved, key_hash, max) {
            self.queued_jobs.fetch_sub(2, Ordering::Relaxed);
            return Err(s);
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
            // 層のスレッドが終わっている（残りの予約は `w` の drop が返す）
            self.queued_jobs.fetch_sub(1, Ordering::Relaxed);
            return Err(Skip::NotReady);
        }
        Ok(w)
    }

    /// 同じキーの印・ファイルの数・大きさを取る（どれかが取れなければ何も残さない）
    fn reserve_entry(&self, bytes: u64, key_hash: u64, max: u64) -> Result<(), Skip> {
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
        if !reserve(&self.used_bytes, bytes, max) {
            // 先に取ったファイルの予約を戻す
            self.used_files.fetch_sub(1, Ordering::Relaxed);
            self.writing.remove(&key_hash);
            self.need.fetch_max(bytes, Ordering::Relaxed);
            return Err(Skip::Reserve);
        }
        Ok(())
    }

    /// 新しい保存にディスクを使えるか
    fn usable(&self) -> Result<(), Skip> {
        if self.state.load(Ordering::Acquire) != READY {
            return Err(Skip::NotReady);
        }
        self.not_backing_off(self.now_ms())
    }

    /// `now`（`born` からのミリ秒）が、書き込みの誤りの後のディスクを使わない間を過ぎている
    fn not_backing_off(&self, now: u64) -> Result<(), Skip> {
        if now < self.backoff_until_ms.load(Ordering::Relaxed) {
            return Err(Skip::Backoff);
        }
        Ok(())
    }

    /// 止めている（止めた）
    fn stopping(&self) -> bool {
        self.state.load(Ordering::Acquire) == STOPPING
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

    /// `now` に起きた書き込みの誤りの後、新しい保存がディスクを使わない間にする（層のスレッド）。前の間が終わって
    /// いれば真（既に使っていない間の誤りは、間を延ばすだけ）
    fn enter_backoff(&self, now: u64) -> bool {
        let until = now + self.backoff.as_millis() as u64;
        self.backoff_until_ms.fetch_max(until, Ordering::Relaxed) <= now
    }

    /// 層のことを記録に出す（どの層のことか分かるように `disk_path` を付ける。層のスレッド）
    fn note(&self, level: ftlog::Level, text: String) {
        ftlog::log!(level, "cache disk {}: {}", self.path.display(), text);
        #[cfg(test)]
        self.notices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text);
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

    /// 新しい保存にディスクを使える（前の世代を消してこの世代を作り終え、書き込みの誤りの後の間でも止めている最中でも
    /// ない）
    pub(crate) fn is_ready(&self) -> bool {
        self.usable().is_ok()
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

    /// 層のスレッドへ渡して書き終えていない本文が掴むメモリ
    pub(crate) fn queued_bytes(&self) -> u64 {
        self.queued_bytes.load(Ordering::Relaxed)
    }

    /// 層のスレッドへ渡して終えていない書き込みの仕事の数（始めた書き込みの終わりの分を含む）
    pub(crate) fn queued_jobs(&self) -> u64 {
        self.queued_jobs.load(Ordering::Relaxed)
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
    pub(crate) fn inject(&self, bits: u32) {
        self.inject.fetch_or(bits, Ordering::Relaxed);
    }

    /// 試験用: 1 回で下りない注入を下ろす
    #[cfg(test)]
    pub(crate) fn heal(&self, bits: u32) {
        self.inject.fetch_and(!bits, Ordering::Relaxed);
    }

    /// 試験用: 層のスレッドが使い始めるまでの段・消し直しを 1 巡終えるたびに届く、次までの間隔
    #[cfg(test)]
    pub(crate) fn on_retry(&self) -> mpsc::Receiver<Duration> {
        let (tx, rx) = mpsc::channel();
        *self.retried.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        rx
    }

    /// 試験用: 記録に出した文のうち `what` を含むもの
    #[cfg(test)]
    pub(crate) fn notices(&self, what: &str) -> Vec<String> {
        let all = self.notices.lock().unwrap_or_else(PoisonError::into_inner);
        all.iter().filter(|n| n.contains(what)).cloned().collect()
    }

    /// 試験用: ここまでに渡した仕事を層のスレッドが終えるまで待つ（`retry` なら消し直しも今行う）
    #[cfg(test)]
    pub(crate) fn flush(&self, retry: bool) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Job::Flush(tx, retry)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(300));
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
fn injected(t: &DiskTier, bit: u32) -> io::Result<()> {
    if t.inject.fetch_and(!bit, Ordering::Relaxed) & bit != 0 {
        return Err(io::Error::other("injected failure"));
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
fn injected(_t: &DiskTier, _bit: u32) -> io::Result<()> {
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
    /// 続きの本文を層のスレッドへ渡す（ディスクを待たない）。置けなくなったら理由（呼び出し側は落としてやめる）。
    ///
    /// `held` は `data` が掴んでいる元の実体の大きさ（読み取りのバッファの切れ端なら、バッファの大きさ。`Bytes` からは
    /// 分からないので呼び出し側が言う。`data` だけの実体なら 0 でよい）。列の上限は `data` の長さとの大きい方で数える:
    /// 長さだけで数えると、小さい切れ端が大きいバッファを掴み続ける分が上限の外に出る。同じ実体の切れ端は重ねて数える
    /// （多い方に外れる）
    pub(crate) fn append(&mut self, data: Bytes, held: usize) -> Result<(), Skip> {
        if let Some(s) = self.broken {
            return Err(s);
        }
        let r = self.try_append(data, held);
        if let Err(s) = r {
            self.broken = Some(s);
            self.tier.skipped[s as usize].fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    fn try_append(&mut self, data: Bytes, held: usize) -> Result<(), Skip> {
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
        if !reserve(&t.queued_jobs, 1, t.queue_jobs) {
            return Err(Skip::Busy);
        }
        let cost = n.max(held as u64);
        if !reserve(&t.queued_bytes, cost, t.queue_max) {
            t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
            return Err(Skip::Busy);
        }
        let id = self.id;
        if t.tx.send(Job::Append { id, data, cost }).is_err() {
            t.queued_bytes.fetch_sub(cost, Ordering::Relaxed);
            t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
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
        self.tier.queued_jobs.fetch_sub(1, Ordering::Relaxed);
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
/// **本文を送り終えるまで、この参照（`Arc`）を持ち続ける**: 開いた fd だけを残して先に落とすと、名前は消えて予約も
/// 返るのに、ディスクの場所は fd を閉じるまで空かないので、`max_disk_size` より多く使い得る。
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
        // 列へ渡すだけ（ブロックしない）。層のスレッドで落ちたときも列へ渡し、同じスレッドが後で消す（その場で消すには、
        // 層のスレッドの fd と消し直しの表をスレッドローカルに置いて借りる形が要る。止める途中で落ちたものは、世代ごと
        // 消すので残らない）。層が止まっていれば消さない（次の起動が消す）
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
    unlinks: VecDeque<(CString, u64)>,
    /// 1 つも消せなかった消し直しの巡が続いた回数
    unlink_tries: u32,
    /// 使い始めるまでの段（前の世代を消す・この世代を作る）が終わっていない（層は `STARTING` のまま）
    starting: bool,
    /// その段に失敗した回数
    tries: u32,
    /// 警告した（操作, errno）。理由ごとに 1 回だけ出す（やり直すたびには出さない。理由が変わればもう 1 回出す）
    warned: Vec<(Op, Option<i32>)>,
    next_retry: Instant,
}

impl Drop for Worker {
    /// 層のスレッドが終わる（panic でも）: 新しい保存を断り、当たりがルートの fd を使わないようにしてから、fd を閉じる
    /// （`fs` はこの後に落ちる）
    fn drop(&mut self) {
        if std::thread::panicking() {
            // panic の記録（フック）はスレッドの名前だけで、どのディレクトリか分からない
            self.tier.note(
                ftlog::Level::Error,
                "its thread panicked; responses stay in memory until veil is restarted".to_owned(),
            );
        }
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
    let mut w = Worker {
        tier,
        fs: sys::ThreadFs::new(owned),
        temps: HashMap::new(),
        unlinks: VecDeque::new(),
        unlink_tries: 0,
        starting: true,
        tries: 0,
        warned: Vec::new(),
        next_retry: Instant::now(),
    };
    // 使い始めるまでの段の 1 回目
    w.retry(true);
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
        if tier.stopping() {
            // `Stop` はこの後に届く。それまでの仕事は行わずに落とす
            continue;
        }
        w.handle(job);
        w.retry(false);
    }
    // 残った仕事を落とし、以後の仕事を断ってから fd を閉じる
    drop(rx);
    drop(w);
}

impl Worker {
    /// この操作のこの理由の失敗を、初めて警告する
    fn first_time(&mut self, op: Op, errno: Option<i32>) -> bool {
        let new = !self.warned.contains(&(op, errno));
        if new {
            self.warned.push((op, errno));
        }
        new
    }

    /// 誤りを数える。書き込み・名前の変更の誤りの後は、新しい保存にしばらくディスクを使わない。消せなかったことは、理由
    /// ごとに 1 回だけ記録する（消すのは何度でもやり直す）
    fn fail(&mut self, op: Op, e: &io::Error) {
        let t = self.tier;
        t.errors[op as usize].fetch_add(1, Ordering::Relaxed);
        if matches!(op, Op::Write | Op::Rename) && t.enter_backoff(t.now_ms()) {
            t.note(
                ftlog::Level::Warn,
                format!(
                    "{} failed ({}); new responses are not stored on disk for {} s",
                    op.label(),
                    e,
                    t.backoff.as_secs()
                ),
            );
        }
        if op == Op::Unlink && self.first_time(op, e.raw_os_error()) {
            t.note(
                ftlog::Level::Warn,
                format!(
                    "cannot delete a cached file ({e}); its size counts against max_disk_size until veil can delete it"
                ),
            );
        }
    }

    /// 仕事を 1 つ行う
    fn handle(&mut self, job: Job) {
        let t = self.tier;
        #[cfg(test)]
        if injected(t, INJECT_PANIC).is_err() {
            panic!("injected panic");
        }
        match job {
            Job::Create { id } => {
                let r = injected(t, INJECT_CREATE).and_then(|()| self.create_temp(id));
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
                t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
            }
            Job::Append { id, data, cost } => {
                let n = data.len() as u64;
                let mut failed = None;
                if let Some(temp) = self.temps.get_mut(&id) {
                    if let (false, Some(file)) = (temp.failed, temp.file.as_ref()) {
                        let r = injected(t, INJECT_WRITE)
                            .and_then(|()| sys::write_at(file, &data, temp.written));
                        temp.written += n;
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
                // 本文を離してから数を引く
                drop(data);
                t.queued_bytes.fetch_sub(cost, Ordering::Relaxed);
                t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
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
                t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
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
                t.queued_jobs.fetch_sub(1, Ordering::Relaxed);
            }
            Job::Unlink { name, charge } => self.unlink(as_cstr(&name), charge),
            Job::Drop(entries) => drop(entries),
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

    /// 書きかけを作る。運用者が動いている層の下を消していた（世代かシャードが無い）ら、作り直して 1 度だけやり直す
    /// （ルートそのものが消えたら、起動し直すまで作れない: パスを解決し直さない）
    fn create_temp(&mut self, id: u64) -> io::Result<sys::TempFile> {
        match self.fs.create_temp(id) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.fs.make_gen(&self.tier.gen)?;
                self.fs.create_temp(id)
            }
            r => r,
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
            Err(e) => {
                self.fail(Op::Unlink, &e);
                let kept = round_up(temp.written, PAGE).min(reserved);
                t.release(reserved - kept, 0);
                self.schedule_retry();
                self.unlinks.push_back((full_temp(&t.gen, id), kept));
            }
        }
    }

    /// 公開したファイルを消し、消せたら（無くなっていても）予約を返す。消せなければ数えたまま消し直す
    fn unlink(&mut self, name: &CStr, charge: u64) {
        let r = injected(self.tier, INJECT_UNLINK);
        #[cfg(test)]
        let r = r.and_then(|()| injected_read_only(self.tier));
        match r.and_then(|()| self.fs.unlink(name)) {
            Ok(()) => self.tier.release(charge, 1),
            Err(e) => {
                self.fail(Op::Unlink, &e);
                self.schedule_retry();
                self.unlinks.push_back((name.to_owned(), charge));
            }
        }
    }

    /// 使い始める: 前の世代を消し、それからこの起動の世代を作って、層を使えるようにする。消せない・調べられない・層の
    /// 作った形でないものが残る間と、作れない間は、使えるようにせずに後でやり直す（残り物の上に新しい保存を重ねると、
    /// 実際の大きさが上限を超える）。やり直すまでの間隔を返す
    fn start(&mut self) -> Duration {
        let t = self.tier;
        let r = injected(t, INJECT_DELETE_OLD)
            .map_err(|e| sys::Blocked::new("cannot list the directory", &e))
            .and_then(|()| self.fs.delete_old(&t.gen, &|| t.stopping()))
            .map_err(|why| (Op::DeleteOld, why))
            .and_then(|()| {
                self.make_gen()
                    .map_err(|e| (Op::Write, sys::Blocked::new("", &e)))
            });
        let Err((op, why)) = r else {
            self.starting = false;
            if self.tries > 0 && !t.stopping() {
                t.note(
                    ftlog::Level::Info,
                    "is usable now; responses are stored on disk".to_owned(),
                );
            }
            let _ = t
                .state
                .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Relaxed);
            return Duration::ZERO;
        };
        if t.stopping() {
            return t.retry;
        }
        t.errors[op as usize].fetch_add(1, Ordering::Relaxed);
        if self.first_time(op, why.errno) {
            t.note(
                ftlog::Level::Warn,
                format!(
                    "{} ({}); responses stay in memory until this succeeds",
                    match op {
                        Op::DeleteOld => "cannot delete the files of an earlier start",
                        _ => "cannot create the directories of this start",
                    },
                    why.what
                ),
            );
        }
        self.tries = self.tries.saturating_add(1);
        t.retry * retry_slowdown(self.tries)
    }

    /// この起動の世代を作る
    fn make_gen(&mut self) -> io::Result<()> {
        injected(self.tier, INJECT_MAKE_GEN)?;
        #[cfg(test)]
        injected_full(self.tier)?;
        self.fs.make_gen(&self.tier.gen)
    }

    /// 消し直す・調べ直すものが残っている
    fn pending(&self) -> bool {
        self.starting || !self.unlinks.is_empty()
    }

    /// 消し直す列が空のときに何かを入れる前に呼ぶ: 最初の消し直しを `retry` の間隔の後にする（呼ばないと、
    /// 仕事の後の `retry(false)` が、消せなかった直後にすぐ消し直す）
    fn schedule_retry(&mut self) {
        if !self.pending() {
            self.next_retry = Instant::now() + self.tier.retry;
        }
    }

    /// 使い始めるまでの段をやり直すか、消せなかったものを消し直す（`next_retry` を過ぎていれば。`force` なら今）
    fn retry(&mut self, force: bool) {
        if !self.pending() || (!force && Instant::now() < self.next_retry) {
            return;
        }
        // 使い始めるまでは書くものが無いので、消し直すものも無い
        let wait = if self.starting {
            self.start()
        } else {
            self.retry_unlinks()
        };
        self.next_retry = Instant::now() + wait;
        #[cfg(test)]
        if let Some(tx) = &*self
            .tier
            .retried
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            let _ = tx.send(wait);
        }
    }

    /// 消せなかったものを 1 巡（[`TierLimits::retry_batch`] 件まで。古い順）消し直す。次までの間隔を返す: 全部消せたら残りも
    /// すぐに、消せないものがあれば `retry`、1 つも消せない巡が続けば間を空ける
    fn retry_unlinks(&mut self) -> Duration {
        let t = self.tier;
        let tried = self.unlinks.len().min(t.retry_batch);
        let batch: Vec<_> = self.unlinks.drain(..tried).collect();
        let before = self.unlinks.len();
        for (name, charge) in batch {
            self.unlink(&name, charge);
        }
        let failed = self.unlinks.len() - before;
        if failed == 0 {
            self.unlink_tries = 0;
            return Duration::ZERO;
        }
        self.unlink_tries = if failed < tried {
            0
        } else {
            self.unlink_tries.saturating_add(1)
        };
        t.retry * retry_slowdown(self.unlink_tries)
    }

    /// 止まる: 期限までにこの世代のファイル（書きかけも）を消す（残りは次の起動が消す）
    fn stop(&mut self, deadline: Instant) {
        self.temps.clear();
        self.fs
            .remove_gen(&self.tier.gen, &|| Instant::now() >= deadline);
    }
}

/// 続けて `tries` 回失敗した後の、やり直す間隔（`retry` の倍数）
fn retry_slowdown(tries: u32) -> u32 {
    if tries > RETRY_TRIES {
        RETRY_SLOWDOWN
    } else {
        1
    }
}

/// 試験の読み取り専用のファイルシステム（[`INJECT_READ_ONLY`]）
#[cfg(test)]
fn injected_read_only(t: &DiskTier) -> io::Result<()> {
    if t.inject.load(Ordering::Relaxed) & INJECT_READ_ONLY == 0 {
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(libc::EROFS))
}

/// 試験の満杯のディスク（[`INJECT_FULL`]）: ルートにこの起動のほかの世代が残っている間は `ENOSPC`
#[cfg(test)]
fn injected_full(t: &DiskTier) -> io::Result<()> {
    if t.inject.load(Ordering::Relaxed) & INJECT_FULL == 0 {
        return Ok(());
    }
    for e in std::fs::read_dir(&t.path)? {
        let name = e?.file_name();
        if name != ".lock" && name != t.generation() {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
    }
    Ok(())
}

// ============================================================================
// ファイルの操作（Linux。ほかの OS は第 3 段で足す）
// ============================================================================
mod sys {
    use super::{as_cstr, gen_cstr, rel_final, rel_temp, GEN_LEN};
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::path::{Path, PathBuf};

    /// 準備で開いた fd（層のスレッドへ渡す）
    pub(super) struct Owned {
        root: OwnedFd,
        /// ルートの装置（別のファイルシステムのものは消さない）
        dev: u64,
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
        dev: u64,
        _lock: OwnedFd,
        /// この起動の世代のディレクトリ（作るまでは無い）
        gen: Option<OwnedFd>,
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

    /// 使い始められない理由（残っているもの・作れない訳）
    pub(super) struct Blocked {
        pub(super) what: String,
        /// 誤りの番号（知らない名前なら無い。同じ理由の警告を重ねないため）
        pub(super) errno: Option<i32>,
    }

    impl Blocked {
        pub(super) fn new(at: &str, e: &io::Error) -> Self {
            Self {
                what: if at.is_empty() {
                    e.to_string()
                } else {
                    format!("{at}: {e}")
                },
                errno: e.raw_os_error(),
            }
        }
    }

    /// 試験が割り込む所（ほかの利用者がその間に入れ替える・名前を足す）
    #[cfg(test)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Moment {
        /// 無いルートを作った後、開く前
        Created,
        /// グループに開いたルートの許可を落とした後、もう一度調べる前
        Closed,
    }

    #[cfg(test)]
    type Hook = (Moment, Box<dyn FnOnce()>);

    #[cfg(test)]
    thread_local! {
        /// このスレッドの準備が `Moment` に来たら 1 回呼ぶもの
        pub(super) static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    fn reached(at: Moment) {
        let hook = HOOK.with_borrow_mut(|h| h.take_if(|(m, _)| *m == at));
        if let Some((_, f)) = hook {
            f();
        }
    }

    /// `dirfd` の下に `name` を 0700 で作る（あれば何もしない）
    fn mkdir_at(dirfd: RawFd, name: &CStr) -> io::Result<()> {
        // SAFETY: name は NUL 終端、dirfd は開いている fd
        if unsafe { libc::mkdirat(dirfd, name.as_ptr(), 0o700) } != 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        Ok(())
    }

    /// 開いた fd の属性
    fn stat_fd(fd: &OwnedFd) -> io::Result<libc::stat> {
        // SAFETY: stat は整数だけの構造体で、全部 0 が正しい値
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd は開いている fd、st は書き込める stat
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    /// `dirfd` の中の `name` の属性（シンボリックリンクは辿らない）
    fn stat_at(dirfd: RawFd, name: &CStr) -> io::Result<libc::stat> {
        // SAFETY: stat は整数だけの構造体で、全部 0 が正しい値
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: dirfd は開いている fd、name は NUL 終端、st は書き込める stat
        if unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    /// `dirfd` の中の `name` を消す（`flags` は 0 か `AT_REMOVEDIR`。無くなっていれば消えたものとする）
    fn unlink_at(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
        // SAFETY: dirfd は開いている fd、name は NUL 終端
        if unsafe { libc::unlinkat(dirfd, name.as_ptr(), flags) } != 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
        }
        Ok(())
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

    /// 親のディレクトリを 1 回だけ開く（途中のリンクは辿る）。`mkdirat` と `openat` を同じ親に対して行うため: パスで 2 回
    /// 解決すると、途中のディレクトリに書けるほかの利用者が、その間に別の場所へ向けられる。`O_PATH` なので、中を読めない
    /// 親（辿れるだけの許可）でもよい
    fn open_parent(path: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: path は NUL 終端
        let fd = unsafe {
            libc::openat(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat が返した、ほかに持ち主の無い fd
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// 開けなかったルートの理由（`O_DIRECTORY|O_NOFOLLOW` はリンクに ELOOP か ENOTDIR を返す。どちらかはメッセージのため
    /// だけに属性で見分ける）
    fn open_error(path: &Path, parent: RawFd, name: &CStr, e: &io::Error) -> String {
        if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
            if stat_at(parent, name).is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFLNK) {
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

    /// 作ったばかりのディレクトリを開いた fd が、作ったものか確かめる（作ってから開くまでの間に、親に書けるほかの利用者が
    /// 別のものへ入れ替えられる。確かめずに持ち主を変えると、入れ替えたものを実行の利用者へ渡してしまう）
    pub(super) fn check_created(fd: &OwnedFd, creator: u32) -> io::Result<()> {
        let st = stat_fd(fd)?;
        if st.st_uid != creator || st.st_mode & 0o777 != 0o700 || !list_dir(fd)?.is_empty() {
            return Err(io::Error::other(
                "another user replaced it while veil created it",
            ));
        }
        Ok(())
    }

    /// 層のルートを（リンクを辿らずに）開き、開いた fd で持ち主と許可のビットを確かめる。無ければ最後の段だけ 0700 で作る。
    /// 親の持ち主と許可は見ない: k8s のボリューム（root の持ち物で 0777・グループが書ける）の下に置けなくなり、親に
    /// 書ける利用者も、ここを通るディレクトリ（実行の利用者の持ち物で、ほかの利用者に開いていない）は作れない。
    ///
    /// 許可がちょうど [`FS_GROUP_MODE`] なら真も返す（呼び出し側が、中を調べてから 0700 に落とす）
    fn open_root(path: &Path, run_as: Option<(u32, u32)>) -> Result<(OwnedFd, bool), String> {
        // SAFETY: 引数の無い読み取りだけの呼び出し
        let euid = unsafe { libc::geteuid() };
        let uid = run_as.map_or(euid, |(u, _)| u);
        let c_name = |s: &std::ffi::OsStr| {
            CString::new(s.as_bytes()).map_err(|_| msg(path, "contains a NUL byte"))
        };
        let Some(name) = path.file_name() else {
            return Err(msg(
                path,
                "does not end in the name of a directory; use a directory of its own",
            ));
        };
        let name = c_name(name)?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => c_name(p.as_os_str())?,
            _ => c_name(".".as_ref())?,
        };
        let parent = open_parent(&parent).map_err(|e| {
            msg(
                path,
                format!(
                    "cannot open the parent directory (veil creates only the last component): {e}"
                ),
            )
        })?;
        let parent = parent.as_raw_fd();
        let mut created = false;
        let root = match open_dir(parent, &name) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                // 作るのは最後の段だけ（root で作った 0700 の親は降格した利用者が辿れない）
                // SAFETY: parent はこの関数の終わりまで開いている fd、name は NUL 終端
                if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) } == 0 {
                    created = true;
                } else {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EEXIST) {
                        return Err(msg(path, format!("cannot create the directory: {e}")));
                    }
                }
                #[cfg(test)]
                reached(Moment::Created);
                open_dir(libc::AT_FDCWD, &c_name(path.as_os_str())?)
                    .map_err(|e| open_error(path, parent, &name, &e))?
            }
            Err(e) => return Err(open_error(path, parent, &name, &e)),
        };
        if created {
            check_created(&root, euid)
                .map_err(|e| msg(path, format!("cannot use the created directory: {e}")))?;
            hand_over(&root, run_as).map_err(|e| {
                msg(
                    path,
                    format!("cannot hand the created directory over to the user veil runs as: {e}"),
                )
            })?;
        }
        let st = stat_fd(&root).map_err(|e| msg(path, format!("cannot inspect: {e}")))?;
        let (mode, owner) = (st.st_mode, st.st_uid);
        if owner != uid {
            return Err(msg(
                path,
                format!(
                    "the directory is owned by uid {owner} but veil runs as uid {uid}; change its owner or remove it so that veil creates it"
                ),
            ));
        }
        let fs_group = mode & 0o7777 == FS_GROUP_MODE;
        if mode & 0o077 != 0 && !fs_group {
            return Err(msg(
                path,
                format!(
                    "mode {:04o} lets other users read cached responses; use 0700",
                    mode & 0o7777
                ),
            ));
        }
        Ok((root, fs_group))
    }

    /// kubelet が、`fsGroup` を付けたボリュームをマウントするたびに 0700 のディレクトリを変える形（グループの読み書きと
    /// setgid を足す）。veil の作った `disk_path` が、Pod を作り直した後にこの形で見つかる
    const FS_GROUP_MODE: u32 = 0o2770;

    /// グループに開いたルート（[`FS_GROUP_MODE`]）を 0700 に落とす。ほかの許可は直さずに断る（書き間違えた `disk_path` の、
    /// ほかの者が使っている許可を壊さない）
    fn close_to_group(root: &OwnedFd) -> io::Result<()> {
        // SAFETY: root は開いている fd
        if unsafe { libc::fchmod(root.as_raw_fd(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if stat_fd(root)?.st_mode & 0o7777 != 0o700 {
            return Err(io::Error::other("the file system did not change the mode"));
        }
        Ok(())
    }

    /// 中に層の作った形でない名前があれば断る
    fn check_names(
        path: &Path,
        root: &OwnedFd,
        dev: u64,
        roots: &[(u64, u64)],
    ) -> Result<(), String> {
        match scan(root, dev, roots) {
            Ok(None) => Ok(()),
            Ok(Some(what)) => Err(msg(
                path,
                format!(
                    "holds {what}; use a directory of its own, because veil deletes what an earlier start left in it"
                ),
            )),
            Err(e) => Err(msg(path, format!("cannot list the directory: {e}"))),
        }
    }

    /// 錠を取る（1 つのディレクトリを使う veil は 1 つ）
    fn lock_root(
        path: &Path,
        root: &OwnedFd,
        run_as: Option<(u32, u32)>,
    ) -> Result<OwnedFd, String> {
        let lock = open_lock(root, run_as).map_err(|e| msg(path, e))?;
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
        Ok(lock)
    }

    /// 全部の層のルートを開いて確かめ、錠を取る。順は、全部を開く → 全部の中を調べる → グループに開いたものを 0700 に
    /// 落としてもう一度調べる（落とすまではグループの者が名前を足せた）→ 錠。
    ///
    /// 錠より前に断ったときに残り得るのは、無かったルートの空のディレクトリと、落とした許可だけ。錠で断ったときは、それまでの
    /// 層の `.lock` のファイルも残る（次の起動はそのまま使う。錠は fd と一緒に外れる）
    pub(super) fn prepare(
        paths: &[PathBuf],
        run_as: Option<(u32, u32)>,
    ) -> Result<Vec<Owned>, String> {
        let mut roots = Vec::with_capacity(paths.len());
        let mut ids: Vec<(u64, u64)> = Vec::with_capacity(paths.len());
        let mut open_to_group = Vec::with_capacity(paths.len());
        for path in paths {
            let (root, fs_group) = open_root(path, run_as)?;
            let st = stat_fd(&root).map_err(|e| msg(path, format!("cannot inspect: {e}")))?;
            let id = (st.st_dev, st.st_ino);
            // 書き方の違う同じディレクトリ（途中のリンク・同じ場所のマウント）は、開いた後の番号で分かる
            if let Some(i) = ids.iter().position(|&x| x == id) {
                return Err(msg(
                    path,
                    format!(
                        "is the same directory as \"{}\"; write both the same way",
                        paths[i].display()
                    ),
                ));
            }
            roots.push(root);
            ids.push(id);
            open_to_group.push(fs_group);
        }
        // ほかの層のルートの中に作った層も、全部を開いた後なので名前が見える
        for ((path, root), (dev, _)) in paths.iter().zip(&roots).zip(&ids) {
            check_names(path, root, *dev, &ids)?;
        }
        for (i, path) in paths.iter().enumerate() {
            if !open_to_group[i] {
                continue;
            }
            close_to_group(&roots[i])
                .map_err(|e| msg(path, format!("cannot change mode 2770 to 0700: {e}")))?;
            #[cfg(test)]
            reached(Moment::Closed);
            check_names(path, &roots[i], ids[i].0, &ids)?;
            ftlog::warn!(
                "{}",
                msg(
                    path,
                    "was open to its group (mode 2770, which a Kubernetes fsGroup sets); veil changed it to 0700"
                )
            );
        }
        let mut out = Vec::with_capacity(paths.len());
        for ((path, root), (dev, _)) in paths.iter().zip(roots).zip(ids) {
            let lock = lock_root(path, &root, run_as)?;
            out.push(Owned { root, dev, lock });
        }
        Ok(out)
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
        let mode = stat_fd(&fd)
            .map_err(|e| format!("cannot inspect the lock file: {e}"))?
            .st_mode;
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

    /// 名前の種類（シンボリックリンク・ソケットなどは `Other`）
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Kind {
        Dir,
        File,
        Other,
    }

    /// ディレクトリの中の 1 つの名前
    #[derive(Debug)]
    pub(super) struct Name {
        pub(super) name: CString,
        /// 種類（`readdir` が教えないファイルシステムでは無い）
        pub(super) kind: Option<Kind>,
    }

    impl Name {
        /// 種類（`readdir` が教えなければ属性を読む）
        fn kind(&self, dirfd: RawFd) -> io::Result<Kind> {
            if let Some(k) = self.kind {
                return Ok(k);
            }
            Ok(match stat_at(dirfd, &self.name)?.st_mode & libc::S_IFMT {
                libc::S_IFDIR => Kind::Dir,
                libc::S_IFREG => Kind::File,
                _ => Kind::Other,
            })
        }
    }

    /// ディレクトリの中の名前（`.`・`..` を除く）
    fn list_dir(fd: &OwnedFd) -> io::Result<Vec<Name>> {
        // SAFETY: libc の readdir は DIR だけを取り、有効な DIR に対して呼べる
        unsafe { list_dir_with(fd, libc::readdir) }
    }

    /// [`list_dir`] の本体。fd を複製して読む（元の fd は閉じない）。`readdir` を受け取るのは、試験が途中の誤りを起こすため
    /// （実物のファイルシステムでは起こせない）
    ///
    /// # Safety
    /// `readdir` は、有効な `DIR` に対して呼ぶと、次に呼ぶまで有効な `dirent`（`d_name` は NUL 終端）か NULL を返すこと
    pub(super) unsafe fn list_dir_with(
        fd: &OwnedFd,
        readdir: unsafe extern "C" fn(*mut libc::DIR) -> *mut libc::dirent,
    ) -> io::Result<Vec<Name>> {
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
            // SAFETY: dir は有効な DIR。返る dirent は次の readdir まで有効（この関数の約束）
            let ent = unsafe { readdir(dir) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(0) {
                    failed = Some(e);
                }
                break;
            }
            // SAFETY: ent は NULL でない有効な dirent で、d_name は NUL 終端。名前はアドレスだけを取って読む（dirent の実体は
            // 名前の長さまでしか無いことがあり、宣言の長さの配列への参照を作ると、実体の外まで指す）
            let (name, d_type) = unsafe {
                (
                    CStr::from_ptr((&raw const (*ent).d_name).cast()),
                    (*ent).d_type,
                )
            };
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            out.push(Name {
                name: name.to_owned(),
                kind: match d_type {
                    libc::DT_DIR => Some(Kind::Dir),
                    libc::DT_REG => Some(Kind::File),
                    libc::DT_UNKNOWN => None,
                    _ => Some(Kind::Other),
                },
            });
        }
        // SAFETY: fdopendir が返した DIR（dup も閉じる）
        unsafe { libc::closedir(dir) };
        match failed {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    fn is_hex(b: &[u8]) -> bool {
        b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// 世代のディレクトリの名前の形（`live-<16 桁>`）
    fn is_gen(n: &[u8]) -> bool {
        n.len() == GEN_LEN && n.strip_prefix(b"live-").is_some_and(is_hex)
    }

    /// シャードのディレクトリの名前の形（2 桁）
    fn is_shard(n: &[u8]) -> bool {
        n.len() == 2 && is_hex(n)
    }

    /// 公開したファイル・書きかけの名前の形（`<16 桁>`・`.w-<16 桁>`）
    fn is_body(n: &[u8]) -> bool {
        let id = n.strip_prefix(b".w-").unwrap_or(n);
        id.len() == 16 && is_hex(id)
    }

    /// ファイルシステムの作る `lost+found`（root の持ち物のディレクトリだけ）。触らない・数えない
    pub(super) fn is_lost_found(n: &[u8], kind: Kind, owner: u32) -> bool {
        n == b"lost+found" && kind == Kind::Dir && owner == 0
    }

    /// 層のルートの中を、層が作る形の名前だけ辿る（世代 → シャード → ファイル。シンボリックリンクは辿らない・別の
    /// ファイルシステムへは降りない）。知らない名前には触らず、消せないものがあっても、消せるものは全部消す
    struct Walk<'a> {
        /// ルートの装置
        dev: u64,
        /// 層のルートの（装置, inode）。中にあれば、入れ子の層
        roots: &'a [(u64, u64)],
        /// 辿ったものを消す（真を返したらやめる）。`None` なら見るだけで、知らない名前を 1 つ見つけたらやめる
        delete: Option<&'a dyn Fn() -> bool>,
        /// 最初の、層の作った形でないもの
        foreign: Option<String>,
        /// 最初の、読めない・消せないもの
        stuck: Option<Blocked>,
    }

    /// `at` の下の `name`（メッセージ。ルートからの名前）
    fn below(at: &str, name: &CStr) -> String {
        let name = name.to_string_lossy();
        if at.is_empty() {
            name.into_owned()
        } else {
            format!("{at}/{name}")
        }
    }

    impl Walk<'_> {
        fn done(&self) -> bool {
            match self.delete {
                Some(stop) => stop(),
                None => self.foreign.is_some(),
            }
        }

        fn foreign(&mut self, at: &str, why: &str) {
            if self.foreign.is_none() {
                self.foreign = Some(format!("{at:?}, {why}"));
            }
        }

        fn stuck(&mut self, at: &str, e: &io::Error) {
            if self.stuck.is_none() {
                self.stuck = Some(Blocked::new(&format!("{at:?}"), e));
            }
        }

        /// ルートの中の、錠・`keep`（この起動の世代）・`lost+found` のほか
        fn root(&mut self, root: &OwnedFd, keep: &[u8]) -> io::Result<()> {
            let fd = root.as_raw_fd();
            for e in list_dir(root)? {
                if self.done() {
                    break;
                }
                let n = e.name.to_bytes();
                if n == b".lock" || n == keep {
                    continue;
                }
                let at = below("", &e.name);
                match e.kind(fd) {
                    Ok(Kind::Dir) if is_gen(n) => {
                        self.dir(fd, &e.name, &at, true);
                    }
                    Ok(kind)
                        if stat_at(fd, &e.name)
                            .is_ok_and(|st| is_lost_found(n, kind, st.st_uid)) => {}
                    Ok(_) => self.foreign(&at, "which veil did not create"),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => self.stuck(&at, &e),
                }
            }
            Ok(())
        }

        /// 世代（`gen`。中はシャード）かシャード（中はファイル）の中と、中が空になったらそのもの。残ったものが無ければ真
        fn dir(&mut self, parent: RawFd, name: &CStr, at: &str, gen: bool) -> bool {
            let fd = match open_dir(parent, name) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
                Err(e) => {
                    self.stuck(at, &e);
                    return false;
                }
            };
            // 開いた fd で確かめる（名前で確かめると、開くまでに入れ替わり得る）
            match stat_fd(&fd) {
                Ok(st) if st.st_dev != self.dev => {
                    self.foreign(at, "which is on another file system");
                    return false;
                }
                Ok(st) if self.roots.contains(&(st.st_dev, st.st_ino)) => {
                    self.foreign(at, "which is the directory of another disk_path");
                    return false;
                }
                Ok(_) => {}
                Err(e) => {
                    self.stuck(at, &e);
                    return false;
                }
            }
            let names = match list_dir(&fd) {
                Ok(names) => names,
                Err(e) => {
                    self.stuck(at, &e);
                    return false;
                }
            };
            let dirfd = fd.as_raw_fd();
            let mut clean = true;
            for e in &names {
                if self.done() {
                    return false;
                }
                let n = e.name.to_bytes();
                clean &= match e.kind(dirfd) {
                    Ok(Kind::Dir) if gen && is_shard(n) => {
                        self.dir(dirfd, &e.name, &below(at, &e.name), false)
                    }
                    Ok(Kind::File) if !gen && is_body(n) => match self.remove(dirfd, &e.name, 0) {
                        Ok(()) => true,
                        Err(err) => {
                            self.stuck(&below(at, &e.name), &err);
                            false
                        }
                    },
                    Ok(_) => {
                        self.foreign(&below(at, &e.name), "which veil did not create");
                        false
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(err) => {
                        self.stuck(&below(at, &e.name), &err);
                        false
                    }
                };
            }
            if !clean {
                return false;
            }
            match self.remove(parent, name, libc::AT_REMOVEDIR) {
                Ok(()) => true,
                Err(e) => {
                    self.stuck(at, &e);
                    false
                }
            }
        }

        /// 1 つ消す（見るだけなら何もしない）
        fn remove(&self, dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
            if self.delete.is_none() {
                return Ok(());
            }
            unlink_at(dirfd, name, flags)
        }
    }

    /// 層のルートの中に、層の作った形でない名前があれば 1 つ返す（何も消さない）。読めない世代は飛ばす（実行の利用者で
    /// 読めなければ、層のスレッドが使い始めずに警告する）
    pub(super) fn scan(
        root: &OwnedFd,
        dev: u64,
        roots: &[(u64, u64)],
    ) -> io::Result<Option<String>> {
        let mut w = Walk {
            dev,
            roots,
            delete: None,
            foreign: None,
            stuck: None,
        };
        w.root(root, b"")?;
        Ok(w.foreign)
    }

    impl ThreadFs {
        pub(super) fn new(owned: Owned) -> ThreadFs {
            ThreadFs {
                root: owned.root,
                dev: owned.dev,
                _lock: owned.lock,
                gen: None,
            }
        }

        /// この起動の世代のディレクトリと 256 のシャードを 0700 で作る（層のスレッド。実行の利用者として）。途中まで
        /// 作って失敗した・一部を消された世代は、足りないものだけを作る
        pub(super) fn make_gen(&mut self, gen: &[u8; GEN_LEN]) -> io::Result<()> {
            let g = gen_cstr(gen);
            mkdir_at(self.root.as_raw_fd(), as_cstr(&g))?;
            let gen_fd = open_dir(self.root.as_raw_fd(), as_cstr(&g))?;
            for s in 0..=255u8 {
                let mut n = [0u8; 3];
                super::hex2(&mut n[..2], s);
                mkdir_at(gen_fd.as_raw_fd(), as_cstr(&n))?;
            }
            self.gen = Some(gen_fd);
            Ok(())
        }

        /// この起動の世代の fd（作っていなければ `NotFound`）
        fn gen(&self) -> io::Result<RawFd> {
            self.gen
                .as_ref()
                .map(AsRawFd::as_raw_fd)
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        /// 書きかけ（`ab/.w-<16>`）を 0600 で作る。既にある名前（リンクを含む）には書かない
        pub(super) fn create_temp(&self, id: u64) -> io::Result<TempFile> {
            let rel = rel_temp(id);
            let gen = self.gen()?;
            // SAFETY: rel は NUL 終端、gen は開いている fd
            let fd = unsafe {
                libc::openat(
                    gen,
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
            let g = self.gen()?;
            // SAFETY: 名前は NUL 終端、g は開いている fd
            if unsafe { libc::renameat(g, as_cstr(&from).as_ptr(), g, as_cstr(&to).as_ptr()) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// 書きかけを消す（無くなっていてもよい）
        pub(super) fn unlink_temp(&self, id: u64) -> io::Result<()> {
            unlink_at(self.gen()?, as_cstr(&rel_temp(id)), 0)
        }

        /// ルートからの名前のファイルを消す（無くなっていてもよい）
        pub(super) fn unlink(&self, name: &CStr) -> io::Result<()> {
            unlink_at(self.root.as_raw_fd(), name, 0)
        }

        /// 前の世代（この起動の世代 `gen` のほか）を全部消す。`stop` が真を返したらやめる。残ったもの（消せない・読めない・
        /// 層の作った形でない）があれば、それを 1 つ書いた誤り
        pub(super) fn delete_old(
            &self,
            gen: &[u8; GEN_LEN],
            stop: &dyn Fn() -> bool,
        ) -> Result<(), Blocked> {
            let mut w = self.walk(stop);
            w.root(&self.root, gen)
                .map_err(|e| Blocked::new("cannot list the directory", &e))?;
            let foreign = |what| Blocked { what, errno: None };
            if stop() {
                return Err(foreign("stopped".to_owned()));
            }
            match w.foreign.map(foreign).or(w.stuck) {
                Some(b) => Err(b),
                None => Ok(()),
            }
        }

        /// この起動の世代を消す（`stop` が真を返したらやめる。残りは次の起動が消す）
        pub(super) fn remove_gen(&self, gen: &[u8; GEN_LEN], stop: &dyn Fn() -> bool) {
            let g = gen_cstr(gen);
            let name = as_cstr(&g);
            self.walk(stop)
                .dir(self.root.as_raw_fd(), name, &name.to_string_lossy(), true);
        }

        fn walk<'a>(&self, stop: &'a dyn Fn() -> bool) -> Walk<'a> {
            Walk {
                dev: self.dev,
                roots: &[],
                delete: Some(stop),
                foreign: None,
                stuck: None,
            }
        }
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
