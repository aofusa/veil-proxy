//! # セキュリティ強化モジュール
//!
//! io_uringおよびプロセス全体のセキュリティ制限を提供します。
//!
//! ## 機能
//!
//! - **io_uring制限**: `IORING_REGISTER_RESTRICTIONS`によるio_uring操作の制限
//! - **seccompフィルタ**: BPF/seccompによるシステムコール制限
//! - **Landlock**: ファイルシステムアクセス制限（Linux 5.13+）
//!
//! ## 使用例
//!
//! ```rust,ignore
//! use security::{SecurityConfig, apply_security_restrictions};
//!
//! let config = SecurityConfig {
//!     enable_io_uring_restrictions: true,
//!     enable_seccomp: true,
//!     seccomp_mode: SeccompMode::Strict,
//!     ..Default::default()
//! };
//!
//! apply_security_restrictions(&config)?;
//! ```
//!
//! ## セキュリティモデル
//!
//! このモジュールは「最小権限の原則」に基づいています。
//! リバースプロキシに必要な最小限のシステムコールのみを許可し、
//! その他のシステムコールは拒否します。

use ftlog::{info, warn};
// debug は Linux 専用経路（seccomp/Landlock/namespace）でのみ使用する。
#[cfg(target_os = "linux")]
use ftlog::debug;
use std::io;

// ====================
// io_uring オペコード制限
// ====================
//
// `IORING_REGISTER_RESTRICTIONS`（Linux 5.10+）によるオペコード制限は、
// カスタム io_uring ランタイム側（`crate::runtime`）で実装・適用済み。
//
// - 実装: `src/runtime/ring.rs` の `IoUring::apply_restrictions()` / `enable_rings()`
// - 適用: `src/runtime/executor.rs` の `init_ring()` が各ワーカースレッドのリング生成時に
//   「R_DISABLED で生成 → `PROXY_ALLOWED_OPCODES` を登録 → ENABLE_RINGS」の順で適用する。
// - 許可リスト: `crate::runtime::executor::PROXY_ALLOWED_OPCODES`（単一の正）。
//
// 本モジュールに io_uring 制限の実装は無い（重複定義を置かない）。
// ====================

// ====================
// seccomp システムコール定数
// ====================
//
// リバースプロキシに必要な最小限のシステムコール許可リスト。
// systemd の SystemCallFilter と互換性があります。
//
// カテゴリ別の必要性:
// - io_uring: カスタム io_uring ランタイム（src/runtime/）の基盤
// - ネットワーク: TCP/UDP ソケット操作
// - ファイルI/O: 設定ファイル、証明書、ログ
// - メモリ: mimalloc、Huge Pages、io_uring 登録バッファ
// - スレッド: ワーカースレッド、CPUアフィニティ
// - シグナル: SIGTERM/SIGHUP ハンドリング
// - 時間: タイムアウト処理
//
// systemd で使用する場合:
//   SystemCallFilter=@system-service io_uring_setup io_uring_enter io_uring_register
// ====================

/// systemd SystemCallFilter 互換のシステムコール一覧
///
/// この定数は、systemd の SystemCallFilter ディレクティブで使用できる
/// 必要最小限のシステムコール名のリストです。
///
/// # 使用例 (systemd unit file)
/// ```ini
/// [Service]
/// SystemCallFilter=@system-service
/// SystemCallFilter=io_uring_setup io_uring_enter io_uring_register
/// SystemCallFilter=mlock mlock2 mlockall
/// ```
pub const SYSTEMD_SYSCALL_FILTER: &str = r#"
# ============================================
# System calls veil needs
# ============================================
# systemd SystemCallFilter format
#
# Base sets (included in @system-service):
#   @basic-io @file-system @io-event @ipc @network-io
#   @process @signal @timer
#
# Additional system calls:
#   io_uring_setup io_uring_enter io_uring_register
#   mlock mlock2 mlockall (io_uring registered buffers, huge pages)
#   sched_setaffinity sched_getaffinity (CPU pinning)
#
# ============================================

# --- required: io_uring (custom io_uring runtime) ---
io_uring_setup
io_uring_enter
io_uring_register

# --- required: memory locking (io_uring registered buffers) ---
mlock
mlock2
mlockall
munlock
munlockall

# --- optional: CPU affinity ---
sched_setaffinity
sched_getaffinity

# --- optional: kTLS ---
# splice (kTLS zero-copy, with the ktls feature)

# --- included in @system-service, no need to list ---
# socket, bind, listen, accept, accept4, connect
# sendto, recvfrom, sendmsg, recvmsg, setsockopt, getsockopt
# read, write, openat, close, fstat, mmap, munmap
# clone, clone3, futex, exit_group
# rt_sigaction, rt_sigprocmask
# clock_gettime, nanosleep
# prctl, ioctl, getrandom, fcntl
"#;

/// 許可するシステムコールのリスト (x86_64、io_uring バックエンド)
///
/// 最小限のシステムコールのみを含みます。
/// fork, execve, wait4 等の外部プロセス管理は不要なため除外。
///
/// F-120 Phase 2: バックエンド別に許可リストを分割する（最小権限の原則）。
/// io_uring バックエンドは epoll 系 syscall を一切使わない（データプレーンの
/// readiness 待機は `IORING_OP_POLL_ADD` で完結する）ことを、
/// `strace -f -e trace=epoll_create1,epoll_ctl,epoll_wait,epoll_pwait` で
/// デフォルトビルド起動時に確認した上で除外している
/// （`docs/backlog/features/F-120-cross-platform-epoll-kqueue-bsd.md` 参照）。
// veil_rt_uring は build.rs 上 Linux 限定のため target_os 条件は冗長だが明示しない
// （cfg エイリアスの単一情報源は build.rs）。
#[cfg(all(target_arch = "x86_64", veil_rt_uring))]
pub const ALLOWED_SYSCALLS: &[i64] = &[
    // ============================================
    // io_uring 関連（カスタム io_uring ランタイム必須）
    // ============================================
    425, // io_uring_setup
    426, // io_uring_enter
    427, // io_uring_register
    // ============================================
    // ファイル I/O（設定、証明書、ログ）
    // ============================================
    0,   // read
    1,   // write
    2, // open (musl の canonicalize/ファイルオープンが openat でなく open を使用。未許可だと static 配信が 404 になる)
    3, // close
    4, // stat (DNS解決: /etc/resolv.conf等)
    5, // fstat
    6, // lstat (DNS解決: シンボリックリンク確認)
    8, // lseek
    17, // pread64
    327, // preadv2 (静的配信のページキャッシュだけの読み取り RWF_NOWAIT。F-304)
    18, // pwrite64
    19, // readv
    20, // writev
    21, // access (DNS解決: ファイルアクセス権確認)
    40, // sendfile (kTLS ゼロコピー転送)
    72, // fcntl
    79, // getcwd (canonicalize() で使用)
    89, // readlink (canonicalize() で使用: 設定の読み込み・ルートのディレクトリを開くとき。ルートの下のリンクは 267)
    267, // readlinkat (静的配信の fd からリンクを解決する経路がディレクトリの fd から読む。B-621 の 3 回目。aarch64 の表・コンテナのプロファイル・systemd の @file-system は前から許す)
    257, // openat
    437, // openat2 (RESOLVE_BENEATH 静的配信封じ込め、F-153。ENOSYS/EPERM 時は canonicalize フォールバックへ自動的に落ちる)
    // B-220: UDS のリスナー（ワーカーが dup）・ディスクのスピルオーバー（一時ファイルとディレクトリ）・終了時の UDS の unlink。
    // B-219: TSYNC で全スレッドに掛かるので、ACME の証明書の保存（mkdir・一時ファイルの rename・chmod）も要る。
    32,  // dup
    292, // dup3
    87,  // unlink
    263, // unlinkat
    83,  // mkdir
    258, // mkdirat
    82,  // rename
    264, // renameat
    316, // renameat2
    90,  // chmod
    91,  // fchmod
    268, // fchmodat
    446, // landlock_restrict_self（B-219: 先に作った制御プレーンのスレッドが後から自分に Landlock を掛ける。制限を足すだけ）
    262, // newfstatat
    269, // faccessat (新しめの libc がファイルアクセス確認で使用)
    275, // splice (kTLS ゼロコピー転送)
    332, // statx (非同期ファイル I/O offload で使用)
    439, // faccessat2 (glibc 2.33+/musl のファイル存在・権限確認。未許可だと静的配信が 404 になる)
    // 静的配信のディスク監視（`watch = true`、専用スレッド。F-272）
    217, // getdents64 (監視するディレクトリを辿る)
    254, // inotify_add_watch
    255, // inotify_rm_watch
    294, // inotify_init1
    // ============================================
    // DNS名前解決 (getaddrinfo)
    // ============================================
    7,  // poll (DNS応答待機)
    53, // socketpair (NSS内部通信)
    // ============================================
    // ネットワーク（TCP/UDP ソケット）
    // ============================================
    41,  // socket
    42,  // connect
    43,  // accept
    44,  // sendto
    45,  // recvfrom
    46,  // sendmsg
    47,  // recvmsg
    48,  // shutdown
    49,  // bind
    50,  // listen
    51,  // getsockname
    52,  // getpeername
    54,  // setsockopt
    55,  // getsockopt
    288, // accept4
    299, // recvmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115/F-124。F-130 でホットパスは io_uring RECVMSG パイプラインへ移行済み、recvmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    307, // sendmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115。F-130 でホットパスは io_uring SENDMSG パイプラインへ移行済み、sendmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    // ============================================
    // メモリ管理（mimalloc、Huge Pages、io_uring）
    // ============================================
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    12,  // brk
    25,  // mremap (mimalloc)
    28,  // madvise (mimalloc)
    149, // mlock (io_uring 登録バッファ)
    150, // munlock
    151, // mlockall
    152, // munlockall
    325, // mlock2 (io_uring 登録バッファ)
    319, // memfd_create (HTTP/3 TLS証明書のLandlock対応用)
    // ============================================
    // スレッド・プロセス管理
    // ============================================
    24,  // sched_yield (スレッドスケジューリング)
    56,  // clone (スレッド作成)
    60,  // exit
    186, // gettid
    202, // futex (同期プリミティブ)
    203, // sched_setaffinity (CPUピンニング)
    204, // sched_getaffinity
    218, // set_tid_address
    231, // exit_group
    234, // tgkill
    273, // set_robust_list
    309, // getcpu
    334, // rseq (Restartable Sequences)
    435, // clone3
    // ============================================
    // シグナル処理（Graceful Shutdown、Hot Reload）
    // ============================================
    13,  // rt_sigaction
    14,  // rt_sigprocmask
    15,  // rt_sigreturn
    219, // restart_syscall (B-252: SIGSTOP/SIGCONT・ptrace で止まった sleep の再開。無いと std の sleep が panic)
    131, // sigaltstack
    // ============================================
    // ユーザー・権限管理（権限降格用）
    // ============================================
    102, // getuid
    104, // getgid
    107, // geteuid
    108, // getegid
    110, // getppid
    // ============================================
    // 時間・タイマー
    // ============================================
    35,  // nanosleep
    228, // clock_gettime
    230, // clock_nanosleep
    // ============================================
    // その他必須
    // ============================================
    16,  // ioctl (ソケット、kTLS 設定)
    39,  // getpid
    63,  // uname (カーネルバージョン検出)
    157, // prctl (PR_SET_NAME、seccomp)。B-103: 以前は 147（sched_get_priority_min）を書いていた
    158, // arch_prctl
    302, // prlimit64
    318, // getrandom (TLS 乱数生成)
    // ============================================
    // ログファイル操作
    // ============================================
    74,  // fsync
    75,  // fdatasync
    77,  // ftruncate
    285, // fallocate
    // ============================================
    // イベント・タイマー（io_uring ランタイム・offload 必須）
    // ============================================
    283, // timerfd_create (未使用だが将来のタイマー機構用に予約)
    286, // timerfd_settime
    287, // timerfd_gettime
    290, // eventfd2 (io_uring イベント通知)
    293, // pipe2 (内部通信)
];

/// 許可するシステムコールのリスト (x86_64、reactor/epoll バックエンド、`--features epoll`)
///
/// io_uring 系 3 syscall（io_uring_setup/enter/register）を除外し、epoll 系
/// （epoll_create1/epoll_ctl/epoll_wait/epoll_pwait）を許可する。それ以外は
/// io_uring バックエンドと共通（ネットワーク・ファイル I/O・メモリ管理等）。
#[cfg(all(target_arch = "x86_64", veil_rt_reactor, target_os = "linux"))]
pub const ALLOWED_SYSCALLS: &[i64] = &[
    // ============================================
    // ファイル I/O（設定、証明書、ログ）
    // ============================================
    0,   // read
    1,   // write
    2, // open (musl の canonicalize/ファイルオープンが openat でなく open を使用。未許可だと static 配信が 404 になる)
    3, // close
    4, // stat (DNS解決: /etc/resolv.conf等)
    5, // fstat
    6, // lstat (DNS解決: シンボリックリンク確認)
    8, // lseek
    17, // pread64
    327, // preadv2 (静的配信のページキャッシュだけの読み取り RWF_NOWAIT。F-304)
    18, // pwrite64
    19, // readv
    20, // writev
    21, // access (DNS解決: ファイルアクセス権確認)
    40, // sendfile (kTLS ゼロコピー転送)
    72, // fcntl
    79, // getcwd (canonicalize() で使用)
    89, // readlink (canonicalize() で使用: 設定の読み込み・ルートのディレクトリを開くとき。ルートの下のリンクは 267)
    267, // readlinkat (静的配信の fd からリンクを解決する経路がディレクトリの fd から読む。B-621 の 3 回目。aarch64 の表・コンテナのプロファイル・systemd の @file-system は前から許す)
    257, // openat
    437, // openat2 (RESOLVE_BENEATH 静的配信封じ込め、F-153。ENOSYS/EPERM 時は canonicalize フォールバックへ自動的に落ちる)
    // B-220: UDS のリスナー（ワーカーが dup）・ディスクのスピルオーバー（一時ファイルとディレクトリ）・終了時の UDS の unlink。
    // B-219: TSYNC で全スレッドに掛かるので、ACME の証明書の保存（mkdir・一時ファイルの rename・chmod）も要る。
    32,  // dup
    292, // dup3
    87,  // unlink
    263, // unlinkat
    83,  // mkdir
    258, // mkdirat
    82,  // rename
    264, // renameat
    316, // renameat2
    90,  // chmod
    91,  // fchmod
    268, // fchmodat
    446, // landlock_restrict_self（B-219: 先に作った制御プレーンのスレッドが後から自分に Landlock を掛ける。制限を足すだけ）
    262, // newfstatat
    269, // faccessat (新しめの libc がファイルアクセス確認で使用)
    275, // splice (kTLS ゼロコピー転送、reactor の非ブロッキング splice(2) 転送)
    332, // statx (非同期ファイル I/O offload で使用)
    439, // faccessat2 (glibc 2.33+/musl のファイル存在・権限確認。未許可だと静的配信が 404 になる)
    // 静的配信のディスク監視（`watch = true`、専用スレッド。F-272）
    217, // getdents64 (監視するディレクトリを辿る)
    254, // inotify_add_watch
    255, // inotify_rm_watch
    294, // inotify_init1
    // ============================================
    // DNS名前解決 (getaddrinfo)
    // ============================================
    7,  // poll (DNS応答待機 + reactor の readiness try-first チェック)
    53, // socketpair (NSS内部通信)
    // ============================================
    // ネットワーク（TCP/UDP ソケット）
    // ============================================
    41,  // socket
    42,  // connect
    43,  // accept
    44,  // sendto
    45,  // recvfrom
    46,  // sendmsg
    47,  // recvmsg
    48,  // shutdown
    49,  // bind
    50,  // listen
    51,  // getsockname
    52,  // getpeername
    54,  // setsockopt
    55,  // getsockopt
    288, // accept4
    299, // recvmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115/F-124。F-130 でホットパスは io_uring RECVMSG パイプラインへ移行済み、recvmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    307, // sendmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115。F-130 でホットパスは io_uring SENDMSG パイプラインへ移行済み、sendmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    // ============================================
    // メモリ管理（mimalloc、Huge Pages）
    // ============================================
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    12,  // brk
    25,  // mremap (mimalloc)
    28,  // madvise (mimalloc)
    149, // mlock
    150, // munlock
    151, // mlockall
    152, // munlockall
    325, // mlock2
    319, // memfd_create (HTTP/3 TLS証明書のLandlock対応用)
    // ============================================
    // スレッド・プロセス管理
    // ============================================
    24,  // sched_yield (スレッドスケジューリング)
    56,  // clone (スレッド作成)
    60,  // exit
    186, // gettid
    202, // futex (同期プリミティブ)
    203, // sched_setaffinity (CPUピンニング)
    204, // sched_getaffinity
    218, // set_tid_address
    231, // exit_group
    234, // tgkill
    273, // set_robust_list
    309, // getcpu
    334, // rseq (Restartable Sequences)
    435, // clone3
    // ============================================
    // シグナル処理（Graceful Shutdown、Hot Reload）
    // ============================================
    13,  // rt_sigaction
    14,  // rt_sigprocmask
    15,  // rt_sigreturn
    219, // restart_syscall (B-252: SIGSTOP/SIGCONT・ptrace で止まった sleep の再開。無いと std の sleep が panic)
    131, // sigaltstack
    // ============================================
    // ユーザー・権限管理（権限降格用）
    // ============================================
    102, // getuid
    104, // getgid
    107, // geteuid
    108, // getegid
    110, // getppid
    // ============================================
    // 時間・タイマー
    // ============================================
    35,  // nanosleep
    228, // clock_gettime
    230, // clock_nanosleep
    // ============================================
    // その他必須
    // ============================================
    16,  // ioctl (ソケット、kTLS 設定)
    39,  // getpid
    63,  // uname (カーネルバージョン検出)
    157, // prctl (PR_SET_NAME、seccomp)。B-103: 以前は 147（sched_get_priority_min）を書いていた
    158, // arch_prctl
    302, // prlimit64
    318, // getrandom (TLS 乱数生成)
    // ============================================
    // epoll（reactor バックエンドの readiness ランタイム本体）
    // ============================================
    232, // epoll_wait
    233, // epoll_ctl
    281, // epoll_pwait
    291, // epoll_create1 (EPOLL_CLOEXEC対応)
    // ============================================
    // ログファイル操作
    // ============================================
    74,  // fsync
    75,  // fdatasync
    77,  // ftruncate
    285, // fallocate
    // ============================================
    // イベント（offload 完了通知）
    // ============================================
    290, // eventfd2 (offload 完了通知。両バックエンド共通)
    293, // pipe2 (内部通信、splice 中継パイプ)
];

/// 許可するシステムコールのリスト (aarch64、io_uring バックエンド)
#[cfg(all(target_arch = "aarch64", veil_rt_uring))]
pub const ALLOWED_SYSCALLS: &[i64] = &[
    // ============================================
    // io_uring 関連（カスタム io_uring ランタイム必須）
    // ============================================
    425, // io_uring_setup
    426, // io_uring_enter
    427, // io_uring_register
    // ============================================
    // ファイル I/O
    // ============================================
    17,  // getcwd (canonicalize() で使用)
    48,  // faccessat (DNS解決: ファイルアクセス権確認)
    56,  // openat
    437, // openat2 (RESOLVE_BENEATH 静的配信封じ込め、F-153。ENOSYS/EPERM 時は canonicalize フォールバックへ自動的に落ちる)
    // B-220: UDS のリスナー（ワーカーが dup）・ディスクのスピルオーバー（一時ファイルとディレクトリ）・終了時の UDS の unlink。
    // B-219: TSYNC で全スレッドに掛かるので、ACME の証明書の保存（mkdir・一時ファイルの rename・chmod）も要る。
    // aarch64 には dup2・unlink・mkdir・rename・chmod が無く *at 系だけ。
    23,  // dup
    24,  // dup3
    35,  // unlinkat
    34,  // mkdirat
    38,  // renameat
    276, // renameat2
    52,  // fchmod
    53,  // fchmodat
    446, // landlock_restrict_self（B-219: 先に作った制御プレーンのスレッドが後から自分に Landlock を掛ける。制限を足すだけ）
    57,  // close
    62,  // lseek
    63,  // read
    64,  // write
    65,  // readv
    66,  // writev
    67,  // pread64
    286, // preadv2 (静的配信のページキャッシュだけの読み取り RWF_NOWAIT。F-304)
    68,  // pwrite64
    71,  // sendfile (kTLS ゼロコピー転送)
    73,  // ppoll (DNS応答待機)
    76,  // splice (kTLS ゼロコピー転送)
    78,  // readlinkat (canonicalize() と、静的配信の fd からリンクを解決する経路。B-621 の 3 回目)
    79,  // fstatat
    80,  // fstat
    291, // statx (非同期ファイル I/O offload で使用)
    439, // faccessat2 (glibc 2.33+/musl のファイル存在・権限確認。未許可だと静的配信が 404 になる)
    // 静的配信のディスク監視（`watch = true`、専用スレッド。F-272）
    61,  // getdents64 (監視するディレクトリを辿る)
    27,  // inotify_add_watch
    28,  // inotify_rm_watch
    26,  // inotify_init1
    199, // socketpair (NSS内部通信)
    // ============================================
    // ネットワーク
    // ============================================
    198, // socket
    200, // bind
    201, // listen
    202, // accept
    203, // connect
    204, // getsockname
    205, // getpeername
    206, // sendto
    207, // recvfrom
    208, // setsockopt
    209, // getsockopt
    210, // shutdown
    211, // sendmsg
    212, // recvmsg
    242, // accept4
    243, // recvmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115/F-124。F-130 でホットパスは io_uring RECVMSG パイプラインへ移行済み、recvmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    269, // sendmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115。F-130 でホットパスは io_uring SENDMSG パイプラインへ移行済み、sendmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    // ============================================
    // メモリ管理
    // ============================================
    214, // brk
    215, // munmap
    222, // mmap
    226, // mprotect
    216, // mremap。B-103: 以前は 227（msync）を書いていた
    233, // madvise
    228, // mlock
    229, // munlock
    230, // mlockall
    284, // mlock2 (io_uring 登録バッファ。x86_64 と揃える。B-156)
    231, // munlockall
    279, // memfd_create (HTTP/3 TLS証明書のLandlock対応用)
    // ============================================
    // スレッド・プロセス管理
    // ============================================
    93,  // exit
    94,  // exit_group
    96,  // set_tid_address
    98,  // futex
    99,  // set_robust_list
    122, // sched_setaffinity
    123, // sched_getaffinity
    131, // tgkill
    178, // gettid
    220, // clone
    435, // clone3
    293, // rseq（glibc 2.35+ がスレッドごとに登録する。ENOSYS 以外で失敗すると "Fatal glibc error: rseq registration failed" で abort。B-156）
    124, // sched_yield（x86_64 と揃える。B-156）
    168, // getcpu（x86_64 と揃える。B-156）
    // ============================================
    // シグナル処理
    // ============================================
    132, // sigaltstack
    134, // rt_sigaction
    135, // rt_sigprocmask
    139, // rt_sigreturn
    128, // restart_syscall (B-252: SIGSTOP/SIGCONT・ptrace で止まった sleep の再開。無いと std の sleep が panic)
    // ============================================
    // ユーザー・権限管理
    // ============================================
    148, // getresuid
    150, // getresgid
    172, // getpid
    173, // getppid
    174, // getuid
    175, // geteuid
    176, // getgid
    177, // getegid
    // ============================================
    // 時間・タイマー
    // ============================================
    101, // nanosleep
    113, // clock_gettime
    115, // clock_nanosleep
    // ============================================
    // その他必須
    // ============================================
    25,  // fcntl
    29,  // ioctl
    160, // uname（B-103: 以前は 63 = read を uname として重複記載していた）
    167, // prctl
    261, // prlimit64
    278, // getrandom
    // ============================================
    // ログファイル操作
    // ============================================
    82, // fsync
    83, // fdatasync
    46, // ftruncate
    47, // fallocate
    // ============================================
    // イベント・タイマー（io_uring ランタイム・offload 必須）
    // ============================================
    85, // timerfd_create (未使用だが将来のタイマー機構用に予約)
    86, // timerfd_settime
    87, // timerfd_gettime
    19, // eventfd2 (io_uring イベント通知)
    59, // pipe2 (内部通信)
];

/// 許可するシステムコールのリスト (aarch64、reactor/epoll バックエンド、`--features epoll`)
///
/// io_uring 系 3 syscall を除外し、epoll 系（epoll_create1/epoll_ctl/epoll_pwait）を許可する。
/// それ以外は io_uring バックエンドと共通。
// 表は Linux syscall 番号のため target_os = "linux" 限定（FreeBSD/OpenBSD の
// kqueue reactor ビルドでは seccomp 自体が存在せず、この表は使われない。F-120 Phase 4）。
#[cfg(all(target_arch = "aarch64", veil_rt_reactor, target_os = "linux"))]
pub const ALLOWED_SYSCALLS: &[i64] = &[
    // ============================================
    // ファイル I/O
    // ============================================
    17,  // getcwd (canonicalize() で使用)
    48,  // faccessat (DNS解決: ファイルアクセス権確認)
    56,  // openat
    437, // openat2 (RESOLVE_BENEATH 静的配信封じ込め、F-153。ENOSYS/EPERM 時は canonicalize フォールバックへ自動的に落ちる)
    // B-220: UDS のリスナー（ワーカーが dup）・ディスクのスピルオーバー（一時ファイルとディレクトリ）・終了時の UDS の unlink。
    // B-219: TSYNC で全スレッドに掛かるので、ACME の証明書の保存（mkdir・一時ファイルの rename・chmod）も要る。
    // aarch64 には dup2・unlink・mkdir・rename・chmod が無く *at 系だけ。
    23,  // dup
    24,  // dup3
    35,  // unlinkat
    34,  // mkdirat
    38,  // renameat
    276, // renameat2
    52,  // fchmod
    53,  // fchmodat
    446, // landlock_restrict_self（B-219: 先に作った制御プレーンのスレッドが後から自分に Landlock を掛ける。制限を足すだけ）
    57,  // close
    62,  // lseek
    63,  // read
    64,  // write
    65,  // readv
    66,  // writev
    67,  // pread64
    286, // preadv2 (静的配信のページキャッシュだけの読み取り RWF_NOWAIT。F-304)
    68,  // pwrite64
    71,  // sendfile (kTLS ゼロコピー転送)
    73,  // ppoll (DNS応答待機 + reactor の readiness try-first チェック)
    76,  // splice (kTLS ゼロコピー転送、reactor の非ブロッキング splice(2) 転送)
    78,  // readlinkat (canonicalize() と、静的配信の fd からリンクを解決する経路。B-621 の 3 回目)
    79,  // fstatat
    80,  // fstat
    291, // statx (非同期ファイル I/O offload で使用)
    439, // faccessat2 (glibc 2.33+/musl のファイル存在・権限確認。未許可だと静的配信が 404 になる)
    // 静的配信のディスク監視（`watch = true`、専用スレッド。F-272）
    61,  // getdents64 (監視するディレクトリを辿る)
    27,  // inotify_add_watch
    28,  // inotify_rm_watch
    26,  // inotify_init1
    199, // socketpair (NSS内部通信)
    // ============================================
    // ネットワーク
    // ============================================
    198, // socket
    200, // bind
    201, // listen
    202, // accept
    203, // connect
    204, // getsockname
    205, // getpeername
    206, // sendto
    207, // recvfrom
    208, // setsockopt
    209, // getsockopt
    210, // shutdown
    211, // sendmsg
    212, // recvmsg
    242, // accept4
    243, // recvmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115/F-124。F-130 でホットパスは io_uring RECVMSG パイプラインへ移行済み、recvmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    269, // sendmmsg (DNS解決 + HTTP/3 フォールバック経路: F-115。F-130 でホットパスは io_uring SENDMSG パイプラインへ移行済み、sendmmsg は VEIL_H3_MULTISHOT=0/reactor ビルド専用)
    // ============================================
    // メモリ管理
    // ============================================
    214, // brk
    215, // munmap
    222, // mmap
    226, // mprotect
    216, // mremap。B-103: 以前は 227（msync）を書いていた
    233, // madvise
    228, // mlock
    229, // munlock
    230, // mlockall
    284, // mlock2 (io_uring 登録バッファ。x86_64 と揃える。B-156)
    231, // munlockall
    279, // memfd_create (HTTP/3 TLS証明書のLandlock対応用)
    // ============================================
    // スレッド・プロセス管理
    // ============================================
    93,  // exit
    94,  // exit_group
    96,  // set_tid_address
    98,  // futex
    99,  // set_robust_list
    122, // sched_setaffinity
    123, // sched_getaffinity
    131, // tgkill
    178, // gettid
    220, // clone
    435, // clone3
    293, // rseq（glibc 2.35+ がスレッドごとに登録する。ENOSYS 以外で失敗すると "Fatal glibc error: rseq registration failed" で abort。B-156）
    124, // sched_yield（x86_64 と揃える。B-156）
    168, // getcpu（x86_64 と揃える。B-156）
    // ============================================
    // シグナル処理
    // ============================================
    132, // sigaltstack
    134, // rt_sigaction
    135, // rt_sigprocmask
    139, // rt_sigreturn
    128, // restart_syscall (B-252: SIGSTOP/SIGCONT・ptrace で止まった sleep の再開。無いと std の sleep が panic)
    // ============================================
    // ユーザー・権限管理
    // ============================================
    148, // getresuid
    150, // getresgid
    172, // getpid
    173, // getppid
    174, // getuid
    175, // geteuid
    176, // getgid
    177, // getegid
    // ============================================
    // 時間・タイマー
    // ============================================
    101, // nanosleep
    113, // clock_gettime
    115, // clock_nanosleep
    // ============================================
    // その他必須
    // ============================================
    25,  // fcntl
    29,  // ioctl
    160, // uname（B-103: 以前は 63 = read を uname として重複記載していた）
    167, // prctl
    261, // prlimit64
    278, // getrandom
    // ============================================
    // epoll（reactor バックエンドの readiness ランタイム本体）
    // ============================================
    20, // epoll_create1
    21, // epoll_ctl
    22, // epoll_pwait
    // ============================================
    // ログファイル操作
    // ============================================
    82, // fsync
    83, // fdatasync
    46, // ftruncate
    47, // fallocate
    // ============================================
    // イベント（offload 完了通知）
    // ============================================
    19, // eventfd2 (offload 完了通知。両バックエンド共通)
    59, // pipe2 (内部通信、splice 中継パイプ)
];

// ====================
// セキュリティ設定
// ====================

/// seccomp モード
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeccompMode {
    /// 無効
    #[default]
    Disabled,
    /// ログのみ（違反をログに記録、ブロックしない）
    Log,
    /// 厳格（違反したプロセスをSIGKILL）
    Strict,
    /// フィルタ（違反をEPERMで拒否）
    Filter,
}

impl SeccompMode {
    /// 文字列からSeccompModeを解析（std::str::FromStr と紛らわしいため独自名）
    pub fn parse_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            // 未設定（空文字）は既定の無効。警告は出さない（設定省略は正当なため）。
            "" | "disabled" | "off" | "none" => SeccompMode::Disabled,
            "log" | "audit" => SeccompMode::Log,
            "strict" | "kill" => SeccompMode::Strict,
            "filter" | "errno" | "deny" => SeccompMode::Filter,
            _ => {
                warn!("Unknown seccomp mode '{}', defaulting to disabled", s);
                SeccompMode::Disabled
            }
        }
    }
}

/// セキュリティ設定
#[derive(Debug, Clone)]
pub struct SecurityConfig {
    /// io_uring の操作制限（IORING_REGISTER_RESTRICTIONS）
    ///
    /// 制限の適用自体はカスタム io_uring ランタイムが各ワーカースレッドの
    /// リング生成時（`runtime::executor::init_ring`）に行う。本フラグは
    /// 状態レポート用の情報フラグであり、ここで追加の適用処理は行わない。
    pub enable_io_uring_restrictions: bool,

    /// seccomp フィルタを有効化
    pub enable_seccomp: bool,

    /// seccomp モード
    pub seccomp_mode: SeccompMode,

    /// Landlock を有効化（Linux 5.13+）
    pub enable_landlock: bool,

    /// 読み取り専用ファイルシステムパス（Landlock用）
    pub landlock_read_paths: Vec<String>,

    /// 読み書き可能ファイルシステムパス（Landlock用）  
    pub landlock_write_paths: Vec<String>,
}

impl Default for SecurityConfig {
    /// デフォルトのセキュリティ設定
    ///
    /// # 本番環境での推奨設定
    ///
    /// ```toml
    /// [security]
    /// enable_seccomp = true
    /// seccomp_mode = "filter"
    /// enable_landlock = true
    /// landlock_read_paths = ["/etc/veil", "/usr", "/lib", "/lib64"]
    /// landlock_write_paths = ["/var/log/veil"]
    /// ```
    ///
    /// # 導入時の推奨手順
    ///
    /// 1. まず `seccomp_mode = "log"` で動作確認
    /// 2. `journalctl | grep seccomp` でブロックされるシステムコールを確認
    /// 3. 問題がなければ `seccomp_mode = "filter"` に変更
    fn default() -> Self {
        Self {
            enable_io_uring_restrictions: false,
            enable_seccomp: false,
            seccomp_mode: SeccompMode::Disabled,
            enable_landlock: false,
            landlock_read_paths: vec![
                "/etc".to_string(),
                "/usr".to_string(),
                "/lib".to_string(),
                "/lib64".to_string(),
            ],
            landlock_write_paths: vec!["/var/log".to_string(), "/tmp".to_string()],
        }
    }
}

// ====================
// カーネルバージョン検出
// ====================

/// カーネルバージョン情報
#[derive(Debug, Clone)]
pub struct KernelVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl KernelVersion {
    /// 現在のカーネルバージョンを取得（Unix 版: `uname(2)`）
    #[cfg(unix)]
    pub fn current() -> io::Result<Self> {
        let uname = nix::sys::utsname::uname().map_err(|e| io::Error::other(e.to_string()))?;
        let release = uname.release().to_string_lossy();

        // パース: "5.15.0-generic" -> (5, 15, 0)
        let parts: Vec<&str> = release.split(['.', '-']).collect();

        let major = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let patch = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);

        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    /// 現在の OS バージョンを取得（Windows 版）。
    ///
    /// `supports_uring_restrictions`/`supports_seccomp`/`supports_landlock` は
    /// いずれも Linux 固有機能の可否判定のため、Windows では常に `false` を返せば十分
    /// （呼び出し側 `apply_security_restrictions` はこれらの feature が有効な場合のみ
    /// バージョンを参照し、Windows では該当 feature 自体を利用しない）。バージョン
    /// 番号そのものは意味を持たないため `0.0.0` を返す。
    #[cfg(windows)]
    pub fn current() -> io::Result<Self> {
        Ok(Self {
            major: 0,
            minor: 0,
            patch: 0,
        })
    }

    /// io_uring制限がサポートされているか (5.10+)
    pub fn supports_uring_restrictions(&self) -> bool {
        (self.major, self.minor) >= (5, 10)
    }

    /// seccompがサポートされているか (3.17+)
    pub fn supports_seccomp(&self) -> bool {
        (self.major, self.minor) >= (3, 17)
    }

    /// Landlockがサポートされているか (5.13+)
    pub fn supports_landlock(&self) -> bool {
        (self.major, self.minor) >= (5, 13)
    }
}

impl std::fmt::Display for KernelVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

// ====================
// セキュリティ制限の適用
// ====================

/// seccomp の下での実行可能なメモリの作成（`mmap`・`mprotect` の `PROT_EXEC`。F-25）の扱い（B-404）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecMemory {
    /// 制限しない（seccomp を掛けていない）
    Allowed,
    /// 通すが記録する（`log`）
    Logged,
    /// 拒否する（`filter`・`strict`）
    Denied,
}

/// [`ExecMemory`] を数にしたもの（0 = Allowed、1 = Logged、2 = Denied）。seccomp を掛けた後に 1 度だけ書く
static EXEC_MEMORY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// このプロセスで実行可能なメモリを作れるか（B-404）。WASM のモジュールをネイティブのコードへコンパイルできるかの
/// 判断に使う（設定のリロードのときだけ見る）
pub fn exec_memory() -> ExecMemory {
    match EXEC_MEMORY.load(std::sync::atomic::Ordering::Relaxed) {
        1 => ExecMemory::Logged,
        2 => ExecMemory::Denied,
        _ => ExecMemory::Allowed,
    }
}

/// セキュリティ制限を適用
///
/// 権限降格後、ワーカースレッド起動前に呼び出すことを推奨。
///
/// # 適用順序
///
/// 1. io_uring制限（カスタムランタイムがワーカーごとのリング生成時に適用済み。ここでは状態報告のみ）
/// 2. Landlockファイルシステム制限
/// 3. seccompシステムコール制限（最後に適用）
///
/// # エラー
///
/// 制限の適用に失敗した場合はエラーを返します。
/// カーネルバージョンが要件を満たさない場合もエラーを返します。
pub fn apply_security_restrictions(config: &SecurityConfig) -> io::Result<()> {
    let kernel = KernelVersion::current()?;
    info!(
        "Kernel version: {} - Checking security feature support",
        kernel
    );

    // 1. io_uring制限
    //
    // IORING_REGISTER_RESTRICTIONS はリングごとの機構のため、各ワーカースレッドが
    // リング生成時（runtime::executor::init_ring）に PROXY_ALLOWED_OPCODES で適用する。
    // ここではカーネルサポート状況の報告のみ行う。reactor（epoll）バックエンドは
    // io_uring リング自体を持たないため、フラグが立っていても適用対象が無い旨を
    // 警告する（F-120 Phase 2: バックエンド別 syscall 許可リストは security.rs 内の
    // ALLOWED_SYSCALLS 側で分割済み）。
    #[cfg(veil_rt_uring)]
    if config.enable_io_uring_restrictions {
        if kernel.supports_uring_restrictions() {
            info!(
                "io_uring restrictions: applied per-worker by runtime at ring init ({} opcodes allowed)",
                crate::runtime::executor::PROXY_ALLOWED_OPCODES.len()
            );
        } else {
            warn!(
                "io_uring restrictions require Linux 5.10+ (current: {}); runtime falls back to unrestricted rings",
                kernel
            );
        }
    }
    #[cfg(veil_rt_reactor)]
    if config.enable_io_uring_restrictions {
        warn!(
            "enable_io_uring_restrictions is set but this build uses the reactor (epoll) \
             runtime backend, which has no io_uring ring to restrict; ignoring"
        );
    }

    // 2. Landlock
    if config.enable_landlock {
        if kernel.supports_landlock() {
            apply_landlock(config)?; // エラーを返すように変更
            info!("Landlock filesystem restrictions applied");
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("Landlock requires Linux 5.13+ (current: {})", kernel),
            ));
        }
    }

    // 3. seccomp（最後に適用 - 不可逆）
    if config.enable_seccomp && config.seccomp_mode != SeccompMode::Disabled {
        if kernel.supports_seccomp() {
            apply_seccomp(config)?; // 既にエラーを返している
            let exec_memory = match config.seccomp_mode {
                SeccompMode::Log => 1,
                SeccompMode::Filter | SeccompMode::Strict => 2,
                SeccompMode::Disabled => 0,
            };
            if cfg!(target_os = "linux") {
                EXEC_MEMORY.store(exec_memory, std::sync::atomic::Ordering::Relaxed);
            }
            info!("seccomp filter applied (mode: {:?})", config.seccomp_mode);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("seccomp requires Linux 3.17+ (current: {})", kernel),
            ));
        }
    }

    Ok(())
}

// ====================
// seccomp 実装
// ====================

/// seccompフィルタを適用
#[cfg(target_os = "linux")]
fn apply_seccomp(config: &SecurityConfig) -> io::Result<()> {
    // BPF プログラムを構築
    let filter = build_seccomp_filter(config.seccomp_mode)?;

    // PR_SET_NO_NEW_PRIVS を設定（seccomp前に必須）
    let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    debug!("PR_SET_NO_NEW_PRIVS set successfully");

    // seccomp フィルタを適用
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr() as *mut libc::sock_filter,
    };

    // B-219: prctl(PR_SET_SECCOMP) は呼んだスレッドにしか掛からず、先に作ったログ・設定リロード・証明書の
    // リロード・VDS・ACME・ヘルスチェック・Wasm の tick 等のスレッドが無制限のまま動いていた。seccomp(2) の
    // TSYNC で既存の全スレッドへ同じフィルタを同期する（no_new_privs も同期される）。同期できないスレッドが
    // あると正の値（そのスレッドの TID）が返るので、失敗として起動を止める。
    let ret = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &prog as *const libc::sock_fprog,
        )
    };

    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    if ret > 0 {
        return Err(io::Error::other(format!(
            "seccomp: could not synchronize the filter to thread {ret}"
        )));
    }

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_seccomp(_config: &SecurityConfig) -> io::Result<()> {
    warn!("seccomp is only available on Linux");
    Ok(())
}

/// BPF seccompフィルタを構築
#[cfg(target_os = "linux")]
fn build_seccomp_filter(mode: SeccompMode) -> io::Result<Vec<libc::sock_filter>> {
    // BPF 命令定数
    const BPF_LD: u16 = 0x00;
    const BPF_JMP: u16 = 0x05;
    const BPF_RET: u16 = 0x06;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;

    // seccomp データオフセット
    const OFFSET_ARCH: u32 = 4;
    const OFFSET_NR: u32 = 0;

    // アーキテクチャ
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000003e; // AUDIT_ARCH_X86_64

    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc00000b7; // AUDIT_ARCH_AARCH64

    // アクション
    let action_allow = 0x7fff0000u32; // SECCOMP_RET_ALLOW

    // B-254: Strict は 0（SECCOMP_RET_KILL_THREAD。違反したスレッドだけが黙って消え、残りは動き続ける）ではなく、
    // 文書どおりプロセスごと落とす。4.14 未満のカーネルは未知の動作の上位ビットを見ずに KILL_THREAD として扱う
    let action_deny = match mode {
        SeccompMode::Log => 0x7ffc0000u32,      // SECCOMP_RET_LOG
        SeccompMode::Strict => 0x80000000u32,   // SECCOMP_RET_KILL_PROCESS
        SeccompMode::Filter => 0x00050001u32,   // SECCOMP_RET_ERRNO | EPERM
        SeccompMode::Disabled => 0x7fff0000u32, // SECCOMP_RET_ALLOW (no-op)
    };

    // 1. アーキテクチャチェック
    let mut filter = vec![libc::sock_filter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARCH,
    }];
    filter.push(libc::sock_filter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1, // 次の命令へ
        jf: 0, // 拒否へ
        k: AUDIT_ARCH,
    });
    // アーキテクチャ不一致 -> 拒否
    filter.push(libc::sock_filter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: action_deny,
    });

    // 2. システムコール番号を読み込み
    filter.push(libc::sock_filter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_NR,
    });

    // ====================
    // 許可リストと引数の検査
    //
    // seccomp_data 構造体レイアウト:
    //   u32 nr       @ offset 0
    //   u32 arch     @ offset 4
    //   u64 ip       @ offset 8
    //   u64 args[n]  @ offset 16 + 8n（BPF は 32bit 単位で読む。リトルエンディアンでは下位 32bit がこの位置）
    //
    // F-278: syscall ごとに「JEQ nr（一致しなければ自分のブロックを飛ばす）+ ブロック（必ず RET で終わる）」を
    // 並べ、最後に DENY を置く。ジャンプは全てブロック内の短い距離なので、許可リストが長くなっても BPF の
    // u8 のジャンプ幅（255）を超えない（以前は表の末尾の共通の ALLOW へ飛んでいて、約 250 を超えると黙って壊れた）。
    // 引数を見るブロックは accumulator を引数で上書きするが、どの道も RET で終わるので次の JEQ には戻らない。
    // ====================
    let checks = seccomp_arg_checks();
    let syscall_count = ALLOWED_SYSCALLS.len();
    for &syscall in ALLOWED_SYSCALLS {
        let nr = syscall as u32;
        let block = seccomp_block(
            checks.iter().find(|(n, _)| *n == nr).map(|(_, c)| c),
            action_allow,
            action_deny,
        );
        let skip = u8::try_from(block.len())
            .map_err(|_| io::Error::other("seccomp: argument check block too long"))?;
        filter.push(libc::sock_filter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: skip,
            k: nr,
        });
        filter.extend(block);
    }

    // リストにない -> 拒否
    filter.push(libc::sock_filter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: action_deny,
    });

    if filter.len() > u16::MAX as usize {
        return Err(io::Error::other("seccomp: filter too long"));
    }

    debug!(
        "Built seccomp filter with {} instructions for {} syscalls",
        filter.len(),
        syscall_count
    );

    Ok(filter)
}

/// syscall の引数の検査（F-25・F-278）。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
enum SeccompArgCheck {
    /// `args[arg]` の下位 32bit に `mask` のビットが 1 つでも立っていれば拒否（PROT_EXEC・名前空間の作成）
    DenyBits { arg: u32, mask: u32 },
    /// `args[arg]` の下位 32bit が列挙した値のどれかなら許可、他は拒否（ソケットのファミリ・ioctl・prctl・tgkill）
    AllowValues { arg: u32, values: Vec<u32> },
    /// 常にこの errno を返す（clone3 は ENOSYS にして libc を clone へフォールバックさせる。flags は
    /// 構造体の中にあって BPF から見えない）
    Errno(u32),
}

/// 引数を検査する syscall（番号, 検査）。番号は `ALLOWED_SYSCALLS` と同じく `libc::SYS_*` と照合する
/// （`test_seccomp_arg_checks_match_libc`）。
#[cfg(target_os = "linux")]
fn seccomp_arg_checks() -> Vec<(u32, SeccompArgCheck)> {
    use SeccompArgCheck::*;
    // 名前空間を作る clone のフラグ（スレッド作成では立たない）
    const CLONE_NS_MASK: u32 = (libc::CLONE_NEWNS
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET) as u32;
    // SAFETY: 引数無しの syscall
    let pid = unsafe { libc::getpid() } as u32;
    vec![
        // mmap・mprotect の prot は args[2]
        (
            libc::SYS_mmap as u32,
            DenyBits {
                arg: 2,
                mask: libc::PROT_EXEC as u32,
            },
        ),
        (
            libc::SYS_mprotect as u32,
            DenyBits {
                arg: 2,
                mask: libc::PROT_EXEC as u32,
            },
        ),
        // socket(domain, ..): 使うファミリだけ（AF_NETLINK は glibc の getaddrinfo の AI_ADDRCONFIG）
        (
            libc::SYS_socket as u32,
            AllowValues {
                arg: 0,
                values: vec![
                    libc::AF_UNIX as u32,
                    libc::AF_INET as u32,
                    libc::AF_INET6 as u32,
                    libc::AF_NETLINK as u32,
                ],
            },
        ),
        // ioctl(fd, request, ..): std の set_nonblocking（FIONBIO）・close-on-exec（FIOCLEX）、パイプの残量（FIONREAD）、
        // 端末の判定（TCGETS・TIOCGWINSZ。ログの出力先）
        (
            libc::SYS_ioctl as u32,
            AllowValues {
                arg: 1,
                values: vec![
                    libc::FIONBIO as u32,
                    libc::FIONREAD as u32,
                    libc::FIOCLEX as u32,
                    libc::FIONCLEX as u32,
                    libc::TCGETS as u32,
                    libc::TIOCGWINSZ as u32,
                ],
            },
        ),
        // prctl(option, ..): スレッド名（std・ランタイム）、no_new_privs（B-219 の Landlock を掛けるスレッド）、
        // seccomp の状態、bounding set の読み取り、無名メモリの名前（アロケータ）
        (
            libc::SYS_prctl as u32,
            AllowValues {
                arg: 0,
                values: vec![
                    libc::PR_SET_NAME as u32,
                    libc::PR_GET_NAME as u32,
                    libc::PR_SET_NO_NEW_PRIVS as u32,
                    libc::PR_GET_NO_NEW_PRIVS as u32,
                    libc::PR_GET_SECCOMP as u32,
                    libc::PR_SET_SECCOMP as u32,
                    libc::PR_CAPBSET_READ as u32,
                    libc::PR_GET_DUMPABLE as u32,
                    libc::PR_SET_VMA as u32,
                ],
            },
        ),
        // clone(flags, ..): スレッドは作れるが名前空間は作れない
        (
            libc::SYS_clone as u32,
            DenyBits {
                arg: 0,
                mask: CLONE_NS_MASK,
            },
        ),
        (libc::SYS_clone3 as u32, Errno(libc::ENOSYS as u32)),
        // tgkill(tgid, tid, sig): 自分のプロセスのスレッドだけ
        (
            libc::SYS_tgkill as u32,
            AllowValues {
                arg: 0,
                values: vec![pid],
            },
        ),
    ]
}

/// 1 つの syscall のブロック（JEQ nr の直後に置く。必ず RET で終わる）。
#[cfg(target_os = "linux")]
fn seccomp_block(
    check: Option<&SeccompArgCheck>,
    action_allow: u32,
    action_deny: u32,
) -> Vec<libc::sock_filter> {
    const BPF_LD_W_ABS: u16 = 0x20; // BPF_LD(0x00) | BPF_W(0x00) | BPF_ABS(0x20)
    const BPF_RET_K: u16 = 0x06;
    const BPF_JEQ_K: u16 = 0x05 | 0x10;
    const BPF_JSET_K: u16 = 0x05 | 0x40;
    let ret = |k| libc::sock_filter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k,
    };
    let load_arg = |arg: u32| libc::sock_filter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: 16 + 8 * arg,
    };
    match check {
        None => vec![ret(action_allow)],
        Some(SeccompArgCheck::DenyBits { arg, mask }) => vec![
            load_arg(*arg),
            // ビットが立っていれば 1 つ先（DENY）へ
            libc::sock_filter {
                code: BPF_JSET_K,
                jt: 1,
                jf: 0,
                k: *mask,
            },
            ret(action_allow),
            ret(action_deny),
        ],
        Some(SeccompArgCheck::AllowValues { arg, values }) => {
            let n = values.len();
            let mut v = vec![load_arg(*arg)];
            for (j, &value) in values.iter().enumerate() {
                // 一致したら残りの JEQ と DENY を飛ばして ALLOW へ
                v.push(libc::sock_filter {
                    code: BPF_JEQ_K,
                    jt: (n - j) as u8,
                    jf: 0,
                    k: value,
                });
            }
            v.push(ret(action_deny));
            v.push(ret(action_allow));
            v
        }
        Some(SeccompArgCheck::Errno(errno)) => vec![ret(0x0005_0000 | (errno & 0xffff))],
    }
}

// ====================
// Landlock 実装
// ====================

/// Landlockファイルシステム制限を適用
///
/// Landlock ABI バージョン対応:
/// - ABI v1 (Linux 5.13+): 基本的なファイルシステムアクセス制御
/// - ABI v2 (Linux 5.19+): ファイル参照権限
/// - ABI v3 (Linux 6.2+):  TRUNCATE権限
/// - ABI v4 (Linux 6.7+):  ioctl権限
///
/// 利用可能な最高のABIバージョンを自動検出して使用します。
#[cfg(target_os = "linux")]
fn apply_landlock(config: &SecurityConfig) -> io::Result<()> {
    use std::os::unix::io::RawFd;

    // Landlock システムコール番号
    const LANDLOCK_CREATE_RULESET: i64 = 444;
    const LANDLOCK_ADD_RULE: i64 = 445;
    const LANDLOCK_RESTRICT_SELF: i64 = 446;

    // ============================================
    // Landlock アクセス権限 (ABI v1-v4)
    // ============================================

    // ABI v1 (Linux 5.13+) - 基本権限
    // B-230: EXECUTE・MAKE_CHAR/SOCK/FIFO/BLOCK/SYM も handled に入れて制限する（Landlock は handled に無い
    // アクセスを制限しないので、以前は書き込みを許した外でもシンボリックリンク・ソケット・FIFO を作れた）。
    // EXECUTE はどのパスにも許さない（サンドボックスの後に execve しない）。
    const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    // 制限するだけで、どのパスにも許さないアクセス（MAKE_SOCK は書き込みパスに許す）
    const DENIED_EVERYWHERE: u64 = LANDLOCK_ACCESS_FS_EXECUTE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM;

    // ABI v2 (Linux 5.19+) - ファイル参照権限
    const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;

    // ABI v3 (Linux 6.2+) - TRUNCATE権限
    const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    // ABI v4 (Linux 6.7+) - ioctl権限
    const LANDLOCK_ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;

    // ruleset_attr 構造体
    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    // path_beneath_attr 構造体
    #[repr(C)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: RawFd,
    }

    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    // ============================================
    // Landlock ABI バージョン検出
    // ============================================
    let abi_version = landlock_abi_version();

    if abi_version < 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Landlock is not supported on this kernel",
        ));
    }

    info!("Landlock: ABI version {} detected", abi_version);

    // ABIバージョンに応じたアクセス権限を設定
    // 注意: ABIバージョンと権限の対応
    //   - ABI v1 (5.13+): 基本ファイルシステム権限
    //   - ABI v2 (5.19+): REFER権限追加
    //   - ABI v3 (6.2+):  TRUNCATE権限追加
    //   - ABI v4 (6.7+):  ネットワーク制限サポート（FSは変更なし）
    //   - ABI v5 (6.10+): IOCTL_DEV権限追加
    let (read_access, write_access) = match abi_version {
        1 => {
            // ABI v1: 基本権限のみ
            let read = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
            let write = read
                | LANDLOCK_ACCESS_FS_WRITE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_DIR
                | LANDLOCK_ACCESS_FS_MAKE_REG
                | LANDLOCK_ACCESS_FS_MAKE_DIR;
            (read, write)
        }
        2 => {
            // ABI v2: REFER権限追加
            let read = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
            let write = read
                | LANDLOCK_ACCESS_FS_WRITE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_DIR
                | LANDLOCK_ACCESS_FS_MAKE_REG
                | LANDLOCK_ACCESS_FS_MAKE_DIR
                | LANDLOCK_ACCESS_FS_REFER;
            (read, write)
        }
        3 | 4 => {
            // ABI v3-v4: TRUNCATE権限追加
            // 注: ABI v4はネットワーク制限を追加するが、FS権限は変更なし
            let read = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
            let write = read
                | LANDLOCK_ACCESS_FS_WRITE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_DIR
                | LANDLOCK_ACCESS_FS_MAKE_REG
                | LANDLOCK_ACCESS_FS_MAKE_DIR
                | LANDLOCK_ACCESS_FS_REFER
                | LANDLOCK_ACCESS_FS_TRUNCATE;
            (read, write)
        }
        _ => {
            // ABI v5+: IOCTL_DEV権限追加（Linux 6.10+）
            let read = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
            let write = read
                | LANDLOCK_ACCESS_FS_WRITE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_FILE
                | LANDLOCK_ACCESS_FS_REMOVE_DIR
                | LANDLOCK_ACCESS_FS_MAKE_REG
                | LANDLOCK_ACCESS_FS_MAKE_DIR
                | LANDLOCK_ACCESS_FS_REFER
                | LANDLOCK_ACCESS_FS_TRUNCATE
                | LANDLOCK_ACCESS_FS_IOCTL_DEV;
            (read, write)
        }
    };

    // B-230: 書き込みパスでは UDS（`listen_unix` 等）を作れるようにする
    let write_access = write_access | LANDLOCK_ACCESS_FS_MAKE_SOCK;

    // ルールセット作成
    let attr = LandlockRulesetAttr {
        handled_access_fs: write_access | DENIED_EVERYWHERE,
        handled_access_net: 0,
    };

    let ruleset_fd: RawFd = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        ) as RawFd
    };

    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // F-345: ファイルを何も許さない ruleset（全体と同じアクセスを扱い、規則を足さない）。ネットワークの入力を解析する
    // 制御のスレッド（VDS・ACME の発行）が `landlock_deny_files_current_thread` で自分に掛ける。landlock_create_ruleset は
    // seccomp の許可に無いので、ここ（seccomp の前）で作っておく（起動の後には作れない）
    let no_fs_fd: RawFd = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        ) as RawFd
    };
    if no_fs_fd < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(ruleset_fd) };
        return Err(e);
    }

    // F-345: 制御プレーンの名前解決のスレッド（`ctrl_http` の `veil-ctrl-dns-N`）の ruleset。全体の許可
    // （`landlock_read_paths`）に頼らず、名前解決が読む場所の読み取りだけを許す（扱うアクセスは ABI が知る全部なので、
    // それ以外は全部拒む）。全体と同じく、seccomp の前のここでしか作れない
    #[cfg(any(feature = "vds", feature = "acme"))]
    {
        debug_assert_eq!(attr.handled_access_fs, landlock_fs_rights(abi_version));
        let (paths, warnings) = resolver_read_paths(
            &RESOLVER_BASE_DIRS,
            &RESOLVER_FILES,
            &config.landlock_read_paths,
        );
        // 制御プレーンの名前解決のスレッドを作っていない起動（VDS も ACME も使わない）では、読めなくても困らない
        // （`full` のビルドはどちらの設定が無くてもここを通る）ので、警告にしない
        let in_use = crate::ctrl_http::resolver_started();
        for w in warnings {
            if in_use {
                warn!("{}", w);
            } else {
                debug!("{}", w);
            }
        }
        match create_read_only_ruleset(attr.handled_access_fs, &paths) {
            Ok(fd) => LANDLOCK_RESOLVER_FD.store(fd, std::sync::atomic::Ordering::Release),
            Err(e) => {
                unsafe {
                    libc::close(ruleset_fd);
                    libc::close(no_fs_fd);
                }
                return Err(e);
            }
        }
    }

    // 読み取り専用パスのルール追加
    for path in &config.landlock_read_paths {
        // 空パスをスキップ
        if path.is_empty() {
            continue;
        }
        // B-230: 開けないパス・追加に失敗したルールは黙って飛ばさず警告する（そのパスへのアクセスは拒否される）
        let fd = match std::fs::File::open(path) {
            Ok(fd) => fd,
            Err(e) => {
                warn!(
                    "Landlock: cannot open {} ({}); access to it will be denied",
                    path, e
                );
                continue;
            }
        };
        use std::os::unix::io::AsRawFd;
        // 通常のファイルに付けるルールは、ファイルに意味のあるアクセスだけにする（ディレクトリ用のビットを含むと EINVAL）
        let is_dir = fd.metadata().map(|m| m.is_dir()).unwrap_or(false);
        let allowed = if is_dir {
            read_access
        } else {
            read_access
                & (LANDLOCK_ACCESS_FS_READ_FILE
                    | LANDLOCK_ACCESS_FS_WRITE_FILE
                    | LANDLOCK_ACCESS_FS_TRUNCATE
                    | LANDLOCK_ACCESS_FS_IOCTL_DEV)
        };
        let path_attr = LandlockPathBeneathAttr {
            allowed_access: allowed,
            parent_fd: fd.as_raw_fd(),
        };
        let ret = unsafe {
            libc::syscall(
                LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &path_attr as *const LandlockPathBeneathAttr,
                0u32,
            )
        };
        if ret < 0 {
            warn!(
                "Landlock: could not add a read-only rule for {}: {}",
                path,
                io::Error::last_os_error()
            );
        } else {
            debug!("Landlock: Added read-only rule for {}", path);
        }
    }

    // 読み書きパスのルール追加
    for path in &config.landlock_write_paths {
        // 空パスをスキップ
        if path.is_empty() {
            continue;
        }
        // B-230: 開けないパス・追加に失敗したルールは黙って飛ばさず警告する（そのパスへのアクセスは拒否される）
        let fd = match std::fs::File::open(path) {
            Ok(fd) => fd,
            Err(e) => {
                warn!(
                    "Landlock: cannot open {} ({}); access to it will be denied",
                    path, e
                );
                continue;
            }
        };
        use std::os::unix::io::AsRawFd;
        // 通常のファイルに付けるルールは、ファイルに意味のあるアクセスだけにする（ディレクトリ用のビットを含むと EINVAL）
        let is_dir = fd.metadata().map(|m| m.is_dir()).unwrap_or(false);
        let allowed = if is_dir {
            write_access
        } else {
            write_access
                & (LANDLOCK_ACCESS_FS_READ_FILE
                    | LANDLOCK_ACCESS_FS_WRITE_FILE
                    | LANDLOCK_ACCESS_FS_TRUNCATE
                    | LANDLOCK_ACCESS_FS_IOCTL_DEV)
        };
        let path_attr = LandlockPathBeneathAttr {
            allowed_access: allowed,
            parent_fd: fd.as_raw_fd(),
        };
        let ret = unsafe {
            libc::syscall(
                LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &path_attr as *const LandlockPathBeneathAttr,
                0u32,
            )
        };
        if ret < 0 {
            warn!(
                "Landlock: could not add a read-write rule for {}: {}",
                path,
                io::Error::last_os_error()
            );
        } else {
            debug!("Landlock: Added read-write rule for {}", path);
        }
    }

    // ルールセットを適用
    let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if ret != 0 && unsafe { *libc::__errno_location() } != libc::EINVAL {
        // 既に設定済みの場合は無視
    }

    let ret = unsafe { libc::syscall(LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };

    if ret < 0 {
        let e = io::Error::last_os_error();
        unsafe {
            libc::close(ruleset_fd);
            libc::close(no_fs_fd);
        }
        #[cfg(any(feature = "vds", feature = "acme"))]
        {
            let fd = LANDLOCK_RESOLVER_FD.swap(-1, std::sync::atomic::Ordering::AcqRel);
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
        return Err(e);
    }

    // B-219: Landlock には seccomp の TSYNC に当たるものが無く、landlock_restrict_self は呼んだスレッドにしか掛からない。
    // ruleset を閉じずに残し、先に作られた制御プレーンのスレッドのうちファイルを使わないもの（ヘルスチェック・
    // Wasm の tick・Wasm の gRPC）が `landlock_restrict_current_thread` で自分に掛ける。
    LANDLOCK_RULESET_FD.store(ruleset_fd, std::sync::atomic::Ordering::Release);
    LANDLOCK_NO_FS_FD.store(no_fs_fd, std::sync::atomic::Ordering::Release);

    Ok(())
}

// B-219: apply_landlock が作った ruleset の fd（未適用なら -1）。
#[cfg(target_os = "linux")]
static LANDLOCK_RULESET_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

// F-345: apply_landlock が作った、ファイルを何も許さない ruleset の fd（未適用なら -1）。
#[cfg(target_os = "linux")]
static LANDLOCK_NO_FS_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

// F-345: apply_landlock が作った、制御プレーンの名前解決のスレッドの ruleset の fd（未適用なら -1）。
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
static LANDLOCK_RESOLVER_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// 走っているカーネルの Landlock の ABI の版（無ければ負）
#[cfg(target_os = "linux")]
fn landlock_abi_version() -> i32 {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    // SAFETY: 版を問うだけの呼び出し（attr は null・大きさ 0 と決まっている）
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        ) as i32
    }
}

/// その ABI の版が知る、ファイルシステムのアクセスの全部（v1 の 13 個・v2 の REFER・v3 の TRUNCATE・v5 の IOCTL_DEV）。
/// `apply_landlock` の全体の ruleset が扱うアクセスと同じ
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
fn landlock_fs_rights(abi: i32) -> u64 {
    let mut rights = (1u64 << 13) - 1;
    if abi >= 2 {
        rights |= 1 << 13;
    }
    if abi >= 3 {
        rights |= 1 << 14;
    }
    if abi >= 5 {
        rights |= 1 << 15;
    }
    rights
}

/// 制御プレーンの名前解決（glibc・musl の `getaddrinfo`）が読むファイル（F-345）
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
const RESOLVER_FILES: [&str; 6] = [
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/gai.conf",
    "/etc/host.conf",
    "/etc/services",
];

/// 制御プレーンの名前解決のスレッドに読ませるディレクトリ（名前解決の設定と、glibc が読み込む NSS のモジュール）
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
const RESOLVER_BASE_DIRS: [&str; 4] = ["/etc", "/usr", "/lib", "/lib64"];

/// 制御プレーンの名前解決のスレッドの ruleset が読み取りを許すパス（F-345）と、起動の警告の文。
///
/// `base` のディレクトリと、名前解決のファイル（`files`）のうち実体（シンボリックリンクを辿った先）が `base` の下に
/// 無いものの、実体を置くディレクトリ（systemd-resolved の `/etc/resolv.conf` → `/run/systemd/resolve/stub-resolv.conf`
/// なら `/run/systemd/resolve`）と、`read_paths`（設定の `landlock_read_paths`）。Landlock は辿った先の inode で判定する
/// ので、リンクの名前だけを許しても読めない。ファイルでなくディレクトリに許すのは、名前の付け替えで置き換わった
/// ファイルも読めるようにするため（ファイルの規則は元の inode に付く）。実体は作るときに 1 回だけ解決する。
/// ルートの直下の実体は、ルート全体でなくそのファイルだけを許す（名前の付け替えで置き換わると読めない）。
///
/// 先の無いリンク（作るときに先がまだ無い）は、リンクの鎖を字面で辿り（[`dangling_link_target_dir`]）、最後の先を置く
/// ディレクトリが在ってルートでなければ、そのディレクトリを許す（後で先ができれば読める）。何も許せなければ、ファイルと
/// 最後の先を示す警告の文を返す（呼び出し側が起動のログに出す）。リンクでない無いファイルは黙って飛ばす（無くてよい
/// ファイルがある。無いパスの規則は、作るとき `create_read_only_ruleset` が飛ばす）。
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
fn resolver_read_paths(
    base: &[&str],
    files: &[&str],
    read_paths: &[String],
) -> (Vec<std::path::PathBuf>, Vec<String>) {
    use std::path::{Path, PathBuf};
    // 理由付き allow: サンドボックスを掛けるとき（起動）に 1 回だけ呼ぶ
    #[allow(clippy::disallowed_methods)]
    let real = |p: &str| std::fs::canonicalize(p).ok();
    let real_base: Vec<PathBuf> = base.iter().filter_map(|b| real(b)).collect();
    let mut out: Vec<PathBuf> = base.iter().map(PathBuf::from).collect();
    let mut warnings = Vec::new();
    for f in files {
        let allow = match real(f) {
            Some(file) if real_base.iter().any(|b| file.starts_with(b)) => continue,
            // ルートの直下のファイルは、ルート全体でなくそのファイルだけを許す
            Some(file) => match file.parent() {
                Some(dir) if dir != Path::new("/") => dir.to_path_buf(),
                _ => file,
            },
            None => match dangling_link_target_dir(Path::new(f)) {
                DanglingLink::NotALink => continue,
                DanglingLink::Dir(dir) if real_base.iter().any(|b| dir.starts_with(b)) => continue,
                DanglingLink::Dir(dir) => dir,
                DanglingLink::Unallowable(target) => {
                    warnings.push(format!(
                        "Landlock: {} links to {}, which does not exist, and veil cannot allow its directory (it is \
                         missing or is /); the control-plane name resolution will not read it",
                        f,
                        target.display()
                    ));
                    continue;
                }
                DanglingLink::TooManyLinks(at) => {
                    warnings.push(format!(
                        "Landlock: {} is a loop or a chain of too many symbolic links (stopped at {}); the \
                         control-plane name resolution will not read it",
                        f,
                        at.display()
                    ));
                    continue;
                }
            },
        };
        if !out.contains(&allow) {
            out.push(allow);
        }
    }
    out.extend(
        read_paths
            .iter()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    );
    (out, warnings)
}

/// [`dangling_link_target_dir`] の答え
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
#[derive(Debug, PartialEq)]
enum DanglingLink {
    /// リンクでない（無いファイル）
    NotALink,
    /// 最後の先を置くディレクトリ（実体のパス。在って `/` でない）
    Dir(std::path::PathBuf),
    /// 許せない（最後の先を置くディレクトリが無い・`/`）。値は最後の先
    Unallowable(std::path::PathBuf),
    /// リンクの鎖が長すぎる（輪を含む）。値は辿るのをやめた所のリンク
    TooManyLinks(std::path::PathBuf),
}

/// 先の無いリンク `link` の鎖を字面で辿り（相対の先はそのリンクのあるディレクトリから。`MAX_HOPS` 回まで）、最後の先を
/// 置くディレクトリを返す（実体のパス。カーネルと同じく、ディレクトリの途中のリンクと `..` は `canonicalize` が解決する）
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
// 理由付き allow: サンドボックスを掛けるとき（起動）に 1 回だけ呼ぶ
#[allow(clippy::disallowed_methods)]
fn dangling_link_target_dir(link: &std::path::Path) -> DanglingLink {
    /// Linux がパスの解決で辿るリンクの数の上限（`MAXSYMLINKS`）と同じ
    const MAX_HOPS: usize = 40;
    let mut target = link.to_path_buf();
    let mut hops = 0;
    while let Ok(next) = std::fs::read_link(&target) {
        if hops == MAX_HOPS {
            return DanglingLink::TooManyLinks(target);
        }
        hops += 1;
        target = match target.parent() {
            Some(dir) if next.is_relative() => dir.join(next),
            _ => next,
        };
    }
    if hops == 0 {
        return DanglingLink::NotALink;
    }
    match target.parent().and_then(|d| std::fs::canonicalize(d).ok()) {
        Some(dir) if dir != std::path::Path::new("/") => DanglingLink::Dir(dir),
        _ => DanglingLink::Unallowable(target),
    }
}

/// `paths` の読み取り（ファイルを読む・ディレクトリを読む）だけを許す ruleset を作る（F-345）。`handled` は扱う
/// アクセス（走っているカーネルの ABI が知る全部を渡す。扱うのに許さないものは全部拒まれる）。開けないパスは飛ばす。
#[cfg(all(target_os = "linux", any(feature = "vds", feature = "acme")))]
fn create_read_only_ruleset(
    handled: u64,
    paths: &[std::path::PathBuf],
) -> io::Result<std::os::unix::io::RawFd> {
    use std::os::unix::io::{AsRawFd, RawFd};
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }
    #[repr(C)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: RawFd,
    }
    let attr = LandlockRulesetAttr {
        handled_access_fs: handled,
        handled_access_net: 0,
    };
    // SAFETY: attr は生きている構造体で、大きさを正しく渡す
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        ) as RawFd
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    for path in paths {
        let Ok(f) = std::fs::File::open(path) else {
            debug!(
                "Landlock: {} does not exist; the name lookup threads do not read it",
                path.display()
            );
            continue;
        };
        // 通常のファイルにはファイルに意味のあるアクセスだけを付ける（ディレクトリ用のビットを含むと EINVAL）
        let allowed = if f.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR
        } else {
            LANDLOCK_ACCESS_FS_READ_FILE
        };
        let rule = LandlockPathBeneathAttr {
            allowed_access: allowed,
            parent_fd: f.as_raw_fd(),
        };
        // SAFETY: fd は上で作った ruleset、rule は生きている構造体
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const LandlockPathBeneathAttr,
                0u32,
            )
        };
        if ret < 0 {
            warn!(
                "Landlock: could not let the name lookup threads read {}: {}",
                path.display(),
                io::Error::last_os_error()
            );
        }
    }
    Ok(fd)
}

/// Applies the process's Landlock ruleset to the calling thread, once.
///
/// Landlock restricts only the thread that calls `landlock_restrict_self`, so control-plane threads started before
/// the sandbox call this at the top of their loop. It does nothing until the ruleset exists, and nothing on other
/// systems. Threads that read or write configuration or certificate files must not call it.
pub fn landlock_restrict_current_thread() {
    #[cfg(target_os = "linux")]
    {
        thread_local! {
            static APPLIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if APPLIED.with(|a| a.get()) {
            return;
        }
        let fd = LANDLOCK_RULESET_FD.load(std::sync::atomic::Ordering::Acquire);
        if fd < 0 {
            return;
        }
        APPLIED.with(|a| a.set(true));
        // no_new_privs はスレッドごとの属性（seccomp の TSYNC が同期済みでも、Landlock だけのときは要る）
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        let ret = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) };
        if ret < 0 {
            warn!(
                "Landlock: could not restrict a control-plane thread: {}",
                io::Error::last_os_error()
            );
        } else {
            debug!("Landlock: control-plane thread restricted");
        }
    }
}

/// Stops the calling thread from opening, creating, removing or renaming files, once (Landlock).
///
/// For the control-plane threads that parse what a remote server sends (VDS and ACME issuance). They leave every file
/// read and write to a helper thread outside Landlock, so a bug in their parsers cannot be used to read or write files.
/// Landlock does not cover metadata changes (permissions, timestamps, extended attributes), `stat` or descriptors the
/// thread already holds. It does nothing until the sandbox has created the ruleset (Landlock enabled and available)
/// and nothing on other systems; until then the thread runs as before. `name` names the thread in the log line.
pub fn landlock_deny_files_current_thread(name: &str) {
    #[cfg(target_os = "linux")]
    {
        thread_local! {
            static DENIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if DENIED.with(|a| a.get()) {
            return;
        }
        let fd = LANDLOCK_NO_FS_FD.load(std::sync::atomic::Ordering::Acquire);
        if fd < 0 {
            return;
        }
        DENIED.with(|a| a.set(true));
        // Landlock はこの後にこのスレッドが作るスレッドへ継がれる。offload の 2 つのプール（ワーカーのファイル操作と、
        // 名前解決などの相手の応答を待つ仕事）と制御プレーンの名前解決のスレッドをこのスレッドが最初に作ると、そのスレッドもファイルを開けなくなる
        // ので、掛ける前に作っておく（名前解決のスレッドは、ふつうはサンドボックスの前に作り済み）
        crate::runtime::offload::warmup();
        #[cfg(any(feature = "vds", feature = "acme"))]
        crate::ctrl_http::start_resolver();
        // no_new_privs はスレッドごとの属性（seccomp の TSYNC が同期済みでも、Landlock だけのときは要る）
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        let ret = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) };
        if ret < 0 {
            warn!(
                "Landlock: could not take file access away from the {} thread: {}",
                name,
                io::Error::last_os_error()
            );
        } else {
            info!(
                "Landlock: the {} thread can no longer open, create, remove or rename files (a helper thread does its file work)",
                name
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = name;
}

/// Confines the calling control-plane name lookup thread with its own Landlock ruleset, once.
///
/// The ruleset lets the thread read the name-resolution files and nothing else: `/etc`, `/usr`, `/lib` and `/lib64`,
/// the directory that holds the real file of each name-resolution file whose link points elsewhere (for example
/// `/run/systemd/resolve` with systemd-resolved), and the entries of `landlock_read_paths`. It does not depend on
/// `landlock_read_paths` covering those files. It does nothing until the sandbox has created the ruleset (Landlock
/// enabled and available) and nothing on other systems. An error means the thread could not be confined, and the
/// caller must not look the name up.
#[cfg(any(feature = "vds", feature = "acme"))]
pub fn landlock_confine_resolver_thread() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // 0: まだ・1: 掛けた・2: 掛けられなかった
        thread_local! {
            static STATE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
        }
        match STATE.with(|s| s.get()) {
            1 => return Ok(()),
            2 => {
                return Err(io::Error::other(
                    "the name lookup thread could not be confined by Landlock",
                ))
            }
            _ => {}
        }
        let fd = LANDLOCK_RESOLVER_FD.load(std::sync::atomic::Ordering::Acquire);
        if fd < 0 {
            return Ok(());
        }
        // no_new_privs はスレッドごとの属性（seccomp の TSYNC が同期済みでも、Landlock だけのときは要る）
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        let ret = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            STATE.with(|s| s.set(2));
            warn!(
                "Landlock: could not confine a control-plane name lookup thread: {}; it will not look names up",
                e
            );
            return Err(e);
        }
        STATE.with(|s| s.set(1));
        debug!("Landlock: control-plane name lookup thread confined");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_landlock(_config: &SecurityConfig) -> io::Result<()> {
    warn!("Landlock is only available on Linux 5.13+");
    Ok(())
}

// ====================
// セキュリティ状態レポート
// ====================

/// セキュリティ機能の状態をレポート
pub fn report_security_status() {
    match KernelVersion::current() {
        Ok(kernel) => {
            info!("=== Security Feature Support ===");
            info!("Kernel version: {}", kernel);
            info!(
                "io_uring restrictions (5.10+): {}",
                if kernel.supports_uring_restrictions() {
                    "Available (applied per-worker by runtime at ring init)"
                } else {
                    "Not available (runtime falls back to unrestricted rings)"
                }
            );
            info!(
                "seccomp (3.17+): {}",
                if kernel.supports_seccomp() {
                    "Available"
                } else {
                    "Not available"
                }
            );
            info!(
                "Landlock (5.13+): {}",
                if kernel.supports_landlock() {
                    "Available"
                } else {
                    "Not available"
                }
            );
            // 理由: 起動時に 1 回だけ読む（データプレーンの前）
            #[cfg(target_os = "linux")]
            #[allow(clippy::disallowed_methods)]
            if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                info!(
                    "Capabilities: effective={:#x} bounding={:#x}",
                    caps::read_status_mask(&status, "CapEff").unwrap_or(0),
                    caps::read_status_mask(&status, "CapBnd").unwrap_or(0)
                );
            }
            #[cfg(target_os = "linux")]
            if let Some((applied, failed)) =
                &*MOUNT_STATUS.lock().unwrap_or_else(|e| e.into_inner())
            {
                if failed.is_empty() {
                    info!("Sandbox mounts: {} applied", applied);
                } else {
                    warn!(
                        "Sandbox mounts: {} applied, {} failed ({})",
                        applied,
                        failed.len(),
                        failed.join(", ")
                    );
                }
            }
            info!("=================================");
        }
        Err(e) => {
            warn!("Failed to detect kernel version: {}", e);
        }
    }
}

// ====================
// サンドボックス機能（bubblewrap相当）
// ====================
//
// Linuxのnamespace分離、bind mounts、capabilities制限を
// プログラム起動時に適用することで、bubblewrapと同等の
// セキュリティ分離を実現します。
//
// ## 機能
//
// - **Namespace分離**: PID, UTS, IPC, Mount, User (Networkはサーバーでは通常不要)
// - **Bind Mounts**: ファイルシステムの読み取り専用マウント
// - **Capabilities制限**: 不要なケイパビリティのドロップ
//
// ## 適用順序
//
// 1. User namespace分離（オプション）
// 2. 他のnamespace分離（PID, UTS, IPC, Mount）
// 3. Bind mounts設定
// 4. Capabilities制限
// 5. 既存のseccomp/Landlock適用
//
// ## 注意事項
//
// - Network namespaceはサーバーでは通常分離しません（--share-net相当）
// - root権限または適切なケイパビリティが必要です
// - 一度適用すると解除できません
// ====================

/// サンドボックス設定
#[derive(Debug, Clone, Default)]
pub struct SandboxConfig {
    /// サンドボックスを有効化
    pub enabled: bool,

    /// PID namespace分離
    /// サンドボックス内のプロセスは外部のプロセスを見ることができなくなります
    pub unshare_pid: bool,

    /// Mount namespace分離
    /// サンドボックス内で独自のマウントポイントを持ちます
    pub unshare_mount: bool,

    /// UTS namespace分離
    /// サンドボックス内で独自のホスト名を持ちます
    pub unshare_uts: bool,

    /// IPC namespace分離
    /// サンドボックス内で独自のIPC（共有メモリ、セマフォ等）を持ちます
    pub unshare_ipc: bool,

    /// User namespace分離
    /// サンドボックス内で独自のユーザー/グループIDマッピングを持ちます
    /// 注: rootでなくてもnamespace分離が可能になりますが、制限があります
    pub unshare_user: bool,

    /// Network namespace分離
    /// 通常はfalse（サーバーはネットワークアクセスが必要）
    /// trueの場合、サンドボックス内からネットワークにアクセスできなくなります
    pub unshare_net: bool,

    /// 新しいルートファイルシステムのパス
    /// 設定されている場合、pivot_rootまたはchrootを実行します
    pub new_root: Option<String>,

    /// 読み取り専用バインドマウント
    /// source -> dest へのread-onlyバインドを設定
    pub ro_bind_mounts: Vec<BindMount>,

    /// 読み書きバインドマウント
    /// source -> dest へのread-writeバインドを設定
    pub rw_bind_mounts: Vec<BindMount>,

    /// tmpfsマウント（メモリファイルシステム）
    /// 指定されたパスにtmpfsをマウント
    pub tmpfs_mounts: Vec<String>,

    /// /proc をマウントするかどうか
    pub mount_proc: bool,

    /// /dev の最小限のデバイスノードを作成するかどうか
    pub mount_dev: bool,

    /// ドロップするケイパビリティのリスト
    /// 例: ["CAP_SYS_ADMIN", "CAP_NET_RAW"]
    pub drop_capabilities: Vec<String>,

    /// 保持するケイパビリティのリスト（他は全てドロップ）
    /// drop_capabilitiesより優先されます
    /// 例: ["CAP_NET_BIND_SERVICE"]
    pub keep_capabilities: Vec<String>,

    /// サンドボックス内のホスト名
    pub hostname: Option<String>,

    /// PR_SET_NO_NEW_PRIVSを設定するかどうか
    /// seccompと併用する場合は自動的にtrueになります
    pub no_new_privs: bool,
}

/// バインドマウント設定
#[derive(Debug, Clone)]
pub struct BindMount {
    /// ソースパス（ホスト側）
    pub source: String,
    /// デスティネーションパス（サンドボックス内）
    pub dest: String,
}

impl BindMount {
    pub fn new(source: impl Into<String>, dest: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            dest: dest.into(),
        }
    }
}

/// Linuxケイパビリティの定義
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
#[allow(non_camel_case_types)]
pub enum Capability {
    CAP_CHOWN = 0,
    CAP_DAC_OVERRIDE = 1,
    CAP_DAC_READ_SEARCH = 2,
    CAP_FOWNER = 3,
    CAP_FSETID = 4,
    CAP_KILL = 5,
    CAP_SETGID = 6,
    CAP_SETUID = 7,
    CAP_SETPCAP = 8,
    CAP_LINUX_IMMUTABLE = 9,
    CAP_NET_BIND_SERVICE = 10,
    CAP_NET_BROADCAST = 11,
    CAP_NET_ADMIN = 12,
    CAP_NET_RAW = 13,
    CAP_IPC_LOCK = 14,
    CAP_IPC_OWNER = 15,
    CAP_SYS_MODULE = 16,
    CAP_SYS_RAWIO = 17,
    CAP_SYS_CHROOT = 18,
    CAP_SYS_PTRACE = 19,
    CAP_SYS_PACCT = 20,
    CAP_SYS_ADMIN = 21,
    CAP_SYS_BOOT = 22,
    CAP_SYS_NICE = 23,
    CAP_SYS_RESOURCE = 24,
    CAP_SYS_TIME = 25,
    CAP_SYS_TTY_CONFIG = 26,
    CAP_MKNOD = 27,
    CAP_LEASE = 28,
    CAP_AUDIT_WRITE = 29,
    CAP_AUDIT_CONTROL = 30,
    CAP_SETFCAP = 31,
    CAP_MAC_OVERRIDE = 32,
    CAP_MAC_ADMIN = 33,
    CAP_SYSLOG = 34,
    CAP_WAKE_ALARM = 35,
    CAP_BLOCK_SUSPEND = 36,
    CAP_AUDIT_READ = 37,
    CAP_PERFMON = 38,
    CAP_BPF = 39,
    CAP_CHECKPOINT_RESTORE = 40,
}

impl Capability {
    /// 文字列からケイパビリティを解析（std::str::FromStr と紛らわしいため独自名）
    pub fn parse_str(s: &str) -> Option<Self> {
        let s = s.trim().to_uppercase();
        let s = s.strip_prefix("CAP_").unwrap_or(&s);

        match s {
            "CHOWN" => Some(Capability::CAP_CHOWN),
            "DAC_OVERRIDE" => Some(Capability::CAP_DAC_OVERRIDE),
            "DAC_READ_SEARCH" => Some(Capability::CAP_DAC_READ_SEARCH),
            "FOWNER" => Some(Capability::CAP_FOWNER),
            "FSETID" => Some(Capability::CAP_FSETID),
            "KILL" => Some(Capability::CAP_KILL),
            "SETGID" => Some(Capability::CAP_SETGID),
            "SETUID" => Some(Capability::CAP_SETUID),
            "SETPCAP" => Some(Capability::CAP_SETPCAP),
            "LINUX_IMMUTABLE" => Some(Capability::CAP_LINUX_IMMUTABLE),
            "NET_BIND_SERVICE" => Some(Capability::CAP_NET_BIND_SERVICE),
            "NET_BROADCAST" => Some(Capability::CAP_NET_BROADCAST),
            "NET_ADMIN" => Some(Capability::CAP_NET_ADMIN),
            "NET_RAW" => Some(Capability::CAP_NET_RAW),
            "IPC_LOCK" => Some(Capability::CAP_IPC_LOCK),
            "IPC_OWNER" => Some(Capability::CAP_IPC_OWNER),
            "SYS_MODULE" => Some(Capability::CAP_SYS_MODULE),
            "SYS_RAWIO" => Some(Capability::CAP_SYS_RAWIO),
            "SYS_CHROOT" => Some(Capability::CAP_SYS_CHROOT),
            "SYS_PTRACE" => Some(Capability::CAP_SYS_PTRACE),
            "SYS_PACCT" => Some(Capability::CAP_SYS_PACCT),
            "SYS_ADMIN" => Some(Capability::CAP_SYS_ADMIN),
            "SYS_BOOT" => Some(Capability::CAP_SYS_BOOT),
            "SYS_NICE" => Some(Capability::CAP_SYS_NICE),
            "SYS_RESOURCE" => Some(Capability::CAP_SYS_RESOURCE),
            "SYS_TIME" => Some(Capability::CAP_SYS_TIME),
            "SYS_TTY_CONFIG" => Some(Capability::CAP_SYS_TTY_CONFIG),
            "MKNOD" => Some(Capability::CAP_MKNOD),
            "LEASE" => Some(Capability::CAP_LEASE),
            "AUDIT_WRITE" => Some(Capability::CAP_AUDIT_WRITE),
            "AUDIT_CONTROL" => Some(Capability::CAP_AUDIT_CONTROL),
            "SETFCAP" => Some(Capability::CAP_SETFCAP),
            "MAC_OVERRIDE" => Some(Capability::CAP_MAC_OVERRIDE),
            "MAC_ADMIN" => Some(Capability::CAP_MAC_ADMIN),
            "SYSLOG" => Some(Capability::CAP_SYSLOG),
            "WAKE_ALARM" => Some(Capability::CAP_WAKE_ALARM),
            "BLOCK_SUSPEND" => Some(Capability::CAP_BLOCK_SUSPEND),
            "AUDIT_READ" => Some(Capability::CAP_AUDIT_READ),
            "PERFMON" => Some(Capability::CAP_PERFMON),
            "BPF" => Some(Capability::CAP_BPF),
            "CHECKPOINT_RESTORE" => Some(Capability::CAP_CHECKPOINT_RESTORE),
            _ => None,
        }
    }

    /// リバースプロキシサーバーに推奨されるケイパビリティセット
    ///
    /// 最小権限の原則に基づき、以下のケイパビリティのみを保持:
    /// - CAP_NET_BIND_SERVICE: 特権ポート（1024未満）へのバインド
    /// - CAP_SETUID/CAP_SETGID: 権限降格用
    pub fn recommended_for_server() -> Vec<Self> {
        vec![
            Capability::CAP_NET_BIND_SERVICE,
            Capability::CAP_SETUID,
            Capability::CAP_SETGID,
        ]
    }

    /// 全てのケイパビリティのリスト
    pub fn all() -> Vec<Self> {
        vec![
            Capability::CAP_CHOWN,
            Capability::CAP_DAC_OVERRIDE,
            Capability::CAP_DAC_READ_SEARCH,
            Capability::CAP_FOWNER,
            Capability::CAP_FSETID,
            Capability::CAP_KILL,
            Capability::CAP_SETGID,
            Capability::CAP_SETUID,
            Capability::CAP_SETPCAP,
            Capability::CAP_LINUX_IMMUTABLE,
            Capability::CAP_NET_BIND_SERVICE,
            Capability::CAP_NET_BROADCAST,
            Capability::CAP_NET_ADMIN,
            Capability::CAP_NET_RAW,
            Capability::CAP_IPC_LOCK,
            Capability::CAP_IPC_OWNER,
            Capability::CAP_SYS_MODULE,
            Capability::CAP_SYS_RAWIO,
            Capability::CAP_SYS_CHROOT,
            Capability::CAP_SYS_PTRACE,
            Capability::CAP_SYS_PACCT,
            Capability::CAP_SYS_ADMIN,
            Capability::CAP_SYS_BOOT,
            Capability::CAP_SYS_NICE,
            Capability::CAP_SYS_RESOURCE,
            Capability::CAP_SYS_TIME,
            Capability::CAP_SYS_TTY_CONFIG,
            Capability::CAP_MKNOD,
            Capability::CAP_LEASE,
            Capability::CAP_AUDIT_WRITE,
            Capability::CAP_AUDIT_CONTROL,
            Capability::CAP_SETFCAP,
            Capability::CAP_MAC_OVERRIDE,
            Capability::CAP_MAC_ADMIN,
            Capability::CAP_SYSLOG,
            Capability::CAP_WAKE_ALARM,
            Capability::CAP_BLOCK_SUSPEND,
            Capability::CAP_AUDIT_READ,
            Capability::CAP_PERFMON,
            Capability::CAP_BPF,
            Capability::CAP_CHECKPOINT_RESTORE,
        ]
    }
}

/// サンドボックスのマウントとホスト名を適用する（bubblewrap と同等のプロセス分離の 2 段目）。
///
/// # 適用順序
///
/// 1. 名前空間の作成（[`unshare_sandbox_namespaces`]。プロセスにスレッドが 1 本しか無い起動の最初に行う）
/// 2. **この関数**: マウントの名前空間の中のマウント（bind・tmpfs・/proc・/dev）とホスト名
/// 3. 権限の降格の後に [`apply_sandbox_lockdown`]（PR_SET_NO_NEW_PRIVS・ケイパビリティ）
///
/// # 注意事項
///
/// - 先に [`unshare_sandbox_namespaces`] が成功していること。作れていない名前空間に対してこの関数を呼ぶと、
///   ホストのマウント・ホスト名を書き換える（呼び出し側が、作れたときだけ呼ぶ）
/// - マウントの名前空間は全スレッドで共有するので、後から作ったスレッドにもここでのマウントが見える
/// - この関数は一度だけ呼び出してください。適用後は設定を変更できません
///
/// # エラー
///
/// 設定の適用に失敗した場合はエラーを返します。
#[cfg(target_os = "linux")]
pub fn apply_sandbox_setup(config: &SandboxConfig) -> io::Result<()> {
    if !config.enabled {
        debug!("Sandbox is disabled");
        return Ok(());
    }

    info!("Applying sandbox restrictions (bubblewrap-compatible)...");

    // Mount namespace内でのbind mounts（F-282: 失敗しても残りの設定は済ませてからエラーを返す）
    let mounts = if config.unshare_mount {
        apply_mounts(config)
    } else {
        Ok(())
    };

    // ホスト名設定（UTS namespace分離時）
    if config.unshare_uts {
        if let Some(ref hostname) = config.hostname {
            apply_hostname(hostname)?;
        }
    }

    mounts?;
    info!("Sandbox namespace/mount setup completed");
    Ok(())
}

/// サンドボックスの権限制限フェーズ（PR_SET_NO_NEW_PRIVS・ケイパビリティ制限）
///
/// `drop_privileges` の **後** に呼び出すこと。先に適用すると setuid/setgid 降格が失敗する。
#[cfg(target_os = "linux")]
pub fn apply_sandbox_lockdown(config: &SandboxConfig) -> io::Result<()> {
    if !config.enabled {
        return Ok(());
    }

    if config.no_new_privs {
        let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if ret != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) {
                return Err(err);
            }
        }
        debug!("PR_SET_NO_NEW_PRIVS set successfully");
    }

    apply_capabilities(config)?;

    info!("Sandbox lockdown (no_new_privs/capabilities) applied");
    Ok(())
}

/// サンドボックスの全部（名前空間 → マウントとホスト名 → 権限の制限）を続けて適用する。
///
/// プロセスにスレッドが 1 本しか無いうちに呼ぶこと（[`unshare_sandbox_namespaces`] の条件）。権限の降格を
/// 挟まない使い方向け。veil の起動は 3 つを別々の時点で呼ぶ。
#[cfg(target_os = "linux")]
pub fn apply_sandbox(config: &SandboxConfig) -> io::Result<()> {
    unshare_sandbox_namespaces(config)?;
    apply_sandbox_setup(config)?;
    apply_sandbox_lockdown(config)?;
    info!("Sandbox restrictions applied successfully");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn apply_sandbox_setup(_config: &SandboxConfig) -> io::Result<()> {
    warn!("Sandbox is only available on Linux");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn apply_sandbox_lockdown(_config: &SandboxConfig) -> io::Result<()> {
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn apply_sandbox(config: &SandboxConfig) -> io::Result<()> {
    apply_sandbox_setup(config)
}

/// Linux 以外には名前空間のサンドボックスが無い（何もしない）
#[cfg(not(target_os = "linux"))]
pub fn unshare_sandbox_namespaces(_config: &SandboxConfig) -> io::Result<Option<String>> {
    Ok(None)
}

/// 設定が求める名前空間の `unshare(2)` のフラグ（無効・何も求めていなければ空）
#[cfg(target_os = "linux")]
fn sandbox_clone_flags(config: &SandboxConfig) -> nix::sched::CloneFlags {
    use nix::sched::CloneFlags;

    let mut flags = CloneFlags::empty();
    if !config.enabled {
        return flags;
    }
    if config.unshare_pid {
        flags |= CloneFlags::CLONE_NEWPID;
    }
    if config.unshare_mount {
        flags |= CloneFlags::CLONE_NEWNS;
    }
    if config.unshare_uts {
        flags |= CloneFlags::CLONE_NEWUTS;
    }
    if config.unshare_ipc {
        flags |= CloneFlags::CLONE_NEWIPC;
    }
    if config.unshare_user {
        flags |= CloneFlags::CLONE_NEWUSER;
    }
    if config.unshare_net {
        flags |= CloneFlags::CLONE_NEWNET;
    }
    flags
}

/// このプロセスのスレッドの数（`/proc/self/status` の `Threads:`）
// 理由付き allow: 起動の最初に 1 回だけ読む（データプレーン外）
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)]
fn current_thread_count() -> io::Result<usize> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    parse_thread_count(&status).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "no Threads: line in /proc/self/status",
        )
    })
}

/// `/proc/<pid>/status` の中身からスレッドの数を読む
#[cfg(target_os = "linux")]
fn parse_thread_count(status: &str) -> Option<usize> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|v| v.trim().parse().ok())
}

/// `unshare(2)` の失敗に、原因の見当を付けた文を足す（権限が無いのか、スレッド・組み合わせの問題か）
#[cfg(target_os = "linux")]
fn unshare_error(errno: nix::errno::Errno) -> io::Error {
    use nix::errno::Errno;
    let hint = match errno {
        Errno::EPERM => "needs root or CAP_SYS_ADMIN",
        Errno::EINVAL => {
            "the process already has more than one thread, or this combination of namespaces is not supported"
        }
        Errno::ENOSPC | Errno::EUSERS => "the limit on the number of namespaces was reached",
        _ => "see unshare(2)",
    };
    io::Error::new(
        if errno == Errno::EPERM {
            io::ErrorKind::PermissionDenied
        } else {
            io::ErrorKind::Other
        },
        format!("Failed to unshare namespaces: {} ({})", errno, hint),
    )
}

/// サンドボックスの名前空間を作る（`unshare(2)` を 1 回呼ぶだけ。マウントとホスト名は [`apply_sandbox_setup`]）。
///
/// **プロセスにスレッドが 1 本しか無いうちに呼ぶ。** `unshare(2)` は呼んだスレッドにだけ効き、既にある
/// スレッドは元の名前空間に残る（後から作るスレッドだけが引き継ぐ）。veil は起動の最初、ログのスレッドを
/// 作る前に呼ぶので、全部のスレッドが同じ名前空間に入る。以前はリロード・VDS・ACME・ヘルスチェック等の
/// スレッドを作った後に呼んでいて、それらは名前空間の外に残っていた。スレッドが 2 本以上あればエラーにする
/// （一部のスレッドにしか効かないのに、効いたように見せない）。
///
/// ログの初期化より前に呼ぶので、この関数はログを出さない。作ったら、その名前空間の一覧の文を返す
/// （無効・何も求めていなければ `None`）。呼び出し側がログの初期化の後に出す。
#[cfg(target_os = "linux")]
pub fn unshare_sandbox_namespaces(config: &SandboxConfig) -> io::Result<Option<String>> {
    let flags = sandbox_clone_flags(config);
    if flags.is_empty() {
        return Ok(None);
    }
    let threads = current_thread_count()?;
    if threads != 1 {
        return Err(io::Error::other(format!(
            "the sandbox namespaces must be created while the process has a single thread, but it already has {}",
            threads
        )));
    }
    nix::sched::unshare(flags).map_err(unshare_error)?;
    Ok(Some(format!("{:?}", flags)))
}

/// マウント設定を適用
#[cfg(target_os = "linux")]
fn apply_mounts(config: &SandboxConfig) -> io::Result<()> {
    use nix::mount::{mount, MsFlags};

    // マウントプロパゲーションをprivateに設定
    // これにより、このマウントnamespace内の変更が外部に影響しない
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .map_err(|e| io::Error::other(format!("Failed to set mount propagation: {}", e)))?;
    debug!("Mount propagation set to private");

    // F-282: 失敗したマウントを集め、最後にまとめてエラーにする（呼び出し側は allow_security_failures = false なら
    // 起動を止める）。ソースが無いバインドマウント（既定の一覧の /lib64 等）は失敗に数えない
    let mut failed: Vec<String> = Vec::new();
    let mut applied = 0usize;
    let mut record = |what: String, result: io::Result<()>| match result {
        Ok(()) => {
            applied += 1;
            debug!("Applied {}", what);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            debug!("Skipped {} (source does not exist)", what);
        }
        Err(e) => {
            warn!("Failed to apply {}: {}", what, e);
            failed.push(what);
        }
    };

    // 読み取り専用バインドマウント
    for bind in &config.ro_bind_mounts {
        record(
            format!("ro-bind mount {} -> {}", bind.source, bind.dest),
            apply_bind_mount(&bind.source, &bind.dest, true),
        );
    }

    // 読み書きバインドマウント
    for bind in &config.rw_bind_mounts {
        record(
            format!("rw-bind mount {} -> {}", bind.source, bind.dest),
            apply_bind_mount(&bind.source, &bind.dest, false),
        );
    }

    // tmpfsマウント
    for path in &config.tmpfs_mounts {
        record(format!("tmpfs mount at {}", path), apply_tmpfs_mount(path));
    }

    // /proc マウント
    if config.mount_proc {
        record("/proc mount".to_string(), apply_proc_mount());
    }

    // /dev マウント
    if config.mount_dev {
        record("minimal /dev".to_string(), apply_dev_mount());
    }

    *MOUNT_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some((applied, failed.clone()));
    if !failed.is_empty() {
        return Err(io::Error::other(format!(
            "sandbox mounts failed: {}",
            failed.join(", ")
        )));
    }
    info!("Mount configuration applied");
    Ok(())
}

/// サンドボックスのマウントの結果（成功した数, 失敗したもの）。`report_security_status` が出す（F-282）
#[cfg(target_os = "linux")]
static MOUNT_STATUS: std::sync::Mutex<Option<(usize, Vec<String>)>> = std::sync::Mutex::new(None);

/// バインドマウントを適用
#[cfg(target_os = "linux")]
// 理由付き allow: 起動時のサンドボックスの準備（ワーカーを起こす前。データプレーン外）
#[allow(clippy::disallowed_methods)]
fn apply_bind_mount(source: &str, dest: &str, readonly: bool) -> io::Result<()> {
    use nix::mount::{mount, MsFlags};
    use std::path::Path;

    // ソースパスの存在確認
    if !Path::new(source).exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Source path does not exist: {}", source),
        ));
    }

    // デスティネーションディレクトリの作成
    let dest_path = Path::new(dest);
    if !dest_path.exists() {
        if Path::new(source).is_dir() {
            std::fs::create_dir_all(dest)?;
        } else {
            if let Some(parent) = dest_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::File::create(dest)?;
        }
    }

    // バインドマウント
    mount(
        Some(source),
        dest,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|e| {
        io::Error::other(format!(
            "Failed to bind mount {} -> {}: {}",
            source, dest, e
        ))
    })?;

    // 読み取り専用に再マウント
    if readonly {
        mount(
            None::<&str>,
            dest,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | MsFlags::MS_REC,
            None::<&str>,
        )
        .map_err(|e| io::Error::other(format!("Failed to remount {} as readonly: {}", dest, e)))?;
    }

    Ok(())
}

/// tmpfsをマウント
#[cfg(target_os = "linux")]
// 理由付き allow: 起動時のサンドボックスの準備（ワーカーを起こす前。データプレーン外）
#[allow(clippy::disallowed_methods)]
fn apply_tmpfs_mount(path: &str) -> io::Result<()> {
    use nix::mount::{mount, MsFlags};
    use std::path::Path;

    // ディレクトリの作成
    if !Path::new(path).exists() {
        std::fs::create_dir_all(path)?;
    }

    mount(
        Some("tmpfs"),
        path,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=0755"),
    )
    .map_err(|e| io::Error::other(format!("Failed to mount tmpfs at {}: {}", path, e)))?;

    Ok(())
}

/// /proc をマウント
#[cfg(target_os = "linux")]
// 理由付き allow: 起動時のサンドボックスの準備（ワーカーを起こす前。データプレーン外）
#[allow(clippy::disallowed_methods)]
fn apply_proc_mount() -> io::Result<()> {
    use nix::mount::{mount, MsFlags};
    use std::path::Path;

    let proc_path = "/proc";
    if !Path::new(proc_path).exists() {
        std::fs::create_dir_all(proc_path)?;
    }

    mount(
        Some("proc"),
        proc_path,
        Some("proc"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None::<&str>,
    )
    .map_err(|e| io::Error::other(format!("Failed to mount /proc: {}", e)))?;

    Ok(())
}

/// /dev に最小限のデバイスノードを作成
#[cfg(target_os = "linux")]
// 理由付き allow: 起動時のサンドボックスの準備（ワーカーを起こす前。データプレーン外）
#[allow(clippy::disallowed_methods)]
fn apply_dev_mount() -> io::Result<()> {
    use nix::mount::{mount, MsFlags};
    use std::path::Path;

    let dev_path = "/dev";

    // 必須デバイスノード
    let devices = ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"];

    // B-260: tmpfs を被せると元のデバイスノードはそのパスから見えなくなる。被せる前に O_PATH で開いておき、
    // `/proc/self/fd/N` から bind する（以前は被せた後の空のパスを自分自身へ bind していて、/dev/null などが
    // 空の通常ファイルになっていた）
    let originals: Vec<Option<std::os::fd::OwnedFd>> = devices
        .iter()
        .map(|d| {
            let c = std::ffi::CString::new(*d).ok()?;
            // SAFETY: c は NUL 終端の C 文字列。戻り値の fd はここで所有する
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            // SAFETY: open が返した有効な fd を 1 度だけ所有する
            (fd >= 0).then(|| unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
        })
        .collect();

    // tmpfs を /dev にマウント
    if !Path::new(dev_path).exists() {
        std::fs::create_dir_all(dev_path)?;
    }

    mount(
        Some("tmpfs"),
        dev_path,
        Some("tmpfs"),
        MsFlags::MS_NOSUID,
        Some("mode=0755"),
    )
    .map_err(|e| io::Error::other(format!("Failed to mount tmpfs on /dev: {}", e)))?;

    // 必須デバイスノードを元のノードからバインドマウント
    for (dest, original) in devices.iter().zip(&originals) {
        let Some(original) = original else {
            warn!("Device {} does not exist; not created in the sandbox", dest);
            continue;
        };
        // バインド先（空のファイル）を作る
        if !Path::new(dest).exists() {
            std::fs::File::create(dest)?;
        }
        let src = format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(original)
        );
        mount(
            Some(src.as_str()),
            *dest,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|e| io::Error::other(format!("Failed to bind mount device {}: {}", dest, e)))?;
    }

    // /dev/pts を作成
    let pts_path = "/dev/pts";
    if !Path::new(pts_path).exists() {
        std::fs::create_dir_all(pts_path)?;
    }

    // /dev/shm を作成
    let shm_path = "/dev/shm";
    if !Path::new(shm_path).exists() {
        std::fs::create_dir_all(shm_path)?;
    }

    Ok(())
}

/// ホスト名を設定
#[cfg(target_os = "linux")]
fn apply_hostname(hostname: &str) -> io::Result<()> {
    use std::ffi::CString;

    let hostname_c = CString::new(hostname)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid hostname"))?;

    let ret = unsafe { libc::sethostname(hostname_c.as_ptr(), hostname.len()) };

    if ret != 0 {
        return Err(io::Error::last_os_error());
    }

    debug!("Hostname set to: {}", hostname);
    Ok(())
}

/// Capabilities制限を適用
///
/// bounding set だけでなく、プロセスの全スレッドの effective・permitted・inheritable・ambient からも落とす
/// （bounding set は `execve` 時の上限でしかなく、今持っている capability には効かない。B-250）。
#[cfg(target_os = "linux")]
fn apply_capabilities(config: &SandboxConfig) -> io::Result<()> {
    let mask = if !config.keep_capabilities.is_empty() {
        // keep_capabilities が指定されている場合: 保持するケイパビリティ以外を全てドロップ
        let keep_caps: Vec<Capability> = config
            .keep_capabilities
            .iter()
            .filter_map(|s| Capability::parse_str(s))
            .collect();

        if keep_caps.is_empty() {
            warn!("No valid capabilities found in keep_capabilities list");
            return Ok(());
        }
        Capability::all()
            .into_iter()
            .filter(|c| !keep_caps.contains(c))
            .fold(0u64, |m, c| m | (1u64 << c as u32))
    } else {
        let mut mask = 0u64;
        for cap_name in &config.drop_capabilities {
            if let Some(cap) = Capability::parse_str(cap_name) {
                mask |= 1u64 << cap as u32;
            } else {
                warn!("Unknown capability: {}", cap_name);
            }
        }
        mask
    };
    if mask == 0 {
        return Ok(());
    }

    let r = caps::drop_on_all_threads(mask)?;
    if r.bounding_denied {
        // CAP_SETPCAP が無い（root でない）。bounding set は execve 時の上限なので、今持つ集合を落とせていれば足りる
        warn!("Could not drop capabilities from the bounding set (CAP_SETPCAP is missing); effective and permitted sets were dropped");
    }
    debug!("Capabilities dropped on {} thread(s)", r.threads);
    if !config.keep_capabilities.is_empty() {
        info!("Keeping only capabilities: {:?}", config.keep_capabilities);
    } else {
        info!("Dropped capabilities: {:?}", config.drop_capabilities);
    }
    Ok(())
}

/// capability の削除（スレッドごとの属性なので全スレッドへ配る）。
#[cfg(target_os = "linux")]
mod caps {
    use std::io;
    use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    /// 削除の結果。
    pub(super) struct Dropped {
        /// 落としたスレッドの数（呼び出したスレッドを含む）
        pub threads: usize,
        /// bounding set から落とせなかった（CAP_SETPCAP が無い）
        pub bounding_denied: bool,
    }

    /// 呼び出したスレッドから `mask` の capability を落とす。signal handler からも呼ぶので
    /// syscall だけを使う（アロケーション・ロック無し）。戻り値: 0 = 成功、1 = bounding set だけ拒否、負 = capset の errno。
    fn drop_this_thread(mask: u64) -> i32 {
        let mut bounding_denied = false;
        // bounding set の削除には effective の CAP_SETPCAP が要るので capset より先に行う
        for cap in 0..64u64 {
            if mask & (1 << cap) == 0 {
                continue;
            }
            // SAFETY: 引数は整数だけ
            let r = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) };
            if r != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                bounding_denied = true;
            }
            // ambient は permitted・inheritable から外せば消えるが、明示的にも下げる（未対応の古いカーネルの EINVAL は無視）
            // SAFETY: 引数は整数だけ
            unsafe {
                libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_LOWER as libc::c_ulong,
                    cap as libc::c_ulong,
                    0,
                    0,
                )
            };
        }
        let mut hdr = Header {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut data = [Data::default(); 2];
        // SAFETY: hdr・data は capget の v3 の形（ヘッダ 1 個 + データ 2 個）で、この関数の間だけ生きる
        if unsafe { libc::syscall(libc::SYS_capget, &mut hdr as *mut Header, data.as_mut_ptr()) }
            != 0
        {
            return -io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
        }
        for (i, d) in data.iter_mut().enumerate() {
            let m = !((mask >> (32 * i)) as u32);
            d.effective &= m;
            d.permitted &= m;
            d.inheritable &= m;
        }
        // SAFETY: 同上（pid 0 = 呼び出したスレッド自身。他のスレッドは変えられない）
        if unsafe { libc::syscall(libc::SYS_capset, &mut hdr as *mut Header, data.as_ptr()) } != 0 {
            return -io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
        }
        i32::from(bounding_denied)
    }

    // 他のスレッドへ配る signal handler の入出力（handler はこれだけを触る）
    static MASK: AtomicU64 = AtomicU64::new(0);
    static ACKS: AtomicUsize = AtomicUsize::new(0);
    static BOUNDING_DENIED: AtomicUsize = AtomicUsize::new(0);
    static FAILED: AtomicI32 = AtomicI32::new(0);

    extern "C" fn on_signal(_: libc::c_int) {
        // SAFETY: errno はスレッドローカル。handler が割り込んだ処理の errno を壊さないよう戻す
        let errno = unsafe { *libc::__errno_location() };
        let r = drop_this_thread(MASK.load(Ordering::Acquire));
        if r < 0 {
            FAILED.store(-r, Ordering::Release);
        } else if r == 1 {
            BOUNDING_DENIED.fetch_add(1, Ordering::Relaxed);
        }
        ACKS.fetch_add(1, Ordering::AcqRel);
        unsafe { *libc::__errno_location() = errno };
    }

    fn task_ids() -> io::Result<Vec<libc::pid_t>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir("/proc/self/task")? {
            if let Some(tid) = e?.file_name().to_str().and_then(|s| s.parse().ok()) {
                v.push(tid);
            }
        }
        Ok(v)
    }

    /// プロセスの全スレッドから `mask` の capability を落とす（glibc が setuid を全スレッドへ配るのと同じ方法）。
    /// 起動時に 1 回だけ呼ぶ（設定の読み込み・制御プレーンのスレッドは既に動いている）。
    pub(super) fn drop_on_all_threads(mask: u64) -> io::Result<Dropped> {
        // 呼び出したスレッドが先（この後に作るスレッドはこの集合を引き継ぐ）
        let r = drop_this_thread(mask);
        if r < 0 {
            return Err(io::Error::from_raw_os_error(-r));
        }
        let mut bounding_denied = r == 1;

        let sig = libc::SIGRTMIN() + 3;
        MASK.store(mask, Ordering::Release);
        ACKS.store(0, Ordering::Release);
        BOUNDING_DENIED.store(0, Ordering::Release);
        FAILED.store(0, Ordering::Release);
        // SAFETY: handler は async-signal-safe（syscall と atomics だけ）。SA_RESTART で割り込まれた syscall は再開する
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }

        // SAFETY: 引数無しの syscall
        let me = unsafe { libc::gettid() };
        let pid = std::process::id() as libc::pid_t;
        let mut done: Vec<libc::pid_t> = vec![me];
        let mut sent = 0usize;
        // 送っている間に作られたスレッドは作った側の（まだ落としていない）集合を引き継ぐので、新しいスレッドが無くなるまで繰り返す
        loop {
            let mut new = 0;
            for tid in task_ids()? {
                if done.contains(&tid) {
                    continue;
                }
                done.push(tid);
                // SAFETY: 自プロセスのスレッドへ送るだけ。終了済み（ESRCH）は数えない
                if unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, sig) } == 0 {
                    sent += 1;
                }
                new += 1;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while ACKS.load(Ordering::Acquire) < sent {
                if std::time::Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "only {} of {} threads dropped their capabilities",
                            ACKS.load(Ordering::Acquire),
                            sent
                        ),
                    ));
                }
                std::thread::yield_now();
            }
            if new == 0 {
                break;
            }
        }
        let failed = FAILED.load(Ordering::Acquire);
        if failed != 0 {
            return Err(io::Error::from_raw_os_error(failed));
        }
        bounding_denied |= BOUNDING_DENIED.load(Ordering::Acquire) > 0;
        Ok(Dropped {
            threads: sent + 1,
            bounding_denied,
        })
    }

    /// `/proc/<path>/status` の capability の行（`CapEff` 等）を 16 進で読む。
    pub(super) fn read_status_mask(status: &str, key: &str) -> Option<u64> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
    }
}

/// サンドボックスの推奨設定を生成
///
/// リバースプロキシサーバー用の推奨設定を返します。
/// Network namespaceは分離せず、必要最小限のケイパビリティを保持します。
pub fn recommended_sandbox_config() -> SandboxConfig {
    SandboxConfig {
        enabled: true,
        unshare_pid: false,  // 通常はプロセス分離不要
        unshare_mount: true, // ファイルシステム分離
        unshare_uts: true,   // ホスト名分離
        unshare_ipc: true,   // IPC分離
        unshare_user: false, // User namespace は複雑なため無効
        unshare_net: false,  // ネットワークは必要なため分離しない
        new_root: None,
        ro_bind_mounts: vec![
            BindMount::new("/usr", "/usr"),
            BindMount::new("/lib", "/lib"),
            BindMount::new("/lib64", "/lib64"),
            BindMount::new("/etc/ssl", "/etc/ssl"),
            // DNS解決に必要なファイル
            BindMount::new("/etc/resolv.conf", "/etc/resolv.conf"),
            BindMount::new("/etc/hosts", "/etc/hosts"),
            BindMount::new("/etc/nsswitch.conf", "/etc/nsswitch.conf"),
            BindMount::new("/etc/gai.conf", "/etc/gai.conf"),
            // systemd-resolved使用時に必要
            BindMount::new("/run/systemd/resolve", "/run/systemd/resolve"),
            // ユーザー/グループ情報
            BindMount::new("/etc/passwd", "/etc/passwd"),
            BindMount::new("/etc/group", "/etc/group"),
        ],
        rw_bind_mounts: vec![],
        tmpfs_mounts: vec![
            "/tmp".to_string(),
            // 注: /run はsystemd-resolvedのために除外
        ],
        mount_proc: true,
        mount_dev: true,
        drop_capabilities: vec![],
        keep_capabilities: vec!["CAP_NET_BIND_SERVICE".to_string()],
        hostname: Some("veil-sandbox".to_string()),
        no_new_privs: true,
    }
}

/// サンドボックスのサポート状況をレポート
pub fn report_sandbox_support() {
    match KernelVersion::current() {
        Ok(kernel) => {
            info!("=== Sandbox Feature Support ===");
            info!("Kernel version: {}", kernel);

            // Namespace サポートチェック（カーネル 2.6.19+ で基本サポート）
            let ns_supported = kernel.major >= 3 || (kernel.major == 2 && kernel.minor >= 6);
            info!(
                "Namespaces (PID/UTS/IPC/Mount): {}",
                if ns_supported {
                    "Available"
                } else {
                    "Not available"
                }
            );

            // User namespace（カーネル 3.8+）
            let user_ns = (kernel.major, kernel.minor) >= (3, 8);
            info!(
                "User namespace (3.8+): {}",
                if user_ns {
                    "Available"
                } else {
                    "Not available"
                }
            );

            // Capabilities（カーネル 2.6.25+ で改善）
            info!("Capabilities: Available");

            info!("================================");
        }
        Err(e) => {
            warn!("Failed to detect kernel version: {}", e);
        }
    }
}

// ====================
// FreeBSD: capsicum（F-120 Phase 4）
// ====================
//
// FreeBSD の capability mode（`cap_enter(2)`）+ fd 単位の権利制限（`cap_rights_limit(2)`）。
// Linux の seccomp/Landlock に相当する OS ネイティブサンドボックス機構。
//
// - `cap_rights_limit`: 長寿命 fd（リスナー・アクセスログ・静的ファイルディレクトリ）へ
//   必要最小の権利を割り当てる。一度制限すると **拡大方向の変更はできない**
//   （capsicum の設計上の不変条件）。
// - `cap_enter`: プロセス全体を capability mode へ落とす。capability mode 中は
//   グローバル名前空間操作（`connect(2)`、`open(2)` の絶対パス等）が一切できなくなるため、
//   バックエンドへ `connect(2)` する構成（プロキシ/upstream あり）では使えない
//   （設計ドキュメント 4.2 節）。静的ファイル配信のみの構成でのみ自動適用する。
//   UDS バックエンド接続（F-170）も AF_UNIX へのパス指定 `connect(2)` である点は同じで、
//   同じ制約を受ける（upstream ありの構成では capsicum は使えない、という結論に変更なし）。
#[cfg(target_os = "freebsd")]
pub mod capsicum {
    use ftlog::{info, warn};
    use std::io;
    use std::os::unix::io::RawFd;

    /// `struct cap_rights`（`CAP_RIGHTS_VERSION` = 0、`cr_rights[2]`）。
    ///
    /// FreeBSD `<sys/caprights.h>` のレイアウトそのもの
    /// （`uint64_t cr_rights[CAP_RIGHTS_VERSION + 2]`、version 0 なので要素数 2）。
    /// `libc` クレートはこの型を公開していないため、ここで直接レイアウトを再現する。
    #[repr(C)]
    struct CapRights {
        cr_rights: [u64; 2],
    }

    /// `CAPRIGHT(idx, bit)` マクロ（`<sys/capsicum.h>`）: 上位ビットに配列インデックスを
    /// エンコードした「1 タグ + 権利ビット」の合成値。
    const fn capright(idx: u64, bit: u64) -> u64 {
        (1u64 << (57 + idx)) | bit
    }

    // 個別の権利定数（`<sys/capsicum.h>` から必要な分のみ転記）。
    const CAP_READ: u64 = capright(0, 0x0000_0000_0000_0001);
    const CAP_WRITE: u64 = capright(0, 0x0000_0000_0000_0002);
    /// `openat(2)` の `O_CREAT`（F-178: capability mode 下でアクセスログを開き直す）。
    const CAP_CREATE: u64 = capright(0, 0x0000_0000_0000_0040);
    const CAP_SEEK_TELL: u64 = capright(0, 0x0000_0000_0000_0004);
    const CAP_SEEK: u64 = CAP_SEEK_TELL | 0x0000_0000_0000_0008;
    const CAP_MMAP: u64 = capright(0, 0x0000_0000_0000_0010);
    const CAP_MMAP_R: u64 = CAP_MMAP | CAP_SEEK | CAP_READ;
    const CAP_LOOKUP: u64 = capright(0, 0x0000_0000_0000_0400);
    const CAP_FCNTL: u64 = capright(0, 0x0000_0000_0000_8000);
    const CAP_FSTAT: u64 = capright(0, 0x0000_0000_0008_0000);
    const CAP_ACCEPT: u64 = capright(0, 0x0000_0000_2000_0000);
    const CAP_GETPEERNAME: u64 = capright(0, 0x0000_0001_0000_0000);
    const CAP_GETSOCKNAME: u64 = capright(0, 0x0000_0002_0000_0000);
    const CAP_SETSOCKOPT: u64 = capright(0, 0x0000_0020_0000_0000);
    const CAP_SHUTDOWN: u64 = capright(0, 0x0000_0040_0000_0000);
    /// index 1（`CAPRIGHT(1, ..)`）: `select(2)`/`poll(2)`/kqueue の readiness 待ちに必要。
    const CAP_EVENT: u64 = capright(1, 0x0000_0000_0000_0020);

    // `cap_rights_limit`/`cap_enter`/`cap_sandboxed` は libc.so の非バリアディック関数
    // （バリアディックな `cap_rights_init`/`cap_rights_set` はヘッダマクロ経由でのみ
    // 呼べるため使わず、`CapRights` の各配列要素を直接組み立てて渡す）。
    //
    // # 不変条件
    // - `CapRights` のメモリレイアウトは FreeBSD `<sys/caprights.h>` の `struct cap_rights`
    //   と一致させる（`repr(C)`、`u64` 2 要素）。ABI が変わる将来のバージョン
    //   （`CAP_RIGHTS_VERSION` > 0）には対応しない（現行 FreeBSD 14.x は version 0 固定）。
    // - `cap_rights_limit` に渡す fd は呼び出し時点で有効である必要がある。
    unsafe extern "C" {
        fn cap_rights_limit(fd: RawFd, rights: *const CapRights) -> libc::c_int;
        fn cap_enter() -> libc::c_int;
        fn cap_sandboxed() -> libc::c_int;
    }

    /// 複数の権利ビットから `CapRights` を組み立てる（`CAP_NONE` に各ビットを OR する
    /// 実装で、`cap_rights_set`/`__cap_rights_set` と等価な結果になる）。
    fn build_rights(bits: &[u64]) -> CapRights {
        // CAP_NONE 相当の初期値: 各要素の「バージョン/インデックスタグ」ビットのみ立てる。
        let mut cr = CapRights {
            cr_rights: [1u64 << 57, 1u64 << 58],
        };
        for &bit in bits {
            let idx = ((bit >> 57) & 0x1F) as usize - 1; // capright() は 57+idx にタグを置く
            cr.cr_rights[idx] |= bit;
        }
        cr
    }

    /// 指定した fd へ権利を制限する（不可逆: 拡大方向の再設定はできない）。
    fn limit(fd: RawFd, bits: &[u64]) -> io::Result<()> {
        let rights = build_rights(bits);
        let ret = unsafe { cap_rights_limit(fd, &rights as *const CapRights) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// リスナー fd（`accept(2)` 前）へ権利を制限する。
    ///
    /// `CAP_ACCEPT`（accept4 含む）・`CAP_EVENT`（kqueue readiness 待ち）・
    /// `CAP_SETSOCKOPT`（accept 後の TCP_NODELAY 等）・
    /// `CAP_GETPEERNAME`/`CAP_GETSOCKNAME` に加え、
    /// `CAP_READ`/`CAP_WRITE`/`CAP_SHUTDOWN` を許可する。
    ///
    /// FreeBSD では **accept された接続 fd はリスナーの rights を継承**する
    /// （capsicum(4)。継承 rights のさらなる縮小は可能だが拡大は不可）。そのため
    /// リスナー rights には「接続 fd が必要とする権利」も含める必要がある。
    /// これを欠くと TLS ハンドシェイクの read/write が `ENOTCAPABLE`（os error 93）で
    /// 全滅する（F-120 Phase 4 の VM 検証で発見）。接続 fd ごとの追加の
    /// `cap_rights_limit` 呼び出しは per-accept の syscall 増となるため行わない
    /// （継承により上記セットへ既に制限されている）。
    pub fn limit_listener_rights(fd: RawFd) -> io::Result<()> {
        limit(
            fd,
            &[
                CAP_ACCEPT,
                CAP_EVENT,
                CAP_SETSOCKOPT,
                CAP_GETPEERNAME,
                CAP_GETSOCKNAME,
                CAP_READ,
                CAP_WRITE,
                CAP_SHUTDOWN,
            ],
        )
    }

    /// accept 済み接続 fd へ権利を制限する。
    ///
    /// `CAP_READ`/`CAP_WRITE`（send/recv）・`CAP_EVENT`（readiness 待ち）・
    /// `CAP_SHUTDOWN`・`CAP_GETPEERNAME`/`CAP_GETSOCKNAME` を許可する。
    pub fn limit_connection_rights(fd: RawFd) -> io::Result<()> {
        limit(
            fd,
            &[
                CAP_READ,
                CAP_WRITE,
                CAP_EVENT,
                CAP_SHUTDOWN,
                CAP_GETPEERNAME,
                CAP_GETSOCKNAME,
            ],
        )
    }

    /// アクセスログ fd へ権利を制限する（追記書き込みのみ）。
    pub fn limit_log_rights(fd: RawFd) -> io::Result<()> {
        limit(fd, &[CAP_WRITE, CAP_SEEK, CAP_FCNTL])
    }

    /// 静的ファイル配信用ディレクトリ fd へ権利を制限する。
    ///
    /// `CAP_LOOKUP` により `openat(2)` 等でこの fd 配下の相対パス解決のみを許可する
    /// （capability mode では絶対パスの解決ができないため、静的ファイル配信は
    /// ディレクトリ fd 経由の `*at()` 系 syscall へ切り替える必要がある。呼び出し側の
    /// ファイル配信経路が `openat` ベースであることが前提）。
    ///
    /// `CAP_EVENT` は静的配信のディスクの監視（kqueue の `EVFILT_VNODE`）のため。監視はルートのハンドルのこの fd の複製と、
    /// そこから `openat` で開いた配下（権利はこの fd のものを受け継ぐ）に付ける（B-621 の 2 回目。新しい syscall は無い。
    /// `fstatat` に要る `CAP_FSTATAT` は `CAP_FSTAT | CAP_LOOKUP`、`fdopendir`・`readdir` は `CAP_READ`・`CAP_SEEK`・`CAP_FSTAT`）。
    ///
    /// fd からリンクを解決する経路（`cache::resolve::resolve_beneath`。B-621 の 3 回目）は、この fd とそこから `openat` で
    /// 開いた配下（同じ権利を受け継ぐ）に `openat`（`CAP_LOOKUP` と開く向きの権利 `CAP_READ`）・
    /// `fstatat(AT_SYMLINK_NOFOLLOW)`（`CAP_FSTATAT` = `CAP_FSTAT | CAP_LOOKUP`）・`readlinkat`（`CAP_LOOKUP`。namei が
    /// 起点の fd に求めるのは `CAP_LOOKUP` だけ）を出す。どれもここの権利の内で、3 つとも capability mode で許された
    /// `*at()` の syscall。`..` も絶対パスも `*at()` へ渡さない（名前は 1 つずつ。capability mode が断る形を作らない）。
    pub fn limit_static_dir_rights(fd: RawFd) -> io::Result<()> {
        limit(
            fd,
            &[
                CAP_READ, CAP_LOOKUP, CAP_FSTAT, CAP_SEEK, CAP_MMAP_R, CAP_FCNTL, CAP_EVENT,
            ],
        )
    }

    /// プロセスを capability mode（`cap_enter(2)`）へ落とす。
    ///
    /// capability mode に入ると `connect(2)`・絶対パスの `open(2)` 等グローバル名前空間
    /// 操作が一切できなくなる（不可逆）。呼び出し元は「プロキシ/upstream を使わない
    /// 静的ファイル配信のみの構成」であることを事前に確認していること
    /// （設計ドキュメント 4.2 節）。
    pub fn enter_capability_mode() -> io::Result<()> {
        let ret = unsafe { cap_enter() };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        info!("capsicum: entered capability mode (cap_enter)");
        Ok(())
    }

    /// 現在のプロセスが capability mode 内にいるか判定する。
    pub fn is_capability_mode() -> bool {
        unsafe { cap_sandboxed() != 0 }
    }

    // ------------------------------------------------------------------
    // F-123: capability mode 下の静的ファイル配信（ディレクトリ fd + `openat`/
    // `fstatat` 相対化 + `O_RESOLVE_BENEATH`/`AT_RESOLVE_BENEATH`）
    //
    // capability mode（`cap_enter`）では絶対パスの `open`/`stat`/`realpath` が禁止
    // されるため、File ルートのルートディレクトリを **cap_enter 前** に open して
    // ディレクトリ fd を保持し（`limit_static_dir_rights` で CAP_LOOKUP/CAP_READ 等へ
    // 制限）、配信時の open/stat をその fd 相対の `*at()` へ切り替える。パストラバーサル
    // 封じ込めは `O_RESOLVE_BENEATH`（FreeBSD 13+）が担う（`..`/シンボリックリンクで
    // ルート外へ抜ける解決を EACCES で拒否。capability mode 自体の beneath 強制と多重化）。
    // ------------------------------------------------------------------
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// `O_RESOLVE_BENEATH`（`<sys/fcntl.h>`、FreeBSD 13+）。`openat` の flags に付与すると
    /// 解決経路が開始 fd の配下を逸脱した時点で失敗する。`libc` クレート未公開のため定義。
    const O_RESOLVE_BENEATH: libc::c_int = 0x0080_0000;
    /// `AT_RESOLVE_BENEATH`（`<sys/fcntl.h>`、FreeBSD 13+）。`fstatat` 等の at-flags 版。
    const AT_RESOLVE_BENEATH: libc::c_int = 0x2000;

    /// 登録済み静的ルート（config の File パス（プレフィックス照合用）、その canonical 形、
    /// ディレクトリ fd）。capability mode 下の設定リロードで足したルートは、この fd の下に開く
    /// （B-621。`open_dir_below_startup_root`）。canonical 形はルートの実体のパスで、ルートの中を指す絶対
    /// シンボリックリンクの先から字句のまま外す前置き（`cache::resolve`）と、リロードで足したルートの実体のパスの土台
    /// （そこから fd でたどった名前をつなぐ。B-621 の 4 回目）に使う。
    static STATIC_DIRS: OnceLock<Vec<(PathBuf, PathBuf, RawFd)>> = OnceLock::new();
    /// 静的配信の openat 相対化が有効か（`init_static_dirfds` 成功後に true）。
    static STATIC_ACTIVE: AtomicBool = AtomicBool::new(false);

    /// `fstatat` から得た配信判断に必要な最小メタデータ。
    pub struct StaticStat {
        pub len: u64,
        pub mtime: Option<SystemTime>,
        pub is_file: bool,
        pub is_dir: bool,
    }

    /// File ルートのルートディレクトリ群を open し、ディレクトリ fd を登録する
    /// （**`cap_enter` 前** に呼ぶこと。以降 openat/fstatat 相対化が有効化される）。
    ///
    /// 各 fd は `limit_static_dir_rights` で CAP_LOOKUP/CAP_READ/CAP_FSTAT/CAP_SEEK/
    /// CAP_MMAP_R/CAP_FCNTL へ制限する。canonicalize は絶対パス操作のため cap_enter 前に
    /// 済ませる（dirfd を開くためだけに使用。プレフィックス照合は config パス原形で行う）。
    pub fn init_static_dirfds(roots: &[PathBuf]) -> io::Result<()> {
        let mut dirs: Vec<(PathBuf, PathBuf, RawFd)> = Vec::new();
        for root in roots {
            // 照合キーは config に書かれたパス原形（配信側はこの原形を prefix に絶対パスを
            // 構築するため）。dirfd を開くためだけ canonicalize する。
            let canonical = match root.canonicalize() {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        "capsicum: skipping static root {:?}: canonicalize failed: {}",
                        root, e
                    );
                    continue;
                }
            };
            if dirs.iter().any(|(p, _, _)| p == root) {
                continue;
            }
            let cpath = CString::new(canonical.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                // B-111: 単一ファイルの File ルート（`mode = "memory"` 等）は O_DIRECTORY で
                // ENOTDIR になる。ここで全体を中断すると他のディレクトリルートも未登録になり、
                // capability mode の静的配信が全滅するため、そのルートだけ飛ばす
                // （単一ファイルは起動時に読み込み済み、または従来経路で扱う）。
                warn!(
                    "capsicum: skipping static root {:?}: cannot open it as a directory: {}",
                    root,
                    io::Error::last_os_error()
                );
                continue;
            }
            limit_static_dir_rights(fd)?;
            info!(
                "capsicum: registered static root {:?} (dirfd={}, canonical {:?})",
                root, fd, canonical
            );
            dirs.push((root.clone(), canonical, fd));
        }
        // 入れ子のルートは内側を先に見る（`cache::resolve` の Linux 版と同じ。B-305）。`.`（裸の名前の 1 つのファイルの
        // ルート）は名前の段を持たないので最後（B-621 の 4 回目。照合は `most_specific_root` が段の数で選ぶ）
        dirs.sort_by_key(|(root, _, _)| {
            std::cmp::Reverse(crate::cache::root::root_specificity(root))
        });
        let _ = STATIC_DIRS.set(dirs);
        STATIC_ACTIVE.store(true, Ordering::Release);
        Ok(())
    }

    /// 静的配信の openat 相対化が有効か（ホットパスでの単一 relaxed-acquire ロード）。
    #[inline]
    pub fn static_serving_active() -> bool {
        STATIC_ACTIVE.load(Ordering::Acquire)
    }

    /// 絶対パスを登録ルート配下の相対パスへ解決し、ルート dirfd と NUL 終端された
    /// 相対パス（`&CStr`）をコールバック `f` に渡す（F-155: ゼロアロケーション版。
    /// 相対パスの置き方は `with_rel_cstr`）。
    ///
    /// - 有効化されていない / どのルート配下でもない場合は `None`
    ///   （呼び出し側は通常経路へフォールバックする）。
    ///
    /// B-621: 要求の経路は使わない（要求はルートのハンドルの下を開く。`cache::root`）。設定の読み込み（capability mode
    /// の中のリロード）が File のルートを確かめる・`mode = "memory"` のファイルを読むときだけ使う。
    ///
    /// capability mode の外では `None`（呼び出し側は起動と同じくパスで確かめ・読む）。表の fd は起動のときに開いた
    /// ディレクトリなので、起動の後にリンクを付け替えたルート（`current -> releases/6`）の下を表から引くと、前の
    /// ディレクトリから答える（B-621 の 5 回目: 4 回目までは capability mode の外のリロードも表を引き、付け替えた先に
    /// だけあるファイルのルートを足したリロードを `ENOENT` で断り続け、`mode = "memory"` のファイルとその事前圧縮の兄弟を
    /// 前のリリースから読み直した。B-547 と同じ古い表の問題）。capability mode の中はパスで開けないので表を使う（付け
    /// 替えは再起動で反映する）
    fn with_resolved_root<F, T>(abs: &Path, f: F) -> Option<io::Result<T>>
    where
        F: FnOnce(RawFd, &Path, &CStr) -> io::Result<T>,
    {
        if !static_serving_active() || !is_capability_mode() {
            return None;
        }
        // 含むもののうち最も深い登録済みのルート（裸の名前は `.` の下。`.` は最後の手段。B-621 の 3・4 回目）
        let (rel, (_, canonical, fd)) =
            crate::cache::root::most_specific_root(abs, STATIC_DIRS.get()?, |(root, _, _)| {
                root.as_path()
            })?;
        with_rel_cstr(rel, |rel| f(*fd, canonical.as_path(), rel))
    }

    /// capability mode の中で、リロードで足した File のルートのディレクトリ `path` を開く（B-621）。起動のときに開いた
    /// ルート（[`init_static_dirfds`]）のうち `path` を含む最も深いもの（`.` は最後の手段）の下に開き
    /// （`open_dir_with_real_path`）、権利を制限する。含むものが無ければ開けない（capability mode では絶対パスを開けない）。
    ///
    /// 返すパスはそのディレクトリの実体のパス（ルートの中を指す絶対リンクの前置き。要求と読み込みの検査が使う）。求め方は
    /// `open_dir_with_real_path`（求められなければ空で、そのルートは絶対リンクをたどらない。B-621 の 6 回目）
    pub fn open_dir_below_startup_root(path: &Path) -> io::Result<(std::os::fd::OwnedFd, PathBuf)> {
        use std::os::fd::AsRawFd as _;
        let (rel, (_, canonical, fd)) = STATIC_DIRS
            .get()
            .and_then(|dirs| crate::cache::root::most_specific_root(path, dirs, |(root, _, _)| root.as_path()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "in capability mode a static root can only be opened below a static root opened at startup",
                )
            })?;
        let (dir, canonical) = open_dir_with_real_path(
            *fd,
            canonical,
            rel,
            crate::cache::resolve::resolve_dir_beneath,
        )?;
        limit_static_dir_rights(dir.as_raw_fd())?;
        Ok((dir, canonical))
    }

    /// `dirfd`（実体のパスが `canonical` のディレクトリ）の下のディレクトリ `rel` を開き、その実体のパスと返す（B-621 の
    /// 4・5 回目）。
    ///
    /// - 開くのは 1 回の `openat(O_RESOLVE_BENEATH | O_DIRECTORY)`（3 回目と同じ。途中のディレクトリは検索の権利だけで
    ///   通れる）。実体のパスを知るためだけに、fd からリンクを解決する経路（`walk`。`cache::resolve::resolve_dir_beneath`）
    ///   でもたどり、たどり着いたディレクトリが開いたものと同じ（`st_dev`・`st_ino`）なら、`canonical` に実際にたどった
    ///   名前（途中のリンクを展開したもの）をつないだものを実体のパスにする（`current -> releases/7` を通るルートは
    ///   `.../releases/7`。4 回目）。
    /// - たどれない（途中に読めず検索だけ許すディレクトリ〈0711〉があると、`walk` は途中の段を `O_RDONLY` で開けずに
    ///   `EACCES`）か、間で付け替えられて違うディレクトリへ着いたときは、`openat` の fd のまま、実体のパスは空（分からない）。
    ///   空の実体のパスのルートは、その下の絶対リンクをたどらない（前置きが無い。`cache::resolve` の `strip_root`）:
    ///   ディレクトリのルートの絶対リンクは 404、名前が絶対リンクの 1 つのファイルのルートはリロードで断る。相対リンクは
    ///   たどる。5 回目: 4 回目は `walk` で開いたので、検索だけ許すディレクトリの下のルートを足したリロードは通るのに、
    ///   ルートは再起動まで 404 になった。6 回目: 5 回目は分からないときに設定に書いた残りを字句のままつないだので、起動時の
    ///   ディレクトリをリンク〈`current -> releases/6`〉で開いていると前置きが `.../releases/6/<残り>` になり（文書の
    ///   「`path` に書いたパス」と違う）、残りにリンクがあると、次の起動（パスを正規化する）が断る絶対リンクを受け付けた
    ///   （リロードが起動より多く受け付けた）。実体のパスを検索の権利だけで求めるのは F-371。
    /// - `openat` が `ENOTCAPABLE` で断ったとき（途中にルートの中を指す絶対リンク・ルートの上へ出て戻る `..` がある）は、
    ///   `walk` で開いたものを使う（4 回目と同じ。ルートの外へ出るものは `walk` が断る）。ほかの誤りはそのまま返す
    fn open_dir_with_real_path<W>(
        dirfd: RawFd,
        canonical: &Path,
        rel: &Path,
        walk: W,
    ) -> io::Result<(std::os::fd::OwnedFd, PathBuf)>
    where
        W: FnOnce(RawFd, &Path, &[u8]) -> io::Result<(std::fs::File, PathBuf)>,
    {
        use std::os::fd::AsRawFd as _;
        let join = |names: &Path| {
            if names.as_os_str().is_empty() {
                canonical.to_path_buf()
            } else {
                canonical.join(names)
            }
        };
        let opened = with_rel_cstr(rel, |c| open_dir_beneath(dirfd, c)).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the static root path is too long or contains NUL",
            )
        })?;
        match opened {
            Ok(dir) => {
                let real = match walk(dirfd, canonical, rel.as_os_str().as_bytes()) {
                    Ok((walked, names)) if same_file(dir.as_raw_fd(), walked.as_raw_fd()) => {
                        join(&names)
                    }
                    _ => PathBuf::new(),
                };
                Ok((dir, real))
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOTCAPABLE) => {
                let (walked, names) = walk(dirfd, canonical, rel.as_os_str().as_bytes())?;
                Ok((std::os::fd::OwnedFd::from(walked), join(&names)))
            }
            Err(e) => Err(e),
        }
    }

    /// `dirfd` の下のディレクトリ `rel` を開く（`O_RESOLVE_BENEATH`。B-431・B-621）
    fn open_dir_beneath(dirfd: RawFd, rel: &CStr) -> io::Result<std::os::fd::OwnedFd> {
        // SAFETY: dirfd は開いているディレクトリの fd、rel は NUL 終端された C 文字列
        let fd = unsafe {
            libc::openat(
                dirfd,
                rel.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat が返した所有権のある有効な fd
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }

    /// 2 つの fd が同じファイル（`st_dev`・`st_ino`）か。`fstat` できなければ違うとする
    fn same_file(a: RawFd, b: RawFd) -> bool {
        let id = |fd: RawFd| {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: fd は呼び出し側が開いている fd、st は有効な書き込み先
            (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev, st.st_ino))
        };
        matches!((id(a), id(b)), (Some(x), Some(y)) if x == y)
    }

    /// 相対パスを NUL 終端して **スタック上の固定長バッファ**（FreeBSD の `PATH_MAX` = 1024 バイト、NUL 終端込み）
    /// へ置き、`f` に渡す。`CString::new` によるヒープ確保は一切行わない（静的ファイルアクセスのたびに実行される
    /// ホットパスのため。F-155）。
    ///
    /// - 相対パスが空なら `"."` を使う（旧 `resolve_root` と同じ挙動）。
    /// - 相対パスの途中に NUL バイトを含む場合は `None` を返す（`CString::new` が
    ///   NUL 混入時にエラーを返していた既存の安全性を落とさないため）。
    /// - 相対パス（NUL 終端込み）が `PATH_MAX`(1024) に収まらない場合も `None` を
    ///   返す。FreeBSD の `openat`/`fstatat` はこの場合どのみち `ENAMETOOLONG` に
    ///   なるため、ヒープへフォールバックしてまで受理する意味がない
    ///   （ホットパスにアロケーション経路を残さないほうが AGENTS.md の規約に沿うと
    ///   判断し、設計書にある「CString フォールバック」はあえて採用していない）。
    fn with_rel_cstr<R>(rel: &Path, f: impl FnOnce(&CStr) -> R) -> Option<R> {
        let rel_bytes = rel.as_os_str().as_bytes();
        let src: &[u8] = if rel_bytes.is_empty() {
            b"."
        } else {
            rel_bytes
        };
        if src.contains(&0) || src.len() >= 1024 {
            return None;
        }
        let mut buf = [0u8; 1024];
        buf[..src.len()].copy_from_slice(src);
        buf[src.len()] = 0;
        // SAFETY: buf[..=src.len()] は「NUL を含まないことを確認済みの
        // src」+ 末尾 1 バイトの 0 からなり、CStr::from_bytes_with_nul の
        // 不変条件（NUL は末尾に 1 個のみ）を満たす。
        let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=src.len()]) };
        Some(f(cstr))
    }

    /// `abs` が起動時に登録したルートの下にあるか（syscall を発行しない）。capability mode の中のリロードが、足した
    /// File のルートを開けるか（`open_dir_below_startup_root` で開ける場所か）を確かめるのに使う（F-178・B-621）。
    /// 裸の名前（`robots.txt`）の 1 つのファイルのルートは `.` を登録するので、`.` の下に数える（B-621 の 3 回目）
    pub fn is_registered_static_root(abs: &Path) -> bool {
        if !static_serving_active() {
            return false;
        }
        STATIC_DIRS.get().is_some_and(|dirs| {
            crate::cache::root::most_specific_root(abs, dirs, |(root, _, _)| root.as_path())
                .is_some()
        })
    }

    /// capability mode の中で、起動時に登録したルートの dirfd 相対に読み取り専用で開く。
    /// `None` = 相対化対象外（capability mode の外・どのルートの下でもない。呼び出し側は起動と同じく絶対パスで開く）。
    /// `Some(Err)` = 相対化対象だが開けなかった（404 相当）。
    ///
    /// `O_RESOLVE_BENEATH` が `ENOTCAPABLE` で断ったもの（ルートの外・ルートの中を指す絶対シンボリックリンク・ルートの
    /// 上へ出て戻る `..`）は、fd からリンクを解決する経路（`cache::resolve::resolve_beneath`）で開き直す（要求と同じ経路。
    /// B-621 の 3 回目）。この関数は設定の読み込み（`mode = "memory"` のファイル・事前圧縮の兄弟）が使う。capability mode
    /// の外では表を使わない（`with_resolved_root`。B-621 の 5 回目）
    pub fn open_static_ro(abs: &Path) -> Option<io::Result<std::fs::File>> {
        with_resolved_root(abs, |dirfd, canonical, rel| {
            // SAFETY: dirfd は登録したルートの開いている fd、rel は NUL 終端された C 文字列
            let fd = unsafe {
                libc::openat(
                    dirfd,
                    rel.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
                )
            };
            if fd >= 0 {
                // SAFETY: openat が返した所有権のある有効な fd。
                return Ok(unsafe { std::fs::File::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOTCAPABLE) {
                return crate::cache::resolve::resolve_beneath(dirfd, canonical, rel.to_bytes())
                    .map(|(f, _)| f);
            }
            Err(e)
        })
    }

    /// カーネルの封じ込め（`O_RESOLVE_BENEATH`）が断ったリンクを fd の経路でたどろうとして、権限で断られた（`EACCES`。
    /// B-621 の 6 回目）。途中のディレクトリを読み取りで開けない（読めず検索だけ許すディレクトリ〈0711〉）ことが多いが、
    /// 検索もできないディレクトリ・ファイルそのものが読めないときも同じ（7 回目: どの段かは見分けないので、文言はどれにも
    /// 当てはまるようにする）。リンクの先も、ルートの実体のパスも分からない。`io::Error`（`PermissionDenied`）の中身にして、
    /// ほかの誤り（無い・外へ出る）と見分ける
    #[derive(Debug)]
    pub struct UnreadableOnTheWay;

    impl std::fmt::Display for UnreadableOnTheWay {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(
                "a link that capability mode resolves step by step cannot be followed: a directory on the way, or the file itself, cannot be read by this process",
            )
        }
    }

    impl std::error::Error for UnreadableOnTheWay {}

    /// [`UnreadableOnTheWay`] の誤りか
    pub fn is_unreadable_on_the_way(e: &io::Error) -> bool {
        e.get_ref()
            .is_some_and(|inner| inner.is::<UnreadableOnTheWay>())
    }

    /// fd の経路の `EACCES`（途中の段・ファイルそのものを開けなかった。どの段かは見分けない）を [`UnreadableOnTheWay`] に
    /// する。ほかはそのまま
    fn unreadable_if_denied(e: io::Error) -> io::Error {
        if e.raw_os_error() == Some(libc::EACCES) {
            io::Error::new(io::ErrorKind::PermissionDenied, UnreadableOnTheWay)
        } else {
            e
        }
    }

    /// `abs` を含む、起動時に登録したルートのうち最も深いもの（`with_resolved_root` が確かめに使うもの。`.` は最後の手段）。
    /// 断りのメッセージに、確かめたディレクトリを出す（B-621 の 6 回目）
    pub fn startup_root_containing(abs: &Path) -> Option<&'static Path> {
        let dirs = STATIC_DIRS.get()?;
        crate::cache::root::most_specific_root(abs, dirs, |(root, _, _)| root.as_path())
            .map(|(_, (root, _, _))| root.as_path())
    }

    /// capability mode の中で、起動時に登録したルートの dirfd 相対に `fstatat` する（`canonicalize`+`metadata` 代替）。
    /// `None` は `open_static_ro` と同じ（capability mode の外では呼び出し側が起動と同じく `metadata` で確かめる）。
    ///
    /// `AT_RESOLVE_BENEATH` が `ENOTCAPABLE` で断ったもの（ルートの中を指す絶対シンボリックリンク等）は、fd からリンクを
    /// 解決する経路で開いて属性を読む（要求と同じ経路で、capability mode の中のリロードの検査が要求と同じ結論になる。以前は
    /// 「無い」と答え、名前が絶対リンクの 1 つのファイルのルートを含むリロードを変わっていなくても断った。B-621 の 3 回目）。
    /// その経路は途中の段を読み取りで開くので、読めず検索だけ許すディレクトリがあると `EACCES` になる（ファイルそのものが
    /// 読めないときも）。それは [`UnreadableOnTheWay`] にする（リロードの検証が、そのリンクをたどれない断りにする。B-621 の
    /// 6・7 回目。そうしたディレクトリの下では、外へ出るリンクもリンクを読む前に断られるので、こちらの断りになる）
    pub fn stat_static(abs: &Path) -> Option<io::Result<StaticStat>> {
        with_resolved_root(abs, |dirfd, canonical, rel| {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let ret = unsafe { libc::fstatat(dirfd, rel.as_ptr(), &mut st, AT_RESOLVE_BENEATH) };
            if ret != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ENOTCAPABLE) {
                    let (_f, meta) =
                        crate::cache::resolve::resolve_beneath(dirfd, canonical, rel.to_bytes())
                            .map_err(unreadable_if_denied)?;
                    return Ok(StaticStat {
                        len: meta.len(),
                        mtime: meta.modified().ok(),
                        is_file: meta.is_file(),
                        is_dir: meta.is_dir(),
                    });
                }
                return Err(e);
            }
            let is_file = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
            let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let mtime = {
                let secs = st.st_mtime;
                let nsecs = st.st_mtime_nsec;
                if secs >= 0 {
                    Some(UNIX_EPOCH + Duration::new(secs as u64, nsecs as u32))
                } else {
                    None
                }
            };
            Ok(StaticStat {
                len: st.st_size as u64,
                mtime,
                is_file,
                is_dir,
            })
        })
    }

    // ------------------------------------------------------------------
    // F-136: capability mode 下の TLS 証明書ホットリロード（cert/key の dirfd 相対化）
    //
    // F-123 の静的配信 dirfd と同じ仕組みで、cert/key **各ファイルの親ディレクトリ** fd を
    // `cap_enter` 前に確保しておく。`src/tls_reload.rs` の単一チョークポイント
    // （`read_pem`/`pem_mtime`）がここを経由して `openat`/`fstatat`（`O_RESOLVE_BENEATH`）で
    // 読み書きすることで、capability mode 下でも証明書リロードが継続動作する。
    //
    // 静的配信の登録（複数ディレクトリ・prefix 照合）と異なり、こちらは cert/key の
    // **具体的な 1 ファイルずつ**を登録する（config で指定された元のパス値をキーに、
    // 対応する dirfd + ファイル名 CString を引く）。
    // ------------------------------------------------------------------

    /// 登録済み TLS 証明書ファイル（config パス原形 → (親ディレクトリ dirfd, ファイル名)）。
    static TLS_CERT_ENTRY: OnceLock<(PathBuf, RawFd, CString)> = OnceLock::new();
    /// 登録済み TLS 秘密鍵ファイル（同上）。
    static TLS_KEY_ENTRY: OnceLock<(PathBuf, RawFd, CString)> = OnceLock::new();
    /// TLS 証明書の dirfd 相対化が有効か（`init_tls_cert_dirfds` 成功後に true）。
    static TLS_CERT_ACTIVE: AtomicBool = AtomicBool::new(false);

    /// 1 ファイルの親ディレクトリを open し、(dirfd, ファイル名 CString) を返す。
    ///
    /// canonicalize は絶対パス操作のため `cap_enter` 前にのみ呼ぶ（呼び出し元が保証する）。
    fn open_parent_dirfd(path: &Path) -> io::Result<(RawFd, CString)> {
        let canonical = path.canonicalize()?;
        let parent = canonical.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {:?} has no parent directory", canonical),
            )
        })?;
        let filename = canonical.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {:?} has no file name", canonical),
            )
        })?;
        let parent_c = CString::new(parent.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let fd = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // TLS 証明書/秘密鍵ディレクトリは静的配信ルートと同じ最小権利で十分
        // （CAP_LOOKUP による openat 相対解決 + CAP_FSTAT による fstatat）。
        limit_static_dir_rights(fd)?;
        let filename_c = CString::new(filename.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file name contains NUL"))?;
        Ok((fd, filename_c))
    }

    /// cert/key の親ディレクトリ fd を open し、登録する（**`cap_enter` 前**に呼ぶこと）。
    ///
    /// 以降 `read_pem`/`pem_mtime`（`src/tls_reload.rs`）が capability mode 下で
    /// これらの登録済みパスに対する読み取り・mtime 取得を dirfd 相対化できるようになる。
    /// cert と key が同じディレクトリにあっても、それぞれ独立して dirfd を open する
    /// （F-123 の静的ルートのような重複排除は行わない。TLS 証明書は高々 2 ファイルのため
    /// 単純さを優先する）。
    pub fn init_tls_cert_dirfds(cert: &Path, key: &Path) -> io::Result<()> {
        let (cert_fd, cert_name) = open_parent_dirfd(cert)?;
        let (key_fd, key_name) = open_parent_dirfd(key)?;
        let _ = TLS_CERT_ENTRY.set((cert.to_path_buf(), cert_fd, cert_name));
        let _ = TLS_KEY_ENTRY.set((key.to_path_buf(), key_fd, key_name));
        TLS_CERT_ACTIVE.store(true, Ordering::Release);
        info!(
            "capsicum: registered directory fds for the TLS certificate and key (cert={:?}, key={:?})",
            cert, key
        );
        Ok(())
    }

    /// TLS 証明書の dirfd 相対化が有効か（ホットパスではなく TLS リロードの低頻度パスで
    /// 呼ばれるだけなので relaxed-acquire の単純ロードで十分）。
    #[inline]
    pub fn tls_cert_dirfds_active() -> bool {
        TLS_CERT_ACTIVE.load(Ordering::Acquire)
    }

    /// 登録済み cert/key パスのいずれかに一致すれば (dirfd, ファイル名) を返す。
    /// 一致しない、または未登録の場合は `None`（呼び出し側は通常経路 std::fs へフォールバック）。
    fn resolve_tls_path(abs: &Path) -> Option<(RawFd, &'static CString)> {
        if !tls_cert_dirfds_active() {
            return None;
        }
        if let Some((p, fd, name)) = TLS_CERT_ENTRY.get() {
            if p == abs {
                return Some((*fd, name));
            }
        }
        if let Some((p, fd, name)) = TLS_KEY_ENTRY.get() {
            if p == abs {
                return Some((*fd, name));
            }
        }
        None
    }

    /// capability mode 下で登録済み cert/key を dirfd 相対に読み取り専用 open する。
    /// `None` = 相対化対象外（未登録パス。呼び出し側は通常の絶対パス経路にフォールバック）。
    /// `Some(Err)` = 相対化対象だが openat 失敗。
    pub fn open_tls_pem_ro(abs: &Path) -> Option<io::Result<std::fs::File>> {
        let (dirfd, name) = resolve_tls_path(abs)?;
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
            )
        };
        if fd < 0 {
            Some(Err(io::Error::last_os_error()))
        } else {
            // SAFETY: openat が返した所有権のある有効な fd。
            Some(Ok(unsafe { std::fs::File::from_raw_fd(fd) }))
        }
    }

    /// capability mode 下で登録済み cert/key の mtime を `fstatat` で取得する
    /// （`std::fs::metadata().modified()` 代替）。
    pub fn stat_tls_pem(abs: &Path) -> Option<io::Result<StaticStat>> {
        let (dirfd, name) = resolve_tls_path(abs)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let ret = unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, AT_RESOLVE_BENEATH) };
        if ret != 0 {
            return Some(Err(io::Error::last_os_error()));
        }
        let is_file = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let mtime = {
            let secs = st.st_mtime;
            let nsecs = st.st_mtime_nsec;
            if secs >= 0 {
                Some(UNIX_EPOCH + Duration::new(secs as u64, nsecs as u32))
            } else {
                None
            }
        };
        Some(Ok(StaticStat {
            len: st.st_size as u64,
            mtime,
            is_file,
            is_dir,
        }))
    }

    // ------------------------------------------------------------------
    // F-178: capability mode 下の設定リロード（設定ファイル・アクセスログの dirfd 相対化）
    //
    // F-136 の証明書と同じく、`cap_enter` 前に **親ディレクトリ** の fd を確保しておき、
    // リロード時はファイル名を毎回 `openat`（`O_RESOLVE_BENEATH`）で引き直す。名前で引き直す
    // ので、エディタや構成管理ツールの rename による置き換えにも追従する。
    //
    // 証明書（`open_parent_dirfd`）と違い、まず「設定に書かれたパスの親ディレクトリ」を開く。
    // ディレクトリ内の相対シンボリックリンク（Kubernetes ConfigMap の `..data` 方式など）は
    // `O_RESOLVE_BENEATH` の範囲内なので、差し替えにも追従できる。そのファイル名がディレクトリ
    // 外を指す（絶対シンボリックリンク等で `openat` が失敗する）場合だけ、登録時点の実体の
    // 親ディレクトリを開く（`open_parent_dirfd` と同じ。以後の差し替えには追従しない）。
    // ------------------------------------------------------------------

    /// 名前付きファイルの登録（config に書かれたパス原形、親ディレクトリ fd、ファイル名）。
    type NamedFile = (PathBuf, RawFd, CString);

    /// 登録済み設定ファイル。
    static CONFIG_ENTRY: OnceLock<NamedFile> = OnceLock::new();
    /// 登録済みアクセスログファイル。
    static ACCESS_LOG_ENTRY: OnceLock<NamedFile> = OnceLock::new();

    /// `path` の親ディレクトリを開いて `bits` の権利へ制限し、(dirfd, ファイル名) を返す。
    ///
    /// `probe` が真なら、開いた dirfd から `openat(O_RESOLVE_BENEATH)` でファイルを読めるかを
    /// 確かめ、読めなければ実体（canonical パス）の親ディレクトリを開き直す。
    /// 絶対パスの `open`/`canonicalize` を使うため `cap_enter` 前にのみ呼ぶ。
    fn open_named_file_dir(path: &Path, bits: &[u64], probe: bool) -> io::Result<(RawFd, CString)> {
        let open_dir = |dir: &Path| -> io::Result<RawFd> {
            let dir_c = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
            let fd = unsafe {
                libc::open(
                    dir_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(fd)
            }
        };
        let split = |p: &Path| -> io::Result<(PathBuf, CString)> {
            let name = p.file_name().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("path {:?} has no file name", p),
                )
            })?;
            let parent = match p.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => PathBuf::from("."),
            };
            let name_c = CString::new(name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "file name contains NUL")
            })?;
            Ok((parent, name_c))
        };

        let (parent, name) = split(path)?;
        let fd = open_dir(&parent.canonicalize()?)?;
        if probe {
            let probe_fd = unsafe {
                libc::openat(
                    fd,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
                )
            };
            if probe_fd < 0 {
                let e = io::Error::last_os_error();
                unsafe { libc::close(fd) };
                // ディレクトリ外を指すシンボリックリンク等。実体の親ディレクトリを開く。
                let canonical = path.canonicalize().map_err(|_| e)?;
                let (cparent, cname) = split(&canonical)?;
                let cfd = open_dir(&cparent)?;
                limit(cfd, bits)?;
                return Ok((cfd, cname));
            }
            unsafe { libc::close(probe_fd) };
        }
        limit(fd, bits)?;
        Ok((fd, name))
    }

    fn lookup_named(
        entry: &'static OnceLock<NamedFile>,
        abs: &Path,
    ) -> Option<(RawFd, &'static CStr)> {
        let (p, fd, name) = entry.get()?;
        if p == abs {
            Some((*fd, name.as_c_str()))
        } else {
            None
        }
    }

    /// 設定ファイルの親ディレクトリ fd を登録する（**`cap_enter` 前**に呼ぶこと）。
    ///
    /// 権利は読み取りのみ（`CAP_LOOKUP`/`CAP_READ`/`CAP_FSTAT`/`CAP_FCNTL` ほか静的配信と同じ集合）。
    /// 同じディレクトリの他のファイルも読める点は運用ガイドに書く（専用ディレクトリ推奨）。
    pub fn init_config_dirfd(path: &Path) -> io::Result<()> {
        let (fd, name) = open_named_file_dir(
            path,
            &[
                CAP_READ, CAP_LOOKUP, CAP_FSTAT, CAP_SEEK, CAP_MMAP_R, CAP_FCNTL,
            ],
            true,
        )?;
        if CONFIG_ENTRY.set((path.to_path_buf(), fd, name)).is_err() {
            unsafe { libc::close(fd) };
            return Ok(());
        }
        info!(
            "capsicum: registered the directory fd of config file {:?} (SIGHUP reload works in capability mode)",
            path
        );
        Ok(())
    }

    /// 登録済み設定ファイルを dirfd 相対で読む。
    /// `None` = 未登録（呼び出し側は通常の `fs::read_to_string` へ）。
    pub fn read_config_file(abs: &Path) -> Option<io::Result<String>> {
        use std::io::Read;
        let (dirfd, name) = lookup_named(&CONFIG_ENTRY, abs)?;
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
            )
        };
        if fd < 0 {
            return Some(Err(io::Error::last_os_error()));
        }
        // SAFETY: openat が返した所有権のある有効な fd。
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut s = String::new();
        Some(f.read_to_string(&mut s).map(|_| s))
    }

    /// アクセスログの親ディレクトリ fd を登録する（**`cap_enter` 前**に呼ぶこと）。
    ///
    /// 権利は `CAP_LOOKUP`/`CAP_CREATE`/`CAP_WRITE`/`CAP_SEEK`/`CAP_FSTAT`/`CAP_FCNTL`。
    /// 開いたログファイルの fd はこの権利を継承する（読み取りはできない）。
    pub fn init_access_log_dirfd(path: &Path) -> io::Result<()> {
        let (fd, name) = open_named_file_dir(
            path,
            &[
                CAP_LOOKUP, CAP_CREATE, CAP_WRITE, CAP_SEEK, CAP_FSTAT, CAP_FCNTL,
            ],
            false,
        )?;
        if ACCESS_LOG_ENTRY
            .set((path.to_path_buf(), fd, name))
            .is_err()
        {
            unsafe { libc::close(fd) };
            return Ok(());
        }
        info!(
            "capsicum: registered the directory fd of access log {:?} (SIGHUP reopen works in capability mode)",
            path
        );
        Ok(())
    }

    /// 登録済みアクセスログを dirfd 相対で追記用に開く（無ければ作る）。
    /// `None` = 未登録（呼び出し側は通常の `OpenOptions` へ）。
    pub fn open_access_log_append(abs: &Path) -> Option<io::Result<std::fs::File>> {
        let (dirfd, name) = lookup_named(&ACCESS_LOG_ENTRY, abs)?;
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_WRONLY
                    | libc::O_APPEND
                    | libc::O_CREAT
                    | libc::O_CLOEXEC
                    | O_RESOLVE_BENEATH,
                0o666 as libc::c_uint,
            )
        };
        if fd < 0 {
            Some(Err(io::Error::last_os_error()))
        } else {
            // SAFETY: openat が返した所有権のある有効な fd。
            Some(Ok(unsafe { std::fs::File::from_raw_fd(fd) }))
        }
    }

    // ------------------------------------------------------------------
    // B-344: `[logging]` のログファイル（app・error）の日ごとの切り替え
    //
    // ログファイルは日付ごとに `<名前>-<YYYYMMDD>.<拡張子>` を新しく開く（`logging::DailyFile`）。
    // capability mode では絶対パスで開けないので、設定のパスの親ディレクトリの fd を cap_enter 前に
    // 登録し、同じディレクトリのファイルを `openat(O_RESOLVE_BENEATH)` で開く。
    // ------------------------------------------------------------------

    /// 登録済みのログファイルの親ディレクトリ（設定のパスの親、dirfd）。
    static LOG_FILE_DIRS: std::sync::Mutex<Vec<(PathBuf, RawFd)>> =
        std::sync::Mutex::new(Vec::new());

    /// 設定のパスの親ディレクトリ（`DailyFile` が作るパスと同じ形で比べる）。
    fn log_file_parent(path: &Path) -> PathBuf {
        match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    /// `[logging]` のログファイルの親ディレクトリ fd を登録する（**`cap_enter` 前**に呼ぶこと）。
    ///
    /// 権利はアクセスログと同じ `CAP_LOOKUP`/`CAP_CREATE`/`CAP_WRITE`/`CAP_SEEK`/`CAP_FSTAT`/`CAP_FCNTL`
    /// （読み取りはできない）。同じディレクトリは 1 回だけ登録する。
    pub fn init_log_file_dirfd(path: &Path) -> io::Result<()> {
        let parent = log_file_parent(path);
        let mut dirs = LOG_FILE_DIRS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dirs.iter().any(|(p, _)| *p == parent) {
            return Ok(());
        }
        let (fd, _name) = open_named_file_dir(
            path,
            &[
                CAP_LOOKUP, CAP_CREATE, CAP_WRITE, CAP_SEEK, CAP_FSTAT, CAP_FCNTL,
            ],
            false,
        )?;
        dirs.push((parent, fd));
        info!(
            "capsicum: registered the directory fd of log file {:?} (the daily log file can be opened in capability mode)",
            path
        );
        Ok(())
    }

    /// 登録済みのディレクトリにあるログファイルを追記用に開く（無ければ作る）。
    /// `None` = そのディレクトリは未登録（呼び出し側は通常の `OpenOptions` へ）。
    pub fn open_log_file_append(abs: &Path) -> Option<io::Result<std::fs::File>> {
        let parent = log_file_parent(abs);
        let dirfd = {
            let dirs = LOG_FILE_DIRS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dirs.iter().find(|(p, _)| *p == parent)?.1
        };
        let name = match abs.file_name().map(|n| CString::new(n.as_bytes())) {
            Some(Ok(n)) => n,
            _ => {
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid log file name",
                )))
            }
        };
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_WRONLY
                    | libc::O_APPEND
                    | libc::O_CREAT
                    | libc::O_CLOEXEC
                    | O_RESOLVE_BENEATH,
                0o666 as libc::c_uint,
            )
        };
        if fd < 0 {
            Some(Err(io::Error::last_os_error()))
        } else {
            // SAFETY: openat が返した所有権のある有効な fd。
            Some(Ok(unsafe { std::fs::File::from_raw_fd(fd) }))
        }
    }

    /// jail 名から jid を解決し `jail_attach(2)` する（root 前提）。
    ///
    /// `jail_get(2)`（`<sys/jail.h>`）へ `{"name", jail_name}` の iovec ペアを渡して jid を
    /// 引かせ、続けて `jail_attach(jid)` する。libjail（`-ljail`）へのリンクを避けるため
    /// 生の `jail_get`/`jail_attach` syscall ラッパを直接 FFI 宣言する。
    ///
    /// # 不変条件
    /// - `iovec` 配列は `jail_get` 呼び出し中のみ有効な借用（`name`/`nameval` の
    ///   `CString`/バッファは呼び出しが完了するまでスコープ内で生存させる）。
    /// - 失敗（jail 未存在・権限不足等）は呼び出し元に明確なエラーとして伝播する
    ///   （設計ドキュメント 4.2 節: 「失敗時は明確なエラー」）。
    pub fn attach_jail(jail_name: &str) -> io::Result<()> {
        unsafe extern "C" {
            fn jail_get(
                iov: *mut libc::iovec,
                niov: libc::c_uint,
                flags: libc::c_int,
            ) -> libc::c_int;
            fn jail_attach(jid: libc::c_int) -> libc::c_int;
        }

        let name_key = std::ffi::CString::new("name").expect("no interior NUL");
        let name_val = std::ffi::CString::new(jail_name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "jail_name has NUL byte"))?;
        let errmsg_key = std::ffi::CString::new("errmsg").expect("no interior NUL");
        let mut errbuf = vec![0u8; 256];

        let mut iov = [
            libc::iovec {
                iov_base: name_key.as_ptr() as *mut libc::c_void,
                iov_len: name_key.as_bytes_with_nul().len(),
            },
            libc::iovec {
                iov_base: name_val.as_ptr() as *mut libc::c_void,
                iov_len: name_val.as_bytes_with_nul().len(),
            },
            libc::iovec {
                iov_base: errmsg_key.as_ptr() as *mut libc::c_void,
                iov_len: errmsg_key.as_bytes_with_nul().len(),
            },
            libc::iovec {
                iov_base: errbuf.as_mut_ptr() as *mut libc::c_void,
                iov_len: errbuf.len(),
            },
        ];

        // SAFETY: iov の各 iov_base は上記ローカル変数（CString/Vec）を指し、この
        // unsafe ブロック内で jail_get 呼び出しが完了するまで生存している。
        let jid = unsafe { jail_get(iov.as_mut_ptr(), iov.len() as libc::c_uint, 0) };
        if jid < 0 {
            let errmsg = std::ffi::CStr::from_bytes_until_nul(&errbuf)
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(io::Error::other(format!(
                "jail_get(\"{}\") failed: {} ({})",
                jail_name,
                io::Error::last_os_error(),
                errmsg
            )));
        }

        // SAFETY: jid は直前の jail_get が返した有効な jail ID。
        let ret = unsafe { jail_attach(jid) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        info!(
            "capsicum/jail: attached to jail \"{}\" (jid={})",
            jail_name, jid
        );
        Ok(())
    }

    /// B-431・B-621: リロードで足した内側のルートは、外側のルートの fd の下に自分のハンドルとして開き
    /// （`open_dir_below_startup_root` が `openat` で断られたときに使う `cache::resolve::resolve_dir_beneath`）、その下は
    /// そのハンドルへ封じ込めて開く（登録表の OnceLock は触らない）。
    #[cfg(test)]
    mod inner_root_tests {
        use super::*;
        use std::os::fd::AsRawFd as _;

        fn open_ro(dirfd: RawFd, rel: &str) -> io::Result<std::fs::File> {
            let rel = CString::new(rel).unwrap();
            // SAFETY: dirfd は開いているディレクトリの fd、rel は NUL 終端された C 文字列
            let fd = unsafe {
                libc::openat(
                    dirfd,
                    rel.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat が返した所有権のある有効な fd
            Ok(unsafe { std::fs::File::from_raw_fd(fd) })
        }

        fn read(r: io::Result<std::fs::File>) -> io::Result<String> {
            use std::io::Read;
            let mut s = String::new();
            r?.read_to_string(&mut s)?;
            Ok(s)
        }

        // 理由付き allow: 試験のフィクスチャを書く
        #[allow(clippy::disallowed_methods)]
        #[test]
        fn inner_root_confines_paths_below_it() {
            let dir = tempfile::tempdir().unwrap();
            let outer = dir.path();
            let inner = outer.join("sub");
            std::fs::create_dir(&inner).unwrap();
            std::fs::write(inner.join("ok.txt"), b"inner-ok").unwrap();
            std::fs::write(outer.join("secret.txt"), b"outer-secret").unwrap();
            std::os::unix::fs::symlink("../secret.txt", inner.join("link")).unwrap();
            let path = CString::new(outer.as_os_str().as_bytes()).unwrap();
            // SAFETY: NUL 終端された有効なパス
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: open が返した所有権のある有効な fd（試験の終わりに閉じる）
            let _outer = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let canonical = outer.canonicalize().unwrap();
            let open_dir_beneath = |rel: &str| {
                crate::cache::resolve::resolve_dir_beneath(fd, &canonical, rel.as_bytes())
                    .map(|(dir, _)| std::os::fd::OwnedFd::from(dir))
            };
            let inner_fd =
                open_dir_beneath("sub").expect("open the inner root below the outer one");
            // 内側のルートの下のファイルは開ける
            assert_eq!(
                read(open_ro(inner_fd.as_raw_fd(), "ok.txt")).unwrap(),
                "inner-ok"
            );
            // 内側のルートの外を指すシンボリックリンクは断る（リンク先は外側のルートの中にある）
            assert!(
                read(open_ro(inner_fd.as_raw_fd(), "link")).is_err(),
                "escaped the inner root"
            );
            // 外側の fd で直に開くと、外側の封じ込めだけで通ってしまう（ルートごとにハンドルを持つ理由）
            assert_eq!(read(open_ro(fd, "sub/link")).unwrap(), "outer-secret");
            // 内側のルートが無ければ開けない（404 相当）
            assert!(open_dir_beneath("gone").is_err());
            // 外側の外へは開けない
            assert!(open_dir_beneath("..").is_err());
        }
    }

    /// B-621 の 5 回目（S5-2）: リロードで足したルートのディレクトリは 1 回の `openat` で開き、実体のパスを知るためだけに
    /// fd の経路でたどる。たどれない（読めず検索だけ許すディレクトリ）・違うディレクトリへ着いたときは、実体のパスは
    /// 分からない（空）で、そのルートは絶対リンクをたどらない（6 回目。登録表の OnceLock は触らない）
    #[cfg(test)]
    mod open_dir_with_real_path_tests {
        use super::*;
        use std::os::fd::AsRawFd as _;

        fn read_at(dir: &std::os::fd::OwnedFd, name: &str) -> String {
            use std::io::Read;
            let c = CString::new(name).unwrap();
            // SAFETY: dir は開いているディレクトリの fd、c は NUL 終端された C 文字列
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC,
                )
            };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: openat が返した所有権のある有効な fd
            let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
            let mut out = String::new();
            f.read_to_string(&mut out).unwrap();
            out
        }

        // 理由付き allow: 試験のフィクスチャを書く
        #[allow(clippy::disallowed_methods)]
        #[test]
        fn opens_with_one_openat_and_has_no_link_prefix_when_the_walk_fails() {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            std::fs::create_dir_all(base.join("rel/7/sub")).unwrap();
            std::fs::write(base.join("rel/7/sub/f.txt"), "in-7").unwrap();
            // ルートの中の絶対リンク（実体のパスで書いたもの）と相対リンク
            std::os::unix::fs::symlink(
                base.join("rel/7/sub/f.txt"),
                base.join("rel/7/sub/abs.txt"),
            )
            .unwrap();
            std::os::unix::fs::symlink("f.txt", base.join("rel/7/sub/rel.txt")).unwrap();
            std::os::unix::fs::symlink("rel/7", base.join("cur")).unwrap();
            std::os::unix::fs::symlink(base.join("rel/7"), base.join("abs")).unwrap();
            let c = CString::new(base.as_os_str().as_bytes()).unwrap();
            // SAFETY: NUL 終端された有効なパス
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: open が返した所有権のある有効な fd（試験の終わりに閉じる）
            let root = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let walk = crate::cache::resolve::resolve_dir_beneath;
            let open =
                |rel: &str| open_dir_with_real_path(root.as_raw_fd(), &base, Path::new(rel), walk);

            // たどれる: 実体のパスは実際にたどった名前
            let (dir, real) = open("cur/sub").unwrap();
            assert_eq!(real, base.join("rel/7/sub"));
            assert_eq!(read_at(&dir, "f.txt"), "in-7");
            let (_, real) = open("").unwrap();
            assert_eq!(real, base);
            // `openat` が ENOTCAPABLE で断る形（ルートの中を指す絶対リンク）は fd の経路で開く（4 回目と同じ）
            let (dir, real) = open("abs/sub").unwrap();
            assert_eq!(real, base.join("rel/7/sub"));
            assert_eq!(read_at(&dir, "f.txt"), "in-7");
            // ルートの外へは開かない
            assert!(open("..").is_err());

            // 実体のパスが分かるルートは、それで始まる絶対リンクをたどる
            let read_beneath = |dir: &std::os::fd::OwnedFd, prefix: &Path, name: &str| {
                use std::io::Read;
                crate::cache::resolve::resolve_beneath(dir.as_raw_fd(), prefix, name.as_bytes())
                    .map(|(mut f, _)| {
                        let mut out = String::new();
                        f.read_to_string(&mut out).unwrap();
                        out
                    })
            };
            let (dir, real) = open("cur/sub").unwrap();
            assert_eq!(read_beneath(&dir, &real, "abs.txt").unwrap(), "in-7");

            // たどれない（検索だけ許すディレクトリが途中にあると EACCES）: `openat` の fd のまま、実体のパスは空（分からない。
            // 6 回目: 5 回目は設定に書いた残りを字句のままつなぎ、起動時のディレクトリがリンクを通ると文書と違う前置きになり、
            // 残りのリンクでは次の起動が断る絶対リンクを受け付けた）
            let failing = |_: RawFd, _: &Path, _: &[u8]| -> io::Result<(std::fs::File, PathBuf)> {
                Err(io::Error::from_raw_os_error(libc::EACCES))
            };
            let (dir, real) =
                open_dir_with_real_path(root.as_raw_fd(), &base, Path::new("cur/sub"), failing)
                    .unwrap();
            assert!(real.as_os_str().is_empty(), "{real:?}");
            assert_eq!(read_at(&dir, "f.txt"), "in-7");
            // 前置きの無いルートは、その下の絶対リンクをたどらない（外へ出るとして断る。ディレクトリのルートでは 404）が、
            // 相対リンクはたどる
            let refused = read_beneath(&dir, &real, "abs.txt").unwrap_err();
            assert!(crate::cache::resolve::is_leaves_root(&refused), "{refused}");
            assert_eq!(read_beneath(&dir, &real, "rel.txt").unwrap(), "in-7");
            // たどった先が開いたものと違う（間で付け替えられた）: 分からない（空）
            let elsewhere = |fd: RawFd, canonical: &Path, _: &[u8]| {
                crate::cache::resolve::resolve_dir_beneath(fd, canonical, b"rel")
            };
            let (_, real) =
                open_dir_with_real_path(root.as_raw_fd(), &base, Path::new("cur/sub"), elsewhere)
                    .unwrap();
            assert!(real.as_os_str().is_empty(), "{real:?}");
            // `openat` が ENOTCAPABLE で断り、たどれもしない: 開けない
            assert!(open_dir_with_real_path(
                root.as_raw_fd(),
                &base,
                Path::new("abs/sub"),
                failing
            )
            .is_err());

            // 本物の検索だけ許すディレクトリの下も開ける（4 回目は途中の段を O_RDONLY で開けず、root でないプロセスでは
            // 開けなかった）。持ち主（この試験）にも読む権利を残さない（0311。7 回目: 0711 では持ち主が読めるので、root で
            // ない持ち主でも実体のパスが分かり、分からない側を確かめていなかった）。root には権限が効かないので実体のパスが
            // 分かり、root でなければ分からない（空）。FreeBSD のゲストは root で回すので、分からない側は上の差し込んだ
            // たどりの失敗と、security-e2e の低いポートの段（www へ降格した capability mode の 0711）で確かめる
            std::fs::create_dir_all(base.join("priv/site")).unwrap();
            std::fs::write(base.join("priv/site/f.txt"), "in-priv").unwrap();
            std::fs::set_permissions(base.join("priv"), std::fs::Permissions::from_mode(0o311))
                .unwrap();
            let opened = open("priv/site");
            std::fs::set_permissions(base.join("priv"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let (dir, real) = opened.unwrap();
            // SAFETY: 引数の無い問い合わせ
            if unsafe { libc::geteuid() } == 0 {
                assert_eq!(real, base.join("priv/site"));
            } else {
                assert!(real.as_os_str().is_empty(), "{real:?}");
            }
            assert_eq!(read_at(&dir, "f.txt"), "in-priv");
        }

        /// B-621 の 6 回目: fd の経路の `EACCES` だけを [`UnreadableOnTheWay`] にする（ほかの誤りはそのまま）
        #[test]
        fn only_a_denied_walk_becomes_unreadable_on_the_way() {
            let e = unreadable_if_denied(io::Error::from_raw_os_error(libc::EACCES));
            assert!(is_unreadable_on_the_way(&e), "{e}");
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let e = unreadable_if_denied(io::Error::from_raw_os_error(libc::ENOENT));
            assert!(!is_unreadable_on_the_way(&e));
            assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
            let e = unreadable_if_denied(crate::cache::resolve::leaves_root());
            assert!(!is_unreadable_on_the_way(&e));
            assert!(crate::cache::resolve::is_leaves_root(&e));
        }
    }

    /// F-178: 名前付きファイルの dirfd 登録（cap_enter はしない。登録表の OnceLock も触らない）。
    #[cfg(test)]
    mod named_file_dir_tests {
        use super::*;

        const READ_BITS: &[u64] = &[CAP_READ, CAP_LOOKUP, CAP_FSTAT, CAP_SEEK, CAP_FCNTL];

        fn read_via(fd: RawFd, name: &CStr) -> io::Result<String> {
            use std::io::Read;
            let f = unsafe {
                libc::openat(
                    fd,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | O_RESOLVE_BENEATH,
                )
            };
            if f < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = unsafe { std::fs::File::from_raw_fd(f) };
            let mut out = String::new();
            file.read_to_string(&mut out)?;
            Ok(out)
        }

        /// B-344: 登録したログファイルの親ディレクトリの fd から、日付の付いた別名のファイルを作って追記できる。
        /// 未登録のディレクトリは `None`（通常の open へ）。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（書き出したファイルを読み戻す）
        fn log_file_dir_opens_dated_files_in_the_registered_dir() {
            use std::io::Write;
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("app.log");
            init_log_file_dirfd(&base).unwrap();
            // 同じディレクトリを 2 回登録しても 1 つ（fd を重ねて開かない）
            init_log_file_dirfd(&dir.path().join("error.log")).unwrap();
            let parent = log_file_parent(&base);
            let n = LOG_FILE_DIRS
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| *p == parent)
                .count();
            assert_eq!(n, 1);
            let dated = dir.path().join("app-20261108.log");
            for line in ["a\n", "b\n"] {
                let mut f = open_log_file_append(&dated)
                    .expect("the directory is registered")
                    .unwrap();
                f.write_all(line.as_bytes()).unwrap();
            }
            assert_eq!(std::fs::read_to_string(&dated).unwrap(), "a\nb\n");
            let other = tempfile::tempdir().unwrap();
            assert!(open_log_file_append(&other.path().join("app-20261108.log")).is_none());
        }

        /// B-344: capability mode の中では絶対パスでログファイルを開けない（ftlog の日次の切り替えは `unwrap` で
        /// panic していた）が、cap_enter 前に親ディレクトリの fd を登録しておけば `open_log_file_append` で次の日の
        /// ファイルを作って書ける。cap_enter は戻せないので fork した子で確かめる（FreeBSD の libc の malloc と
        /// veil-alloc は fork の前後で自分の錠を取り直すので、子でも割り当てられる）。
        ///
        /// B-681: 子が取る錠は `LOG_FILE_DIRS` だけ（ログ・`eprintln!`・panic には行かない。失敗は終了コードで
        /// 返す）。ほかの試験のスレッド（`init_log_file_dirfd`・`open_log_file_append` を呼ぶもの。`logging` の
        /// 日ごとのファイルの試験も FreeBSD ではここを通る）がこの錠を持った瞬間に fork すると、子では錠が解けず
        /// 永久に止まり、親の `waitpid` も戻らなかった。fork の間はこのスレッドが錠を持ち、親と子のそれぞれが
        /// 自分の写しを手放す。待ちは `wait_forked_child`（上限つき）。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（書き出したファイルを読み戻す）
        fn log_file_dir_opens_the_next_day_file_in_capability_mode() {
            use std::io::Write;
            use std::os::unix::ffi::OsStrExt;
            let dir = tempfile::tempdir().unwrap();
            init_log_file_dirfd(&dir.path().join("app.log")).unwrap();
            let dated = dir.path().join("app-20261109.log");
            let abs = CString::new(dated.as_os_str().as_bytes()).unwrap();

            // B-681: 子が取る錠を、fork の間このスレッドが持つ（ほかのスレッドが持ったまま子へ写らない）
            let held = LOG_FILE_DIRS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pid = unsafe { libc::fork() };
            // 親でも子でも、自分の写しの錠を手放す（子の写しを持っているのは、子に写ったこのスレッド）
            drop(held);
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                // ===== 子 =====
                if unsafe { cap_enter() } != 0 {
                    unsafe { libc::_exit(42) };
                }
                // 絶対パスでは開けない（ECAPMODE）
                let fd = unsafe {
                    libc::open(
                        abs.as_ptr(),
                        libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC,
                        0o666 as libc::c_uint,
                    )
                };
                if fd >= 0 {
                    unsafe { libc::_exit(10) };
                }
                let code = match open_log_file_append(&dated) {
                    Some(Ok(mut f)) => {
                        if f.write_all(b"next-day\n").is_ok() {
                            0
                        } else {
                            13
                        }
                    }
                    Some(Err(_)) => 11,
                    None => 12,
                };
                unsafe { libc::_exit(code) };
            }
            let status = crate::security::wait_forked_child(pid);
            assert!(libc::WIFEXITED(status), "child died: {status:#x}");
            let code = libc::WEXITSTATUS(status);
            if code == 42 {
                eprintln!("cap_enter is not available; skipping");
                return;
            }
            // 10: 絶対パスで開けた 11: 開けなかった 12: 未登録扱い 13: 書けなかった
            assert_eq!(code, 0, "child exit code");
            assert_eq!(std::fs::read_to_string(&dated).unwrap(), "next-day\n");
        }

        /// rename による置き換えでも、名前で引き直すので新しい内容が読める。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（一時ディレクトリにファイルを置く・読み戻す）
        fn follows_rename_replacement() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("veil.toml");
            std::fs::write(&path, "v1").unwrap();
            let (fd, name) = open_named_file_dir(&path, READ_BITS, true).unwrap();
            assert_eq!(read_via(fd, &name).unwrap(), "v1");
            let tmp = dir.path().join("veil.toml.new");
            std::fs::write(&tmp, "v2").unwrap();
            std::fs::rename(&tmp, &path).unwrap();
            assert_eq!(read_via(fd, &name).unwrap(), "v2");
            unsafe { libc::close(fd) };
        }

        /// ディレクトリ内の相対シンボリックリンク（ConfigMap の `..data` 方式）は差し替えに追従する。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（一時ディレクトリにファイルを置く・読み戻す）
        fn follows_relative_symlink_swap() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("rev1")).unwrap();
            std::fs::create_dir(dir.path().join("rev2")).unwrap();
            std::fs::write(dir.path().join("rev1/veil.toml"), "rev1").unwrap();
            std::fs::write(dir.path().join("rev2/veil.toml"), "rev2").unwrap();
            std::os::unix::fs::symlink("rev1", dir.path().join("data")).unwrap();
            std::os::unix::fs::symlink("data/veil.toml", dir.path().join("veil.toml")).unwrap();
            let path = dir.path().join("veil.toml");
            let (fd, name) = open_named_file_dir(&path, READ_BITS, true).unwrap();
            assert_eq!(read_via(fd, &name).unwrap(), "rev1");
            std::os::unix::fs::symlink("rev2", dir.path().join("data.new")).unwrap();
            std::fs::rename(dir.path().join("data.new"), dir.path().join("data")).unwrap();
            assert_eq!(read_via(fd, &name).unwrap(), "rev2");
            unsafe { libc::close(fd) };
        }

        /// ディレクトリ外を指す絶対シンボリックリンクは、登録時点の実体の親ディレクトリを開く。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（一時ディレクトリにファイルを置く・読み戻す）
        fn absolute_symlink_falls_back_to_target_dir() {
            let real = tempfile::tempdir().unwrap();
            let link_dir = tempfile::tempdir().unwrap();
            std::fs::write(real.path().join("real.toml"), "real").unwrap();
            let path = link_dir.path().join("veil.toml");
            std::os::unix::fs::symlink(real.path().join("real.toml"), &path).unwrap();
            let (fd, name) = open_named_file_dir(&path, READ_BITS, true).unwrap();
            assert_eq!(name.to_bytes(), b"real.toml");
            assert_eq!(read_via(fd, &name).unwrap(), "real");
            unsafe { libc::close(fd) };
        }

        /// probe しない登録（アクセスログ）は、ファイルがまだ無くても親ディレクトリで登録できる。
        #[test]
        #[allow(clippy::disallowed_methods)] // 理由: 試験（一時ディレクトリにファイルを置く・読み戻す）
        fn log_dir_registration_does_not_require_the_file() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("access.log");
            let (fd, name) = open_named_file_dir(
                &path,
                &[
                    CAP_LOOKUP, CAP_CREATE, CAP_WRITE, CAP_SEEK, CAP_FSTAT, CAP_FCNTL,
                ],
                false,
            )
            .unwrap();
            let f = unsafe {
                libc::openat(
                    fd,
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_APPEND
                        | libc::O_CREAT
                        | libc::O_CLOEXEC
                        | O_RESOLVE_BENEATH,
                    0o666 as libc::c_uint,
                )
            };
            assert!(f >= 0, "{}", io::Error::last_os_error());
            let mut file = unsafe { std::fs::File::from_raw_fd(f) };
            use std::io::Write;
            file.write_all(b"line\n").unwrap();
            drop(file);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "line\n");
            unsafe { libc::close(fd) };
        }
    }
}

// ====================
// OpenBSD: pledge + unveil（F-120 Phase 5）
// ====================
//
// OpenBSD ネイティブのプロセスサンドボックス機構。Linux の seccomp/Landlock、
// FreeBSD の capsicum + jail に相当する。
//
// - `unveil(2)`: プロセスが以降アクセス可能なファイルシステムパスをホワイトリスト化する。
//   一度も unveil を呼んでいない間は全パスにアクセス可能（Linux/FreeBSD と同じ既定挙動）。
//   最初に unveil を呼んだ瞬間から、明示的に unveil していないパスへのアクセスは
//   `ENOENT` で拒否されるようになる。`unveil(NULL, NULL)` を呼ぶと以降の unveil 自体が
//   禁止される（新規パス追加ができなくなる不可逆操作）。
// - `pledge(2)`: プロセスが以降利用できるシステムコール群を "promise" 文字列
//   （空白区切りのカテゴリ名）で宣言する。宣言に含まれないシステムコールを呼ぶと
//   即座に `SIGABRT` でプロセスが終了する。再度 pledge して promise を**縮小**する
//   ことは可能（拡大は不可）。
//
// `libc` クレートは OpenBSD 向けの `pledge`/`unveil` を公開していない
// （2026-07 時点、libc 0.2.186 で未実装）ため、capsicum 同様に生の libc シンボルを
// 直接 FFI 宣言する（`<unistd.h>` 由来、追加リンクは不要）。
#[cfg(target_os = "openbsd")]
pub mod pledge_unveil {
    use ftlog::info;
    use std::ffi::CString;
    use std::io;
    use std::path::Path;

    // `int pledge(const char *promises, const char *execpromises);`
    // `int unveil(const char *path, const char *permissions);`
    //
    // # 不変条件
    // - `pledge`/`unveil` は OpenBSD libc（`<unistd.h>`）のシンボルであり、追加の
    //   ライブラリリンクは不要。
    // - 呼び出し側は渡す `CString` を呼び出し完了までスコープ内で生存させること。
    unsafe extern "C" {
        fn pledge(promises: *const libc::c_char, execpromises: *const libc::c_char) -> libc::c_int;
        fn unveil(path: *const libc::c_char, permissions: *const libc::c_char) -> libc::c_int;
    }

    /// 指定パスを `permissions`（unveil(2) の権限文字列。例: `"r"`/`"rwc"`）で unveil する。
    ///
    /// **`std::path::Path::exists()` による事前存在確認はしてはならない。** unveil は
    /// 最初の呼び出しの時点でファイルシステムのビューを「これまで unveil したパスのみ」に
    /// 制限する（未 unveil のパスは `stat` が `ENOENT` を返し、あたかも存在しないかのように
    /// 見える）。そのため 2 番目以降のパスに対して `exists()` を呼ぶと、既に unveil 済みで
    /// ない限り false になり、本来 unveil すべきパス（静的ファイルルート等）が unveil されず
    /// アクセス不能（`ENOENT` で 404）になる（F-122 の OpenBSD VM 検証で発見した実装バグ）。
    ///
    /// 代わりに unveil(2) を直接呼び、`ENOENT`（実在しない任意パス。未使用のキャッシュ/ログ
    /// ディレクトリ等）のみ非致命として無視する。それ以外のエラーは呼び出し元へ返す。
    pub fn unveil_path(path: &Path, permissions: &str) -> io::Result<()> {
        let path_c = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has NUL byte"))?;
        let perm_c = CString::new(permissions)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "permissions has NUL byte"))?;
        // SAFETY: path_c/perm_c はこの呼び出しが完了するまで生存する有効な NUL 終端バッファ。
        let ret = unsafe { unveil(path_c.as_ptr(), perm_c.as_ptr()) };
        if ret != 0 {
            let e = io::Error::last_os_error();
            // ENOENT: パスが実在しない（未使用の任意コンポーネント）。非致命として無視する。
            if e.raw_os_error() == Some(libc::ENOENT) {
                return Ok(());
            }
            return Err(e);
        }
        Ok(())
    }

    /// unveil をロックする（`unveil(NULL, NULL)`）。以降 unveil 呼び出し自体が失敗するようになる。
    ///
    /// 設定から導出した全パスの unveil が完了した後、初期化の最後に必ず 1 回呼ぶこと
    /// （呼ばないと unveil は「宣言済みパス以外へのアクセス拒否」を強制しない）。
    pub fn lock_unveil() -> io::Result<()> {
        // SAFETY: NULL/NULL は unveil(2) がロック要求として定義する呼び出し形式。
        let ret = unsafe { unveil(std::ptr::null(), std::ptr::null()) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        info!("unveil: locked (no further unveil calls permitted)");
        Ok(())
    }

    /// プロセスの promise 集合を pledge する。
    ///
    /// `execpromises` は常に `NULL`（veil は `exec(2)` 系を一切使わないため execpromises
    /// 自体が不要）。再度呼んで promise を縮小することはできるが拡大はできない
    /// （拡大しようとすると `EPERM`）。
    pub fn pledge_promises(promises: &str) -> io::Result<()> {
        let promises_c = CString::new(promises)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "promises has NUL byte"))?;
        // SAFETY: promises_c はこの呼び出しが完了するまで生存する有効な NUL 終端バッファ。
        // execpromises は NULL（exec 系を使わないため execpromises の宣言自体が不要）。
        let ret = unsafe { pledge(promises_c.as_ptr(), std::ptr::null()) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        info!("pledge: promises restricted to \"{}\"", promises);
        Ok(())
    }
}

// ====================
// macOS: sandbox_init（Seatbelt）（F-125）
// ====================
//
// macOS ネイティブのプロセスサンドボックス機構（Seatbelt）。Linux の
// seccomp/Landlock、FreeBSD の capsicum、OpenBSD の pledge/unveil に相当する。
//
// `sandbox_init(3)` は Apple により deprecated 指定されているが、libSystem に
// 現在も存在し機能する（Apple 自身の一部システムデーモンも内部で使用し続けている）。
// SBPL（Scheme 風 DSL）でプロファイル文字列を渡し、プロセス全体へ適用する
// （一度適用すると解除できない不可逆操作。pledge/capsicum と同様）。
//
// # 設計判断（実機検証不可のため保守的に）
//
// - ネットワークは `(allow network*)` で無条件許可する。プロキシ/upstream 構成の
//   把握（listen/connect 先の網羅）を静的にはできず、誤って絞ると起動不能になる
//   リスクの方が高いため、ネットワーク面はサンドボックスの対象外とする。
// - ファイル読み取りは設定から導出したパス（設定ファイル・証明書・鍵・CA・トークン・JWKS・WASM
//   モジュール・静的ルート・ログ/キャッシュ）と、動的リンカ・DNS 解決・信頼ストア・タイムゾーンが
//   参照するシステムのパス（`SYSTEM_READ_SUBPATHS`）の `subpath` に限る（F-282 SB-12）。
//   証明書・鍵などのファイルは親ディレクトリごと許す（シークレットの差し替えはディレクトリ内の
//   シンボリックリンクの付け替えで行われ、ファイル単体だと付け替え後の実体を読めない）。
//   メタデータの読み取り（`stat`）は経路のたどりに要るので無条件に許す（内容は読めない）。
//   許すパスは起動時に決まる。リロードで新しい場所を指すと、証明書・鍵はリロードが失敗し（稼働中の
//   設定は残る）、静的ルートは 404 になる。
// - ファイル書き込みは設定から導出したログ/ディスクキャッシュ/ACME の保存先/アップロードの一時
//   ディレクトリ・UDS の `subpath` に限る。
// - `process-fork`・`process-exec` は許さない（`deny default` のまま。veil は起動後に子プロセスを
//   作らない）。`signal (target self)`・`mach-lookup`（XPC・DNS・trustd 等のシステムサービス
//   解決に必要）・`system-socket` は許可する。
#[cfg(target_os = "macos")]
pub mod macos_sandbox {
    use ftlog::info;
    use std::ffi::CString;
    use std::io;
    use std::path::{Path, PathBuf};

    // `int sandbox_init(const char *profile, uint64_t flags, char **errorbuf);`
    // `void sandbox_free_error(char *errorbuf);`
    //
    // # 不変条件
    // - libSystem のシンボルであり、追加のライブラリリンクは不要（capsicum/pledge と
    //   同様、生の FFI 宣言のみで解決する）。
    // - `profile` は呼び出しが完了するまで生存する有効な NUL 終端バッファであること。
    // - `errorbuf` が非 NULL で返った場合、呼び出し元は `sandbox_free_error` で解放する
    //   責任を負う（Apple のドキュメント上の契約。C 文字列は sandbox_init が確保する）。
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            errorbuf: *mut *mut libc::c_char,
        ) -> libc::c_int;
        fn sandbox_free_error(errorbuf: *mut libc::c_char);
    }

    /// `sandbox_init` の `flags` 引数。プロファイル文字列を SBPL リテラルとして渡す場合は
    /// 0（`SANDBOX_NAMED` = 1 は `/usr/share/sandbox/*.sb` の名前付きプロファイル参照用で
    /// 今回は使わない）。
    const SANDBOX_LITERAL_PROFILE: u64 = 0;

    /// プロファイル生成に使う設定由来のパス集合（絶対パス。相対パスは収集時に作業ディレクトリで
    /// 解決する）。
    #[derive(Debug, Clone, Default)]
    pub struct SandboxPaths {
        /// 静的ファイル配信のルートディレクトリ（読み取り専用、`subpath`）。
        pub static_roots: Vec<PathBuf>,
        /// 設定ファイル・TLS 証明書・秘密鍵・CA・トークン・JWKS・WASM モジュール（読み取り専用。
        /// 親ディレクトリごと許す）。
        pub read_only: Vec<PathBuf>,
        /// アクセスログ/アプリログ・ディスクキャッシュ・ACME の保存先等のディレクトリと UDS
        /// （読み書き許可、`subpath`）。
        pub read_write: Vec<PathBuf>,
    }

    /// 設定に依らず読み取りを許すシステムのパス（Seatbelt はシンボリックリンクを解決した実体の
    /// パスで照合するので `/etc`・`/var` ではなく `/private/...` で書く）。
    ///
    /// - `/usr/lib`・`/System`・`/private/var/db/dyld`: 動的リンカと共有キャッシュ。
    /// - `/private/etc`・`/private/var/run/resolv.conf`: `hosts`・`resolv.conf`・`services` 等の名前解決。
    /// - `/Library/Keychains`・`/private/etc/ssl`: 上流の TLS 検証の信頼ストア。
    /// - `/usr/share`・`/private/var/db/timezone`: タイムゾーン・ロケール。
    /// - `/dev`: `/dev/urandom`・`/dev/null`。
    pub const SYSTEM_READ_SUBPATHS: &[&str] = &[
        "/usr/lib",
        "/usr/share",
        "/System",
        "/Library/Keychains",
        "/private/etc",
        "/private/var/db/dyld",
        "/private/var/db/timezone",
        "/private/var/run/resolv.conf",
        "/dev",
    ];

    /// SBPL 文字列リテラル内へ安全に埋め込めるようエスケープする（`\` と `"` のみ）。
    fn escape_sbpl_string(path: &Path) -> String {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    }

    /// `path` と、実在すればシンボリックリンクを解決した実体（`/tmp` → `/private/tmp` 等）の
    /// 両方を `(subpath ..)` として足す。ルート `/` は足さない（全体の許可になる）。
    fn push_subpath(out: &mut String, path: &Path) {
        let mut push = |p: &Path| {
            if p.as_os_str().is_empty() || p == Path::new("/") {
                return;
            }
            let line = format!("  (subpath \"{}\")\n", escape_sbpl_string(p));
            if !out.contains(&line) {
                out.push_str(&line);
            }
        };
        push(path);
        // 起動時コールドパス（プロファイル生成時に 1 回）。静的配信の経路ではない。
        #[allow(clippy::disallowed_methods)]
        let real = std::fs::canonicalize(path);
        if let Ok(real) = real {
            push(&real);
        }
    }

    /// ファイルなら親ディレクトリ（ルート直下のファイルはファイル自体）、ディレクトリならそれ自体。
    fn read_only_scope(path: &Path) -> &Path {
        if path.is_dir() {
            return path;
        }
        match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() && parent != Path::new("/") => parent,
            _ => path,
        }
    }

    /// 設定から導出したパス集合から SBPL プロファイル文字列を生成する。
    ///
    /// `(deny default)` を基点に、読み取りは `SYSTEM_READ_SUBPATHS` と設定由来のパス、書き込みは
    /// `read_write` の `subpath` に限る（モジュール冒頭の設計判断コメント参照）。
    pub fn build_profile(paths: &SandboxPaths) -> String {
        let mut profile = String::from(
            "(version 1)\n\
             (deny default)\n\
             (allow signal (target self))\n\
             (allow mach-lookup)\n\
             (allow system-socket)\n\
             (allow network*)\n\
             (allow file-read-metadata)\n",
        );

        let mut read = String::new();
        for p in SYSTEM_READ_SUBPATHS {
            push_subpath(&mut read, Path::new(p));
        }
        for p in &paths.static_roots {
            push_subpath(&mut read, p);
        }
        for p in &paths.read_only {
            push_subpath(&mut read, read_only_scope(p));
        }
        profile.push_str("(allow file-read*\n");
        profile.push_str(&read);
        profile.push_str(")\n");

        if paths.read_write.is_empty() {
            profile.push_str("; no read-write subpaths configured\n");
        } else {
            let mut rw = String::new();
            for p in &paths.read_write {
                push_subpath(&mut rw, p);
            }
            profile.push_str("(allow file-read* file-write*\n");
            profile.push_str(&rw);
            profile.push_str(")\n");
        }

        profile
    }

    /// 生成したプロファイル文字列を `sandbox_init(3)` で適用する（不可逆）。
    pub fn apply(profile: &str) -> io::Result<()> {
        let c_profile = CString::new(profile)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let mut errorbuf: *mut libc::c_char = std::ptr::null_mut();
        // SAFETY: c_profile は呼び出し完了まで生存する。errorbuf は非 NULL で返った
        // 場合のみ後段で sandbox_free_error に渡す。
        let ret = unsafe {
            sandbox_init(
                c_profile.as_ptr(),
                SANDBOX_LITERAL_PROFILE,
                &mut errorbuf as *mut *mut libc::c_char,
            )
        };
        if ret != 0 {
            let message = if errorbuf.is_null() {
                "sandbox_init failed (no error detail)".to_string()
            } else {
                // SAFETY: errorbuf は sandbox_init が確保した NUL 終端 C 文字列。
                let msg = unsafe { std::ffi::CStr::from_ptr(errorbuf) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sandbox_free_error(errorbuf) };
                msg
            };
            return Err(io::Error::other(format!(
                "sandbox_init failed: {}",
                message
            )));
        }
        info!("macos sandbox: sandbox_init applied (Seatbelt, deny-default + limited file-read and file-write)");
        Ok(())
    }
}

// ====================
// Windows: Job Object（v0.6.0/F-125、best-effort）
// ====================
//
// Windows には seccomp/Landlock/capsicum/pledge/sandbox_init に相当するシステムコール
// フィルタリング機構が無い。代わりに Job Object（`CreateJobObjectW` +
// `SetInformationJobObject`）でプロセス全体にリソース制限を課す。これはシステムコール
// 単位のフィルタではなく、プロセス数・UI 操作・ジョブクローズ時の道連れ終了といった
// 粗粒度の制限にとどまる（実機検証不可のため、意図的に保守的な最小構成とする）。
//
// # 設計判断
//
// - `JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 1`: 子プロセスを生成しない veil の実行モデルと
//   一致する（fork/exec 相当を使わないため、誤って起動を妨げるリスクが低い）。
// - `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: プロセスが Job Object から外れる（ハンドルが
//   閉じられる）際にプロセスも終了する。異常終了時の子プロセス/ハンドルリークを防ぐ。
// - `JOBOBJECT_BASIC_UI_RESTRICTIONS`（`JOB_OBJECT_UILIMIT_HANDLES` 等）は今回は適用
//   しない: リバースプロキシは対話 UI を持たないため通常は無害だが、コンソール
//   ハンドル操作（Ctrl+C ハンドラ等）に予期せぬ干渉をする可能性があり、実機検証が
//   できない現状では見送る（将来の課題）。
// - メモリ/CPU の定量的な上限は設定ファイルに対応するキーが無いため設定しない
//   （config.toml から導出できる値が無いまま固定値を入れると環境依存の誤動作が
//   起きやすい）。
// ====================
// NetBSD: chroot + 特権降格 + rlimit（F-140）
// ====================
//
// NetBSD には OpenBSD の pledge/unveil に相当するランタイム API が無い
// （NetBSD 固有のサンドボックス機構は Veriexec — カーネル設定・ロード時の
// ファイル整合性検証機構であり、プロセスが自分自身にランタイムで適用できる
// syscall フィルタや unveil 相当のパス制限 API ではない — と
// secmodel_securelevel — システム全体の起動時セキュリティレベル設定であり、
// veil プロセスから呼べる API ではない）。したがって veil が NetBSD 上で
// 実際に適用できるプロセス自身のセキュリティ機構は次の 3 つに限られる:
//
// - `chroot(2)` + `chdir("/")`（本モジュール、設定で `chroot_dir` 指定時のみ）
// - `setgroups`/`setgid`/`setuid` による特権降格（POSIX 共通、
//   `src/system.rs::drop_privileges` が `#[cfg(unix)]` として既に NetBSD でも
//   動作する。本モジュール固有のコードは不要）
// - `RLIMIT_NOFILE` 等の rlimit（POSIX 共通、`crate::system::raise_nofile_limit`
//   が既に NetBSD でも動作する。本モジュール固有のコードは不要）
//
// pledge/unveil に相当する syscall フィルタ・パスホワイトリストは提供できないため、
// 起動時ログで「非対応」であることを正直に報告する（`report_security_support`）。
// OpenBSD 同様、非対象 OS でも設定キー自体は受理し警告して無視する
// （`enable_pledge`/`enable_unveil` 等と同じ方針）。
#[cfg(target_os = "netbsd")]
pub mod netbsd {
    use ftlog::{info, warn};
    use std::ffi::CString;
    use std::io;
    use std::path::Path;

    /// `chroot(2)` を適用し、`chdir("/")` で新ルート内へカレントディレクトリを移す。
    ///
    /// root 権限が必要（`libc::chroot` は非 root では `EPERM`）。呼び出し順序は
    /// **`drop_privileges`（setuid/setgid）より前**であること: 先に setuid してしまうと
    /// 多くの実装で `chroot(2)` 自体が `EPERM` になり、たとえ成功しても chroot の意味が
    /// 薄れる（setuid 後は権限が無く chroot の脱獄阻止効果を過信できない）。
    ///
    /// # 不変条件
    /// - `dir` は呼び出し時点で存在するディレクトリであること（存在しなければ
    ///   `chroot(2)` が `ENOENT` を返す）。
    /// - chroot 後にプロセスがアクセスする全パス（静的ファイルルート、TLS 証明書/鍵、
    ///   WASM モジュール、ログ/キャッシュディレクトリ等）は **新ルート基準の相対パスとして
    ///   解決可能**であること。これは呼び出し元（設定）の責務であり、本関数は
    ///   chroot(2) 自体の適用のみを行う。
    pub fn chroot_to(dir: &Path) -> io::Result<()> {
        let dir_c = CString::new(dir.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "chroot_dir has NUL byte"))?;
        // SAFETY: dir_c はこの呼び出しが完了するまで生存する有効な NUL 終端バッファ。
        if unsafe { libc::chroot(dir_c.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let root_c = CString::new("/").expect("no interior NUL");
        // SAFETY: root_c は静的に有効な NUL 終端バッファ。chroot 直後に新ルート内の
        // "/" へ chdir することで、相対パス解決が新ルート基準になることを保証する
        // （chroot(2) だけでは cwd が旧ルート基準のまま残り得るため必須）。
        if unsafe { libc::chdir(root_c.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        info!(
            "netbsd: chroot(2) applied, new root = \"{}\"",
            dir.display()
        );
        Ok(())
    }

    /// NetBSD のセキュリティ機能サポート状況を起動時ログへ正直に報告する。
    ///
    /// pledge/unveil に相当する API が無いことを明記し、実際に提供できる範囲
    /// （chroot + 特権降格 + rlimit）のみを "Available" として示す。
    pub fn report_security_support() {
        info!("=== NetBSD Security Feature Support ===");
        info!("chroot(2) + chdir(\"/\"): Available (opt-in via `chroot_dir`)");
        info!("setuid/setgid/setgroups privilege drop: Available (POSIX common path)");
        info!("RLIMIT_NOFILE and other rlimits: Available (POSIX common path)");
        warn!(
            "pledge(2)/unveil(2) equivalent: Not available on NetBSD (OpenBSD-specific API). \
             Veriexec is a kernel-config/load-time integrity mechanism, not a runtime API the \
             process can call; secmodel_securelevel is a system-wide boot-time setting, not a \
             per-process sandbox. veil provides no syscall filtering or path allowlisting on \
             NetBSD beyond chroot(2)."
        );
        info!("=========================================");
    }
}

#[cfg(windows)]
pub mod windows_security {
    use ftlog::info;
    use std::io;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// 現在のプロセスに Job Object を割り当て、最小限のリソース制限を適用する。
    ///
    /// 呼び出しは起動シーケンスのコールドパスで 1 回だけ行うこと。失敗しても
    /// プロセス自体は起動を継続できるよう、呼び出し側は `allow_security_failures`
    /// 設定に従ってエラーの扱いを決める。
    pub fn apply() -> io::Result<()> {
        // SAFETY: `CreateJobObjectW` は NULL の security attributes / name を許容し
        // （無名 Job Object を作成）、失敗時は NULL ハンドルを返す（GetLastError で
        // 詳細取得可能）。
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.BasicLimitInformation.ActiveProcessLimit = 1;

        // SAFETY: `info` はスタック上で完全に初期化済みの有効な構造体で、
        // `SetInformationJobObject` はその内容を読み取るのみ。
        let ret = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ret == 0 {
            let e = io::Error::last_os_error();
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
            return Err(e);
        }

        // SAFETY: `GetCurrentProcess()` は擬似ハンドル（常に有効、クローズ不要）。
        let ret = unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) };
        if ret == 0 {
            let e = io::Error::last_os_error();
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
            return Err(e);
        }

        // Job Object ハンドル自体は意図的にリークする（プロセス生涯にわたり有効で
        // あるべきため。プロセス終了時に OS がハンドルを回収する）。
        info!(
            "windows job object: applied (ACTIVE_PROCESS=1, KILL_ON_JOB_CLOSE) \
             — best-effort, no syscall-level filtering equivalent to seccomp/Landlock"
        );
        Ok(())
    }
}

/// B-681: 試験で `fork` した子を、上限つきで待つ（試験専用。返すのは `waitpid` の status〈生〉）。
///
/// 単体試験のプロセスは多スレッドで、ほかの試験のスレッドが錠を持った瞬間に `fork` すると、子ではその錠が
/// 永久に解けない（子に写るのは `fork` したスレッドだけ）。子がそこで止まっても `cargo test --lib` の全体を
/// 止めないよう、`waitpid(WNOHANG)` を期限まで回し、期限を過ぎたら子を SIGKILL して試験を失敗させる。
/// `exec` しない子で触ってよいものの規則は docs/dev/workflow-and-testing.md。
///
/// 使う試験（seccomp の 4 つ〈Linux x86_64〉、capsicum の 1 つと AIO の 1 つ〈FreeBSD〉）と同じ `cfg` にする（ほかの OS で
/// 使われない関数が残ると clippy の `dead_code` で落ちる）。
#[cfg(all(
    test,
    any(
        all(target_os = "linux", target_arch = "x86_64"),
        target_os = "freebsd"
    )
))]
#[allow(clippy::disallowed_methods)] // 理由: 試験（子の終了を間を置いて見に行く）
pub(crate) fn wait_forked_child(pid: libc::pid_t) -> libc::c_int {
    use std::time::{Duration, Instant};
    // 子の仕事は数ミリ秒。遅い VM（TCG の aarch64）でも十分に余る長さ
    const LIMIT: Duration = Duration::from_secs(60);
    let reap = |limit: Duration| -> Option<libc::c_int> {
        let deadline = Instant::now() + limit;
        let mut status: libc::c_int = 0;
        loop {
            // SAFETY: `status` は有効な書き込み先。`pid` はこの試験が fork した子
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if r == pid {
                return Some(status);
            }
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("waitpid({pid}) failed: {e}");
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if let Some(status) = reap(LIMIT) {
        return status;
    }
    // SAFETY: 止めるのはこの試験が fork した子だけ
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let reaped = reap(Duration::from_secs(10)).is_some();
    panic!(
        "the forked child {pid} did not exit within {LIMIT:?}; killed it (reaped: {reaped}). \
         Did it wait on a lock that another test thread held at fork time? (B-681)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // ====================
    // KernelVersion テスト
    // ====================

    #[test]
    fn test_kernel_version_parse() {
        let kernel = KernelVersion {
            major: 5,
            minor: 15,
            patch: 0,
        };
        assert!(kernel.supports_uring_restrictions());
        assert!(kernel.supports_seccomp());
        assert!(kernel.supports_landlock());
    }

    #[test]
    fn test_kernel_version_5_10() {
        // Linux 5.10 - io_uring制限サポート、Landlockなし
        let kernel = KernelVersion {
            major: 5,
            minor: 10,
            patch: 0,
        };
        assert!(kernel.supports_uring_restrictions());
        assert!(kernel.supports_seccomp());
        assert!(!kernel.supports_landlock());
    }

    #[test]
    fn test_kernel_version_5_13() {
        // Linux 5.13 - Landlockサポート開始
        let kernel = KernelVersion {
            major: 5,
            minor: 13,
            patch: 0,
        };
        assert!(kernel.supports_uring_restrictions());
        assert!(kernel.supports_seccomp());
        assert!(kernel.supports_landlock());
    }

    #[test]
    fn test_kernel_version_old() {
        // 古いカーネル (3.10)
        let kernel = KernelVersion {
            major: 3,
            minor: 10,
            patch: 0,
        };
        assert!(!kernel.supports_uring_restrictions());
        assert!(!kernel.supports_seccomp());
        assert!(!kernel.supports_landlock());
    }

    #[test]
    fn test_kernel_version_3_17() {
        // Linux 3.17 - seccompサポート開始
        let kernel = KernelVersion {
            major: 3,
            minor: 17,
            patch: 0,
        };
        assert!(!kernel.supports_uring_restrictions());
        assert!(kernel.supports_seccomp());
        assert!(!kernel.supports_landlock());
    }

    #[test]
    fn test_kernel_version_display() {
        let kernel = KernelVersion {
            major: 6,
            minor: 8,
            patch: 48,
        };
        assert_eq!(format!("{}", kernel), "6.8.48");
    }

    // ====================
    // SeccompMode テスト
    // ====================

    #[test]
    fn test_seccomp_mode_parse() {
        assert_eq!(SeccompMode::parse_str("disabled"), SeccompMode::Disabled);
        assert_eq!(SeccompMode::parse_str("log"), SeccompMode::Log);
        assert_eq!(SeccompMode::parse_str("strict"), SeccompMode::Strict);
        assert_eq!(SeccompMode::parse_str("filter"), SeccompMode::Filter);
        assert_eq!(SeccompMode::parse_str("unknown"), SeccompMode::Disabled);
    }

    #[test]
    fn test_seccomp_mode_case_insensitive() {
        // 大文字小文字を区別しない
        assert_eq!(SeccompMode::parse_str("DISABLED"), SeccompMode::Disabled);
        assert_eq!(SeccompMode::parse_str("Log"), SeccompMode::Log);
        assert_eq!(SeccompMode::parse_str("STRICT"), SeccompMode::Strict);
        assert_eq!(SeccompMode::parse_str("Filter"), SeccompMode::Filter);
    }

    #[test]
    fn test_seccomp_mode_aliases() {
        // エイリアス
        assert_eq!(SeccompMode::parse_str("off"), SeccompMode::Disabled);
        assert_eq!(SeccompMode::parse_str("none"), SeccompMode::Disabled);
        assert_eq!(SeccompMode::parse_str("audit"), SeccompMode::Log);
        assert_eq!(SeccompMode::parse_str("kill"), SeccompMode::Strict);
        assert_eq!(SeccompMode::parse_str("errno"), SeccompMode::Filter);
        assert_eq!(SeccompMode::parse_str("deny"), SeccompMode::Filter);
    }

    // ====================
    // SecurityConfig テスト
    // ====================

    #[test]
    fn test_default_security_config() {
        let config = SecurityConfig::default();
        assert!(!config.enable_io_uring_restrictions);
        assert!(!config.enable_seccomp);
        assert_eq!(config.seccomp_mode, SeccompMode::Disabled);
        assert!(!config.enable_landlock);
    }

    #[test]
    fn test_security_config_landlock_paths() {
        let config = SecurityConfig::default();
        // デフォルトの読み取りパス
        assert!(config.landlock_read_paths.contains(&"/etc".to_string()));
        assert!(config.landlock_read_paths.contains(&"/usr".to_string()));
        assert!(config.landlock_read_paths.contains(&"/lib".to_string()));

        // デフォルトの書き込みパス
        assert!(config
            .landlock_write_paths
            .contains(&"/var/log".to_string()));
        assert!(config.landlock_write_paths.contains(&"/tmp".to_string()));
    }

    // ====================
    // Capability テスト
    // ====================

    #[test]
    fn test_capability_from_str() {
        // 標準的なケイパビリティ名
        assert_eq!(
            Capability::parse_str("CAP_NET_BIND_SERVICE"),
            Some(Capability::CAP_NET_BIND_SERVICE)
        );
        assert_eq!(
            Capability::parse_str("CAP_SETUID"),
            Some(Capability::CAP_SETUID)
        );
        assert_eq!(
            Capability::parse_str("CAP_SETGID"),
            Some(Capability::CAP_SETGID)
        );
        assert_eq!(
            Capability::parse_str("CAP_SYS_ADMIN"),
            Some(Capability::CAP_SYS_ADMIN)
        );
    }

    #[test]
    fn test_capability_from_str_without_prefix() {
        // CAP_プレフィックスなし
        assert_eq!(
            Capability::parse_str("NET_BIND_SERVICE"),
            Some(Capability::CAP_NET_BIND_SERVICE)
        );
        assert_eq!(
            Capability::parse_str("SETUID"),
            Some(Capability::CAP_SETUID)
        );
        assert_eq!(
            Capability::parse_str("SYS_ADMIN"),
            Some(Capability::CAP_SYS_ADMIN)
        );
    }

    #[test]
    fn test_capability_from_str_case_insensitive() {
        // 大文字小文字を区別しない
        assert_eq!(
            Capability::parse_str("cap_net_bind_service"),
            Some(Capability::CAP_NET_BIND_SERVICE)
        );
        assert_eq!(
            Capability::parse_str("Net_Bind_Service"),
            Some(Capability::CAP_NET_BIND_SERVICE)
        );
    }

    #[test]
    fn test_capability_from_str_invalid() {
        // 無効なケイパビリティ
        assert_eq!(Capability::parse_str("INVALID"), None);
        assert_eq!(Capability::parse_str("CAP_INVALID"), None);
        assert_eq!(Capability::parse_str(""), None);
    }

    #[test]
    fn test_capability_recommended_for_server() {
        let recommended = Capability::recommended_for_server();

        // サーバーに必要なケイパビリティが含まれている
        assert!(recommended.contains(&Capability::CAP_NET_BIND_SERVICE));
        assert!(recommended.contains(&Capability::CAP_SETUID));
        assert!(recommended.contains(&Capability::CAP_SETGID));

        // 危険なケイパビリティは含まれていない
        assert!(!recommended.contains(&Capability::CAP_SYS_ADMIN));
        assert!(!recommended.contains(&Capability::CAP_SYS_PTRACE));
    }

    #[test]
    fn test_capability_all() {
        let all = Capability::all();

        // 全てのケイパビリティが含まれている
        assert!(all.len() >= 40); // Linux 5.9時点で41個
        assert!(all.contains(&Capability::CAP_CHOWN));
        assert!(all.contains(&Capability::CAP_SYS_ADMIN));
        assert!(all.contains(&Capability::CAP_NET_BIND_SERVICE));
    }

    // ====================
    // BindMount テスト
    // ====================

    #[test]
    fn test_bind_mount_new() {
        let bind = BindMount::new("/source", "/dest");
        assert_eq!(bind.source, "/source");
        assert_eq!(bind.dest, "/dest");
    }

    #[test]
    fn test_bind_mount_from_string() {
        let bind = BindMount::new(String::from("/usr"), String::from("/usr"));
        assert_eq!(bind.source, "/usr");
        assert_eq!(bind.dest, "/usr");
    }

    // ====================
    // SandboxConfig テスト
    // ====================

    #[test]
    fn test_sandbox_config_default() {
        let config = SandboxConfig::default();
        assert!(!config.enabled);
        assert!(!config.unshare_pid);
        assert!(!config.unshare_mount);
        assert!(!config.unshare_uts);
        assert!(!config.unshare_ipc);
        assert!(!config.unshare_user);
        assert!(!config.unshare_net);
    }

    #[test]
    fn test_recommended_sandbox_config() {
        let config = recommended_sandbox_config();

        // 有効化されている
        assert!(config.enabled);

        // 推奨されるnamespace分離
        assert!(config.unshare_mount);
        assert!(config.unshare_uts);
        assert!(config.unshare_ipc);

        // ネットワークは分離しない（サーバーには必要）
        assert!(!config.unshare_net);

        // User namespaceは無効（複雑なため）
        assert!(!config.unshare_user);

        // PID namespaceは無効
        assert!(!config.unshare_pid);

        // 必要なケイパビリティが保持される
        assert!(config
            .keep_capabilities
            .contains(&"CAP_NET_BIND_SERVICE".to_string()));

        // PR_SET_NO_NEW_PRIVS
        assert!(config.no_new_privs);

        // /proc と /dev のマウント
        assert!(config.mount_proc);
        assert!(config.mount_dev);

        // ホスト名設定
        assert_eq!(config.hostname, Some("veil-sandbox".to_string()));
    }

    #[test]
    fn test_sandbox_config_ro_binds() {
        let config = recommended_sandbox_config();

        // 標準的な読み取り専用バインドマウントが含まれている
        let sources: Vec<&str> = config
            .ro_bind_mounts
            .iter()
            .map(|b| b.source.as_str())
            .collect();

        assert!(sources.contains(&"/usr"));
        assert!(sources.contains(&"/lib"));
        assert!(sources.contains(&"/etc/resolv.conf"));
        assert!(sources.contains(&"/etc/hosts"));
    }

    #[test]
    fn test_sandbox_config_tmpfs() {
        let config = recommended_sandbox_config();

        // tmpfsマウントが含まれている
        assert!(config.tmpfs_mounts.contains(&"/tmp".to_string()));
    }

    // ====================
    // ALLOWED_SYSCALLS テスト
    // ====================

    #[test]
    fn test_allowed_syscalls_contains_io_uring() {
        // io_uring バックエンドでは io_uring 系 syscall が含まれ、epoll 系は含まれない
        // （F-120 Phase 2: 最小権限のためバックエンド別に分割済み）。
        #[cfg(all(target_arch = "x86_64", veil_rt_uring))]
        {
            assert!(ALLOWED_SYSCALLS.contains(&425)); // io_uring_setup
            assert!(ALLOWED_SYSCALLS.contains(&426)); // io_uring_enter
            assert!(ALLOWED_SYSCALLS.contains(&427)); // io_uring_register
            assert!(!ALLOWED_SYSCALLS.contains(&291)); // epoll_create1 は不要
            assert!(!ALLOWED_SYSCALLS.contains(&232)); // epoll_wait は不要
        }
    }

    /// reactor（epoll）バックエンドでは epoll 系 syscall が含まれ、io_uring 系は
    /// 含まれないこと（F-120 Phase 2）。
    #[test]
    #[cfg(all(target_arch = "x86_64", veil_rt_reactor, target_os = "linux"))]
    fn test_allowed_syscalls_reactor_contains_epoll_not_io_uring() {
        assert!(ALLOWED_SYSCALLS.contains(&291)); // epoll_create1
        assert!(ALLOWED_SYSCALLS.contains(&232)); // epoll_wait
        assert!(ALLOWED_SYSCALLS.contains(&233)); // epoll_ctl
        assert!(ALLOWED_SYSCALLS.contains(&281)); // epoll_pwait
        assert!(!ALLOWED_SYSCALLS.contains(&425)); // io_uring_setup
        assert!(!ALLOWED_SYSCALLS.contains(&426)); // io_uring_enter
        assert!(!ALLOWED_SYSCALLS.contains(&427)); // io_uring_register
                                                   // eventfd2 は offload 用に両バックエンド共通で許可される。
        assert!(ALLOWED_SYSCALLS.contains(&290));
    }

    /// B-103: 許可リストは番号の手書きなので、コメントと番号がずれても気づけない
    /// （x86_64 の prctl を 147 = sched_get_priority_min と書いていた）。
    /// 実際に使う syscall を `libc::SYS_*`（アーキごとの正しい番号）で引いて確認する。
    #[test]
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn test_allowed_syscalls_match_libc_numbers() {
        // 権限降格（set*id）は seccomp 適用より前に終わるのでここでは要求しない。
        let required: &[(&str, i64)] = &[
            ("read", libc::SYS_read),
            ("write", libc::SYS_write),
            ("prctl", libc::SYS_prctl),
            ("mremap", libc::SYS_mremap),
            ("uname", libc::SYS_uname),
            ("getrandom", libc::SYS_getrandom),
            ("prlimit64", libc::SYS_prlimit64),
            ("rt_sigreturn", libc::SYS_rt_sigreturn),
            // B-252: 止められた（SIGSTOP・ptrace）clock_nanosleep の再開。EPERM だと std の sleep が panic する
            ("restart_syscall", libc::SYS_restart_syscall),
            ("futex", libc::SYS_futex),
            ("openat2", libc::SYS_openat2),
            // F-304: 静的配信のページキャッシュだけの読み取り（RWF_NOWAIT）・属性（AT_STATX_DONT_SYNC）
            ("preadv2", libc::SYS_preadv2),
            ("statx", libc::SYS_statx),
            // B-621 の 3 回目: 静的配信の fd からリンクを解決する経路（ディレクトリの fd からリンクを確かめて読む）
            ("readlinkat", libc::SYS_readlinkat),
            ("newfstatat", libc::SYS_newfstatat),
            ("fcntl", libc::SYS_fcntl),
            ("eventfd2", libc::SYS_eventfd2),
            // glibc 2.35+ は新しいスレッドごとに rseq を登録し、EPERM だと abort する（B-156。aarch64 に無かった）
            ("rseq", libc::SYS_rseq),
            ("sched_yield", libc::SYS_sched_yield),
            ("getcpu", libc::SYS_getcpu),
            ("mlock2", libc::SYS_mlock2),
            // F-272: 静的配信のディスク監視（専用スレッド）
            ("getdents64", libc::SYS_getdents64),
            ("inotify_init1", libc::SYS_inotify_init1),
            ("inotify_add_watch", libc::SYS_inotify_add_watch),
            ("inotify_rm_watch", libc::SYS_inotify_rm_watch),
            // B-220・B-219: UDS のリスナーの dup・スピルオーバー・ACME の証明書の保存
            ("dup", libc::SYS_dup),
            ("dup3", libc::SYS_dup3),
            ("unlinkat", libc::SYS_unlinkat),
            ("mkdirat", libc::SYS_mkdirat),
            ("renameat", libc::SYS_renameat),
            ("renameat2", libc::SYS_renameat2),
            ("fchmod", libc::SYS_fchmod),
            ("fchmodat", libc::SYS_fchmodat),
            ("landlock_restrict_self", libc::SYS_landlock_restrict_self),
        ];
        for (name, nr) in required {
            assert!(
                ALLOWED_SYSCALLS.contains(nr),
                "{name} ({nr}) が seccomp 許可リストに無い"
            );
        }
        #[cfg(target_arch = "x86_64")]
        for (name, nr) in [
            ("unlink", libc::SYS_unlink),
            ("mkdir", libc::SYS_mkdir),
            ("rename", libc::SYS_rename),
            ("chmod", libc::SYS_chmod),
        ] {
            assert!(
                ALLOWED_SYSCALLS.contains(&nr),
                "{name} ({nr}) が seccomp 許可リストに無い"
            );
        }
    }

    // ALLOWED_SYSCALLS は Linux syscall 番号表のため、参照するテストは Linux 限定
    // （F-120 Phase 4: FreeBSD ビルドでは表自体がコンパイルされない）。
    #[test]
    #[cfg(target_os = "linux")]
    fn test_allowed_syscalls_contains_network() {
        // ネットワークシステムコールが含まれている
        #[cfg(target_arch = "x86_64")]
        {
            assert!(ALLOWED_SYSCALLS.contains(&41)); // socket
            assert!(ALLOWED_SYSCALLS.contains(&42)); // connect
            assert!(ALLOWED_SYSCALLS.contains(&49)); // bind
            assert!(ALLOWED_SYSCALLS.contains(&50)); // listen
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_allowed_syscalls_contains_file_access() {
        // faccessat2 (439) は glibc 2.33+/musl のファイル存在・権限確認で使用される。
        // 未許可だと seccomp が EPERM を返し、静的ファイル配信が 404 になる回帰を防ぐ。
        assert!(
            ALLOWED_SYSCALLS.contains(&439),
            "faccessat2 (439) が許可リストに無いと静的配信が 404 になる"
        );
        // openat2 (437) は F-153 の RESOLVE_BENEATH 封じ込め静的配信で使用される。
        // 未許可だと ENOSYS/EPERM 相当でフォールバックし続け、B-13 と同じ失敗モード
        // （静的配信が全部 404）にはならないが、性能改善が全く効かなくなる回帰を防ぐ。
        assert!(
            ALLOWED_SYSCALLS.contains(&437),
            "openat2 (437) が許可リストに無いと F-153 の RESOLVE_BENEATH 経路が常にフォールバックする"
        );
        // 従来の access/faccessat 系も許可されていること
        #[cfg(target_arch = "x86_64")]
        {
            assert!(ALLOWED_SYSCALLS.contains(&21)); // access
            assert!(ALLOWED_SYSCALLS.contains(&269)); // faccessat
                                                      // open(2): musl の canonicalize/ファイルオープンが openat でなく open を使うため必須。
                                                      // 未許可だと musl ビルドで static 配信が 404 になる回帰を防ぐ。
            assert!(
                ALLOWED_SYSCALLS.contains(&2),
                "open(2) が許可リストに無いと musl の static 配信が 404 になる"
            );
            assert!(ALLOWED_SYSCALLS.contains(&257)); // openat
        }
        #[cfg(target_arch = "aarch64")]
        {
            assert!(ALLOWED_SYSCALLS.contains(&48)); // faccessat
            assert!(ALLOWED_SYSCALLS.contains(&56)); // openat
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_allowed_syscalls_no_dangerous() {
        // 危険なシステムコールは含まれていない
        #[cfg(target_arch = "x86_64")]
        {
            // execve (59) は含まれていない
            assert!(!ALLOWED_SYSCALLS.contains(&59));
            // ptrace (101) は含まれていない
            assert!(!ALLOWED_SYSCALLS.contains(&101));
            // mount (165) は含まれていない
            assert!(!ALLOWED_SYSCALLS.contains(&165));
        }
    }

    // ====================
    // seccomp BPF PROT_EXEC 引数レベル検証（F-25）の実機テスト
    // ====================

    /// 子プロセスで実際に seccomp フィルタを適用し、PROT_EXEC の引数レベル拒否を検証する。
    ///
    /// 終了コードのビットで結果を返す:
    ///   bit0 (1): PROT_READ|PROT_WRITE の mmap が許可される
    ///   bit1 (2): PROT_EXEC 付き mmap が EPERM で拒否される
    ///   bit2 (4): PROT_EXEC 付き mprotect が EPERM で拒否される
    ///   bit3 (8): PROT_READ|PROT_WRITE の mprotect が許可される
    /// 正しい BPF では 15。ジャンプオフセットがずれると 15 にならない
    /// （例: mmap のオフセットが 1 ずれると通常 mmap が拒否され bit0 が落ちる）。
    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn test_seccomp_prot_exec_argument_filter() {
        // フィルタはフォーク前に構築する（子では heap alloc しない）。
        let filter = build_seccomp_filter(SeccompMode::Filter).expect("build filter");
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            // ===== 子プロセス: async-signal-safe な libc 呼び出しのみ =====
            // seccomp 適用前に検証用ページを確保しておく。
            let page = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if page == libc::MAP_FAILED {
                unsafe { libc::_exit(100) };
            }

            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                unsafe { libc::_exit(101) };
            }
            let applied = unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &prog as *const libc::sock_fprog,
                    0,
                    0,
                )
            };
            if applied != 0 {
                // 権限なし等で seccomp を適用できない環境 → スキップ用コード。
                unsafe { libc::_exit(42) };
            }

            let mut bits: i32 = 0;

            // bit0: 通常 mmap が許可される
            let benign = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if benign != libc::MAP_FAILED {
                bits |= 1;
                unsafe { libc::munmap(benign, 4096) };
            }

            // bit1: PROT_EXEC 付き mmap は EPERM で拒否される
            let exec_map = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if exec_map == libc::MAP_FAILED {
                let errno = unsafe { *libc::__errno_location() };
                // musl は匿名 mmap のカーネル EPERM を ENOMEM に変換する (src/mman/mmap.c)。
                let exec_denied =
                    errno == libc::EPERM || (cfg!(target_env = "musl") && errno == libc::ENOMEM);
                if exec_denied {
                    bits |= 2;
                }
            } else {
                unsafe { libc::munmap(exec_map, 4096) };
            }

            // bit2: PROT_EXEC 付き mprotect は EPERM で拒否される
            if unsafe { libc::mprotect(page, 4096, libc::PROT_READ | libc::PROT_EXEC) } != 0
                && unsafe { *libc::__errno_location() } == libc::EPERM
            {
                bits |= 4;
            }

            // bit3: 通常 mprotect は許可される
            if unsafe { libc::mprotect(page, 4096, libc::PROT_READ | libc::PROT_WRITE) } == 0 {
                bits |= 8;
            }

            unsafe { libc::_exit(bits) };
        }

        // ===== 親プロセス =====
        // B-681: 上限つきで待つ
        let status = wait_forked_child(pid);
        assert!(libc::WIFEXITED(status), "child did not exit normally");
        let code = libc::WEXITSTATUS(status);

        if code == 42 {
            eprintln!("seccomp could not be applied (no privileges?); skipping");
            return;
        }

        assert_eq!(
            code, 15,
            "seccomp PROT_EXEC filter incorrect (expected 15: \
             RW-mmap allowed / EXEC-mmap denied / EXEC-mprotect denied / RW-mprotect allowed), \
             got {code}"
        );
    }

    /// F-278: 引数を検査する syscall はどれも許可リストにある（無ければ検査は使われず丸ごと拒否になる）。
    /// 権限降格の syscall は seccomp の前に終わるので許可リストに無い。
    #[test]
    #[cfg(target_os = "linux")]
    fn test_seccomp_arg_checks_are_in_allow_list() {
        for (nr, check) in seccomp_arg_checks() {
            assert!(
                ALLOWED_SYSCALLS.contains(&(nr as i64)),
                "syscall {nr} has an argument check ({check:?}) but is not allowed"
            );
        }
        for nr in [
            libc::SYS_setgroups,
            libc::SYS_setresuid,
            libc::SYS_setresgid,
            libc::SYS_unshare,
            libc::SYS_setns,
        ] {
            assert!(
                !ALLOWED_SYSCALLS.contains(&nr),
                "syscall {nr} must not be allowed"
            );
        }
        #[cfg(target_arch = "x86_64")]
        for nr in [libc::SYS_setuid, libc::SYS_setgid] {
            assert!(
                !ALLOWED_SYSCALLS.contains(&nr),
                "syscall {nr} must not be allowed"
            );
        }
    }

    /// F-278: 引数の検査を子プロセスで実際に確かめる。終了コードのビット:
    ///   1: socket(AF_INET) は通る / 2: socket(AF_PACKET) は EPERM / 4: ioctl(FIONBIO) は通る /
    ///   8: 一覧に無い ioctl は EPERM / 16: prctl(PR_SET_NAME) は通る / 32: prctl(PR_SET_DUMPABLE) は EPERM /
    ///   64: clone(CLONE_NEWUSER) は EPERM / 128: clone3 は ENOSYS で pthread_create は通る（clone へ戻る）
    /// tgkill はフィルタを作ったプロセス（親）宛てだけ通るので、子からは親宛てが通り自分宛てが EPERM になる。
    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn test_seccomp_argument_filters() {
        extern "C" fn noop(p: *mut libc::c_void) -> *mut libc::c_void {
            p
        }
        fn errno() -> i32 {
            unsafe { *libc::__errno_location() }
        }
        fn probe_args() -> i32 {
            let mut bits = 0;
            let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            if fd >= 0 {
                bits |= 1;
            }
            if unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_RAW, 0) } < 0
                && errno() == libc::EPERM
            {
                bits |= 2;
            }
            let mut on: libc::c_int = 1;
            if unsafe { libc::ioctl(fd, libc::FIONBIO, &mut on) } == 0 {
                bits |= 4;
            }
            let mut buf = [0u8; 64];
            // ioctl の要求の型は glibc が c_ulong・musl が c_int（定数は両方 c_ulong）
            if unsafe { libc::ioctl(fd, libc::SIOCGIFCONF as _, buf.as_mut_ptr()) } < 0
                && errno() == libc::EPERM
            {
                bits |= 8;
            }
            if unsafe { libc::prctl(libc::PR_SET_NAME, c"probe".as_ptr(), 0, 0, 0) } == 0 {
                bits |= 16;
            }
            if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) } < 0
                && errno() == libc::EPERM
            {
                bits |= 32;
            }
            let flags = (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_ulong;
            let r = unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) };
            if r == 0 {
                unsafe { libc::_exit(0) };
            }
            if r < 0 && errno() == libc::EPERM {
                bits |= 64;
            }
            let r3 = unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0usize) };
            let clone3_enosys = r3 < 0 && errno() == libc::ENOSYS;
            let mut th = std::mem::MaybeUninit::<libc::pthread_t>::uninit();
            let created = unsafe {
                libc::pthread_create(
                    th.as_mut_ptr(),
                    std::ptr::null(),
                    noop,
                    std::ptr::null_mut(),
                )
            };
            if clone3_enosys && created == 0 {
                unsafe { libc::pthread_join(th.assume_init(), std::ptr::null_mut()) };
                bits |= 128;
            }
            bits
        }
        fn probe_tgkill() -> i32 {
            let mut bits = 0;
            let parent = unsafe { libc::getppid() };
            if unsafe { libc::syscall(libc::SYS_tgkill, parent, parent, 0) } == 0 {
                bits |= 1;
            }
            let me = unsafe { libc::getpid() };
            if unsafe { libc::syscall(libc::SYS_tgkill, me, me, 0) } < 0 && errno() == libc::EPERM {
                bits |= 2;
            }
            bits
        }

        // フィルタはフォーク前に構築する（子では heap alloc しない）。tgkill の許可先はこのプロセス
        let filter = build_seccomp_filter(SeccompMode::Filter).expect("build filter");
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };
        let run = |probe: fn() -> i32| -> i32 {
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                    unsafe { libc::_exit(250) };
                }
                let applied = unsafe {
                    libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &prog as *const libc::sock_fprog,
                        0,
                        0,
                    )
                };
                if applied != 0 {
                    unsafe { libc::_exit(250) };
                }
                unsafe { libc::_exit(probe()) };
            }
            // B-681: 上限つきで待つ
            let status = wait_forked_child(pid);
            assert!(libc::WIFEXITED(status), "child died: {status:#x}");
            libc::WEXITSTATUS(status)
        };

        let code = run(probe_args);
        if code == 250 {
            eprintln!("seccomp could not be applied; skipping");
            return;
        }
        assert_eq!(code, 255, "argument filters (bits {code:#010b})");
        let code = run(probe_tgkill);
        assert_eq!(code, 3, "tgkill filter (bits {code:#04b})");
    }

    /// F-283: 組み上げたフィルタをテスト内の小さな BPF インタプリタで実行し、判定を固定する
    /// （許可リストや引数の検査を変えたときに、arch・x32・PROT_EXEC などの拒否が崩れないように）。
    #[cfg(target_os = "linux")]
    fn run_seccomp_bpf(filter: &[libc::sock_filter], nr: u32, arch: u32, args: [u64; 6]) -> u32 {
        // struct seccomp_data { int nr; u32 arch; u64 ip; u64 args[6]; }（リトルエンディアン）
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&arch.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_le_bytes());
        }
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let ins = filter[pc];
            match ins.code {
                0x20 => {
                    // BPF_LD | BPF_W | BPF_ABS
                    let k = ins.k as usize;
                    acc = u32::from_le_bytes(data[k..k + 4].try_into().unwrap());
                    pc += 1;
                }
                0x15 | 0x45 => {
                    // BPF_JMP | BPF_JEQ | BPF_K / BPF_JMP | BPF_JSET | BPF_K
                    let hit = if ins.code == 0x15 {
                        acc == ins.k
                    } else {
                        acc & ins.k != 0
                    };
                    pc += 1 + if hit { ins.jt } else { ins.jf } as usize;
                }
                0x06 => return ins.k,
                code => panic!("unexpected BPF instruction {code:#x} at {pc}"),
            }
        }
    }

    #[test]
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn test_seccomp_filter_decisions() {
        #[cfg(target_arch = "x86_64")]
        const ARCH: u32 = 0xc000003e;
        #[cfg(target_arch = "aarch64")]
        const ARCH: u32 = 0xc00000b7;
        const ALLOW: u32 = 0x7fff0000;
        const EPERM: u32 = 0x00050000 | libc::EPERM as u32;
        let filter = build_seccomp_filter(SeccompMode::Filter).expect("build filter");
        let run = |nr: i64, args: [u64; 6]| run_seccomp_bpf(&filter, nr as u32, ARCH, args);
        let prot_rw = (libc::PROT_READ | libc::PROT_WRITE) as u64;
        let prot_x = (libc::PROT_READ | libc::PROT_EXEC) as u64;

        // 別の arch（x86_64 なら i386 の番号体系）は全部拒否
        assert_eq!(
            run_seccomp_bpf(&filter, libc::SYS_read as u32, 0x40000003, [0; 6]),
            EPERM
        );
        // x32 の番号（bit 30）は許可リストの番号と一致しないので拒否
        assert_eq!(run(libc::SYS_read | 0x4000_0000, [0; 6]), EPERM);
        assert_eq!(run(libc::SYS_read, [0; 6]), ALLOW);
        // PROT_EXEC
        assert_eq!(run(libc::SYS_mmap, [0, 4096, prot_rw, 0, 0, 0]), ALLOW);
        assert_eq!(run(libc::SYS_mmap, [0, 4096, prot_x, 0, 0, 0]), EPERM);
        assert_eq!(run(libc::SYS_mprotect, [0, 4096, prot_rw, 0, 0, 0]), ALLOW);
        assert_eq!(run(libc::SYS_mprotect, [0, 4096, prot_x, 0, 0, 0]), EPERM);
        // pkey_mprotect は許可していない（PROT_EXEC の検査を迂回させない）
        assert_eq!(
            run(libc::SYS_pkey_mprotect, [0, 4096, prot_rw, 0, 0, 0]),
            EPERM
        );
        // 引数の上位 32bit は見ない（下位 32bit の値で判定する）
        assert_eq!(
            run(libc::SYS_socket, [libc::AF_INET as u64, 1, 0, 0, 0, 0]),
            ALLOW
        );
        assert_eq!(
            run(libc::SYS_socket, [libc::AF_PACKET as u64, 3, 0, 0, 0, 0]),
            EPERM
        );
        assert_eq!(
            run(
                libc::SYS_clone,
                [(libc::CLONE_VM | libc::CLONE_THREAD) as u64, 0, 0, 0, 0, 0]
            ),
            ALLOW
        );
        assert_eq!(
            run(libc::SYS_clone, [libc::CLONE_NEWNET as u64, 0, 0, 0, 0, 0]),
            EPERM
        );
        assert_eq!(
            run(libc::SYS_clone3, [0; 6]),
            0x00050000 | libc::ENOSYS as u32
        );
        assert_eq!(run(libc::SYS_setresuid, [0; 6]), EPERM);

        // 引数の検査の無い許可済みの syscall はどれも ALLOW（ジャンプ先のずれの検出）
        let checked: Vec<u32> = seccomp_arg_checks().iter().map(|(n, _)| *n).collect();
        for &nr in ALLOWED_SYSCALLS {
            if !checked.contains(&(nr as u32)) {
                assert_eq!(run(nr, [0; 6]), ALLOW, "syscall {nr} must be allowed");
            }
        }

        // strict・log でも拒否の動作だけが変わる
        let strict = build_seccomp_filter(SeccompMode::Strict).expect("build filter");
        assert_eq!(
            run_seccomp_bpf(
                &strict,
                libc::SYS_socket as u32,
                ARCH,
                [libc::AF_PACKET as u64, 0, 0, 0, 0, 0]
            ),
            0x80000000
        );
        let log = build_seccomp_filter(SeccompMode::Log).expect("build filter");
        assert_eq!(
            run_seccomp_bpf(&log, libc::SYS_setresuid as u32, ARCH, [0; 6]),
            0x7ffc0000
        );
    }

    /// F-278: 許可リストが長くなってもフィルタは壊れない（ジャンプはブロック内だけ）。全モードで組めて、
    /// 引数の検査の無い syscall のブロックは 1 命令。
    #[test]
    #[cfg(target_os = "linux")]
    fn test_seccomp_filter_layout() {
        for mode in [SeccompMode::Log, SeccompMode::Filter, SeccompMode::Strict] {
            let filter = build_seccomp_filter(mode).expect("build filter");
            let checks = seccomp_arg_checks();
            let extra: usize = checks
                .iter()
                .map(|(_, c)| seccomp_block(Some(c), 0, 0).len() - 1)
                .sum();
            // arch の検査 3 + nr のロード 1 + syscall ごとに JEQ と RET + 検査の追加分 + 末尾の DENY
            assert_eq!(filter.len(), 4 + 2 * ALLOWED_SYSCALLS.len() + extra + 1);
        }
    }

    /// F-54: 許可リスト**外**のシステムコールが seccomp で実際に拒否される（意図的発火）ことを
    /// 子プロセスで実機検証する。
    ///
    /// PROT_EXEC 引数フィルタ（`test_seccomp_prot_exec_argument_filter`）が「許可 syscall の
    /// 引数レベル拒否」を見るのに対し、本テストは「そもそも許可リストに無い syscall」が
    /// Filter モードで `EPERM`（`SECCOMP_RET_ERRNO`）、Strict モードで `SIGSYS` 即死
    /// （`SECCOMP_RET_KILL_PROCESS`）になることを検証する。
    ///
    /// ptrace(2)=101 は allowlist に含まれない（`test_allowed_syscalls_no_dangerous` 参照）ため、
    /// 無害な禁止 syscall プローブに使う。
    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn test_seccomp_denies_disallowed_syscall() {
        const PTRACE_TRACEME: libc::c_long = 0;

        // 子で seccomp を適用し、禁止 syscall ptrace(TRACEME) を呼ぶ。
        // 戻り値は wait status（生）。適用不可環境は _exit(42) で通知する。
        // async-signal-safe: フォーク後は libc 直呼びのみ。
        fn fork_apply_call(filter: &[libc::sock_filter]) -> libc::c_int {
            let prog = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr() as *mut libc::sock_filter,
            };
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                    unsafe { libc::_exit(42) };
                }
                let applied = unsafe {
                    libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &prog as *const libc::sock_fprog,
                        0,
                        0,
                    )
                };
                if applied != 0 {
                    unsafe { libc::_exit(42) };
                }
                // 禁止 syscall。Filter では EPERM 返却、Strict では SIGSYS 即死。
                let ret = unsafe { libc::syscall(libc::SYS_ptrace, PTRACE_TRACEME, 0, 0, 0) };
                let errno = unsafe { *libc::__errno_location() };
                if ret == -1 && errno == libc::EPERM {
                    unsafe { libc::_exit(1) }; // Filter: 期待どおり拒否
                }
                unsafe { libc::_exit(2) }; // 拒否されなかった（想定外）
            }
            // B-681: 上限つきで待つ
            wait_forked_child(pid)
        }

        // ---- Filter モード: EPERM で拒否 ----
        let filter = build_seccomp_filter(SeccompMode::Filter).expect("build filter");
        let status = fork_apply_call(&filter);
        assert!(
            libc::WIFEXITED(status),
            "Filter child did not exit normally"
        );
        match libc::WEXITSTATUS(status) {
            42 => {
                eprintln!("seccomp could not be applied (no privileges?); skipping");
                return;
            }
            1 => { /* 期待どおり EPERM で拒否 */ }
            other => panic!(
                "Filter mode: disallowed ptrace(101) was not denied with EPERM (child code {other})"
            ),
        }

        // ---- Strict モード: SIGSYS 即死 ----
        let strict = build_seccomp_filter(SeccompMode::Strict).expect("build strict filter");
        let status = fork_apply_call(&strict);
        if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 42 {
            eprintln!("seccomp strict could not be applied; skipping strict assertion");
            return;
        }
        assert!(
            libc::WIFSIGNALED(status),
            "Strict mode: disallowed syscall must kill the process (SECCOMP_RET_KILL_PROCESS)"
        );
        assert_eq!(
            libc::WTERMSIG(status),
            libc::SIGSYS,
            "Strict mode: process must be killed by SIGSYS on a disallowed syscall"
        );
    }

    /// B-254: Strict の違反はプロセスごと落とす。違反したのが主スレッド以外でも、
    /// 違反したスレッドだけが消えて残りが動き続けてはいけない（SECCOMP_RET_KILL_THREAD との区別）。
    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn test_seccomp_strict_kills_whole_process_from_other_thread() {
        const PTRACE_TRACEME: libc::c_long = 0;

        extern "C" fn violate(_: *mut libc::c_void) -> *mut libc::c_void {
            unsafe { libc::syscall(libc::SYS_ptrace, PTRACE_TRACEME, 0, 0, 0) };
            std::ptr::null_mut()
        }

        let filter = build_seccomp_filter(SeccompMode::Strict).expect("build strict filter");
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                unsafe { libc::_exit(42) };
            }
            let applied = unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &prog as *const libc::sock_fprog,
                    0,
                    0,
                )
            };
            if applied != 0 {
                unsafe { libc::_exit(42) };
            }
            // 子スレッドで禁止 syscall を呼ぶ。KILL_THREAD なら join が返り、主スレッドが _exit(3) する
            // pthread_t は glibc では整数、musl ではポインタなので 0 で初期化しない
            let mut th = std::mem::MaybeUninit::<libc::pthread_t>::uninit();
            let rc = unsafe {
                libc::pthread_create(
                    th.as_mut_ptr(),
                    std::ptr::null(),
                    violate,
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                unsafe { libc::_exit(43) };
            }
            // SAFETY: pthread_create が成功したので th は初期化済み
            unsafe { libc::pthread_join(th.assume_init(), std::ptr::null_mut()) };
            unsafe { libc::_exit(3) };
        }
        // B-681: 上限つきで待つ
        let status = wait_forked_child(pid);
        if libc::WIFEXITED(status) && matches!(libc::WEXITSTATUS(status), 42 | 43) {
            eprintln!("seccomp strict or thread creation unavailable; skipping");
            return;
        }
        assert!(
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
            "Strict mode: a violation in another thread must kill the whole process (status {status:#x})"
        );
    }

    // ====================
    // macOS sandbox_init プロファイル生成テスト（F-125）
    // ====================
    // ビルド確認のみ（macOS 実機での sandbox_init 適用検証は不可のため、生成される
    // SBPL 文字列の構造がプロファイル記法として妥当かを純関数レベルで確認する）。
    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_sandbox_build_profile_contains_deny_default_and_paths() {
        use super::macos_sandbox::{build_profile, SandboxPaths};
        use std::path::PathBuf;

        let paths = SandboxPaths {
            static_roots: vec![PathBuf::from("/srv/www")],
            read_only: vec![PathBuf::from("/etc/veil/tls/cert.pem")],
            read_write: vec![
                PathBuf::from("/var/log/veil"),
                PathBuf::from("/var/cache/veil"),
            ],
        };
        let profile = build_profile(&paths);

        assert!(profile.starts_with("(version 1)"));
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(allow network*)"));
        // F-282 SB-12: 読み取りは無条件ではなく subpath に限る。fork・exec は許さない
        assert!(!profile.contains("(allow file-read*)"));
        assert!(!profile.contains("process-fork"));
        assert!(!profile.contains("process-exec"));
        assert!(profile.contains("(subpath \"/srv/www\")"));
        // ファイルは親ディレクトリごと（シークレットのシンボリックリンクの付け替えに追従する）
        assert!(profile.contains("(subpath \"/etc/veil/tls\")"));
        assert!(profile.contains("(subpath \"/usr/lib\")"));
        assert!(profile.contains("(subpath \"/var/log/veil\")"));
        assert!(profile.contains("(subpath \"/var/cache/veil\")"));
        assert!(profile.contains("(allow file-read* file-write*"));
        // ルートは足さない
        let root_only = SandboxPaths {
            read_only: vec![PathBuf::from("/cert.pem")],
            static_roots: vec![PathBuf::from("/")],
            ..Default::default()
        };
        let profile = build_profile(&root_only);
        assert!(!profile.contains("(subpath \"/\")"));
        assert!(profile.contains("(subpath \"/cert.pem\")"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_sandbox_build_profile_empty_read_write_is_valid() {
        use super::macos_sandbox::{build_profile, SandboxPaths};

        let profile = build_profile(&SandboxPaths::default());
        assert!(profile.contains("(deny default)"));
        assert!(!profile.contains("file-write*"));
    }

    // F-282 SB-12: 生成したプロファイルを子プロセスで実際に適用し、許したパスは読めて、許していない
    // パスは読めず、子プロセスを起動できないことを確かめる（適用は不可逆なので子の中で行う）。
    #[test]
    #[cfg(target_os = "macos")]
    #[allow(clippy::disallowed_methods)] // 理由: 試験
    fn test_macos_sandbox_profile_enforced_in_child() {
        use super::macos_sandbox::{apply, build_profile, SandboxPaths};
        use std::path::PathBuf;

        const CHILD_ENV: &str = "VEIL_SB12_SANDBOX_CHILD";
        if let Some(dir) = std::env::var_os(CHILD_ENV) {
            let dir = PathBuf::from(dir);
            let allowed = dir.join("allowed");
            let denied = dir.join("denied");
            let profile = build_profile(&SandboxPaths {
                read_only: vec![allowed.join("cert.pem")],
                read_write: vec![dir.join("logs")],
                ..Default::default()
            });
            apply(&profile).expect("sandbox_init");
            assert_eq!(
                std::fs::read_to_string(allowed.join("cert.pem")).unwrap(),
                "ok"
            );
            assert!(std::fs::read_to_string(denied.join("secret")).is_err());
            std::fs::write(dir.join("logs").join("out.log"), "x").unwrap();
            assert!(std::fs::write(denied.join("x"), "x").is_err());
            // 共有ライブラリ・名前解決のシステムパスは読める
            assert!(
                std::fs::metadata("/usr/lib/libSystem.B.dylib").is_ok()
                    || std::fs::read_dir("/usr/lib").is_ok()
            );
            assert!(std::fs::read_to_string("/etc/hosts").is_ok());
            assert!(std::process::Command::new("/usr/bin/true")
                .status()
                .is_err());
            std::process::exit(0);
        }

        let dir = tempfile::tempdir().unwrap();
        for sub in ["allowed", "denied", "logs"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join("allowed").join("cert.pem"), "ok").unwrap();
        std::fs::write(dir.path().join("denied").join("secret"), "no").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "security::tests::test_macos_sandbox_profile_enforced_in_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Landlock の子プロセスの試験（B-230・B-514・F-345）の共通。Landlock はスレッドに掛かったら外せないので、試験は自分を
/// 子プロセスとして起動して、子の中で確かめる。
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod landlock_child {
    use std::io::{Read, Seek};
    use std::time::{Duration, Instant};

    /// 子が Landlock を掛けられなかったときの終了コード。既定は飛ばす（0。親が「飛ばした」と出す）。
    /// `VEIL_E2E_REQUIRE_LANDLOCK=1` なら失敗にする（Landlock の無い試験機が、何も確かめずに合格と報告しない）
    pub(super) fn unavailable(e: &std::io::Error) -> i32 {
        eprintln!("landlock unavailable: {e}");
        if std::env::var("VEIL_E2E_REQUIRE_LANDLOCK").as_deref() == Ok("1") {
            eprintln!("FAILED: VEIL_E2E_REQUIRE_LANDLOCK=1 but Landlock is not available");
            1
        } else {
            0
        }
    }

    /// 試験の作業ディレクトリを、失敗（panic）しても消す
    pub(crate) struct RemoveOnDrop(pub(crate) std::path::PathBuf);

    impl Drop for RemoveOnDrop {
        // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 自分を子プロセスとして起動し、`test` だけを走らせる（`env` を渡す）。`timeout` を過ぎたら子を止めて失敗にする
    /// （止まった子を待ち続けない）。子が成功しなければ panic し、Landlock が無くて飛ばしたときはそう出す。
    // 理由: 試験。子の終わりを短い間隔で見る
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn run(test: &str, env: (&str, &std::path::Path), timeout: Duration) {
        let mut out = tempfile::tempfile().unwrap();
        let mut err = tempfile::tempfile().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(env.0, env.1)
            .stdout(out.try_clone().unwrap())
            .stderr(err.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let read = |f: &mut std::fs::File| {
            let mut s = String::new();
            f.rewind().unwrap();
            f.read_to_string(&mut s).unwrap();
            s
        };
        let (stdout, stderr) = (read(&mut out), read(&mut err));
        match status {
            None => panic!(
                "the child did not finish within {} s\n{stdout}\n{stderr}",
                timeout.as_secs()
            ),
            Some(s) if !s.success() => panic!("child failed ({s}): {stdout}\n{stderr}"),
            Some(_) => {}
        }
        // Landlock の無い環境で黙って通らないよう、飛ばしたことを出す
        if stderr.contains("landlock unavailable") {
            eprintln!("skipped: {stderr}");
        }
    }
}

// B-230: Landlock の handled に MAKE_SYM・MAKE_FIFO 等が入り、書き込みを許したディレクトリの外ではシンボリックリンク・
// UDS を作れず、中でも FIFO・シンボリックリンクは作れない（UDS は作れる）。Landlock はプロセス（スレッド）に
// 掛かったら外せないので、試験は自分を子プロセスとして起動して子の中で確かめる。
#[cfg(all(test, target_os = "linux"))]
mod landlock_b230_tests {
    use super::*;

    const CHILD_ENV: &str = "VEIL_LANDLOCK_B230_CHILD";

    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn child() -> i32 {
        let base = std::env::var(CHILD_ENV).unwrap();
        let allowed = format!("{base}/allowed");
        let other = format!("{base}/other");
        let config = SecurityConfig {
            landlock_read_paths: vec![other.clone()],
            landlock_write_paths: vec![allowed.clone()],
            ..SecurityConfig::default()
        };
        if let Err(e) = apply_landlock(&config) {
            return super::landlock_child::unavailable(&e);
        }
        let denied =
            |r: io::Result<()>| matches!(r, Err(ref e) if e.raw_os_error() == Some(libc::EACCES));
        let mkfifo = |p: &str| -> io::Result<()> {
            let c = std::ffi::CString::new(p).unwrap();
            if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        let bind = |p: &str| std::os::unix::net::UnixListener::bind(p).map(|_| ());
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        check(
            denied(std::os::unix::fs::symlink("/", format!("{other}/l"))),
            "symlink outside",
        );
        check(denied(bind(&format!("{other}/s"))), "bind outside");
        check(
            denied(std::os::unix::fs::symlink("/", format!("{allowed}/l"))),
            "symlink inside",
        );
        check(denied(mkfifo(&format!("{allowed}/f"))), "fifo inside");
        check(bind(&format!("{allowed}/s")).is_ok(), "bind inside");
        check(
            std::fs::write(format!("{allowed}/r"), b"x").is_ok(),
            "regular file inside",
        );
        fails
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn landlock_restricts_special_files() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        let base = std::env::temp_dir().join(format!("veil-b230-{}", std::process::id()));
        std::fs::create_dir_all(base.join("allowed")).unwrap();
        std::fs::create_dir_all(base.join("other")).unwrap();
        let _cleanup = super::landlock_child::RemoveOnDrop(base.clone());
        super::landlock_child::run(
            "security::landlock_b230_tests::landlock_restricts_special_files",
            (CHILD_ENV, &base),
            std::time::Duration::from_secs(120),
        );
    }
}

// B-514・B-949: offload の 2 つのプール（ファイルの操作・相手の応答を待つ仕事）は、Landlock より前に（Landlock の外のスレッドに）作られていても、ruleset が
// できた後のジョブを Landlock の中で実行する。Landlock は外せないので、子プロセスの中で確かめる。
#[cfg(all(test, target_os = "linux"))]
mod landlock_b514_tests {
    use super::*;

    const CHILD_ENV: &str = "VEIL_LANDLOCK_B514_CHILD";

    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn child() -> i32 {
        let base = std::env::var(CHILD_ENV).unwrap();
        let allowed = format!("{base}/allowed/f");
        let other = format!("{base}/other/f");
        // プールのスレッドでファイルを読む（少し眠って、続けて積んだジョブがプールの全スレッドへ散るようにする）
        let read_on_pool = |network: bool, path: &str| -> io::Result<()> {
            let path = path.to_string();
            let read = move || {
                std::thread::sleep(std::time::Duration::from_millis(2));
                std::fs::read(&path).map(|_| ())
            };
            if network {
                crate::runtime::offload::run_on_network_pool(read)
            } else {
                crate::runtime::offload::run_on_fs_pool(read)
            }
            .expect("the pool job must send its result")
        };
        let pools = [("fs", false), ("network", true)];
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };

        // サンドボックスより前にプールを作る（Landlock の外のスレッドが先に offload を使った場合と同じ）。
        // ruleset ができる前は、プールのスレッドはどこでも読める
        crate::runtime::offload::warmup();
        for (pool, network) in pools {
            for path in [&allowed, &other] {
                check(
                    read_on_pool(network, path).is_ok(),
                    &format!("{pool} pool: {path} before the sandbox"),
                );
            }
        }

        let config = SecurityConfig {
            landlock_read_paths: vec![format!("{base}/allowed")],
            landlock_write_paths: Vec::new(),
            ..SecurityConfig::default()
        };
        if let Err(e) = apply_landlock(&config) {
            return super::landlock_child::unavailable(&e);
        }
        // ruleset ができた後は、どのスレッドが拾ったジョブも Landlock の中（スレッドは最大 8 本）
        for (pool, network) in pools {
            for i in 0..64 {
                let r = read_on_pool(network, &other);
                check(
                    matches!(r, Err(ref e) if e.raw_os_error() == Some(libc::EACCES)),
                    &format!("{pool} pool: job {i} read a file outside the allowed paths: {r:?}"),
                );
                check(
                    read_on_pool(network, &allowed).is_ok(),
                    &format!("{pool} pool: job {i} allowed"),
                );
            }
        }
        fails
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn fs_offload_pool_created_before_the_sandbox_is_restricted() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        let base = std::env::temp_dir().join(format!("veil-b514-{}", std::process::id()));
        for d in ["allowed", "other"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
            // 理由: 試験
            #[allow(clippy::disallowed_methods)]
            std::fs::write(base.join(d).join("f"), b"x").unwrap();
        }
        let _cleanup = super::landlock_child::RemoveOnDrop(base.clone());
        super::landlock_child::run(
            "security::landlock_b514_tests::fs_offload_pool_created_before_the_sandbox_is_restricted",
            (CHILD_ENV, &base),
            std::time::Duration::from_secs(120),
        );
    }
}

// F-345: ファイルを何も許さない ruleset（`landlock_deny_files_current_thread`）。掛けたスレッドは全体の許可の下も含めて
// どのファイルも開けず・作れず、掛けていない手伝いのスレッドは今までどおり読める。ネットワークは使える。掛けたスレッドが
// offload のプールを最初に使っても、プールのジョブは全体の ruleset の中で動く（ファイルを何も使えないプールにならない）。
// 相手の応答を待つ仕事のプールも同じで、許可の中の名前解決のファイルを開ける（B-949）
#[cfg(all(test, target_os = "linux"))]
mod landlock_f345_tests {
    use super::*;
    use std::sync::mpsc;

    const CHILD_ENV: &str = "VEIL_LANDLOCK_F345_CHILD";

    type Ask = mpsc::Sender<(String, mpsc::Sender<bool>)>;

    fn denied<T>(r: io::Result<T>) -> bool {
        matches!(r, Err(ref e) if e.raw_os_error() == Some(libc::EACCES))
    }

    /// 名前解決（`getaddrinfo`）が読むファイル。`child` が読み取りの許可に足す（試験機に無い物は確かめない）
    const RESOLVER_FILES: [&str; 3] = ["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"];

    /// ファイルを開けなくしたスレッドの中の確かめ（結果は（何を, 通ったか））
    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn checks_without_files(base: &str, helper: &Ask) -> Vec<(String, bool)> {
        let ask = |p: String| {
            let (tx, rx) = mpsc::channel();
            helper.send((p, tx)).unwrap();
            rx.recv().unwrap()
        };
        let allowed = format!("{base}/allowed/f");
        let pool_allowed = allowed.clone();
        let pool_outside = format!("{base}/outside/f");
        let (net_allowed, net_outside) = (pool_allowed.clone(), pool_outside.clone());
        vec![
            (
                "the network pool reads the read path".into(),
                crate::runtime::offload::run_on_network_pool(move || {
                    std::fs::read(&net_allowed).is_ok()
                })
                .unwrap_or(false),
            ),
            (
                "the network pool does not read outside".into(),
                crate::runtime::offload::run_on_network_pool(move || {
                    denied(std::fs::read(&net_outside))
                })
                .unwrap_or(false),
            ),
            (
                "the network pool reads the name resolution files".into(),
                crate::runtime::offload::run_on_network_pool(|| {
                    RESOLVER_FILES.iter().all(|f| !denied(std::fs::read(f)))
                })
                .unwrap_or(false),
            ),
            (
                "read under the read path".into(),
                denied(std::fs::read(&allowed)),
            ),
            (
                "read outside".into(),
                denied(std::fs::read(format!("{base}/outside/f"))),
            ),
            (
                "list a directory under the read path".into(),
                denied(std::fs::read_dir(format!("{base}/allowed"))),
            ),
            (
                "create under the write path".into(),
                denied(std::fs::write(format!("{base}/writable/new"), b"x")),
            ),
            (
                "the helper reads outside".into(),
                ask(format!("{base}/outside/f")),
            ),
            (
                "TCP still works".into(),
                std::net::TcpListener::bind("127.0.0.1:0").is_ok(),
            ),
            (
                "the pool reads the read path".into(),
                crate::runtime::offload::run_on_fs_pool(move || {
                    std::fs::read(&pool_allowed).is_ok()
                })
                .unwrap_or(false),
            ),
            (
                "the pool does not read outside".into(),
                crate::runtime::offload::run_on_fs_pool(move || {
                    denied(std::fs::read(&pool_outside))
                })
                .unwrap_or(false),
            ),
        ]
    }

    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn child() -> i32 {
        let base = std::env::var(CHILD_ENV).unwrap();
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };

        // 起動の順と同じく、サンドボックスの前に手伝い（外のまま）と、後で狭めるスレッドを作る
        let (helper_tx, helper_rx) = mpsc::channel::<(String, mpsc::Sender<bool>)>();
        let helper = std::thread::spawn(move || {
            for (p, reply) in helper_rx {
                let _ = reply.send(std::fs::read(&p).is_ok());
            }
        });
        let (go_tx, go_rx) = mpsc::channel::<bool>();
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        // 送り手はスレッドへ移すだけ（main が持つと、スレッドが panic したときに受け取りが終わらない）
        let (res_tx, res_rx) = mpsc::channel::<Vec<(String, bool)>>();
        let wait = std::time::Duration::from_secs(60);
        let early = {
            let (base, helper_tx) = (base.clone(), helper_tx.clone());
            std::thread::spawn(move || {
                // ruleset ができるまでは何もしない（外のまま読める）
                landlock_deny_files_current_thread("test");
                let mut r = vec![(
                    "read outside before the sandbox".to_string(),
                    std::fs::read(format!("{base}/outside/f")).is_ok(),
                )];
                // サンドボックスの前の確かめを終えてから main が ruleset を作る（先に作られると、上の呼び出しが
                // ここで掛けてしまう）
                ready_tx.send(()).unwrap();
                if go_rx.recv().unwrap() {
                    landlock_deny_files_current_thread("test");
                    // 2 回目は何もしない
                    landlock_deny_files_current_thread("test");
                    r.extend(checks_without_files(&base, &helper_tx));
                }
                res_tx.send(r).unwrap();
            })
        };

        if ready_rx.recv_timeout(wait).is_err() {
            eprintln!("FAILED: the thread started before the sandbox did not get ready");
            return 1;
        }
        let config = SecurityConfig {
            landlock_read_paths: std::iter::once(format!("{base}/allowed"))
                .chain(RESOLVER_FILES.map(String::from))
                .collect(),
            landlock_write_paths: vec![format!("{base}/writable")],
            ..SecurityConfig::default()
        };
        if let Err(e) = apply_landlock(&config) {
            let _ = go_tx.send(false);
            let _ = res_rx.recv_timeout(wait);
            return super::landlock_child::unavailable(&e);
        }
        let _ = go_tx.send(true);
        match res_rx.recv_timeout(wait) {
            Ok(results) => {
                for (what, ok) in results {
                    check(ok, &format!("thread started before the sandbox: {what}"));
                }
            }
            Err(_) => check(
                false,
                "the thread started before the sandbox did not report",
            ),
        }
        // サンドボックスの後に作るスレッド（ACME の発行）: 全体の ruleset を継いだ上で、何も開けなくする
        let late = {
            let (base, helper_tx) = (base.clone(), helper_tx.clone());
            std::thread::spawn(move || {
                let inherited = std::fs::read(format!("{base}/allowed/f")).is_ok()
                    && denied(std::fs::read(format!("{base}/outside/f")));
                landlock_deny_files_current_thread("test");
                let mut r = vec![("inherits the sandbox".to_string(), inherited)];
                r.extend(checks_without_files(&base, &helper_tx));
                r
            })
        };
        for (what, ok) in late.join().unwrap() {
            check(ok, &format!("thread started after the sandbox: {what}"));
        }
        // 掛けていないスレッド（ここではサンドボックスを掛けた main）は今までどおり
        check(
            std::fs::read(format!("{base}/allowed/f")).is_ok(),
            "main reads the read path",
        );
        check(
            std::fs::write(format!("{base}/writable/main"), b"x").is_ok(),
            "main writes the write path",
        );
        drop(helper_tx);
        let _ = early.join();
        let _ = helper.join();
        fails
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn threads_without_file_access_leave_files_to_a_helper() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        let base = std::env::temp_dir().join(format!("veil-f345-{}", std::process::id()));
        for d in ["allowed", "outside", "writable"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
            // 理由: 試験
            #[allow(clippy::disallowed_methods)]
            std::fs::write(base.join(d).join("f"), b"x").unwrap();
        }
        let _cleanup = super::landlock_child::RemoveOnDrop(base.clone());
        super::landlock_child::run(
            "security::landlock_f345_tests::threads_without_file_access_leave_files_to_a_helper",
            (CHILD_ENV, &base),
            std::time::Duration::from_secs(120),
        );
    }
}

// F-345: 制御プレーンの名前解決のスレッドの ruleset。許すパスの求め方（シンボリックリンクの先のディレクトリ）と、
// 掛けたスレッドが読めるもの・読めない・作れないもの。Landlock は掛かったら外せないので、掛ける試験は子プロセスで行う
#[cfg(all(test, target_os = "linux", any(feature = "vds", feature = "acme")))]
mod landlock_resolver_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;

    const CHILD_ENV: &str = "VEIL_LANDLOCK_RESOLVER_CHILD";

    fn denied<T>(r: io::Result<T>) -> bool {
        matches!(r, Err(ref e) if e.raw_os_error() == Some(libc::EACCES))
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_string()
    }

    // 理由: 試験
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn resolver_paths_add_the_directory_of_a_link_target_outside_the_base() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        for d in ["etc", "run/resolve"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("etc/hosts"), b"x").unwrap();
        std::fs::write(root.join("run/resolve/stub-resolv.conf"), b"x").unwrap();
        std::os::unix::fs::symlink(
            root.join("run/resolve/stub-resolv.conf"),
            root.join("etc/resolv.conf"),
        )
        .unwrap();
        // 先の無いリンク: 先（run/gone）を置くディレクトリ（run）は在る
        std::os::unix::fs::symlink(root.join("run/gone"), root.join("etc/dangling")).unwrap();
        // 先が base の下で無い: base が許すので何も足さない
        std::os::unix::fs::symlink("later.conf", root.join("etc/dangling-in-base")).unwrap();
        let base = s(&root.join("etc"));
        let files = [
            s(&root.join("etc/resolv.conf")),
            s(&root.join("etc/hosts")),
            s(&root.join("etc/missing")),
            s(&root.join("etc/dangling")),
            s(&root.join("etc/dangling-in-base")),
        ];
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (paths, warnings) = resolver_read_paths(
            &[base.as_str()],
            &files,
            &["/srv/www".into(), String::new()],
        );
        // リンクの先のディレクトリと、先の無いリンクの先を置くディレクトリが入る。base の下の通常のファイル・無いファイル・
        // 先が base の下のリンクは何も足さない。landlock_read_paths の項目は最後に（空の項目は飛ばす）
        assert_eq!(
            paths,
            [
                root.join("etc"),
                root.join("run/resolve"),
                root.join("run"),
                PathBuf::from("/srv/www")
            ]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        // base の外の通常のファイルは、そのディレクトリが入る
        let other = s(&root.join("run/resolve/stub-resolv.conf"));
        assert_eq!(
            resolver_read_paths(&[], &[other.as_str()], &[]),
            (vec![root.join("run/resolve")], vec![])
        );
    }

    /// 先の無いリンクの鎖（相対の先はリンクのあるディレクトリから）は、最後の先を置くディレクトリを許す。そのディレクトリが
    /// 無い・ルート（`/`）・鎖が長すぎる（輪）なら何も許さず、ファイルと最後の先を示す警告を 1 つ返す
    // 理由: 試験
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn resolver_paths_follow_dangling_link_chains() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        for d in ["etc", "run/later"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // etc/a → b（相対）→ ../link-to-run/later/c.conf（相対。`..` とディレクトリのリンク link-to-run → run を通る）
        std::os::unix::fs::symlink("b", root.join("etc/a")).unwrap();
        std::os::unix::fs::symlink("../link-to-run/later/c.conf", root.join("etc/b")).unwrap();
        std::os::unix::fs::symlink("run", root.join("link-to-run")).unwrap();
        let chain = s(&root.join("etc/a"));
        assert_eq!(
            resolver_read_paths(&[], &[chain.as_str()], &[]),
            (vec![root.join("run/later")], vec![])
        );
        // 最後の先を置くディレクトリが無い・ルートの直下・輪
        std::os::unix::fs::symlink(root.join("nowhere/x.conf"), root.join("etc/no-dir")).unwrap();
        let top = format!("/veil-no-such-file-{}", std::process::id());
        std::os::unix::fs::symlink(&top, root.join("etc/top")).unwrap();
        std::os::unix::fs::symlink("loop2", root.join("etc/loop1")).unwrap();
        std::os::unix::fs::symlink("loop1", root.join("etc/loop2")).unwrap();
        for (name, target) in [
            ("no-dir", s(&root.join("nowhere/x.conf"))),
            ("top", top.clone()),
        ] {
            let f = s(&root.join("etc").join(name));
            let (paths, warnings) = resolver_read_paths(&[], &[f.as_str()], &[]);
            assert!(paths.is_empty(), "{name}: {paths:?}");
            assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
            assert!(
                warnings[0].contains(&f) && warnings[0].contains(&target),
                "{name}: {warnings:?}"
            );
        }
        let f = s(&root.join("etc/loop1"));
        let (paths, warnings) = resolver_read_paths(&[], &[f.as_str()], &[]);
        assert!(paths.is_empty(), "{paths:?}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // 輪は「先が無い」でなく、リンクが多すぎることを言う
        assert!(
            warnings[0].contains(&f)
                && warnings[0].contains("too many symbolic links")
                && !warnings[0].contains("does not exist"),
            "{warnings:?}"
        );
        // 無い（リンクでない）ファイルは黙って飛ばす
        let missing = s(&root.join("etc/missing"));
        assert_eq!(
            resolver_read_paths(&[], &[missing.as_str()], &[]),
            (vec![], vec![])
        );
    }

    #[test]
    fn resolver_rights_cover_every_right_of_the_abi() {
        assert_eq!(landlock_fs_rights(1), 0x1fff);
        assert_eq!(landlock_fs_rights(2), 0x3fff);
        assert_eq!(landlock_fs_rights(4), 0x7fff);
        assert_eq!(landlock_fs_rights(5), 0xffff);
        assert_eq!(landlock_fs_rights(7), 0xffff);
    }

    /// 子の中で掛けたスレッドの確かめ（結果は（何を, 通ったか））
    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn under_the_link_ruleset(base: &str) -> Vec<(String, bool)> {
        vec![
            (
                "reads the replaced file through the link".into(),
                std::fs::read(format!("{base}/etc/resolv.conf"))
                    .ok()
                    .as_deref()
                    == Some(&b"new"[..]),
            ),
            (
                "reads the directory of the link target".into(),
                std::fs::read_dir(format!("{base}/run/resolve")).is_ok(),
            ),
            (
                "does not read outside".into(),
                denied(std::fs::read(format!("{base}/outside/f"))),
            ),
            (
                "does not read the link's own directory".into(),
                denied(std::fs::read(format!("{base}/etc/other"))),
            ),
            (
                "does not create a file".into(),
                denied(std::fs::write(format!("{base}/run/resolve/new"), b"x")),
            ),
            (
                "does not write the file".into(),
                denied(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(format!("{base}/run/resolve/stub-resolv.conf")),
                ),
            ),
            (
                "does not remove the file".into(),
                denied(std::fs::remove_file(format!(
                    "{base}/run/resolve/stub-resolv.conf"
                ))),
            ),
        ]
    }

    // 理由: 試験の子プロセス（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn child() -> i32 {
        let base = std::env::var(CHILD_ENV).unwrap();
        let mut fails = 0;
        let mut check = |ok: bool, what: &str| {
            if !ok {
                eprintln!("FAILED: {what}");
                fails += 1;
            }
        };
        let wait = std::time::Duration::from_secs(60);

        // 1. リンクの先のディレクトリへの規則: 掛けた後に名前の付け替えで置き換わったファイルも読める
        let link = format!("{base}/etc/resolv.conf");
        let (paths, _) = resolver_read_paths(&[], &[link.as_str()], &[]);
        check(
            paths == [std::fs::canonicalize(format!("{base}/run/resolve")).unwrap()],
            &format!("the paths for the link: {paths:?}"),
        );
        let abi = landlock_abi_version();
        if abi < 0 {
            return super::landlock_child::unavailable(&io::Error::last_os_error());
        }
        let fd = match create_read_only_ruleset(landlock_fs_rights(abi), &paths) {
            Ok(fd) => fd,
            Err(e) => return super::landlock_child::unavailable(&e),
        };
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let t = {
            let base = base.clone();
            std::thread::spawn(move || {
                unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
                let ok = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) } == 0;
                ready_tx.send(ok).unwrap();
                if !ok || go_rx.recv().is_err() {
                    return Vec::new();
                }
                under_the_link_ruleset(&base)
            })
        };
        check(
            ready_rx.recv_timeout(wait) == Ok(true),
            "the thread restricts itself",
        );
        // 掛けていない main が名前の付け替えで置き換える（systemd-resolved と同じ）
        std::fs::write(format!("{base}/run/resolve/.tmp"), b"new").unwrap();
        std::fs::rename(
            format!("{base}/run/resolve/.tmp"),
            format!("{base}/run/resolve/stub-resolv.conf"),
        )
        .unwrap();
        go_tx.send(()).unwrap();
        for (what, ok) in t.join().unwrap() {
            check(ok, &format!("link ruleset: {what}"));
        }
        unsafe { libc::close(fd) };

        // 2. 先の無いリンクの鎖（etc/late.conf → late-hop → ../run/later/late.conf）: 最後の先を置くディレクトリへの規則。
        // 掛けた後に先ができれば、リンクから読める
        let late = format!("{base}/etc/late.conf");
        let (paths, warnings) = resolver_read_paths(&[], &[late.as_str()], &[]);
        check(
            paths == [std::fs::canonicalize(format!("{base}/run/later")).unwrap()]
                && warnings.is_empty(),
            &format!("the paths for the dangling link: {paths:?} {warnings:?}"),
        );
        let fd = match create_read_only_ruleset(landlock_fs_rights(abi), &paths) {
            Ok(fd) => fd,
            Err(e) => return super::landlock_child::unavailable(&e),
        };
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let t = {
            let base = base.clone();
            std::thread::spawn(move || {
                unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
                let ok = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) } == 0;
                ready_tx.send(ok).unwrap();
                if !ok || go_rx.recv().is_err() {
                    return Vec::new();
                }
                vec![
                    (
                        "reads the target that appeared after the ruleset, through the links",
                        std::fs::read(format!("{base}/etc/late.conf"))
                            .ok()
                            .as_deref()
                            == Some(&b"late"[..]),
                    ),
                    (
                        "does not read outside",
                        denied(std::fs::read(format!("{base}/outside/f"))),
                    ),
                ]
            })
        };
        check(
            ready_rx.recv_timeout(wait) == Ok(true),
            "the thread restricts itself (dangling link)",
        );
        std::fs::write(format!("{base}/run/later/late.conf"), b"late").unwrap();
        go_tx.send(()).unwrap();
        for (what, ok) in t.join().unwrap() {
            check(ok, &format!("dangling link ruleset: {what}"));
        }
        unsafe { libc::close(fd) };

        // 3. サンドボックスの前に作ったスレッドが、全体の ruleset でなく専用の ruleset を自分に掛ける
        let hosts = Path::new("/etc/hosts").exists();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (before_tx, before_rx) = mpsc::channel::<()>();
        let u = {
            let base = base.clone();
            std::thread::spawn(move || {
                // ruleset ができるまでは何もしない（外のまま読める）
                let mut r = vec![
                    (
                        "nothing to apply before the sandbox".to_string(),
                        landlock_confine_resolver_thread().is_ok(),
                    ),
                    (
                        "reads outside before the sandbox".to_string(),
                        std::fs::read(format!("{base}/outside/f")).is_ok(),
                    ),
                ];
                // main はこれを待ってからサンドボックスを掛ける（前は待たず、ruleset ができた後に上の 2 つを走らせる回があった）
                let _ = before_tx.send(());
                if go_rx.recv().is_err() {
                    return r;
                }
                r.push((
                    "confined after the sandbox".into(),
                    landlock_confine_resolver_thread().is_ok(),
                ));
                // 2 回目は何もしない
                r.push((
                    "a second call is a no-op".into(),
                    landlock_confine_resolver_thread().is_ok(),
                ));
                r.push((
                    "reads landlock_read_paths".into(),
                    std::fs::read(format!("{base}/listed/f")).is_ok(),
                ));
                r.push((
                    "does not write landlock_read_paths".into(),
                    denied(std::fs::write(format!("{base}/listed/new"), b"x")),
                ));
                r.push((
                    "does not read outside".into(),
                    denied(std::fs::read(format!("{base}/outside/f"))),
                ));
                if hosts {
                    r.push((
                        "reads /etc/hosts (not in landlock_read_paths)".into(),
                        std::fs::read("/etc/hosts").is_ok(),
                    ));
                }
                r
            })
        };
        let config = SecurityConfig {
            landlock_read_paths: vec![format!("{base}/listed")],
            landlock_write_paths: vec![],
            ..SecurityConfig::default()
        };
        check(
            before_rx.recv_timeout(wait).is_ok(),
            "the thread checks before the sandbox",
        );
        if let Err(e) = apply_landlock(&config) {
            drop(go_tx);
            let _ = u.join();
            return super::landlock_child::unavailable(&e);
        }
        go_tx.send(()).unwrap();
        for (what, ok) in u.join().unwrap() {
            check(ok, &format!("thread started before the sandbox: {what}"));
        }
        // 全体の ruleset の main は /etc/hosts を読めない（専用の ruleset が全体の許可に頼らないことの対照）
        if hosts {
            check(
                denied(std::fs::read("/etc/hosts")),
                "main (the process ruleset) does not read /etc/hosts",
            );
        }
        fails
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn resolver_threads_read_only_the_name_resolution_files() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        let base = std::env::temp_dir().join(format!("veil-f345-dns-{}", std::process::id()));
        for d in ["etc", "run/resolve", "run/later", "outside", "listed"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        // 理由: 試験
        #[allow(clippy::disallowed_methods)]
        {
            std::fs::write(base.join("run/resolve/stub-resolv.conf"), b"old").unwrap();
            std::fs::write(base.join("etc/other"), b"x").unwrap();
            std::fs::write(base.join("outside/f"), b"x").unwrap();
            std::fs::write(base.join("listed/f"), b"x").unwrap();
        }
        std::os::unix::fs::symlink(
            "../run/resolve/stub-resolv.conf",
            base.join("etc/resolv.conf"),
        )
        .unwrap();
        // 先の無いリンクの鎖（先は子が ruleset を作った後に作る）
        std::os::unix::fs::symlink("late-hop", base.join("etc/late.conf")).unwrap();
        std::os::unix::fs::symlink("../run/later/late.conf", base.join("etc/late-hop")).unwrap();
        let _cleanup = super::landlock_child::RemoveOnDrop(base.clone());
        super::landlock_child::run(
            "security::landlock_resolver_tests::resolver_threads_read_only_the_name_resolution_files",
            (CHILD_ENV, &base),
            std::time::Duration::from_secs(120),
        );
    }
}

// F-282・B-260: マウントの失敗はエラーにし、/dev のノードは元のデバイスのまま
#[cfg(all(test, target_os = "linux"))]
mod sandbox_mount_tests {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    const CHILD_ENV: &str = "VEIL_F282_MOUNT_CHILD";
    /// 子がマウント名前空間を作れなかったときの終了コード
    const SKIP_EXIT: i32 = 77;

    // 理由: 試験
    #[allow(clippy::disallowed_methods)]
    fn child() -> i32 {
        // SAFETY: 引数無しの unshare。このプロセスだけのマウント名前空間にする
        if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
            let e = io::Error::last_os_error();
            // root でも CAP_SYS_ADMIN が無い（コンテナイメージのビルド等）ときは試せない
            if e.raw_os_error() == Some(libc::EPERM) {
                eprintln!("Skipping test: no permission for a mount namespace: {e}");
                return SKIP_EXIT;
            }
            eprintln!("FAILED: unshare: {e}");
            return 1;
        }
        let cfg = SandboxConfig {
            // sysfs にはディレクトリを作れない → 失敗として数える
            tmpfs_mounts: vec!["/sys/kernel/veil-f282-test".into()],
            mount_dev: true,
            ..Default::default()
        };
        let mut fails = 0;
        match apply_mounts(&cfg) {
            Ok(()) => {
                eprintln!("FAILED: a failed mount must be an error");
                fails += 1;
            }
            Err(e)
                if e.to_string()
                    .contains("tmpfs mount at /sys/kernel/veil-f282-test") => {}
            Err(e) => {
                eprintln!("FAILED: unexpected error: {e}");
                fails += 1;
            }
        }
        let status = MOUNT_STATUS.lock().unwrap().clone();
        if status
            != Some((
                1,
                vec!["tmpfs mount at /sys/kernel/veil-f282-test".to_string()],
            ))
        {
            eprintln!("FAILED: mount status {status:?}");
            fails += 1;
        }
        // B-260: /dev のノードは元のデバイスのまま（空の通常ファイルではない）
        for (path, rdev) in [
            ("/dev/null", (1, 3)),
            ("/dev/zero", (1, 5)),
            ("/dev/urandom", (1, 9)),
        ] {
            match std::fs::metadata(path) {
                Ok(m)
                    if m.file_type().is_char_device()
                        && (libc::major(m.rdev()), libc::minor(m.rdev())) == rdev => {}
                Ok(m) => {
                    eprintln!(
                        "FAILED: {path} is not the device (type {:?}, rdev {:#x})",
                        m.file_type(),
                        m.rdev()
                    );
                    fails += 1;
                }
                Err(e) => {
                    eprintln!("FAILED: {path}: {e}");
                    fails += 1;
                }
            }
        }
        if std::fs::write("/dev/null", b"x").is_err() {
            eprintln!("FAILED: cannot write /dev/null");
            fails += 1;
        }
        fails
    }

    /// root で走らせたときだけ確かめる（マウント名前空間を作るには CAP_SYS_ADMIN が要る）。
    #[test]
    #[allow(clippy::disallowed_methods)] // 理由: 試験
    fn dev_nodes_survive_and_mount_failures_are_errors() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        // SAFETY: 引数無しの syscall
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("Skipping test: needs root for a mount namespace");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "security::sandbox_mount_tests::dev_nodes_survive_and_mount_failures_are_errors",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        if out.status.code() == Some(SKIP_EXIT) {
            eprintln!("{}", String::from_utf8_lossy(&out.stderr).trim_end());
            return;
        }
        assert!(
            out.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// B-250: capability を bounding set だけでなく全スレッドの effective・permitted から落とす
#[cfg(all(test, target_os = "linux"))]
mod capabilities_b250_tests {
    use super::*;

    const CHILD_ENV: &str = "VEIL_B250_CHILD";
    const CAP_NET_RAW: u64 = 1 << 13;

    // 理由: 試験
    #[allow(clippy::disallowed_methods)]
    fn thread_masks() -> Vec<(String, u64, u64, u64, u64)> {
        let mut v = Vec::new();
        for e in std::fs::read_dir("/proc/self/task").unwrap() {
            let task = e.unwrap().path();
            let st = std::fs::read_to_string(task.join("status")).unwrap_or_default();
            let m = |k| caps::read_status_mask(&st, k).unwrap_or(u64::MAX);
            v.push((
                task.display().to_string(),
                m("CapEff"),
                m("CapPrm"),
                m("CapInh"),
                m("CapBnd"),
            ));
        }
        v
    }

    fn child() -> i32 {
        // サンドボックスより前に作られたスレッド（制御プレーンのスレッドに当たる）
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let olds: Vec<_> = (0..3)
            .map(|_| {
                let rx = rx.clone();
                std::thread::spawn(move || {
                    let _ = rx.lock().unwrap().recv();
                })
            })
            .collect();
        let cfg = SandboxConfig {
            drop_capabilities: vec!["CAP_NET_RAW".into()],
            ..Default::default()
        };
        if let Err(e) = apply_capabilities(&cfg) {
            eprintln!("FAILED: apply_capabilities: {e}");
            return 1;
        }
        // 後から作るスレッドは引き継ぐ
        let after = std::thread::spawn(thread_masks).join().unwrap();
        let mut fails = 0;
        for (task, eff, prm, inh, bnd) in thread_masks().into_iter().chain(after) {
            if (eff | prm | inh | bnd) & CAP_NET_RAW != 0 {
                eprintln!("FAILED: {task} still has CAP_NET_RAW (eff={eff:#x} prm={prm:#x} inh={inh:#x} bnd={bnd:#x})");
                fails += 1;
            }
            if eff == 0 {
                eprintln!("FAILED: {task} lost every capability, not only CAP_NET_RAW");
                fails += 1;
            }
        }
        drop(tx);
        for t in olds {
            let _ = t.join();
        }
        fails
    }

    #[test]
    fn status_mask_is_parsed() {
        let st = "Name:\tveil\nCapInh:\t0000000000000000\nCapEff:\t00000000a80425fb\n";
        assert_eq!(caps::read_status_mask(st, "CapEff"), Some(0xa80425fb));
        assert_eq!(caps::read_status_mask(st, "CapInh"), Some(0));
        assert_eq!(caps::read_status_mask(st, "CapBnd"), None);
    }

    /// root（またはコンテナの root）で走らせたときだけ確かめる（一般利用者は CAP_NET_RAW を持たない）。
    #[test]
    #[allow(clippy::disallowed_methods)] // 理由: 試験
    fn capabilities_are_dropped_on_every_thread() {
        if std::env::var(CHILD_ENV).is_ok() {
            std::process::exit(child());
        }
        let st = std::fs::read_to_string("/proc/self/status").unwrap();
        if caps::read_status_mask(&st, "CapEff").unwrap_or(0) & CAP_NET_RAW == 0 {
            eprintln!("Skipping test: CAP_NET_RAW is not in the effective set (run as root)");
            return;
        }
        // 理由: 試験。capability を落とす子プロセスとして自分を起動する
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "security::capabilities_b250_tests::capabilities_are_dropped_on_every_thread",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// B-512: 名前空間は、スレッドが 1 本のうちに作る
#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::disallowed_methods)] // 理由: 試験（/proc を読む）
mod sandbox_namespace_b512_tests {
    use super::*;
    use nix::sched::CloneFlags;

    #[test]
    fn thread_count_is_parsed_from_proc_status() {
        assert_eq!(
            parse_thread_count("Name:\tveil\nThreads:\t1\nSigQ:\t0/1\n"),
            Some(1)
        );
        assert_eq!(parse_thread_count("Name:\tveil\nThreads:\t17\n"), Some(17));
        assert_eq!(parse_thread_count("Name:\tveil\n"), None);
        // 試験のプロセスは少なくとも 1 本
        assert!(current_thread_count().unwrap() >= 1);
    }

    #[test]
    fn clone_flags_follow_the_configuration() {
        let disabled = SandboxConfig {
            enabled: false,
            unshare_mount: true,
            unshare_uts: true,
            ..Default::default()
        };
        assert!(sandbox_clone_flags(&disabled).is_empty());
        let cfg = SandboxConfig {
            enabled: true,
            unshare_mount: true,
            unshare_uts: true,
            unshare_ipc: true,
            ..Default::default()
        };
        assert_eq!(
            sandbox_clone_flags(&cfg),
            CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUTS | CloneFlags::CLONE_NEWIPC
        );
        let net = SandboxConfig {
            enabled: true,
            unshare_net: true,
            ..Default::default()
        };
        assert_eq!(sandbox_clone_flags(&net), CloneFlags::CLONE_NEWNET);
    }

    // 何も求めていなければ、何もしない（スレッドの数も見ない）
    #[test]
    fn nothing_requested_is_a_no_op() {
        let none = SandboxConfig {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(unshare_sandbox_namespaces(&none).unwrap(), None);
        let disabled = SandboxConfig::default();
        assert_eq!(unshare_sandbox_namespaces(&disabled).unwrap(), None);
    }

    // スレッドが 2 本以上あるプロセスでは、名前空間を作らずにエラーにする（一部のスレッドにしか効かない）。
    // 試験のプロセスは複数のスレッドを持つ（試験ごとのスレッドと main）ので、unshare は呼ばれない
    #[test]
    fn a_multi_threaded_process_is_refused() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let cfg = SandboxConfig {
            enabled: true,
            unshare_uts: true,
            ..Default::default()
        };
        let before = std::fs::read_link("/proc/thread-self/ns/uts").unwrap();
        let e = unshare_sandbox_namespaces(&cfg).unwrap_err();
        assert!(
            e.to_string().contains("single thread"),
            "unexpected error: {e}"
        );
        // 名前空間は変わっていない
        assert_eq!(
            std::fs::read_link("/proc/thread-self/ns/uts").unwrap(),
            before
        );
        drop(tx);
        other.join().unwrap();
    }

    #[test]
    fn unshare_errors_carry_a_cause_hint() {
        use nix::errno::Errno;
        let perm = unshare_error(Errno::EPERM);
        assert_eq!(perm.kind(), io::ErrorKind::PermissionDenied);
        assert!(perm.to_string().contains("root or CAP_SYS_ADMIN"));
        let inval = unshare_error(Errno::EINVAL).to_string();
        assert!(inval.contains("more than one thread"), "{inval}");
        assert!(!inval.contains("CAP_SYS_ADMIN"), "{inval}");
    }
}
