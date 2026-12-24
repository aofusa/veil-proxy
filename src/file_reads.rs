//! 大きい静的ファイルを塊で読む HTTP/2・HTTP/3 が共有する、offload の読みの数え（F-408）。
//!
//! ページキャッシュに無い塊（Linux 以外と、`RWF_NOWAIT` を受け付けないファイルでは全部の塊）は offload のスレッドで読む。
//! 出した読みは取り消せないので、1 ワーカーが同時に出す数を、プロトコルに依らず 1 つの数えで抑える。

use crate::stream_channel::{Sender, Side};
use std::cell::RefCell;
use std::collections::VecDeque;

/// 1 回の許しの上限（1 回に読む量・1 周に 1 ストリームが送る量）。ページキャッシュに在る普通の静的ファイルが 1 回の読みで済み、
/// 1 回の写し（数十 µs）の間しかほかのストリームを待たせない大きさ
pub(crate) const PULL_UNIT: usize = 256 * 1024;
// B-932: 1 単位で送り切れるファイルは、枠が空いていれば引き取りにせず丸ごと読む
const _: () = assert!(PULL_UNIT as u64 == crate::cache::STREAM_WHOLE_MAX);

/// 1 ワーカーが同時に offload へ出しておく、引き取りの読みの数（接続を閉じても、出した読みは取り消せずに残る）。FS の
/// スレッドは全ワーカーで `FS_THREADS_MAX` 本までなので、1 ワーカーだけが冷たいファイルを配る時も全部のスレッドを使える
/// 最小の値。読みのバッファは、接続を切っては繋ぐクライアントが居ても、ワーカーごとにこの数 × `PULL_UNIT`（2 MiB）で止まる
pub(crate) const OFFLOAD_READS: usize = crate::runtime::offload::FS_THREADS_MAX;

/// このワーカーの、offload へ出している引き取りの読みの数と、空きを待つタスクの列
pub(crate) struct ReadSlots {
    pub(crate) out: usize,
    next_ticket: u64,
    /// 来た順（番号は昇順）。空でない間は `out` が [`OFFLOAD_READS`]（空いた分は減らさずに先頭へ渡す）
    pub(crate) waiting: VecDeque<(u64, std::task::Waker)>,
}

thread_local! {
    pub(crate) static READ_SLOTS: RefCell<ReadSlots> = const {
        RefCell::new(ReadSlots { out: 0, next_ticket: 0, waiting: VecDeque::new() })
    };
}

/// offload へ読みを 1 つ出してよい印（[`OFFLOAD_READS`] まで）。落とすと、待ちの先頭へ渡すか、数えを返す
pub(crate) struct ReadSlot(());

impl ReadSlot {
    pub(crate) fn try_take() -> Option<Self> {
        READ_SLOTS.with(|s| {
            let mut s = s.borrow_mut();
            if s.out >= OFFLOAD_READS {
                return None;
            }
            s.out += 1;
            Some(Self(()))
        })
    }

    /// 空くまで来た順に待つ。受信端が閉じたら、空きを待たずに `None`
    pub(crate) async fn wait<T, S: Side>(resp_tx: &Sender<T, S>) -> Option<Self> {
        let mut place = Place(None);
        std::future::poll_fn(|cx| {
            if resp_tx.poll_closed(cx).is_ready() {
                return std::task::Poll::Ready(None);
            }
            place.poll(cx).map(Some)
        })
        .await
    }
}

impl Drop for ReadSlot {
    fn drop(&mut self) {
        // B-729: スレッドの終わりの破棄の中で落とされることがある（表が先に破棄されていたら何もしない）
        let next = READ_SLOTS.try_with(|s| {
            let mut s = s.borrow_mut();
            let next = s.waiting.pop_front();
            if next.is_none() {
                s.out -= 1;
            }
            next
        });
        if let Ok(Some((_, waker))) = next {
            waker.wake();
        }
    }
}

/// 待ちの列での自分の番号。落とすと列から抜ける。もう空きを渡されていたら、次へ渡す
struct Place(Option<u64>);

impl Place {
    fn poll(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<ReadSlot> {
        use std::task::Poll;
        let Some(ticket) = self.0 else {
            if let Some(slot) = ReadSlot::try_take() {
                return Poll::Ready(slot);
            }
            READ_SLOTS.with(|s| {
                let mut s = s.borrow_mut();
                self.0 = Some(s.next_ticket);
                let entry = (s.next_ticket, cx.waker().clone());
                s.next_ticket += 1;
                s.waiting.push_back(entry);
            });
            return Poll::Pending;
        };
        READ_SLOTS.with(|s| {
            let mut s = s.borrow_mut();
            match s.waiting.binary_search_by_key(&ticket, |w| w.0) {
                Ok(i) => {
                    if !s.waiting[i].1.will_wake(cx.waker()) {
                        s.waiting[i].1 = cx.waker().clone();
                    }
                    Poll::Pending
                }
                // 列に無い = 空きを渡された
                Err(_) => {
                    self.0 = None;
                    Poll::Ready(ReadSlot(()))
                }
            }
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let Some(ticket) = self.0 else {
            return;
        };
        let left = READ_SLOTS.try_with(|s| {
            let mut s = s.borrow_mut();
            match s.waiting.binary_search_by_key(&ticket, |w| w.0) {
                Ok(i) => s.waiting.remove(i),
                Err(_) => None,
            }
        });
        // 渡さないと、空きが在るのに誰も起きない
        if matches!(left, Ok(None)) {
            drop(ReadSlot(()));
        }
    }
}

/// 試験の道具: 待たずには読めないファイルと、offload の停止
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    /// 読みが必ず offload を通るファイル（中身は "Linux version" で始まる）。`/proc` は `RWF_NOWAIT` を受け付けない
    #[cfg(target_os = "linux")]
    pub(crate) fn uncached_file() -> std::sync::Arc<std::fs::File> {
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        std::sync::Arc::new(std::fs::File::open("/proc/version").unwrap())
    }

    /// Linux 以外は待たずに読む経路が無いので、普通の一時ファイル
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn uncached_file() -> std::sync::Arc<std::fs::File> {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"Linux version").unwrap();
        std::sync::Arc::new(file)
    }

    /// このスレッドの offload を受けるスレッドを全部塞ぐ。落とすと放す。塞ぐのは自分用のプールだけ（B-949: 以前は共有の
    /// プールを塞いだので、この試験が進まない間、並んで走る試験の読みも止まり、そちらが期限で落ちた）
    pub(crate) struct OffloadStall {
        open: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        _own: crate::runtime::offload::own_pools::OwnPools,
    }

    impl OffloadStall {
        pub(crate) async fn start() -> Self {
            let stall = Self {
                open: Default::default(),
                _own: crate::runtime::offload::own_pools::OwnPools::install(),
            };
            for _ in 0..crate::runtime::offload::FS_THREADS_MAX {
                let open = std::sync::Arc::clone(&stall.open);
                crate::runtime::spawn(crate::runtime::offload::offload(move || {
                    let mut ok = open.0.lock().unwrap();
                    while !*ok {
                        ok = open.1.wait(ok).unwrap();
                    }
                }));
            }
            crate::runtime::yield_now().await;
            stall
        }
    }

    impl Drop for OffloadStall {
        fn drop(&mut self) {
            *self.open.0.lock().unwrap() = true;
            self.open.1.notify_all();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    /// B-949: offload を塞ぐ試験は、並んで走るほかの試験（別のスレッド）の offload を止めない
    #[test]
    fn b949_a_stalled_offload_stays_with_its_own_test() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let stall = super::test_support::OffloadStall::start().await;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                crate::runtime::block_on(async move {
                    let _ = tx.send(crate::runtime::offload::offload(|| 7).await);
                });
            });
            let other = rx.recv_timeout(std::time::Duration::from_secs(20));
            assert_eq!(other, Ok(7), "another thread's offload is stalled too");
            drop(stall);
        });
    }
}
