//! 静的ファイルを丸ごと読んでいる量の上限（B-321）。`cache` feature の有無で同じ上限を使う（B-427: 以前は `cache` の
//! 無いビルドの静的配信が数えておらず、HTTP/2・HTTP/3 のストリームごとに大きなファイルを丸ごと読み込めた）

use bytes::Bytes;
use std::sync::atomic::{AtomicU64, Ordering};

/// 丸ごと読んでいる量（`Busy` の判定）
static UNCACHED_INFLIGHT: AtomicU64 = AtomicU64::new(0);
/// その上限。1 つも読んでいなければ上限を超える大きさのファイルも 1 つは読む
const UNCACHED_INFLIGHT_MAX: u64 = 256 * 1024 * 1024;

/// 塊で送る配信（F-408）でも、この大きさまでは丸ごと読む（塊 1 つと同じ大きさなので、枠に数えない）
const WHOLE_READ_MAX: u64 = crate::pool::BUF_SIZE as u64;

/// 本体の読み方（F-408）
pub(super) enum ReadMode {
    /// 丸ごと読む（予約があれば本文の寿命に結び付ける）
    Whole(Option<UncachedRead>),
    /// 読まずに、開いた fd を返す（呼び出し側が塊で読んで送る）
    Open,
    /// 上限に達した
    Busy,
}

/// `len` バイトのファイルの読み方を決める。`cache_limit` 以下（本体のキャッシュに入る）なら数えずに丸ごと読む。
///
/// `STREAM`（呼び出し側が塊で送れる）なら枠を使わない: 塊 1 つまでは丸ごと、それより大きければ `Open`
// B-893: 枠は本文を送り終えるまで持つので、少しずつ読むクライアント 1 つがほかの全部の配信を 503 にできた
#[inline]
pub(super) fn read_mode<const STREAM: bool>(len: u64, cache_limit: u64) -> ReadMode {
    if len <= cache_limit {
        return ReadMode::Whole(None);
    }
    if STREAM {
        return if len <= WHOLE_READ_MAX {
            ReadMode::Whole(None)
        } else {
            ReadMode::Open
        };
    }
    match reserve_whole(len) {
        Some(r) => ReadMode::Whole(Some(r)),
        None => ReadMode::Busy,
    }
}

/// 読む量を予約する。返した値を落とすと戻す
pub(super) struct UncachedRead {
    counter: &'static AtomicU64,
    len: u64,
}

impl UncachedRead {
    pub(super) fn reserve_in(counter: &'static AtomicU64, max: u64, len: u64) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur != 0 && cur.saturating_add(len) > max {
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
}

impl Drop for UncachedRead {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.len, Ordering::Relaxed);
    }
}

/// プロセス全体の上限に対して `len` バイトを予約する。`None` は上限に達した
fn reserve_whole(len: u64) -> Option<UncachedRead> {
    UncachedRead::reserve_in(&UNCACHED_INFLIGHT, UNCACHED_INFLIGHT_MAX, len)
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

/// [`read_whole_file`] が本体を返せなかった理由
#[cfg(any(feature = "http2", feature = "http3"))]
pub enum WholeReadError {
    /// 丸ごと読む量の上限に達した（503 相当）
    Busy,
    /// 読めない・開いた時の長さより短くなっていた
    Failed,
}

/// 塊で送る配信のうち、その場で圧縮するファイル（全体が要る）を丸ごと読む（F-408）。読む量は上限に対して予約し、
/// 予約は返した本文を落とすまで（圧縮し終えるまで）持つ
#[cfg(any(feature = "http2", feature = "http3"))]
pub async fn read_whole_file(
    file: &std::sync::Arc<std::fs::File>,
    len: u64,
) -> Result<Bytes, WholeReadError> {
    let reserved = reserve_whole(len).ok_or(WholeReadError::Busy)?;
    let len = usize::try_from(len).map_err(|_| WholeReadError::Failed)?;
    let buf = bytes::BytesMut::with_capacity(len);
    let data = crate::runtime::io::read_chunk_at(file, buf, 0, len)
        .await
        .map_err(|_| WholeReadError::Failed)?;
    Ok(charge(data.freeze(), Some(reserved)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-408: 本体のキャッシュに入る大きさは数えない（B-321）。塊で送れる呼び出し側は枠を使わず、塊 1 つを超えれば
    /// 開くだけ
    #[test]
    fn f408_read_mode_boundaries() {
        let whole = |m: ReadMode| matches!(m, ReadMode::Whole(None));
        let open = |m: ReadMode| matches!(m, ReadMode::Open);
        let big = WHOLE_READ_MAX * 4;
        assert!(whole(read_mode::<false>(100, 100)));
        assert!(whole(read_mode::<true>(100, 100)));
        assert!(whole(read_mode::<true>(big, big)));
        assert!(open(read_mode::<true>(big + 1, big)));
        assert!(whole(read_mode::<true>(WHOLE_READ_MAX, 0)));
        assert!(open(read_mode::<true>(WHOLE_READ_MAX + 1, 0)));
        assert!(matches!(
            read_mode::<false>(101, 100),
            ReadMode::Whole(Some(_))
        ));
    }

    /// B-321: 読み込みは上限まで。予約は本文を落とすと戻る
    #[test]
    fn uncached_read_budget() {
        static C: AtomicU64 = AtomicU64::new(0);
        let first = UncachedRead::reserve_in(&C, 100, 101).expect("one read is always allowed");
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
