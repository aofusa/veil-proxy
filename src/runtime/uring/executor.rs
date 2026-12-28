//! シングルスレッド非同期エグゼキュータ
//!
//! io_uring の CQE を処理して Future を wake するエグゼキュータ。
//! 各ワーカースレッドが独自のリング + エグゼキュータを持つ thread-per-core 設計。
//!
//! ## 設計
//!
//! - `user_data` (u64) で各 Future を識別する
//! - CQE を受け取ると対応する Waker を呼ぶ
//! - Future は `OpState` として登録され、完了時に結果を格納する

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Instant;

use super::timer;
use crate::runtime::ring::{
    IoUring, IoUringCqe, KernelTimespec, IORING_OP_ACCEPT, IORING_OP_ASYNC_CANCEL, IORING_OP_CLOSE,
    IORING_OP_CONNECT, IORING_OP_NOP, IORING_OP_POLL_ADD, IORING_OP_POLL_REMOVE, IORING_OP_RECV,
    IORING_OP_RECVMSG, IORING_OP_SEND, IORING_OP_SENDMSG, IORING_OP_SPLICE, IORING_OP_TIMEOUT,
    IORING_SETUP_COOP_TASKRUN, IORING_SETUP_R_DISABLED, IORING_SETUP_TASKRUN_FLAG,
};

// ====================
// 許可オペコードリスト
// ====================

/// リバースプロキシが使用する io_uring オペコード一覧
///
/// F-59: `IORING_OP_SENDMSG` を追加。ヘッダ + ボディの不連続バッファを 1 SQE / 1 CQE の
/// scatter-gather 送信（ゼロコピー）で送出するために使用する。セキュリティサーフェスの
/// 拡大（restriction 許可リスト +1）は、レスポンス送出ホットパスの syscall/SQE 半減の
/// 利得を優先して許容する（`docs/backlog/features/F-59` 参照）。
///
/// F-124/F-129: HTTP/3 UDP 受信に `IORING_OP_RECVMSG` を追加。
///
/// F-130 C1: `IORING_OP_RECVMSG`（受信）/`IORING_OP_SENDMSG`（送信）を **パイプライン化**して
/// libc `recvmmsg`/`sendmmsg` をホットパスから排除した（`runtime::uring::udp_recv` /
/// `udp_send`）。
///
/// F-130 C2: 真の `IORING_RECV_MULTISHOT` + provided buffer ring（`runtime::uring::udp_recv::
/// MultishotUdpRecv`）を追加。`IORING_OP_RECVMSG` は既に許可済みで、buffer ring の登録
/// （`IORING_REGISTER_PBUF_RING` / `IORING_UNREGISTER_PBUF_RING`）は SQE オペコードではなく
/// `io_uring_register` 側の register 操作のため、ここ（SQE 許可リスト）への追加は不要
/// （許可は `ring.rs::apply_restrictions` 側で行う）。`IORING_OP_PROVIDE_BUFFERS` /
/// `REMOVE_BUFFERS`（旧来の legacy provided buffers 用 SQE オペコード）は使わないため
/// 引き続き許可リストに含めない。
pub const PROXY_ALLOWED_OPCODES: &[u8] = &[
    IORING_OP_NOP,
    IORING_OP_POLL_ADD,
    IORING_OP_POLL_REMOVE,
    IORING_OP_TIMEOUT,
    IORING_OP_ACCEPT,
    IORING_OP_ASYNC_CANCEL,
    IORING_OP_CONNECT,
    IORING_OP_RECV,
    IORING_OP_SEND,
    IORING_OP_SENDMSG,
    IORING_OP_RECVMSG,
    IORING_OP_CLOSE,
    IORING_OP_SPLICE,
];

// ====================
// Op 完了状態
// ====================

/// io_uring 操作の完了状態
#[derive(Debug)]
pub enum OpResult {
    /// 完了していない
    Pending,
    /// 完了（res は CQE.res）
    Done(i32),
}

/// ドロップされた in-flight op の後始末ガード（F-46: 確保不要の `Noop` を追加）。
///
/// io_uring に提出済みで未完了の op を持つ Future がドロップされた場合、カーネルはまだ
/// バッファ（accept の addr、read/write のデータ領域）を参照し続けている可能性があるため、
/// 即座に解放すると use-after-free になる。ガードはそれら所有リソースを保持し、op の完了
/// またはキャンセルの CQE 到着時に呼ばれて後始末（バッファ解放、accept で得た fd の
/// クローズ等）を行う。引数は CQE.res。
///
/// カーネルが参照するリソースを持たない op（TIMEOUT 等）は `Noop` を使い、
/// detach ごとのクロージャ確保を避ける。
pub enum OpGuard {
    /// 後始末不要（カーネル参照リソースなし）。
    Noop,
    /// 後始末クロージャ（バッファ・fd 等を保持）。
    Cleanup(Box<dyn FnOnce(i32)>),
}

impl OpGuard {
    /// ガードを実行する（`Noop` は何もしない）。
    #[inline]
    fn run(self, res: i32) {
        if let OpGuard::Cleanup(f) = self {
            f(res);
        }
    }
}

/// ASYNC_CANCEL op 自身の user_data に使うセンチネル。
/// パックすると index = u32::MAX となり、スロット数が u32::MAX に達しない限り
/// 実スロットと衝突せず `on_cqe` で自然に無視される。
const CANCEL_SENTINEL_USER_DATA: u64 = u64::MAX;

// ====================
// OP_TABLE（スラブ、F-46）
// ====================
//
// F-37 までは Fibonacci ハッシュの `HashMap` だったが、`user_data` に
// **スロット index（下位 32bit）+ 世代（上位 32bit）** をパックした純粋な配列インデックスへ
// 置換し、per-op のハッシュ計算・probe を排除する。detach ガードの意味論（B-07 の UAF 対策:
// キャンセル済み op の CQE を世代不一致で無視する）は世代カウンタがそのまま担う。
//
// - `user_data = 0` は無効 ID（世代は 1 始まりのため実スロットと一致しない）。Future の
//   フィールド初期値 `user_data: 0` が誤って実 op を参照する事故を型レベルでなく値レベルで防ぐ。
// - スロット解放時に世代を +1 し（0 は飛ばす）、stale な CQE / Waker / detach を弾く。

/// 事前確保する in-flight op スロット数（典型的な同時 in-flight op 数を見込む）。
const OP_TABLE_PREALLOC: usize = 256;

/// 実行器が SQE を提出する間隔（タスクの poll の回数）。提出の本体は park の `submit_and_wait` で、これは
/// タスクが自分を起こし続けて park へ戻らないときの保険（F-300）。周回の途中の提出は費用になる（束ねるほど
/// 相手の起床がまとまる。8 回ごとだと 30% 遅い）ので、普段の周回の長さより十分大きくする。
pub(crate) const SUBMIT_INTERVAL: u32 = 1024;

/// Multishot op の完了キュー（F-124: `IORING_RECV_MULTISHOT`）。
///
/// 同一 user_data に対して複数 CQE が届くため、`(res, flags)` を FIFO で溜め、
/// `F_MORE` が落ちるか負の res で終端するまでスロットを解放しない。
struct MultishotQueue {
    /// 未消費 CQE（res, flags）。
    queue: std::collections::VecDeque<(i32, u32)>,
    /// multishot アームが終了したか（再 arm が必要）。
    finished: bool,
}

/// op スロットの状態。
enum OpSlotState {
    /// 空きスロット（free-list に登録済み）。
    Free,
    /// Future 生存中の op（単発）。
    Active {
        result: OpResult,
        waker: Option<Waker>,
    },
    /// Future 生存中の multishot op（複数 CQE）。
    MultishotActive {
        ms: MultishotQueue,
        waker: Option<Waker>,
    },
    /// Future がドロップされ detach された op（完了/キャンセルの CQE 待ち）。
    Detached(OpGuard),
}

/// op スラブのスロット。
struct OpSlot {
    /// 世代カウンタ（1 始まり。解放ごとに +1、0 は飛ばす）。
    generation: u32,
    state: OpSlotState,
}

/// user_data へ (index, generation) をパックする。
#[inline]
fn pack_op(index: u32, generation: u32) -> u64 {
    ((generation as u64) << 32) | index as u64
}

/// user_data から (index, generation) を取り出す。
#[inline]
fn unpack_op(user_data: u64) -> (u32, u32) {
    (user_data as u32, (user_data >> 32) as u32)
}

/// スレッドローカルな操作テーブル（スラブ + free-list）
struct OpTable {
    slots: Vec<OpSlot>,
    free: Vec<u32>,
}

/// B-729: 表はスレッドの終わりのスレッドローカルの破棄で落ちる。そのとき切り離した op（完了を待つガード）が残って
/// いれば、ガードは解放せずに漏らす（リングがまだ生きていればカーネルはバッファへ書き得る。B-223 の
/// `leak_detached_guards` と同じ）。`shutdown_tasks` の後なら残っていない。破棄の順でプールなどの値が表より先に
/// 落ち、その中の Future が切り離した op がここに残る
impl Drop for OpTable {
    fn drop(&mut self) {
        self.leak_detached_guards();
    }
}

impl OpTable {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(OP_TABLE_PREALLOC);
        let mut free = Vec::with_capacity(OP_TABLE_PREALLOC);
        for i in 0..OP_TABLE_PREALLOC as u32 {
            slots.push(OpSlot {
                generation: 1,
                state: OpSlotState::Free,
            });
            free.push(i);
        }
        Self { slots, free }
    }

    /// 空きスロット index を確保する（状態は呼び出し側が設定）。
    fn alloc_index(&mut self) -> u32 {
        match self.free.pop() {
            Some(i) => i,
            None => {
                let i = self.slots.len() as u32;
                self.slots.push(OpSlot {
                    generation: 1,
                    state: OpSlotState::Free,
                });
                i
            }
        }
    }

    /// スロットを確保して user_data（index + 世代パック）を返す。
    fn alloc(&mut self) -> u64 {
        let index = self.alloc_index();
        let slot = &mut self.slots[index as usize];
        slot.state = OpSlotState::Active {
            result: OpResult::Pending,
            waker: None,
        };
        pack_op(index, slot.generation)
    }

    /// Multishot 用スロットを確保する（F-124）。
    fn alloc_multishot(&mut self) -> u64 {
        let index = self.alloc_index();
        let slot = &mut self.slots[index as usize];
        slot.state = OpSlotState::MultishotActive {
            ms: MultishotQueue {
                queue: std::collections::VecDeque::with_capacity(64),
                finished: false,
            },
            waker: None,
        };
        pack_op(index, slot.generation)
    }

    /// user_data を検証して現世代のスロット index を返す（不一致 = stale は None）。
    #[inline]
    fn resolve(&self, user_data: u64) -> Option<usize> {
        let (index, generation) = unpack_op(user_data);
        let slot = self.slots.get(index as usize)?;
        if slot.generation != generation {
            return None;
        }
        Some(index as usize)
    }

    /// スロットを解放する（世代 +1 で stale 参照を無効化し free-list へ返す）。
    fn free_slot(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        slot.generation = slot.generation.wrapping_add(1);
        if slot.generation == 0 {
            slot.generation = 1; // 0 は「無効 ID」用に予約
        }
        slot.state = OpSlotState::Free;
        self.free.push(index as u32);
    }

    /// Waker を設定する
    fn set_waker(&mut self, user_data: u64, waker: Waker) {
        if let Some(i) = self.resolve(user_data) {
            match &mut self.slots[i].state {
                OpSlotState::Active { waker: w, .. }
                | OpSlotState::MultishotActive { waker: w, .. } => {
                    *w = Some(waker);
                }
                _ => {}
            }
        }
    }

    /// CQE を処理して対応する Waker を wake する（detach 済みの op のガードはその場で走らせる。fuzz のモデル・試験用）
    #[cfg(test)]
    fn on_cqe(&mut self, cqe: &IoUringCqe) -> bool {
        let (handled, guard) = self.on_cqe_take_guard(cqe);
        if let Some((guard, res)) = guard {
            guard.run(res);
        }
        handled
    }

    /// CQE を処理して対応する Waker を wake する。detach 済みの op が終わったら、そのガードを返す
    /// （B-224: 呼び出し側は RING・OP_TABLE の借用を手放してから走らせる。ガードの閉包は with_ring・alloc_op を
    /// 呼び得るので、consume_cqes の中で走らせると RefCell の二重借用で panic していた）。
    fn on_cqe_take_guard(&mut self, cqe: &IoUringCqe) -> (bool, Option<(OpGuard, i32)>) {
        use crate::runtime::ring::IORING_CQE_F_MORE;

        let Some(i) = self.resolve(cqe.user_data) else {
            // 未知/stale な user_data（ASYNC_CANCEL 自身の CQE 等）→ 無視。
            return (false, None);
        };
        match &mut self.slots[i].state {
            OpSlotState::Active { result, waker } => {
                *result = OpResult::Done(cqe.res);
                if let Some(w) = waker.take() {
                    w.wake();
                }
                (true, None)
            }
            OpSlotState::MultishotActive { ms, waker } => {
                // Multishot: キューへ積み、F_MORE 無し or エラーで終端。スロットは take まで残す。
                ms.queue.push_back((cqe.res, cqe.flags));
                if cqe.res < 0 || (cqe.flags & IORING_CQE_F_MORE) == 0 {
                    ms.finished = true;
                }
                if let Some(w) = waker.take() {
                    w.wake();
                }
                (true, None)
            }
            OpSlotState::Detached(_) => {
                // detach 済み op が完了/キャンセルした。ここで初めてバッファ解放・fd クローズを行う。
                // Multishot で F_MORE 付きの中間 CQE が来ても Detached では毎回ガードを走らせない
                // （最終 CQE / cancel で 1 回）。F_MORE 中間はスロットを残す。
                if (cqe.flags & IORING_CQE_F_MORE) != 0 && cqe.res >= 0 {
                    return (true, None);
                }
                let state = std::mem::replace(&mut self.slots[i].state, OpSlotState::Free);
                self.free_slot(i);
                match state {
                    OpSlotState::Detached(guard) => (true, Some((guard, cqe.res))),
                    _ => (true, None),
                }
            }
            OpSlotState::Free => (false, None),
        }
    }

    /// in-flight op を detach する（既に終わっていた op のガードはその場で走らせる。テスト用）。
    #[cfg(test)]
    fn detach(&mut self, user_data: u64, guard: OpGuard) -> bool {
        let (should_cancel, run) = self.detach_take_guard(user_data, guard);
        if let Some((guard, res)) = run {
            guard.run(res);
        }
        should_cancel
    }

    /// in-flight op を detach する。既に終わっていた op のガードは走らせずに返す（呼び出し側が
    /// OP_TABLE の借用を手放してから走らせる。F-279: on_cqe_take_guard と同じく、ガードの閉包が
    /// alloc_op・detach_op を呼んでも二重借用にならないように）。
    ///
    /// 戻り値の bool が true の場合、呼び出し側は ASYNC_CANCEL を投げてカーネルに早期キャンセルを
    /// 依頼する（accept のように放置すると次の接続を奪う op のため）。
    fn detach_take_guard(
        &mut self,
        user_data: u64,
        guard: OpGuard,
    ) -> (bool, Option<(OpGuard, i32)>) {
        let Some(i) = self.resolve(user_data) else {
            // 既に take 済み（Future が正常完了して結果を取り出した）等。カーネルはもう
            // バッファを触らないので、ガードは呼ばずに破棄する（accept fd は引き取り済み）。
            return (false, None);
        };
        match &self.slots[i].state {
            OpSlotState::Active {
                result: OpResult::Done(res),
                ..
            } => {
                // 既に完了済み（CQE 到着済みだが take されていない）。即座に後始末。
                let res = *res;
                self.free_slot(i);
                (false, Some((guard, res)))
            }
            OpSlotState::Active {
                result: OpResult::Pending,
                ..
            } => {
                // 未完了。ガードを保持して完了/キャンセルの CQE を待つ。
                self.slots[i].state = OpSlotState::Detached(guard);
                (true, None)
            }
            OpSlotState::MultishotActive { ms, .. } => {
                if ms.finished && ms.queue.is_empty() {
                    // 既に終端済みで未消費なし → 即後始末。
                    self.free_slot(i);
                    (false, Some((guard, 0)))
                } else {
                    // 進行中 or 未消費あり。キャンセルしてガードで延命。
                    self.slots[i].state = OpSlotState::Detached(guard);
                    (true, None)
                }
            }
            _ => (false, None),
        }
    }

    /// 操作の結果を取得し、スロットを解放する
    fn take_result(&mut self, user_data: u64) -> Option<i32> {
        let i = self.resolve(user_data)?;
        if let OpSlotState::Active {
            result: OpResult::Done(res),
            ..
        } = self.slots[i].state
        {
            self.free_slot(i);
            return Some(res);
        }
        None
    }

    /// Multishot CQE を 1 件取り出す（スロットは finished かつ空になるまで残す）。
    ///
    /// 戻り値: `Some((res, flags))` / キュー空で未終端なら `None`（Pending）/
    /// 終端かつ空なら `Some` ではなくスロット解放して呼び出し側へ終端を示すため
    /// `take_multishot` は `(Option<(i32,u32)>, finished)` を返す。
    fn take_multishot(&mut self, user_data: u64) -> (Option<(i32, u32)>, bool) {
        let Some(i) = self.resolve(user_data) else {
            return (None, true);
        };
        match &mut self.slots[i].state {
            OpSlotState::MultishotActive { ms, .. } => {
                let item = ms.queue.pop_front();
                let finished = ms.finished;
                if finished && ms.queue.is_empty() {
                    self.free_slot(i);
                }
                (item, finished)
            }
            _ => (None, true),
        }
    }

    /// 操作の結果を取得する（スロットを解放しない）
    fn peek_result(&self, user_data: u64) -> Option<i32> {
        let i = self.resolve(user_data)?;
        if let OpSlotState::Active {
            result: OpResult::Done(res),
            ..
        } = self.slots[i].state
        {
            return Some(res);
        }
        None
    }

    /// 操作を削除する（結果を待たずスロットを解放する。SQE 提出失敗時等）
    fn remove(&mut self, user_data: u64) {
        if let Some(i) = self.resolve(user_data) {
            self.free_slot(i);
        }
    }

    /// 未完了のまま残った detach 済みの op のガードを、走らせずに捨てる（解放しない）。返り値は件数。
    ///
    /// B-223（RT-04）: shutdown の drain の期限を過ぎても CQE が来ていない op は、スレッドを抜けた後の
    /// OP_TABLE の破棄でガード（カーネルが書き得るバッファを持つ）が解放され、リングを閉じたときのカーネル側の
    /// 非同期のキャンセルが解放済みのメモリへ書き得た。終了時に一度だけなので、意図的に漏らす。
    fn leak_detached_guards(&mut self) -> usize {
        let mut n = 0;
        for slot in self.slots.iter_mut() {
            if matches!(slot.state, OpSlotState::Detached(_)) {
                if let OpSlotState::Detached(guard) =
                    std::mem::replace(&mut slot.state, OpSlotState::Free)
                {
                    std::mem::forget(guard);
                    n += 1;
                }
            }
        }
        n
    }

    /// 完了待ちの op（カーネルがバッファ等を参照し得る）が残っているか（B-118 のシャットダウン用）。
    fn has_pending_ops(&self) -> bool {
        self.slots
            .iter()
            .any(|s| !matches!(s.state, OpSlotState::Free))
    }

    /// 全スロットが解放済みか（F-84 ファジング・テストの不変条件検査用）。
    fn all_slots_free(&self) -> bool {
        self.free.len() == self.slots.len()
            && self
                .slots
                .iter()
                .all(|s| matches!(s.state, OpSlotState::Free))
    }
}

// ====================
// F-84: 擬似 CQE 注入ファジングドライバ（ホットパス外）
// ====================

/// ファジング駆動用の no-op Waker（wake 経路を通すことのみが目的）。
fn fuzz_noop_waker() -> Waker {
    fn clone(data: *const ()) -> RawWaker {
        RawWaker::new(data, &NOOP_VTABLE)
    }
    fn noop(_data: *const ()) {}
    static NOOP_VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: data は未使用の null。全 vtable 関数が副作用なしで契約を満たす。
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &NOOP_VTABLE)) }
}

/// F-84: Fuzzer が生成したバイト列を「op テーブル操作列 + 擬似 CQE」として解釈し、
/// 実リング（カーネル）を介さずに executor の完了ディスパッチ経路を駆動する。
///
/// 異常な `res` 値（負のエラーコード・想定外サイズ）、`user_data` の不整合（偽造・
/// stale 世代・センチネル衝突）、完了順序の逆転・重複到着を大量生成し、次の不変条件を
/// 検査する（違反は assert 失敗 = ファザーがクラッシュとして報告）:
///
/// 1. 任意の操作列で panic しない。
/// 2. detach ガードは **高々 1 回** しか実行されない（2 回 = 二重解放相当）。
/// 3. detach 時点で未完了（pending）だったガードは、遅延 CQE の到着で **ちょうど 1 回**
///    実行される（0 回 = カーネル参照バッファのリーク相当、B-07 の意味論）。
/// 4. 全 CQE 処理後にスロットがリークしない（alloc された op は必ず解放経路に到達する）。
///
/// 実カーネルの SQE 提出・restriction 検証は対象外（F-86 の syscall フォールト注入と
/// F-87 の実リング統合テストが補完する）。
pub(crate) fn fuzz_op_table_sequence(data: &[u8]) {
    /// 操作列の上限（スロット数爆発とファジングの時間超過を防ぐ）。
    const MAX_OPS: usize = 1024;
    /// 同時追跡する op の上限。
    const MAX_TRACKED: usize = 256;

    // 本番と同じく OP_TABLE は RefCell の中に置き、ガードは借用を手放してから走らせる
    // （F-279: ガードがテーブルを再入する B-224 の型の不具合を検出する。下の `deliver`・`detach`）。
    let table = Rc::new(RefCell::new(OpTable::new()));
    let deliver = |cqe: IoUringCqe| {
        let run = table.borrow_mut().on_cqe_take_guard(&cqe).1;
        if let Some((guard, res)) = run {
            guard.run(res);
        }
    };
    // alloc 済み op の user_data と「detach 済みか」（実コードでは Future ドロップ後に
    // 所有者が take/remove を呼ぶ経路は存在しないため、detach 済み id への remove は
    // 発行しない = 実際の呼び出し契約をモデル化する）。
    let mut tracked: Vec<(u64, bool)> = Vec::new();
    // detach ガードの実行回数カウンタと「detach 時点で pending だったか」。
    let mut guards: Vec<(Rc<std::cell::Cell<u32>>, bool)> = Vec::new();

    let mut cursor = 0usize;
    let mut next = |n: usize| -> Option<&[u8]> {
        let end = cursor.checked_add(n)?;
        let s = data.get(cursor..end)?;
        cursor = end;
        Some(s)
    };

    for _ in 0..MAX_OPS {
        let Some(op) = next(1) else { break };
        match op[0] % 8 {
            // alloc: 新しい op スロットを確保
            0 => {
                if tracked.len() < MAX_TRACKED {
                    tracked.push((table.borrow_mut().alloc(), false));
                }
            }
            // 追跡中 id への CQE 配送（res は任意の i32 = 負のエラーコード・巨大サイズ等）
            1 => {
                let Some(b) = next(5) else { break };
                if !tracked.is_empty() {
                    let (ud, _) = tracked[b[0] as usize % tracked.len()];
                    let res = i32::from_le_bytes([b[1], b[2], b[3], b[4]]);
                    deliver(IoUringCqe {
                        user_data: ud,
                        res,
                        flags: 0,
                    });
                }
            }
            // 偽造 user_data への CQE 配送（無効 index・stale 世代・センチネル等）
            2 => {
                let Some(b) = next(8) else { break };
                let ud = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                deliver(IoUringCqe {
                    user_data: ud,
                    res: -22, // EINVAL
                    flags: 0,
                });
            }
            // detach（Future ドロップの模擬。ガード実行回数を数える）
            3 => {
                let Some(b) = next(1) else { break };
                if !tracked.is_empty() {
                    let i = b[0] as usize % tracked.len();
                    let (ud, _) = tracked[i];
                    let counter = Rc::new(std::cell::Cell::new(0u32));
                    let c = counter.clone();
                    // ガードは走るときにテーブルを再入する（実際のガードが alloc_op・with_ring を呼ぶ場合の模擬）。
                    // 借用中に走らせると try_borrow_mut が失敗する。
                    let weak = Rc::downgrade(&table);
                    let (was_pending, run) = table.borrow_mut().detach_take_guard(
                        ud,
                        OpGuard::Cleanup(Box::new(move |_res| {
                            c.set(c.get() + 1);
                            if let Some(t) = weak.upgrade() {
                                let mut t = t
                                    .try_borrow_mut()
                                    .expect("detach guard ran while the op table was borrowed");
                                let id = t.alloc();
                                t.remove(id);
                            }
                        })),
                    );
                    if let Some((guard, res)) = run {
                        guard.run(res);
                    }
                    assert!(
                        counter.get() <= 1,
                        "detach guard ran {} times synchronously",
                        counter.get()
                    );
                    guards.push((counter, was_pending));
                    tracked[i].1 = true;
                }
            }
            // take_result（完了結果の取り出し = 正常完了経路）
            4 => {
                let Some(b) = next(1) else { break };
                if !tracked.is_empty() {
                    let (ud, _) = tracked[b[0] as usize % tracked.len()];
                    let _ = table.borrow_mut().take_result(ud);
                }
            }
            // peek_result（非破壊参照）
            5 => {
                let Some(b) = next(1) else { break };
                if !tracked.is_empty() {
                    let (ud, _) = tracked[b[0] as usize % tracked.len()];
                    let _ = table.borrow().peek_result(ud);
                }
            }
            // remove（SQE 提出失敗の模擬。detach 済み id には所有者がいないため発行しない）
            6 => {
                let Some(b) = next(1) else { break };
                if !tracked.is_empty() {
                    let i = b[0] as usize % tracked.len();
                    let (ud, detached) = tracked[i];
                    if !detached {
                        table.borrow_mut().remove(ud);
                    }
                }
            }
            // set_waker（wake 経路の駆動）
            7 => {
                let Some(b) = next(1) else { break };
                if !tracked.is_empty() {
                    let (ud, _) = tracked[b[0] as usize % tracked.len()];
                    table.borrow_mut().set_waker(ud, fuzz_noop_waker());
                }
            }
            _ => unreachable!(),
        }
    }

    // 遅延 CQE フラッシュ: カーネルから遅れて到着する完了/キャンセル CQE を全 id へ配送する
    // （解放済み id へは stale として無視されることも同時に検査される）。
    for &(ud, _) in &tracked {
        deliver(IoUringCqe {
            user_data: ud,
            res: -125, // ECANCELED
            flags: 0,
        });
    }
    // 未回収の完了結果を取り出してスロットを解放する（正常系の後始末）。
    for &(ud, _) in &tracked {
        let _ = table.borrow_mut().take_result(ud);
    }

    // 不変条件 2・3: ガードは高々 1 回、pending detach はちょうど 1 回。
    for (counter, was_pending) in &guards {
        let runs = counter.get();
        assert!(runs <= 1, "detach guard must run at most once, ran {runs}");
        if *was_pending {
            assert_eq!(
                runs, 1,
                "pending detach guard must run exactly once after late CQE (leak otherwise)"
            );
        }
    }

    // 不変条件 4: 全スロット解放済み（リークなし）。
    let table = table.borrow();
    assert!(
        table.all_slots_free(),
        "op table slot leak: {} slots, {} free",
        table.slots.len(),
        table.free.len()
    );
}

// ====================
// スレッドローカルな実行コンテキスト
// ====================

thread_local! {
    /// スレッドローカルな io_uring リング
    pub(crate) static RING: RefCell<Option<IoUring>> = const { RefCell::new(None) };

    /// スレッドローカルな操作テーブル
    pub(crate) static OP_TABLE: RefCell<OpTable> = RefCell::new(OpTable::new());

    /// B-72: 現在カーネルへアーム中の唯一の `IORING_OP_TIMEOUT`。
    ///
    /// `runtime::uring::timer` はユーザ空間のデッドラインヒープのみを管理し、カーネルへは
    /// 一切 SQE を出さない。`wait_for_completions` が park 直前に、ヒープの最近接デッドライン
    /// （`timer::next_deadline()`）に対して**このスレッドで高々 1 本だけ** TIMEOUT をアームする。
    static ARMED_TIMER: RefCell<Option<ArmedTimer>> = const { RefCell::new(None) };

    /// アーム中 TIMEOUT の SQE が `addr` で指す timespec の実体。
    ///
    /// **スレッド生存期間中ずっと同じアドレスに置く**（`Option` に入れて drop させない）。
    /// 再アーム時に古いレコード（`ArmedTimer`）を drop する設計にすると、直前の
    /// `submit_and_wait` がエラーを返して SQE が未提出のまま SQ リングに残っていた場合に、
    /// その SQE が解放済みアドレスを指すダングリングポインタになる（submit エラーは稀だが
    /// 通常経路であり得る）。値の上書きは無害（未提出の古い SQE が新しい期限を使うだけで、
    /// どのみち新しい `D_min` 以下の期限になる）。
    static ARMED_TIMER_TS: RefCell<KernelTimespec> =
        const { RefCell::new(KernelTimespec { tv_sec: 0, tv_nsec: 0 }) };
}

/// アーム中のカーネル `IORING_OP_TIMEOUT` の記録。
///
/// timespec 本体は `ARMED_TIMER_TS`（専用スレッドローカル、drop されない）に置く。
/// この構造体自体を drop しても、カーネルが参照し得るアドレスは無効化されない。
struct ArmedTimer {
    user_data: u64,
    deadline: Instant,
}

/// スレッドローカルな io_uring リングを初期化する
pub fn init_ring(entries: u32, flags: u32) -> std::io::Result<()> {
    // IORING_REGISTER_RESTRICTIONS は IORING_SETUP_R_DISABLED 付きで生成した無効状態の
    // リングにのみ適用できる。「生成（R_DISABLED）→ 制限登録 → ENABLE_RINGS で有効化」の
    // 順で行う。R_DISABLED 自体が未対応の古いカーネル（<5.10）では制限なしの通常リングへ
    // フォールバックする。
    //
    // F-300: リングはスレッドごとで、完了は park の `io_uring_enter` で受け取るので、完了のたびに割り込ませる
    // （IPI）必要が無い。未対応のカーネル（<5.19）と SQPOLL では EINVAL になるので付けずに作り直す。
    // B-610: `TASKRUN_FLAG` は `COOP_TASKRUN` と同じ版で入り、同じ条件で断られるので組で付ける（park しない刈り取り
    // `reap_ready` が、処理を待つ完了があるときだけカーネルへ入れるように）。
    let ring = match IoUring::new(
        entries,
        flags | IORING_SETUP_R_DISABLED | IORING_SETUP_COOP_TASKRUN | IORING_SETUP_TASKRUN_FLAG,
    )
    .or_else(|_| IoUring::new(entries, flags | IORING_SETUP_R_DISABLED))
    {
        Ok(ring) => {
            match ring.apply_restrictions(PROXY_ALLOWED_OPCODES) {
                Ok(()) => {
                    // 制限適用後は ENABLE_RINGS を呼ばないと SQE が一切処理されない。
                    ring.enable_rings()?;
                    ftlog::debug!(
                        "io_uring restrictions applied ({} opcodes allowed)",
                        PROXY_ALLOWED_OPCODES.len()
                    );
                }
                Err(e) => {
                    // 制限が未対応でも R_DISABLED で生成した以上は有効化が必須。
                    ftlog::debug!("io_uring restrictions not applied: {}", e);
                    ring.enable_rings()?;
                }
            }
            ring
        }
        Err(e) => {
            // R_DISABLED 未対応カーネル: 制限なしで通常生成にフォールバック。
            ftlog::debug!(
                "io_uring R_DISABLED unsupported ({}); creating ring without restrictions",
                e
            );
            IoUring::new(entries, flags)?
        }
    };

    RING.with(|r| {
        *r.borrow_mut() = Some(ring);
    });
    Ok(())
}

/// このスレッドに io_uring リングが初期化済みか判定する。
///
/// FS オフロード（F-29）が、リングのあるワーカースレッドでは eventfd ベースの非同期待機を、
/// リングの無いコンテキスト（単体テスト等）では同期インライン実行をするための分岐に使う。
pub fn has_ring() -> bool {
    // B-729: drop（`tokio::net` の `IoSourceRef` 等）からも呼ばれ、スレッドの終わりの破棄の中では `RING` が先に
    // 破棄されていることがある（破棄済みならリングは無い）
    RING.try_with(|r| r.borrow().is_some()).unwrap_or(false)
}

/// リングがあればクロージャを実行する（B-729: drop の経路用。スレッドの終わりの破棄で `RING` が先に破棄されていたら、
/// あるいはリングが無ければ `None`）。リングを閉じるとカーネルが残った op を取り消すので、取り消しや無効化は要らない
#[inline]
pub(crate) fn try_with_ring<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut IoUring) -> R,
{
    RING.try_with(|r| r.borrow_mut().as_mut().map(f))
        .ok()
        .flatten()
}

/// このスレッドのリングと op テーブルが両方とも使えるか（B-729: スレッドの終わりの破棄の中の drop が、完了を待つ・
/// 回収する前に確かめる。破棄は 1 つずつ順に進むので、drop の最初に確かめれば drop の間は変わらない）。
/// 使うのは `udp_send::SendBatch` の drop だけなので、`udp_send` と同じ http3 ゲート
#[cfg(feature = "http3")]
pub(crate) fn ring_alive() -> bool {
    OP_TABLE.try_with(|_| ()).is_ok() && has_ring()
}

/// スレッドローカルな io_uring リングを取得してクロージャを実行
pub fn with_ring<F, R>(f: F) -> R
where
    F: FnOnce(&mut IoUring) -> R,
{
    RING.with(|r| {
        let mut borrow = r.borrow_mut();
        let ring = borrow
            .as_mut()
            .expect("io_uring ring not initialized for this thread");
        f(ring)
    })
}

/// 操作スロットを確保し、SQE に設定する user_data を返す（F-46: スラブ）。
///
/// 返り値は「スロット index + 世代」のパック。スレッドローカルのため一意性は
/// スレッド内で足りる（リング `RING` と `OP_TABLE` はともにスレッドローカルで、
/// SQE を提出したスレッドへ CQE が戻る）。`0` は無効 ID（どのスロットとも一致しない）。
#[inline]
pub fn alloc_op() -> u64 {
    OP_TABLE.with(|t| t.borrow_mut().alloc())
}

/// Multishot 用スロットを確保する（F-124 で土台を用意し、F-130 C2 で使用開始:
/// `IORING_RECV_MULTISHOT` + provided buffer ring、`runtime::uring::udp_recv::MultishotUdpRecv`）。
///
/// 同一 user_data に複数 CQE が届き、`take_multishot_cqe` で 1 件ずつ取り出す。
#[inline]
pub fn alloc_multishot_op() -> u64 {
    OP_TABLE.with(|t| t.borrow_mut().alloc_multishot())
}

/// Multishot CQE を 1 件取り出す（F-130 C2: `MultishotUdpRecv` が使用）。
///
/// 戻り値: `(Some((res, flags)), finished)` / キュー空なら `(None, finished)`。
/// `finished && item.is_none()` のときスロットは解放済みで、呼び出し側は再 arm する。
#[inline]
pub fn take_multishot_cqe(user_data: u64) -> (Option<(i32, u32)>, bool) {
    OP_TABLE.with(|t| t.borrow_mut().take_multishot(user_data))
}

/// 操作の Waker を設定する
pub fn set_op_waker(user_data: u64, waker: Waker) {
    OP_TABLE.with(|t| {
        t.borrow_mut().set_waker(user_data, waker);
    });
}

/// CQE を処理して対応する Future を wake する
pub fn process_cqe(cqe: &IoUringCqe) {
    let guard = OP_TABLE.with(|t| t.borrow_mut().on_cqe_take_guard(cqe).1);
    if let Some(g) = guard {
        // B-224: RING の借用（consume_cqes の中）を手放した後で走らせる。B-729: スレッドの終わりの破棄の中で
        // `DEFERRED_GUARDS` が先に破棄されていたら、走らせずに落とす（CQE が来たのでカーネルはもうバッファを触らない）
        let _ = DEFERRED_GUARDS.try_with(|d| d.borrow_mut().push(g));
    }
}

thread_local! {
    // B-224: CQE の処理中に終わった detach 済みの op のガード。poll_completions が consume_cqes の後に走らせる。
    static DEFERRED_GUARDS: RefCell<Vec<(OpGuard, i32)>> = const { RefCell::new(Vec::new()) };
}

/// consume_cqes の中で溜めたガードを走らせる（RING・OP_TABLE を借りていない所で呼ぶ）。
#[inline]
fn run_deferred_guards() {
    if DEFERRED_GUARDS
        .try_with(|d| d.borrow().is_empty())
        .unwrap_or(true)
    {
        return;
    }
    // ガードが更に op を detach しても（その CQE は次の poll で来る）借用が重ならないよう取り出してから走らせる
    let guards = DEFERRED_GUARDS
        .try_with(|d| std::mem::take(&mut *d.borrow_mut()))
        .unwrap_or_default();
    for (guard, res) in guards {
        guard.run(res);
    }
}

/// 操作の結果を取得して削除する
pub fn take_op_result(user_data: u64) -> Option<i32> {
    OP_TABLE.with(|t| t.borrow_mut().take_result(user_data))
}

/// 操作の結果を参照する（削除しない）
pub fn peek_op_result(user_data: u64) -> Option<i32> {
    OP_TABLE.with(|t| t.borrow().peek_result(user_data))
}

/// 操作を削除する
pub fn remove_op(user_data: u64) {
    OP_TABLE.with(|t| t.borrow_mut().remove(user_data));
}

/// in-flight op を detach し、必要なら ASYNC_CANCEL を投げる。
///
/// 提出済み・未完了の op を持つ Future がドロップされたときに呼ぶ。`guard` はカーネルが
/// 参照中のバッファ等を保持し、op の完了/キャンセル時に後始末（バッファ解放・accept fd の
/// クローズ等）を行う。これにより「タイムアウト等で in-flight Future を drop した際に
/// カーネルが参照中のメモリを解放してしまう use-after-free」や「孤立した accept が後続の
/// 接続を奪って捨ててしまう問題」を防ぐ。
///
/// B-729: Future はスレッドの終わりのスレッドローカルの破棄の中で落とされることがある（プール・タスクの列に残った
/// 値の中の Future）。`OP_TABLE` が先に破棄されていたら、ガードは漏らす（カーネルがまだ書き得るバッファを持つので
/// 解放しない。B-223 と同じ。`ManuallyDrop` に包んで閉包へ渡すので、`try_with` が閉包を呼ばずに落としても中身は
/// 落ちない）。取り消しと未提出の SQE の無効化は、リングが残っていれば続けて行う
pub fn detach_op(user_data: u64, guard: OpGuard) {
    let guard = std::mem::ManuallyDrop::new(guard);
    let (should_cancel, run) = OP_TABLE
        .try_with(move |t| {
            t.borrow_mut()
                .detach_take_guard(user_data, std::mem::ManuallyDrop::into_inner(guard))
        })
        .unwrap_or((true, None));
    if let Some((guard, res)) = run {
        guard.run(res);
    }
    if should_cancel {
        submit_cancel(user_data);
        // 持ち主はこの後で fd を閉じ、その番号は他のスレッドの接続が受け取り得る。提出が通らずに SQE が残っていたら
        // （B-242 の一時的なエラー・途中までの提出）、閉じた番号へ届かないように無効にする（B-337）
        let _ = try_with_ring(|ring| {
            if ring.sq_pending() != 0 {
                ring.disarm_pending(user_data);
            }
        });
    }
}

/// in-flight op を detach する（ASYNC_CANCEL は投げない）。
///
/// TIMEOUT のように放置しても自然完了し、副作用（接続の横取り等）がない op 用。
/// キャンセル SQE + 即時 submit のシステムコールを節約する（`timeout()` で内側 Future が
/// 勝つたびに発生するホットパス）。スロットは自然完了の CQE 到着時に解放される。
pub fn detach_op_no_cancel(user_data: u64, guard: OpGuard) {
    // B-729: `detach_op` と同じ（表が先に破棄されていたらガードを漏らす）
    let guard = std::mem::ManuallyDrop::new(guard);
    let (_, run) = OP_TABLE
        .try_with(move |t| {
            t.borrow_mut()
                .detach_take_guard(user_data, std::mem::ManuallyDrop::into_inner(guard))
        })
        .unwrap_or((false, None));
    if let Some((guard, res)) = run {
        guard.run(res);
    }
}

/// in-flight op を取り消す（ASYNC_CANCEL）。op は Future が持ったままで、取り消し（`-ECANCELED`）か
/// 行き違いの完了の CQE を通常どおり受け取る（F-205: 待ちを打ち切っても届いたデータを捨てない）。
pub fn cancel_op(user_data: u64) {
    submit_cancel(user_data);
}

/// 指定した user_data の in-flight op に ASYNC_CANCEL を投げる（ベストエフォート）。
///
/// B-729: drop の経路から呼ばれる。リングが無い・先に破棄された（スレッドの終わり）なら何もしない（リングを閉じると
/// カーネルが残った op を取り消す）
fn submit_cancel(target_user_data: u64) {
    let queued = try_with_ring(|ring| {
        // B-24: SQ 満杯なら提出してスロットを確保してからキャンセル SQE を積む
        //（ベストエフォート。取得できなくても副作用はない）。
        if let Some(sqe) = ring.get_sqe_or_submit() {
            sqe.opcode = IORING_OP_ASYNC_CANCEL;
            sqe.fd = -1;
            // ASYNC_CANCEL は addr フィールドにキャンセル対象 op の user_data を入れる。
            sqe.addr_or_splice_off_in = target_user_data;
            // キャンセル op 自身の CQE はテーブル未登録のため on_cqe で無視される。
            sqe.user_data = CANCEL_SENTINEL_USER_DATA;
        }
    });
    if queued.is_some() {
        let _ = submit_sqes();
    }
}

// ====================
// io_uring イベントループ
// ====================

/// io_uring の CQE を処理する（ノンブロッキング）
///
/// 利用可能な CQE をすべて処理して対応する Future を wake する。
pub fn poll_completions() {
    with_ring(|ring| {
        ring.consume_cqes(|cqe| {
            process_cqe(cqe);
        });
        // F-280: CQ が溢れていたら、カーネルに残った完了を CQ へ移して続けて処理する。park（GETEVENTS 付き）まで
        // 待つと、その間 multishot の受信が終端して再アームに頼ることになる。普段は SQ の flags を 1 回読むだけ
        if ring.cq_overflowed() {
            CQ_OVERFLOW_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ftlog::debug!("io_uring completion queue overflowed; flushing");
            let _ = ring.flush_cq_overflow();
            ring.consume_cqes(|cqe| {
                process_cqe(cqe);
            });
        }
    });
    run_deferred_guards();
}

/// CQ の溢れを検出した回数（全スレッドの合計。`veil_uring_cq_overflow_total`。F-280）
pub static CQ_OVERFLOW_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// io_uring の CQE を処理する（最低 1 件完了まで待機）
///
/// B-72: park 直前にユーザ空間タイマーヒープの最近接デッドラインへ向けてカーネル
/// `IORING_OP_TIMEOUT` を高々 1 本アームし、起床後にその結果を回収してから
/// `timer::fire_expired` で満了分の Waker を起こす。
pub fn wait_for_completions() -> std::io::Result<()> {
    COMPLETION_ROUND.with(|r| r.set(r.get().wrapping_add(1)));
    arm_kernel_timeout_if_needed();

    // F-303: park の時間を測る（ワーカーの使用率。ワーカー以外のスレッドでは何もしない）
    let park_started = crate::active_workers::park_begin();
    let waited = with_ring(|ring| ring.submit_and_wait(1));
    crate::active_workers::park_end(park_started);
    if let Err(e) = waited {
        park_enter_error(e)?;
    }

    poll_completions();
    take_armed_timer_result_if_fired();
    // 起床ごとに 1 回だけ時刻を読み、粗い時計（`coarse_now`）にも使う（F-323）
    let now = timer::refresh_now();
    if timer::has_timers() {
        timer::fire_expired(now);
    }
    Ok(())
}

/// タイマーヒープの最近接デッドラインに対してカーネル `IORING_OP_TIMEOUT` をアームする
/// （B-72）。
///
/// **不変条件**: live なデッドライン `D_min` が存在するとき、アーム中の TIMEOUT の期限は
/// 必ず `D_min` 以下でなければならない（さもないと park が `D_min` を取りこぼして寝過ごす）。
/// そのため「未アーム」または「アーム中の期限が `D_min` より後」の場合にのみ再アームする。
///
/// 旧アーム（あれば）はキャンセルの SQE を投げない。カーネル側で自然完了させ、その CQE は
/// スプリアスな早期起床として無視される（`detach_op_no_cancel` で op テーブルのスロットは
/// 自己解放される。ASYNC_CANCEL 分の syscall を節約しつつ B-72 が問題にした
/// `ctx->timeout_list` の長期居座りは発生しない ＝ 直近で新しい TIMEOUT に置き換わるまでの
/// 短期間しか居座らない）。
fn arm_kernel_timeout_if_needed() {
    let Some(d_min) = timer::next_deadline() else {
        return;
    };

    let needs_rearm = ARMED_TIMER.with(|a| match &*a.borrow() {
        Some(armed) => armed.deadline > d_min,
        None => true,
    });
    if !needs_rearm {
        return;
    }

    if let Some(old) = ARMED_TIMER.with(|a| a.borrow_mut().take()) {
        detach_op_no_cancel(old.user_data, OpGuard::Noop);
    }

    let remaining = d_min.saturating_duration_since(Instant::now());
    let user_data = alloc_op();

    // ARMED_TIMER_TS へ書き込み、借用を終えてからポインタを取り出す（with_ring 呼び出し中に
    // 本セルの借用を保持し続けない。RefCell の実行時借用チェックと、将来この関数へ再入する
    // 経路が増えても panic しない健全性のため）。ARMED_TIMER_TS は drop されないスレッド
    // ローカルなので、このアドレスはスレッドの生存期間中ずっと有効。
    let ts_ptr = ARMED_TIMER_TS.with(|t| {
        let mut t = t.borrow_mut();
        t.tv_sec = remaining.as_secs() as i64;
        t.tv_nsec = remaining.subsec_nanos() as i64;
        &*t as *const KernelTimespec as u64
    });

    ARMED_TIMER.with(|a| {
        *a.borrow_mut() = Some(ArmedTimer {
            user_data,
            deadline: d_min,
        });
    });

    let acquired = with_ring(|ring| {
        if let Some(sqe) = ring.get_sqe_or_submit() {
            sqe.opcode = IORING_OP_TIMEOUT;
            sqe.fd = -1;
            sqe.addr_or_splice_off_in = ts_ptr;
            sqe.len = 1; // 件数
            sqe.user_data = user_data;
            sqe.off_or_addr2 = 0; // 絶対タイムアウトカウント 0 = 相対タイムアウト
            true
        } else {
            false
        }
    });

    if !acquired {
        // B-24: SQ/CQ 枯渇で TIMEOUT SQE を確保できず。次回 park 前の
        // `arm_kernel_timeout_if_needed` 呼び出しで再試行する。
        remove_op(user_data);
        ARMED_TIMER.with(|a| *a.borrow_mut() = None);
    }
}

/// アーム中の TIMEOUT が完了していれば結果を回収してレコードを解放する。
fn take_armed_timer_result_if_fired() {
    let user_data = ARMED_TIMER.with(|a| a.borrow().as_ref().map(|t| t.user_data));
    let Some(user_data) = user_data else {
        return;
    };
    if take_op_result(user_data).is_some() {
        ARMED_TIMER.with(|a| *a.borrow_mut() = None);
    }
}

/// SQE を今すぐ提出する。
///
/// TCP の I/O Future はこれを呼ばない（F-300）。SQE を積むだけにして、park（`submit_and_wait`）と
/// `SUBMIT_INTERVAL` ごとの提出でまとめる。呼ぶのは取り消しと、自分で束ねて積む UDP。
///
/// **未提出の SQE を持ったまま fd を閉じさせない。** カーネルが fd を引くのは提出のときなので、閉じた後に
/// 提出すると、別のスレッドが受け取った同じ番号の接続へ送ってしまう。op を持つ Future の drop は必ず
/// `detach_op` を通り、そこの取り消しが SQ を全部流すので、fd の持ち主が閉じる前に流れている。流せなかった
/// ときは `detach_op` がその SQE の fd を -1 へ書き換える（B-337）。
pub fn submit_sqes() -> std::io::Result<()> {
    match with_ring(|ring| ring.submit()) {
        Ok(_) => Ok(()),
        Err(e) => submit_enter_error(e),
    }
}

thread_local! {
    /// 完了の束を受け取った回数。park（`wait_for_completions`）ごとと、完了を 1 件以上受け取った `reap_ready` ごとに 1 つ
    /// 進む（`offload` の通知の読み捨ての順番を、完了の束ごとに 1 回回す。B-354・B-610）
    static COMPLETION_ROUND: Cell<u64> = const { Cell::new(0) };
    /// `offload` の通知 eventfd を最後に読み捨てた周回
    static NOTIFY_DRAIN_ROUND: Cell<u64> = const { Cell::new(u64::MAX) };
}

/// `offload` の通知 eventfd を今読み捨ててよいかを返す（`true` なら呼び出し側が読み捨てる）。B-354。
///
/// 複数のタスクが同じ fd を POLL_ADD で待つので、まだ SQ にある POLL_ADD のシグナルを読み捨てると、その待機は
/// 次の完了まで眠る。読み捨ての前に SQ を全部カーネルへ渡し、渡せなければ `false` を返す（fd は読めるまま残るので、
/// 次の POLL_ADD がすぐ完了する）。読み捨ては 1 周回に 1 回だけにする（待機者ごとに読むと、N 本の待機で 1 周回に
/// `read` が N 本と、前の待機者が積み直した POLL_ADD を流す `io_uring_enter` が N 本要る）。
///
/// 周回は完了の束で数える（park と、完了を受け取った `reap_ready`）。park だけで数えると、譲り続けるタスクがいる間
/// （`yield_now` の刈り取りが完了を受け取る）、刈り取りで起きた待機者に順番が回らない。読み捨てられない eventfd は読めるまま
/// 残り、積み直した POLL_ADD が提出のたびにすぐ完了するので、譲るたびに `io_uring_enter` を 1 本打ち続けた（B-610 の見直し）。
pub(crate) fn notify_drain_turn() -> bool {
    let round = COMPLETION_ROUND.with(Cell::get);
    if NOTIFY_DRAIN_ROUND.with(Cell::get) == round {
        return false;
    }
    if !submit_all_queued_sqes() {
        return false;
    }
    NOTIFY_DRAIN_ROUND.with(|d| d.set(round));
    true
}

/// 積まれている SQE を今すぐ提出し、全部カーネルへ渡せたら `true` を返す（一時的なエラーで残れば `false`）。
///
/// [`submit_sqes`] と同じく I/O の Future からは呼ばない（F-300）。[`notify_drain_turn`] だけが使う。
fn submit_all_queued_sqes() -> bool {
    RING.with(|r| {
        let ring = r.borrow();
        // リングが無い（実行器だけの単体テスト）ときは積まれた SQE も無い
        let Some(ring) = ring.as_ref() else {
            return true;
        };
        if let Err(e) = ring.submit_pending() {
            let _ = submit_enter_error(e);
        }
        ring.sq_pending() == 0
    })
}

/// 完了を刈り取らずに続けてよい生の書き込み（リングを通らない `writev(2)`）の量（B-908）。バイト数に、1 回ごとの
/// [`RAW_IO_CALL`] を足して、**ワーカーで**数える。届いたら、譲らずにその場で刈り取る（[`raw_io_limit`]。B-937）。
/// `flush_tls_writev` の 1 回は 64 KiB ほどなので、大きい応答では約 16 回になる。
///
/// 回数でなく量で数えるのは、小さい応答を返す接続が並ぶだけで周回の途中の提出を増やさないため（F-300: 束ねるほど速い）。
/// タスクごとでなくワーカーで数えるのは、少しずつ書く接続が 2 本在るだけで列が空にならないまま上限に届かなくなるため。
///
/// park は数えに触らないので（[`RawIo::round`]）、park の前に書いた分が残っていることがある。刈り取りから次の刈り取りまでに
/// 書く量は、最悪でこの 2 倍（約 2 MiB）
const RAW_IO_MAX: u64 = 1024 * 1024;

/// 1 つのタスクが、ほかのタスクの生の書き込みを挟まずに続けて書いてよい量（B-937）。数え方は [`RAW_IO_MAX`] と同じ。届いたら
/// 列の後ろへ譲る。
///
/// ワーカーの量で譲ると、よその接続が書いた分で上限に届いて、多重化した応答の束の途中で譲り、戻った時には残りの平文と暗号文が
/// キャッシュから落ちている（HTTP/2 の 64 KiB の静的配信で処理量が 1 割落ちた）。どのタスクも自分の番の後は実行器へ戻るので、
/// 譲る必要が在るのは、1 つのタスクが握り続ける時だけ
pub(crate) const RAW_RUN_MAX: u64 = 2 * 1024 * 1024;

/// 生の書き込み 1 回の、バイト数に依らない費用（システムコール）をバイト数に直したもの。1 バイトずつの書き込みが続いても
/// [`RAW_IO_MAX`] / これ = 256 回で刈り取る
const RAW_IO_CALL: u64 = 4096;

/// このワーカーの生の書き込みの量（B-908・B-937）
struct RawIo {
    /// 書いた量の通算（戻さない）
    total: Cell<u64>,
    /// `total` がここに届くまでは、刈り取りも譲りも要らない。`min(reaped + RAW_IO_MAX, run + RAW_RUN_MAX)` 以下を保つ
    /// （書き込みごとの比べを 1 つにする。低すぎる分には、[`raw_io_limit`] が見直すだけ）
    limit: Cell<u64>,
    /// 最後に刈り取った時の `total`
    reaped: Cell<u64>,
    /// `reaped` を置いた時の [`COMPLETION_ROUND`]。量が上限に届いた時に今の周と違えば、その間に刈り取り（park）が在ったので、
    /// 刈り取らずに数え直す（park ごとの書き込みを足さない）
    round: Cell<u64>,
    /// 最後に生の書き込みをしようとしたタスク（Waker のデータ。実行器の Waker は「スロットの番号 + 世代」）。指す先は読まない。
    /// 子ごとの Waker を持つ合成（`l4::tls_relay`・`FuturesUnordered`）の中では、子ごとに別のタスクに見える。このタスクの poll の中で
    /// 最初の poll を受ける子（`spawn_inline_with`）の書き込みでは替えず、量もこのタスクに足す（[`raw_io_nested`]。B-939）
    task: Cell<*const ()>,
    /// `task` が続けて書き始めた時の `total`
    run: Cell<u64>,
}

impl RawIo {
    fn arm(&self) {
        let reap = self.reaped.get() + RAW_IO_MAX;
        self.limit.set(reap.min(self.run.get() + RAW_RUN_MAX));
    }
}

thread_local! {
    static RAW_IO: RawIo = const {
        RawIo {
            total: Cell::new(0),
            limit: Cell::new(RAW_IO_MAX),
            reaped: Cell::new(0),
            round: Cell::new(0),
            task: Cell::new(std::ptr::null()),
            run: Cell::new(0),
        }
    };
}

/// 生の書き込みの前に呼ぶ。真なら、このタスクは続けて [`RAW_RUN_MAX`] を書いたので、呼び出し側は 1 度譲る（`yield_now`）。
/// ワーカーの量が [`RAW_IO_MAX`] に届いていれば、その場で刈り取る（B-908・B-937）。
///
/// 生の書き込みはリングを通らないので、相手が遅れずに読む間は待つ所が無く、実行可能の列も空にならない。譲った後は 0 から数えるので、
/// 譲った後の 1 回は必ず書ける（ほかのタスクがどれだけ書いていても進む）
#[inline(always)]
pub(crate) fn raw_io_turn_over(cx: &Context<'_>) -> bool {
    RAW_IO.with(|r| {
        let total = r.total.get();
        let task = cx.waker().data();
        if r.task.get() != task
            && !(std::ptr::eq(cx.waker().vtable(), &INLINE_WAKER_VTABLE)
                && raw_io_nested(r.task.get()))
        {
            r.task.set(task);
            r.run.set(total);
        }
        total >= r.limit.get() && raw_io_limit(r, total, task)
    })
}

/// その場の最初の poll の書き手（[`INLINE_WAKER_VTABLE`]）が、印のタスク `owner` の poll の中に居るか（B-939）。poll の途中のタスクは
/// 入れ子に並ぶだけなので、`owner` が poll の途中なら、書き手はその中の子（か孫）。そこで印を子へ替えると、「応答を書く → 要求の子を
/// 起こす（子が上流へ書く）」を 1 つの poll の中で続ける接続の量が毎回 0 に戻り、上限に届かない。
///
/// poll の途中 = スロットの世代が合い、本体が取り出されている。`owner` の指す先は読まない（番号と世代の比べだけ）。実行器の物でない
/// Waker のデータは、番号と世代に直した値がたまたま poll の途中のスロットに当たり得る（ポインタなら約 2^-32 の見込み。
/// `Waker::noop()` の null は番号 0・世代 0）が、当たっても印を置き直さないだけ。`EXEC_STATE` は poll の間は借りられていないが、
/// 借りられなければ偽（置き直す）。
///
/// 書き手を [`INLINE_WAKER_VTABLE`] に限るのは、合成が子ごとに作る Waker の子は次の poll も同じタスクの中で受けるため。そこまで
/// 広げると、外のタスクが自分の `cx` で 1 度書いた後は、子だけが書く間ずっと [`raw_io_limit`] が数えを戻さずに譲らせ、進まない。
/// その場の子の次の poll は `run_ready_tasks` の Waker なので、印が子へ替わって 0 から書ける
#[inline(never)]
fn raw_io_nested(owner: *const ()) -> bool {
    let (index, generation) = unpack_waker(owner);
    EXEC_STATE
        .try_with(|s| {
            s.try_borrow().is_ok_and(|st| {
                st.slots
                    .get(index)
                    .is_some_and(|slot| slot.generation == generation && slot.body.is_none())
            })
        })
        .unwrap_or(false)
}

/// [`RawIo::limit`] に届いた時の [`raw_io_turn_over`]。`task` は書き手
#[cold]
#[inline(never)]
fn raw_io_limit(r: &RawIo, total: u64, task: *const ()) -> bool {
    if total - r.run.get() >= RAW_RUN_MAX {
        // 譲りが刈り取る（`yield_now` の最初の poll・[`raw_io_proceed`]）。
        // B-939: 書き手が印のタスクの中の子なら戻さない。子が譲っても印のタスクは実行器へ戻らないので、次の書き込みで譲らせる
        if r.task.get() == task {
            r.run.set(total);
        }
        return true;
    }
    if total - r.reaped.get() < RAW_IO_MAX {
        r.arm();
    } else if r.round.get() == COMPLETION_ROUND.with(Cell::get) {
        reap_ready();
    } else {
        raw_io_reaped();
    }
    false
}

/// 刈り取った: 刈り取りまでの量を 0 から数え直す（続けて書いた量はそのまま）
fn raw_io_reaped() {
    RAW_IO.with(|r| {
        r.reaped.set(r.total.get());
        r.round.set(COMPLETION_ROUND.with(Cell::get));
        r.arm();
    });
}

/// 生の書き込みで `n` バイト書けた（B-908）
#[inline(always)]
pub(crate) fn raw_io_done(n: usize) {
    RAW_IO.with(|r| r.total.set(r.total.get() + n as u64 + RAW_IO_CALL));
}

/// 送信バッファの空きを待って戻った: 実行器へ本当に戻っていたので、続けて書いた量を 0 から数え直す（B-937）
pub(crate) fn raw_io_waited() {
    RAW_IO.with(|r| r.run.set(r.total.get()));
}

/// `poll` で書く経路の [`raw_io_turn_over`] と譲り。`false` なら、呼び出し側は `Poll::Pending` を返す（自分を起こし済み）。
/// 譲れば `yielded` を真にする（呼び出し側が、譲りの `Pending` を空き待ちの `Pending` と見分けるための印。ここでは読まない）
#[inline(always)]
pub(crate) fn raw_io_proceed(yielded: &mut bool, cx: &mut Context<'_>) -> bool {
    if !raw_io_turn_over(cx) {
        return true;
    }
    *yielded = true;
    reap_ready();
    cx.waker().wake_by_ref();
    false
}

#[cfg(test)]
thread_local! {
    /// 試験用: [`reap_ready`] の回数
    static REAPS: Cell<u32> = const { Cell::new(0) };
}

/// park せずに、積まれた SQE を提出し、届いた完了を刈り取り、期限の過ぎたタイマーを起こす（B-610）。
///
/// 呼ぶのは譲り（`yield_now` の最初の poll・[`raw_io_proceed`]・Wasm のゲストの譲りの [`reap_for_guest_yield`]）、生の書き込みが [`RAW_IO_MAX`] 続いた時（[`raw_io_limit`]。譲らない）、
/// `run_ready_tasks` の `SUBMIT_INTERVAL` 回ごとだけ（列が空になる普段の経路は park がこれを行うので、何も足さない）。カーネルへ入るのは、積まれた SQE があるとき（提出する）か、
/// 処理を待つ完了があるとき（`IORING_SQ_TASKRUN`。`COOP_TASKRUN` のリングでは完了の後処理はカーネルへ入るまで走らない）
/// だけで、どちらも無ければ SQ・CQ のメモリを読むだけ。失敗は次の park が受け取る（`submit_enter_error`）。
///
/// 再入の安全（タスクの poll の中から呼ぶ）: 実行器はタスクの poll の間 `EXEC_STATE`・`RING`・`OP_TABLE`・タイマーの
/// ヒープを借りていない（`run_ready_tasks` は本体を取り出してから poll する）。ここで呼ぶのは park の後と同じ
/// `poll_completions`・`take_armed_timer_result_if_fired`・`fire_expired` で、Waker（実行器の Waker は
/// `EXEC_STATE` の列へ積むだけ）と、`OpGuard` の後始末（`RING`・`OP_TABLE` を手放してから走る。B-224）しか呼ばない。
/// どれも future を poll しないので、ここから再び `reap_ready` へは入らない。
pub(crate) fn reap_ready() {
    #[cfg(test)]
    REAPS.with(|c| c.set(c.get() + 1));
    // 刈り取りの前の CQ の head（リングが無い〈実行器だけの単体テスト〉ときは `None`。積まれた SQE も完了も無い）
    let head = RING.with(|r| {
        let r = r.borrow();
        let ring = r.as_ref()?;
        let pending = ring.sq_pending();
        let res = if pending != 0 {
            // 提出の enter から戻るときに、溜まった完了の後処理も走る
            ring.enter(pending, 0, 0)
        } else if ring.taskrun_pending() {
            ring.run_task_work()
        } else {
            Ok(0)
        };
        if let Err(e) = res {
            let _ = submit_enter_error(e);
        }
        Some(ring.cq_head())
    });
    if let Some(head) = head {
        poll_completions();
        // 完了を 1 件でも受け取った刈り取りは、完了の束の周回を進める（`offload` の読み捨ての順番。`notify_drain_turn`）。
        // 空の刈り取りでは進めない（同じ束で起きた 2 つの待機者の poll の間の空の刈り取りが、2 度目の順番を渡さないように）
        let reaped = RING.with(|r| {
            let r = r.borrow();
            r.as_ref().is_some_and(|ring| ring.cq_head() != head)
        });
        if reaped {
            COMPLETION_ROUND.with(|c| c.set(c.get().wrapping_add(1)));
        }
        // park に張ったカーネルの TIMEOUT の完了をここで受け取ったら、記録も外す（外さないと、次の park が完了済みの
        // TIMEOUT を張ったままと見て張り直さず、期限で起きられない）
        take_armed_timer_result_if_fired();
    }
    if timer::has_timers() {
        timer::fire_expired(timer::refresh_now());
    }
    // 空の刈り取りは周を進めないので、周の比べだけに頼らず、ここで 0 に戻す（戻さないと、書くたびに刈り取る。B-908）
    raw_io_reaped();
}

/// 譲ったゲスト（Wasm のコールバック）を列へ戻す前に、届いた完了とタイマーを取り込む（B-1067。呼ぶのは、ゲストの
/// 呼び出しとインスタンスの作成が通る `wasm::metering::drive_guest` だけ）。実行器の輪には何も足さない。中身は [`reap_ready`]
/// （取り込む物が無ければシステムコールを打たない）
#[cfg(feature = "wasm")]
pub(crate) fn reap_for_guest_yield() {
    reap_ready();
}

/// 満了したタイマーを起こす直前に、そこまでに届いた完了を配る（B-983。呼ぶのは `timer::expire` だけ = 期限が切れる回だけ）。
///
/// 完了は CQ に在るか、カーネルの後処理の列に在る（`IORING_SQ_TASKRUN`。`COOP_TASKRUN` のリングでは、カーネルへ入るまで
/// CQ に出ない）。後者のときだけ [`IoUring::run_task_work`] で入る。旗の無いリング（古いカーネル・SQPOLL）の完了は CQ に出る。
/// SQ は流さない（まだ渡していない読みは試されていないので、park か [`reap_ready`] の提出がその場で結果を出す）。
///
/// 呼ばれる所（park の後・`block_on` の周の頭・`reap_ready` の終わり）はどれも `RING`・`OP_TABLE`・`EXEC_STATE`・タイマーの
/// ヒープを借りていない。ここで呼ぶのは [`reap_ready`] と同じ刈り取りの関数だけで、future を poll せず、タイマーも起こさない。
pub(super) fn reap_before_expiry() {
    // リングが無い（実行器だけの単体テスト）ときは完了も無い
    let Some(head) = RING.with(|r| {
        let r = r.borrow();
        let ring = r.as_ref()?;
        if ring.taskrun_pending() {
            if let Err(e) = ring.run_task_work() {
                let _ = submit_enter_error(e);
            }
        }
        Some(ring.cq_head())
    }) else {
        return;
    };
    poll_completions();
    if with_ring(|ring| ring.cq_head()) == head {
        return;
    }
    // 完了を受け取った刈り取りは、周回を進め、張っていた TIMEOUT の完了なら記録を外す（どちらも `reap_ready` と同じ）。
    // 前の刈り取りからここまでにタスクの poll は無いので、同じ束を 2 周と数えても `offload` の読み捨ての順番は崩れない
    COMPLETION_ROUND.with(|c| c.set(c.get().wrapping_add(1)));
    take_armed_timer_result_if_fired();
}

/// `io_uring_enter` の一時的なエラーか（B-242）。
///
/// - `EBUSY`: CQ が溢れて overflow の一覧を CQ へ流し込めない（CQE を消費すれば通る）
/// - `EAGAIN`・`ENOMEM`: カーネルが要求の資源（非同期ワーカー・メモリ）を確保できない（待てば通る）
/// - `EINTR`: シグナルの配送（`GETEVENTS` の待ちだけ）
///
/// どれも SQE を 1 つも消費せずに返る（一部でも提出すれば件数が返る）ので、SQE は SQ リングに残り、
/// 次の `enter`（park の `submit_and_wait`）がそのまま提出する。
fn is_transient_enter_error(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EBUSY) | Some(libc::EAGAIN) | Some(libc::ENOMEM) | Some(libc::EINTR)
    )
}

/// 提出の経路の `io_uring_enter` の失敗（B-242）。一時的なエラーは「まだ提出していない」として成功を返す
/// （SQE は SQ に残り、次の park で提出される）。要求をエラーにしない。正常系に分岐を増やさないよう cold に置く。
#[cold]
#[inline(never)]
fn submit_enter_error(e: std::io::Error) -> std::io::Result<()> {
    if is_transient_enter_error(&e) {
        ftlog::debug!("io_uring submit deferred to the next wait: {}", e);
        return Ok(());
    }
    Err(e)
}

/// park の `io_uring_enter` の失敗（B-242）。一時的なエラーではワーカーを止めず、続く `poll_completions` で
/// CQE を消費して（`EBUSY` の overflow を流し込める空きを作って）ループを続ける。`EAGAIN`・`ENOMEM` は他のスレッドへ譲る。
#[cold]
#[inline(never)]
fn park_enter_error(e: std::io::Error) -> std::io::Result<()> {
    if !is_transient_enter_error(&e) {
        return Err(e);
    }
    if matches!(e.raw_os_error(), Some(libc::EAGAIN) | Some(libc::ENOMEM)) {
        std::thread::yield_now();
    }
    ftlog::debug!("io_uring wait interrupted: {}", e);
    Ok(())
}

// ====================
// シングルスレッドエグゼキュータ
// ====================

// thread-per-core 前提の単一スレッドエグゼキュータ。タスクをスレッドローカルのスラブ
// （free-list 付き Vec）で管理し、Waker は「スロット index + 世代」をポインタ幅へパックして
// 持つ。これにより:
//   - 旧実装の接続ごと `Arc<Task>` 確保を排除（スラブのスロット再利用）。
//   - `Mutex<Pin<Box<dyn Future>>>` と `Arc<Mutex<TaskQueue>>` の 2 ロックを排除（単一スレッド
//     のため RefCell で十分）。
//   - wake/schedule ごとの `Arc` クローン（参照カウント atomic）を排除（index の push のみ）。
//
// 残る確保は型消去のための `Box<dyn Future>` 1 本のみ（spawn ごと）。異種 Future を一様に保持
// するため不可避（全スロットを最大サイズでインライン化するのは非現実的）。
//
// ## 健全性（Waker のスレッド前提）
//
// 本ランタイムでは **すべての wake が所有ワーカースレッド上で発生する**。I/O 完了は同スレッドの
// io_uring CQE 処理（`on_cqe`）で wake され、ブロッキングオフロード（`offload.rs`）も完了を
// eventfd + POLL_ADD で **起点スレッドへ** 通知して同スレッドで wake する（Waker をクロス
// スレッドで呼ばない）。`std::task::Waker` の `Send + Sync` 契約上クロススレッド送信は型的に
// 可能だが、本ランタイムは上記不変条件を満たすため index ベースの軽量 Waker が
// スレッドローカル状態へアクセスしても健全である（thread-per-core のランタイムで一般的な方針）。Waker は
// ワーカースレッドより長生きしない（OP_TABLE もスレッドローカルで同時に破棄される）。

/// プールされたタスクの poll フック（F-46）。
///
/// モノモルフィックな [`TaskPool`]`<F>` ごとに 1 つの vtable（`Rc<dyn PoolPoll>`）を共有し、
/// タスクごとの `Box<dyn Future>` 確保を排除する。ディスパッチコストは従来の
/// `dyn Future::poll` と同等（間接呼び出し 1 回）。
pub(crate) trait PoolPoll {
    /// スロットの future を poll する。`Ready` 時はスロットを解放済みで返す。
    fn poll_slot(&self, slot: u32, cx: &mut Context<'_>) -> Poll<()>;
    /// スロットの future を drop して解放する（未完了タスクの破棄時）。
    /// 既に解放済み（`Ready` 返却後）の場合は何もしない。
    fn drop_slot(&self, slot: u32);
}

/// タスク本体（F-46: Box 型消去 or 型付きプールのスロット参照）。
enum TaskBody {
    /// 型消去された Future（汎用 `spawn()`）。
    Boxed(Pin<Box<dyn Future<Output = ()> + 'static>>),
    /// 型付きプールに格納された Future（`TaskPool::spawn()`。spawn ごとのヒープ確保なし）。
    Pooled { pool: Rc<dyn PoolPoll>, slot: u32 },
}

impl Drop for TaskBody {
    fn drop(&mut self) {
        if let TaskBody::Pooled { pool, slot } = self {
            // 未完了のまま破棄された場合に future を解放する。正常完了時は
            // `poll_slot` が解放済みで、`drop_slot` は no-op（二重解放しない）。
            pool.drop_slot(*slot);
        }
    }
}

/// スラブのスロット。poll 時に `body` を take するため `Option` で保持する。
struct TaskSlot {
    /// タスク本体（poll 中は take して None になる）
    body: Option<TaskBody>,
    /// 世代カウンタ。スロット再利用時に +1 し、古い Waker からの wake を弾く。
    generation: u32,
    /// 既に ready キューに積まれているか（重複 push 抑止）。
    scheduled: bool,
}

/// スレッドローカルなエグゼキュータ状態（スラブ + free-list + ready キュー）。
struct ExecutorState {
    /// タスクスロット（index で参照、index は Vec の realloc を跨いで安定）
    slots: Vec<TaskSlot>,
    /// 空きスロット index の free-list（LIFO）
    free: Vec<usize>,
    /// 実行可能タスクの (index, generation) キュー（FIFO）
    ready: VecDeque<(usize, u32)>,
}

impl ExecutorState {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    /// タスク本体を新しいスロットへ格納し、ready キューへ積む。
    fn spawn_body(&mut self, body: TaskBody) {
        let index = if let Some(i) = self.free.pop() {
            let slot = &mut self.slots[i];
            slot.body = Some(body);
            slot.scheduled = true;
            i
        } else {
            let i = self.slots.len();
            self.slots.push(TaskSlot {
                body: Some(body),
                generation: 0,
                scheduled: true,
            });
            i
        };
        let generation = self.slots[index].generation;
        self.ready.push_back((index, generation));
    }

    /// タスク本体を新しいスロットへ格納するが、ready キューへは積まない。
    ///
    /// 呼び出し側（`spawn_body_and_poll`）がこの直後に自前で 1 回 poll する。
    fn reserve_slot(&mut self, body: TaskBody) -> (usize, u32) {
        let index = if let Some(i) = self.free.pop() {
            let slot = &mut self.slots[i];
            slot.body = Some(body);
            slot.scheduled = false;
            i
        } else {
            let i = self.slots.len();
            self.slots.push(TaskSlot {
                body: Some(body),
                generation: 0,
                scheduled: false,
            });
            i
        };
        (index, self.slots[index].generation)
    }

    /// index/generation のタスクを ready キューへ積む（既に積まれていれば何もしない）。
    fn schedule(&mut self, index: usize, generation: u32) {
        if let Some(slot) = self.slots.get_mut(index) {
            // 世代不一致 = 既に解放/再利用された古い Waker。無視。
            if slot.generation != generation || slot.scheduled {
                return;
            }
            slot.scheduled = true;
            self.ready.push_back((index, generation));
        }
    }
}

thread_local! {
    /// スレッドローカルなエグゼキュータ状態。thread-per-core のためロック不要。
    static EXEC_STATE: RefCell<ExecutorState> = RefCell::new(ExecutorState::new());
}

// ── index ベース Waker ──────────────────────────────────────────────

/// (index, generation) をポインタ幅へパックして Waker の data とする。
#[inline]
fn pack_waker(index: usize, generation: u32) -> *const () {
    (((index as u64) << 32) | (generation as u64)) as *const ()
}

/// `pack_waker` の逆。
#[inline]
fn unpack_waker(data: *const ()) -> (usize, u32) {
    let v = data as u64;
    ((v >> 32) as usize, (v & 0xFFFF_FFFF) as u32)
}

/// タスク用 Waker の vtable（index ベース、参照カウントなし）
static TASK_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    task_waker_clone,
    task_waker_wake,
    task_waker_wake_by_ref,
    task_waker_drop,
);

// SAFETY: data は (index, generation) を埋め込んだ非ポインタ値。参照カウントを持たないため
// clone はビットコピー、drop は no-op。wake は所有スレッド上でのみ呼ばれる前提（上記健全性参照）。
unsafe fn task_waker_clone(data: *const ()) -> RawWaker {
    RawWaker::new(data, &TASK_WAKER_VTABLE)
}

unsafe fn task_waker_wake(data: *const ()) {
    let (index, generation) = unpack_waker(data);
    // スレッド破棄中は try_with が Err になり得るため握りつぶす（その場合 wake は不要）。
    let _ = EXEC_STATE.try_with(|s| s.borrow_mut().schedule(index, generation));
}

unsafe fn task_waker_wake_by_ref(data: *const ()) {
    let (index, generation) = unpack_waker(data);
    let _ = EXEC_STATE.try_with(|s| s.borrow_mut().schedule(index, generation));
}

unsafe fn task_waker_drop(_data: *const ()) {}

/// index/generation から Waker を構築する。
fn make_waker(index: usize, generation: u32) -> Waker {
    let raw = RawWaker::new(pack_waker(index, generation), &TASK_WAKER_VTABLE);
    // SAFETY: vtable は有効な関数ポインタを持ち、clone/wake/drop の契約を満たす。
    unsafe { Waker::from_raw(raw) }
}

/// その場の最初の poll（[`spawn_body_and_poll`]）に渡す Waker の vtable（B-939）。中身は [`TASK_WAKER_VTABLE`] と同じで、番地だけが
/// 「この poll は、ほかのタスクの poll の中で走っていることがある」の印になる（[`raw_io_turn_over`] が見る）。
///
/// 印は、その poll の `cx` の Waker そのものだけに付く。`clone` は普段の Waker を返すので、待ちに保存した複製は次の poll の Waker と
/// `will_wake` が真になる（印ごと複製すると、`tokio::waker` の包んだ Waker が次の poll で作り直しになり、要求ごとの確保とロックが増える）。
///
/// 2 つの `static` は別の物なので番地が違う。仮に同じ番地になっても、実行器が直接 poll するタスクでは [`raw_io_nested`] が偽
/// （ほかに poll の途中のタスクは無い）なので、動きは同じ
static INLINE_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    task_waker_clone,
    task_waker_wake,
    task_waker_wake_by_ref,
    task_waker_drop,
);

/// [`make_waker`] の、その場の最初の poll 用
fn make_inline_waker(index: usize, generation: u32) -> Waker {
    let raw = RawWaker::new(pack_waker(index, generation), &INLINE_WAKER_VTABLE);
    // SAFETY: vtable は有効な関数ポインタを持ち、clone/wake/drop の契約を満たす。
    unsafe { Waker::from_raw(raw) }
}

/// タスクをスラブへ登録し、その場でタスク自身の Waker を使って 1 回だけ poll する。
///
/// `Poll::Ready` まで進めば `true`（ready キューに一度も積まれない）、`Poll::Pending` なら `false`
/// （通常の `spawn` と同じ状態でエグゼキュータに残る）を返す。ポーリングの間は `EXEC_STATE` を借用しない
/// （タスクの中で別のタスクを起こしたり spawn したりできる）。タスクの poll の中から呼んでよい
/// （スラブの本体は `run_ready_tasks` と同じく take してあり、再入しない）。
fn spawn_body_and_poll(body: TaskBody) -> bool {
    let (index, generation) = EXEC_STATE.with(|s| s.borrow_mut().reserve_slot(body));
    let mut body = EXEC_STATE
        .with(|s| s.borrow_mut().slots[index].body.take())
        .expect("slot has no body right after reserve_slot");

    let waker = make_inline_waker(index, generation);
    let mut cx = Context::from_waker(&waker);
    let poll = match &mut body {
        TaskBody::Boxed(f) => f.as_mut().poll(&mut cx),
        TaskBody::Pooled { pool, slot } => pool.poll_slot(*slot, &mut cx),
    };

    EXEC_STATE.with(|s| {
        let mut st = s.borrow_mut();
        match st.slots.get_mut(index) {
            Some(slot) if slot.generation == generation => match poll {
                Poll::Pending => {
                    slot.body = Some(body);
                    false
                }
                Poll::Ready(()) => {
                    slot.generation = slot.generation.wrapping_add(1);
                    slot.scheduled = false;
                    st.free.push(index);
                    true
                }
            },
            // 単一スレッド・直列 poll のため通常起き得ない（run_ready_tasks と同じ前提）。
            _ => true,
        }
    })
}

/// シングルスレッドエグゼキュータのハンドル（状態はスレッドローカル `EXEC_STATE`）。
///
/// 旧実装の `Arc<Mutex<TaskQueue>>` 共有は不要になり、ハンドルは ZST。`spawn()` も
/// `block_on()` も同一スレッドローカル状態を参照するため、ポーリング対象が一致する。
#[derive(Clone, Default)]
pub struct Executor {
    _private: (),
}

impl Executor {
    /// 新しいエグゼキュータハンドルを作成する。
    pub fn new() -> Self {
        Executor { _private: () }
    }

    /// Future をスポーンする。
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + 'static,
    {
        spawn(future);
    }

    /// Ready なタスクを空になるまで poll する。
    ///
    /// poll 中は `EXEC_STATE` を borrow しない（future を一旦 take して保持する）ため、
    /// future 内からの `spawn()` や自身の `wake()`（いずれも `EXEC_STATE` を再 borrow）が
    /// 安全に行える。
    fn run_ready_tasks(&self) {
        let mut polled = 0u32;
        loop {
            // タスクが起こされ続けて列が空にならない間も、SQE の提出・完了・タイマーを待たせすぎない（B-610）
            polled += 1;
            if polled == SUBMIT_INTERVAL {
                polled = 0;
                reap_ready();
            }

            // 次の (index, generation) を取り出す（borrow は最小限）。
            let next = EXEC_STATE.with(|s| s.borrow_mut().ready.pop_front());
            let (index, generation) = match next {
                Some(v) => v,
                None => break,
            };

            // スロットを検証してタスク本体を take する（poll 中は borrow しない）。
            let taken = EXEC_STATE.with(|s| {
                let mut st = s.borrow_mut();
                match st.slots.get_mut(index) {
                    Some(slot) if slot.generation == generation => {
                        slot.scheduled = false;
                        slot.body.take()
                    }
                    // 世代不一致 = 解放済みの stale エントリ。スキップ。
                    _ => None,
                }
            });
            let mut body = match taken {
                Some(b) => b,
                None => continue,
            };

            // poll（EXEC_STATE 非借用）。
            let waker = make_waker(index, generation);
            let mut cx = Context::from_waker(&waker);
            let poll = match &mut body {
                TaskBody::Boxed(f) => f.as_mut().poll(&mut cx),
                TaskBody::Pooled { pool, slot } => pool.poll_slot(*slot, &mut cx),
            };

            // 結果を反映する。
            EXEC_STATE.with(|s| {
                let mut st = s.borrow_mut();
                let ready_done = match st.slots.get_mut(index) {
                    Some(slot) if slot.generation == generation => match poll {
                        Poll::Pending => {
                            // タスク本体をスロットへ戻す。
                            slot.body = Some(body);
                            false
                        }
                        Poll::Ready(()) => {
                            // スロットを解放: 世代 +1、scheduled クリア。body(ローカル) は drop
                            //（Pooled の場合、pool スロットは poll_slot が解放済み）。
                            slot.generation = slot.generation.wrapping_add(1);
                            slot.scheduled = false;
                            true
                        }
                    },
                    // 通常起き得ない（同一スレッドのため poll 中に解放されない）。
                    _ => false,
                };
                if ready_done {
                    st.free.push(index);
                }
            });
        }
    }

    /// メインの実行ループ。
    ///
    /// 与えられた Future が完了するまでイベントループを回す。
    pub fn block_on<F, R>(&self, future: F) -> R
    where
        F: Future<Output = R> + 'static,
        R: 'static,
    {
        // 単一スレッドのため Rc<RefCell> で十分（Arc/Mutex/AtomicBool 不要）。
        let result: Rc<RefCell<Option<R>>> = Rc::new(RefCell::new(None));
        let setter = result.clone();

        // 粗い時計（`timer::coarse_now`）に前の `block_on` の時刻を残さない（F-323）
        timer::refresh_now();
        spawn(async move {
            let r = future.await;
            *setter.borrow_mut() = Some(r);
        });

        loop {
            // B-72: 満了タイマーを ready タスク実行より先に起こす。順序が逆だと、
            // ここで起こされたタスクを実行しないまま次の park に入ってしまい
            // （park は無関係な完了が来るまで戻らない）、満了済みタイマーのタスクが
            // 任意の時間ストールし得る。ヒープが空なら `Instant::now()` すら呼ばない。
            if timer::has_timers() {
                timer::fire_expired(timer::refresh_now());
            }

            // Ready なタスクを実行（上で起こしたタスクも含む）
            self.run_ready_tasks();

            if result.borrow().is_some() {
                break;
            }

            // io_uring の完了を待つ
            // 一時的なエラー（EINTR・EBUSY・EAGAIN）は wait_for_completions の中で吸収する（B-242）
            // それ以外（EBADF 等）はリングが使えないので続けられない。future は完了していないので、
            // 結果の取り出しの expect ではなく原因の分かる panic にする
            if let Err(e) = wait_for_completions() {
                ftlog::error!("io_uring wait error: {}", e);
                panic!("io_uring wait failed: {e}");
            }
        }

        timer::clear_loop_now();
        // RefMut の一時値を result より先にドロップするため一旦ローカルに束ねる。
        let value = result
            .borrow_mut()
            .take()
            .expect("future completed but no result");
        value
    }
}

// ====================
// グローバルエグゼキュータ（スレッドローカル）
// ====================

/// スレッドローカルなエグゼキュータ状態を初期化する（スラブを空に準備する）。
pub fn init_executor() {
    // B-1152: 前の `block_on` の後に残ったタスクを、下の借用の中で落とさない
    drop_tasks();
    EXEC_STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.slots.clear();
        st.free.clear();
        st.ready.clear();
    });
}

/// 残っているタスクを全部落とす（落ちたタスクの Drop が `spawn` したものも）。Drop の中の wake・spawn が `EXEC_STATE` を
/// 借りるので、取り出してから借用の外で落とす。実行器の状態が先に破棄されていたら、落とすタスクも無い（B-729）
fn drop_tasks() {
    loop {
        let bodies: Vec<TaskBody> = EXEC_STATE
            .try_with(|s| {
                let mut st = s.borrow_mut();
                st.ready.clear();
                st.slots
                    .iter_mut()
                    .filter_map(|slot| slot.body.take())
                    .collect()
            })
            .unwrap_or_default();
        if bodies.is_empty() {
            break;
        }
        drop(bodies);
    }
}

/// B-118: スレッドを終える前に、残っているタスクを破棄する（ワーカーの `block_on` の後に呼ぶ）。
///
/// graceful shutdown の待ちが切れて接続タスクが残ったままスレッドを終えると、スレッドローカルの
/// 破棄（`EXEC_STATE` のデストラクタ）の中でタスクが drop され、タスク内の I/O Future の Drop
/// （`detach_op`）が破棄済みの `OP_TABLE` に触れて panic し、プロセスが abort していた。
/// スレッドローカルが生きているうちに drop し、detach（キャンセル要求）した op の完了を最大 `drain`
/// だけ刈り取る（カーネルが参照し得るバッファを op テーブルに残したままリングより先に解放しない）。
pub fn shutdown_tasks(drain: std::time::Duration) {
    // B-729: `tokio` 互換の層はスレッドローカルの破棄の中（`DriverGuard`）から呼ぶ。そこで先に破棄されたものは
    // 触らない（実行器の状態が無ければ落とすタスクも無い。リングか表が無ければ完了を待てない）
    drop_tasks();
    // park 用にアームしたカーネルの TIMEOUT も取り消す（期限まで完了しないため）
    if let Some(old) = ARMED_TIMER
        .try_with(|a| a.borrow_mut().take())
        .ok()
        .flatten()
    {
        detach_op(old.user_data, OpGuard::Noop);
    }
    let deadline = Instant::now() + drain;
    // 表が無ければ待つ op も無い。リングは待つ op があるときだけ見る
    while OP_TABLE
        .try_with(|t| t.borrow().has_pending_ops())
        .unwrap_or(false)
        && has_ring()
        && Instant::now() < deadline
    {
        let _ = submit_sqes();
        poll_completions();
        // 理由付き allow: スレッド終了時に一度だけ通るシャットダウン経路（データプレーン外）。
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // B-223（RT-04）: 期限までに CQE の来なかった op のバッファは解放しない（リングを閉じた後もカーネルが書き得る）
    let leaked = OP_TABLE
        .try_with(|t| t.borrow_mut().leak_detached_guards())
        .unwrap_or(0);
    if leaked > 0 {
        ftlog::debug!("shutdown: left {leaked} in-flight io_uring buffers allocated");
    }
}

/// Future をスポーンする（現在のスレッドのエグゼキュータに）。
pub fn spawn<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    // Box 化（確保）はスレッドローカル borrow の外で行う。
    let boxed: Pin<Box<dyn Future<Output = ()> + 'static>> = Box::pin(future);
    EXEC_STATE.with(|s| s.borrow_mut().spawn_body(TaskBody::Boxed(boxed)));
}

/// [`spawn`] と同じだが、実行器の状態が破棄されていたら（スレッドの終わりの、スレッドローカルの破棄の中）、panic せずに
/// `future` を落とす（B-1152）。Drop から渡すときに使う
#[cfg(feature = "wasm")]
pub(crate) fn spawn_or_drop<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    let boxed: Pin<Box<dyn Future<Output = ()> + 'static>> = Box::pin(future);
    // 渡せなければ、閉包ごと（借用の外で）落ちる
    let _ = EXEC_STATE.try_with(move |s| s.borrow_mut().spawn_body(TaskBody::Boxed(boxed)));
}

/// 現在のスレッドのエグゼキュータハンドルを取得する。
///
/// 状態はスレッドローカルのため、ハンドル経由でも `spawn()` 経由でも同一の
/// イベントループでポーリングされる。
pub fn current_executor() -> Executor {
    Executor::new()
}

// ====================
// 型付きタスクプール（F-46）
// ====================

/// 1 チャンクあたりのスロット数。
///
/// 接続ハンドラの async fn Future は非常に大きい（全ローカル変数を await 跨ぎで内包する）
/// ため、チャンク粒度を小さめにして未使用スロットの RSS を抑える。
const POOL_CHUNK: usize = 16;

/// 型付きタスクプール（F-46: spawn ごとの `Box<dyn Future>` ヒープ確保を排除）。
///
/// 同一の具象 Future 型 `F`（接続ハンドラ・HTTP/3 バックエンドタスク等、spawn
/// 呼び出しサイトごとに 1 つ定まる `async` ブロック型）をチャンク化スラブに
/// インライン格納する。spawn の定常コストは「スラブスロット再利用 + `Rc` クローン +
/// エグゼキュータスロット再利用」のみで、**ウォームアップ後は malloc ゼロ**になる。
///
/// ## Pin 健全性
///
/// future は `Box<[RefCell<Option<F>>; POOL_CHUNK]>`（ヒープ上の固定長配列）に格納され、
/// チャンク列（`Vec<Box<..>>`）が成長しても **チャンク自体は移動しない**。poll は
/// in-place（take しない）で行い、解放（`Option` を `None` 化して drop）まで一切
/// ムーブしないため、`Pin::new_unchecked` の要件を満たす。
///
/// ## 借用規律（単一スレッド）
///
/// - `poll_slot` はチャンク列の借用を **poll 前に解放**する（poll 中の future が同じ
///   プールへ `spawn` して `chunks` を可変借用しても安全）。
/// - スロットセルの `RefCell` 借用は poll 中保持されるが、同一スロットを再入的に
///   poll する経路は存在しない（エグゼキュータはスロットごとに 1 タスクとして直列に
///   poll する）。万一の再入は `RefCell` が panic で検出する。
pub struct TaskPool<F: Future<Output = ()> + 'static> {
    inner: Rc<PoolInner<F>>,
}

impl<F: Future<Output = ()> + 'static> Clone for TaskPool<F> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

struct PoolInner<F> {
    /// チャンク列。チャンクは Box によりヒープ上で位置固定（Pin 健全性の要）。
    chunks: RefCell<Vec<Box<[RefCell<Option<F>>]>>>,
    /// 空きスロット index の free-list（LIFO）。
    free: RefCell<Vec<u32>>,
}

impl<F: Future<Output = ()> + 'static> TaskPool<F> {
    /// 空のプールを作成する。`F` は最初の `spawn` 呼び出しから推論される。
    pub fn new() -> Self {
        Self {
            inner: Rc::new(PoolInner {
                chunks: RefCell::new(Vec::new()),
                free: RefCell::new(Vec::new()),
            }),
        }
    }

    /// 空きスロットを 1 つ取り出す（足りなければチャンクを足す）。
    fn alloc_slot(&self) -> u32 {
        let mut free = self.inner.free.borrow_mut();
        match free.pop() {
            Some(s) => s,
            None => {
                // 新チャンクを確保し、先頭以外を free-list へ積む。
                // 注意: 巨大な async fn Future ではチャンク（POOL_CHUNK × size_of::<F>()）が
                // 数 MB になり得るため、スタック経由の配列構築（Box::new([..; N])）は
                // スタックオーバーフローを起こす。Vec 経由でヒープ上に直接構築する。
                let mut chunks = self.inner.chunks.borrow_mut();
                let base = (chunks.len() * POOL_CHUNK) as u32;
                let chunk: Box<[RefCell<Option<F>>]> = (0..POOL_CHUNK)
                    .map(|_| RefCell::new(None))
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                chunks.push(chunk);
                for i in (1..POOL_CHUNK as u32).rev() {
                    free.push(base + i);
                }
                base
            }
        }
    }

    /// `make` が作る future を空きスロットへ直接書き込み、スロット index を返す。
    ///
    /// 要求ごとの future は数 KB〜十数 KB あり、値で受け渡すと `memcpy` が要求ごとに何回も走る。
    /// 作る関数を呼び出しとして残し、戻り値の領域をスロットそのものにする（reactor の `store_with` と同じ）。
    fn store_with(&self, make: impl FnOnce() -> F) -> u32 {
        let slot = self.alloc_slot();
        {
            let chunks = self.inner.chunks.borrow();
            let cell = &chunks[slot as usize / POOL_CHUNK][slot as usize % POOL_CHUNK];
            write_empty_slot(&mut cell.borrow_mut(), make);
        }
        slot
    }

    /// future をプールのスロットへ格納し、エグゼキュータのタスクとして起動する。
    pub fn spawn(&self, future: F) {
        let slot = self.store_with(move || future);
        let pool: Rc<dyn PoolPoll> = self.inner.clone();
        EXEC_STATE.with(|s| s.borrow_mut().spawn_body(TaskBody::Pooled { pool, slot }));
    }

    /// `make` が作る future をスロットの中に作り、その場で 1 回だけ poll する。
    ///
    /// `Poll::Ready` まで進めば `true`、`Poll::Pending` なら `false`（`spawn` と同じ状態で残る）を返す。
    /// タスクの poll の中から呼べる。
    pub fn spawn_inline_with(&self, make: impl FnOnce() -> F) -> bool {
        let slot = self.store_with(make);
        let pool: Rc<dyn PoolPoll> = self.inner.clone();
        spawn_body_and_poll(TaskBody::Pooled { pool, slot })
    }
}

/// 空きスロット（常に `None`）へ `make()` の結果を書く。
///
/// `make()`（future を作る閉包と、その中の async fn の呼び出し）をこの関数の中へ展開させ、future の初めの状態
/// （引数と状態の番号）だけを `dst` へ書かせる。`make()` を別の関数の呼び出しのまま残すと、future 全体（HTTP/2 の
/// ストリームで 12 KiB）を戻り値の一時領域から `dst` へ `memcpy` する（戻り値を直接 `dst` へ書かせる call slot
/// optimization は、`dst` が書ける領域だと LLVM に分からないので行われない。F-323）。古い値の drop を挟まないように
/// `ptr::write` で書く。
#[inline(never)]
fn write_empty_slot<F, M: FnOnce() -> F>(dst: &mut Option<F>, make: M) {
    debug_assert!(dst.is_none(), "pool slot reused before release");
    // SAFETY: 空きスロットは解放時（`poll_slot`・`drop_slot`）と作成時に `None` にしてあり、
    // 上書きで drop し損なう値は無い。`dst` は有効な `&mut`。
    unsafe { std::ptr::write(dst, Some(make())) }
}

impl<F: Future<Output = ()> + 'static> Default for TaskPool<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: Future<Output = ()> + 'static> PoolPoll for PoolInner<F> {
    fn poll_slot(&self, slot: u32, cx: &mut Context<'_>) -> Poll<()> {
        // チャンク列の借用を poll 前に解放するため、セルへの生ポインタを取る。
        // SAFETY: チャンクは Box で位置固定・縮小しない。スロットの解放者は本 poll
        // のみ（単一スレッド・エグゼキュータのタスク直列 poll）なので、poll 中に
        // セルが解放・再利用されることはない。
        let cell: *const RefCell<Option<F>> = {
            let chunks = self.chunks.borrow();
            &chunks[slot as usize / POOL_CHUNK][slot as usize % POOL_CHUNK] as *const _
        };
        let cell = unsafe { &*cell };
        let mut guard = cell.borrow_mut();
        let fut = guard.as_mut().expect("pooled task polled after completion");
        // SAFETY: future は格納後、解放（in-place drop）まで一切ムーブしない。
        let pinned = unsafe { Pin::new_unchecked(fut) };
        match pinned.poll(cx) {
            Poll::Ready(()) => {
                *guard = None; // future を in-place drop
                drop(guard);
                self.free.borrow_mut().push(slot);
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn drop_slot(&self, slot: u32) {
        let cell: *const RefCell<Option<F>> = {
            let chunks = self.chunks.borrow();
            &chunks[slot as usize / POOL_CHUNK][slot as usize % POOL_CHUNK] as *const _
        };
        // SAFETY: poll_slot と同じ固定位置保証。
        let cell = unsafe { &*cell };
        let had_future = {
            let mut guard = cell.borrow_mut();
            // in-place drop（`take` は future 全体〈数 KB〉を写してから捨てる。F-323）
            let had = guard.is_some();
            *guard = None;
            had
        };
        if had_future {
            // 正常完了時（poll_slot が解放済み）は free へ二重 push しない。
            self.free.borrow_mut().push(slot);
        }
    }
}

/// 現在のタスクを一度だけ実行キューの末尾へ譲る（協調的 yield）。
///
/// 長時間 Ready であり続けるループ（例: HTTP/3 メインループがパケットフラッドを
/// 処理し続けるケース）が同一スレッドの他タスク（バックエンド I/O タスク等）を
/// 飢餓させないために使う。
///
/// B-610: 譲る前に `reap_ready` で、積まれた SQE を提出し、届いた完了と期限の過ぎたタイマーを取り込む（park は
/// しない）。そのため戻るまでに、ほかの準備のできたタスクに加えて、譲った時点までに届いた I/O の完了と満了した
/// タイマーで起きたタスクも 1 回ずつ走る。何も届いていなければシステムコールを打たない。
pub async fn yield_now() {
    struct YieldNow(bool);
    impl Future for YieldNow {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                reap_ready();
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
    YieldNow(false).await
}

#[cfg(test)]
mod executor_tests {
    use super::*;
    use std::cell::Cell;

    /// 自分自身を 1 回 wake して Pending→Ready する Future（協調的 yield）。
    /// 自己 wake のみで進行するため io_uring リング無しでも block_on が完走する
    /// （ready キューが空になる前に必ず完了し、wait_for_completions に到達しない）。
    struct YieldOnce {
        yielded: bool,
    }

    impl Future for YieldOnce {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.yielded {
                Poll::Ready(())
            } else {
                self.yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    fn yield_once() -> YieldOnce {
        YieldOnce { yielded: false }
    }

    /// B-242: park の `io_uring_enter` が一時的なエラー（EBUSY・EAGAIN・ENOMEM・EINTR）を返しても、ワーカー（`block_on`）を
    /// 止めずに待ちを続ける（修正前は EBUSY・EAGAIN でループを抜け、結果の取り出しで panic していた）。
    #[test]
    fn b242_park_survives_transient_enter_errors() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping b242_park_survives_transient_enter_errors");
            return;
        }
        for errno in [libc::EBUSY, libc::EAGAIN, libc::ENOMEM, libc::EINTR] {
            crate::runtime::block_on(async move {
                crate::runtime::ring::inject_enter_errors(3, errno);
                timer::sleep(std::time::Duration::from_millis(2)).await;
            });
        }
    }

    #[test]
    fn block_on_immediate() {
        init_executor();
        let exec = current_executor();
        assert_eq!(exec.block_on(async { 40 + 2 }), 42);
    }

    #[test]
    fn block_on_with_self_wake_yield() {
        init_executor();
        let exec = current_executor();
        let r = exec.block_on(async {
            yield_once().await;
            yield_once().await;
            7
        });
        assert_eq!(r, 7);
    }

    /// 最後の刈り取りの後の生の書き込みの量
    fn raw_volume() -> u64 {
        RAW_IO.with(|r| r.total.get() - r.reaped.get())
    }

    /// `task` 番のタスクとして、生の書き込みの前の確かめをする（スロットの無い番号なので、起こしても何も起きない）
    fn turn_over_as(task: usize) -> bool {
        raw_io_turn_over(&Context::from_waker(&make_waker(1_000_000 + task, 0)))
    }

    /// B-908: 量で数える。2 つのタスクが交互に書く間、大きい書き込みは約 1 MiB、小さい書き込みは 256 回で、譲らずに刈り取る
    #[test]
    fn b908_raw_io_is_counted_by_volume() {
        let writes = |n: usize| {
            reap_ready();
            let reaps = REAPS.with(Cell::get);
            let mut count = 0;
            loop {
                assert!(!turn_over_as(count % 2), "yielded after {count} writes");
                if REAPS.with(Cell::get) != reaps {
                    return count;
                }
                assert!(count < 1000, "never reaped");
                raw_io_done(n);
                count += 1;
            }
        };
        assert_eq!(writes(64 * 1024), 16);
        assert_eq!(writes(1), 256);
        assert!(writes(1024) > 200);
    }

    /// B-937: 1 つのタスクが続けて書いた量が 2 MiB に届くと譲る。ほかのタスクの書き込みを挟むか、空きを待って戻ると、0 から数える
    #[test]
    fn b937_one_task_yields_after_its_own_run() {
        const WRITE: usize = 64 * 1024;
        let writes = |n: usize| {
            let mut count = 0;
            while !turn_over_as(0) {
                assert!(count < 1000, "never yielded");
                raw_io_done(n);
                count += 1;
            }
            count
        };
        assert!(!turn_over_as(1));
        // 2 MiB / (64 KiB + 4 KiB)
        assert_eq!(writes(WRITE), 31);
        // 譲った後も 0 から
        assert_eq!(writes(WRITE), 31);
        assert_eq!(writes(1), 512);
        let resets: [fn(); 2] = [|| assert!(!turn_over_as(1)), raw_io_waited];
        for reset in resets {
            for _ in 0..20 {
                assert!(!turn_over_as(0));
                raw_io_done(WRITE);
            }
            reset();
            assert_eq!(writes(WRITE), 31);
        }
    }

    /// B-937: 2 つのタスクが交互に書く間は、ワーカーの量が上限を何度超えても譲らないが、完了とタイマーは届く
    #[test]
    fn b937_interleaved_tasks_reap_without_yielding() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping the B-937 reaping test");
            return;
        }
        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let woken = crate::runtime::block_on(async move {
            let woken = Rc::new(Cell::new((false, false)));
            let (io, timer) = (woken.clone(), woken.clone());
            let fd = ours.as_raw_fd();
            spawn(async move {
                crate::runtime::tcp::wait_readable_fd(fd).await.unwrap();
                io.set((true, io.get().1));
            });
            spawn(async move {
                timer::sleep(std::time::Duration::from_millis(1)).await;
                timer.set((timer.get().0, true));
            });
            // 2 つのタスクを待ちに入れる（`yield_once` は刈り取らない）
            yield_once().await;
            peer.write_all(b"x").unwrap();
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(5) {
                std::hint::spin_loop();
            }
            for i in 0..100 {
                assert!(!turn_over_as(i % 2), "yielded after {i} writes");
                raw_io_done(64 * 1024);
            }
            // 刈り取りは起こすだけ（この poll の中では走らない）
            assert_eq!(woken.get(), (false, false));
            yield_once().await;
            drop(ours);
            woken.get()
        });
        assert_eq!(woken, (true, true), "(completion, timer)");
    }

    /// B-908: 刈り取りまでの量は、譲りの刈り取りと park で 0 に戻る
    #[test]
    fn b908_raw_io_count_is_reset_by_reaping_and_by_parking() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping the B-908 reset test");
            return;
        }
        // 上限まで書いた後の確かめが刈り取ったか
        let reaps = |task| {
            let before = REAPS.with(Cell::get);
            assert!(!turn_over_as(task));
            REAPS.with(Cell::get) != before
        };
        let got = crate::runtime::block_on(async move {
            raw_io_done(RAW_IO_MAX as usize);
            yield_now().await;
            let after_yield = (raw_volume(), reaps(0));
            raw_io_done(RAW_IO_MAX as usize);
            timer::sleep(std::time::Duration::from_millis(1)).await;
            let after_park = (reaps(1), raw_volume());
            raw_io_done(RAW_IO_MAX as usize);
            (after_yield, after_park, (reaps(0), raw_volume()))
        });
        assert_eq!(got, ((0, false), (false, 0), (true, 0)));
    }

    /// B-908: park をまたいだ量は、次に上限へ届いた時に 1 度だけ捨てられ、その後の 1 MiB で刈り取る（刈り取りから刈り取りまで
    /// 最悪で約 2 MiB）
    #[test]
    fn b908_volume_from_before_a_park_is_dropped_only_once() {
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping the B-908 park test");
            return;
        }
        const WRITE: usize = 64 * 1024;
        let writes = crate::runtime::block_on(async {
            reap_ready();
            let reaps = REAPS.with(Cell::get);
            for i in 0..15 {
                assert!(!turn_over_as(i % 2));
                raw_io_done(WRITE);
            }
            timer::sleep(std::time::Duration::from_millis(1)).await;
            assert_eq!(REAPS.with(Cell::get), reaps);
            let mut writes = 0;
            loop {
                assert!(!turn_over_as(writes % 2));
                if REAPS.with(Cell::get) != reaps || writes == 100 {
                    break writes;
                }
                raw_io_done(WRITE);
                writes += 1;
            }
        });
        // 16 回目（park の後の 1 回目）で上限に届いて捨て、そこから 16 回
        assert_eq!(writes, 1 + 16);
    }

    /// B-908: 譲っている間にほかのタスクが量を使い切っても、譲った後の 1 回は必ず通る。続けて上限まで書けば、また譲る
    #[test]
    fn b908_a_write_that_yielded_always_goes_through() {
        let mut cx = Context::from_waker(Waker::noop());
        let mut yielded = false;
        assert!(raw_io_proceed(&mut yielded, &mut cx) && !yielded);
        for others_write in [true, false, true] {
            raw_io_done(RAW_RUN_MAX as usize);
            assert!(!raw_io_proceed(&mut yielded, &mut cx) && yielded);
            if others_write {
                assert!(!turn_over_as(0));
                raw_io_done(RAW_RUN_MAX as usize);
            }
            assert!(raw_io_proceed(&mut yielded, &mut cx));
        }
    }

    /// B-939 の試験で、譲るまでの 1 回の書き込み
    const B939_WRITE: usize = 64 * 1024;

    /// 今の poll の Waker で、生の書き込みの前の確かめをする
    async fn turn_over_here() -> bool {
        std::future::poll_fn(|cx| Poll::Ready(raw_io_turn_over(cx))).await
    }

    /// 今のタスクとして `n` 回書く（どれも譲らない）
    async fn write_here(n: usize) {
        for i in 0..n {
            assert!(!turn_over_here().await, "yielded before write {i}");
            raw_io_done(B939_WRITE);
        }
    }

    /// 続けて書いた量
    fn raw_run() -> u64 {
        RAW_IO.with(|r| r.total.get() - r.run.get())
    }

    /// `n` 回書いた量
    fn b939_volume(n: u64) -> u64 {
        n * (B939_WRITE as u64 + RAW_IO_CALL)
    }

    /// 今のタスクの印
    async fn task_here() -> *const () {
        std::future::poll_fn(|cx| Poll::Ready(cx.waker().data())).await
    }

    fn raw_owner() -> *const () {
        RAW_IO.with(|r| r.task.get())
    }

    /// B-939: その場で poll した子の書き込みは、親の続けて書いた量に足される。孫の書き込みも同じ
    #[test]
    fn b939_an_inline_child_adds_to_the_run_of_its_parent() {
        init_executor();
        current_executor().block_on(async {
            for grandchild in [false, true] {
                raw_io_waited();
                let pool = TaskPool::new();
                let inner = TaskPool::new();
                // 親と子が交互に 1 回ずつ。31 回で 2 MiB を超える
                for i in 0..31 {
                    if i % 2 == 0 {
                        write_here(1).await;
                        continue;
                    }
                    let inner = inner.clone();
                    assert!(pool.spawn_inline_with(move || async move {
                        if grandchild {
                            assert!(inner.spawn_inline_with(|| write_here(1)));
                        } else {
                            write_here(1).await;
                        }
                    }));
                }
                assert_eq!(raw_owner(), task_here().await);
                assert_eq!(raw_run(), b939_volume(31));
                assert!(turn_over_here().await, "the parent never yielded");
                assert_eq!(raw_run(), 0);
            }
        });
    }

    /// B-939: 子が上限に届いたら、子も親も譲る。譲った子は自分の番で書いて終わる
    #[test]
    fn b939_a_child_at_the_limit_makes_the_parent_yield_too() {
        init_executor();
        current_executor().block_on(async {
            raw_io_waited();
            write_here(31).await;
            let done = Rc::new(Cell::new(0));
            let pool = TaskPool::new();
            for _ in 0..3 {
                let done = done.clone();
                assert!(!pool.spawn_inline_with(move || async move {
                    assert!(turn_over_here().await, "the child did not yield");
                    yield_once().await;
                    // 自分の番では、印が替わって 0 から数える
                    write_here(1).await;
                    assert_eq!(raw_owner(), task_here().await);
                    assert_eq!(raw_run(), b939_volume(1));
                    done.set(done.get() + 1);
                }));
                assert_eq!(raw_run(), b939_volume(31), "the child reset the run");
            }
            assert!(turn_over_here().await, "the parent did not yield");
            assert_eq!(raw_run(), 0);
            yield_once().await;
            assert_eq!(done.get(), 3);
            write_here(1).await;
        });
    }

    /// B-939: 上限に届いた後に親が 1 度も書かなくても、子は `poll` で書く経路（[`raw_io_proceed`]）で決まった回数のうちに終わる
    #[test]
    fn b939_children_finish_when_the_parent_never_writes_again() {
        const CHILDREN: u32 = 8;
        const WRITES: u32 = 100;
        init_executor();
        let polls = current_executor().block_on(async {
            // 印は親で、量は上限
            raw_io_waited();
            write_here(31).await;
            let (done, polls) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let pool = TaskPool::new();
            for _ in 0..CHILDREN {
                let (done, polls) = (done.clone(), polls.clone());
                let mut left = WRITES;
                assert!(
                    !pool.spawn_inline_with(move || std::future::poll_fn(move |cx| {
                        polls.set(polls.get() + 1);
                        while left != 0 {
                            if !raw_io_proceed(&mut false, cx) {
                                return Poll::Pending;
                            }
                            raw_io_done(B939_WRITE);
                            left -= 1;
                        }
                        done.set(done.get() + 1);
                        Poll::Ready(())
                    }))
                );
            }
            for _ in 0..100 {
                if done.get() == CHILDREN {
                    break;
                }
                yield_once().await;
            }
            assert_eq!(done.get(), CHILDREN, "the children never finished");
            polls.get()
        });
        // その場の 1 回と、31 回書くごとに 1 回
        assert_eq!(polls, CHILDREN * (1 + WRITES.div_ceil(31)));
    }

    /// B-939: 印のタスクが poll の途中でなければ、その場の子の書き込みは印を置き直して 0 から数える
    #[test]
    fn b939_a_stale_owner_is_replaced_by_an_inline_child() {
        init_executor();
        current_executor().block_on(async {
            let pool = TaskPool::new();
            let parked = TaskPool::new();
            // 印のタスクは、終わったもの（世代が進む）と、残っているもの（本体がスロットに在る）
            for finished in [true, false] {
                // 印を親から外す（スロットの無い番号）
                assert!(!turn_over_as(1));
                assert_eq!(
                    parked.spawn_inline_with(move || async move {
                        write_here(20).await;
                        if !finished {
                            yield_once().await;
                        }
                    }),
                    finished
                );
                let before = raw_owner();
                assert_ne!(before, task_here().await);
                assert!(pool.spawn_inline_with(move || async move {
                    write_here(1).await;
                    assert_eq!(raw_owner(), task_here().await);
                    assert_ne!(raw_owner(), before);
                    assert_eq!(raw_run(), b939_volume(1));
                }));
                // 親が書けば親へ替わり、次の子は親の量に足される
                write_here(1).await;
                assert_eq!(raw_run(), b939_volume(1));
                assert!(TaskPool::new().spawn_inline_with(|| write_here(1)));
                assert_eq!(raw_owner(), task_here().await);
                assert_eq!(raw_run(), b939_volume(2));
                // 残っているタスクを終わらせる
                yield_once().await;
            }
        });
    }

    /// B-939: 実行器の物でない Waker の書き手は、印のタスクが poll の途中でも、印を置き直し、上限に届けば戻して譲る
    #[test]
    fn b939_a_foreign_waker_still_starts_its_own_run() {
        /// データは null（番号 0・世代 0 に見える）
        fn foreign() -> bool {
            raw_io_turn_over(&Context::from_waker(Waker::noop()))
        }
        async fn check(on_slot_0: bool) {
            assert_eq!(task_here().await.is_null(), on_slot_0);
            raw_io_waited();
            write_here(20).await;
            if on_slot_0 {
                // 印が同じに見える: 量は続き、上限に届けば戻して譲る
                assert!(!foreign());
                assert_eq!(raw_run(), b939_volume(20));
            } else {
                assert!(!foreign());
                assert!(raw_owner().is_null());
                assert_eq!(raw_run(), 0);
            }
            while raw_run() < RAW_RUN_MAX {
                assert!(!foreign());
                raw_io_done(B939_WRITE);
            }
            assert!(foreign(), "never yielded");
            assert_eq!(raw_run(), 0);
            assert!(!foreign());
            // 印が null の時のその場の子: スロット 0 が poll の途中なら量に足され、そうでなければ置き直す
            raw_io_done(B939_WRITE);
            let pool = TaskPool::new();
            assert!(pool.spawn_inline_with(|| write_here(1)));
            assert_eq!(raw_owner().is_null(), on_slot_0);
            assert_eq!(raw_run(), b939_volume(1 + u64::from(on_slot_0)));
        }
        init_executor();
        current_executor().block_on(async {
            // `block_on` の本体がスロット 0・世代 0
            check(true).await;
        });
        init_executor();
        current_executor().block_on(async {
            let done = Rc::new(Cell::new(false));
            let set = done.clone();
            spawn(async move {
                check(false).await;
                set.set(true);
            });
            yield_once().await;
            assert!(done.get());
        });
    }

    /// B-939: その場の最初の poll の Waker だけが印を持ち、複製は普段の Waker（次の poll の Waker と同じ）。起こす相手は同じ
    #[test]
    fn b939_a_copy_of_the_inline_waker_is_the_waker_of_the_next_poll() {
        init_executor();
        let polls = current_executor().block_on(async {
            let polls = Rc::new(Cell::new(0));
            let seen = polls.clone();
            let stored = Rc::new(RefCell::new(None));
            let keep = stored.clone();
            let pool = TaskPool::new();
            assert!(
                !pool.spawn_inline_with(move || std::future::poll_fn(move |cx| {
                    let inline = std::ptr::eq(cx.waker().vtable(), &INLINE_WAKER_VTABLE);
                    assert_eq!(inline, seen.get() == 0);
                    seen.set(seen.get() + 1);
                    let mut kept = keep.borrow_mut();
                    if let Some(kept) = &*kept {
                        let kept: &Waker = kept;
                        assert!(kept.will_wake(cx.waker()), "the copy is another waker");
                        return Poll::Ready(());
                    }
                    let copy = cx.waker().clone();
                    assert!(std::ptr::eq(copy.vtable(), &TASK_WAKER_VTABLE));
                    *kept = Some(copy);
                    Poll::Pending
                }))
            );
            yield_once().await;
            assert_eq!(polls.get(), 1);
            stored.borrow().as_ref().unwrap().wake_by_ref();
            yield_once().await;
            polls.get()
        });
        assert_eq!(polls, 2);
    }

    #[test]
    fn spawn_children_and_join() {
        init_executor();
        let exec = current_executor();
        let counter = Rc::new(Cell::new(0usize));
        let got = exec.block_on({
            let counter = counter.clone();
            async move {
                for _ in 0..100 {
                    let c = counter.clone();
                    spawn(async move {
                        yield_once().await;
                        c.set(c.get() + 1);
                    });
                }
                while counter.get() < 100 {
                    yield_once().await;
                }
                counter.get()
            }
        });
        assert_eq!(got, 100);
    }

    #[test]
    fn slab_reuses_slots() {
        // 多数の spawn→完了を逐次繰り返し、スロットが再利用される（slots.len が小さい）
        // ことを確認する。再利用が無ければ slots は 50 を超える。
        init_executor();
        let exec = current_executor();
        let counter = Rc::new(Cell::new(0usize));
        exec.block_on({
            let counter = counter.clone();
            async move {
                for round in 0..50 {
                    let c = counter.clone();
                    spawn(async move {
                        yield_once().await;
                        c.set(c.get() + 1);
                    });
                    let target = round + 1;
                    while counter.get() < target {
                        yield_once().await;
                    }
                }
            }
        });
        assert_eq!(counter.get(), 50);
        let slots = EXEC_STATE.with(|s| s.borrow().slots.len());
        assert!(slots <= 8, "slab should reuse slots, got {slots}");
    }

    #[test]
    fn stale_waker_is_ignored() {
        // 解放済みスロットの古い Waker が、再利用後のタスクへ誤って割り込まないことを確認。
        init_executor();
        // 手動でスロットを 1 つ確保→解放→再確保し、世代が進むことを検証する。
        EXEC_STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.spawn_body(TaskBody::Boxed(Box::pin(async {})));
            let (idx, gen0) = st.ready.pop_front().unwrap();
            // 解放（poll で Ready 相当）: 世代 +1 して free へ。
            st.slots[idx].body = None;
            st.slots[idx].generation = st.slots[idx].generation.wrapping_add(1);
            st.slots[idx].scheduled = false;
            st.free.push(idx);
            // 古い世代の Waker による schedule は弾かれる。
            st.schedule(idx, gen0);
            assert!(st.ready.is_empty(), "stale generation must be ignored");
            // 再確保すると同じスロットが世代 +1 で払い出される。
            st.spawn_body(TaskBody::Boxed(Box::pin(async {})));
            let (idx2, gen2) = st.ready.pop_front().unwrap();
            assert_eq!(idx2, idx, "freed slot should be reused");
            assert_ne!(gen2, gen0, "generation must advance on reuse");
        });
    }

    /// OP_TABLE 専用ハッシャ（NoHashU64）が u64 キーで衝突なく機能し、HashMap の登録／
    /// 取得／削除が正しく動くことを検証する（SipHash 排除後のリグレッションガード）。
    // ==================== OP_TABLE スラブ（F-46） ====================

    #[test]
    fn op_table_slab_roundtrip() {
        let mut table = OpTable::new();
        let ud = table.alloc();
        assert_ne!(ud, 0, "user_data 0 は無効 ID として予約");
        // 未完了はまだ取り出せない。
        assert_eq!(table.take_result(ud), None);
        assert_eq!(table.peek_result(ud), None);
        let cqe = IoUringCqe {
            user_data: ud,
            res: 42,
            flags: 0,
        };
        assert!(table.on_cqe(&cqe));
        assert_eq!(table.peek_result(ud), Some(42));
        assert_eq!(table.take_result(ud), Some(42));
        // take 後は世代が進み、同じ user_data は無効。
        assert_eq!(table.take_result(ud), None);
        assert!(!table.on_cqe(&cqe), "stale CQE は無視される");
    }

    #[test]
    fn op_table_slab_reuses_slots_with_new_generation() {
        let mut table = OpTable::new();
        let ud1 = table.alloc();
        assert_eq!(table.take_result(ud1), None);
        table.remove(ud1);
        let ud2 = table.alloc();
        // 同じスロットが再利用されるが世代が異なる（旧 ID は無効）。
        assert_eq!(
            unpack_op(ud1).0,
            unpack_op(ud2).0,
            "LIFO free-list で同一スロット"
        );
        assert_ne!(ud1, ud2, "世代が進んで別 ID");
        let stale = IoUringCqe {
            user_data: ud1,
            res: 7,
            flags: 0,
        };
        assert!(
            !table.on_cqe(&stale),
            "旧世代の CQE は新 op に影響しない (B-07)"
        );
        assert_eq!(table.peek_result(ud2), None);
    }

    #[test]
    fn op_table_slab_detach_pending_then_cqe_runs_guard() {
        let mut table = OpTable::new();
        let ud = table.alloc();
        let ran = Rc::new(Cell::new(-1i32));
        let ran2 = ran.clone();
        let should_cancel = table.detach(ud, OpGuard::Cleanup(Box::new(move |res| ran2.set(res))));
        assert!(should_cancel, "未完了 op の detach はキャンセル要求");
        assert_eq!(ran.get(), -1, "ガードは CQE 到着まで実行されない");
        let cqe = IoUringCqe {
            user_data: ud,
            res: -125, // ECANCELED
            flags: 0,
        };
        assert!(table.on_cqe(&cqe));
        assert_eq!(ran.get(), -125, "CQE でガードが実行される");
        // スロットは解放済み → 同 ID は無効。
        assert!(!table.on_cqe(&cqe));
    }

    #[test]
    fn op_table_slab_detach_done_runs_guard_immediately() {
        let mut table = OpTable::new();
        let ud = table.alloc();
        let cqe = IoUringCqe {
            user_data: ud,
            res: 5,
            flags: 0,
        };
        assert!(table.on_cqe(&cqe));
        let ran = Rc::new(Cell::new(-1i32));
        let ran2 = ran.clone();
        let should_cancel = table.detach(ud, OpGuard::Cleanup(Box::new(move |res| ran2.set(res))));
        assert!(!should_cancel, "完了済み op の detach はキャンセル不要");
        assert_eq!(ran.get(), 5, "完了済みなら即座にガード実行");
    }

    #[test]
    fn op_table_slab_detach_after_take_drops_guard() {
        let mut table = OpTable::new();
        let ud = table.alloc();
        let cqe = IoUringCqe {
            user_data: ud,
            res: 1,
            flags: 0,
        };
        table.on_cqe(&cqe);
        assert_eq!(table.take_result(ud), Some(1));
        let ran = Rc::new(Cell::new(false));
        let ran2 = ran.clone();
        let should_cancel = table.detach(ud, OpGuard::Cleanup(Box::new(move |_| ran2.set(true))));
        assert!(!should_cancel);
        assert!(!ran.get(), "take 済み op の detach はガードを実行せず破棄");
    }

    #[test]
    fn op_table_slab_invalid_ids_ignored() {
        let mut table = OpTable::new();
        let _ud = table.alloc();
        // 0（無効 ID）と CANCEL_SENTINEL は常に無視される。
        assert!(!table.on_cqe(&IoUringCqe {
            user_data: 0,
            res: 0,
            flags: 0
        }));
        assert!(!table.on_cqe(&IoUringCqe {
            user_data: CANCEL_SENTINEL_USER_DATA,
            res: 0,
            flags: 0
        }));
        assert_eq!(table.take_result(0), None);
        assert_eq!(table.peek_result(0), None);
    }

    // ==================== 型付きタスクプール（F-46） ====================

    #[test]
    fn task_pool_spawn_and_complete() {
        init_executor();
        let exec = current_executor();
        let counter = Rc::new(Cell::new(0usize));
        let got = exec.block_on({
            let counter = counter.clone();
            async move {
                let pool = TaskPool::new();
                for _ in 0..100 {
                    let c = counter.clone();
                    pool.spawn(async move {
                        yield_once().await;
                        c.set(c.get() + 1);
                    });
                }
                while counter.get() < 100 {
                    yield_once().await;
                }
                counter.get()
            }
        });
        assert_eq!(got, 100);
    }

    #[test]
    fn task_pool_reuses_slots() {
        // 逐次 spawn→完了を繰り返してもチャンクが増えない（スロット再利用）。
        init_executor();
        let exec = current_executor();
        exec.block_on(async move {
            let pool = TaskPool::new();
            for _ in 0..500 {
                let done = Rc::new(Cell::new(false));
                let d = done.clone();
                pool.spawn(async move {
                    yield_once().await;
                    d.set(true);
                });
                while !done.get() {
                    yield_once().await;
                }
            }
            let chunks = pool.inner.chunks.borrow().len();
            assert_eq!(chunks, 1, "逐次実行では 1 チャンクで足りる");
        });
    }

    #[test]
    fn task_pool_grows_chunks_under_concurrency() {
        // 同時 100 タスクは 2 チャンク（128 スロット）に収まる。
        init_executor();
        let exec = current_executor();
        let counter = Rc::new(Cell::new(0usize));
        exec.block_on({
            let counter = counter.clone();
            async move {
                let pool = TaskPool::new();
                for _ in 0..100 {
                    let c = counter.clone();
                    pool.spawn(async move {
                        yield_once().await;
                        yield_once().await;
                        c.set(c.get() + 1);
                    });
                }
                while counter.get() < 100 {
                    yield_once().await;
                }
                let need = 100usize.div_ceil(POOL_CHUNK);
                assert_eq!(pool.inner.chunks.borrow().len(), need);
                assert_eq!(pool.inner.free.borrow().len(), need * POOL_CHUNK);
            }
        });
    }

    #[test]
    fn task_pool_inline_finishes_without_being_queued() {
        // 一度も pend しないタスクはその場で完了し、実行キューにもスロットにも残らない
        init_executor();
        let exec = current_executor();
        exec.block_on(async move {
            let pool = TaskPool::new();
            for _ in 0..100 {
                let done = Rc::new(Cell::new(false));
                let d = done.clone();
                let finished = pool.spawn_inline_with(move || async move { d.set(true) });
                assert!(finished);
                assert!(done.get());
                assert!(EXEC_STATE.with(|s| s.borrow().ready.is_empty()));
            }
            assert_eq!(pool.inner.chunks.borrow().len(), 1);
            assert_eq!(pool.inner.free.borrow().len(), POOL_CHUNK);
        });
    }

    #[test]
    fn task_pool_inline_pending_continues_on_the_executor() {
        // pend したタスクは `spawn` と同じ状態で残り、自分の Waker で続きが動く
        init_executor();
        let exec = current_executor();
        exec.block_on(async move {
            let pool = TaskPool::new();
            let steps = Rc::new(Cell::new(0usize));
            let s = steps.clone();
            let finished = pool.spawn_inline_with(move || async move {
                s.set(1);
                yield_once().await;
                s.set(2);
            });
            assert!(!finished);
            assert_eq!(steps.get(), 1);
            while steps.get() < 2 {
                yield_once().await;
            }
        });
    }

    #[test]
    fn task_pool_inline_can_spawn_from_inside_a_task() {
        // 接続のタスクの poll の中から呼ぶのが本来の使い方。入れ子でスロットが増えても壊れない
        init_executor();
        let exec = current_executor();
        exec.block_on(async move {
            type Task = Pin<Box<dyn Future<Output = ()>>>;
            let pool: TaskPool<Task> = TaskPool::new();
            let count = Rc::new(Cell::new(0usize));
            let (inner_pool, c) = (pool.clone(), count.clone());
            let finished = pool.spawn_inline_with(move || {
                Box::pin(async move {
                    // 最初のチャンクを超えるだけ入れ子で起動する
                    for _ in 0..POOL_CHUNK * 2 {
                        let c2 = c.clone();
                        let task: Task = Box::pin(async move {
                            yield_once().await;
                            c2.set(c2.get() + 1);
                        });
                        assert!(!inner_pool.spawn_inline_with(move || task));
                    }
                })
            });
            assert!(finished);
            while count.get() < POOL_CHUNK * 2 {
                yield_once().await;
            }
        });
    }

    /// B-729: CQE の後始末（`process_cqe` が積み、`run_deferred_guards` が走らせる `DEFERRED_GUARDS`）が、先に破棄された
    /// `DEFERRED_GUARDS` に触れても abort しない。手で決めた順: リング・実行器・op の表 → 保持 → `DEFERRED_GUARDS`。
    /// 破棄はその逆で、`DEFERRED_GUARDS` が保持より先に破棄され、保持の drop（`shutdown_thread`）の中ではリングと表は
    /// まだ生きている。取り消しを投げた読み（切り離した op）の CQE は CQ に残ったまま（このスレッドはもう回収しない）で、
    /// `shutdown_tasks` の待ちが回収してガードを `DEFERRED_GUARDS` へ積もうとし、続けて `run_deferred_guards` が見る
    /// （直す前の `with` はここで abort した）。`run_deferred_guards` の 2 つ目の `try_with`（取り出し）は、1 つ目
    /// （空か）が失敗すると戻るので、1 つ目と同じ時に失敗することはない（戻しても赤にならない）
    #[test]
    fn b729_deferred_guards_destroyed_before_the_holder() {
        use crate::runtime::exit_order::{leave_at_thread_exit, touch_holder, OnDrop, Order};
        use std::os::unix::io::IntoRawFd as _;
        leave_at_thread_exit(
            concat!(
                module_path!(),
                "::b729_deferred_guards_destroyed_before_the_holder"
            ),
            Order::InMake,
            || {
                if init_ring(8, 0).is_err() {
                    eprintln!("io_uring unavailable; skipping");
                    return None;
                }
                init_executor();
                assert!(!OP_TABLE.with(|t| t.borrow().has_pending_ops()));
                touch_holder();
                assert!(DEFERRED_GUARDS.with(|d| d.borrow().is_empty()));
                let (a, peer) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                a.set_nonblocking(true).expect("nonblocking");
                // SAFETY: socketpair が返した所有 fd を一度だけ移す
                let stream =
                    unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(a.into_raw_fd()) };
                let mut read: Pin<Box<dyn Future<Output = std::io::Result<usize>>>> =
                    Box::pin(async move {
                        let mut stream = stream;
                        crate::runtime::io::AsyncReadRent::read(&mut stream, vec![0u8; 64])
                            .await
                            .0
                    });
                let waker = futures::task::noop_waker();
                assert!(read
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending());
                submit_sqes().expect("submit the read");
                // 切り離す（取り消しを投げる）。CQE はこのスレッドでは回収しない
                drop(read);
                assert!(OP_TABLE.with(|t| t.borrow().has_pending_ops()));
                Some((OnDrop::new(crate::runtime::shutdown_thread as fn()), peer))
            },
        );
    }
}
