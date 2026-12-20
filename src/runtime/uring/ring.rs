//! io_uring リング管理
//!
//! io_uring_setup / io_uring_enter / io_uring_register の raw syscall ラッパーと
//! SQE/CQE の低レベル操作を提供する。
//!
//! ## 参考
//! - Linux kernel docs: Documentation/block/io-uring.rst
//! - man io_uring_setup(2), io_uring_enter(2), io_uring_register(2)

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

// ====================
// io_uring syscall 番号
// ====================

#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_SETUP: i64 = 425;
#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_ENTER: i64 = 426;
#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_REGISTER: i64 = 427;

#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_SETUP: i64 = 425;
#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_ENTER: i64 = 426;
#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_REGISTER: i64 = 427;

// ====================
// io_uring_setup フラグ
// ====================

/// IOPOLL: Busyポーリングモード（NVMe等の高速ストレージ向け）
pub const IORING_SETUP_IOPOLL: u32 = 1 << 0;
/// SQPOLL: SQ ポーリングスレッドを使用（カーネルがSQEを自動消費）
pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
/// SQ_AFF: SQPOLLスレッドをCPUに固定
pub const IORING_SETUP_SQ_AFF: u32 = 1 << 2;
/// CQSIZE: CQサイズを手動指定
pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
/// CLAMP: エントリ数を最大値にクランプ
pub const IORING_SETUP_CLAMP: u32 = 1 << 4;
/// ATTACH_WQ: 既存のio_uringの作業キューに接続
pub const IORING_SETUP_ATTACH_WQ: u32 = 1 << 5;
/// R_DISABLED: 制限適用まで無効状態で作成
pub const IORING_SETUP_R_DISABLED: u32 = 1 << 6;
/// 完了のたびに実行中のスレッドへ割り込まない（次のカーネル呼び出しで処理する。5.19 以降）
pub const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
/// 処理を待つ完了があるとき、SQ リングの flags に `IORING_SQ_TASKRUN` を立てる（`COOP_TASKRUN` と組で使う。
/// 5.19 以降。B-610: park せずに刈り取るとき、カーネルへ入るかをメモリの読みだけで決める）
pub const IORING_SETUP_TASKRUN_FLAG: u32 = 1 << 9;

// ====================
// io_uring_enter フラグ
// ====================

pub const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
/// SQ リングの flags: CQ が溢れてカーネルに完了が残っている
pub const IORING_SQ_CQ_OVERFLOW: u32 = 1 << 1;
/// SQ リングの flags: 処理を待つ完了がカーネルにある（`IORING_SETUP_TASKRUN_FLAG` のリングだけ。B-610）
pub const IORING_SQ_TASKRUN: u32 = 1 << 2;
pub const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
pub const IORING_ENTER_SQ_WAIT: u32 = 1 << 2;
pub const IORING_ENTER_EXT_ARG: u32 = 1 << 3;

// ====================
// io_uring_register オペコード
// ====================

pub const IORING_REGISTER_BUFFERS: u32 = 0;
pub const IORING_UNREGISTER_BUFFERS: u32 = 1;
pub const IORING_REGISTER_FILES: u32 = 2;
pub const IORING_UNREGISTER_FILES: u32 = 3;
pub const IORING_REGISTER_EVENTFD: u32 = 4;
pub const IORING_UNREGISTER_EVENTFD: u32 = 5;
pub const IORING_REGISTER_FILES_UPDATE: u32 = 6;
pub const IORING_REGISTER_EVENTFD_ASYNC: u32 = 7;
pub const IORING_REGISTER_PROBE: u32 = 8;
pub const IORING_REGISTER_PERSONALITY: u32 = 9;
pub const IORING_UNREGISTER_PERSONALITY: u32 = 10;
pub const IORING_REGISTER_RESTRICTIONS: u32 = 11;
pub const IORING_REGISTER_ENABLE_RINGS: u32 = 12;
/// provided buffer ring の登録（F-130 C2、kernel 5.19+）。
pub const IORING_REGISTER_PBUF_RING: u32 = 22;
/// provided buffer ring の解除（F-130 C2）。
pub const IORING_UNREGISTER_PBUF_RING: u32 = 23;

// ====================
// SQE オペコード
// ====================

pub const IORING_OP_NOP: u8 = 0;
pub const IORING_OP_READV: u8 = 1;
pub const IORING_OP_WRITEV: u8 = 2;
pub const IORING_OP_FSYNC: u8 = 3;
pub const IORING_OP_READ_FIXED: u8 = 4;
pub const IORING_OP_WRITE_FIXED: u8 = 5;
pub const IORING_OP_POLL_ADD: u8 = 6;
pub const IORING_OP_POLL_REMOVE: u8 = 7;
pub const IORING_OP_SYNC_FILE_RANGE: u8 = 8;
pub const IORING_OP_SENDMSG: u8 = 9;
pub const IORING_OP_RECVMSG: u8 = 10;
pub const IORING_OP_TIMEOUT: u8 = 11;
pub const IORING_OP_TIMEOUT_REMOVE: u8 = 12;
pub const IORING_OP_ACCEPT: u8 = 13;
pub const IORING_OP_ASYNC_CANCEL: u8 = 14;
pub const IORING_OP_LINK_TIMEOUT: u8 = 15;
pub const IORING_OP_CONNECT: u8 = 16;
pub const IORING_OP_FALLOCATE: u8 = 17;
pub const IORING_OP_OPENAT: u8 = 18;
pub const IORING_OP_CLOSE: u8 = 19;
pub const IORING_OP_FILES_UPDATE: u8 = 20;
pub const IORING_OP_STATX: u8 = 21;
pub const IORING_OP_READ: u8 = 22;
pub const IORING_OP_WRITE: u8 = 23;
pub const IORING_OP_FADVISE: u8 = 24;
pub const IORING_OP_MADVISE: u8 = 25;
pub const IORING_OP_SEND: u8 = 26;
pub const IORING_OP_RECV: u8 = 27;
pub const IORING_OP_OPENAT2: u8 = 28;
pub const IORING_OP_EPOLL_CTL: u8 = 29;
pub const IORING_OP_SPLICE: u8 = 30;
pub const IORING_OP_PROVIDE_BUFFERS: u8 = 31;
pub const IORING_OP_REMOVE_BUFFERS: u8 = 32;
// IORING_OP_RECVMSG は上で定義済み（= 10）。MULTISHOT は opcode ではなく
// SQE.ioprio の IORING_RECV_MULTISHOT フラグで有効化する（kernel 6.0+）。
pub const IORING_OP_TEE: u8 = 33;
pub const IORING_OP_SHUTDOWN: u8 = 34;
pub const IORING_OP_RENAMEAT: u8 = 35;
pub const IORING_OP_UNLINKAT: u8 = 36;
pub const IORING_OP_MKDIRAT: u8 = 37;
pub const IORING_OP_SYMLINKAT: u8 = 38;
pub const IORING_OP_LINKAT: u8 = 39;
pub const IORING_OP_SOCKET: u8 = 41;

// ====================
// 制限タイプ（IORING_REGISTER_RESTRICTIONS 用）
// ====================

pub const IORING_RESTRICTION_REGISTER_OP: u16 = 0;
pub const IORING_RESTRICTION_SQE_OP: u16 = 1;
pub const IORING_RESTRICTION_SQE_FLAGS_ALLOWED: u16 = 2;
pub const IORING_RESTRICTION_SQE_FLAGS_REQUIRED: u16 = 3;

// ====================
// mmap オフセット定数
// ====================

pub const IORING_OFF_SQ_RING: i64 = 0;
pub const IORING_OFF_CQ_RING: i64 = 0x0800_0000;
pub const IORING_OFF_SQES: i64 = 0x1000_0000;

// ====================
// SQE フラグ
// ====================

pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
pub const IOSQE_IO_DRAIN: u8 = 1 << 1;
pub const IOSQE_IO_LINK: u8 = 1 << 2;
pub const IOSQE_IO_HARDLINK: u8 = 1 << 3;
pub const IOSQE_ASYNC: u8 = 1 << 4;
pub const IOSQE_BUFFER_SELECT: u8 = 1 << 5;

// ====================
// CQE フラグ
// ====================

pub const IORING_CQE_F_BUFFER: u32 = 1 << 0;
pub const IORING_CQE_F_MORE: u32 = 1 << 1;

// ====================
// RECV / RECVMSG 修飾フラグ（SQE.ioprio、kernel 5.19+ / multishot は 6.0+）
// ====================

/// 初回の同期 recv 試行を飛ばし、内部 poll から開始する。
pub const IORING_RECVSEND_POLL_FIRST: u16 = 1 << 0;
/// Multishot recv/recvmsg。完了 CQE に `IORING_CQE_F_MORE` が付く限り継続。
pub const IORING_RECV_MULTISHOT: u16 = 1 << 1;

/// CQE.flags から provided buffer ID を取り出すシフト量。
pub const IORING_CQE_BUFFER_SHIFT: u32 = 16;

// ====================
// io_uring_params 構造体
// ====================

/// io_uring_setup(2) に渡すパラメータ構造体
#[repr(C)]
#[derive(Debug, Default)]
pub struct IoUringParams {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: SqRingOffsets,
    pub cq_off: CqRingOffsets,
}

/// SQ リングのオフセット
#[repr(C)]
#[derive(Debug, Default)]
pub struct SqRingOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub resv2: u64,
}

/// CQ リングのオフセット
#[repr(C)]
#[derive(Debug, Default)]
pub struct CqRingOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub resv2: u64,
}

// ====================
// SQE 構造体（64バイト固定長）
// ====================

/// Submission Queue Entry（SQE）
///
/// io_uring に送信する I/O 操作の記述子。64バイト固定長。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringSqe {
    /// オペコード（IORING_OP_*）
    pub opcode: u8,
    /// フラグ（IOSQE_*）
    pub flags: u8,
    /// ioprio
    pub ioprio: u16,
    /// ファイルディスクリプタ
    pub fd: i32,
    /// オフセット（ファイル位置、タイムアウト等）
    pub off_or_addr2: u64,
    /// バッファアドレス（またはポインタ）
    pub addr_or_splice_off_in: u64,
    /// バッファ長
    pub len: u32,
    /// op固有フィールド（rw_flags, fsync_flags等）
    pub op_flags: u32,
    /// user_data: CQEで返ってくる識別子
    pub user_data: u64,
    /// 予備フィールド
    pub buf_index_or_buf_group: u16,
    pub personality: u16,
    pub splice_fd_in_or_file_index: i32,
    pub addr3_or_cmd: [u64; 2],
}

// ====================
// CQE 構造体（16バイト固定長）
// ====================

/// Completion Queue Entry（CQE）
///
/// io_uring から受け取る I/O 完了通知。16バイト固定長。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringCqe {
    /// user_data: SQEで設定した識別子
    pub user_data: u64,
    /// 完了結果（負の値はエラーコード）
    pub res: i32,
    /// フラグ（IORING_CQE_F_*）
    pub flags: u32,
}

// ====================
// 制限エントリ（IORING_REGISTER_RESTRICTIONS 用）
// ====================

/// io_uring 制限エントリ
///
/// カーネルの `struct io_uring_restriction`（16 バイト）と ABI 互換でなければならない。
/// `register_opcode_or_sqe_op` はカーネルでは `register_op` / `sqe_op` / `sqe_flags` の
/// 1 バイト union であり、別フィールドに分けると構造体サイズがずれて
/// `IORING_REGISTER_RESTRICTIONS` が正しく解釈されなくなる（カーネルは 16 バイト
/// ストライドで配列を読む）。フィールド構成・サイズを変更してはならない。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringRestriction {
    /// 制限タイプ（IORING_RESTRICTION_*）
    pub opcode: u16,
    /// 操作コード（SQE_OP / REGISTER_OP / SQE_FLAGS の union。1 バイト）
    pub register_opcode_or_sqe_op: u8,
    pub resv: u8,
    pub resv2: [u32; 3],
}

// ====================
// provided buffer ring 構造体（F-130 C2: IORING_REGISTER_PBUF_RING）
// ====================

/// `IORING_REGISTER_PBUF_RING` の登録引数。
///
/// カーネルの `struct io_uring_buf_reg`（40 バイト）と ABI 互換でなければならない。
/// `pad` はカーネル側では `flags`（`IOU_PBUF_RING_MMAP` 等）に相当するが、本実装は
/// 常にユーザ空間で mmap 済みのリングを渡す方式（フラグ 0 = デフォルト）のみを使うため
/// 未使用のまま 0 固定とする。フィールド構成・サイズを変更してはならない
/// （`register_buf_ring_struct_is_abi_compatible` で 40 バイトを固定）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringBufReg {
    /// リング領域（`IoUringBuf` の配列）の先頭アドレス。ページ整列必須。
    pub ring_addr: u64,
    /// リングエントリ数（2 の冪）。
    pub ring_entries: u32,
    /// buffer group ID。
    pub bgid: u16,
    /// 予約（カーネル ABI では `flags`。本実装は常に 0）。
    pub pad: u16,
    pub resv: [u64; 3],
}

/// provided buffer ring の 1 エントリ。
///
/// カーネルの `struct io_uring_buf`（16 バイト）と ABI 互換でなければならない
/// （`buf_ring_entry_struct_is_abi_compatible` で 16 バイトを固定）。
/// リング先頭エントリ（index 0）の `resv`（オフセット 14）はカーネル ABI 上
/// `struct io_uring_buf_ring` の `tail` フィールドと同じメモリを指す（union）。
/// バッファを公開する手順は「該当インデックスへエントリを書く → 先頭エントリの
/// `resv`（tail）を Release 順序で store」。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringBuf {
    /// バッファの先頭アドレス。
    pub addr: u64,
    /// バッファ長。
    pub len: u32,
    /// buffer ID（CQE.flags から `IORING_CQE_BUFFER_SHIFT` で取り出される値と対応）。
    pub bid: u16,
    pub resv: u16,
}

/// `IORING_OP_RECVMSG` + provided buffer 使用時にバッファ先頭へカーネルが書き込むヘッダ。
///
/// カーネルの `struct io_uring_recvmsg_out`（16 バイト）と ABI 互換でなければならない
/// （`recvmsg_out_struct_is_abi_compatible` で 16 バイトを固定）。このヘッダに続けて
/// name（確保長 = 要求した `msg_namelen`）、control（確保長 = 要求した `msg_controllen`）、
/// payload の順でカーネルが書き込む（liburing と同じレイアウト）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringRecvmsgOut {
    /// name 部に実際必要だった長さ（要求値を超えていれば truncate＝破棄すべき）。
    pub namelen: u32,
    /// control 部に実際必要だった長さ（同上）。
    pub controllen: u32,
    /// payload の長さ。
    pub payloadlen: u32,
    pub flags: u32,
}

// ====================
// タイムアウト構造体
// ====================

/// io_uring タイムアウト用 timespec
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct KernelTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

// ====================
// io_uring リング管理構造体
// ====================

// B-242 の試験用: `enter` を指定の errno で指定の回数だけ失敗させる（カーネルの一時的なエラーの再現）。
#[cfg(test)]
thread_local! {
    static INJECT_ENTER_ERRORS: std::cell::Cell<(u32, i32)> = const { std::cell::Cell::new((0, 0)) };
}

/// 次の `count` 回の `enter` を `errno` で失敗させる（試験専用）。
#[cfg(test)]
pub(crate) fn inject_enter_errors(count: u32, errno: i32) {
    INJECT_ENTER_ERRORS.with(|c| c.set((count, errno)));
}

// B-610 の試験用: このスレッドの `enter` の回数（試験のビルドだけで数える）
#[cfg(test)]
thread_local! {
    static ENTER_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// このスレッドが呼んだ `enter` の回数（試験専用）
#[cfg(test)]
pub(crate) fn enter_calls() -> u64 {
    ENTER_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn take_injected_enter_error() -> Option<i32> {
    INJECT_ENTER_ERRORS.with(|c| {
        let (count, errno) = c.get();
        if count == 0 {
            return None;
        }
        c.set((count - 1, errno));
        Some(errno)
    })
}

/// io_uring リング
///
/// mmap によりマップされた SQ/CQ リングと SQE 配列を管理する。
pub struct IoUring {
    /// io_uring ファイルディスクリプタ
    pub fd: i32,
    /// リングパラメータ
    pub params: IoUringParams,

    // SQ リング
    sq_ring_ptr: *mut u8,
    sq_ring_size: usize,
    sq_head: *const AtomicU32,
    sq_tail: *mut AtomicU32,
    sq_ring_mask: *const u32,
    sq_ring_entries: *const u32,
    // SQ フラグ（F-280: IORING_SQ_CQ_OVERFLOW を見る）。CQ のエントリ数は使っていないので持たない。
    sq_flags: *const AtomicU32,
    sq_array: *mut u32,

    // SQE 配列
    sqes_ptr: *mut IoUringSqe,
    sqes_size: usize,

    // CQ リング
    cq_ring_ptr: *mut u8,
    cq_ring_size: usize,
    cq_head: *mut AtomicU32,
    cq_tail: *const AtomicU32,
    cq_ring_mask: *const u32,
    cqes_ptr: *mut IoUringCqe,
}

// SAFETY: IoUring は各スレッドが専有して使用するため Send を実装
unsafe impl Send for IoUring {}

impl IoUring {
    /// 新しい io_uring リングを作成
    ///
    /// # Arguments
    /// * `entries` - キューエントリ数（2の冪数）
    /// * `flags` - IORING_SETUP_* フラグ
    pub fn new(entries: u32, flags: u32) -> io::Result<Self> {
        let mut params = IoUringParams {
            flags,
            ..Default::default()
        };

        // io_uring_setup(2) syscall
        let fd = unsafe {
            libc::syscall(
                SYS_IO_URING_SETUP,
                entries as libc::c_long,
                &mut params as *mut IoUringParams as libc::c_long,
            )
        };

        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = fd as i32;

        // SQ リングをマップ
        let sq_ring_size = (params.sq_off.array as usize)
            + (params.sq_entries as usize) * std::mem::size_of::<u32>();

        let sq_ring_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                sq_ring_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                IORING_OFF_SQ_RING as libc::off_t,
            )
        };
        if sq_ring_ptr == libc::MAP_FAILED {
            let e = io::Error::last_os_error();
            // SAFETY: 所有している fd を 1 回だけ閉じる（errno は先に読んだ）
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let sq_ring_ptr = sq_ring_ptr as *mut u8;

        // SQE 配列をマップ
        let sqes_size = (params.sq_entries as usize) * std::mem::size_of::<IoUringSqe>();
        let sqes_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                sqes_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                IORING_OFF_SQES as libc::off_t,
            )
        };
        if sqes_ptr == libc::MAP_FAILED {
            unsafe {
                libc::munmap(sq_ring_ptr as *mut libc::c_void, sq_ring_size);
                libc::close(fd);
            }
            return Err(io::Error::last_os_error());
        }
        let sqes_ptr = sqes_ptr as *mut IoUringSqe;

        // CQ リングをマップ（SQ と同じ mmap ページの場合もある）
        let cq_ring_size = (params.cq_off.cqes as usize)
            + (params.cq_entries as usize) * std::mem::size_of::<IoUringCqe>();

        let cq_ring_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                cq_ring_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                IORING_OFF_CQ_RING as libc::off_t,
            )
        };
        if cq_ring_ptr == libc::MAP_FAILED {
            unsafe {
                libc::munmap(sq_ring_ptr as *mut libc::c_void, sq_ring_size);
                libc::munmap(sqes_ptr as *mut libc::c_void, sqes_size);
                libc::close(fd);
            }
            return Err(io::Error::last_os_error());
        }
        let cq_ring_ptr = cq_ring_ptr as *mut u8;

        // オフセットからポインタを計算
        let sq_head = unsafe { sq_ring_ptr.add(params.sq_off.head as usize) as *const AtomicU32 };
        let sq_tail = unsafe { sq_ring_ptr.add(params.sq_off.tail as usize) as *mut AtomicU32 };
        let sq_ring_mask =
            unsafe { sq_ring_ptr.add(params.sq_off.ring_mask as usize) as *const u32 };
        let sq_ring_entries =
            unsafe { sq_ring_ptr.add(params.sq_off.ring_entries as usize) as *const u32 };
        let sq_array = unsafe { sq_ring_ptr.add(params.sq_off.array as usize) as *mut u32 };
        let sq_flags = unsafe { sq_ring_ptr.add(params.sq_off.flags as usize) as *const AtomicU32 };

        let cq_head = unsafe { cq_ring_ptr.add(params.cq_off.head as usize) as *mut AtomicU32 };
        let cq_tail = unsafe { cq_ring_ptr.add(params.cq_off.tail as usize) as *const AtomicU32 };
        let cq_ring_mask =
            unsafe { cq_ring_ptr.add(params.cq_off.ring_mask as usize) as *const u32 };
        let cqes_ptr = unsafe { cq_ring_ptr.add(params.cq_off.cqes as usize) as *mut IoUringCqe };

        Ok(Self {
            fd,
            params,
            sq_ring_ptr,
            sq_ring_size,
            sq_head,
            sq_tail,
            sq_ring_mask,
            sq_ring_entries,
            sq_flags,
            sq_array,
            sqes_ptr,
            sqes_size,
            cq_ring_ptr,
            cq_ring_size,
            cq_head,
            cq_tail,
            cq_ring_mask,
            cqes_ptr,
        })
    }

    /// IORING_REGISTER_RESTRICTIONS を適用して許可オペコードを制限する
    ///
    /// R_DISABLED フラグ付きで作成後、制限を適用してから ENABLE_RINGS を呼ぶこと。
    pub fn apply_restrictions(&self, sqe_opcodes: &[u8]) -> io::Result<()> {
        // 制限登録に成功するとリングは restricted 状態になり、以後の io_uring_register
        // 操作（ENABLE_RINGS を含む）はすべて register_op ビットマップで検査される。
        // そのため enable_rings() を呼べるよう ENABLE_RINGS を明示的に許可しておく。
        //
        // F-130 C2: provided buffer ring（`IORING_REGISTER_PBUF_RING` /
        // `IORING_UNREGISTER_PBUF_RING`）は SQE オペコードではなく register 操作のため、
        // `PROXY_ALLOWED_OPCODES`（SQE 許可リスト）を変更せずここで明示的に許可する。
        // セキュリティサーフェスの変化は「provided buffer の登録が可能になること」のみで、
        // 新しい SQE オペコードは一切追加していない。
        let mut restrictions: Vec<IoUringRestriction> = Vec::with_capacity(sqe_opcodes.len() + 4);
        restrictions.push(IoUringRestriction {
            opcode: IORING_RESTRICTION_REGISTER_OP,
            register_opcode_or_sqe_op: IORING_REGISTER_ENABLE_RINGS as u8,
            ..Default::default()
        });
        restrictions.push(IoUringRestriction {
            opcode: IORING_RESTRICTION_REGISTER_OP,
            register_opcode_or_sqe_op: IORING_REGISTER_PBUF_RING as u8,
            ..Default::default()
        });
        restrictions.push(IoUringRestriction {
            opcode: IORING_RESTRICTION_REGISTER_OP,
            register_opcode_or_sqe_op: IORING_UNREGISTER_PBUF_RING as u8,
            ..Default::default()
        });
        // B-128: 制限を登録すると SQE フラグも許可したものしか通らない（未許可は -EACCES）。provided buffer を
        // 選ぶ IOSQE_BUFFER_SELECT（HTTP/3 の multishot 受信 F-130 C2・TCP のキープアライブ受信 F-205）だけを
        // 許可する。これが無いと buffer select の op は本番のリングで全部 -EACCES になり、F-130 C2 は常に
        // C1 へ戻っていた。他のフラグ（IO_LINK・ASYNC・FIXED_FILE 等）は今どおり使わないので許可しない。
        restrictions.push(IoUringRestriction {
            opcode: IORING_RESTRICTION_SQE_FLAGS_ALLOWED,
            register_opcode_or_sqe_op: IOSQE_BUFFER_SELECT,
            ..Default::default()
        });
        restrictions.extend(sqe_opcodes.iter().map(|&op| IoUringRestriction {
            opcode: IORING_RESTRICTION_SQE_OP,
            register_opcode_or_sqe_op: op,
            ..Default::default()
        }));

        let ret = unsafe {
            libc::syscall(
                SYS_IO_URING_REGISTER,
                self.fd as libc::c_long,
                IORING_REGISTER_RESTRICTIONS as libc::c_long,
                restrictions.as_mut_ptr() as libc::c_long,
                restrictions.len() as libc::c_long,
            )
        };

        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// IORING_REGISTER_ENABLE_RINGS でリングを有効化
    pub fn enable_rings(&self) -> io::Result<()> {
        let ret = unsafe {
            libc::syscall(
                SYS_IO_URING_REGISTER,
                self.fd as libc::c_long,
                IORING_REGISTER_ENABLE_RINGS as libc::c_long,
                0i64,
                0i64,
            )
        };

        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `IORING_REGISTER_PBUF_RING` で provided buffer ring を登録する（F-130 C2）。
    ///
    /// `ring_addr` は呼び出し側が mmap 済みのリング領域（`IoUringBuf` の配列、
    /// `entries * size_of::<IoUringBuf>()` バイト）の先頭アドレスで、ページ整列済みかつ
    /// **登録が成功した後もカーネルが参照し続ける間はアドレスが変わらず、かつ解放されない**
    /// こと（呼び出し側の不変条件）。`entries` は 2 の冪でなければならない。
    pub fn register_buf_ring(&self, bgid: u16, entries: u32, ring_addr: u64) -> io::Result<()> {
        let mut reg = IoUringBufReg {
            ring_addr,
            ring_entries: entries,
            bgid,
            pad: 0,
            resv: [0; 3],
        };
        let ret = unsafe {
            libc::syscall(
                SYS_IO_URING_REGISTER,
                self.fd as libc::c_long,
                IORING_REGISTER_PBUF_RING as libc::c_long,
                &mut reg as *mut IoUringBufReg as libc::c_long,
                1i64,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `IORING_UNREGISTER_PBUF_RING` で provided buffer ring の登録を解除する（F-130 C2）。
    ///
    /// カーネルは `bgid` のみを見る（`ring_addr`/`ring_entries` は無視される）。
    pub fn unregister_buf_ring(&self, bgid: u16) -> io::Result<()> {
        let mut reg = IoUringBufReg {
            ring_addr: 0,
            ring_entries: 0,
            bgid,
            pad: 0,
            resv: [0; 3],
        };
        let ret = unsafe {
            libc::syscall(
                SYS_IO_URING_REGISTER,
                self.fd as libc::c_long,
                IORING_UNREGISTER_PBUF_RING as libc::c_long,
                &mut reg as *mut IoUringBufReg as libc::c_long,
                1i64,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// SQE スロットを取得（None = SQ フル）
    ///
    /// # Safety
    /// 返されたポインタは次の `submit()` 呼び出しまでに初期化すること
    pub fn get_sqe(&mut self) -> Option<&mut IoUringSqe> {
        unsafe {
            let head = (*self.sq_head).load(Ordering::Acquire);
            let tail = (*self.sq_tail).load(Ordering::Relaxed);
            let mask = *self.sq_ring_mask;
            let ring_entries = *self.sq_ring_entries;

            if tail.wrapping_sub(head) >= ring_entries {
                // SQ フル
                return None;
            }

            let idx = (tail & mask) as usize;
            *self.sq_array.add(idx) = idx as u32;

            let sqe = &mut *self.sqes_ptr.add(idx);
            // SQE をゼロ初期化
            std::ptr::write_bytes(sqe as *mut IoUringSqe, 0, 1);

            (*self.sq_tail).store(tail.wrapping_add(1), Ordering::Release);

            Some(sqe)
        }
    }

    /// SQ に空きスロットがあるかを返す（`get_sqe` を消費せず判定するための軽量チェック）。
    #[inline]
    fn sq_has_space(&self) -> bool {
        unsafe {
            let head = (*self.sq_head).load(Ordering::Acquire);
            let tail = (*self.sq_tail).load(Ordering::Relaxed);
            tail.wrapping_sub(head) < *self.sq_ring_entries
        }
    }

    /// SQE スロットを取得する。SQ が満杯の場合は **未提出の SQE をカーネルへ提出**して
    /// スロットを解放し、再取得を試みる。
    ///
    /// I/O Future は SQE を積むだけで、提出は実行器が周回の終わりにまとめて行う（F-300）。
    /// 1 周回で提出前の SQE が `sq_ring_entries` 個溜まると SQ が満杯になり `get_sqe` が
    /// `None` を返す。旧実装はこの `None` を握り潰して SQE を埋めないまま `submitted=true` にして
    /// おり、対応する CQE が永久に来ず Future がハングしていた（[B-24]）。
    ///
    /// 非 SQPOLL リングでは `submit()`（`io_uring_enter(to_submit=pending)`）がカーネルに
    /// 全 pending SQE を同期的に消費させ SQ ヘッドを前進させるため、この再取得で通常は
    /// 必ずスロットが得られる。ただし CQ リング溢れ等で `submit()` が失敗した場合は
    /// スロットを解放できず `None` を返し得る。呼び出し側は `None` を **ハングさせず
    /// graceful なエラー**（`WouldBlock` 等）へ変換すること。
    ///
    /// [B-24]: docs/backlog/bugs/B-24-sq-full-future-hang.md
    pub fn get_sqe_or_submit(&mut self) -> Option<&mut IoUringSqe> {
        if self.sq_has_space() {
            return self.get_sqe();
        }
        // SQ 満杯: pending をカーネルへ提出してスロットを解放してから再取得する。
        let _ = self.submit();
        self.get_sqe()
    }

    /// io_uring_enter(2) で SQE をカーネルに送信し、CQE を待つ
    ///
    /// # Arguments
    /// * `to_submit` - 送信する SQE 数
    /// * `min_complete` - 最低限待つ完了数（0 = 待たない）
    /// * `flags` - IORING_ENTER_* フラグ
    pub fn enter(&self, to_submit: u32, min_complete: u32, flags: u32) -> io::Result<i32> {
        #[cfg(test)]
        ENTER_CALLS.with(|c| c.set(c.get() + 1));
        #[cfg(test)]
        if let Some(errno) = take_injected_enter_error() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let ret = unsafe {
            libc::syscall(
                SYS_IO_URING_ENTER,
                self.fd as libc::c_long,
                to_submit as libc::c_long,
                min_complete as libc::c_long,
                flags as libc::c_long,
                std::ptr::null::<libc::sigset_t>() as libc::c_long,
                std::mem::size_of::<libc::sigset_t>() as libc::c_long,
            )
        };

        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ret as i32)
    }

    /// CQE を消費する（イテレータとしてコールバック）
    ///
    /// 利用可能な CQE をすべて処理し、`f` コールバックを呼ぶ。
    pub fn consume_cqes<F>(&mut self, mut f: F)
    where
        F: FnMut(&IoUringCqe),
    {
        unsafe {
            let mut head = (*self.cq_head).load(Ordering::Acquire);
            let tail = (*self.cq_tail).load(Ordering::Acquire);
            let mask = *self.cq_ring_mask;

            while head != tail {
                let cqe = &*self.cqes_ptr.add((head & mask) as usize);
                f(cqe);
                head = head.wrapping_add(1);
            }

            (*self.cq_head).store(head, Ordering::Release);
        }
    }

    /// CQ が溢れてカーネル側に完了が残っているか（F-280）。`IORING_FEAT_NODROP` では溢れた完了は
    /// 捨てられず、次の `GETEVENTS` 付きの `io_uring_enter` で CQ へ移る。
    #[inline]
    pub fn cq_overflowed(&self) -> bool {
        // SAFETY: sq_flags は mmap した SQ リング内の有効な u32（リングの生存中は有効）
        unsafe { (*self.sq_flags).load(Ordering::Relaxed) & IORING_SQ_CQ_OVERFLOW != 0 }
    }

    /// 溢れた完了を CQ へ移す（F-280）。待たない。
    pub fn flush_cq_overflow(&self) -> io::Result<i32> {
        self.enter(0, 0, IORING_ENTER_GETEVENTS)
    }

    /// 処理を待つ完了がカーネルにあるか（`IORING_SQ_TASKRUN`。B-610）。`IORING_SETUP_TASKRUN_FLAG` の無いリングでは
    /// 常に `false`（`COOP_TASKRUN` の無いリングは完了を割り込みで CQ へ書くので、入らなくても CQ に見える）。
    #[inline]
    pub fn taskrun_pending(&self) -> bool {
        // SAFETY: sq_flags は mmap した SQ リング内の有効な u32（リングの生存中は有効）
        unsafe { (*self.sq_flags).load(Ordering::Relaxed) & IORING_SQ_TASKRUN != 0 }
    }

    /// 処理を待つ完了を CQ へ書かせる（`COOP_TASKRUN` のリングの後処理を走らせる。B-610）。待たない。
    pub fn run_task_work(&self) -> io::Result<i32> {
        self.enter(0, 0, IORING_ENTER_GETEVENTS)
    }

    /// 保留中の SQE を提出する
    pub fn submit(&self) -> io::Result<i32> {
        self.enter(self.sq_pending(), 0, 0)
    }

    /// 保留中の SQE があれば提出する（無ければシステムコールを呼ばない）
    pub fn submit_pending(&self) -> io::Result<i32> {
        match self.sq_pending() {
            0 => Ok(0),
            pending => self.enter(pending, 0, 0),
        }
    }

    /// 提出して最低 `n` 件の完了を待つ
    pub fn submit_and_wait(&self, n: u32) -> io::Result<i32> {
        let pending = self.sq_pending();
        if pending == 0 && n == 0 {
            return Ok(0);
        }
        self.enter(pending, n, if n > 0 { IORING_ENTER_GETEVENTS } else { 0 })
    }

    /// まだカーネルへ渡していない SQE のうち `user_data` のものを、どの fd にも触らない形へ書き換える（B-337）。
    ///
    /// fd を -1 にするとカーネルは `EBADF` で完了させる。CQE は普段どおり届くので op の後始末の経路は変わらない。
    /// 提出が通らないまま持ち主が fd を閉じる経路の安全弁で、普段は呼ばれない。
    #[cold]
    pub(crate) fn disarm_pending(&mut self, user_data: u64) {
        // SAFETY: sq_head・sq_tail・sq_ring_mask は mmap した SQ リング内の有効な u32 で、`head` から `tail` までの
        // 添字は `get_sqe` が埋めた SQE を指す。非 SQPOLL のリングはこのスレッドの `io_uring_enter` の中でしか
        // 読まれない。SQPOLL ではカーネルが同時に読み得るので `write_volatile` で書く（読むのは新旧どちらかの値）。
        unsafe {
            let tail = (*self.sq_tail).load(Ordering::Relaxed);
            let mask = *self.sq_ring_mask;
            let mut pos = (*self.sq_head).load(Ordering::Acquire);
            while pos != tail {
                let sqe = self.sqes_ptr.add((pos & mask) as usize);
                if (*sqe).user_data == user_data {
                    std::ptr::write_volatile(std::ptr::addr_of_mut!((*sqe).fd), -1);
                }
                pos = pos.wrapping_add(1);
            }
        }
    }

    /// 未提出の SQE 数を返す
    pub(crate) fn sq_pending(&self) -> u32 {
        unsafe {
            let head = (*self.sq_head).load(Ordering::Acquire);
            let tail = (*self.sq_tail).load(Ordering::Relaxed);
            tail.wrapping_sub(head)
        }
    }

    /// CQ の head（ユーザー空間が受け取り終えた位置）。動かすのはこのスレッドの `consume_cqes` だけなので、受け取りの前後で
    /// 比べれば、その間に完了を受け取ったかが分かる（`reap_ready`。B-610）
    #[inline]
    pub fn cq_head(&self) -> u32 {
        // SAFETY: cq_head は mmap した CQ リング内の有効な u32（リングの生存中は有効）
        unsafe { (*self.cq_head).load(Ordering::Relaxed) }
    }

    /// 利用可能な CQE 数を返す
    pub fn cq_ready(&self) -> u32 {
        unsafe {
            let head = (*self.cq_head).load(Ordering::Relaxed);
            let tail = (*self.cq_tail).load(Ordering::Acquire);
            tail.wrapping_sub(head)
        }
    }
}

impl Drop for IoUring {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.sq_ring_ptr as *mut libc::c_void, self.sq_ring_size);
            libc::munmap(self.sqes_ptr as *mut libc::c_void, self.sqes_size);
            libc::munmap(self.cq_ring_ptr as *mut libc::c_void, self.cq_ring_size);
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `IoUringRestriction` はカーネルの `struct io_uring_restriction` と同じ 16 バイトでなければならない。
    #[test]
    fn restriction_struct_is_abi_compatible() {
        assert_eq!(std::mem::size_of::<IoUringRestriction>(), 16);
        assert_eq!(std::mem::align_of::<IoUringRestriction>(), 4);
    }

    /// F-130 C2: `IoUringBufReg` はカーネルの `struct io_uring_buf_reg` と同じ 40 バイトで
    /// なければならない（`IORING_REGISTER_PBUF_RING` の引数として渡す）。
    #[test]
    fn buf_reg_struct_is_abi_compatible() {
        assert_eq!(std::mem::size_of::<IoUringBufReg>(), 40);
        assert_eq!(std::mem::align_of::<IoUringBufReg>(), 8);
    }

    /// F-130 C2: `IoUringBuf` はカーネルの `struct io_uring_buf` と同じ 16 バイトでなければ
    /// ならない（provided buffer ring の 1 エントリ）。
    #[test]
    fn buf_entry_struct_is_abi_compatible() {
        assert_eq!(std::mem::size_of::<IoUringBuf>(), 16);
        assert_eq!(std::mem::align_of::<IoUringBuf>(), 8);
    }

    /// F-130 C2: リング先頭エントリの `resv`（オフセット 14, u16）が tail を兼ねる ABI 前提の
    /// オフセット検証。ここがずれるとバッファ公開（tail store）が別のフィールドを破壊する。
    #[test]
    fn buf_entry_resv_offset_is_14() {
        let buf = IoUringBuf::default();
        let base = &buf as *const IoUringBuf as usize;
        let resv_addr = std::ptr::addr_of!(buf.resv) as usize;
        assert_eq!(resv_addr - base, 14);
    }

    /// F-130 C2: `IoUringRecvmsgOut` はカーネルの `struct io_uring_recvmsg_out` と同じ
    /// 16 バイトでなければならない（provided buffer 先頭のヘッダをこの型で読む）。
    #[test]
    fn recvmsg_out_struct_is_abi_compatible() {
        assert_eq!(std::mem::size_of::<IoUringRecvmsgOut>(), 16);
        assert_eq!(std::mem::align_of::<IoUringRecvmsgOut>(), 4);
    }

    /// `IORING_REGISTER_RESTRICTIONS` が実際に許可外オペコードを `-EACCES` で拒否することを検証する。
    ///
    /// 「R_DISABLED で生成 → 制限登録 → ENABLE_RINGS で有効化」のシーケンスが正しく機能して
    /// いることの回帰テスト。3 つの ABI/シーケンスバグのいずれかが再発すると失敗する。
    #[test]
    fn cq_overflow_is_detected_and_flushed() {
        // F-280: SQ 4 本・CQ 8 本のリングへ NOP を 4 本ずつ 4 回出して CQ を溢れさせ、溢れの検出と、
        // flush で残りの完了を失わずに受け取れることを確かめる（IORING_FEAT_NODROP 前提）
        let mut ring = match IoUring::new(4, 0) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("io_uring unavailable ({e}); skipping");
                return;
            }
        };
        let mut user_data = 0u64;
        for _ in 0..4 {
            for _ in 0..4 {
                let sqe = ring.get_sqe().expect("sqe slot");
                sqe.opcode = IORING_OP_NOP;
                user_data += 1;
                sqe.user_data = user_data;
            }
            ring.submit().expect("submit nops");
        }
        assert!(
            ring.cq_overflowed(),
            "16 completions must overflow an 8-entry CQ"
        );
        let mut seen = 0;
        ring.consume_cqes(|_| seen += 1);
        assert!(ring.cq_overflowed());
        ring.flush_cq_overflow().expect("flush");
        ring.consume_cqes(|_| seen += 1);
        assert_eq!(seen, 16, "no completion may be lost");
        assert!(!ring.cq_overflowed());
    }

    #[test]
    fn restrictions_block_disallowed_opcode() {
        // R_DISABLED 付きでリング生成（io_uring/権限が無い環境ではスキップ）。
        let mut ring = match IoUring::new(8, IORING_SETUP_R_DISABLED) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("io_uring R_DISABLED unavailable ({e}); skipping");
                return;
            }
        };

        // NOP のみ許可（ENABLE_RINGS は apply_restrictions が自動で許可する）。
        if let Err(e) = ring.apply_restrictions(&[IORING_OP_NOP]) {
            eprintln!("apply_restrictions unsupported ({e}); skipping");
            return;
        }
        // 制限後でも ENABLE_RINGS が許可されているので必ず成功するはず。
        ring.enable_rings()
            .expect("enable_rings must succeed on a restricted ring (ENABLE_RINGS allowed)");

        // 許可された NOP は成功する（res == 0）。
        {
            let sqe = ring.get_sqe().expect("sqe slot for nop");
            sqe.opcode = IORING_OP_NOP;
            sqe.user_data = 1;
        }
        ring.submit_and_wait(1).expect("submit nop");
        let mut nop_res = None;
        ring.consume_cqes(|cqe| {
            if cqe.user_data == 1 {
                nop_res = Some(cqe.res);
            }
        });
        assert_eq!(nop_res, Some(0), "allowed NOP must complete with res=0");

        // 許可外の ASYNC_CANCEL は実行前に -EACCES で拒否される。
        {
            let sqe = ring.get_sqe().expect("sqe slot for cancel");
            sqe.opcode = IORING_OP_ASYNC_CANCEL;
            sqe.user_data = 2;
        }
        ring.submit_and_wait(1).expect("submit disallowed");
        let mut denied_res = None;
        ring.consume_cqes(|cqe| {
            if cqe.user_data == 2 {
                denied_res = Some(cqe.res);
            }
        });
        assert_eq!(
            denied_res,
            Some(-libc::EACCES),
            "disallowed opcode must be rejected with -EACCES (restrictions active)"
        );
    }

    /// B-128 回帰: 制限付きのリングは許可していない SQE フラグを `-EACCES` で拒否する。provided buffer を
    /// 選ぶ `IOSQE_BUFFER_SELECT`（HTTP/3 の multishot 受信・F-205 の TCP の受信）だけは許可されていること。
    /// 許可が無いと、制限付きの本番のリングでは buffer select の op が全部 `-EACCES` になる。
    #[test]
    fn restrictions_allow_only_buffer_select_flag() {
        let mut ring = match IoUring::new(8, IORING_SETUP_R_DISABLED) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("io_uring R_DISABLED unavailable ({e}); skipping");
                return;
            }
        };
        if let Err(e) = ring.apply_restrictions(&[IORING_OP_NOP, IORING_OP_RECV]) {
            eprintln!("apply_restrictions unsupported ({e}); skipping");
            return;
        }
        ring.enable_rings().expect("enable_rings");
        // 受信できるデータを置いたソケット（buffer select を受ける RECV で試す。NOP は buffer select を
        // 受けないので、制限より前の検査で -EOPNOTSUPP になり区別できない）
        let mut fds = [0i32; 2];
        // SAFETY: fds は 2 要素の配列。
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: fds[1] は直前に作ったソケット。
        unsafe { libc::write(fds[1], b"xxxxxxxx".as_ptr() as *const libc::c_void, 8) };
        let mut run = |opcode: u8, flags: u8, ud: u64| {
            {
                let sqe = ring.get_sqe().expect("sqe");
                sqe.opcode = opcode;
                sqe.flags = flags;
                sqe.user_data = ud;
                if opcode == IORING_OP_RECV {
                    sqe.fd = fds[0];
                    sqe.len = 1;
                    // 登録していないバッファ群（制限を通れば -ENOBUFS になる）
                    sqe.buf_index_or_buf_group = 77;
                }
            }
            ring.submit_and_wait(1).expect("submit");
            let mut res = None;
            ring.consume_cqes(|cqe| {
                if cqe.user_data == ud {
                    res = Some(cqe.res);
                }
            });
            res.expect("cqe")
        };
        // buffer select は制限で弾かれない（NOP が buffer select を受けないことによる別のエラーは問わない）
        assert_eq!(
            run(IORING_OP_RECV, IOSQE_BUFFER_SELECT, 1),
            -libc::ENOBUFS,
            "IOSQE_BUFFER_SELECT must pass the restriction (then fail for the empty buffer group)"
        );
        // それ以外のフラグは許可しない（セキュリティサーフェスを広げない）
        assert_eq!(run(IORING_OP_NOP, IOSQE_ASYNC, 2), -libc::EACCES);
        assert_eq!(run(IORING_OP_NOP, IOSQE_IO_LINK, 3), -libc::EACCES);
        // フラグ無しは今どおり
        assert_eq!(run(IORING_OP_NOP, 0, 4), 0);
        // SAFETY: 直前に作ったソケット。
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    /// B-24 回帰: SQ が満杯でも `get_sqe_or_submit` は pending を提出してスロットを解放し、
    /// 必ず新スロットを返す（`None` を握り潰して Future をハングさせない）。
    ///
    /// SQ 容量 = 4 の NOP で満たしたあと、`get_sqe`（旧経路）が満杯で `None` を返すこと、
    /// および `get_sqe_or_submit` が同状況で `Some` を返し、投入済み SQE がすべて完了
    /// （op が失われずハングしない）することを検証する。
    #[test]
    fn get_sqe_or_submit_drains_full_sq() {
        let mut ring = match IoUring::new(4, 0) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("io_uring unavailable ({e}); skipping");
                return;
            }
        };

        // SQ を容量いっぱい（4 件）まで NOP で満たす（未提出）。
        for i in 0..4u64 {
            let sqe = ring.get_sqe().expect("slot available within capacity");
            sqe.opcode = IORING_OP_NOP;
            sqe.user_data = i + 1;
        }

        // 旧経路は満杯で None（これが B-24 のハング起点だった）。
        assert!(
            ring.get_sqe().is_none(),
            "plain get_sqe must report SQ full when saturated"
        );

        // 新経路は pending を提出してスロットを確保し Some を返す。
        {
            let sqe = ring
                .get_sqe_or_submit()
                .expect("get_sqe_or_submit must drain a full SQ and yield a slot");
            sqe.opcode = IORING_OP_NOP;
            sqe.user_data = 5;
        }

        // 5 件すべての NOP 完了を回収できること（op が失われずハングしない）。
        let mut seen = 0u64;
        for _ in 0..16 {
            ring.submit_and_wait(1).expect("submit_and_wait");
            ring.consume_cqes(|cqe| {
                if (1..=5).contains(&cqe.user_data) {
                    seen += 1;
                }
            });
            if seen >= 5 {
                break;
            }
        }
        assert_eq!(seen, 5, "all 5 NOPs must complete (no lost/hung ops)");
    }
}
