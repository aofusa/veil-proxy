//! 静的配信が、本体のキャッシュと分け合えないファイルを丸ごと読む条件と、その量の上限（B-321・F-408・B-1198）。
//! `cache` feature の有無で同じものを使う（B-427）。
//!
//! 丸ごと持ってよいのは、本体のキャッシュと同じ確保を指す本体（キャッシュの合計の上限が抑える）、64 KiB（[`WHOLE_READ_MAX`]）以下、
//! ワーカーの枠（[`StreamBudget`]）が取れた 256 KiB（[`STREAM_WHOLE_MAX`]）以下、その場で圧縮するファイル（8 MiB 以下。圧縮し終える
//! まで）だけ。ほかは開くだけにして塊で送る。
//!
//! その場で圧縮した結果も、送り終えるまで数える（[`ResultRoom`]。B-903）

use bytes::Bytes;
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// その場の圧縮のために丸ごと読んでいる量（[`reserve_whole`]。圧縮し終えるまで）
static COMPRESS_INFLIGHT: AtomicU64 = AtomicU64::new(0);
/// その上限（プロセス全体）。ワーカーの枠（[`StreamBudget`]）の合計も、下限に当たらなければこの大きさ
const WHOLE_INFLIGHT_MAX: u64 = 256 * 1024 * 1024;

/// その場で圧縮した結果のうち、圧縮結果のキャッシュの表に入っていないものの量（[`ResultRoom`]。送り終えるまで）。上限はルートの
/// `max_total_bytes`
static RESULTS_INFLIGHT: AtomicU64 = AtomicU64::new(0);

/// 塊で送る配信（F-408）でも、この大きさまでは丸ごと読む（塊 1 つと同じ大きさなので、枠に数えない）
pub(crate) const WHOLE_READ_MAX: u64 = crate::pool::BUF_SIZE as u64;

/// 塊で送る配信でも、ワーカーの枠（[`StreamBudget`]）が空いていれば、この大きさまでは丸ごと読む（B-932）。引き取りの 1 単位
/// （`file_reads::PULL_UNIT`）と同じ大きさ: 1 回で送り切れるファイルに、許しを待つ往復を払わせない
pub(crate) const STREAM_WHOLE_MAX: u64 = 256 * 1024;

/// 塊で送る配信が丸ごと読んでいる量の、ワーカーごとの枠（B-932）。
///
/// 本文を送り終えるまで持つので、読まないクライアントが抱え得る。尽きた時は塊で送る（断らない）。その場の圧縮の枠とは別の数え。
/// 中身は（数え, 上限）
pub(super) type StreamBudget = (&'static AtomicU64, u64);

/// 塊で送る配信が、枠の要る大きさのファイルを、開くのと同じ仕事で丸ごと読む条件（B-936・B-948）: 枠と、読む前にこの順で開いて
/// みる事前圧縮の兄弟（空なら探さない。使えるものがあれば、元のファイルでなくそれを読む）
pub(super) type WholeRead = (StreamBudget, super::precompressed::Encodings);

/// このワーカーの枠。offload のスレッドで予約する時は、渡す前にワーカーの上で取る。
///
/// 数えが原子的なのは、予約が本文（`Send`）の寿命に付くため。書くのはふだんこのワーカーだけ
#[inline]
pub(super) fn worker_stream_budget() -> StreamBudget {
    /// 隣の行と混ざらない 1 ワーカーの数え
    #[repr(align(128))]
    struct Slot(AtomicU64);
    /// これを超えるワーカーは相乗りする（数えは正しいまま。枠を分け合う）
    // 試験はスレッドを次々に作る。長く動く試験と、枠を使い切る試験が相乗りしないよう多く置く
    const SLOTS: usize = if cfg!(test) { 4096 } else { 64 };
    static COUNTERS: [Slot; SLOTS] = [const { Slot(AtomicU64::new(0)) }; SLOTS];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static MINE: Cell<Option<&'static AtomicU64>> = const { Cell::new(None) };
    }
    let counter = MINE.with(|m| {
        m.get().unwrap_or_else(|| {
            let c = &COUNTERS[NEXT.fetch_add(1, Ordering::Relaxed) % SLOTS].0;
            m.set(Some(c));
            c
        })
    });
    (counter, STREAM_WHOLE_PER_WORKER.load(Ordering::Relaxed))
}

/// 試験用: このスレッドの枠を使い切る（返した値を落とすと戻す）
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) fn exhaust_worker_stream_budget() -> impl Drop {
    let (counter, max) = worker_stream_budget();
    UncachedRead::reserve_in(counter, max, max).expect("the budget is free")
}

/// 試験用: その場の圧縮のための枠（プロセス全体）を使い切る（返した値を落とすと戻す）。使う試験と、この枠から読めることに頼る
/// 試験は `#[serial_test::serial(compress_budget)]` にする
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) fn exhaust_compress_budget() -> impl Drop {
    let since = std::time::Instant::now();
    loop {
        let all =
            UncachedRead::reserve_in(&COMPRESS_INFLIGHT, WHOLE_INFLIGHT_MAX, WHOLE_INFLIGHT_MAX);
        if let Some(all) = all {
            return all;
        }
        assert!(
            since.elapsed() < std::time::Duration::from_secs(20),
            "the budget of on-the-fly compression does not get free"
        );
        std::thread::yield_now();
    }
}

/// このワーカーの枠から今数えている量
#[cfg(all(test, unix, feature = "http3"))]
pub(crate) fn worker_stream_held() -> u64 {
    worker_stream_budget().0.load(Ordering::Relaxed)
}

/// 試験用: その場の圧縮のための枠が空になるのを待つ。並んで走るほかの試験の読みは、圧縮し終えれば抜ける。まだ受け取って
/// いない応答の本文が枠を持っていれば、空にならずに落ちる
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) fn assert_compress_budget_is_released() {
    let since = std::time::Instant::now();
    while COMPRESS_INFLIGHT.load(Ordering::Relaxed) != 0 {
        assert!(
            since.elapsed() < std::time::Duration::from_secs(20),
            "a response that is not delivered yet holds the budget of on-the-fly compression"
        );
        std::thread::yield_now();
    }
}

/// `workers` 本で分ける時の 1 ワーカーの上限
#[cfg(any(feature = "http2", feature = "http3"))]
fn stream_share(workers: usize) -> u64 {
    /// ワーカーが多くても、256 KiB の応答を 64 本は丸ごと持てる
    const MIN: u64 = 16 * 1024 * 1024;
    (WHOLE_INFLIGHT_MAX / (workers as u64).max(1)).max(MIN)
}

/// 1 ワーカーの枠の上限（書くのは起動の時だけ）
static STREAM_WHOLE_PER_WORKER: AtomicU64 = AtomicU64::new(WHOLE_INFLIGHT_MAX);

/// 静的配信を塊で送るワーカーを `n` 本足し、枠を全部の本数で分け直す。起動のスレッドが、どのリスナーのワーカーも起こす前に、
/// 全リスナーの合計で 1 度呼ぶ（リスナーごとに足すと、先に起きたワーカーが大きい取り分を見る。B-936）
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn add_stream_workers(n: usize) {
    static WORKERS: AtomicUsize = AtomicUsize::new(0);
    let total = WORKERS.fetch_add(n, Ordering::Relaxed) + n;
    STREAM_WHOLE_PER_WORKER.store(stream_share(total), Ordering::Relaxed);
}

/// 本体の読み方（F-408）
pub(super) enum ReadMode {
    /// 丸ごと読む（予約があれば本文の寿命に結び付ける）
    Whole(Option<UncachedRead>),
    /// 読まずに、開いた fd を返す（呼び出し側が塊で読んで送る）
    Open,
}

/// 本体のキャッシュと分け合えない、`len` バイトのファイルの読み方を決める。
///
/// 塊 1 つまでは丸ごと、[`STREAM_WHOLE_MAX`] までは `budget` の枠が取れれば丸ごと、ほかは `Open`。`budget` を呼ぶのは、その枠が
/// 要る大きさの時だけ（`None` は、本体が要らないかもしれない要求。枠を使わずに `Open`。B-936）
// B-1198: 以前はキャッシュに入る大きさなら数えずに丸ごと読んだので、入らなかった時（満杯など）も応答ごとに別の本体を持った
// B-893: 以前はどの大きさも丸ごと読み、枠を本文を送り終えるまで持ったので、少しずつ読むクライアント 1 つがほかの全部の配信を
// 503 にできた
#[inline]
pub(super) fn read_mode(len: u64, budget: impl FnOnce() -> Option<StreamBudget>) -> ReadMode {
    if len <= WHOLE_READ_MAX {
        return ReadMode::Whole(None);
    }
    if len <= STREAM_WHOLE_MAX {
        let reserved =
            budget().and_then(|(counter, max)| UncachedRead::reserve_in(counter, max, len));
        if reserved.is_some() {
            return ReadMode::Whole(reserved);
        }
    }
    ReadMode::Open
}

/// 読む量を予約する。返した値を落とすと戻す
pub(crate) struct UncachedRead {
    counter: &'static AtomicU64,
    len: u64,
}

impl UncachedRead {
    /// `max` を超えるなら `None`（1 つも読んでいなくても、上限より大きいファイルは読まない）
    pub(super) fn reserve_in(counter: &'static AtomicU64, max: u64, len: u64) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur.saturating_add(len) > max {
                return None;
            }
            match counter.compare_exchange_weak(
                cur,
                cur + len,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self { counter, len }),
                Err(c) => cur = c,
            }
        }
    }

    /// 予約を `len` まで減らす（減らした分を戻す）。予約より大きければ何もせずに偽
    fn shrink_to(&mut self, len: u64) -> bool {
        let Some(rest) = self.len.checked_sub(len) else {
            return false;
        };
        self.counter.fetch_sub(rest, Ordering::Relaxed);
        self.len = len;
        true
    }
}

impl Drop for UncachedRead {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.len, Ordering::Relaxed);
    }
}

/// 予約を本文の寿命（送り終えて落とすまで）に結び付ける
struct ChargedBytes {
    data: Bytes,
    _reserved: UncachedRead,
}

impl AsRef<[u8]> for ChargedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

pub(super) fn charge(data: Bytes, reserved: Option<UncachedRead>) -> Bytes {
    match reserved {
        Some(r) => Bytes::from_owner(ChargedBytes { data, _reserved: r }),
        None => data,
    }
}

/// `len` バイトの本文を圧縮した結果の、大きさの上限。どの方式も、縮まない中身は素のまま数十 KiB ごとに数バイトの見出しを付けて
/// 入れる（zstd の 1/256 が一番大きい）
pub(super) fn compressed_bound(len: u64) -> u64 {
    len.saturating_add(len / 128 + 1024)
}

/// その場の圧縮を始める前に取った、結果の場所（B-903）。中は、結果の大きさの上限の予約（`None` は数えない大きさ）。落とすと戻る
// 以前は結果を数えずに送り終えるまで持ったので、結果のキャッシュの効かないルートでは、読まないクライアントが要求ごとに 8 MiB まで
// を握れた
pub(super) struct ResultRoom(Option<UncachedRead>);

impl ResultRoom {
    /// 圧縮結果のキャッシュの合計 `counter` の中に、`len` バイトの場所を取る
    #[cfg(feature = "cache")]
    pub(super) fn in_table(counter: &'static AtomicU64, max: u64, len: u64) -> Option<Self> {
        UncachedRead::reserve_in(counter, max, len).map(|r| Self(Some(r)))
    }

    /// 表に入らない結果の場所を取る。`len`（圧縮する前の大きさ）が 64 KiB までは数えず、[`STREAM_WHOLE_MAX`] まではワーカーの枠が
    /// 先、ほかは `cfg.max_total_bytes` まで（本体を送る時の決まりと同じ）。`None` なら、圧縮せずに送る
    pub(super) fn outside(len: u64, cfg: &super::StaticContentCacheConfig) -> Option<Self> {
        if len <= WHOLE_READ_MAX {
            return Some(Self(None));
        }
        let bound = compressed_bound(len);
        if len <= STREAM_WHOLE_MAX {
            let (counter, max) = worker_stream_budget();
            if let Some(r) = UncachedRead::reserve_in(counter, max, bound) {
                return Some(Self(Some(r)));
            }
        }
        #[cfg(feature = "cache")]
        let max = cfg.max_total_bytes;
        // `cache` の無いビルドは設定を読まない（`max_total_bytes` の既定と同じ）
        #[cfg(not(feature = "cache"))]
        let max = {
            let _ = cfg;
            64 * 1024 * 1024
        };
        if max == 0 {
            return None;
        }
        // 上限がこのファイルより小さいルートでも、縮めば収まる: 空いていれば全部を取って圧縮してみる
        UncachedRead::reserve_in(&RESULTS_INFLIGHT, max, bound.min(max)).map(|r| Self(Some(r)))
    }

    /// 圧縮した結果 `out` を、余りの確保を返してちょうどの大きさにし、数えを付ける。`None` は、取った場所に収まらない
    pub(super) fn charge(self, out: Vec<u8>) -> Option<Bytes> {
        let out = Bytes::from(out.into_boxed_slice());
        let Some(mut room) = self.0 else {
            return Some(out);
        };
        room.shrink_to(out.len() as u64)
            .then(|| charge(out, Some(room)))
    }

    /// 表に入れない結果 `out` を、応答に使う形にする（64 KiB までは数えない）
    pub(super) fn keep(self, out: Vec<u8>) -> Option<Bytes> {
        if out.len() as u64 <= WHOLE_READ_MAX {
            return Some(Bytes::from(out.into_boxed_slice()));
        }
        self.charge(out)
    }
}

/// 試験用: 表に入らない圧縮結果の場所（プロセス全体）を使い切る（返した値を落とすと戻す）。使う試験と、その場所を取れることに
/// 頼る試験は `#[serial_test::serial(compress_budget)]` にする
#[cfg(all(test, any(feature = "http2", feature = "http3")))]
pub(crate) fn exhaust_result_room() -> impl Drop {
    UncachedRead::reserve_in(&RESULTS_INFLIGHT, u64::MAX, u64::MAX / 2).expect("the count is small")
}

/// 丸ごと読む前に取った場所（B-1198）。読まずに落とせば戻る
pub(crate) enum Hold {
    /// 本体のキャッシュの中（読んだ本体は、開く前に読んだ監視の世代を付けて入れ、応答と分け合う）
    #[cfg(feature = "cache")]
    Cache(
        super::content_cache::Place<'static>,
        Option<super::watch::Stamp>,
    ),
    /// 分け合えない本体の枠（`None` は数えない大きさ）
    Counted(Option<UncachedRead>),
}

impl Hold {
    /// 本体のキャッシュと分け合わない読みか（満杯・大きすぎる等）
    pub(crate) fn is_unshared(&self) -> bool {
        #[cfg(feature = "cache")]
        {
            matches!(self, Hold::Counted(_))
        }
        #[cfg(not(feature = "cache"))]
        {
            true
        }
    }

    /// 読んだ本体 `data`（版は `version`）を、応答に使う形にする
    pub(crate) fn finish(
        self,
        at: super::At<'_>,
        data: Bytes,
        cfg: &super::StaticContentCacheConfig,
        version: super::FileVersion,
    ) -> Bytes {
        #[cfg(not(feature = "cache"))]
        let _ = (at, cfg, version);
        match self {
            #[cfg(feature = "cache")]
            Hold::Cache(place, stamp) => place.fill(at, data, cfg, stamp, version),
            Hold::Counted(reserved) => charge(data, reserved),
        }
    }
}

/// HTTP/1.1 が、開いているファイルの全体を読む前に得るもの（[`admit`]）
pub(crate) enum Admission {
    /// 同じ版の本体がキャッシュに在った
    #[cfg(feature = "cache")]
    Stored(Bytes),
    /// 場所を取った（読んで [`Hold::finish`] へ）
    Read(Hold),
    /// 分け合えない・枠が尽きている（丸ごと読まずに送る）
    Stream,
}

/// 期限の切れた・監視の世代の変わった、同じ版の本体（B-1220）。呼び出し側は、開いているファイルを読んで [`Self::body`] と比べ、
/// 答えを [`Self::settle`] へ渡す
#[cfg(feature = "cache")]
pub(crate) struct Unchecked {
    stale: super::content_cache::Stale<'static>,
    stamp: Option<super::watch::Stamp>,
}
/// `cache` の無いビルドには無い
#[cfg(not(feature = "cache"))]
pub(crate) enum Unchecked {}

#[cfg(feature = "cache")]
impl Unchecked {
    pub(crate) fn body(&self) -> &[u8] {
        self.stale.body()
    }

    /// 比べた答え `same` で決める（ほかの引数は [`admit`] と同じ）
    pub(crate) fn settle(
        self,
        same: bool,
        at: super::At<'_>,
        cfg: &super::StaticContentCacheConfig,
        version: super::FileVersion,
        needed: bool,
    ) -> Admission {
        let room = self.stale.settle(same, at, cfg, self.stamp, version);
        admit_room(room, self.stamp, version, needed)
    }
}

#[cfg(not(feature = "cache"))]
impl Unchecked {
    pub(crate) fn body(&self) -> &[u8] {
        match *self {}
    }

    pub(crate) fn settle(
        self,
        _same: bool,
        _at: super::At<'_>,
        _cfg: &super::StaticContentCacheConfig,
        _version: super::FileVersion,
        _needed: bool,
    ) -> Admission {
        match self {}
    }
}

/// HTTP/1.1 用: 本体のキャッシュに当たらなかったファイル（版は `version`）を、丸ごと読む前に見極める（B-1198）。
///
/// キャッシュに入るなら場所を取る。入らなければ、`needed`（その場の圧縮。全体が要る）の時だけ、64 KiB までは数えずに、ほかは
/// [`reserve_whole`] の枠を取って読む。`Err` は、中身を確かめてから決める本体
pub(crate) fn admit(
    at: super::At<'_>,
    cfg: &super::StaticContentCacheConfig,
    version: super::FileVersion,
    needed: bool,
) -> Result<Admission, Unchecked> {
    #[cfg(feature = "cache")]
    {
        // F-272: 読む前に監視の世代を読む
        let stamp = super::watch::stamp(cfg.watch_gen);
        match super::content_cache::room(at, cfg, version, false) {
            Ok(room) => Ok(admit_room(room, stamp, version, needed)),
            Err(stale) => Err(Unchecked { stale, stamp }),
        }
    }
    #[cfg(not(feature = "cache"))]
    {
        let _ = (at, cfg);
        Ok(admit_unshared(version, needed))
    }
}

#[cfg(feature = "cache")]
fn admit_room(
    room: super::content_cache::Room<'static>,
    stamp: Option<super::watch::Stamp>,
    version: super::FileVersion,
    needed: bool,
) -> Admission {
    use super::content_cache::Room;
    match room {
        Room::Stored(data) => Admission::Stored(data),
        Room::Reserved(place) => Admission::Read(Hold::Cache(place, stamp)),
        Room::Full => admit_unshared(version, needed),
    }
}

/// [`admit`] の、キャッシュと分け合えない時
fn admit_unshared(version: super::FileVersion, needed: bool) -> Admission {
    if !needed {
        return Admission::Stream;
    }
    if version.len <= WHOLE_READ_MAX {
        return Admission::Read(Hold::Counted(None));
    }
    match reserve_whole(version.len) {
        Some(r) => Admission::Read(Hold::Counted(Some(r))),
        None => Admission::Stream,
    }
}

/// 塊で送る配信のうち、その場で圧縮するファイル（全体が要る。`MAX_STATIC_COMPRESS_SIZE` = 8 MiB まで）を丸ごと読む（F-408）。
/// 読む量は上限に対して予約し、予約は返した本文を落とすまで持つ。呼び出し側は圧縮し終えたらすぐ落とす（圧縮した本文を送る間は
/// 持たないので、読まないクライアントは握れない）。`Ok(None)` は上限に達している（呼び出し側は、圧縮せずに塊で送る）
// B-1206: 以前は上限に達すると 503 を返した
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) async fn read_whole_file(
    file: &std::sync::Arc<std::fs::File>,
    len: u64,
) -> std::io::Result<Option<Bytes>> {
    match reserve_whole(len) {
        Some(reserved) => read_reserved(file, len, reserved).await.map(Some),
        None => Ok(None),
    }
}

/// その場の圧縮のために丸ごと読む `len` を予約する
// B-936: [`STREAM_WHOLE_MAX`] までは先にワーカーの枠から取る（開く時に丸ごと読んでいた大きさなので、プロセス全体の枠が
// 尽きているだけで断らない）
fn reserve_whole(len: u64) -> Option<UncachedRead> {
    reserve_midsize(len)
        .or_else(|| UncachedRead::reserve_in(&COMPRESS_INFLIGHT, WHOLE_INFLIGHT_MAX, len))
}

/// 開くだけにしたファイルの全体を送ると決まった時、[`STREAM_WHOLE_MAX`] までならワーカーの枠で丸ごと読む（B-936）。
/// `Ok(None)` は、それより大きいか枠が尽きている（呼び出し側は塊で送る）
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) async fn read_midsize_file(
    file: &std::sync::Arc<std::fs::File>,
    len: u64,
) -> std::io::Result<Option<Bytes>> {
    match reserve_midsize(len) {
        Some(reserved) => read_reserved(file, len, reserved).await.map(Some),
        None => Ok(None),
    }
}

/// [`STREAM_WHOLE_MAX`] までの `len` を、このワーカーの枠に対して予約する
fn reserve_midsize(len: u64) -> Option<UncachedRead> {
    if len > STREAM_WHOLE_MAX {
        return None;
    }
    let (counter, max) = worker_stream_budget();
    UncachedRead::reserve_in(counter, max, len)
}

/// 予約した `len` バイトのファイル全体を読む
#[cfg(any(feature = "http2", feature = "http3"))]
async fn read_reserved(
    file: &std::sync::Arc<std::fs::File>,
    len: u64,
    reserved: UncachedRead,
) -> std::io::Result<Bytes> {
    let len = usize::try_from(len).map_err(|_| std::io::ErrorKind::OutOfMemory)?;
    let buf = bytes::BytesMut::with_capacity(len);
    let data = crate::runtime::io::read_chunk_at(file, buf, 0, len).await?;
    Ok(charge(data.freeze(), Some(reserved)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-903: 場所として取る量は、どの方式も縮められない中身の結果より大きい
    #[cfg(feature = "compression")]
    #[test]
    fn b903_the_reserved_room_holds_what_cannot_be_compressed() {
        use crate::config::AcceptedEncoding::{Brotli, Deflate, Gzip, Zstd};
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let noise: Vec<u8> = (0..1024 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect();
        for encoding in [Brotli, Deflate, Gzip, Zstd] {
            for len in [0, 1, 1000, WHOLE_READ_MAX as usize + 1, noise.len()] {
                let out = crate::static_response::compress_body(
                    &noise[..len],
                    encoding,
                    &crate::config::CompressionConfig::default(),
                )
                .expect("compressed");
                let bound = compressed_bound(len as u64);
                assert!(
                    out.len() as u64 <= bound,
                    "{encoding:?} {len}: {}",
                    out.len()
                );
            }
        }
    }

    /// B-903: 設定できるレベルの端でも、場所として取る量は結果より大きい
    #[cfg(feature = "compression")]
    #[test]
    fn b903_the_reserved_room_holds_results_at_the_level_limits() {
        use crate::config::AcceptedEncoding::{Brotli, Deflate, Gzip, Zstd};
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let noise: Vec<u8> = (0..300 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect();
        let at = |encoding, level: u32| {
            let mut c = crate::config::CompressionConfig::default();
            match encoding {
                Brotli => c.brotli_level = level,
                Zstd => c.zstd_level = level as i32,
                _ => c.gzip_level = level,
            }
            c
        };
        for (encoding, levels) in [
            (Gzip, &[1, 9][..]),
            (Deflate, &[1, 9]),
            (Brotli, &[0, 1, 11]),
            (Zstd, &[1, 19]),
        ] {
            for &level in levels {
                for len in [0, 1, 1000, WHOLE_READ_MAX as usize + 1, noise.len()] {
                    let out = crate::static_response::compress_body(
                        &noise[..len],
                        encoding,
                        &at(encoding, level),
                    )
                    .expect("compressed");
                    let bound = compressed_bound(len as u64);
                    assert!(
                        out.len() as u64 <= bound,
                        "{encoding:?} level {level}, {len}: {} > {bound}",
                        out.len()
                    );
                }
            }
        }
    }

    /// B-903: 表に入らない結果は、最後に持つ者が手放すまで、縮めた大きさで数える。上限を超えるなら圧縮を始めない。64 KiB まで
    /// のファイルと結果は数えない
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b903_results_outside_the_table_are_counted_until_dropped() {
        const KIB: u64 = 1024;
        let held = || RESULTS_INFLIGHT.load(Ordering::Relaxed);
        // `cache` の無いビルドは設定によらず 64 MiB
        let max = if cfg!(feature = "cache") {
            1024 * KIB
        } else {
            64 * 1024 * KIB
        };
        let cfg = super::super::StaticContentCacheConfig {
            enabled: false,
            max_total_bytes: max,
            ..Default::default()
        };
        // 上限の 3/10 のファイルが 2/10 に縮む
        let (len, small) = (max / 10 * 3, max / 10 * 2);
        let out = |n: u64| {
            let mut v = Vec::with_capacity(len as usize);
            v.resize(n as usize, 7u8);
            v
        };
        let before = held();
        let place = ResultRoom::outside(len, &cfg).expect("nothing is held");
        assert_eq!(held() - before, compressed_bound(len));
        drop(place);
        assert_eq!(held(), before, "unused room is given back");

        let make = || ResultRoom::outside(len, &cfg).and_then(|r| r.keep(out(small)));
        let bodies: Vec<Bytes> = std::iter::from_fn(make).take(100).collect();
        assert_eq!(bodies.len(), 4, "the fifth does not fit");
        assert_eq!(held() - before, 4 * small);
        assert!(ResultRoom::outside(WHOLE_READ_MAX, &cfg).is_some());
        let slice = bodies[0].slice(1..2);
        drop(bodies);
        assert_eq!(held() - before, small, "a slice still holds the whole body");
        drop(slice);
        assert_eq!(held(), before);

        let tiny = ResultRoom::outside(len, &cfg).unwrap();
        let tiny = tiny.keep(out(WHOLE_READ_MAX)).expect("fits");
        assert_eq!((tiny.len() as u64, held()), (WHOLE_READ_MAX, before));
        // 圧縮器の出力の余りの確保は返してある
        assert_eq!(Vec::from(tiny).capacity() as u64, WHOLE_READ_MAX);
        // 上限より大きいファイルも、縮んで収まれば圧縮して返す
        let big = || ResultRoom::outside(2 * max, &cfg).unwrap();
        assert!(big().keep(out(max + 1)).is_none());
        assert_eq!(held(), before);
        assert!(big().keep(out(max)).is_some());
        assert_eq!(held(), before);
    }

    /// B-903: 256 KiB までのファイルの結果は、まずワーカーの枠に数える
    #[test]
    fn b903_midsize_results_use_the_worker_budget_first() {
        let cfg = super::super::StaticContentCacheConfig::default();
        let worker = || worker_stream_budget().0.load(Ordering::Relaxed);
        let place = ResultRoom::outside(STREAM_WHOLE_MAX, &cfg).unwrap();
        assert_eq!(worker(), compressed_bound(STREAM_WHOLE_MAX));
        let body = place.keep(vec![1; 100 * 1024]).unwrap();
        assert_eq!(worker(), 100 * 1024);
        drop(body);
        assert_eq!(worker(), 0);
    }

    /// F-408: 塊 1 つまでは枠を使わずに丸ごと読み、1 単位（[`STREAM_WHOLE_MAX`]）を超えれば開くだけ。どちらでもワーカーの枠を
    /// 引かない
    #[test]
    fn f408_read_mode_boundaries() {
        let unused = || -> Option<StreamBudget> { panic!("the worker's budget is not needed") };
        let whole = |m: ReadMode| matches!(m, ReadMode::Whole(None));
        let open = |m: ReadMode| matches!(m, ReadMode::Open);
        assert!(whole(read_mode(0, unused)));
        assert!(whole(read_mode(WHOLE_READ_MAX, unused)));
        assert!(open(read_mode(STREAM_WHOLE_MAX + 1, unused)));
        assert!(open(read_mode(u64::MAX, unused)));
    }

    /// B-932: 塊 1 つを超えて 1 単位までは、枠が取れれば丸ごと。尽きたら `Open` で、予約を落とすと戻る
    #[test]
    fn b932_midsize_reads_take_the_worker_budget_and_fall_back_to_open() {
        static C: AtomicU64 = AtomicU64::new(0);
        let len = WHOLE_READ_MAX + 1;
        let budget = || Some((&C, 2 * len));
        let first = read_mode(len, budget);
        assert!(matches!(first, ReadMode::Whole(Some(_))));
        let second = read_mode(len, budget);
        assert!(matches!(second, ReadMode::Whole(Some(_))));
        assert_eq!(C.load(Ordering::Relaxed), 2 * len);
        assert!(matches!(read_mode(len, budget), ReadMode::Open));
        // 数えない大きさは、枠が尽きていても丸ごと
        assert!(matches!(
            read_mode(WHOLE_READ_MAX, budget),
            ReadMode::Whole(None)
        ));
        drop(first);
        assert_eq!(C.load(Ordering::Relaxed), len);
        assert!(matches!(read_mode(len, budget), ReadMode::Whole(Some(_))));
        drop(second);
        assert_eq!(C.load(Ordering::Relaxed), 0);
        let at_max = |max| read_mode(STREAM_WHOLE_MAX, || Some((&C, max)));
        assert!(matches!(at_max(STREAM_WHOLE_MAX), ReadMode::Whole(Some(_))));
        // 1 つも読んでいなくても、枠より大きければ読まない
        assert!(matches!(at_max(STREAM_WHOLE_MAX - 1), ReadMode::Open));
    }

    /// B-932: 枠はスレッドごとに同じ数えを返し、別のスレッドとは分かれる。本数で分けた上限には下限がある
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn b932_each_worker_has_its_own_budget() {
        let mine = worker_stream_budget().0;
        assert!(std::ptr::eq(mine, worker_stream_budget().0));
        let other = std::thread::spawn(|| worker_stream_budget().0);
        assert!(!std::ptr::eq(mine, other.join().unwrap()));
        const MIB: u64 = 1024 * 1024;
        assert_eq!(stream_share(0), 256 * MIB);
        assert_eq!(stream_share(4), 64 * MIB);
        assert_eq!(stream_share(100), 16 * MIB);
    }

    /// B-936: 開くだけにしたファイルを丸ごと読むのは 1 単位まで。読んだ量はこのワーカーの枠に数え、枠が尽きていれば
    /// `None`（塊で送る）。全体が要る圧縮は、その時プロセス全体の枠へ回る
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial(compress_budget)]
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
    #[allow(clippy::disallowed_methods)]
    fn b936_midsize_files_are_read_within_the_worker_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, vec![b'm'; STREAM_WHOLE_MAX as usize + 1]).unwrap();
        let file = std::sync::Arc::new(std::fs::File::open(&path).unwrap());
        let midsize = |len| {
            futures::executor::block_on(read_midsize_file(&file, len))
                .expect("the file is readable")
        };
        // ランタイムの無い新しいスレッド（offload はその場で動く。枠も自分のもの）
        std::thread::scope(|s| {
            s.spawn(|| {
                let (counter, max) = worker_stream_budget();
                let body = midsize(STREAM_WHOLE_MAX).expect("one unit is read whole");
                assert_eq!(body.len() as u64, STREAM_WHOLE_MAX);
                assert_eq!(counter.load(Ordering::Relaxed), STREAM_WHOLE_MAX);
                drop(body);
                assert_eq!(counter.load(Ordering::Relaxed), 0);
                assert!(midsize(STREAM_WHOLE_MAX + 1).is_none());

                let held = UncachedRead::reserve_in(counter, max, max).expect("the budget is free");
                assert!(midsize(WHOLE_READ_MAX + 1).is_none());
                let whole = futures::executor::block_on(read_whole_file(&file, 100_000));
                assert!(matches!(whole, Ok(Some(b)) if b.len() == 100_000));
                assert_eq!(counter.load(Ordering::Relaxed), max);
                drop(held);
            })
            .join()
            .unwrap();
        });
    }

    /// B-1198: HTTP/1.1 は、キャッシュと分け合えないファイルを、全体が要らなければ丸ごと読まない。要る（その場の圧縮）なら、
    /// 64 KiB までは数えずに、ほかはワーカーの枠 → プロセス全体の枠で数えて読み、尽きていれば読まない
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    #[serial_test::serial(compress_budget)]
    fn b1198_http1_reads_whole_only_what_it_can_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::cache::StaticRoot::open_dir_for_test(dir.path());
        // 新しいスレッド（ワーカーの枠は自分のもの）
        std::thread::scope(|s| {
            s.spawn(|| {
                let ask = |len: u64, needed: bool| {
                    let version = crate::cache::FileVersion {
                        len,
                        modified: None,
                        id: Default::default(),
                    };
                    let cfg = crate::cache::StaticContentCacheConfig::default();
                    match admit(crate::cache::At::new(&root, "f.js"), &cfg, version, needed) {
                        Ok(Admission::Read(Hold::Counted(held))) => Some(held),
                        Ok(Admission::Stream) => None,
                        #[cfg(feature = "cache")]
                        _ => panic!("the cache is off"),
                    }
                };
                let (mine, _) = worker_stream_budget();
                let mine = || mine.load(Ordering::Relaxed);
                assert!(ask(10, false).is_none() && ask(1 << 20, false).is_none());
                assert!(matches!(ask(WHOLE_READ_MAX, true), Some(None)));
                let band = ask(STREAM_WHOLE_MAX, true).expect("the budget is free");
                assert!(band.is_some());
                assert_eq!(mine(), STREAM_WHOLE_MAX);
                drop(band);
                let big = ask(STREAM_WHOLE_MAX + 1, true).expect("the budget is free");
                assert_eq!(big.map(|r| r.len), Some(STREAM_WHOLE_MAX + 1));
                assert_eq!(mine(), 0);
                let all = exhaust_compress_budget();
                assert!(ask(STREAM_WHOLE_MAX + 1, true).is_none(), "used up");
                assert!(matches!(ask(WHOLE_READ_MAX, true), Some(None)));
                drop(all);
            })
            .join()
            .unwrap();
        });
    }

    /// B-321・F-408: 読み込みは上限まで（1 つも読んでいなくても、上限より大きいファイルは読まない）。予約は本文を落とすと戻る
    #[test]
    fn uncached_read_budget() {
        static C: AtomicU64 = AtomicU64::new(0);
        assert!(UncachedRead::reserve_in(&C, 100, 101).is_none());
        assert_eq!(C.load(Ordering::Relaxed), 0);
        let first = UncachedRead::reserve_in(&C, 100, 100).expect("fits");
        let data = charge(Bytes::from_static(b"x"), Some(first));
        assert!(UncachedRead::reserve_in(&C, 100, 1).is_none());
        let copy = data.clone();
        drop(data);
        assert!(UncachedRead::reserve_in(&C, 100, 1).is_none());
        drop(copy);
        let a = UncachedRead::reserve_in(&C, 100, 60).expect("released");
        assert!(UncachedRead::reserve_in(&C, 100, 50).is_none());
        let b = UncachedRead::reserve_in(&C, 100, 40).expect("fits");
        drop((a, b));
        assert_eq!(C.load(Ordering::Relaxed), 0);
    }
}
