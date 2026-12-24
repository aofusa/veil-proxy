// ====================
// TLS ストリーム型エイリアス（pool モジュール）
// ====================
//
// ktls フィーチャーの有無に応じて、使用する TLS ストリーム型を切り替えます。
// kTLS 有効時は ktls_rustls モジュールの型を使用し、
// 無効時はシンプルな rustls ラッパーを使用します。

#[cfg(veil_ktls)]
pub(crate) use crate::ktls_rustls::KtlsClientStream as ClientTls;

#[cfg(not(veil_ktls))]
pub(crate) use crate::simple_tls::SimpleTlsClientStream as ClientTls;

// ====================
// バッファプール・コネクションプール
// ====================

use crate::runtime::buf::{IoBuf, IoBufMut};
use crate::runtime::tcp::TcpStream;
use bytes::Bytes;
use ftlog::info;
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
// std::io は raw_read/raw_write 等（splice 経路の生 fd I/O、Linux 専用）でのみ使う。
#[cfg(all(veil_ktls, target_os = "linux"))]
use std::io;
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(veil_ktls, target_os = "linux"))]
use crate::ktls_rustls;

// バッファサイズ（ページアライン・L2キャッシュ最適化）
pub(crate) const BUF_SIZE: usize = 65536; // 64KB - io_uring最適サイズ
/// B-101: `BUF_POOL` が保持する読み取りバッファの上限本数（スレッドごと、64KB × 64 = 4MB）。
/// アイドルなキープアライブ接続はバッファを持たない（readiness を待ってから借りる）ので、
/// 同時に必要なのは「いま読んでいる接続」の数だけ。
const BUF_POOL_CAP: usize = 64;
pub(crate) const HEADER_BUF_CAPACITY: usize = 512; // HTTPヘッダー用

// ====================
// 安全なバッファラッパー（SafeReadBuffer）
// ====================
//
// 未初期化メモリへのアクセスリスクを型システムで防止します。
//
// ## 設計原則
//
// 1. io_uringへの読み込みには内部バッファ全体を使用
// 2. 読み込み完了後、有効データ長（valid_len）を設定
// 3. ユーザーコードは valid_len 経由でのみデータにアクセス可能
//
// ## 安全性保証
//
// - `as_valid_slice()` は読み込まれたデータのみを返す
// - 未初期化領域へのアクセスはコンパイル時に防止される
// - `buf.len()` の誤用によるセキュリティリスクを排除
//
// ====================

/// 安全な読み込みバッファラッパー
///
/// io_uring読み込み操作で使用され、読み込まれたデータ長を追跡することで
/// 未初期化メモリへのアクセスを型レベルで防止します。
///
/// # 使用例
///
/// ```rust,ignore
/// let mut buf = SafeReadBuffer::new(BUF_SIZE);
/// // io_uring読み込み操作（内部バッファを使用）
/// let (result, mut returned_buf) = stream.read_buf(buf).await;
/// // 読み込み成功後、有効長を設定
/// returned_buf.set_valid_len(n);
/// // 安全なアクセス：有効データのみが返される
/// let data = returned_buf.as_valid_slice();
/// ```
pub struct SafeReadBuffer {
    /// 内部バッファ（BUF_SIZE容量）
    inner: Vec<u8>,
    /// 有効データ長（読み込み操作で設定される）
    valid_len: usize,
}

impl SafeReadBuffer {
    /// 新しいバッファを作成
    ///
    /// # Arguments
    /// * `cap` - バッファ容量
    ///
    /// # Safety
    /// io_uringに渡すために一時的に長さを確保しますが、
    /// ユーザーコードからは valid_len 経由でしかアクセスできません。
    #[inline(always)]
    #[allow(clippy::uninit_vec)]
    pub fn new(cap: usize) -> Self {
        let mut v = Vec::with_capacity(cap);
        // SAFETY: io_uringに渡すための事前確保
        // 読み込み前は valid_len = 0 なので未初期化領域にはアクセスできない
        // SafeReadBuffer は as_valid_slice() を通じてのみデータにアクセスするため、
        // 未初期化領域への誤アクセスは型レベルで防止されている
        unsafe {
            v.set_len(cap);
        }
        Self {
            inner: v,
            valid_len: 0,
        }
    }

    /// 既存のVec<u8>からバッファを作成
    ///
    /// プール返却時に使用。valid_len は 0 にリセットされます。
    #[inline(always)]
    #[allow(clippy::uninit_vec)]
    pub fn from_vec(mut v: Vec<u8>, cap: usize) -> Self {
        if v.capacity() >= cap {
            // SAFETY: capacity >= cap を確認済み
            unsafe {
                v.set_len(cap);
            }
        } else {
            // 容量不足の場合は新規作成
            v = Vec::with_capacity(cap);
            unsafe {
                v.set_len(cap);
            }
        }
        Self {
            inner: v,
            valid_len: 0,
        }
    }

    /// 読み込み完了後に有効データ長を設定
    ///
    /// # Arguments
    /// * `len` - 読み込まれたバイト数
    ///
    /// # Note
    /// バッファ容量を超える値は自動的にクランプされます。
    #[inline(always)]
    pub fn set_valid_len(&mut self, len: usize) {
        self.valid_len = len.min(self.inner.len());
    }

    /// 有効データのスライスを取得
    ///
    /// 読み込まれたデータのみを返します。
    /// 未初期化領域にはアクセスできません。
    #[inline(always)]
    pub fn as_valid_slice(&self) -> &[u8] {
        &self.inner[..self.valid_len]
    }

    /// 有効データ長を取得
    #[inline(always)]
    pub fn valid_len(&self) -> usize {
        self.valid_len
    }

    /// バッファ容量を取得
    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// 内部バッファの長さを取得（io_uring用）
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// 有効データが空かどうかを確認
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.valid_len == 0
    }

    /// 内部Vecを取り出す（プール返却用。`buf_put` だけが使う）
    ///
    /// 返す Vec は `len` に未初期化・前の要求の残りのバイトを含むので、中身として読んではならない。
    /// B-228: 以前は `pub fn into_inner` で、誤って `len()` で扱うと前の要求のデータを漏らし得た。
    /// クレート外へは出さず、データとして取り出すときは `into_truncated` を使う。
    #[inline(always)]
    #[must_use]
    pub(crate) fn into_pool_vec(self) -> Vec<u8> {
        self.inner
    }

    /// 有効データをtruncateして内部Vecを取り出す
    ///
    /// 書き込み操作用。有効データのみを含むVecを返します。
    #[inline(always)]
    pub fn into_truncated(mut self) -> Vec<u8> {
        self.inner.truncate(self.valid_len);
        self.inner
    }
}

// IoBuf トレイト実装
// SAFETY: inner は有効なヒープメモリを指し、read_ptr() は有効なポインタを返す
unsafe impl IoBuf for SafeReadBuffer {
    #[inline(always)]
    fn read_ptr(&self) -> *const u8 {
        self.inner.read_ptr()
    }

    #[inline(always)]
    fn bytes_init(&self) -> usize {
        self.inner.bytes_init()
    }
}

// IoBufMut トレイト実装
// SAFETY: inner は有効な書き込み可能なヒープメモリを指す
unsafe impl IoBufMut for SafeReadBuffer {
    #[inline(always)]
    fn write_ptr(&mut self) -> *mut u8 {
        self.inner.write_ptr()
    }

    #[inline(always)]
    fn bytes_total(&mut self) -> usize {
        self.inner.bytes_total()
    }

    #[inline(always)]
    unsafe fn set_init(&mut self, pos: usize) {
        self.inner.set_init(pos);
        // io_uringからの読み込み完了時に呼ばれる
        // valid_len も更新する
        self.valid_len = pos;
    }
}

// セキュリティ制限
pub(crate) const MAX_HEADER_SIZE: usize = 8192; // 8KB - ヘッダーサイズ上限
/// 要求ヘッダのフィールドの数の上限（擬似ヘッダを除く）。HTTP/1.1 の httparse の格納先と同じ数で、B-482 で HTTP/2・HTTP/3 にも
/// 掛けた（以前は HTTP/1.1 だけが 400 で断っていた）
pub(crate) const MAX_HEADER_COUNT: usize = 64;
pub(crate) const MAX_BODY_SIZE: usize = 10485760; // 10MB - ボディサイズ上限
                                                  // 圧縮・HTTP/2 への中継のために上流の応答本文を溜める上限（B-281）。既知長がこれを超える応答は
                                                  // 圧縮せずに逐次送り、長さ不明で超えたものは 502（または切断）にする
pub(crate) const MAX_COLLECTED_RESPONSE_BODY: usize = 64 * 1024 * 1024;
// http2 (H2C/gRPC) 経路でのみ使用
#[cfg(feature = "http2")]
pub(crate) const MAX_GRPC_BODY_SIZE: usize = 1_048_576; // 1MB - gRPCメッセージサイズ上限

// タイムアウト設定
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// B-17: バックエンド応答ヘッダー読取の専用タイムアウト。
// 上流が無応答・ヘッダー途中で停止した場合に、クライアントを長時間待たせず
// 速やかに 504 を返すため READ_TIMEOUT より短くする。
pub(crate) const BACKEND_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

// B-982: 要求の経路の期限は粗い時計から数える長さに保つ（下回ると、待ちごとに時計の読みが足される）
const _: () = {
    let min = crate::runtime::time::COARSE_CLOCK_MIN.as_secs();
    assert!(READ_TIMEOUT.as_secs() >= min && WRITE_TIMEOUT.as_secs() >= min);
    assert!(CONNECT_TIMEOUT.as_secs() >= min && IDLE_TIMEOUT.as_secs() >= min);
    assert!(BACKEND_HEADER_TIMEOUT.as_secs() >= min);
};

// B-851: 要求の本文を上流へ送れなかった後に、上流が先に書いた応答の**最初のバイト**（TLS の上流では最初の暗号文のバイト）を
// 待つ上限。届いた後は通常の応答の中継の期限（見出しは `BACKEND_HEADER_TIMEOUT` など）に従う。可読にしたのが TLS の
// チケットや 1xx・途中までの見出しだけの時は、502 が最大で見出しの期限ぶん遅れる。書き込みの誤りの後はソケットが閉じて
// いるので、ふつうはすぐ返る。
pub(crate) const EARLY_REPLY_WAIT: Duration = Duration::from_secs(1);

// B-17: バックエンド応答ヘッダーサイズの上限。
// 超過時は 502 を返して接続をクローズする（巨大ヘッダーによるメモリ肥大・ハング防止）。
// リクエスト側の MAX_HEADER_SIZE (8KB) より緩く、大きな Set-Cookie 等を許容する。
pub(crate) const MAX_RESPONSE_HEADER_SIZE: usize = 64 * 1024;

// バックエンドコネクションプール設定（デフォルト値）
// B-44: F-116 のストリーム多重化により 1 スレッドあたり同時 ~250 ストリームが
// 独立にバックエンド接続を get/put するようになったため、8 では完了波のたびに
// 超過分がクローズされて TIME_WAIT が蓄積し、エフェメラルポート枯渇（EADDRNOTAVAIL）
// を招いていた。スレッドあたり同時ストリーム数を吸収できる 256 に引き上げる
// （アイドル接続は BACKEND_POOL_IDLE_TIMEOUT_SECS で回収されるため定常的な
// fd 保持は一時的。Envoy の upstream 接続上限既定 1024 と同水準）。
pub(crate) const BACKEND_POOL_MAX_IDLE_PER_HOST: usize = 256; // ホストあたりの最大アイドル接続数
pub(crate) const BACKEND_POOL_IDLE_TIMEOUT_SECS: u64 = 30; // アイドル接続のタイムアウト（秒）

// ====================
// バックエンドコネクションプール
// ====================
//
// スレッドローカルなコネクションプールにより、バックエンドへの接続を再利用します。
// HTTP用とHTTPS用で別々のプールを管理し、ホスト:ポートをキーにしています。
// ====================

/// プールされた接続のエントリ
pub struct PooledConnection<T> {
    pub stream: T,
    pub created_at: std::time::Instant,
    /// この接続のアイドルタイムアウト（秒）
    pub idle_timeout_secs: u64,
}

impl<T> PooledConnection<T> {
    pub(crate) fn new(stream: T, idle_timeout_secs: u64) -> Self {
        Self {
            stream,
            created_at: std::time::Instant::now(),
            idle_timeout_secs,
        }
    }

    /// 接続がまだ有効かどうかを判定（タイムアウトチェック）
    ///
    /// HTTP/HTTPS のプールは B-93 で `pooled_conn_reusable`（生存確認つき）へ、h2c は F-174 で
    /// 多重化接続のプール（`http2::upstream_mux`）へ移ったため、利用者はテストだけ。
    #[cfg(test)]
    pub(crate) fn is_valid(&self) -> bool {
        self.created_at.elapsed().as_secs() < self.idle_timeout_secs
    }
}

/// B-93: プール内のアイドル時間がこれ未満の接続は生存確認を省く。
///
/// 高負荷時はプールへ返した接続が数十 µs 以内に再利用されるため、ここで毎回 syscall を
/// 打つと「1 プロキシリクエスト 1 syscall」の固定費になる（ホットパス絶対規則）。上流が
/// アイドル接続を閉じる典型（Node.js の `keepAliveTimeout` 5 秒、nginx の
/// `keepalive_timeout` 等）はこれよりはるかに長いアイドルの後に起きるため、閾値以上の
/// 接続だけ確認すれば実害のある競合は拾える。閾値未満で残る窓（上流が応答直後に
/// `Connection: close` 無しで閉じた FIN がまだ届いていない）は MSG_PEEK でも原理的に
/// 検出できないので、閾値を下げても救えない。
const POOL_LIVENESS_CHECK_MIN_IDLE: Duration = Duration::from_millis(1);

/// B-93: プール済みソケットの状態（非ブロッキング `recv(MSG_PEEK)` 1 回で判定）。
#[derive(Debug, PartialEq, Eq)]
enum PooledPeerState {
    /// 受信データなし・接続継続中（再利用してよい）。
    Idle,
    /// 未読データがある（平文 HTTP では前応答の残骸 = 再利用すると応答がずれる）。
    HasData,
    /// 上流が閉じた（EOF）またはソケットエラー（RST 等）。
    Closed,
}

/// B-93: アイドル接続の生存確認。ブロッキングしない（`MSG_DONTWAIT` / 非ブロッキングソケット）。
#[cfg(unix)]
fn peek_pooled_peer(fd: crate::runtime::handle::RawFd) -> PooledPeerState {
    let mut b = 0u8;
    // SAFETY: 1 バイトのスタックバッファへの MSG_PEEK。fd はプールが所有する有効なソケット。
    let r = unsafe {
        libc::recv(
            fd,
            (&mut b as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    match r {
        0 => PooledPeerState::Closed,
        n if n > 0 => PooledPeerState::HasData,
        _ => match std::io::Error::last_os_error().kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => {
                PooledPeerState::Idle
            }
            _ => PooledPeerState::Closed,
        },
    }
}

/// B-93: Windows 版。reactor の Winsock ソケットは非ブロッキングなので `MSG_PEEK` のみで足りる。
#[cfg(windows)]
fn peek_pooled_peer(fd: crate::runtime::handle::RawFd) -> PooledPeerState {
    use windows_sys::Win32::Networking::WinSock::{
        recv, WSAGetLastError, MSG_PEEK, SOCKET_ERROR, WSAEINTR, WSAEWOULDBLOCK,
    };
    let mut b = 0u8;
    // SAFETY: 1 バイトのスタックバッファへの MSG_PEEK。fd はプールが所有する有効なソケット。
    let r = unsafe {
        recv(
            crate::runtime::handle::win::to_socket(fd),
            &mut b,
            1,
            MSG_PEEK,
        )
    };
    if r == 0 {
        PooledPeerState::Closed
    } else if r > 0 {
        PooledPeerState::HasData
    } else if r == SOCKET_ERROR && matches!(unsafe { WSAGetLastError() }, WSAEWOULDBLOCK | WSAEINTR)
    {
        PooledPeerState::Idle
    } else {
        PooledPeerState::Closed
    }
}

/// B-93: プールから取り出した接続を再利用してよいか。
///
/// アイドルタイムアウト超過は破棄。`POOL_LIVENESS_CHECK_MIN_IDLE` 以上アイドルだった
/// 接続だけ `MSG_PEEK` で生存確認し、上流が閉じていれば破棄する。従来は確認しなかったため、
/// 上流がアイドル接続を閉じた直後に再利用すると要求を書いた先で EOF を読み、
/// **クライアントへ 502 を返していた**（nginx は同じ状況で別接続へ再試行する）。
///
/// `unread_reusable`: `MSG_PEEK` が未読のデータを見つけたときだけ呼び、真なら使い続ける。平文 HTTP は
/// `|| false`（未読データ＝前応答の残骸。`Content-Length` を超えて送ってきた等。再利用すると次の応答とずれる）。
/// TLS は届いたレコードを調べる（[`tls_unread_only_handshake`]。TLS 1.3 の NewSessionTicket だけなら使い続け、
/// close_notify・アプリケーションのデータ〈上流が書いた 408 等〉なら捨てる。B-661）。アイドルの接続
/// （`MSG_PEEK` が何も見ない）・閾値未満の接続では呼ばない。
pub(crate) fn pooled_conn_reusable(
    created_at: std::time::Instant,
    idle_timeout_secs: u64,
    fd: crate::runtime::handle::RawFd,
    unread_reusable: impl FnOnce() -> bool,
) -> bool {
    let idle = created_at.elapsed();
    if idle.as_secs() >= idle_timeout_secs {
        return false;
    }
    if idle < POOL_LIVENESS_CHECK_MIN_IDLE {
        return true;
    }
    idle_conn_alive(fd, unread_reusable)
}

/// プールの外で使わずに持っていた接続が、まだ次の要求に使えるか（`MSG_PEEK` 1 回。時間で省かない。判定は
/// [`pooled_conn_reusable`] と同じ）。B-616: 本文の最初の断片を待つ間（最大で本文の受信の期限）持っていた上流の接続を
/// プールへ返す前に確かめる。返したばかりの接続は取り出すときの確認（アイドル 1ms 以上だけ）を省かれるので、待つ間に
/// 上流が閉じた接続をそのまま返すと、次の要求がそれを確かめずに使い、要求を書いた先で EOF を読んで 502 になり得た
pub(crate) fn idle_conn_alive(
    fd: crate::runtime::handle::RawFd,
    unread_reusable: impl FnOnce() -> bool,
) -> bool {
    match peek_pooled_peer(fd) {
        PooledPeerState::Idle => true,
        PooledPeerState::HasData => unread_reusable(),
        PooledPeerState::Closed => false,
    }
}

/// B-661: [`tls_unread_only_handshake`] が 1 回に読む大きさと回数の上限（合わせて 32 KiB）。上流が送り続ける接続で
/// ワーカーを回し続けない。上限まで読んでもまだ届いていれば、その接続は捨てる（NewSessionTicket は 1 枚 100 バイトほどで、
/// 握手の後に数枚）
const TLS_UNREAD_READ_SIZE: usize = 8 * 1024;
const TLS_UNREAD_MAX_READS: usize = 4;

/// B-661: プールのアイドルの接続から、ブロックせずに 1 回読んだ結果。
enum IdleRecv {
    /// 読んだバイト数（1 以上）
    Data(usize),
    /// 読めるものが無い（届いていた分は読み切った）
    Empty,
    /// シグナルで中断された（読み直す）
    Interrupted,
    /// 相手が閉じた（EOF）・ソケットの誤り
    Closed,
}

/// B-661: プールのアイドルの接続から、ブロックせずに読む（[`recv_now`]）
fn recv_pooled_nonblocking(fd: crate::runtime::handle::RawFd, buf: &mut [u8]) -> IdleRecv {
    match recv_now(fd, buf) {
        Ok(0) => IdleRecv::Closed,
        Ok(n) => IdleRecv::Data(n),
        Err(e) => match e.kind() {
            std::io::ErrorKind::WouldBlock => IdleRecv::Empty,
            std::io::ErrorKind::Interrupted => IdleRecv::Interrupted,
            _ => IdleRecv::Closed,
        },
    }
}

/// 待たずに 1 回読む。読めるものが無ければ `WouldBlock`（`MSG_DONTWAIT`。`peek_pooled_peer` と同じ種類の syscall で、
/// io_uring のオペコードは使わない）。
#[cfg(unix)]
pub(crate) fn recv_now(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    recv_flags(fd, buf, 0)
}

/// 待たずに 1 回覗く（`MSG_PEEK`。バイトはソケットに残る。B-911）。読めるものが無ければ `WouldBlock`
#[cfg(unix)]
pub(crate) fn peek_now(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    recv_flags(fd, buf, libc::MSG_PEEK)
}

#[cfg(unix)]
#[inline(always)]
fn recv_flags(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
    flags: libc::c_int,
) -> std::io::Result<usize> {
    let flags = flags | libc::MSG_DONTWAIT;
    // SAFETY: buf は buf.len() バイト書き込める可変スライス。fd は呼び出し側が所有する有効なソケット。
    let r = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), flags) };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

/// Windows 版。reactor の Winsock ソケットは非ブロッキングなので、フラグ無しの `recv` で待たない
/// （`peek_pooled_peer` と同じ）。
#[cfg(windows)]
pub(crate) fn recv_now(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    recv_flags(fd, buf, 0)
}

/// Windows 版の `peek_now`
#[cfg(windows)]
pub(crate) fn peek_now(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    recv_flags(fd, buf, windows_sys::Win32::Networking::WinSock::MSG_PEEK)
}

#[cfg(windows)]
#[inline(always)]
fn recv_flags(
    fd: crate::runtime::handle::RawFd,
    buf: &mut [u8],
    flags: i32,
) -> std::io::Result<usize> {
    use windows_sys::Win32::Networking::WinSock::{recv, WSAGetLastError};
    let len = buf.len().min(i32::MAX as usize) as i32;
    // SAFETY: buf は len バイト書き込める可変スライス。fd は呼び出し側が所有する有効なソケット。
    let r = unsafe {
        recv(
            crate::runtime::handle::win::to_socket(fd),
            buf.as_mut_ptr(),
            len,
            flags,
        )
    };
    if r < 0 {
        // SAFETY: 引数を取らず、このスレッドの直前の Winsock の誤りを返すだけ。
        Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        }))
    } else {
        Ok(r as usize)
    }
}

/// B-661: TLS のレコードの見出しの大きさ（種別 1・版 2・長さ 2 バイト）
const TLS_RECORD_HEADER_LEN: usize = 5;
/// B-661: レコードの本文の長さの限り。rustls（`MAX_PAYLOAD`）と同じく、この値以上の長さは断る（受け付けるのは
/// 2^14 + 2047 まで。TLS 1.3 の上限 2^14 + 256 はこれより小さく、rustls が別に確かめる）
const TLS_RECORD_LEN_LIMIT: usize = (1 << 14) + 2048;

/// B-661: [`tls_unread_only_handshake`] が読んだバイトを TLS のレコードの並びとして追い、読んだところがレコードの境目かを
/// 見る（その関数のスタックの上だけに置く）
#[derive(Default)]
struct TlsRecordEdge {
    /// 読みかけの見出し（先頭の `head_len` バイト）
    head: [u8; TLS_RECORD_HEADER_LEN],
    head_len: usize,
    /// 今のレコードの本文のうち、まだ読んでいないバイト数
    body_left: usize,
}

impl TlsRecordEdge {
    /// `bytes` の分だけ進める。見出しが TLS のレコードに見えなければ偽
    fn follow(&mut self, mut bytes: &[u8]) -> bool {
        while !bytes.is_empty() {
            if self.body_left > 0 {
                let k = self.body_left.min(bytes.len());
                self.body_left -= k;
                bytes = &bytes[k..];
                continue;
            }
            let k = (TLS_RECORD_HEADER_LEN - self.head_len).min(bytes.len());
            self.head[self.head_len..self.head_len + k].copy_from_slice(&bytes[..k]);
            self.head_len += k;
            bytes = &bytes[k..];
            if self.head_len == TLS_RECORD_HEADER_LEN {
                self.head_len = 0;
                let [kind, major, _, hi, lo] = self.head;
                let len = usize::from(u16::from_be_bytes([hi, lo]));
                // 種別は change_cipher_spec・alert・handshake・application_data（20〜23）、版の上位のバイトは 3
                if !(20..=23).contains(&kind) || major != 3 || len >= TLS_RECORD_LEN_LIMIT {
                    return false;
                }
                self.body_left = len;
            }
        }
        true
    }

    /// 読んだものがレコードの境目で終わっているか
    fn at_boundary(&self) -> bool {
        self.head_len == 0 && self.body_left == 0
    }
}

/// B-661: プールのアイドルの TLS の接続（ユーザー空間の rustls）に届いていた未読のバイトを、ブロックせずに読み切って
/// rustls へ渡し（`read_tls` → `process_new_packets`）、握手のレコード（TLS 1.3 の NewSessionTicket）だけで、読んだもの
/// がレコードの境目で終わっていたときに真を返す。EOF・読み取りの誤り・rustls の誤り・close_notify（`peer_has_closed`）・
/// 復号した平文（上流が書いた 408 等の頼まれていない応答）・rustls が送りたいレコード（TLS 1.2 の再交渉の求めに返す
/// no_renegotiation の警告等。まれで、捨てれば常に安全）が出たら偽（接続を捨てる）。上限（`TLS_UNREAD_MAX_READS` 回の
/// 読み取り）まで読んでもまだ届いていれば偽。TLS 1.3 の KeyUpdate は握手のレコードとして扱う（返事を求められても、
/// rustls は返事を `tls_bytes_to_write` に入れずに次の書き込みの前まで持つので、接続は使い続け、次の要求の前に返事を送る）。
///
/// レコードの途中で読み終えた（`recv` が空になった）ときも偽: TLS 1.3 の暗号化したレコードは外側の種別が全部
/// application_data なので、途中までのレコードが NewSessionTicket か、上流が書いた大きな応答の最初の断片かは、残りが
/// 届くまで分からない。読んだバイトの見出し（5 バイト）を [`TlsRecordEdge`] で追って境目を見る。rustls がこの前から
/// レコードの途中を持っていた（読んだバイトがその続きから始まる）ときも、最初の見出しが TLS のレコードに見えずに偽になる
/// （暗号文の続きがたまたま見出しの形で、しかも境目で終わる見込みは無視できる）。
///
/// `MSG_PEEK` が未読のデータを見つけた TLS の接続だけで呼ぶ（アイドルの接続の確認は `MSG_PEEK` 1 回のまま）。読んだ
/// レコードは rustls のセッションへ渡したので、使い続ける接続の次の読み取りはその続きから読む。
#[cold]
#[inline(never)]
pub(crate) fn tls_unread_only_handshake(
    fd: crate::runtime::handle::RawFd,
    conn: &mut rustls::ClientConnection,
) -> bool {
    let mut buf = [0u8; TLS_UNREAD_READ_SIZE];
    let mut edge = TlsRecordEdge::default();
    // 上限の回数だけ読んで rustls へ渡し、その次の 1 回は「まだ届いているか」だけを見る
    for attempt in 0..=TLS_UNREAD_MAX_READS {
        let n = match recv_pooled_nonblocking(fd, &mut buf) {
            IdleRecv::Data(n) => n,
            // 届いていた分を読み切った。レコードの途中で終わっていれば捨てる
            IdleRecv::Empty => return edge.at_boundary(),
            IdleRecv::Interrupted => continue,
            IdleRecv::Closed => return false,
        };
        if attempt == TLS_UNREAD_MAX_READS || !edge.follow(&buf[..n]) {
            return false;
        }
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            // `Ok(0)` は close_notify の後（rustls がもう受け取らない）
            match conn.read_tls(&mut rest) {
                Ok(0) | Err(_) => return false,
                Ok(_) => {}
            }
            match conn.process_new_packets() {
                Ok(st)
                    if !st.peer_has_closed()
                        && st.plaintext_bytes_to_read() == 0
                        && st.tls_bytes_to_write() == 0 => {}
                _ => return false,
            }
        }
    }
    false
}

/// HTTPバックエンド用コネクションプール（TcpStream）
pub(crate) struct HttpConnectionPool {
    connections: HashMap<String, VecDeque<PooledConnection<TcpStream>>>,
}

impl HttpConnectionPool {
    pub(crate) fn new() -> Self {
        Self {
            connections: HashMap::new(),
        }
    }

    /// プールから接続を取得（有効な接続がなければNone）
    pub(crate) fn get(&mut self, key: &str) -> Option<TcpStream> {
        use crate::runtime::handle::AsRawFd;
        if let Some(queue) = self.connections.get_mut(key) {
            while let Some(entry) = queue.pop_front() {
                if pooled_conn_reusable(
                    entry.created_at,
                    entry.idle_timeout_secs,
                    entry.stream.as_raw_fd(),
                    // 平文: 未読のデータは前の応答の残り
                    || false,
                ) {
                    // F-09: コネクションプールヒットを記録
                    crate::metrics::record_connection_pool_hit(key);
                    return Some(entry.stream);
                }
                // 無効な接続は破棄
            }
        }
        // F-09: コネクションプールミスを記録
        crate::metrics::record_connection_pool_miss(key);
        None
    }

    /// 接続をプールに返却（設定可能なパラメータ付き）
    ///
    /// F-168(P2): `key: String` を要求すると呼び出し側が毎リクエスト `to_string()` する
    /// 羽目になる。`H2cConnectionPool::put`（F-166）と同じパターンで `&str` を受け取り、
    /// 既存ホストへの返却（共通ケース）はハッシュマップ探索 1 回のみで新規アロケーション
    /// なし、未登録ホストのときだけ `to_string()` して新規エントリを挿入する。
    pub(crate) fn put(
        &mut self,
        key: &str,
        stream: TcpStream,
        max_idle: usize,
        idle_timeout_secs: u64,
    ) {
        if let Some(queue) = self.connections.get_mut(key) {
            while queue.len() >= max_idle {
                queue.pop_front();
            }
            queue.push_back(PooledConnection::new(stream, idle_timeout_secs));
            // F-09: プールサイズを更新
            crate::metrics::set_connection_pool_size(key, queue.len());
            return;
        }

        // 未登録ホスト（コールドパス）: ここでのみ新規キーを確保する。
        let mut queue: VecDeque<PooledConnection<TcpStream>> = VecDeque::new();
        queue.push_back(PooledConnection::new(stream, idle_timeout_secs));
        crate::metrics::set_connection_pool_size(key, queue.len());
        self.connections.insert(key.to_string(), queue);
    }
}

/// HTTPSバックエンド用コネクションプール（ClientTls型エイリアス使用）
pub(crate) struct HttpsConnectionPool {
    connections: HashMap<String, VecDeque<PooledConnection<ClientTls>>>,
}

impl HttpsConnectionPool {
    pub(crate) fn new() -> Self {
        Self {
            connections: HashMap::new(),
        }
    }

    /// プールから接続を取得（有効な接続がなければNone）
    pub(crate) fn get(&mut self, key: &str) -> Option<ClientTls> {
        if let Some(queue) = self.connections.get_mut(key) {
            while let Some(mut entry) = queue.pop_front() {
                if pooled_conn_reusable(
                    entry.created_at,
                    entry.idle_timeout_secs,
                    // 内側の TCP ソケットの fd（Unix の `handle::AsRawFd` は std の re-export）。
                    <ClientTls as crate::runtime::handle::AsRawFd>::as_raw_fd(&entry.stream),
                    // B-661: 未読のデータは届いたレコードを調べる（NewSessionTicket だけなら使い続ける）
                    || entry.stream.pooled_unread_reusable(),
                ) {
                    // F-09: コネクションプールヒットを記録
                    crate::metrics::record_connection_pool_hit(key);
                    return Some(entry.stream);
                }
                // 無効な接続は破棄
            }
        }
        // F-09: コネクションプールミスを記録
        crate::metrics::record_connection_pool_miss(key);
        None
    }

    /// 接続をプールに返却（設定可能なパラメータ付き）
    ///
    /// F-168(P2): `key: String` を要求すると呼び出し側が毎リクエスト `to_string()` する
    /// 羽目になる。`H2cConnectionPool::put`（F-166）と同じパターンで `&str` を受け取り、
    /// 既存ホストへの返却（共通ケース）はハッシュマップ探索 1 回のみで新規アロケーション
    /// なし、未登録ホストのときだけ `to_string()` して新規エントリを挿入する。
    pub(crate) fn put(
        &mut self,
        key: &str,
        stream: ClientTls,
        max_idle: usize,
        idle_timeout_secs: u64,
    ) {
        // B-661: 応答を読む間に close_notify を受けた接続（上流が最後のレコードのすぐ後ろに送り、TCP は開けたまま）は
        // 返さない。ソケットに未読のバイトが残らないのでプールの確認（`MSG_PEEK`）は素通りし、次の要求が書いた先で EOF を
        // 読んで、本文のある要求は再送もできずに 502 になった。印は読み取りが立てる F-282 の `eof_was_clean`（TLS は
        // close_notify を受けたか）
        if crate::runtime::io::AsyncReadRent::eof_was_clean(&stream) {
            return;
        }
        if let Some(queue) = self.connections.get_mut(key) {
            while queue.len() >= max_idle {
                queue.pop_front();
            }
            queue.push_back(PooledConnection::new(stream, idle_timeout_secs));
            // F-09: プールサイズを更新
            crate::metrics::set_connection_pool_size(key, queue.len());
            return;
        }

        // 未登録ホスト（コールドパス）: ここでのみ新規キーを確保する。
        let mut queue: VecDeque<PooledConnection<ClientTls>> = VecDeque::new();
        queue.push_back(PooledConnection::new(stream, idle_timeout_secs));
        crate::metrics::set_connection_pool_size(key, queue.len());
        self.connections.insert(key.to_string(), queue);
    }
}

thread_local! {
    pub(crate) static HTTP_POOL: RefCell<HttpConnectionPool> = RefCell::new(HttpConnectionPool::new());
    pub(crate) static HTTPS_POOL: RefCell<HttpsConnectionPool> = RefCell::new(HttpsConnectionPool::new());
}

// ====================
// 追加リクエストヘッダ組み立て用スクラッチプール（F-168 P4）
// ====================
//
// `add_request_headers` の値は `$client_ip` / `$host` / `$request_uri` を展開して
// バックエンドへ送るリクエストへ積む。展開結果を毎回 `String` で作ると、
// この設定を有効にしただけでリクエストごとのヒープ確保が増えるため、
// ここから借りた再利用バッファへ 1 パスで書き込み、使い終わったら返却する。
// HTTP/1.1 プロキシ経路で使うので http2 feature には依存しない。
thread_local! {
    static HEADER_VALUE_SCRATCH_POOL: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// プールに保持するバッファ本数の上限（スレッドごと）。
/// 1 リクエストにつき 1 本しか借りないため小さくてよい。
const HEADER_VALUE_SCRATCH_POOL_MAX: usize = 8;

/// 追加リクエストヘッダ値の組み立て用バッファを取得（無ければ新規、空の `Vec`）。
#[inline]
pub(crate) fn header_value_scratch_get() -> Vec<u8> {
    HEADER_VALUE_SCRATCH_POOL.with(|p| p.borrow_mut().pop().unwrap_or_default())
}

/// 追加リクエストヘッダ値の組み立て用バッファをプールへ返却（クリアしてから積む）。
#[inline]
pub(crate) fn header_value_scratch_put(mut buf: Vec<u8>) {
    buf.clear();
    HEADER_VALUE_SCRATCH_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < HEADER_VALUE_SCRATCH_POOL_MAX {
            pool.push(buf);
        }
    });
}

// ====================
// H2C クライアント送信ホットパス用スクラッチプール（F-166/F-165 A1）
// ====================
//
// `H2cClient::send_request` は HTTP/2 が要求するヘッダ名小文字化のうち、
// 既に小文字のヘッダ名（大半のケース）は元スライスを借用するだけでコピーしない。
// 大文字を含むヘッダ名（稀）のみ、ここから取り出した再利用バッファへ
// 小文字化して書き込み、HPACK エンコード完了後にプールへ返却する
// （リクエストごとの `Vec<u8>` 確保を warmup 後ゼロにする）。
#[cfg(feature = "http2")]
thread_local! {
    static LOWERED_HEADER_NAME_POOL: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// プールに保持するバッファ本数の上限（スレッドごと）。
/// 1 リクエストのヘッダ数の実用上限をカバーしつつ、無制限肥大を防ぐ。
#[cfg(feature = "http2")]
const LOWERED_HEADER_NAME_POOL_MAX: usize = 64;

// ====================
// HPACK エンコード出力用スクラッチプール（R3、F-165）
// ====================
//
// `HpackEncoder::encode` は 1 リクエスト（レスポンス）あたり 1〜2 回呼ばれ、従来は毎回
// 新規 `Vec<u8>` を確保していた（HEADERS 用・gRPC トレイラー用）。エンコード結果は
// 呼び出し側で `FrameEncoder::encode_headers`/`encode_headers_into` へ `&[u8]` として
// 渡されるだけで、渡し終えたら不要になる寿命の短いバッファなので、ここから
// 取り出して使い、`EncodedHeaderBlock`（`http2::hpack::encoder`）の `Drop` で
// 自動返却することで定常状態のアロケーションをゼロにする。
#[cfg(feature = "http2")]
thread_local! {
    static HPACK_ENCODE_POOL: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// プールに保持するバッファ本数の上限（スレッドごと）。
/// 1 コネクションが同時に持ちうる未フラッシュのエンコード結果数を上回る余裕を持たせる。
#[cfg(feature = "http2")]
const HPACK_ENCODE_POOL_MAX: usize = 64;

/// HPACK エンコード出力用バッファを取得（無ければ新規、空の `Vec`）。
#[cfg(feature = "http2")]
#[inline]
pub(crate) fn hpack_encode_buf_get() -> Vec<u8> {
    HPACK_ENCODE_POOL.with(|p| p.borrow_mut().pop().unwrap_or_default())
}

/// HPACK エンコード出力用バッファをプールへ返却（クリアしてから積む）。
#[cfg(feature = "http2")]
#[inline]
pub(crate) fn hpack_encode_buf_put(mut buf: Vec<u8>) {
    buf.clear();
    // B-729: `EncodedHeaderBlock` の drop から呼ばれる（スレッドの終わりの破棄の中でもあり得る）。プールが先に
    // 破棄されていたら返さずに解放する
    let _ = HPACK_ENCODE_POOL.try_with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < HPACK_ENCODE_POOL_MAX {
            pool.push(buf);
        }
    });
}

/// 小文字化ヘッダ名用の再利用バッファを取得（無ければ新規、空の `Vec`）。
#[cfg(feature = "http2")]
#[inline]
pub(crate) fn lowered_header_name_buf_get() -> Vec<u8> {
    LOWERED_HEADER_NAME_POOL.with(|p| p.borrow_mut().pop().unwrap_or_default())
}

/// 小文字化ヘッダ名用バッファをプールへ返却（クリアしてから積む）。
#[cfg(feature = "http2")]
#[inline]
pub(crate) fn lowered_header_name_buf_put(mut buf: Vec<u8>) {
    buf.clear();
    LOWERED_HEADER_NAME_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < LOWERED_HEADER_NAME_POOL_MAX {
            pool.push(buf);
        }
    });
}

// kTLS 有効時のスレッドローカル Splice パイプの checkout/return 型プール（B-16）
// splice(2) によるゼロコピー転送に使用。
//
// 旧実装は `RefCell<Option<SplicePipe>>` の `Ref` を `'static` に transmute して
// 返却しており、呼び出し側が await を跨いで `Ref` を保持したまま同一スレッドの
// 別タスクが再度 `borrow_mut()`（遅延初期化）を実行すると `BorrowMutError` panic、
// さらに同一パイプの並行 splice によるデータ混線のリスクがあった。
// 本実装は L4 パイプツール（F-40）と同じ checkout/return 方式:
// 取得時にプールから所有権ごと取り出し（借用を await 跨ぎで保持しない）、
// Drop 時に FIONREAD で空を確認できた場合のみプールへ返却する。
#[cfg(all(veil_ktls, target_os = "linux"))]
thread_local! {
    static SPLICE_PIPE_POOL: RefCell<Vec<ktls_rustls::SplicePipe>> =
        const { RefCell::new(Vec::new()) };
}

/// プールに保持するパイプ本数の上限（スレッドごと）。
/// kTLS splice 経路は 1 リクエストあたり 1 本使用するため、同時 64 リクエスト分をカバーする。
#[cfg(all(veil_ktls, target_os = "linux"))]
const SPLICE_PIPE_POOL_MAX: usize = 64;

/// プールから取得した splice パイプの RAII ガード。
///
/// 所有権ベースのため await を跨いで保持しても `RefCell` の借用は残らない。
/// Drop 時、パイプに残データが無い（FIONREAD == 0）場合のみプールへ返却する。
/// 残データがあるパイプを再利用すると次のリクエストへデータが混線するため、
/// それ以外（残データあり・ioctl 失敗・プール満杯）は破棄する（fd クローズ）。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) struct PooledSplicePipe {
    pipe: Option<ktls_rustls::SplicePipe>,
}

#[cfg(all(veil_ktls, target_os = "linux"))]
impl std::ops::Deref for PooledSplicePipe {
    type Target = ktls_rustls::SplicePipe;

    fn deref(&self) -> &Self::Target {
        // 不変条件: `pipe` は Drop まで必ず Some（take するのは drop 内のみ）
        self.pipe.as_ref().unwrap()
    }
}

#[cfg(all(veil_ktls, target_os = "linux"))]
impl Drop for PooledSplicePipe {
    fn drop(&mut self) {
        let Some(pipe) = self.pipe.take() else {
            return;
        };
        let mut pending: libc::c_int = 0;
        let ret = unsafe { libc::ioctl(pipe.read_fd(), libc::FIONREAD, &mut pending) };
        if ret != 0 || pending != 0 {
            // 残データあり or ioctl 失敗: 破棄（SplicePipe::drop が fd をクローズ）
            return;
        }
        // B-729: スレッドの終わりの破棄の中で落とされることがある。プールが先に破棄されていたら返さずに
        // 閉じる（閉包ごと `pipe` が落ち、`SplicePipe::drop` が fd を閉じる）
        let _ = SPLICE_PIPE_POOL.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < SPLICE_PIPE_POOL_MAX {
                pool.push(pipe);
            }
            // 満杯なら Drop で破棄
        });
    }
}

/// スレッドローカルプールから splice パイプを取得する（B-16: 所有権ベース）。
///
/// プールが空の場合は新規作成（`pipe2(2)`）にフォールバックする。
/// 作成に失敗した場合は `None` を返す（呼び出し側は通常転送へフォールバック）。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) fn get_splice_pipe() -> Option<PooledSplicePipe> {
    if let Some(pipe) = SPLICE_PIPE_POOL.with(|pool| pool.borrow_mut().pop()) {
        return Some(PooledSplicePipe { pipe: Some(pipe) });
    }
    match ktls_rustls::SplicePipe::new() {
        Ok(pipe) => Some(PooledSplicePipe { pipe: Some(pipe) }),
        Err(e) => {
            ftlog::warn!("Failed to create splice pipe: {}", e);
            None
        }
    }
}

// ====================
// Raw I/O ヘルパー関数（kTLS + splice 用）
// ====================
//
// 所有権ベースの I/O を使わず、
// libc::read/write を直接使用します。
// 非同期待機は TcpStream::readable()/writable() を使用。
// ====================

/// libc::read のラッパー（ノンブロッキング対応）
#[cfg(all(veil_ktls, target_os = "linux"))]
#[inline]
pub(crate) fn raw_read(fd: std::os::unix::io::RawFd, buf: &mut [u8]) -> io::Result<usize> {
    let result = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

/// libc::write のラッパー（ノンブロッキング対応）
#[cfg(all(veil_ktls, target_os = "linux"))]
#[inline]
pub(crate) fn raw_write(fd: std::os::unix::io::RawFd, buf: &[u8]) -> io::Result<usize> {
    let result = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

/// 非同期 raw read（TcpStream から FD 経由で読み取り）
///
/// libc::read を直接使用。
/// WouldBlock の場合は readable() で待機してリトライ。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) async fn async_raw_read(stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();

    loop {
        match raw_read(fd, buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // 読み取り可能になるまで待機
                stream.readable().await?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// 非同期 raw write（TcpStream へ FD 経由で書き込み）
///
/// libc::write を直接使用。
/// WouldBlock の場合は writable() で待機してリトライ。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) async fn async_raw_write(stream: &TcpStream, buf: &[u8]) -> io::Result<usize> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut written = 0;

    while written < buf.len() {
        match raw_write(fd, &buf[written..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0")),
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // 書き込み可能になるまで待機
                stream.writable().await?;
            }
            Err(e) => return Err(e),
        }
    }

    Ok(written)
}

/// 非同期 raw write all（全バイト書き込み完了まで）
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) async fn async_raw_write_all(stream: &TcpStream, buf: &[u8]) -> io::Result<()> {
    let written = async_raw_write(stream, buf).await?;
    if written < buf.len() {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "failed to write all bytes",
        ))
    } else {
        Ok(())
    }
}

/// 本文の直前のヘッダを `MSG_MORE` 付きの send(2) で全部書く（平文のソケット専用）。
///
/// 続けて `sendfile(2)`・`splice(2)` で送る本文の最初のセグメントとカーネルがまとめる（ヘッダだけの小さい
/// セグメントを先に出さない）。最後の本文の送信が `MORE` 無しなので、保留はそこで解ける。kTLS のソケットには
/// 使わない（`MSG_MORE` の後の最終レコードが保留されたままになる。B-25）。
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) async fn async_raw_send_more_all(stream: &TcpStream, buf: &[u8]) -> io::Result<()> {
    async_raw_send_all(stream, buf, true).await
}

/// `buf` を send(2) で全部書く（`more` なら `MSG_MORE`）。kTLS のソケットへの平文の send はカーネルが暗号化する
/// （kTLS には `more = false` で使う。B-25）
#[cfg(all(veil_ktls, target_os = "linux"))]
pub(crate) async fn async_raw_send_all(
    stream: &TcpStream,
    buf: &[u8],
    more: bool,
) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let flags = if more {
        libc::MSG_MORE | libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT
    } else {
        libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT
    };
    let fd = stream.as_raw_fd();
    let mut sent = 0;
    while sent < buf.len() {
        let rest = &buf[sent..];
        // SAFETY: fd は stream が生きている間有効で、rest は呼び出しの間だけ読まれる。
        let r = unsafe { libc::send(fd, rest.as_ptr() as *const libc::c_void, rest.len(), flags) };
        if r > 0 {
            sent += r as usize;
            continue;
        }
        if r == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "send returned 0"));
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::WouldBlock => stream.writable().await?,
            io::ErrorKind::Interrupted => {}
            _ => return Err(e),
        }
    }
    Ok(())
}

// ====================
// バッファプール（パフォーマンス最適化版）
// ====================
//
// 注意: バッファプールによりアロケーションコストを削減していますが、
// Arc<Vec<u8>>からのコピーは避けられないケースがあります。
// bytes クレートを活用することでゼロコピー化を進める計画（F-26）。
//
// ## パフォーマンス最適化: ゼロ埋め削除
//
// バッファの再利用時にゼロ埋め（memset）を行わず、`set_len()` のみを使用。
// これにより64KB × N回のmemsetコストを完全に削除しています。
//
// ## セキュリティ保証（SafeReadBuffer による型レベル保護）
//
// SafeReadBuffer ラッパーにより、未初期化メモリへのアクセスを
// 型システムで防止しています。
//
// - `as_valid_slice()` は読み込まれたデータのみを返す
// - `buf.len()` の誤用によるセキュリティリスクを排除
// - Heartbleed類似の脆弱性を構造的に防止
//
// ====================

thread_local! {
    /// スレッドローカルバッファプール
    ///
    /// 内部では Vec<u8> を保持し、取得時に SafeReadBuffer でラップします。
    /// これにより、既存のメモリ効率を維持しながら型安全性を向上させています。
    ///
    /// B-101: 起動時の事前確保（以前は 64KB × 32 本 = 2MB/スレッド）はやめ、必要になった
    /// ときに確保する。保持上限は [`BUF_POOL_CAP`]。
    pub(crate) static BUF_POOL: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

// ====================
// HTTP/1.1 の要求蓄積バッファのプール（B-101）
// ====================

/// プールに保持する蓄積バッファの上限数（スレッドごと）。
const ACCUM_BUF_POOL_CAP: usize = 64;

/// 蓄積バッファの初期容量。典型的な要求ヘッダ（数百 B〜数 KB）が収まる 8KB にし、
/// 同時接続あたりの常駐量を抑える（大きな要求は `extend_from_slice` が伸ばす。B-101）。
const ACCUM_BUF_INIT: usize = 8 * 1024;

thread_local! {
    /// B-101: HTTP/1.1 の要求蓄積バッファ（`handle_requests` の `accumulated`）のプール。
    ///
    /// **不変条件**: プール内の `BytesMut` は `len() == 0` かつ一意所有（`try_reclaim` 済み）。
    /// 前の要求のヘッダを切り出した `Bytes` がまだ生きている確保は戻さない（`body_buf_put`
    /// と同じ規則。生存中の `Bytes` が指す領域を次の要求が上書きする事故を構造的に防ぐ）。
    static ACCUM_BUF_POOL: RefCell<Vec<bytes::BytesMut>> = const { RefCell::new(Vec::new()) };
}

/// 蓄積バッファを借りる（空き容量は最低 `ACCUM_BUF_INIT`）。
#[inline]
pub(crate) fn accum_buf_get() -> bytes::BytesMut {
    ACCUM_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(|| bytes::BytesMut::with_capacity(ACCUM_BUF_INIT))
}

/// 蓄積バッファを返す（空かつ一意所有のものだけ。それ以外は drop）。
#[inline]
pub(crate) fn accum_buf_put(mut buf: bytes::BytesMut) {
    // 大きな要求で伸びた確保はプールに残さない（常駐量を初期容量に揃える）
    if !buf.is_empty() || buf.capacity() > BUF_SIZE {
        return;
    }
    ACCUM_BUF_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < ACCUM_BUF_POOL_CAP && buf.try_reclaim(ACCUM_BUF_INIT) {
            pool.push(buf);
        }
    });
}

/// 安全なバッファ取得ヘルパー
///
/// プールから SafeReadBuffer を取得します。
/// 取得されたバッファは valid_len = 0 で初期化されており、
/// io_uring読み込み完了後に set_valid_len() で有効長を設定します。
///
/// # 使用例
///
/// ```rust,ignore
/// let read_buf = buf_get();
/// let (res, mut returned_buf) = stream.read(read_buf).await;
/// if let Ok(n) = res {
///     returned_buf.set_valid_len(n);
///     // 安全なアクセス：有効データのみが返される
///     accumulated.extend_from_slice(returned_buf.as_valid_slice());
/// }
/// buf_put(returned_buf);
/// ```
#[inline(always)]
pub(crate) fn buf_get() -> SafeReadBuffer {
    BUF_POOL.with(|p| {
        p.borrow_mut()
            .pop()
            .map(|v| SafeReadBuffer::from_vec(v, BUF_SIZE))
            .unwrap_or_else(|| SafeReadBuffer::new(BUF_SIZE))
    })
}

/// バッファ返却ヘルパー（SafeReadBuffer版）
///
/// SafeReadBuffer をプールに返却します。
/// 内部の `Vec<u8>` を取り出してプールに格納します。
///
/// # セキュリティ
///
/// 返却されたバッファは次回取得時に SafeReadBuffer でラップされるため、
/// 以前のデータが漏洩することはありません（valid_len = 0 で初期化）。
#[inline(always)]
pub(crate) fn buf_put(buf: SafeReadBuffer) {
    buf_put_vec(buf.into_pool_vec());
}

/// バッファ返却ヘルパー（`Vec<u8>` 版、書き込み後の返却用）
///
/// 書き込み操作で使用された `Vec<u8>` をプールに返却します。
/// 主に `into_truncated()` 後の書き込み完了時に使用されます。
#[inline(always)]
#[allow(clippy::uninit_vec)]
pub(crate) fn buf_put_vec(mut buf: Vec<u8>) {
    // B-729: drop（`proxy::h2` の `PooledBuf`）からも呼ばれ、スレッドの終わりの破棄の中で呼ばれることがある。プールが
    // 先に破棄されていたら返さずに解放する（閉包ごと `buf` が落ちる）
    let _ = BUF_POOL.try_with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < BUF_POOL_CAP {
            // バッファの容量が十分であることを確認
            if buf.capacity() >= BUF_SIZE {
                // SAFETY:
                // - capacity() >= BUF_SIZE を事前に確認済み
                // - 次回取得時は SafeReadBuffer でラップされる
                unsafe {
                    buf.set_len(BUF_SIZE);
                }
            } else {
                // 容量が足りない場合は新規作成（通常は発生しない）
                buf = Vec::with_capacity(BUF_SIZE);
                unsafe {
                    buf.set_len(BUF_SIZE);
                }
            }
            pool.push(buf);
        }
    });
}

// ====================
// ボディチャンク用プール済み BytesMut（F-165 R4）
// ====================
//
// バックエンドから読み取ったレスポンスボディを、参照カウント共有の `Bytes` として
// クライアント側チャンネルへゼロコピーで受け渡すためのスレッドローカルプール。
// 読み込み先はプール済み `BytesMut` の空き容量（spare capacity）そのもので、
// `split_to(n).freeze()` で切り出した `Bytes` は元のヒープ確保を参照カウントで
// 共有する（memcpy なし）。従来は読み込みのたびに `Bytes::copy_from_slice` で
// 新規 malloc + memcpy していた（54KB ボディで最大 ~54KB/req、F-165 実測 61KB/req
// の大半）分を消す。`BUF_SIZE`（`SafeReadBuffer` 用の読み込みチャンクサイズ）と
// 同じ値を使う。

/// ボディ読み込み用チャンクサイズ。`SafeReadBuffer` 用の [`BUF_SIZE`] と揃える。
///
/// 利用箇所（`proxy.rs` の H2C ボディ中継）が `http2` feature 限定のため、
/// このプール一式も同じ feature でのみコンパイルする。
#[cfg(feature = "http2")]
pub(crate) const BODY_CHUNK_SIZE: usize = BUF_SIZE;

/// プールに保持する `BytesMut` の上限数（`BUF_POOL` と同じ考え方）。
#[cfg(feature = "http2")]
const BODY_BUF_POOL_CAP: usize = 32;

#[cfg(feature = "http2")]
thread_local! {
    /// ボディチャンク用スレッドローカルプール。
    ///
    /// **不変条件**: プールに入っている `BytesMut` は必ず `len() == 0` かつ
    /// `capacity() >= BODY_CHUNK_SIZE`（`body_buf_put` がこの条件を満たすものだけ
    /// push する）。この不変条件により、`body_buf_get()` で取り出した直後の
    /// バッファには前のリクエストの残留データが一切含まれない。
    static BODY_BUF_POOL: RefCell<Vec<bytes::BytesMut>> = const { RefCell::new(Vec::new()) };
}

/// プールからボディ読み込み用 `BytesMut` を取得する。
///
/// 返される `BytesMut` は `len() == 0`、空き容量は最低 `BODY_CHUNK_SIZE`。
/// 呼び出し側はこの空き容量（`IoBufMut` 経由で `AsyncReadRent::read` に直接渡す）
/// へ読み込み、`split_to(n).freeze()` で読み込んだ範囲だけをゼロコピーで
/// 切り出して使う。
#[cfg(feature = "http2")]
#[inline(always)]
pub(crate) fn body_buf_get() -> bytes::BytesMut {
    let mut buf = BODY_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(|| bytes::BytesMut::with_capacity(BODY_CHUNK_SIZE));
    // 防御的措置: プール由来のバッファは body_buf_put の不変条件により常に
    // capacity() >= BODY_CHUNK_SIZE のはずだが、万一小さい場合のみ確保し直す。
    if buf.capacity() - buf.len() < BODY_CHUNK_SIZE {
        buf.reserve(BODY_CHUNK_SIZE);
    }
    buf
}

/// ボディ読み込み用 `BytesMut` をプールへ返却する。
///
/// # 回収ルール（安全性の核心）
///
/// `split_to(n).freeze()` で切り出した `Bytes` チャンクをレスポンス側の
/// チャンネル（クライアントへの書き込みが完了するまで）がまだ保持している間、
/// `buf`（残り部分）は内部ヒープ確保をそのチャンクと参照カウントで共有している。
/// このとき `buf` をそのままプールへ戻し、次のリクエストが空き容量へ書き込んで
/// しまうと、まだ生存している他リクエストの `Bytes` チャンクが指すメモリを
/// 書き換えてしまう（別リクエストのボディが混入する Heartbleed 類似の事故）。
///
/// これを防ぐため、次の 2 条件を **両方** 満たすときだけプールへ戻す。
/// 満たさない場合は drop する（最後の参照が落ちたときに確保が解放される）。
///
/// 1. `buf.is_empty()`（`len() == 0`）— 呼び出し側は読み込んだ範囲を必ず
///    `split_to` で切り出してから返却する契約なので、通常は常に真。万一
///    残留データがある場合（content-length を超えて読み込んだ余剰データ等）は
///    次回利用への意図しない持ち越しを避けるため drop する。
/// 2. `buf.try_reclaim(BODY_CHUNK_SIZE)` が `true` — `bytes` クレート自身が
///    「追加容量を割り当てなしで確保できるか」を内部の共有状態（一意所有か
///    どうか）で判定する。他の `Bytes`/`BytesMut` が同じ確保をまだ参照して
///    いれば `false` を返す。**この判定を bytes クレートに委譲することで、
///    生存中のチャンクが指す領域を誤って上書きする経路を構造的に排除する**
///    （自前で参照カウントや所有権を追跡する必要がない）。
#[cfg(feature = "http2")]
#[inline(always)]
pub(crate) fn body_buf_put(mut buf: bytes::BytesMut) {
    if !buf.is_empty() {
        return;
    }
    BODY_BUF_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < BODY_BUF_POOL_CAP && buf.try_reclaim(BODY_CHUNK_SIZE) {
            pool.push(buf);
        }
    });
}

#[cfg(all(test, feature = "http2"))]
mod body_buf_pool_tests {
    use super::*;
    use bytes::Buf;

    // 各テストは独立スレッドで実行されるため thread_local プールは常に空から始まる。

    #[test]
    fn get_returns_empty_buffer_with_min_capacity() {
        let buf = body_buf_get();
        assert!(buf.is_empty());
        assert!(buf.capacity() >= BODY_CHUNK_SIZE);
    }

    #[test]
    fn put_then_get_reuses_the_same_allocation() {
        let mut buf = body_buf_get();
        // 確保の先頭アドレス（`split_to` で読み出し位置が進む前）を控える。
        // `try_reclaim` は生存参照が無いときに読み出し位置を確保の先頭へ巻き戻して
        // 空き容量を復元するため、再利用後のポインタは **split 後の位置ではなく
        // 確保の先頭** と一致する。
        let alloc_base = buf.as_ptr();
        buf.extend_from_slice(b"hello");
        let chunk = buf.split_to(5).freeze();
        drop(chunk); // 参照を先に手放し、一意所有に戻す。
        let ptr_before = alloc_base;
        body_buf_put(buf);

        let reused = body_buf_get();
        // 同じヒープ確保が再利用される（try_reclaim がインプレースで空き容量を
        // 復元し、新規 malloc が発生しない）ことをポインタ一致で確認する。
        assert_eq!(reused.as_ptr(), ptr_before);
        assert!(reused.is_empty());
        assert!(reused.capacity() >= BODY_CHUNK_SIZE);
    }

    #[test]
    fn buffer_with_live_reference_is_not_recycled_into_pool() {
        // 危険なケース: split_to().freeze() した Bytes チャンクがまだ生存している
        // 状態で残りの BytesMut を返却しても、プールへは戻らない（drop される）
        // ことを検証する。戻ってしまうと、次のリクエストがこのチャンクの
        // メモリ領域と隣接した空き容量へ書き込み、生存中のチャンクの内容が
        // 破壊されるリスクがある不変条件違反になる。
        BODY_BUF_POOL.with(|p| p.borrow_mut().clear()); // 他テストの残留を排除。

        let mut buf = body_buf_get();
        buf.extend_from_slice(b"live-chunk");
        let live_chunk = buf.split_to(10).freeze(); // まだ drop しない。

        body_buf_put(buf); // buf 側は is_empty() だが、live_chunk が参照を保持中。

        // プールが空のまま（recycle されなかった）ことを直接確認する。
        // 戻ってしまうと、次のリクエストがこのチャンクの確保と隣接した空き容量へ
        // 書き込み、生存中の live_chunk の内容を破壊しうる不変条件違反になる。
        let pool_len = BODY_BUF_POOL.with(|p| p.borrow().len());
        assert_eq!(pool_len, 0, "共有中の BytesMut はプールへ戻ってはならない");

        // live_chunk の内容が破壊されていないことを確認する（本テストの本題）。
        assert_eq!(&live_chunk[..], b"live-chunk");

        // remaining() は Buf トレイト経由。live_chunk が正しい範囲を指していることの
        // 追加確認。
        assert_eq!(live_chunk.remaining(), 10);

        drop(live_chunk); // 最後の参照を落としてから次のテストへ影響を残さない。
    }
}

// ====================
// リクエスト構築用バッファプール（メモリ割り当て最適化）
// ====================
//
// リクエスト構築時の動的メモリ割り当てを削減するため、
// スレッドローカルなバッファプールを使用します。
// ====================

/// リクエスト構築用バッファサイズ
pub(crate) const REQUEST_BUF_SIZE: usize = 1024;
/// 大容量リクエスト用バッファサイズ
pub(crate) const LARGE_REQUEST_BUF_SIZE: usize = 4096;

// ====================
// バッファプール設定（config.toml対応）
// ====================

/// バッファプール設定
///
/// スレッドローカルバッファプールの設定。
/// 起動時に事前確保され、リクエスト処理中のメモリ割り当てを削減します。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BufferPoolConfig {
    /// 読み込みバッファサイズ（バイト）
    /// デフォルト: 65536 (64KB)
    pub read_buffer_size: usize,

    /// 読み込みバッファ初期プール数
    /// デフォルト: 32
    pub initial_read_buffers: usize,

    /// 読み込みバッファ最大プール数
    /// デフォルト: 128
    pub max_read_buffers: usize,

    /// リクエスト構築バッファサイズ（バイト）
    /// デフォルト: 1024 (1KB)
    pub request_buffer_size: usize,

    /// リクエスト構築バッファ初期プール数
    /// デフォルト: 16
    pub initial_request_buffers: usize,

    /// 大容量リクエストバッファサイズ（バイト）
    /// デフォルト: 4096 (4KB)
    pub large_request_buffer_size: usize,
}

impl Default for BufferPoolConfig {
    fn default() -> Self {
        Self {
            read_buffer_size: BUF_SIZE,
            initial_read_buffers: 32,
            max_read_buffers: 128,
            request_buffer_size: REQUEST_BUF_SIZE,
            initial_request_buffers: 16,
            large_request_buffer_size: LARGE_REQUEST_BUF_SIZE,
        }
    }
}

// ====================
// グローバルバッファプール設定
// ====================
//
// 設定ファイルから読み込んだバッファプール設定を保持し、
// 各バッファ取得関数から参照します。

/// グローバルバッファプール設定（起動時に一度だけ設定）
pub(crate) static BUFFER_POOL_CONFIG: std::sync::OnceLock<BufferPoolConfig> =
    std::sync::OnceLock::new();

/// バッファプール設定を初期化
#[inline]
pub(crate) fn init_buffer_pool_config(config: BufferPoolConfig) {
    let _ = BUFFER_POOL_CONFIG.set(config);
}

/// バッファプール設定を取得（未初期化時はデフォルト値）
#[inline]
pub(crate) fn get_buffer_pool_config() -> &'static BufferPoolConfig {
    static DEFAULT_CONFIG: std::sync::OnceLock<BufferPoolConfig> = std::sync::OnceLock::new();
    BUFFER_POOL_CONFIG
        .get()
        .unwrap_or_else(|| DEFAULT_CONFIG.get_or_init(BufferPoolConfig::default))
}

thread_local! {
    /// リクエスト構築用バッファプール（1KB × 16）
    pub(crate) static REQUEST_BUF_POOL: RefCell<Vec<Vec<u8>>> = RefCell::new(
        (0..16).map(|_| Vec::with_capacity(REQUEST_BUF_SIZE)).collect()
    );

    /// 大容量リクエスト用バッファプール（4KB × 4）
    pub(crate) static LARGE_REQUEST_BUF_POOL: RefCell<Vec<Vec<u8>>> = RefCell::new(
        (0..4).map(|_| Vec::with_capacity(LARGE_REQUEST_BUF_SIZE)).collect()
    );

}

/// リクエスト構築用バッファを取得
#[inline]
pub(crate) fn request_buf_get(size_hint: usize) -> Vec<u8> {
    let config = get_buffer_pool_config();
    if size_hint <= config.request_buffer_size {
        REQUEST_BUF_POOL.with(|p| {
            p.borrow_mut()
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(config.request_buffer_size))
        })
    } else {
        LARGE_REQUEST_BUF_POOL.with(|p| {
            p.borrow_mut()
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(config.large_request_buffer_size))
        })
    }
}

/// リクエスト構築用バッファを返却
#[inline]
pub(crate) fn request_buf_put(mut buf: Vec<u8>) {
    buf.clear();
    let config = get_buffer_pool_config();
    let capacity = buf.capacity();
    if capacity == config.request_buffer_size {
        REQUEST_BUF_POOL.with(|p| {
            let mut pool = p.borrow_mut();
            if pool.len() < 32 {
                pool.push(buf);
            }
        });
    } else if capacity == config.large_request_buffer_size {
        LARGE_REQUEST_BUF_POOL.with(|p| {
            let mut pool = p.borrow_mut();
            if pool.len() < 8 {
                pool.push(buf);
            }
        });
    }
}

// ====================
// Serverヘッダー設定（ゼロアロケーション設計）
// ====================
//
// Serverヘッダーの値を起動時/リロード時に設定し、
// リクエスト処理中はゼロアロケーションで参照します。
// Guard方式により、リロード中も安全に値を参照できます。
// ====================

/// Serverヘッダー値（起動時/リロード時に更新）
///
/// F-166/F-165(B-2): 値本体を `Bytes` で保持する。ホットパス（`h2_base_headers`）は
/// `Arc<Bytes>` を `ArcSwap` 越しに読んで **参照カウント clone のみ**で `Bytes` を
/// 取り出せる（ヒープ確保ゼロ）。起動時/リロード時（コールドパス）のみ `Vec<u8>` から
/// `Bytes::from` で 1 回変換する。
pub(crate) static SERVER_HEADER_VALUE: Lazy<arc_swap::ArcSwap<Bytes>> =
    Lazy::new(|| arc_swap::ArcSwap::from(Arc::new(Bytes::new())));

/// Serverヘッダー有効フラグ
pub(crate) static SERVER_HEADER_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Serverヘッダー設定を安全に取得
///
/// Guardを返すことで、値がリクエスト処理中に無効化されないことを保証。
/// Guardはスコープを抜けるまでArcを保持し続ける。
#[inline]
pub fn get_server_header_guard() -> Option<ServerHeaderGuard> {
    if SERVER_HEADER_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
        let guard = SERVER_HEADER_VALUE.load();
        if !guard.is_empty() {
            Some(ServerHeaderGuard { guard })
        } else {
            None
        }
    } else {
        None
    }
}

/// Serverヘッダー値を保持するGuard
///
/// このGuardがスコープ内にある限り、ヘッダー値は有効。
pub struct ServerHeaderGuard {
    pub(crate) guard: arc_swap::Guard<Arc<Bytes>>,
}

impl ServerHeaderGuard {
    /// ヘッダータプルとして取得（ゼロコピー）
    #[inline]
    pub fn as_header(&self) -> (&'static [u8], &[u8]) {
        (b"server", self.guard.as_ref())
    }

    /// 値のスライスとして取得
    #[inline]
    pub fn value(&self) -> &[u8] {
        self.guard.as_ref()
    }

    /// 値を `Bytes` として取得（参照カウント clone のみ、ヒープ確保なし。F-166）。スレッドの写しを返す（F-321）
    #[inline]
    pub fn value_bytes(&self) -> Bytes {
        local_value(&LOCAL_SERVER_HEADER_VALUE, &self.guard)
    }
}

/// スレッドごとの値の写し（F-321）。要求ごとに全ワーカー共有の `Bytes` を複製すると、参照カウントの行を全ワーカーが
/// 奪い合う。元の `Arc` を持っておくので、値が差し替わるまで同じ番地が別の値に使い回されることはない
struct LocalValue {
    src: Option<Arc<Bytes>>,
    local: Bytes,
}

thread_local! {
    static LOCAL_SERVER_HEADER_VALUE: RefCell<LocalValue> =
        const { RefCell::new(LocalValue { src: None, local: Bytes::new() }) };
    static LOCAL_ALT_SVC_VALUE: RefCell<LocalValue> =
        const { RefCell::new(LocalValue { src: None, local: Bytes::new() }) };
}

/// `cur`（共有の値）のスレッドの写し（値が差し替わったら写し直す）
#[inline]
fn local_value(
    cell: &'static std::thread::LocalKey<RefCell<LocalValue>>,
    cur: &Arc<Bytes>,
) -> Bytes {
    cell.with(|c| {
        let mut c = c.borrow_mut();
        if !c.src.as_ref().is_some_and(|s| Arc::ptr_eq(s, cur)) {
            c.local = Bytes::copy_from_slice(cur);
            c.src = Some(Arc::clone(cur));
        }
        c.local.clone()
    })
}

/// Serverヘッダー設定を初期化
pub(crate) fn init_server_header(enabled: bool, value: &str) {
    // 値を先に設定（順序重要: リロード時の競争状態防止）
    if !value.is_empty() {
        let value_bytes = Arc::new(Bytes::from(value.as_bytes().to_vec()));
        SERVER_HEADER_VALUE.store(value_bytes);
    }

    // 有効フラグを最後に設定（Release/Acquire順序で同期）
    SERVER_HEADER_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);

    info!(
        "Server header: {} (value: {:?})",
        if enabled { "enabled" } else { "disabled" },
        if enabled { value } else { "" }
    );
}

// ====================
// Alt-Svc ヘッダー（HTTP/3 広告、F-94）
// ====================
//
// `[http3] enabled` 時に HTTP/1.1 / HTTP/2 応答へ `Alt-Svc: h3=":port"; ma=...`
// を付与し、ブラウザ等クライアントが HTTP/3 へアップグレードできるようにする。
// Server ヘッダーと同じく ArcSwap + AtomicBool でホットパスのゼロコピー参照を実現。

/// Alt-Svc ヘッダー値（起動時/リロード時に更新）
///
/// F-166/F-165(B-2): Server ヘッダーと同様に `Bytes` で保持し、ホットパスは
/// 参照カウント clone のみで値を取得する（ヒープ確保ゼロ）。
pub(crate) static ALT_SVC_VALUE: Lazy<arc_swap::ArcSwap<Bytes>> =
    Lazy::new(|| arc_swap::ArcSwap::from(Arc::new(Bytes::new())));

/// Alt-Svc ヘッダー有効フラグ
pub(crate) static ALT_SVC_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Alt-Svc 設定を安全に取得（Guard でリクエスト処理中の無効化を防ぐ）
#[inline]
pub fn get_alt_svc_guard() -> Option<AltSvcGuard> {
    if ALT_SVC_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
        let guard = ALT_SVC_VALUE.load();
        if !guard.is_empty() {
            Some(AltSvcGuard { guard })
        } else {
            None
        }
    } else {
        None
    }
}

/// Alt-Svc 値を保持する Guard
pub struct AltSvcGuard {
    pub(crate) guard: arc_swap::Guard<Arc<Bytes>>,
}

impl AltSvcGuard {
    /// ヘッダータプルとして取得（ゼロコピー）。名前は小文字（HTTP/2/HPACK 向け）。
    #[inline]
    pub fn as_header(&self) -> (&'static [u8], &[u8]) {
        (b"alt-svc", self.guard.as_ref())
    }

    /// 値のスライスとして取得
    #[inline]
    pub fn value(&self) -> &[u8] {
        self.guard.as_ref()
    }

    /// 値を `Bytes` として取得（参照カウント clone のみ、ヒープ確保なし。F-166）。スレッドの写しを返す（F-321）
    #[inline]
    pub fn value_bytes(&self) -> Bytes {
        local_value(&LOCAL_ALT_SVC_VALUE, &self.guard)
    }
}

/// Alt-Svc 設定を初期化
///
/// * `enabled` - 広告を有効にするか（通常は `[http3] enabled` と連動）
/// * `value` - ヘッダー値全文（例: `h3=":8443"; ma=86400`）。空なら無効扱い
pub(crate) fn init_alt_svc(enabled: bool, value: &str) {
    if !value.is_empty() {
        ALT_SVC_VALUE.store(Arc::new(Bytes::from(value.as_bytes().to_vec())));
    } else {
        ALT_SVC_VALUE.store(Arc::new(Bytes::new()));
    }
    let effective = enabled && !value.is_empty();
    ALT_SVC_ENABLED.store(effective, std::sync::atomic::Ordering::Release);
    info!(
        "Alt-Svc header: {} (value: {:?})",
        if effective { "enabled" } else { "disabled" },
        if effective { value } else { "" }
    );
}

// ====================
// Via ヘッダー（B-484）
// ====================
//
// `[performance] via_header_enabled` の `Via: <受けたプロトコルの版> <via_header_hostname>`（RFC 9110 §7.6.3）を
// 上流への要求に付ける。Server ヘッダーと同じく起動時・リロード時に値を作り、要求ごとには設定を読まない
// （`CURRENT_CONFIG.load()` は 1 回で 100 命令を超える。F-297）。無効なら要求ごとの費用はアトミックの読み 1 回。

/// 要求を受けたプロトコル（`Via` の received-protocol）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViaProto {
    Http11 = 0,
    #[cfg(feature = "http2")]
    Http2 = 1,
    #[cfg(feature = "http3")]
    Http3 = 2,
}

/// `Via` の値（[`ViaProto`] の順に `1.1 <host>`・`2 <host>`・`3 <host>`）
static VIA_VALUES: Lazy<arc_swap::ArcSwap<[Bytes; 3]>> =
    Lazy::new(|| arc_swap::ArcSwap::from_pointee(Default::default()));

/// `Via` を付けるか
static VIA_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `Via` の設定を反映する（起動時・リロード時。`hostname` は検証済み）
pub(crate) fn init_via_header(enabled: bool, hostname: &str) {
    let v = |version: &str| Bytes::from(format!("{version} {hostname}"));
    VIA_VALUES.store(Arc::new([v("1.1"), v("2"), v("3")]));
    VIA_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
}

/// 上流への要求に付ける `Via` の値（無効なら `None`。有効なときは参照カウントの加算だけ）
#[inline]
pub(crate) fn via_header_value(proto: ViaProto) -> Option<Bytes> {
    if !VIA_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    Some(VIA_VALUES.load()[proto as usize].clone())
}

// ====================
// 読み込みの途中の自分の見出し（B-682）
// ====================
//
// 設定の読み込みは `Server`・`Via`・`Alt-Svc` を、失敗し得る段（ルートの解決・Wasm のエンジンの作り直し）を通った後で
// プロセス全体へ反映する（断られたリロードの値を残さない）。ルートの解決は、固定応答（`type = "Respond"`・フォルト・
// CORS・JWT の応答）の HTTP/1.1 の応答全体を作るときに `Server`・`Alt-Svc` を読む（B-271）ので、その間だけ読み込みの
// スレッドに、まだ反映していない値を見せる（`trust_store::PendingGuard` と同じ形。F-259）。見るのは読み込みの間の固定応答の
// 組み立てだけで、要求の経路は反映済みの値を読む（要求ごとの費用は変わらない）。`Via` は読み込みが読まない。

/// 読み込みのスレッドに見せる、まだ反映していない値（`None` は付けない）
struct LoadingOwnHeaders {
    server: Option<Bytes>,
    alt_svc: Option<Bytes>,
}

thread_local! {
    static LOADING_OWN_HEADERS: RefCell<Option<LoadingOwnHeaders>> = const { RefCell::new(None) };
}

/// 設定の読み込みの間（このスレッドだけ）、固定応答の組み立てに読み込んだ `Server`・`Alt-Svc` を見せる（B-682）。
/// 落とすと見せるのをやめる（読み込みの誤り・panic でも）
pub(crate) struct LoadingOwnHeadersGuard(());

impl LoadingOwnHeadersGuard {
    /// 値の決め方は [`init_server_header`]・[`init_alt_svc`] と同じ（有効で値が空の `Server` は前の値を使い続ける）
    pub(crate) fn new(
        server_enabled: bool,
        server_value: &str,
        alt_svc_enabled: bool,
        alt_svc_value: &str,
    ) -> Self {
        let server = if !server_enabled {
            None
        } else if server_value.is_empty() {
            Some(SERVER_HEADER_VALUE.load_full())
                .filter(|v| !v.is_empty())
                .map(|v| (*v).clone())
        } else {
            Some(Bytes::copy_from_slice(server_value.as_bytes()))
        };
        let alt_svc = (alt_svc_enabled && !alt_svc_value.is_empty())
            .then(|| Bytes::copy_from_slice(alt_svc_value.as_bytes()));
        LOADING_OWN_HEADERS.with(|c| *c.borrow_mut() = Some(LoadingOwnHeaders { server, alt_svc }));
        LoadingOwnHeadersGuard(())
    }
}

impl Drop for LoadingOwnHeadersGuard {
    fn drop(&mut self) {
        LOADING_OWN_HEADERS.with(|c| *c.borrow_mut() = None);
    }
}

/// 固定応答（設定の読み込みで作る HTTP/1.1 の応答全体）へ自分の `Server` 行（`server` のとき）と `Alt-Svc` 行
/// （`alt_svc` のとき）を足す（B-271）。読み込みの途中なら読み込んだ値、そうでなければ反映済みの値（B-682）
pub(crate) fn append_fixed_response_own_lines(buf: &mut Vec<u8>, server: bool, alt_svc: bool) {
    let line = |buf: &mut Vec<u8>, name: &[u8], value: &Option<Bytes>| {
        if let Some(v) = value {
            buf.extend_from_slice(name);
            buf.extend_from_slice(v);
            buf.extend_from_slice(b"\r\n");
        }
    };
    let shown = LOADING_OWN_HEADERS.with(|c| {
        let c = c.borrow();
        let l = c.as_ref()?;
        if server {
            line(buf, b"Server: ", &l.server);
        }
        if alt_svc {
            line(buf, b"Alt-Svc: ", &l.alt_svc);
        }
        Some(())
    });
    if shown.is_none() {
        if server {
            append_server_header_line(buf);
        }
        if alt_svc {
            append_alt_svc_header_line(buf);
        }
    }
}

/// HTTP/3 リッスンアドレスから標準的な Alt-Svc 値を構築する（コールドパス）。
///
/// `listen` 例: `"127.0.0.1:8443"` / `"[::]:443"` / `"0.0.0.0:443"`
/// → `h3=":8443"; ma=86400`（ホスト省略のポート広告。RFC 7838 / RFC 9114）
pub fn build_alt_svc_value(listen: &str, ma_secs: u64) -> String {
    let port = parse_listen_port(listen).unwrap_or(443);
    format!("h3=\":{}\"; ma={}", port, ma_secs)
}

/// HTTP/1.1 応答バッファへ `Alt-Svc: ...\r\n` を追記（有効時のみ、値はゼロコピー）。
#[inline]
pub fn append_alt_svc_header_line(buf: &mut Vec<u8>) {
    if let Some(g) = get_alt_svc_guard() {
        buf.extend_from_slice(b"Alt-Svc: ");
        buf.extend_from_slice(g.value());
        buf.extend_from_slice(b"\r\n");
    }
}

/// ルートの応答ヘッダの方針を見て自分の `Server` 行を足す（`remove_response_headers` に `Server` があれば足さず
/// `true` を返す＝上流の `Server` も落とす）。HTTP/2・HTTP/3・静的配信と同じ扱い。
#[inline]
pub fn append_own_server_line(buf: &mut Vec<u8>, security: &crate::config::SecurityConfig) -> bool {
    if !security.remove_response_headers.is_empty() && security.removes_response_header(b"server") {
        return true;
    }
    append_server_header_line(buf)
}

/// ルートの応答ヘッダの方針を見て `Alt-Svc` 行を足す（`remove_response_headers` に `Alt-Svc` があれば足さない）
#[inline]
pub fn append_own_alt_svc_line(buf: &mut Vec<u8>, security: &crate::config::SecurityConfig) {
    if !security.remove_response_headers.is_empty() && security.removes_response_header(b"alt-svc")
    {
        return;
    }
    append_alt_svc_header_line(buf);
}

/// HTTP/1.1 応答バッファへ `Server: ...\r\n` を追記（`[server] server_header_enabled` のときだけ。B-271）。
/// 追記したら `true`（呼び出し側は上流の `Server` を落とす。HTTP/2・HTTP/3 と同じ）。
#[inline]
pub fn append_server_header_line(buf: &mut Vec<u8>) -> bool {
    match get_server_header_guard() {
        Some(g) => {
            buf.extend_from_slice(b"Server: ");
            buf.extend_from_slice(g.value());
            buf.extend_from_slice(b"\r\n");
            true
        }
        None => false,
    }
}

/// `host:port` / `[ipv6]:port` からポートを抽出（失敗時 None）
fn parse_listen_port(listen: &str) -> Option<u16> {
    let s = listen.trim();
    if let Some(bracket_end) = s.rfind(']') {
        // [ipv6]:port
        let rest = s.get(bracket_end + 1..)?;
        let port_str = rest.strip_prefix(':')?;
        return port_str.parse().ok();
    }
    // host:port
    let port_str = s.rsplit_once(':')?.1;
    port_str.parse().ok()
}

#[cfg(test)]
mod alt_svc_tests {
    use super::*;

    #[test]
    fn build_alt_svc_value_ipv4() {
        assert_eq!(
            build_alt_svc_value("127.0.0.1:8443", 86400),
            "h3=\":8443\"; ma=86400"
        );
    }

    #[test]
    fn build_alt_svc_value_default_port() {
        assert_eq!(
            build_alt_svc_value("0.0.0.0:443", 3600),
            "h3=\":443\"; ma=3600"
        );
    }

    #[test]
    fn build_alt_svc_value_ipv6() {
        assert_eq!(
            build_alt_svc_value("[::1]:9443", 86400),
            "h3=\":9443\"; ma=86400"
        );
    }

    #[test]
    fn parse_listen_port_invalid() {
        assert!(parse_listen_port("no-port").is_none());
        assert!(parse_listen_port("").is_none());
    }

    #[test]
    fn init_and_get_alt_svc_guard() {
        init_alt_svc(true, "h3=\":8443\"; ma=86400");
        let g = get_alt_svc_guard().expect("guard");
        let (name, value) = g.as_header();
        assert_eq!(name, b"alt-svc");
        assert_eq!(value, b"h3=\":8443\"; ma=86400");
        init_alt_svc(false, "h3=\":8443\"; ma=86400");
        assert!(get_alt_svc_guard().is_none());
        // テスト間汚染防止
        init_alt_svc(false, "");
    }
}

// B-93: プール接続の生存確認（MSG_PEEK）の回帰テスト。std のブロッキングソケットを
// 使うが、判定関数は MSG_DONTWAIT で非ブロッキングに覗くのでテストがハングしない。
#[cfg(all(test, unix))]
mod pooled_liveness_tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    use std::time::Instant;

    // テスト専用のループバック接続（同期ソケット。テストはデータプレーン外）。
    #[allow(clippy::disallowed_methods)]
    fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        (c, s)
    }

    /// 対向の FIN/データがローカルソケットへ届くまで待つ（ループバックでも非同期）。
    fn wait_until(fd: crate::runtime::handle::RawFd, want: PooledPeerState) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while peek_pooled_peer(fd) != want {
            assert!(
                Instant::now() < deadline,
                "peer state never became {want:?}"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn peek_reports_idle_data_and_closed() {
        let (c, mut s) = pair();
        assert_eq!(peek_pooled_peer(c.as_raw_fd()), PooledPeerState::Idle);
        s.write_all(b"x").unwrap();
        wait_until(c.as_raw_fd(), PooledPeerState::HasData);
        // MSG_PEEK はデータを消費しない。
        assert_eq!(peek_pooled_peer(c.as_raw_fd()), PooledPeerState::HasData);

        let (c2, s2) = pair();
        drop(s2);
        wait_until(c2.as_raw_fd(), PooledPeerState::Closed);
    }

    #[test]
    fn reusable_rejects_closed_peer_after_min_idle() {
        let (c, s) = pair();
        drop(s);
        wait_until(c.as_raw_fd(), PooledPeerState::Closed);
        let idle_since = Instant::now() - POOL_LIVENESS_CHECK_MIN_IDLE * 2;
        // 閉じた接続は、未読のデータの判定（TLS のレコードの確かめ）が何と答えても使わない
        assert!(!pooled_conn_reusable(idle_since, 30, c.as_raw_fd(), || {
            false
        }));
        assert!(!pooled_conn_reusable(idle_since, 30, c.as_raw_fd(), || {
            true
        }));
    }

    #[test]
    fn reusable_skips_syscall_below_min_idle() {
        // 閾値未満は確認しない（高負荷時の即時再利用に syscall を足さない）ので、
        // 閉じた接続でも true になる。これは仕様（閾値の doc コメント参照）。
        let (c, s) = pair();
        drop(s);
        wait_until(c.as_raw_fd(), PooledPeerState::Closed);
        assert!(pooled_conn_reusable(
            Instant::now(),
            30,
            c.as_raw_fd(),
            || panic!("the unread-data check ran below the idle threshold")
        ));
    }

    #[test]
    fn reusable_unread_data_policy_differs_for_plain_and_tls() {
        let (c, mut s) = pair();
        s.write_all(b"leftover").unwrap();
        wait_until(c.as_raw_fd(), PooledPeerState::HasData);
        let idle_since = Instant::now() - POOL_LIVENESS_CHECK_MIN_IDLE * 2;
        // 平文: 前応答の残骸 → 破棄
        assert!(!pooled_conn_reusable(idle_since, 30, c.as_raw_fd(), || {
            false
        }));
        // TLS: 届いたレコードを調べ（B-661）、使えると答えたら（NewSessionTicket だけ）再利用
        let mut asked = 0;
        assert!(pooled_conn_reusable(idle_since, 30, c.as_raw_fd(), || {
            asked += 1;
            true
        }));
        assert_eq!(asked, 1);
    }

    #[test]
    fn reusable_rejects_idle_timeout_and_accepts_live_idle() {
        let (c, _s) = pair();
        let idle_since = Instant::now() - POOL_LIVENESS_CHECK_MIN_IDLE * 2;
        // アイドルの接続は `MSG_PEEK` 1 回だけ（未読のデータの判定は呼ばない。B-661）
        assert!(pooled_conn_reusable(
            idle_since,
            30,
            c.as_raw_fd(),
            || panic!("the unread-data check ran for an idle connection")
        ));
        let expired = Instant::now() - Duration::from_secs(31);
        assert!(!pooled_conn_reusable(expired, 30, c.as_raw_fd(), || false));
    }

    /// B-661: 未読のデータの判定は `MSG_PEEK` が未読のデータを見つけたときだけ、1 回呼ぶ（アイドル・閉じた接続では
    /// 呼ばない）。返す前の確かめ（`idle_conn_alive`。時間で省かない）も同じ
    #[test]
    fn b661_unread_check_runs_only_when_bytes_are_waiting() {
        use super::idle_tls_test_util::plain_pair;
        let idle_since = Instant::now() - POOL_LIVENESS_CHECK_MIN_IDLE * 2;
        for (name, write, close, want_asked) in [
            ("idle", false, false, 0),
            ("unread bytes", true, false, 1),
            ("closed", false, true, 0),
        ] {
            let (ours, mut peer) = plain_pair();
            if write {
                peer.write_all(b"x").unwrap();
            }
            let _peer = if close {
                drop(peer);
                None
            } else {
                Some(peer)
            };
            for answer in [false, true] {
                let mut asked = 0;
                let mut check = || {
                    asked += 1;
                    answer
                };
                let got = pooled_conn_reusable(idle_since, 30, ours.as_raw_fd(), &mut check);
                let got_alive = idle_conn_alive(ours.as_raw_fd(), &mut check);
                assert_eq!(got, got_alive, "{name}");
                assert_eq!(asked, want_asked * 2, "{name}");
                let want = match (write, close) {
                    (_, true) => false,
                    (true, _) => answer,
                    _ => true,
                };
                assert_eq!(got, want, "{name} (unread check answers {answer})");
            }
        }
    }
}

/// B-661 の試験の補助: 上流の側（rustls のサーバ）と握手を済ませたクライアントのセッションを socketpair の上に置き、
/// 上流の側がアイドルの接続へ送ったもの（[`idle_tls_test_util::Sent`]）をソケットへ書いておく。プールの試験
/// （`HTTPS_POOL`・HTTP/3 の上流のプール）が、試すストリームを組んで判定と、使い続けた接続での要求の往復を確かめる
#[cfg(all(test, unix))]
pub(crate) mod idle_tls_test_util {
    use crate::runtime::tcp::TcpStream;
    use rustls::{ClientConnection, ServerConnection};
    use std::io::{Read, Write};
    use std::os::unix::io::FromRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    /// 上流がアイドルの接続へ送ったもの
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Sent {
        /// 何も送っていない
        Nothing,
        /// 握手の後の NewSessionTicket（2 枚）だけ
        Tickets,
        /// NewSessionTicket の後に、返事を求める KeyUpdate（rustls は返事を次の書き込みの前まで持つ。使い続けてよい）
        KeyUpdate,
        /// NewSessionTicket の最後のレコードの途中まで（残りはまだ届いていない）
        PartialTickets,
        /// NewSessionTicket の後に、頼まれていない大きな応答の 1 つのレコード（約 12 KiB）の最初の 1 KiB だけ（残りは
        /// まだ届いていない。TLS 1.3 は外側の種別が NewSessionTicket と同じ application_data で、途中では見分けられない）
        PartialAppData,
        /// 読む上限（32 KiB）を超える NewSessionTicket（600 枚、約 48 KiB）
        TooManyTickets,
        /// NewSessionTicket の後に close_notify（TCP はまだ閉じていない）
        CloseNotify,
        /// NewSessionTicket の後に close_notify を送り、閉じた（FIN）
        CloseNotifyAndFin,
        /// NewSessionTicket の後に、頼まれていない応答（408）を書いた（接続は開いたまま）
        Unsolicited408,
    }

    pub(crate) const ALL: [Sent; 9] = [
        Sent::Nothing,
        Sent::Tickets,
        Sent::KeyUpdate,
        Sent::PartialTickets,
        Sent::PartialAppData,
        Sent::TooManyTickets,
        Sent::CloseNotify,
        Sent::CloseNotifyAndFin,
        Sent::Unsolicited408,
    ];

    impl Sent {
        /// プールがこの接続を使い続けてよいか（握手のレコードだけが、レコードの境目まで届いた）
        pub(crate) fn reusable(self) -> bool {
            matches!(self, Sent::Nothing | Sent::Tickets | Sent::KeyUpdate)
        }
    }

    /// 使い続けた接続で送る要求と、上流が返す応答
    pub(crate) const REQUEST: &[u8] = b"GET /b661 HTTP/1.1\r\nHost: upstream\r\n\r\n";
    pub(crate) const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    /// 頼まれていない応答（上流が待つ間に書く 408）
    pub(crate) const UNSOLICITED: &[u8] =
        b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    /// [`Sent::PartialAppData`] の応答の本文の大きさ（1 つのレコードに収まる）
    const BIG_BODY: usize = 12 * 1024;

    /// 上流の側（試験が持つ rustls のサーバと socketpair の相手の端）
    pub(crate) struct Upstream {
        server: ServerConnection,
        sock: UnixStream,
    }

    /// 用意した接続。`client` と `ours`（非ブロッキング）を試すストリームへ渡す。上流が閉じたときは `upstream` が `None`
    pub(crate) struct Prepared {
        pub(crate) client: ClientConnection,
        pub(crate) ours: TcpStream,
        pub(crate) upstream: Option<Upstream>,
    }

    /// 試験が読み手より先に 1 回で書く量の最大（[`Sent::TooManyTickets`] の約 48 KiB）を収める、送受信のバッファの下限
    const MIN_BUFFER: libc::c_int = 64 * 1024;

    /// 平文の socketpair（`ours` は非ブロッキング。kTLS で受信している接続の代わり: カーネルは平文だけを返す）。
    /// 上流の側は読み手より先にレコードの列を書き終えるので、両端の送受信のバッファを広げる（BSD・macOS の AF_UNIX の
    /// 既定は 8 KiB）。B-636 と同じく、上限を超える値を `ENOBUFS` で断る OS（NetBSD）では 1/8 ずつ下げて通る最大の値に
    /// する。`MIN_BUFFER` でも断られたら試験が成り立たないので落とす
    pub(crate) fn plain_pair() -> (TcpStream, UnixStream) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds は 2 要素の有効な配列
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair failed");
        for fd in fds {
            for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
                let mut size: libc::c_int = 256 * 1024;
                loop {
                    // SAFETY: fd は上で作った有効なソケット。size は c_int を指し、長さはその大きさ
                    let rc = unsafe {
                        libc::setsockopt(
                            fd,
                            libc::SOL_SOCKET,
                            opt,
                            (&size as *const libc::c_int).cast(),
                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                        )
                    };
                    if rc == 0 {
                        break;
                    }
                    let e = std::io::Error::last_os_error();
                    assert!(
                        e.raw_os_error() == Some(libc::ENOBUFS) && size > MIN_BUFFER,
                        "setsockopt({size}): {e}"
                    );
                    size = (size - size / 8).max(MIN_BUFFER);
                }
            }
        }
        // SAFETY: fds[0] は上で作った有効なソケット。フラグを読んで O_NONBLOCK を足すだけ（`connect` と同じ）
        unsafe {
            let flags = libc::fcntl(fds[0], libc::F_GETFL, 0);
            assert!(flags >= 0);
            libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        // SAFETY: socketpair が返した所有 fd を、それぞれ一度だけ所有権移動する
        let ours = unsafe { TcpStream::from_raw_fd(fds[0]) };
        let peer = unsafe { UnixStream::from_raw_fd(fds[1]) };
        peer.set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (ours, peer)
    }

    /// `data` を rustls へ渡し切る（1 回の `read_tls` は全部を取らないことがある）
    macro_rules! feed {
        ($conn:expr, $data:expr) => {{
            let mut data: &[u8] = $data;
            while !data.is_empty() {
                $conn.read_tls(&mut data).unwrap();
                $conn.process_new_packets().unwrap();
            }
        }};
    }

    /// TLS 1.3 の握手をメモリの上で済ませ、サーバが握手の後に送る NewSessionTicket（`tickets` 枚）の暗号文を、クライアント
    /// へ渡さずに返す
    pub(crate) fn handshake(tickets: usize) -> (ClientConnection, ServerConnection, Vec<u8>) {
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        handshake_as(tickets, provider)
    }

    /// [`handshake`] の、暗号の実装を選ぶ形（rustls が自分では送らないレコードを作る試験。B-774）
    fn handshake_as(
        tickets: usize,
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> (ClientConnection, ServerConnection, Vec<u8>) {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = ck.cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
        );
        let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        server_cfg.send_tls13_tickets = tickets;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        // kTLS へ移す試験（B-1050）のために、鍵を取り出せるようにする
        client_cfg.enable_secret_extraction = true;
        let mut client = ClientConnection::new(
            Arc::new(client_cfg),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
        loop {
            let mut out = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut out).unwrap();
            }
            feed!(server, &out);
            let mut back = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut back).unwrap();
            }
            if !server.is_handshaking() {
                // サーバはクライアントの Finished を受けた。この後に送るのは NewSessionTicket だけ
                assert!(!client.is_handshaking());
                return (client, server, back);
            }
            feed!(client, &back);
        }
    }

    /// [`EMPTY`] の 1 バイトのデータを、空のデータのレコードにして送る暗号（rustls は空のデータを送らない）
    struct EmptyRecords(&'static dyn rustls::crypto::cipher::Tls13AeadAlgorithm);
    struct EmptyRecordsEncrypter(Box<dyn rustls::crypto::cipher::MessageEncrypter>);

    const EMPTY: &[u8] = &[0];

    impl rustls::crypto::cipher::Tls13AeadAlgorithm for EmptyRecords {
        fn encrypter(
            &self,
            key: rustls::crypto::cipher::AeadKey,
            iv: rustls::crypto::cipher::Iv,
        ) -> Box<dyn rustls::crypto::cipher::MessageEncrypter> {
            Box::new(EmptyRecordsEncrypter(self.0.encrypter(key, iv)))
        }

        fn decrypter(
            &self,
            key: rustls::crypto::cipher::AeadKey,
            iv: rustls::crypto::cipher::Iv,
        ) -> Box<dyn rustls::crypto::cipher::MessageDecrypter> {
            self.0.decrypter(key, iv)
        }

        fn key_len(&self) -> usize {
            self.0.key_len()
        }

        fn extract_keys(
            &self,
            key: rustls::crypto::cipher::AeadKey,
            iv: rustls::crypto::cipher::Iv,
        ) -> Result<
            rustls::ConnectionTrafficSecrets,
            rustls::crypto::cipher::UnsupportedOperationError,
        > {
            self.0.extract_keys(key, iv)
        }
    }

    impl rustls::crypto::cipher::MessageEncrypter for EmptyRecordsEncrypter {
        fn encrypt(
            &mut self,
            mut msg: rustls::crypto::cipher::OutboundPlainMessage<'_>,
            seq: u64,
        ) -> Result<rustls::crypto::cipher::OutboundOpaqueMessage, rustls::Error> {
            if msg.typ == rustls::ContentType::ApplicationData && msg.payload.to_vec() == EMPTY {
                msg.payload = rustls::crypto::cipher::OutboundChunks::new_empty();
            }
            self.0.encrypt(msg, seq)
        }

        fn encrypted_payload_len(&self, payload_len: usize) -> usize {
            self.0.encrypted_payload_len(payload_len)
        }
    }

    /// 両側が [`EmptyRecords`] で書く接続
    pub(crate) fn handshake_with_empty_records() -> (ClientConnection, ServerConnection) {
        let mut provider = crate::tls_provider::provider::default_provider();
        let suite = provider
            .cipher_suites
            .iter()
            .find_map(|suite| suite.tls13())
            .unwrap();
        let suite: &'static rustls::Tls13CipherSuite =
            Box::leak(Box::new(rustls::Tls13CipherSuite {
                common: rustls::crypto::CipherSuiteCommon {
                    suite: suite.common.suite,
                    hash_provider: suite.common.hash_provider,
                    confidentiality_limit: suite.common.confidentiality_limit,
                },
                hkdf_provider: suite.hkdf_provider,
                aead_alg: Box::leak(Box::new(EmptyRecords(suite.aead_alg))),
                quic: None,
            }));
        provider.cipher_suites = vec![rustls::SupportedCipherSuite::Tls13(suite)];
        let (client, server, _) = handshake_as(0, Arc::new(provider));
        (client, server)
    }

    /// 平文の出ないレコード（KeyUpdate と空のデータの交互。互いに rustls の回数の制限を戻すので、相手は続けられる）を、
    /// `len` バイト以上（B-774・B-880）。`conn` は [`handshake_with_empty_records`] のもの
    pub(crate) fn records_without_plaintext<D>(
        conn: &mut rustls::ConnectionCommon<D>,
        len: usize,
    ) -> Vec<u8> {
        let mut wire = Vec::new();
        while wire.len() < len {
            conn.refresh_traffic_keys().unwrap();
            conn.writer().write_all(EMPTY).unwrap();
            while conn.wants_write() {
                conn.write_tls(&mut wire).unwrap();
            }
        }
        wire
    }

    /// サーバのセッションが送りたいレコードを全部取り出す
    fn take_tls(server: &mut ServerConnection) -> Vec<u8> {
        let mut out = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut out).unwrap();
        }
        out
    }

    /// 握手を済ませた接続を用意し、上流の側がアイドルの間に `sent` を送ったところにする
    pub(crate) fn prepare(sent: Sent) -> Prepared {
        let tickets = match sent {
            Sent::Nothing => 0,
            Sent::TooManyTickets => 600,
            _ => 2,
        };
        let (client, mut server, mut wire) = handshake(tickets);
        assert_eq!(wire.is_empty(), tickets == 0, "{sent:?}: tickets sent");
        match sent {
            Sent::Nothing | Sent::Tickets => {}
            Sent::KeyUpdate => {
                server.refresh_traffic_keys().unwrap();
                wire.extend_from_slice(&take_tls(&mut server));
            }
            Sent::PartialTickets => wire.truncate(wire.len() - 5),
            Sent::PartialAppData => {
                let mut big = format!(
                    "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: {BIG_BODY}\r\n\r\n"
                )
                .into_bytes();
                big.resize(big.len() + BIG_BODY, b'x');
                server.writer().write_all(&big).unwrap();
                let record = take_tls(&mut server);
                // 1 つのレコード（見出しの長さが残り全部）
                assert_eq!(
                    usize::from(u16::from_be_bytes([record[3], record[4]])) + 5,
                    record.len(),
                    "the response was split into several records"
                );
                wire.extend_from_slice(&record[..1024]);
            }
            Sent::TooManyTickets => assert!(
                (32 * 1024..MIN_BUFFER as usize).contains(&wire.len()),
                "{} bytes of tickets",
                wire.len()
            ),
            Sent::CloseNotify | Sent::CloseNotifyAndFin => {
                server.send_close_notify();
                wire.extend_from_slice(&take_tls(&mut server));
            }
            Sent::Unsolicited408 => {
                server.writer().write_all(UNSOLICITED).unwrap();
                wire.extend_from_slice(&take_tls(&mut server));
            }
        }
        let (ours, mut sock) = plain_pair();
        sock.write_all(&wire).unwrap();
        let upstream = if sent == Sent::CloseNotifyAndFin {
            drop(sock);
            None
        } else {
            Some(Upstream { server, sock })
        };
        Prepared {
            client,
            ours,
            upstream,
        }
    }

    /// B-858: `conn` の側が、途切れずに 16 KiB のレコードを送り続ける。暗号文は先に作っておく（受け手の復号より速く
    /// 書けるように）。最初の 64 KiB は戻る前に書く。残りは別のスレッドが、受け手が閉じるか、全部（16 MiB）を書き切るか、
    /// 1 秒たつまで書く
    pub(crate) fn flood(
        conn: impl Into<rustls::Connection>,
        mut sock: UnixStream,
    ) -> std::thread::JoinHandle<()> {
        const FIRST: usize = 64 * 1024;
        let mut conn = conn.into();
        let mut wire = Vec::new();
        for _ in 0..1024 {
            conn.writer().write_all(&[0x61; 16384]).unwrap();
            while conn.wants_write() {
                conn.write_tls(&mut wire).unwrap();
            }
        }
        sock.write_all(&wire[..FIRST]).unwrap();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            for chunk in wire[FIRST..].chunks(FIRST) {
                if start.elapsed() >= Duration::from_secs(1) || sock.write_all(chunk).is_err() {
                    break;
                }
            }
        })
    }

    /// B-858: `conn` の側が 16 KiB のレコードを 8 つ（128 KiB。`plain_pair` のバッファに入り切る量）、戻る前に書き終える
    pub(crate) fn write_records(
        conn: impl Into<rustls::Connection>,
        mut sock: UnixStream,
    ) -> UnixStream {
        let mut conn = conn.into();
        let mut wire = Vec::new();
        for _ in 0..8 {
            conn.writer().write_all(&[0x61; 16384]).unwrap();
            while conn.wants_write() {
                conn.write_tls(&mut wire).unwrap();
            }
        }
        sock.write_all(&wire).expect("the records did not fit");
        sock
    }

    /// B-865: `conn` の側が 1 バイトのレコード（暗号文は 1 つ約 23 バイト）を 4400 個（約 100 KiB）、戻る前に書き終える
    pub(crate) fn write_small_records(
        conn: impl Into<rustls::Connection>,
        mut sock: UnixStream,
    ) -> UnixStream {
        let mut conn = conn.into();
        let mut wire = Vec::new();
        for _ in 0..4400 {
            conn.writer().write_all(b"a").unwrap();
            while conn.wants_write() {
                conn.write_tls(&mut wire).unwrap();
            }
        }
        assert!(wire.len() > 96 * 1024, "{} bytes", wire.len());
        sock.write_all(&wire).expect("the records did not fit");
        sock
    }

    /// B-691: 相手がデータの後にどう終えるか（[`Closing::Abrupt`] の他は close_notify を送る）
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Closing {
        /// データの最後のレコードのすぐ後ろに、1 回の書き込みで close_notify を送る。TCP は開けたまま
        WithData,
        /// 読み手がデータを読み終えてから close_notify だけを送る。TCP は開けたまま
        AfterData,
        /// [`Closing::WithData`] の後、読み手がデータを読み終えてからも、さらにバイトを送る（TLS では捨てる）
        BytesAfter,
        /// [`Closing::WithData`] の後、読み手の送ったものを読まずに閉じる（Linux では、読み手の次の読み取りが
        /// ECONNRESET になる）
        Reset,
        /// close_notify を送らずに FIN だけを送る（切り詰めかもしれない終わり。F-282）
        Abrupt,
    }

    impl Closing {
        /// 読み手から見て、正しい終了（close_notify を受けた）か
        pub(crate) fn is_clean(self) -> bool {
            self != Closing::Abrupt
        }
    }

    pub(crate) const CLOSINGS: [Closing; 5] = [
        Closing::WithData,
        Closing::AfterData,
        Closing::BytesAfter,
        Closing::Reset,
        Closing::Abrupt,
    ];

    /// B-691: 読み手の相手（rustls のセッションと socketpair の端）。落とすまで TCP を開けておく（[`Closing::Reset`] の
    /// 他）
    pub(crate) struct ClosingPeer {
        conn: rustls::Connection,
        sock: Option<UnixStream>,
        how: Closing,
    }

    impl ClosingPeer {
        pub(crate) fn new(
            conn: impl Into<rustls::Connection>,
            sock: UnixStream,
            how: Closing,
        ) -> Self {
            ClosingPeer {
                conn: conn.into(),
                sock: Some(sock),
                how,
            }
        }

        fn send(&mut self, data: &[u8], close_notify: bool) {
            self.conn.writer().write_all(data).unwrap();
            if close_notify {
                self.conn.send_close_notify();
            }
            let mut wire = Vec::new();
            while self.conn.wants_write() {
                self.conn.write_tls(&mut wire).unwrap();
            }
            self.sock.as_mut().unwrap().write_all(&wire).unwrap();
        }

        /// データ（2 つのレコードに分かれる大きさ）を送り、送ったものを返す。[`Closing::Reset`] は、読み手が先に何か
        /// 書いておく（読まれないまま閉じるため）
        pub(crate) fn send_data(&mut self) -> Vec<u8> {
            let data: Vec<u8> = (0..20_000u32).map(|i| b'a' + (i % 26) as u8).collect();
            self.send(
                &data,
                !matches!(self.how, Closing::AfterData | Closing::Abrupt),
            );
            match self.how {
                Closing::Reset => self.sock = None,
                // 読み手の送ったものを読んでいないので、閉じずに送信側だけを閉じる（閉じると RST になる）
                Closing::Abrupt => self
                    .sock
                    .as_ref()
                    .unwrap()
                    .shutdown(std::net::Shutdown::Write)
                    .unwrap(),
                _ => {}
            }
            data
        }

        /// 読み手がデータを読み終えた後に呼ぶ
        pub(crate) fn data_was_read(&mut self) {
            match self.how {
                Closing::WithData | Closing::Reset | Closing::Abrupt => {}
                Closing::AfterData => self.send(b"", true),
                Closing::BytesAfter => self.write_raw(&[0x17; 4096]),
            }
        }

        /// 暗号化せずにそのまま送る
        pub(crate) fn write_raw(&mut self, bytes: &[u8]) {
            self.sock.as_mut().unwrap().write_all(bytes).unwrap();
        }
    }

    impl Upstream {
        /// 上流の側のセッションとソケットを取り出す
        pub(crate) fn into_parts(self) -> (ServerConnection, UnixStream) {
            (self.server, self.sock)
        }

        /// 頼まれる前に [`RESPONSE`] を書いたことにする（`close_notify` なら、その最後のレコードのすぐ後ろに close_notify を
        /// 付けて 1 回の書き込みで送る。TCP は開けたまま）。試験は [`read_response`] でこの応答を読む
        pub(crate) fn respond(&mut self, close_notify: bool) {
            self.server.writer().write_all(RESPONSE).unwrap();
            if close_notify {
                self.server.send_close_notify();
            }
            self.sock.write_all(&take_tls(&mut self.server)).unwrap();
        }

        /// 要求の見出しを 1 つ読んで [`RESPONSE`] を返すスレッドを起こす。スレッドは受けた要求（平文）を返す
        pub(crate) fn answer_one(self) -> std::thread::JoinHandle<Vec<u8>> {
            let Upstream {
                mut server,
                mut sock,
            } = self;
            std::thread::spawn(move || {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut buf).expect("the request did not arrive");
                    assert!(n > 0, "the client closed before sending the request");
                    feed!(server, &buf[..n]);
                    loop {
                        match server.reader().read(&mut buf) {
                            Ok(m) if m > 0 => req.extend_from_slice(&buf[..m]),
                            _ => break,
                        }
                    }
                }
                server.writer().write_all(RESPONSE).unwrap();
                sock.write_all(&take_tls(&mut server)).unwrap();
                req
            })
        }
    }

    /// `s` から [`RESPONSE`] を読み終えるまで、非同期のランタイムの上で読み（10 秒まで）、`s` を返す。読み取りの経路が
    /// close_notify の印（`eof_was_clean`）を立てるところまで通す。呼ぶ前に [`runtime_available`] を確かめる
    pub(crate) fn read_response<S: crate::runtime::io::AsyncReadRent + 'static>(mut s: S) -> S {
        crate::runtime::block_on(async move {
            crate::runtime::time::timeout(Duration::from_secs(10), async move {
                let mut got = Vec::new();
                while !got.ends_with(b"\r\n\r\nok") {
                    let (r, b) = s.read(Vec::with_capacity(4096)).await;
                    let n = r.expect("read the response");
                    assert!(n > 0, "EOF after {:?}", String::from_utf8_lossy(&got));
                    got.extend_from_slice(&b[..n]);
                }
                assert_eq!(got, RESPONSE);
                s
            })
            .await
            .expect("the response did not arrive")
        })
    }

    /// B-769: 順序を合図で決める試験の、どの待ちにも付ける上限（直っていればすぐ終わる）
    pub(crate) const LIMIT: Duration = Duration::from_secs(10);

    /// 読み手の側の端 `fd` に届いたバイトを、読み手が全部読むまで待つ。偽なら [`LIMIT`] の間に読まれなかった。
    /// socketpair の書き込みは戻った時点で相手の受信の列に入っているので、相手が書き終えたと知らせた後に呼べば、
    /// 空になったことが「読み手が読んだ」を表す
    #[cfg(feature = "http2")]
    pub(crate) async fn wait_until_read(fd: crate::runtime::handle::RawFd) -> bool {
        let deadline = std::time::Instant::now() + LIMIT;
        while super::peek_pooled_peer(fd) == super::PooledPeerState::HasData {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            crate::runtime::time::sleep(Duration::from_millis(1)).await;
        }
        true
    }

    /// 相手のスレッドからの合図を、ランタイムを止めずに待つ。`None` は [`LIMIT`] の間に来なかったか、スレッドが先に終わった
    #[cfg(feature = "http2")]
    pub(crate) async fn recv_signal<T>(rx: &std::sync::mpsc::Receiver<T>) -> Option<T> {
        use std::sync::mpsc::TryRecvError;
        let deadline = std::time::Instant::now() + LIMIT;
        loop {
            match rx.try_recv() {
                Ok(v) => return Some(v),
                Err(TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                    crate::runtime::time::sleep(Duration::from_millis(1)).await;
                }
                Err(_) => return None,
            }
        }
    }

    /// 非同期のランタイムを起こせるか（io_uring がサンドボックスで拒まれる環境では、要求の往復を確かめずに飛ばす）
    #[cfg(all(veil_rt_uring, target_os = "linux"))]
    pub(crate) fn runtime_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    #[cfg(not(all(veil_rt_uring, target_os = "linux")))]
    pub(crate) fn runtime_available() -> bool {
        true
    }
}

/// B-661: HTTPS のプール（`HttpsConnectionPool::get`）は、アイドルの TLS の接続に届いていたレコードを調べ、握手のレコード
/// （NewSessionTicket・KeyUpdate）だけがレコードの境目まで届いていれば使い続け、close_notify・頼まれていない応答（408）・
/// 途中までのレコード（大きな応答の最初の断片かもしれない）・上限を超えて届く接続は捨てる。以前は未読のデータのある TLS の
/// 接続を全部使い続け、close_notify の後の接続で 502、408 を書いた接続で応答の取り違えになった
#[cfg(all(test, unix))]
mod b661_https_pool_tests {
    use super::idle_tls_test_util as util;
    use super::*;
    use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};

    /// 1 本だけの、アイドル 5ms（生存確認の閾値の 1ms を過ぎた）の接続を持つプールから取り出す
    fn get_after_idle(stream: ClientTls) -> Option<ClientTls> {
        let key = "b661.test:443";
        let mut pool = HttpsConnectionPool::new();
        pool.connections.insert(
            key.to_string(),
            VecDeque::from([PooledConnection {
                stream,
                created_at: std::time::Instant::now() - Duration::from_millis(5),
                idle_timeout_secs: 30,
            }]),
        );
        pool.get(key)
    }

    /// 取り出した接続で要求を 1 つ往復させる
    fn round_trip(stream: ClientTls, upstream: util::Upstream, ctx: &str) {
        if !util::runtime_available() {
            eprintln!(
                "skip the round trip: async runtime unavailable (io_uring denied in this sandbox)"
            );
            return;
        }
        let server = upstream.answer_one();
        let got = crate::runtime::block_on(async move {
            let mut s = stream;
            crate::runtime::time::timeout(Duration::from_secs(10), async move {
                let (r, _) = s.write_all(util::REQUEST.to_vec()).await;
                r.expect("write the request");
                let mut got = Vec::new();
                while !got.ends_with(b"\r\n\r\nok") {
                    let (r, b) = s.read(Vec::with_capacity(4096)).await;
                    let n = r.expect("read the response");
                    assert!(n > 0, "EOF after {:?}", String::from_utf8_lossy(&got));
                    got.extend_from_slice(&b[..n]);
                }
                got
            })
            .await
            .expect("the response did not arrive")
        });
        assert_eq!(got, util::RESPONSE, "{ctx}");
        assert_eq!(server.join().unwrap(), util::REQUEST, "{ctx}");
    }

    #[test]
    fn b661_https_pool_inspects_unread_tls_records() {
        // 判定の違う場合を全部集めてから落とす（どの場合が違うかを 1 回で見る）
        let mut wrong = Vec::new();
        for sent in util::ALL {
            let p = util::prepare(sent);
            let ctx = format!("{sent:?}");
            let got = get_after_idle(ClientTls::for_test(p.ours, p.client));
            if got.is_some() != sent.reusable() {
                wrong.push(format!("{ctx}: taken={}", got.is_some()));
                continue;
            }
            if let Some(stream) = got {
                round_trip(stream, p.upstream.expect("upstream kept open"), &ctx);
            }
        }
        assert!(
            wrong.is_empty(),
            "HTTPS_POOL.get decided wrongly: {wrong:?}"
        );
    }

    /// `HttpsConnectionPool::put` は、応答を読む間に close_notify を受けた接続（上流が応答の最後のレコードのすぐ後ろに
    /// 1 回の書き込みで送り、TCP は開けたまま）を返さない。受けていない接続は返す
    #[test]
    fn b661_https_pool_put_drops_connection_that_received_close_notify() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let key = "b661.put:443";
        let mut wrong = Vec::new();
        for close_notify in [false, true] {
            let p = util::prepare(util::Sent::Nothing);
            let mut upstream = p.upstream.expect("upstream kept open");
            upstream.respond(close_notify);
            let stream = util::read_response(ClientTls::for_test(p.ours, p.client));
            let mut pool = HttpsConnectionPool::new();
            pool.put(key, stream, 8, 30);
            let pooled = pool.connections.get(key).is_some_and(|q| !q.is_empty());
            if pooled == close_notify {
                wrong.push(format!("close_notify {close_notify}: pooled={pooled}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "HttpsConnectionPool::put decided wrongly: {wrong:?}"
        );
    }

    /// kTLS で受信している接続（rustls のセッションが無い）に見えている未読のバイトは、上流が書いた古い応答
    /// （制御のレコードは `MSG_PEEK` が `EIO` で返す）: 取り出さない。アイドルの接続は取り出す
    #[cfg(veil_ktls)]
    #[test]
    fn b661_https_pool_drops_ktls_connection_with_unread_bytes() {
        use std::io::Write;
        let mut wrong = Vec::new();
        for write in [false, true] {
            let (ours, mut peer) = util::plain_pair();
            if write {
                peer.write_all(util::UNSOLICITED).unwrap();
            }
            let got = get_after_idle(crate::ktls_rustls::KtlsClientStream::ktls_for_test(ours));
            if got.is_some() == write {
                wrong.push(format!("unread bytes {write}: taken={}", got.is_some()));
            }
        }
        assert!(
            wrong.is_empty(),
            "HTTPS_POOL.get decided wrongly: {wrong:?}"
        );
    }
}

/// B-691: ユーザー空間の TLS の読み取りは、相手の close_notify を受けていて取り出せる平文が無ければ、TCP が閉じるのを
/// 待たずに EOF（`Ok(0)`）を返す。以前はソケットの次の受信（TCP の FIN）まで待ち、接続の終わりで区切る応答の完了が遅れた。
/// 上流の側（`ClientTls`）とクライアントの側（`ServerTls`）の両方で確かめる
#[cfg(all(test, unix))]
mod b691_tls_eof_tests {
    use super::idle_tls_test_util as util;
    use super::*;
    #[cfg(veil_ktls)]
    use crate::ktls_rustls::KtlsServerStream as ServerTls;
    use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
    #[cfg(not(veil_ktls))]
    use crate::simple_tls::SimpleTlsServerStream as ServerTls;
    use util::{Closing, ClosingPeer};

    /// 直っていない読み取りは戻らないので、この期限で打ち切って落とす
    const LIMIT: Duration = Duration::from_secs(10);

    fn client_side(how: Closing) -> (ClientTls, ClosingPeer) {
        let p = util::prepare(util::Sent::Nothing);
        let (server, sock) = p.upstream.expect("upstream kept open").into_parts();
        (
            ClientTls::for_test(p.ours, p.client),
            ClosingPeer::new(server, sock, how),
        )
    }

    fn server_side(how: Closing) -> (ServerTls, ClosingPeer) {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        (
            ServerTls::for_test(ours, server),
            ClosingPeer::new(client, sock, how),
        )
    }

    /// 相手がデータと close_notify を送る接続を EOF まで読む。読めたデータ・EOF が正しい終了か・期限内に EOF になったかを
    /// 確かめて、違えば理由を返す
    fn read_to_eof<S>(mut s: S, mut peer: ClosingPeer) -> Result<bool, String>
    where
        S: AsyncReadRent + AsyncWriteRentExt + 'static,
    {
        crate::runtime::block_on(async move {
            // `Closing::Reset` の相手が読まずに閉じるもの
            let (r, _) = s.write_all(b"unread".to_vec()).await;
            r.expect("write");
            let want = peer.send_data();
            let mut got = Vec::new();
            let read = crate::runtime::time::timeout(LIMIT, async {
                let mut told = false;
                loop {
                    let (r, b) = s.read(Vec::with_capacity(4096)).await;
                    match r {
                        Ok(0) => return Ok(()),
                        Ok(n) => got.extend_from_slice(&b[..n]),
                        Err(e) => return Err(format!("read: {e}")),
                    }
                    if !told && got.len() >= want.len() {
                        told = true;
                        peer.data_was_read();
                    }
                }
            })
            .await;
            read.map_err(|_| "no EOF within the limit".to_string())??;
            if got != want {
                return Err(format!("read {} of {} bytes", got.len(), want.len()));
            }
            // 続けて読んでも EOF のまま
            let again = crate::runtime::time::timeout(LIMIT, s.read(Vec::with_capacity(16))).await;
            match again {
                Ok((Ok(0), _)) => Ok(s.eof_was_clean()),
                Ok((r, _)) => Err(format!("the read after EOF returned {r:?}")),
                Err(_) => Err("the read after EOF did not return".to_string()),
            }
        })
    }

    #[test]
    fn b691_read_returns_eof_on_close_notify_without_fin() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        // 違う場合を全部集めてから落とす
        let mut wrong = Vec::new();
        for how in util::CLOSINGS {
            let (s, peer) = client_side(how);
            let r = read_to_eof(s, peer);
            // F-282: 上流の側は、close_notify を受けた終わりと、受けていない終わり（切り詰めかもしれない）を見分ける
            if r != Ok(how.is_clean()) {
                wrong.push(format!("upstream side, {how:?}: {r:?}"));
            }
            let (s, peer) = server_side(how);
            if let Err(e) = read_to_eof(s, peer) {
                wrong.push(format!("client side, {how:?}: {e}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// クライアントの側のストリームは、平文・kTLS の接続でも HTTP/1.1 の各ハンドラへ値で移る。ユーザー空間の TLS だけの
    /// 状態の欄を足して太らせない（close_notify の印を欄にしたら 96 から 104 バイトになった）
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn b691_server_stream_did_not_grow() {
        let limit = if cfg!(veil_ktls) { 96 } else { 72 };
        let size = std::mem::size_of::<ServerTls>();
        assert!(size <= limit, "the server stream is {size} bytes");
    }

    /// 握手のレコード（NewSessionTicket・KeyUpdate）だけが届いた接続の読み取りは EOF にならない（待ち続ける）
    #[test]
    fn b691_read_keeps_waiting_on_handshake_records() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        for sent in [util::Sent::Tickets, util::Sent::KeyUpdate] {
            let p = util::prepare(sent);
            let mut s = ClientTls::for_test(p.ours, p.client);
            let r = crate::runtime::block_on(async move {
                crate::runtime::time::timeout(
                    Duration::from_millis(200),
                    s.read(Vec::with_capacity(16)),
                )
                .await
                .map(|(r, _)| r)
            });
            assert!(r.is_err(), "{sent:?}: the read returned {r:?}");
            drop(p.upstream);
        }
        // 打ち切った読み取りの op を残したままスレッドを終えない（B-118）
        crate::runtime::shutdown_thread();
    }

    /// メッシュの L4 転送が待つ前に見る 2 つ（`take_pending_plaintext`・`fill_plaintext_nonblocking`）は、close_notify を
    /// 受けた接続でも「`read` が待たずに返る」と答える
    #[test]
    fn b691_l4_readiness_reports_close_notify() {
        macro_rules! check {
            ($side:ident) => {{
                let side = stringify!($side);
                // close_notify だけが届く
                let (mut s, mut peer) = $side(Closing::AfterData);
                assert!(!s.take_pending_plaintext(), "{side}: nothing arrived");
                assert!(!s.fill_plaintext_nonblocking().unwrap(), "{side}: idle");
                peer.data_was_read();
                assert!(s.fill_plaintext_nonblocking().unwrap(), "{side}: closed");
                assert!(s.take_pending_plaintext(), "{side}: closed, no plaintext");
                // close_notify の後のバイトは捨てる
                let (mut s, mut peer) = $side(Closing::AfterData);
                peer.data_was_read();
                assert!(s.fill_plaintext_nonblocking().unwrap(), "{side}: closed");
                peer.write_raw(&[0x17; 4096]);
                assert!(
                    s.fill_plaintext_nonblocking().unwrap(),
                    "{side}: bytes after close_notify"
                );
            }};
        }
        check!(client_side);
        check!(server_side);
        // 握手のレコードだけなら、まだ読めない
        let p = util::prepare(util::Sent::Tickets);
        let mut s = ClientTls::for_test(p.ours, p.client);
        assert!(!s.fill_plaintext_nonblocking().unwrap());
        assert!(!s.take_pending_plaintext());
    }
}

/// B-769: ユーザー空間の TLS の `read_ready` は、届いたレコードから平文が出なければ、次の可読を待たずに `WouldBlock` を返し、
/// KeyUpdate への返事は書いてある。平文・EOF は `read` と同じ。上流の側（`ClientTls`）とクライアントの側（`ServerTls`）の
/// 両方で確かめる
#[cfg(all(test, unix))]
mod b769_read_ready_tests {
    use super::idle_tls_test_util as util;
    use super::ClientTls;
    #[cfg(veil_ktls)]
    use crate::ktls_rustls::KtlsServerStream as ServerTls;
    use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};
    #[cfg(not(veil_ktls))]
    use crate::simple_tls::SimpleTlsServerStream as ServerTls;
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;

    /// 相手（rustls のセッションと socketpair の端。読み書きは試験と同じスレッドで、待たずに行う）
    struct Peer {
        conn: rustls::Connection,
        sock: UnixStream,
    }

    impl Peer {
        fn new(conn: impl Into<rustls::Connection>, sock: UnixStream) -> Self {
            sock.set_nonblocking(true).unwrap();
            Peer {
                conn: conn.into(),
                sock,
            }
        }

        fn wire(&mut self) -> Vec<u8> {
            let mut out = Vec::new();
            while self.conn.wants_write() {
                self.conn.write_tls(&mut out).unwrap();
            }
            out
        }

        fn flush(&mut self) {
            let wire = self.wire();
            self.sock.write_all(&wire).unwrap();
        }

        /// 届いているバイトを全部取り込み、（バイト数, 平文）を返す
        fn take(&mut self) -> (usize, Vec<u8>) {
            let (mut total, mut plain) = (0, Vec::new());
            let mut buf = [0u8; 4096];
            loop {
                let n = match self.sock.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return (total, plain),
                    Err(e) => panic!("peer read: {e}"),
                };
                assert!(n > 0, "the connection was closed");
                total += n;
                let mut data = &buf[..n];
                while !data.is_empty() {
                    self.conn.read_tls(&mut data).unwrap();
                    self.conn.process_new_packets().unwrap();
                }
                let mut out = [0u8; 4096];
                while let Ok(m) = self.conn.reader().read(&mut out) {
                    if m == 0 {
                        break;
                    }
                    plain.extend_from_slice(&out[..m]);
                }
            }
        }
    }

    /// `read_ready` を 1 回。戻らなければ `TimedOut`
    async fn ready<S: AsyncReadRent>(s: &mut S) -> Result<Vec<u8>, ErrorKind> {
        match crate::runtime::time::timeout(util::LIMIT, s.read_ready(Vec::with_capacity(4096)))
            .await
        {
            Ok((Ok(n), b)) => Ok(b[..n].to_vec()),
            Ok((Err(e), _)) => Err(e.kind()),
            Err(_) => Err(ErrorKind::TimedOut),
        }
    }

    fn check<S>(side: &'static str, mut s: S, mut peer: Peer)
    where
        S: AsyncReadRent + AsyncWriteRentExt + 'static,
    {
        const NO_PLAINTEXT: Result<Vec<u8>, ErrorKind> = Err(ErrorKind::WouldBlock);
        crate::runtime::block_on(async move {
            // 何も届いていない（外れた可読）
            assert_eq!(ready(&mut s).await, NO_PLAINTEXT, "{side}: idle");
            assert_eq!(peer.take(), (0, Vec::new()), "{side}: idle");
            // KeyUpdate だけ: 待たずに戻り、返事（平文の無いレコード）を書いてある
            peer.conn.refresh_traffic_keys().unwrap();
            peer.flush();
            assert_eq!(ready(&mut s).await, NO_PLAINTEXT, "{side}: key update");
            let (n, plain) = peer.take();
            assert!(n > 0, "{side}: the key update was not answered");
            assert!(plain.is_empty(), "{side}: {plain:?}");
            // 新しい鍵で両方向に流れる
            peer.conn.writer().write_all(b"ping").unwrap();
            peer.flush();
            assert_eq!(ready(&mut s).await, Ok(b"ping".to_vec()), "{side}");
            let (r, _) = s.write_all(b"pong".to_vec()).await;
            r.unwrap();
            assert_eq!(peer.take().1, b"pong", "{side}");
            // 途中までのレコード: 平文はまだ出ない。残りが届いたら読める
            peer.conn.writer().write_all(b"split").unwrap();
            let wire = peer.wire();
            peer.sock.write_all(&wire[..wire.len() - 3]).unwrap();
            assert_eq!(ready(&mut s).await, NO_PLAINTEXT, "{side}: partial record");
            assert_eq!(peer.take().0, 0, "{side}: nothing to answer");
            peer.sock.write_all(&wire[wire.len() - 3..]).unwrap();
            assert_eq!(ready(&mut s).await, Ok(b"split".to_vec()), "{side}");
            // close_notify は EOF（TCP は開いたまま。B-691）
            peer.conn.send_close_notify();
            peer.flush();
            assert_eq!(ready(&mut s).await, Ok(Vec::new()), "{side}: close_notify");
        });
    }

    #[test]
    fn b769_read_ready_does_not_wait_for_plaintext() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        check(
            "upstream side",
            ClientTls::for_test(ours, client),
            Peer::new(server, sock),
        );
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        check(
            "client side",
            ServerTls::for_test(ours, server),
            Peer::new(client, sock),
        );
        // 打ち切った読み取りの op を残したままスレッドを終えない（B-118）
        crate::runtime::shutdown_thread();
    }
}

/// B-880: 平文の出ない TLS のレコードが途切れずに届いていても、1 回の poll の中の生の読みの回数に上限が在り、同じ実行器の
/// ほかのタスクが走る。以前の io_uring は、`WouldBlock` か平文が出るまで実行器へ戻らなかった（reactor の `read`・`read_ready` は
/// 協調の予算で戻る。B-816）。接続の型は `veil_ktls` で替わる（`ktls_rustls` と `simple_tls`）
#[cfg(all(test, unix))]
mod b880_read_without_plaintext_tests {
    use super::idle_tls_test_util as util;
    use super::ClientTls;
    #[cfg(veil_ktls)]
    use crate::ktls_rustls::KtlsServerStream as ServerTls;
    use crate::runtime::handle::{AsRawFd, RawFd};
    use crate::runtime::io::AsyncReadRent;
    #[cfg(not(veil_ktls))]
    use crate::simple_tls::SimpleTlsServerStream as ServerTls;
    use std::cell::Cell;
    use std::io::{ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;

    /// 実行器へ戻るまでに読んでよい量: 生の読み（16 KiB）`FILL_READS` 回
    const LIMIT: usize = crate::tls_writev::FILL_READS * 16384;
    /// [`LIMIT`] を十分超え、`plain_pair` のバッファに入り切る量
    const FLOOD: usize = 96 * 1024;

    /// ソケットに残っている、まだ読んでいない量
    fn unread(fd: RawFd) -> usize {
        let mut n: libc::c_int = 0;
        // SAFETY: fd は開いたソケット。FIONREAD は c_int を 1 つ書くだけ
        let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) };
        assert_eq!(rc, 0, "FIONREAD: {}", std::io::Error::last_os_error());
        n as usize
    }

    /// `conn` の側が、平文の出ないレコードの後に `last` の書くレコードを、読む前に全部書き終える。相手は開けたまま
    fn flood<D>(
        conn: &mut rustls::ConnectionCommon<D>,
        sock: &mut UnixStream,
        len: usize,
        last: impl FnOnce(&mut rustls::ConnectionCommon<D>),
    ) -> usize {
        let mut wire = util::records_without_plaintext(conn, len);
        last(conn);
        while conn.wants_write() {
            conn.write_tls(&mut wire).unwrap();
        }
        sock.write_all(&wire).expect("the records did not fit");
        wire.len()
    }

    fn end<D>(conn: &mut rustls::ConnectionCommon<D>) {
        conn.writer().write_all(b"end").unwrap();
    }

    fn server_side(
        len: usize,
        last: impl FnOnce(&mut rustls::ConnectionCommon<rustls::client::ClientConnectionData>),
    ) -> (ServerTls, UnixStream, usize) {
        let (mut client, server) = util::handshake_with_empty_records();
        let (ours, mut sock) = util::plain_pair();
        let total = flood(&mut client, &mut sock, len, last);
        (ServerTls::for_test(ours, server), sock, total)
    }

    fn client_side(
        len: usize,
        last: impl FnOnce(&mut rustls::ConnectionCommon<rustls::server::ServerConnectionData>),
    ) -> (ClientTls, UnixStream, usize) {
        let (client, mut server) = util::handshake_with_empty_records();
        let (ours, mut sock) = util::plain_pair();
        let total = flood(&mut server, &mut sock, len, last);
        (ClientTls::for_test(ours, client), sock, total)
    }

    /// `read_ready` と可読の待ちの輪（HTTP/2 の接続のループの形）
    async fn read_ready_loop<S: AsyncReadRent + AsRawFd>(s: &mut S) -> Vec<u8> {
        let mut readable = crate::runtime::tcp::wait_readable_fd(s.as_raw_fd());
        let mut buf = Vec::with_capacity(4096);
        loop {
            let (res, returned) = s.read_ready(buf).await;
            buf = returned;
            match res {
                Err(e) if e.kind() == ErrorKind::WouldBlock => (&mut readable).await.unwrap(),
                res => {
                    buf.truncate(res.unwrap());
                    return buf;
                }
            }
        }
    }

    async fn read_once<S: AsyncReadRent>(s: &mut S) -> Vec<u8> {
        let (res, mut buf) = s.read(Vec::with_capacity(4096)).await;
        buf.truncate(res.unwrap());
        buf
    }

    /// 平文が出るまで読む間に、隣のタスクが走った時に読み終えていた量が [`LIMIT`] まで。続きは失われない
    fn the_neighbor_runs<S>((mut s, sock, total): (S, UnixStream, usize), ready: bool)
    where
        S: AsyncReadRent + AsRawFd + 'static,
    {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (got, taken) = crate::runtime::block_on(async move {
            let fd = s.as_raw_fd();
            let taken = Rc::new(Cell::new(None));
            let done = Rc::new(Cell::new(false));
            let (neighbor, late) = (taken.clone(), done.clone());
            crate::runtime::spawn(async move {
                // 読み終えた後は、接続がもう閉じているかもしれない
                if !late.get() {
                    neighbor.set(Some(total - unread(fd)));
                }
            });
            // 用意した量は reactor の 1 回の poll の予算（16 回）に届かないので、先に 12 回使っておく
            #[cfg(veil_rt_reactor)]
            std::future::poll_fn(|cx| {
                for _ in 0..12 {
                    crate::runtime::executor::coop_proceed(cx);
                }
                std::task::Poll::Ready(())
            })
            .await;
            let got = if ready {
                read_ready_loop(&mut s).await
            } else {
                read_once(&mut s).await
            };
            done.set(true);
            (got, taken.get())
        });
        drop(sock);
        assert_eq!(got, b"end");
        assert!(
            taken.is_some_and(|n| n <= LIMIT),
            "the neighbor did not run within {LIMIT} bytes (ran after {taken:?} of {total})"
        );
    }

    #[test]
    fn b880_server_read_lets_the_neighbor_run() {
        the_neighbor_runs(server_side(FLOOD, end), false);
    }

    #[test]
    fn b880_client_read_lets_the_neighbor_run() {
        the_neighbor_runs(client_side(FLOOD, end), false);
    }

    #[test]
    fn b880_server_read_ready_lets_the_neighbor_run() {
        the_neighbor_runs(server_side(FLOOD, end), true);
    }

    #[test]
    fn b880_client_read_ready_lets_the_neighbor_run() {
        the_neighbor_runs(client_side(FLOOD, end), true);
    }

    /// 上流の HTTP/2 の書き込みを待つ間の読み取り（1 回だけ poll して終える）も、決まった回数の読みで戻る
    #[cfg(feature = "http2")]
    #[test]
    fn b880_try_read_caps_reads_without_plaintext() {
        use crate::http2::upstream_mux::MuxIo;
        let (mut s, _sock, total) = client_side(FLOOD, end);
        let fd = s.as_raw_fd();
        let mut buf = Vec::with_capacity(4096);
        let mut left = total;
        // 1 回に少なくとも 1 バイトは読む
        while left > 0 {
            let (res, returned) = s.try_read(buf);
            buf = returned;
            let taken = left - unread(fd);
            assert!(taken <= LIMIT, "{taken} bytes were read in one call");
            left -= taken;
            match res {
                Err(e) if e.kind() == ErrorKind::WouldBlock => assert!(taken > 0),
                res => {
                    assert_eq!(&buf[..res.unwrap()], b"end");
                    return;
                }
            }
        }
        panic!("the plaintext after the records was lost");
    }

    /// レコードの途中までの短い読みでは、譲らず、空振りの `read(2)` もせずに、可読の待ちへ入る（遅い回線の大きいレコードで
    /// 断片ごとに譲らない）
    #[cfg(veil_rt_uring)]
    fn a_short_read_waits_for_readable<S>((mut s, mut sock, rest): (S, UnixStream, Vec<u8>))
    where
        S: AsyncReadRent + 'static,
    {
        use crate::tls_writev::RX_SCRATCH_USES;
        use std::future::Future;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Wakes(AtomicUsize);
        impl std::task::Wake for Wakes {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (pending, wakes, first, got, total) = crate::runtime::block_on(async move {
            let before = RX_SCRATCH_USES.get();
            let wakes = std::sync::Arc::new(Wakes(AtomicUsize::new(0)));
            let (pending, first, got) = {
                let mut read = std::pin::pin!(read_once(&mut s));
                let waker = std::task::Waker::from(wakes.clone());
                let pending = read
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(&waker))
                    .is_pending();
                let first = RX_SCRATCH_USES.get() - before;
                sock.write_all(&rest).unwrap();
                (
                    pending,
                    first,
                    if pending { read.await } else { Vec::new() },
                )
            };
            // 自分を起こしていない = 譲っていない（可読の完了はまだ刈り取っていない）
            let woken = wakes.0.load(Ordering::Relaxed);
            (pending, woken, first, got, RX_SCRATCH_USES.get() - before)
        });
        assert!(pending);
        assert_eq!(got, b"split");
        assert_eq!(
            (wakes, first, total),
            (0, 1, 2),
            "(self-wakes, raw reads in the first poll, raw reads in total)"
        );
    }

    /// `conn` の側の `split` のレコードを、末尾の 3 バイトを残して送る
    #[cfg(veil_rt_uring)]
    fn send_part_of_a_record<D>(
        conn: &mut rustls::ConnectionCommon<D>,
        sock: &mut UnixStream,
    ) -> Vec<u8> {
        conn.writer().write_all(b"split").unwrap();
        let mut wire = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut wire).unwrap();
        }
        let rest = wire.split_off(wire.len() - 3);
        sock.write_all(&wire).unwrap();
        rest
    }

    #[cfg(veil_rt_uring)]
    #[test]
    fn b880_server_short_read_waits_for_readable() {
        let (mut client, server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        let rest = send_part_of_a_record(&mut client, &mut sock);
        a_short_read_waits_for_readable((ServerTls::for_test(ours, server), sock, rest));
    }

    #[cfg(veil_rt_uring)]
    #[test]
    fn b880_client_short_read_waits_for_readable() {
        let (client, mut server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        let rest = send_part_of_a_record(&mut server, &mut sock);
        a_short_read_waits_for_readable((ClientTls::for_test(ours, client), sock, rest));
    }

    /// 上限の回の読みで届いた close_notify を見落とさない（ソケットは空で、次の可読は来ない）
    fn close_notify_at_the_cap<S>((mut s, sock, total): (S, UnixStream, usize))
    where
        S: AsyncReadRent + AsRawFd + 'static,
    {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        // 生の読みちょうど `FILL_READS` 回分
        assert!((LIMIT - 16384 + 1..=LIMIT).contains(&total), "{total}");
        let got = crate::runtime::block_on(async move {
            crate::runtime::time::timeout(util::LIMIT, read_ready_loop(&mut s))
                .await
                .ok()
        });
        // 打ち切った待ちの op を残したままスレッドを終えない（B-118）
        crate::runtime::shutdown_thread();
        drop(sock);
        assert_eq!(got, Some(Vec::new()), "the close_notify was missed");
    }

    #[test]
    fn b880_server_close_notify_at_the_read_cap_is_eof() {
        close_notify_at_the_cap(server_side(LIMIT - 8192, |c| c.send_close_notify()));
    }

    #[test]
    fn b880_client_close_notify_at_the_read_cap_is_eof() {
        close_notify_at_the_cap(client_side(LIMIT - 8192, |c| c.send_close_notify()));
    }
}

// ====================
// テスト
// ====================

#[cfg(test)]
mod tests {
    /// F-321: スレッドの写しは値ごとに 1 回だけ作り、値が差し替わったら作り直す
    #[test]
    fn local_value_copies_once_per_value() {
        use super::{local_value, LocalValue};
        use bytes::Bytes;
        use std::cell::RefCell;
        use std::sync::Arc;
        thread_local! {
            static T: RefCell<LocalValue> =
                const { RefCell::new(LocalValue { src: None, local: Bytes::new() }) };
        }
        let v1 = Arc::new(Bytes::from_static(b"one"));
        let a = local_value(&T, &v1);
        let b = local_value(&T, &v1);
        assert_eq!(&a[..], b"one");
        assert_eq!(a.as_ptr(), b.as_ptr());
        assert_ne!(a.as_ptr(), v1.as_ptr());
        let v2 = Arc::new(Bytes::from_static(b"two"));
        assert_eq!(&local_value(&T, &v2)[..], b"two");
    }

    /// B-661: `TlsRecordEdge` はどこで区切って渡されてもレコードの見出しを追い、レコードの境目でだけ `at_boundary` が
    /// 真になる。TLS のレコードに見えない見出し（種別・版・長さ）は偽
    #[test]
    fn b661_record_edge_follows_records_split_anywhere() {
        use super::TlsRecordEdge;
        // 本文 3 バイトの application_data・本文 0 バイトの application_data・本文 300 バイトの handshake
        let mut wire = vec![23, 3, 3, 0, 3, 1, 2, 3, 23, 3, 3, 0, 0, 22, 3, 3, 1, 44];
        wire.resize(wire.len() + 300, 7);
        let ends = [8, 13, wire.len()];
        let mut edge = TlsRecordEdge::default();
        for (i, b) in wire.iter().enumerate() {
            assert!(edge.follow(std::slice::from_ref(b)));
            assert_eq!(
                edge.at_boundary(),
                ends.contains(&(i + 1)),
                "after {} bytes",
                i + 1
            );
        }
        for cut in 0..=wire.len() {
            let mut edge = TlsRecordEdge::default();
            assert!(edge.follow(&wire[..cut]));
            assert_eq!(
                edge.at_boundary(),
                cut == 0 || ends.contains(&cut),
                "cut at {cut}"
            );
            assert!(edge.follow(&wire[cut..]));
            assert!(edge.at_boundary(), "cut at {cut}");
        }
        // 長さは rustls と同じく 2^14 + 2048（0x4800）から断り、2^14 + 2047 は受け付ける
        for bad in [[24u8, 3, 3, 0, 1], [23, 2, 3, 0, 1], [23, 3, 3, 0x48, 0x00]] {
            assert!(!TlsRecordEdge::default().follow(&bad), "{bad:?}");
        }
        assert!(TlsRecordEdge::default().follow(&[23, 3, 3, 0x47, 0xff]));
    }

    // B-16: splice パイプの checkout/return プールの回帰テスト。
    // 各テストは独立スレッドで実行されるため thread_local プールは常に空から始まる。
    // splice プール（SPLICE_PIPE_POOL / get_splice_pipe 等）は Linux 専用
    // （`all(veil_ktls, target_os = "linux")`）のため、テストも同じ cfg でゲートする
    // （FreeBSD kTLS では veil_ktls は立つが splice は無く、以前はテストビルドが壊れた）。
    #[cfg(all(veil_ktls, target_os = "linux"))]
    mod splice_pipe_pool {
        use super::super::*;

        fn pool_len() -> usize {
            SPLICE_PIPE_POOL.with(|p| p.borrow().len())
        }

        /// 複数のガードを同時に保持できること（旧実装では 2 回目の取得で
        /// `RefCell` 二重借用 panic した経路の回帰テスト）。
        #[test]
        fn test_concurrent_guards_do_not_panic() {
            let a = get_splice_pipe().expect("pipe a");
            let b = get_splice_pipe().expect("pipe b");
            // 別々のパイプが払い出される（同一パイプの並行使用によるデータ混線がない）
            assert_ne!(a.read_fd(), b.read_fd());
            assert_ne!(a.write_fd(), b.write_fd());
            drop(a);
            drop(b);
            assert_eq!(pool_len(), 2);
        }

        /// 空のパイプは Drop でプールへ返却され、次の取得で再利用されること。
        #[test]
        fn test_reuses_clean_pipe() {
            let pipe = get_splice_pipe().expect("pipe");
            let fd = pipe.read_fd();
            drop(pipe);
            assert_eq!(pool_len(), 1);
            let pipe2 = get_splice_pipe().expect("pipe2");
            assert_eq!(pipe2.read_fd(), fd);
        }

        /// 残データのあるパイプは返却されず破棄されること（データ混線防止）。
        #[test]
        fn test_discards_dirty_pipe() {
            let pipe = get_splice_pipe().expect("pipe");
            let buf = [0u8; 8];
            let n = unsafe {
                libc::write(
                    pipe.write_fd(),
                    buf.as_ptr() as *const libc::c_void,
                    buf.len(),
                )
            };
            assert_eq!(n, 8);
            drop(pipe);
            assert_eq!(pool_len(), 0);
        }

        /// プールが上限を超えて肥大化しないこと。
        #[test]
        fn test_respects_max() {
            let guards: Vec<_> = (0..SPLICE_PIPE_POOL_MAX + 8)
                .map(|_| get_splice_pipe().expect("pipe"))
                .collect();
            drop(guards);
            assert_eq!(pool_len(), SPLICE_PIPE_POOL_MAX);
        }
    }

    // B-44: バックエンドコネクションプールが max_idle まで保持し、それ以上は
    // 最古のものから破棄することの回帰テスト（BACKEND_POOL_MAX_IDLE_PER_HOST = 256）。
    // ダミー接続に socketpair(2) を使うため unix 限定（Windows に AF_UNIX socketpair は無い）。
    #[cfg(unix)]
    mod http_connection_pool {
        use super::super::*;

        /// テスト用のダミー TcpStream を作る（socketpair の片端を io_uring TcpStream として
        /// ラップする）。put/get の保持数検証のみが目的でデータの送受信は行わない。
        fn dummy_tcp_stream() -> TcpStream {
            let mut fds = [0 as std::os::unix::io::RawFd; 2];
            let ret =
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
            assert_eq!(ret, 0, "socketpair failed");
            // 片方はテスト側で即座にクローズし、もう片方を TcpStream にラップする。
            unsafe { libc::close(fds[1]) };
            unsafe { TcpStream::from_raw_fd(fds[0]) }
        }

        #[test]
        fn test_put_respects_max_idle_256() {
            // 256 本超の fd を同時に保持する。macOS の既定 soft limit は 256 なので、
            // 本番の起動処理と同じく soft を引き上げてから行う。
            crate::system::raise_nofile_limit();
            let mut pool = HttpConnectionPool::new();
            let key = "example.test:80";
            for _ in 0..(BACKEND_POOL_MAX_IDLE_PER_HOST + 8) {
                pool.put(
                    key,
                    dummy_tcp_stream(),
                    BACKEND_POOL_MAX_IDLE_PER_HOST,
                    BACKEND_POOL_IDLE_TIMEOUT_SECS,
                );
            }
            let len = pool.connections.get(key).map(|q| q.len()).unwrap_or(0);
            assert_eq!(
                len, BACKEND_POOL_MAX_IDLE_PER_HOST,
                "pool should retain exactly max_idle (256) connections, discarding oldest"
            );
        }

        #[test]
        fn test_put_below_max_idle_retains_all() {
            let mut pool = HttpConnectionPool::new();
            let key = "example.test:80";
            let n = 10;
            for _ in 0..n {
                pool.put(
                    key,
                    dummy_tcp_stream(),
                    BACKEND_POOL_MAX_IDLE_PER_HOST,
                    BACKEND_POOL_IDLE_TIMEOUT_SECS,
                );
            }
            let len = pool.connections.get(key).map(|q| q.len()).unwrap_or(0);
            assert_eq!(len, n, "below max_idle, all connections should be retained");
        }
    }

    // B-101: 蓄積バッファプールは空かつ一意所有・初期容量規模のものだけを受け取る。
    #[test]
    fn b101_accum_buf_pool_rules() {
        use super::{accum_buf_get, accum_buf_put, ACCUM_BUF_INIT, ACCUM_BUF_POOL, BUF_SIZE};
        let b = accum_buf_get();
        assert!(b.capacity() >= ACCUM_BUF_INIT && b.capacity() < BUF_SIZE);

        // 切り出した Bytes が生きている確保は戻らない
        let mut b = accum_buf_get();
        b.extend_from_slice(b"GET / HTTP/1.1\r\n\r\n");
        let head = b.split_to(b.len()).freeze();
        accum_buf_put(b);
        assert_eq!(ACCUM_BUF_POOL.with(|p| p.borrow().len()), 0);
        drop(head);

        // 中身が残っているものは戻らない
        let mut b = accum_buf_get();
        b.extend_from_slice(b"x");
        accum_buf_put(b);
        assert_eq!(ACCUM_BUF_POOL.with(|p| p.borrow().len()), 0);

        // 大きく伸びたものは戻らない
        let mut b = accum_buf_get();
        b.reserve(BUF_SIZE * 2);
        accum_buf_put(b);
        assert_eq!(ACCUM_BUF_POOL.with(|p| p.borrow().len()), 0);

        // 空・一意所有なら戻り、次の get で再利用される
        accum_buf_put(accum_buf_get());
        assert_eq!(ACCUM_BUF_POOL.with(|p| p.borrow().len()), 1);
        let _ = accum_buf_get();
        assert_eq!(ACCUM_BUF_POOL.with(|p| p.borrow().len()), 0);
    }
}

// B-228: データとして取り出す Vec は有効長で切ってある（未初期化・前の要求の残りを含めない）。
#[cfg(test)]
mod safe_read_buffer_tests {
    use super::*;

    #[test]
    fn into_truncated_returns_only_valid_bytes() {
        let mut b = SafeReadBuffer::new(64);
        b.inner[..3].copy_from_slice(b"abc");
        b.set_valid_len(3);
        assert_eq!(b.as_valid_slice(), b"abc");
        assert_eq!(b.into_truncated(), b"abc");
        let mut b = SafeReadBuffer::new(64);
        b.set_valid_len(1000);
        assert_eq!(b.valid_len(), 64);
    }
}

/// B-729: スレッドの終わりのスレッドローカルの破棄の中で、値の drop がこのファイルのプールへ返しても abort しない
/// （プールが先に破棄されていたら返さずに解放する）。保持を先に使う順（プールが先に破棄される）と後に使う順の両方
#[cfg(test)]
mod b729_tests {
    use super::*;
    use crate::runtime::exit_order::{exit_order_tests, OnDrop};

    /// 読みのバッファ（`proxy::h2` の `PooledBuf` の drop が `buf_put` で返す）
    fn read_buffer() -> OnDrop<impl FnOnce()> {
        let b = buf_get();
        OnDrop::new(move || buf_put(b))
    }
    exit_order_tests!(read_buffer_at_thread_exit, read_buffer);

    /// splice のパイプ（`PooledSplicePipe` の drop がプールへ返す）
    #[cfg(all(veil_ktls, target_os = "linux"))]
    fn splice_pipe() -> PooledSplicePipe {
        get_splice_pipe().expect("pipe")
    }
    #[cfg(all(veil_ktls, target_os = "linux"))]
    exit_order_tests!(splice_pipe_at_thread_exit, splice_pipe);

    /// 上流の接続のプール（`HTTP_POOL` と同じ型）に、ランタイムに登録した（読みを一度待った）接続を入れたもの。
    /// reactor の登録の解除は前から `try_with`、io_uring の接続の drop は閉じるだけで、直す前から abort しない（網羅のため）
    #[cfg(unix)]
    fn pool_with_idle_connection() -> Option<(HttpConnectionPool, std::os::unix::net::UnixStream)> {
        use std::future::Future as _;
        use std::os::unix::io::IntoRawFd as _;
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return None;
        }
        let (a, b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        a.set_nonblocking(true).expect("nonblocking");
        let fd = a.into_raw_fd();
        let stream = crate::runtime::block_on(async move {
            // SAFETY: socketpair が返した所有 fd を一度だけ移す
            let mut stream = unsafe { TcpStream::from_raw_fd(fd) };
            {
                let mut read = std::pin::pin!(crate::runtime::io::AsyncReadRent::read(
                    &mut stream,
                    vec![0u8; 8]
                ));
                std::future::poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
            }
            stream
        });
        let mut pool = HttpConnectionPool::new();
        pool.put("b729", stream, 4, 60);
        Some((pool, b))
    }
    #[cfg(unix)]
    exit_order_tests!(connection_pool_at_thread_exit, pool_with_idle_connection);
}
