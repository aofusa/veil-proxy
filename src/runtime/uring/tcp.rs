//! 非同期 TcpListener / TcpStream
//!
//! io_uring の ACCEPT / READ / WRITE / CONNECT オペコードを使用した
//! 非同期 TCP ソケット実装（io_uring。reactor 版と同じ API）。
//!
//! ## 設計
//!
//! - 所有権ベース I/O: `read(buf)` / `write(buf)` はバッファの所有権を取り、
//!   完了時に返却する（io_uring のゼロコピーモデルに合わせた設計）
//! - `readable()` / `writable()` は POLL_ADD を使用して準備完了を待つ
//! - ノンブロッキングソケットを使用し、libc::read/write と組み合わせて使用可能
//! - Future は SQE を積むだけで、提出は実行器がまとめて行う（F-300）。op を持ったまま drop された
//!   Future は `detach_op` が SQ を流すので、fd が閉じられるときに未提出の SQE は残らない
//!   （`executor::submit_sqes` の説明を参照）。この `detach_op` を通らない drop を足さない

#![warn(clippy::undocumented_unsafe_blocks)]

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::unix::io::{AsRawFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll};

#[cfg(feature = "http2")]
use crate::runtime::buf::WriteBatch;
use crate::runtime::buf::{IoBuf, IoBufMut, BATCH_IOV};
use crate::runtime::executor::{
    alloc_op, cancel_op, detach_op, peek_op_result, remove_op, set_op_waker, take_op_result,
    with_ring, OpGuard,
};
use crate::runtime::ring::{
    IORING_OP_ACCEPT, IORING_OP_CONNECT, IORING_OP_POLL_ADD, IORING_OP_RECV, IORING_OP_SEND,
    IORING_OP_SENDMSG,
};

// POLL イベントフラグ
const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;

// SO_* ソケットオプション
const TCP_NODELAY: libc::c_int = 1;

// ====================
// ソケットアドレス変換ユーティリティ
// ====================

/// SocketAddr を libc::sockaddr_storage に変換する
fn sockaddr_to_storage(addr: &SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: sockaddr_storage は整数とバイト配列だけの POD で、全ビット 0 が有効な初期値。
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len = match addr {
        SocketAddr::V4(v4) => {
            // SAFETY: storage は sockaddr_in を収める大きさ・アラインメントの sockaddr_storage で、可変参照は storage を排他借用している間だけ使う。
            let sin = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as _;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        SocketAddr::V6(v6) => {
            // SAFETY: storage は sockaddr_in6 を収める大きさ・アラインメントの sockaddr_storage で、可変参照は storage を排他借用している間だけ使う。
            let sin6 = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as _;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_addr.s6_addr = v6.ip().octets();
            sin6.sin6_flowinfo = v6.flowinfo();
            sin6.sin6_scope_id = v6.scope_id();
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    };
    (storage, len)
}

/// libc::sockaddr_storage を SocketAddr に変換する
fn storage_to_sockaddr(storage: &libc::sockaddr_storage) -> io::Result<SocketAddr> {
    match storage.ss_family as libc::c_int {
        libc::AF_INET => {
            // SAFETY: ss_family が AF_INET なので storage の中身は sockaddr_in。sockaddr_storage は sockaddr_in に十分な大きさとアラインメントを持つ。
            let sin = unsafe { &*(storage as *const _ as *const libc::sockaddr_in) };
            // s_addr はネットワークバイトオーダ。Ipv4Addr::from(u32) はホストオーダの u32 を
            // a.b.c.d として解釈するため from_be 後の値をそのまま渡す。以前は
            // from_be(...).to_ne_bytes() で二重変換して IP が逆順（例: 127.0.0.1 → 1.0.0.127）
            // になっていた。これは accept が返すクライアント IP を破壊し、IP ハッシュ・
            // source_ip 条件・アクセスログ等を誤らせる重大バグだった。
            let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            let port = u16::from_be(sin.sin_port);
            Ok(SocketAddr::V4(std::net::SocketAddrV4::new(ip, port)))
        }
        libc::AF_INET6 => {
            // SAFETY: ss_family が AF_INET6 なので storage の中身は sockaddr_in6。sockaddr_storage は sockaddr_in6 に十分な大きさとアラインメントを持つ。
            let sin6 = unsafe { &*(storage as *const _ as *const libc::sockaddr_in6) };
            let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let port = u16::from_be(sin6.sin6_port);
            Ok(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip,
                port,
                sin6.sin6_flowinfo,
                sin6.sin6_scope_id,
            )))
        }
        family => Err(io::Error::other(format!(
            "unsupported address family: {}",
            family
        ))),
    }
}

/// ソケット `fd` の自分の側の名前（`getsockname`）。ストリームを持たない呼び出し元（HTTP/2 の要求のタスク・Proxy-Wasm の
/// 接続の両端）が接続の fd だけで読む（B-562）。アドレスの族を先に見て、AF_UNIX は `sun_path` をそのまま返す（エラーの
/// 文字列を作らない）
pub fn socket_local_name(fd: RawFd) -> io::Result<crate::runtime::handle::LocalName> {
    // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: storage と len は生存する可変領域で len は storage の大きさ。fd が閉じていれば EBADF を返すだけ。
    let ret =
        unsafe { libc::getsockname(fd, &mut storage as *mut _ as *mut libc::sockaddr, &mut len) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    if storage.ss_family as libc::c_int == libc::AF_UNIX {
        // SAFETY: ss_family が AF_UNIX なので storage の中身は sockaddr_un。sockaddr_storage は sockaddr_un より大きく、
        // 整列も満たす。
        let sun = unsafe { &*(&storage as *const _ as *const libc::sockaddr_un) };
        // `sun_path` の位置（Linux は族の 2 バイトの後、BSD・macOS は長さと族の 1 バイトずつの後）
        let off = sun.sun_path.as_ptr() as usize - sun as *const libc::sockaddr_un as usize;
        let n = (len as usize).saturating_sub(off).min(sun.sun_path.len());
        let mut path = [0u8; 108];
        for (d, s) in path.iter_mut().zip(&sun.sun_path[..n]) {
            // `c_char` は i8 の環境と u8 の環境がある（どちらも同じビットのまま 1 バイトにする）
            *d = s.to_ne_bytes()[0];
        }
        return Ok(crate::runtime::handle::LocalName::Unix { path, len: n });
    }
    storage_to_sockaddr(&storage).map(crate::runtime::handle::LocalName::Inet)
}

/// ノンブロッキングソケットを作成する
fn create_nonblocking_socket(domain: libc::c_int) -> io::Result<RawFd> {
    // SAFETY: socket(2) は整数引数のみを取り、失敗は直後に fd < 0 で検査する。
    let fd = unsafe {
        libc::socket(
            domain,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

// ====================
// TcpListener
// ====================

/// 非同期 TCP リスナー
pub struct TcpListener {
    fd: RawFd,
    /// AF_UNIX リスナーかどうか（F-164）。`accept` 時の peer アドレス取得を
    /// 分岐させるための唯一のフラグ。ホットパスへの影響は accept 経路の
    /// 1 分岐のみに限定する（型は増やさない）。
    is_unix: bool,
}

impl TcpListener {
    /// アドレスにバインドしてリッスンを開始する
    #[allow(clippy::disallowed_methods)] // 起動・リロード時のリスナー作成のみ（ホットパス外）
    pub fn bind(addr: impl std::net::ToSocketAddrs) -> io::Result<Self> {
        let addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no address"))?;

        let domain = if addr.is_ipv6() {
            libc::AF_INET6
        } else {
            libc::AF_INET
        };
        let fd = create_nonblocking_socket(domain)?;

        // SO_REUSEADDR
        let optval: libc::c_int = 1;
        // SAFETY: fd は create_nonblocking_socket が返した有効なソケット。optval は c_int を指し長さはその大きさ。失敗しても致命ではないので戻り値は見ない。
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &optval as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let (storage, len) = sockaddr_to_storage(&addr);
        // SAFETY: fd は有効なソケット。storage は sockaddr_to_storage が len バイト分を初期化した sockaddr_storage。
        let ret = unsafe { libc::bind(fd, &storage as *const _ as *const libc::sockaddr, len) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            // SAFETY: 所有している fd を 1 回だけ閉じる（errno は先に読んだ）
            unsafe { libc::close(fd) };
            return Err(e);
        }

        // SAFETY: fd は bind 済みの有効なソケット。listen は整数引数のみを取る。
        let ret = unsafe { libc::listen(fd, 1024) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            // SAFETY: 所有している fd を 1 回だけ閉じる（errno は先に読んだ）
            unsafe { libc::close(fd) };
            return Err(e);
        }

        Ok(Self { fd, is_unix: false })
    }

    /// SO_REUSEPORT を設定してバインドする
    #[allow(clippy::disallowed_methods)] // 起動・リロード時のリスナー作成のみ（ホットパス外）
    pub fn bind_reuse_port(addr: impl std::net::ToSocketAddrs) -> io::Result<Self> {
        let addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no address"))?;

        let domain = if addr.is_ipv6() {
            libc::AF_INET6
        } else {
            libc::AF_INET
        };
        let fd = create_nonblocking_socket(domain)?;

        let optval: libc::c_int = 1;
        // SAFETY: fd は create_nonblocking_socket が返した有効なソケット。optval は c_int を指し長さはその大きさ。失敗しても致命ではないので戻り値は見ない。
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &optval as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                &optval as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let (storage, len) = sockaddr_to_storage(&addr);
        // SAFETY: fd は有効なソケット。storage は sockaddr_to_storage が len バイト分を初期化した sockaddr_storage。
        let ret = unsafe { libc::bind(fd, &storage as *const _ as *const libc::sockaddr, len) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            // SAFETY: 所有している fd を 1 回だけ閉じる（errno は先に読んだ）
            unsafe { libc::close(fd) };
            return Err(e);
        }

        // SAFETY: fd は bind 済みの有効なソケット。listen は整数引数のみを取る。
        let ret = unsafe { libc::listen(fd, 1024) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            // SAFETY: 所有している fd を 1 回だけ閉じる（errno は先に読んだ）
            unsafe { libc::close(fd) };
            return Err(e);
        }

        Ok(Self { fd, is_unix: false })
    }

    /// 新しい接続を非同期で受け入れる（io_uring ACCEPT）
    pub fn accept(&self) -> Accept<'_> {
        Accept {
            listener_fd: self.fd,
            is_unix: self.is_unix,
            user_data: 0,
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値（カーネルが accept 時に上書きする）。
            addr_storage: Box::new(unsafe { std::mem::zeroed() }),
            addr_len: Box::new(std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t),
            submitted: false,
            _marker: std::marker::PhantomData,
        }
    }

    /// 既存の AF_UNIX リスナー fd から `TcpListener` を作る（F-164）。
    ///
    /// `server::bind_unix_listener` が 1 度だけ bind+listen した共有 fd を、
    /// 各ワーカーが `dup(2)` した自分専用の fd で呼び出す想定（fd はワーカーごとに
    /// 独立に close される）。AF_UNIX には `SO_REUSEPORT` が無いため、TCP の
    /// `bind_reuse_port` とは異なる経路で各ワーカーの `TcpListener` を用意する。
    ///
    /// # Safety
    /// `fd` は listen 済みの有効な AF_UNIX ソケット fd であり、この `TcpListener`
    /// が所有権を持つこと（Drop で close される）。
    #[cfg(unix)]
    pub unsafe fn from_raw_fd_unix(fd: RawFd) -> Self {
        Self { fd, is_unix: true }
    }

    /// ローカルアドレスを取得する
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: self.fd は有効なソケット。storage と len は生存する可変領域で len は storage の大きさ。
        let ret = unsafe {
            libc::getsockname(
                self.fd,
                &mut storage as *mut _ as *mut libc::sockaddr,
                &mut len,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        storage_to_sockaddr(&storage)
    }

    /// 受理待ちの列に溜まっている接続を、待たずに最大 `max_batch` 件まで受理する（B-497。reactor の
    /// `accept_batch`〈F-155〉と同じ）。受理した接続はその場で `on_conn` へ渡す（中間の `Vec` を作らない）。
    ///
    /// `Accept`（`IORING_OP_ACCEPT`）は実行器の 1 周回に 1 件しか終わらない。多数の接続が一度に来ると
    /// （接続の集約〈F-303〉が少数のワーカーへ寄せたとき等）、忙しいワーカーでは最後の接続の受理が数秒遅れて
    /// いた。`Accept` が終わった直後に呼び、溜まった分を同じ周回で受理する。リスナーは `O_NONBLOCK`
    /// （`create_nonblocking_socket`・`bind_unix_listener` の `SOCK_NONBLOCK`）なので `accept4(2)` は待たない。
    ///
    /// `EINTR` は内側でやり直す。列が尽きたら（`EAGAIN`）それまでの件数を返す。アドレスを変換できない
    /// 1 件は捨てて次へ進む（fd は `TcpStream` の `Drop` で閉じる）。それ以外のエラーは、それまでに受理した分を
    /// `on_conn` へ渡した上で返す。
    pub fn accept_batch<F>(&self, max_batch: usize, mut on_conn: F) -> io::Result<usize>
    where
        F: FnMut(TcpStream, SocketAddr),
    {
        let mut count = 0usize;
        while count < max_batch {
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
            let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            // SAFETY: self.fd は有効なリスナー。storage と len は生存する可変領域で len は storage の大きさ。
            let fd = unsafe {
                libc::accept4(
                    self.fd,
                    &mut storage as *mut _ as *mut libc::sockaddr,
                    &mut len,
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    _ => return Err(e),
                }
            }
            // 先に TcpStream を作る（アドレスの変換に失敗しても Drop で fd を閉じる。`Accept::poll` と同じ順）
            let stream = TcpStream { fd };
            // F-164: AF_UNIX は sockaddr_un を SocketAddr へ変換できないので `Accept` と同じプレースホルダ
            let peer_addr = if self.is_unix {
                SocketAddr::from(([127, 0, 0, 1], 0))
            } else {
                match storage_to_sockaddr(&storage) {
                    Ok(a) => a,
                    Err(_) => continue,
                }
            };
            on_conn(stream, peer_addr);
            count += 1;
        }
        Ok(count)
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        // SAFETY: self.fd は TcpListener が所有する有効なソケットで、Drop により 1 度だけ閉じる。
        unsafe { libc::close(self.fd) };
    }
}

impl AsRawFd for TcpListener {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

// ====================
// Accept Future
// ====================

/// accept Future（IORING_OP_ACCEPT）
pub struct Accept<'a> {
    listener_fd: RawFd,
    /// AF_UNIX リスナーかどうか（F-164）。`true` の場合、peer アドレスは
    /// `sockaddr_un` を持たないプレースホルダ `127.0.0.1:0` を返す。
    is_unix: bool,
    user_data: u64,
    addr_storage: Box<libc::sockaddr_storage>,
    addr_len: Box<libc::socklen_t>,
    submitted: bool,
    _marker: std::marker::PhantomData<&'a TcpListener>,
}

impl<'a> Future for Accept<'a> {
    type Output = io::Result<(TcpStream, SocketAddr)>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            let user_data = alloc_op();
            self.user_data = user_data;

            let listener_fd = self.listener_fd;
            let addr_ptr = self.addr_storage.as_mut() as *mut libc::sockaddr_storage;
            let addr_len_ptr = self.addr_len.as_mut() as *mut libc::socklen_t;

            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_ACCEPT;
                    sqe.fd = listener_fd;
                    sqe.addr_or_splice_off_in = addr_ptr as u64;
                    sqe.off_or_addr2 = addr_len_ptr as u64;
                    sqe.op_flags = (libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE スロットを確保できず。op を解放し WouldBlock で
                // graceful に失敗する（submitted を立てないためハングしない。accept ループは
                // 次イテレーションで再試行する）。
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match peek_op_result(self.user_data) {
            Some(res) => {
                take_op_result(self.user_data);
                if res < 0 {
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    let fd = res;
                    // F-164: AF_UNIX は sockaddr_un を SocketAddr へ変換できないため、
                    // プレースホルダを返す（IP ブロックリスト・アクセスログはこの値を見る）。
                    // F-280: 変換に失敗しても accept 済みの fd を漏らさない（TcpStream の Drop で閉じる）
                    let stream = TcpStream { fd };
                    let peer_addr = if self.is_unix {
                        SocketAddr::from(([127, 0, 0, 1], 0))
                    } else {
                        storage_to_sockaddr(&self.addr_storage)?
                    };
                    Poll::Ready(Ok((stream, peer_addr)))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Accept<'_> {
    fn drop(&mut self) {
        // 提出済みかつ未 take（タイムアウト等で in-flight のまま drop された）の場合、
        // カーネルは addr バッファに書き込む可能性があるため、バッファを生かしたまま
        // detach し、ASYNC_CANCEL で孤立 accept を除去する。accept が接続を確保済み
        // だった場合は、その fd を後始末でクローズする（接続を奪ったまま放置しない）。
        if self.submitted {
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。実体のカーネル参照はこの置換で取り出した旧 Box を OpGuard に移して延命する。
            let storage = std::mem::replace(
                &mut self.addr_storage,
                Box::new(unsafe { std::mem::zeroed() }),
            );
            let len = std::mem::replace(&mut self.addr_len, Box::new(0));
            detach_op(
                self.user_data,
                OpGuard::Cleanup(Box::new(move |res| {
                    // op の完了/キャンセルが確定したのでここで解放する。
                    drop(storage);
                    drop(len);
                    if res >= 0 {
                        // accept が成功して fd を得ていたが Future は消えている → クローズ。
                        // SAFETY: res は accept が成功して得た fd で、この Future だけが所有する。他に所有者がいないのでここで 1 度だけ閉じる。
                        unsafe { libc::close(res) };
                    }
                })),
            );
        }
    }
}

// ====================
// TcpStream
// ====================

/// 非同期 TCP ストリーム
pub struct TcpStream {
    pub(crate) fd: RawFd,
}

impl TcpStream {
    /// raw fd から作成する
    ///
    /// # Safety
    /// `fd` は有効なソケット FD であること
    pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
        Self { fd }
    }

    /// アドレスに非同期で接続する（io_uring CONNECT）
    pub fn connect(addr: SocketAddr) -> Connect {
        Connect {
            addr,
            fd: -1,
            user_data: 0,
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値（connect 時に書き込む）。
            addr_storage: Box::new(unsafe { std::mem::zeroed() }),
            addr_len: 0,
            submitted: false,
        }
    }

    /// AF_UNIX パスに非同期で接続する（io_uring CONNECT、F-170）。
    ///
    /// **新しい io_uring オペコードは増やさない**: 既存の `IORING_OP_CONNECT` を
    /// AF_UNIX ソケット + `sockaddr_un` で発行するだけで、TCP 経路（`Connect`）と
    /// SQE の構築ロジック（生成 → addr 詰め → submit → 後始末）を共有する。
    ///
    /// `sockaddr_un` の構築はパスに対して純粋なので、Future 生成時（この関数内）で
    /// 組み立てておき、`poll` 側は完成済みの `sockaddr` + `len` を使うだけにする
    /// （接続確立ごとに `PathBuf` を確保しない。フェーズ1 レビュー指摘）。パスが
    /// `sun_path` に収まらない場合は初回 `poll` で `Poll::Ready(Err(..))` を返す。
    pub fn connect_unix(path: &std::path::Path) -> ConnectUnix {
        let (addr_storage, addr_len, build_err) = match build_sockaddr_un_storage(path) {
            Ok((storage, len)) => (Box::new(storage), len, None),
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値（エラー時は使われない）。
            Err(e) => (Box::new(unsafe { std::mem::zeroed() }), 0, Some(e)),
        };
        ConnectUnix {
            build_err,
            fd: -1,
            user_data: 0,
            addr_storage,
            addr_len,
            submitted: false,
        }
    }

    /// 文字列アドレス（"host:port"、または F-170 の `unix:<path>` 表記）から接続する
    ///
    /// ホスト名の解決は `runtime::dns::resolve`（offload + ワーカーごとのキャッシュ。B-107）。
    pub async fn connect_str(addr: &str) -> io::Result<TcpStream> {
        if let Some(path) = addr.strip_prefix("unix:") {
            return TcpStream::connect_unix(std::path::Path::new(path)).await;
        }
        // B-107: ホスト名は offload で解決する（同期 getaddrinfo でイベントループを止めない）。
        // B-180: 解決したアドレスを順に試す（localhost が ::1 と 127.0.0.1 の両方になる等）。
        crate::runtime::dns::connect_each(addr, TcpStream::connect).await
    }

    /// バッファに非同期で読み込む（io_uring RECV）
    ///
    /// バッファの所有権を取り、完了時に `(Result<usize>, T)` を返す。
    pub fn read<T: IoBufMut>(&self, buf: T) -> ReadFuture<T> {
        ReadFuture {
            fd: self.fd,
            buf: Some(buf),
            user_data: 0,
            submitted: false,
        }
    }

    /// `wait` の間だけ RECV で待つ（F-205: HTTP/1.1 のキープアライブで次の要求を 1 回の操作で受ける）。
    ///
    /// 戻り値の `None` は「`wait` の間に何も届かず、RECV を取り消した」（バッファは返る。呼び出し側は
    /// バッファを持たない待ち方に切り替える）。期限が来ても op は捨てずに ASYNC_CANCEL を投げて CQE を待つので、
    /// 取り消しと行き違いで届いたデータも失わない（`ReadFuture` を drop すると失う。F-116）。
    pub fn read_within<T: IoBufMut>(&self, buf: T, wait: std::time::Duration) -> ReadWithin<T> {
        ReadWithin {
            fd: self.fd,
            buf: Some(buf),
            user_data: 0,
            submitted: false,
            sleep: super::timer::sleep(wait),
            cancelled: false,
        }
    }

    /// バッファを非同期で書き込む（io_uring SEND）
    ///
    /// バッファの所有権を取り、完了時に `(Result<usize>, T)` を返す。
    pub fn write<T: IoBuf>(&self, buf: T) -> WriteFuture<T> {
        WriteFuture {
            fd: self.fd,
            buf: Some(buf),
            user_data: 0,
            submitted: false,
        }
    }

    /// 2 つの不連続バッファを 1 回の SENDMSG（scatter-gather）で書き込む（F-59）
    ///
    /// ヘッダ + ボディのようにメモリ上不連続な 2 バッファを、コピー・連結なしに
    /// 1 SQE / 1 CQE で送出する。`skip` は 2 バッファを連結とみなした先頭からの
    /// 送信済みバイト数（部分送信の継続用）。
    pub fn writev2<A: IoBuf, B: IoBuf>(&self, a: A, b: B, skip: usize) -> SendMsgFuture<A, B> {
        SendMsgFuture {
            fd: self.fd,
            bufs: Some((a, b)),
            skip,
            state: None,
            user_data: 0,
            submitted: false,
        }
    }

    /// 2 つの不連続バッファを全量書き込む（F-59: SENDMSG scatter-gather）
    ///
    /// 部分送信（short write）時は送信済みオフセットを進めて iovec を再構築し、
    /// 全量送出まで SENDMSG を再発行する。バッファのコピーは一切発生しない。
    pub async fn write_all_vectored<A: IoBuf, B: IoBuf>(
        &self,
        a: A,
        b: B,
    ) -> (io::Result<()>, A, B) {
        let total = a.bytes_init() + b.bytes_init();
        let mut sent = 0usize;
        let (mut a, mut b) = (a, b);
        while sent < total {
            let (res, ra, rb) = self.writev2(a, b, sent).await;
            a = ra;
            b = rb;
            match res {
                Ok(0) => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "sendmsg returned zero",
                        )),
                        a,
                        b,
                    );
                }
                Ok(n) => sent += n,
                Err(e) => return (Err(e), a, b),
            }
        }
        (Ok(()), a, b)
    }

    /// `batch` を全量書き込む（B-1363: SENDMSG の scatter-gather。部分送信は、書けた分の後ろから iovec を組み直して
    /// 続ける。本文は写さない）。`batch` は返すので、入れ物を使い回せる
    #[cfg(feature = "http2")]
    pub(crate) async fn write_all_batch(&self, batch: WriteBatch) -> (io::Result<()>, WriteBatch) {
        let total = batch.total();
        let mut sent = 0usize;
        let mut batch = batch;
        while sent < total {
            let (res, returned) = SendBatchFuture {
                fd: self.fd,
                batch: Some(batch),
                skip: sent,
                state: None,
                user_data: 0,
                submitted: false,
            }
            .await;
            batch = returned;
            match res {
                Ok(0) => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "sendmsg returned zero",
                        )),
                        batch,
                    );
                }
                Ok(n) => sent += n,
                Err(e) => return (Err(e), batch),
            }
        }
        (Ok(()), batch)
    }

    /// 読み取り可能になるまで待つ（POLL_ADD POLLIN）
    pub fn readable(&self) -> Readable<'_> {
        Readable {
            fd: self.fd,
            user_data: 0,
            submitted: false,
            _marker: std::marker::PhantomData,
        }
    }

    /// `readable` と同じ（POLL_ADD の完了は実際の readiness。reactor の `readable_confirmed` に対応する）
    pub fn readable_confirmed(&self) -> Readable<'_> {
        self.readable()
    }

    /// 書き込み可能になるまで待つ（POLL_ADD POLLOUT）
    pub fn writable(&self) -> Writable<'_> {
        Writable {
            fd: self.fd,
            user_data: 0,
            submitted: false,
            _marker: std::marker::PhantomData,
        }
    }

    /// TCP_NODELAY を設定する
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        let optval: libc::c_int = if nodelay { 1 } else { 0 };
        // SAFETY: self.fd は有効なソケット。optval は c_int を指し長さはその大きさ。
        let ret = unsafe {
            libc::setsockopt(
                self.fd,
                libc::IPPROTO_TCP,
                TCP_NODELAY,
                &optval as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// ピアアドレスを取得する
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: self.fd は有効なソケット。storage と len は生存する可変領域で len は storage の大きさ。
        let ret = unsafe {
            libc::getpeername(
                self.fd,
                &mut storage as *mut _ as *mut libc::sockaddr,
                &mut len,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        storage_to_sockaddr(&storage)
    }

    /// ローカルアドレスを取得する
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: self.fd は有効なソケット。storage と len は生存する可変領域で len は storage の大きさ。
        let ret = unsafe {
            libc::getsockname(
                self.fd,
                &mut storage as *mut _ as *mut libc::sockaddr,
                &mut len,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        storage_to_sockaddr(&storage)
    }

    /// ソケットをシャットダウンする
    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        let how = match how {
            std::net::Shutdown::Read => libc::SHUT_RD,
            std::net::Shutdown::Write => libc::SHUT_WR,
            std::net::Shutdown::Both => libc::SHUT_RDWR,
        };
        // SAFETY: self.fd は有効なソケット。how は SHUT_RD/SHUT_WR/SHUT_RDWR のいずれか。
        let ret = unsafe { libc::shutdown(self.fd, how) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// ====================
// AsyncReadRent / AsyncWriteRent 実装
// ====================

impl crate::runtime::io::AsyncReadRent for TcpStream {
    fn read<T: crate::runtime::buf::IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        // &self メソッドを &mut self 経由で呼ぶ（内部状態を変更しない）
        let fd = self.fd;
        ReadFuture {
            fd,
            buf: Some(buf),
            user_data: 0,
            submitted: false,
        }
    }
}

impl crate::runtime::io::AsyncWriteRent for TcpStream {
    fn write<T: crate::runtime::buf::IoBuf>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        let fd = self.fd;
        WriteFuture {
            fd,
            buf: Some(buf),
            user_data: 0,
            submitted: false,
        }
    }

    fn shutdown(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> {
        // SHUT_RDWR でシャットダウン（同期操作だが async として wrap）
        let result = TcpStream::shutdown(self, std::net::Shutdown::Both);
        async move { result }
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: self.fd は TcpStream が所有する有効な fd（>= 0 を確認済み）で、Drop により 1 度だけ閉じる。
            unsafe { libc::close(self.fd) };
        }
    }
}

impl AsRawFd for TcpStream {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

// ====================
// Connect Future
// ====================

/// connect Future（IORING_OP_CONNECT）
pub struct Connect {
    addr: SocketAddr,
    fd: RawFd,
    user_data: u64,
    addr_storage: Box<libc::sockaddr_storage>,
    addr_len: libc::socklen_t,
    submitted: bool,
}

impl Future for Connect {
    type Output = io::Result<TcpStream>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            // ソケット作成
            let domain = if self.addr.is_ipv6() {
                libc::AF_INET6
            } else {
                libc::AF_INET
            };
            let fd = match create_nonblocking_socket(domain) {
                Ok(fd) => fd,
                Err(e) => return Poll::Ready(Err(e)),
            };
            self.fd = fd;

            let user_data = alloc_op();
            self.user_data = user_data;

            let (storage, len) = sockaddr_to_storage(&self.addr);
            *self.addr_storage = storage;
            self.addr_len = len;

            let addr_ptr = self.addr_storage.as_ref() as *const libc::sockaddr_storage;
            let addr_len = self.addr_len;

            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_CONNECT;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = addr_ptr as u64;
                    sqe.off_or_addr2 = addr_len as u64;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。ソケットと op を解放し WouldBlock で
                // graceful に失敗する（submitted を立てないためハングしない）。
                // SAFETY: fd は本 Future が作った自分の所有するソケットで、SQE を投入できなかったためカーネルは参照しておらず、ここで 1 度だけ閉じる。
                unsafe { libc::close(fd) };
                self.fd = -1;
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match peek_op_result(self.user_data) {
            Some(res) => {
                take_op_result(self.user_data);
                // 完了。in-flight でなくなったので Drop での detach を抑止する。
                self.submitted = false;
                if res < 0 && res != -libc::EINPROGRESS {
                    let fd = self.fd;
                    self.fd = -1;
                    // SAFETY: fd は本 Future が所有するソケットで、CONNECT 完了後の失敗結果なのでカーネルはもう参照しておらず、ここで 1 度だけ閉じる。
                    unsafe { libc::close(fd) };
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    let fd = self.fd;
                    self.fd = -1; // TcpStream に所有権を移譲
                    Poll::Ready(Ok(TcpStream { fd }))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Connect {
    fn drop(&mut self) {
        if self.submitted {
            // CONNECT が in-flight のまま drop された（connect タイムアウト等）。
            // カーネルは addr_storage を参照中の可能性があるため保持し、ソケット fd は
            // 完了/キャンセルの CQE 到着後にクローズする。正常完了/エラー時は poll が
            // submitted=false かつ fd=-1 にしてから返すため、この分岐には入らない。
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。カーネルが参照中かもしれない旧 Box は detach ガードへ移して延命する。
            let storage = std::mem::replace(
                &mut self.addr_storage,
                Box::new(unsafe { std::mem::zeroed() }),
            );
            let fd = self.fd;
            self.fd = -1;
            detach_op(
                self.user_data,
                OpGuard::Cleanup(Box::new(move |_res| {
                    drop(storage);
                    if fd >= 0 {
                        // SAFETY: fd は本 Future が所有するソケットで、CONNECT の完了/キャンセルの CQE が確定した後なのでカーネルはもう参照しておらず、ここで 1 度だけ閉じる。
                        unsafe { libc::close(fd) };
                    }
                })),
            );
        } else if self.fd >= 0 {
            // SAFETY: fd は本 Future が所有するソケットで、未投入なのでカーネルは参照しておらず、ここで 1 度だけ閉じる。
            unsafe { libc::close(self.fd) };
        }
    }
}

// ====================
// ConnectUnix Future（F-170: UDS バックエンド接続、IORING_OP_CONNECT 共用）
// ====================

/// `path` から `libc::sockaddr_storage`（実体は `sockaddr_un`）を組み立てる。
///
/// `server::bind_unix_listener` と同じ方針（`OsStrExt::as_bytes` でバイト化 →
/// 長さチェック → `sun_path` へコピー）。パスが `sun_path` に収まらない場合は
/// `InvalidInput` で "unix socket path too long" を返す（bind 側と同じ文言）。
/// `sockaddr_storage` は `sockaddr_un` より大きいため、先頭を `sockaddr_un` として
/// 上書きし、`Connect` と同じ `Box<sockaddr_storage>` フィールド型を共有できる。
fn build_sockaddr_un_storage(
    path: &std::path::Path,
) -> io::Result<(libc::sockaddr_storage, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    // SAFETY: sockaddr_storage は sockaddr_un を収める大きさ・アラインメントを持ち、可変参照は storage を排他借用している間だけ使う。
    let addr = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_un) };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path_bytes = path.as_os_str().as_bytes();
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unix socket path too long: {}", path.display()),
        ));
    }
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len =
        (std::mem::size_of::<libc::sa_family_t>() + path_bytes.len() + 1) as libc::socklen_t;
    Ok((storage, addr_len))
}

/// AF_UNIX へ接続する Future（`Connect` と同一の SQE 構築・後始末ロジック）。
pub struct ConnectUnix {
    /// `connect_unix()` 呼び出し時点で `sockaddr_un` 構築（パス長超過）に失敗した
    /// 場合のエラー。成功パスでは常に `None`（`format!` は実行されない）。
    build_err: Option<io::Error>,
    fd: RawFd,
    user_data: u64,
    addr_storage: Box<libc::sockaddr_storage>,
    addr_len: libc::socklen_t,
    submitted: bool,
}

impl Future for ConnectUnix {
    type Output = io::Result<TcpStream>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            if let Some(e) = self.build_err.take() {
                return Poll::Ready(Err(e));
            }

            let fd = match create_nonblocking_socket(libc::AF_UNIX) {
                Ok(fd) => fd,
                Err(e) => return Poll::Ready(Err(e)),
            };
            self.fd = fd;

            let user_data = alloc_op();
            self.user_data = user_data;

            let addr_ptr = self.addr_storage.as_ref() as *const libc::sockaddr_storage;
            let addr_len = self.addr_len;

            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_CONNECT;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = addr_ptr as u64;
                    sqe.off_or_addr2 = addr_len as u64;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24 と同じ扱い: SQ/CQ 枯渇時は graceful に WouldBlock で失敗する。
                // SAFETY: fd は本 Future が作った自分の所有するソケットで、SQE を投入できなかったためカーネルは参照しておらず、ここで 1 度だけ閉じる。
                unsafe { libc::close(fd) };
                self.fd = -1;
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match peek_op_result(self.user_data) {
            Some(res) => {
                take_op_result(self.user_data);
                self.submitted = false;
                if res < 0 && res != -libc::EINPROGRESS {
                    let fd = self.fd;
                    self.fd = -1;
                    // SAFETY: fd は本 Future が所有するソケットで、CONNECT 完了後の失敗結果なのでカーネルはもう参照しておらず、ここで 1 度だけ閉じる。
                    unsafe { libc::close(fd) };
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    let fd = self.fd;
                    self.fd = -1;
                    Poll::Ready(Ok(TcpStream { fd }))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for ConnectUnix {
    fn drop(&mut self) {
        // `Connect::drop` と同一の後始末（in-flight 中は addr_storage をカーネルが
        // 参照している可能性があるため detach ガードへ移す）。
        if self.submitted {
            // SAFETY: sockaddr_storage は POD で、全ビット 0 が有効な初期値。カーネルが参照中かもしれない旧 Box は detach ガードへ移して延命する。
            let storage = std::mem::replace(
                &mut self.addr_storage,
                Box::new(unsafe { std::mem::zeroed() }),
            );
            let fd = self.fd;
            self.fd = -1;
            detach_op(
                self.user_data,
                OpGuard::Cleanup(Box::new(move |_res| {
                    drop(storage);
                    if fd >= 0 {
                        // SAFETY: fd は本 Future が所有するソケットで、CONNECT の完了/キャンセルの CQE が確定した後なのでカーネルはもう参照しておらず、ここで 1 度だけ閉じる。
                        unsafe { libc::close(fd) };
                    }
                })),
            );
        } else if self.fd >= 0 {
            // SAFETY: fd は本 Future が所有するソケットで、未投入なのでカーネルは参照しておらず、ここで 1 度だけ閉じる。
            unsafe { libc::close(self.fd) };
        }
    }
}

// ====================
// Read Future
// ====================

/// 読み込み Future（IORING_OP_RECV）
pub struct ReadFuture<T: IoBufMut> {
    fd: RawFd,
    /// バッファは `Option` で保持する。in-flight のまま Future が drop された場合に
    /// `take()` して detach ガードへ移し、カーネルが RECV を完了/キャンセルするまで
    /// バッファを生かす（B-07b: 解放済みアドレスへの書き込みによる UAF を防ぐ）。
    /// 正常完了時も `take()` して呼び出し側へ返すため、その後 `buf` は `None` になり
    /// Drop は何もしない。
    buf: Option<T>,
    user_data: u64,
    submitted: bool,
}

impl<T: IoBufMut> Future for ReadFuture<T> {
    type Output = (io::Result<usize>, T);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: ReadFuture はアンピン可能（自己参照ポインタを保持しない）
        let this = unsafe { self.get_unchecked_mut() };

        if !this.submitted {
            let user_data = alloc_op();
            this.user_data = user_data;

            let fd = this.fd;
            let (buf_ptr, buf_len) = {
                let buf = this
                    .buf
                    .as_mut()
                    .expect("ReadFuture polled after completion");
                (buf.write_ptr() as u64, buf.bytes_total() as u32)
            };

            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_RECV;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = buf_ptr;
                    sqe.len = buf_len;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放しバッファを返して WouldBlock で
                // graceful に失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                let buf = this.buf.take().expect("buffer present on SQ-full");
                return Poll::Ready((Err(io::Error::from(io::ErrorKind::WouldBlock)), buf));
            }

            this.submitted = true;
        }

        match take_op_result(this.user_data) {
            Some(n) => {
                // 完了。バッファを取り出して返す。以降 `buf` は None になり Drop は no-op。
                let mut buf = this.buf.take().expect("buffer present at completion");
                if n < 0 {
                    Poll::Ready((Err(io::Error::from_raw_os_error(-n)), buf))
                } else {
                    // SAFETY: カーネルが n バイトを初期化した
                    unsafe { buf.set_init(n as usize) };
                    Poll::Ready((Ok(n as usize), buf))
                }
            }
            None => {
                set_op_waker(this.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<T: IoBufMut> Drop for ReadFuture<T> {
    fn drop(&mut self) {
        // submitted かつ buf がまだ手元にある = RECV が in-flight のまま drop された
        // （タイムアウト等で `timeout(_, read())` の負け側 arm として drop される）。
        // カーネルは buf アドレスをまだ参照しているため、即解放すると UAF。detach して
        // バッファを完了/キャンセルの CQE 到着まで生かし、その後に解放する。
        if self.submitted {
            if let Some(buf) = self.buf.take() {
                detach_op(
                    self.user_data,
                    OpGuard::Cleanup(Box::new(move |_res| drop(buf))),
                );
            }
        }
    }
}

/// [`TcpStream::read_within`] の Future。
pub struct ReadWithin<T: IoBufMut> {
    fd: RawFd,
    buf: Option<T>,
    user_data: u64,
    submitted: bool,
    sleep: super::timer::Sleep,
    /// ASYNC_CANCEL を投げた
    cancelled: bool,
}

impl<T: IoBufMut> Future for ReadWithin<T> {
    type Output = (Option<io::Result<usize>>, T);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: 自己参照を持たない（Sleep も Unpin）
        let this = unsafe { self.get_unchecked_mut() };
        if !this.submitted {
            let user_data = alloc_op();
            let fd = this.fd;
            let (ptr, len) = {
                let buf = this
                    .buf
                    .as_mut()
                    .expect("ReadWithin polled after completion");
                (buf.write_ptr() as u64, buf.bytes_total() as u32)
            };
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_RECV;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = ptr;
                    sqe.len = len;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                remove_op(user_data);
                let buf = this.buf.take().expect("buffer present on SQ-full");
                return Poll::Ready((Some(Err(io::Error::from(io::ErrorKind::WouldBlock))), buf));
            }
            this.user_data = user_data;
            this.submitted = true;
        }
        if let Some(n) = take_op_result(this.user_data) {
            let mut buf = this.buf.take().expect("buffer present at completion");
            return Poll::Ready(if n == -libc::ECANCELED && this.cancelled {
                (None, buf)
            } else if n < 0 {
                (Some(Err(io::Error::from_raw_os_error(-n))), buf)
            } else {
                // SAFETY: カーネルが n バイトを初期化した
                unsafe { buf.set_init(n as usize) };
                (Some(Ok(n as usize)), buf)
            });
        }
        set_op_waker(this.user_data, cx.waker().clone());
        if !this.cancelled && Pin::new(&mut this.sleep).poll(cx).is_ready() {
            // 期限: 取り消して CQE を待つ（行き違いで届いたデータはそのまま受け取る）
            cancel_op(this.user_data);
            this.cancelled = true;
        }
        Poll::Pending
    }
}

impl<T: IoBufMut> Drop for ReadWithin<T> {
    fn drop(&mut self) {
        // 待ちそのものを打ち切られた（アイドルタイムアウト・graceful shutdown で接続を閉じる）。
        // カーネルが buf を参照しているので CQE まで生かす（`ReadFuture` と同じ）。
        if self.submitted {
            if let Some(buf) = self.buf.take() {
                detach_op(
                    self.user_data,
                    OpGuard::Cleanup(Box::new(move |_res| drop(buf))),
                );
            }
        }
    }
}

// ====================
// Write Future
// ====================

/// 書き込み Future（IORING_OP_SEND）
pub struct WriteFuture<T: IoBuf> {
    fd: RawFd,
    /// バッファは `Option` で保持する。in-flight のまま Future が drop された場合に
    /// `take()` して detach ガードへ移し、カーネルが SEND を完了/キャンセルするまで
    /// バッファを生かす（B-07b: カーネルが解放済みアドレスを読む UAF を防ぐ）。
    buf: Option<T>,
    user_data: u64,
    submitted: bool,
}

impl<T: IoBuf> Future for WriteFuture<T> {
    type Output = (io::Result<usize>, T);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: WriteFuture はアンピン可能（自己参照ポインタを保持しない）
        let this = unsafe { self.get_unchecked_mut() };

        if !this.submitted {
            let user_data = alloc_op();
            this.user_data = user_data;

            let fd = this.fd;
            let (buf_ptr, buf_len) = {
                let buf = this
                    .buf
                    .as_ref()
                    .expect("WriteFuture polled after completion");
                (buf.read_ptr() as u64, buf.bytes_init() as u32)
            };

            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_SEND;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = buf_ptr;
                    sqe.len = buf_len;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放しバッファを返して WouldBlock で
                // graceful に失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                let buf = this.buf.take().expect("buffer present on SQ-full");
                return Poll::Ready((Err(io::Error::from(io::ErrorKind::WouldBlock)), buf));
            }

            this.submitted = true;
        }

        match take_op_result(this.user_data) {
            Some(n) => {
                let buf = this.buf.take().expect("buffer present at completion");
                if n < 0 {
                    Poll::Ready((Err(io::Error::from_raw_os_error(-n)), buf))
                } else {
                    Poll::Ready((Ok(n as usize), buf))
                }
            }
            None => {
                set_op_waker(this.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<T: IoBuf> Drop for WriteFuture<T> {
    fn drop(&mut self) {
        // submitted かつ buf がまだ手元にある = SEND が in-flight のまま drop された。
        // カーネルは buf アドレスをまだ参照しているため、即解放すると UAF。detach して
        // 完了/キャンセルの CQE 到着まで生かす。
        if self.submitted {
            if let Some(buf) = self.buf.take() {
                detach_op(
                    self.user_data,
                    OpGuard::Cleanup(Box::new(move |_res| drop(buf))),
                );
            }
        }
    }
}

// ====================
// SendMsg (scatter-gather) Future（F-59）
// ====================

/// SENDMSG 用のカーネル参照領域（`iovec` 配列 + `msghdr`）。
///
/// カーネルは CQE 返却まで `msghdr` と `msg_iov` の指す `iovec` 配列、さらに各 `iovec` が
/// 指すバッファを読むため、これらすべてのアドレスが in-flight 中に移動・解放されては
/// ならない。`Box` によりヒープ上でアドレスを固定し、Future の drop 時（B-07 ガード）には
/// バッファとまとめて detach ガードへ移して CQE 到着まで延命する。
// `msghdr` を先に置く（B-1363）: 2 バッファの書き込み（小さい応答の道）が触るのは先頭の 88 バイトだけになり、
// iovec の本数を増やしても触るキャッシュ行は 2 行のまま
#[repr(C)]
struct SendMsgState {
    msghdr: libc::msghdr,
    /// 2 バッファの書き込みは先頭の 2 個だけを使う。束の書き込み（B-1363）は [`BATCH_IOV`] まで使う
    iovecs: [libc::iovec; BATCH_IOV],
}

impl SendMsgState {
    fn new_boxed() -> Box<Self> {
        // SAFETY: iovec / msghdr は全ゼロが有効な初期値（ポインタは submit 前に設定する）
        Box::new(unsafe { std::mem::zeroed() })
    }
}

// ホットパスでの Box 確保を避けるための SendMsgState スレッドローカルプール。
// 取得は同期スコープ内で完結し、借用を await 跨ぎで保持しない（B-16 の教訓）。
thread_local! {
    // clippy::vec_box 許容理由: SendMsgState（msghdr/iovec）はカーネルが SQE 経由で参照する
    // ためアドレス固定が必須。Vec<SendMsgState> にすると realloc / 取り出しで状態が移動し、
    // in-flight op の msghdr が無効になる（B-07 の UAF 相当）。Box のまま保持する。
    #[allow(clippy::vec_box)]
    static SENDMSG_STATE_POOL: std::cell::RefCell<Vec<Box<SendMsgState>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

const SENDMSG_STATE_POOL_MAX: usize = 64;

fn acquire_sendmsg_state() -> Box<SendMsgState> {
    SENDMSG_STATE_POOL
        .with(|pool| pool.borrow_mut().pop())
        .unwrap_or_else(SendMsgState::new_boxed)
}

fn release_sendmsg_state(state: Box<SendMsgState>) {
    // B-729: 切り離した op の後始末（`SendMsgFuture` の drop）からも呼ばれ、スレッドの終わりの破棄の中でもあり得る。
    // プールが先に破棄されていたら返さずに解放する
    let _ = SENDMSG_STATE_POOL.try_with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < SENDMSG_STATE_POOL_MAX {
            pool.push(state);
        }
        // 満杯なら Drop で解放
    });
}

/// scatter-gather 書き込み Future（IORING_OP_SENDMSG、F-59）
///
/// 2 つの不連続バッファ（ヘッダ + ボディ）を 1 SQE で送出する。
/// `skip` は 2 バッファを連結とみなした先頭からの送信済みバイト数で、
/// 部分送信の続きを再発行する際に iovec の開始位置と長さを調整する。
///
/// ## メモリ安全性（B-07 拡張）
///
/// in-flight 中にカーネルが参照するのは (1) `msghdr` (2) `iovec` 配列 (3) 各バッファ本体。
/// (1)(2) は `Box<SendMsgState>` でヒープ固定し、(3) は所有権を Future が保持する。
/// Future が in-flight のまま drop された場合は 3 者すべてを detach ガードへ移し、
/// 完了/キャンセルの CQE 到着までカーネルと同期して延命する。
pub struct SendMsgFuture<A: IoBuf, B: IoBuf> {
    fd: RawFd,
    /// in-flight のまま drop された場合に detach ガードへ移すため Option で保持
    bufs: Option<(A, B)>,
    /// 連結視での送信済みバイト数（この位置から iovec を構築する）
    skip: usize,
    /// カーネル参照領域（submit 時に確保、完了時にプールへ返却）
    state: Option<Box<SendMsgState>>,
    user_data: u64,
    submitted: bool,
}

impl<A: IoBuf, B: IoBuf> Future for SendMsgFuture<A, B> {
    type Output = (io::Result<usize>, A, B);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: SendMsgFuture 自体は自己参照を持たない（カーネル参照領域は Box で固定）
        let this = unsafe { self.get_unchecked_mut() };

        if !this.submitted {
            let mut state = acquire_sendmsg_state();

            // skip を反映した iovec を構築（空になった iovec は詰めて除外する）
            let (a, b) = this
                .bufs
                .as_ref()
                .expect("SendMsgFuture polled after completion");
            let (a_ptr, a_len) = (a.read_ptr(), a.bytes_init());
            let (b_ptr, b_len) = (b.read_ptr(), b.bytes_init());
            let skip = this.skip;
            debug_assert!(skip < a_len + b_len);

            let mut iov_count = 0usize;
            if skip < a_len {
                state.iovecs[iov_count] = libc::iovec {
                    // SAFETY: skip < a_len を確認済みで、a_ptr は a_len バイトの初期化済み領域の先頭なので add(skip) は範囲内。
                    iov_base: unsafe { a_ptr.add(skip) } as *mut libc::c_void,
                    iov_len: a_len - skip,
                };
                iov_count += 1;
                if b_len > 0 {
                    state.iovecs[iov_count] = libc::iovec {
                        iov_base: b_ptr as *mut libc::c_void,
                        iov_len: b_len,
                    };
                    iov_count += 1;
                }
            } else {
                let b_skip = skip - a_len;
                state.iovecs[iov_count] = libc::iovec {
                    // SAFETY: skip >= a_len かつ debug_assert で skip < a_len + b_len なので b_skip < b_len で、b_ptr.add(b_skip) は範囲内。
                    iov_base: unsafe { b_ptr.add(b_skip) } as *mut libc::c_void,
                    iov_len: b_len - b_skip,
                };
                iov_count += 1;
            }

            // SAFETY: msghdr は整数とポインタだけの POD で、全ビット 0（NULL・長さ 0）が有効な初期値。ポインタは直後に設定する。
            state.msghdr = unsafe { std::mem::zeroed() };
            state.msghdr.msg_iov = state.iovecs.as_mut_ptr();
            // msg_iovlen はターゲットにより型が異なる（glibc: usize / musl: c_int）
            state.msghdr.msg_iovlen = iov_count as _;

            let user_data = alloc_op();
            this.user_data = user_data;

            let fd = this.fd;
            let msghdr_ptr = &state.msghdr as *const libc::msghdr as u64;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_SENDMSG;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = msghdr_ptr;
                    sqe.len = 1;
                    sqe.op_flags = libc::MSG_NOSIGNAL as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            this.state = Some(state);

            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op・state・バッファを解放し WouldBlock で
                // graceful に失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                release_sendmsg_state(this.state.take().expect("state present on SQ-full"));
                let (a, b) = this.bufs.take().expect("buffers present on SQ-full");
                return Poll::Ready((Err(io::Error::from(io::ErrorKind::WouldBlock)), a, b));
            }

            this.submitted = true;
        }

        match take_op_result(this.user_data) {
            Some(n) => {
                release_sendmsg_state(this.state.take().expect("state present at completion"));
                let (a, b) = this.bufs.take().expect("buffers present at completion");
                if n < 0 {
                    Poll::Ready((Err(io::Error::from_raw_os_error(-n)), a, b))
                } else {
                    Poll::Ready((Ok(n as usize), a, b))
                }
            }
            None => {
                set_op_waker(this.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<A: IoBuf, B: IoBuf> Drop for SendMsgFuture<A, B> {
    fn drop(&mut self) {
        // submitted かつリソースが手元にある = SENDMSG が in-flight のまま drop された。
        // カーネルは msghdr / iovec / バッファをまだ参照しているため、3 者すべてを
        // detach ガードへ移して CQE 到着まで延命する（B-07 拡張）。
        if self.submitted {
            if let (Some(bufs), Some(state)) = (self.bufs.take(), self.state.take()) {
                detach_op(
                    self.user_data,
                    OpGuard::Cleanup(Box::new(move |_res| {
                        drop(bufs);
                        release_sendmsg_state(state);
                    })),
                );
            }
        }
    }
}

/// [`SendMsgFuture`] の束の版（B-1363: `WriteBatch` の区切りを 1 回の SENDMSG で送る）。メモリ安全性は同じ
/// （`msghdr`・`iovec` は `Box`、各バッファは `batch` が持ち、in-flight のまま drop されたら両方を detach ガードへ移す）。
/// `batch` の中身は submit 後に触らない（`Vec` の容量も伸びないので、指すアドレスは変わらない）
#[cfg(feature = "http2")]
struct SendBatchFuture {
    fd: RawFd,
    batch: Option<WriteBatch>,
    skip: usize,
    state: Option<Box<SendMsgState>>,
    user_data: u64,
    submitted: bool,
}

#[cfg(feature = "http2")]
impl Future for SendBatchFuture {
    type Output = (io::Result<usize>, WriteBatch);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SendBatchFuture は自己参照を持たない（`Unpin`）
        let this = self.get_mut();

        if !this.submitted {
            let mut state = acquire_sendmsg_state();
            let batch = this
                .batch
                .as_ref()
                .expect("SendBatchFuture polled after completion");
            let mut iov_count = 0usize;
            for (iov, part) in state.iovecs.iter_mut().zip(batch.slices_from(this.skip)) {
                *iov = libc::iovec {
                    iov_base: part.as_ptr() as *mut libc::c_void,
                    iov_len: part.len(),
                };
                iov_count += 1;
            }

            // SAFETY: msghdr は整数とポインタだけの POD で、全ビット 0（NULL・長さ 0）が有効な初期値。ポインタは直後に設定する。
            state.msghdr = unsafe { std::mem::zeroed() };
            state.msghdr.msg_iov = state.iovecs.as_mut_ptr();
            // msg_iovlen はターゲットにより型が異なる（glibc: usize / musl: c_int）
            state.msghdr.msg_iovlen = iov_count as _;

            let user_data = alloc_op();
            this.user_data = user_data;

            let fd = this.fd;
            let msghdr_ptr = &state.msghdr as *const libc::msghdr as u64;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_SENDMSG;
                    sqe.fd = fd;
                    sqe.addr_or_splice_off_in = msghdr_ptr;
                    sqe.len = 1;
                    sqe.op_flags = libc::MSG_NOSIGNAL as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            this.state = Some(state);

            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。[`SendMsgFuture`] と同じく WouldBlock で失敗する
                remove_op(user_data);
                release_sendmsg_state(this.state.take().expect("state present on SQ-full"));
                let batch = this.batch.take().expect("batch present on SQ-full");
                return Poll::Ready((Err(io::Error::from(io::ErrorKind::WouldBlock)), batch));
            }

            this.submitted = true;
        }

        match take_op_result(this.user_data) {
            Some(n) => {
                release_sendmsg_state(this.state.take().expect("state present at completion"));
                let batch = this.batch.take().expect("batch present at completion");
                if n < 0 {
                    Poll::Ready((Err(io::Error::from_raw_os_error(-n)), batch))
                } else {
                    Poll::Ready((Ok(n as usize), batch))
                }
            }
            None => {
                set_op_waker(this.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[cfg(feature = "http2")]
impl Drop for SendBatchFuture {
    fn drop(&mut self) {
        if self.submitted {
            if let (Some(batch), Some(state)) = (self.batch.take(), self.state.take()) {
                detach_op(
                    self.user_data,
                    OpGuard::Cleanup(Box::new(move |_res| {
                        drop(batch);
                        release_sendmsg_state(state);
                    })),
                );
            }
        }
    }
}

// ====================
// Readable / Writable Future
// ====================

/// 読み取り可能まで待つ Future（POLL_ADD POLLIN）
pub struct Readable<'a> {
    fd: RawFd,
    user_data: u64,
    submitted: bool,
    _marker: std::marker::PhantomData<&'a TcpStream>,
}

impl<'a> Future for Readable<'a> {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            let user_data = alloc_op();
            self.user_data = user_data;

            let fd = self.fd;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_POLL_ADD;
                    sqe.fd = fd;
                    sqe.op_flags = POLLIN as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放し WouldBlock で graceful に
                // 失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match take_op_result(self.user_data) {
            Some(res) => {
                // 完了。Drop での無駄な detach（OP_TABLE 探索）を避けるため submitted を倒す。
                self.submitted = false;
                if res < 0 {
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    Poll::Ready(Ok(()))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Readable<'_> {
    fn drop(&mut self) {
        // POLL_ADD が in-flight のまま drop された（`timeout(_, readable())` 等の負け arm）。
        // 古い Waker が OP_TABLE に残ると、後着 CQE で完了済みタスクが再 poll され UB
        // （B-07a）。detach してエントリを除去し ASYNC_CANCEL で poll を畳む。
        if self.submitted {
            detach_op(self.user_data, OpGuard::Noop);
        }
    }
}

/// 書き込み可能まで待つ Future（POLL_ADD POLLOUT）
pub struct Writable<'a> {
    fd: RawFd,
    user_data: u64,
    submitted: bool,
    _marker: std::marker::PhantomData<&'a TcpStream>,
}

impl<'a> Future for Writable<'a> {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            let user_data = alloc_op();
            self.user_data = user_data;

            let fd = self.fd;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_POLL_ADD;
                    sqe.fd = fd;
                    sqe.op_flags = POLLOUT as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放し WouldBlock で graceful に
                // 失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match take_op_result(self.user_data) {
            Some(res) => {
                // 完了。Drop での無駄な detach（OP_TABLE 探索）を避けるため submitted を倒す。
                self.submitted = false;
                if res < 0 {
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    Poll::Ready(Ok(()))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Writable<'_> {
    fn drop(&mut self) {
        // B-07a: in-flight の POLL_ADD を残さない（Readable と同様）。
        if self.submitted {
            detach_op(self.user_data, OpGuard::Noop);
        }
    }
}

// ====================
// 汎用 FD 待機 Future（UDP 等、任意の FD に使用）
// ====================

/// 任意の FD が読み込み可能になるまで待つ Future
pub struct ReadableFd {
    fd: RawFd,
    user_data: u64,
    submitted: bool,
}

impl Future for ReadableFd {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            let user_data = alloc_op();
            self.user_data = user_data;

            let fd = self.fd;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_POLL_ADD;
                    sqe.fd = fd;
                    sqe.op_flags = POLLIN as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放し WouldBlock で graceful に
                // 失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match take_op_result(self.user_data) {
            Some(res) => {
                // 完了。Drop での無駄な detach（OP_TABLE 探索）を避けるため submitted を倒す。
                self.submitted = false;
                if res < 0 {
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    Poll::Ready(Ok(()))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for ReadableFd {
    fn drop(&mut self) {
        // B-07a: in-flight の POLL_ADD を残さない。
        if self.submitted {
            detach_op(self.user_data, OpGuard::Noop);
        }
    }
}

/// 任意の FD が書き込み可能になるまで待つ Future
pub struct WritableFd {
    fd: RawFd,
    user_data: u64,
    submitted: bool,
}

impl Future for WritableFd {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.submitted {
            let user_data = alloc_op();
            self.user_data = user_data;

            let fd = self.fd;
            let acquired = with_ring(|ring| {
                if let Some(sqe) = ring.get_sqe_or_submit() {
                    sqe.opcode = IORING_OP_POLL_ADD;
                    sqe.fd = fd;
                    sqe.op_flags = POLLOUT as u32;
                    sqe.user_data = user_data;
                    true
                } else {
                    false
                }
            });
            if !acquired {
                // B-24: SQ/CQ 枯渇で SQE を確保できず。op を解放し WouldBlock で graceful に
                // 失敗する（submitted を立てないためハングしない）。
                remove_op(user_data);
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::WouldBlock)));
            }

            self.submitted = true;
        }

        match take_op_result(self.user_data) {
            Some(res) => {
                // 完了。Drop での無駄な detach（OP_TABLE 探索）を避けるため submitted を倒す。
                self.submitted = false;
                if res < 0 {
                    Poll::Ready(Err(io::Error::from_raw_os_error(-res)))
                } else {
                    Poll::Ready(Ok(()))
                }
            }
            None => {
                set_op_waker(self.user_data, cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for WritableFd {
    fn drop(&mut self) {
        // B-07a: in-flight の POLL_ADD を残さない。
        if self.submitted {
            detach_op(self.user_data, OpGuard::Noop);
        }
    }
}

/// 任意の FD が読み込み可能になるまで待つ
pub fn wait_readable_fd(fd: RawFd) -> ReadableFd {
    ReadableFd {
        fd,
        user_data: 0,
        submitted: false,
    }
}

/// 任意の FD が書き込み可能になるまで待つ
pub fn wait_writable_fd(fd: RawFd) -> WritableFd {
    WritableFd {
        fd,
        user_data: 0,
        submitted: false,
    }
}

// ====================
// テスト
// ====================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    /// B-729: `sendmsg` の状態を、切り離した op の後始末（`SendMsgFuture` の drop）と同じく、スレッドの終わりの破棄の
    /// 中でプールへ返しても abort しない（プールが先に破棄されていたら返さずに解放する。保持が先で、直す前は abort した）
    fn b729_sendmsg_state() -> crate::runtime::exit_order::OnDrop<impl FnOnce()> {
        let state = acquire_sendmsg_state();
        crate::runtime::exit_order::OnDrop::new(move || release_sendmsg_state(state))
    }
    crate::runtime::exit_order::exit_order_tests!(
        b729_sendmsg_state_at_thread_exit,
        b729_sendmsg_state
    );

    /// io_uring が利用可能か（生成できるか）を検査する。
    /// io_uring を許可しない環境（Docker ビルドサンドボックス・古いカーネル・
    /// seccomp 制限下など）ではリング生成が失敗するため、実 I/O を伴うテストは
    /// スキップする（それらの環境では E2E で網羅する）。
    fn io_uring_available() -> bool {
        crate::runtime::ring::IoUring::new(8, 0).is_ok()
    }

    /// 受信スレッドを立て、接続クローズまでの全受信バイトを返すリスナーを作る。
    fn spawn_sink_server() -> (SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            s.read_to_end(&mut received).expect("read_to_end");
            received
        });
        (addr, handle)
    }

    /// F-59: SENDMSG scatter-gather で 2 バッファが 1 回で正しく送出されること。
    #[test]
    fn test_writev2_sendmsg_scatter_gather() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping test_writev2_sendmsg_scatter_gather");
            return;
        }
        let (addr, handle) = spawn_sink_server();

        let header = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec();
        let body = bytes::Bytes::from_static(b"hello");
        let mut expected = header.clone();
        expected.extend_from_slice(&body);

        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (res, _h, _b) = stream.write_all_vectored(header, body).await;
            res.expect("write_all_vectored");
            // stream drop で fd がクローズされサーバーは EOF を観測する
        });

        let received = handle.join().expect("join");
        assert_eq!(received, expected);
    }

    /// B-242: 提出の経路の `io_uring_enter` が一時的なエラーを返しても要求を失敗させない（SQE は SQ に残り、
    /// 次の park で提出される）。修正前は connect がそのエラーで失敗していた。
    #[test]
    fn test_b242_submit_survives_transient_enter_errors() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_b242_submit_survives_transient_enter_errors"
            );
            return;
        }
        for errno in [libc::EBUSY, libc::EAGAIN, libc::ENOMEM] {
            let (addr, handle) = spawn_sink_server();
            let header = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n".to_vec();
            let body = bytes::Bytes::from_static(b"ok");
            let mut expected = header.clone();
            expected.extend_from_slice(&body);

            crate::runtime::block_on(async move {
                // connect の提出・park・write の提出がそれぞれ一時的なエラーに当たる回数
                crate::runtime::ring::inject_enter_errors(4, errno);
                let stream = TcpStream::connect(addr).await.expect("connect");
                crate::runtime::ring::inject_enter_errors(2, errno);
                let (res, _h, _b) = stream.write_all_vectored(header, body).await;
                res.expect("write_all_vectored");
            });

            assert_eq!(handle.join().expect("join"), expected);
        }
    }

    /// F-300: 積んだだけの SQE を持つ Future を drop すると、その場で SQ が流れる（この後に fd を閉じても、
    /// 閉じた番号へ提出しない）。
    #[test]
    fn test_f300_dropping_an_op_flushes_the_queue() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping test_f300_dropping_an_op_flushes_the_queue");
            return;
        }
        let (addr, handle) = spawn_sink_server();
        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let mut read = Box::pin(stream.read(vec![0u8; 16]));
            std::future::poll_fn(|cx| {
                assert!(read.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert_eq!(with_ring(|r| r.sq_pending()), 1, "the op is only queued");
            drop(read);
            assert_eq!(with_ring(|r| r.sq_pending()), 0, "dropping it flushes");
        });
        handle.join().expect("join");
    }

    /// B-337: 取り消しの提出が一時的なエラーで通らなくても、閉じた fd の番号へ SQE を届けない。番号を別の接続が
    /// 受け取ったところへ提出すると、前の接続の応答がその相手へ送られる。
    #[test]
    fn test_b337_a_failed_flush_never_reaches_a_reused_fd() {
        // B-544: 閉じた fd の番号へ dup2 し直す試験は、同じプロセスの他の試験スレッドが番号を確保・保持している
        // 最中に走ると、dup2 が EBUSY になったり他の試験の fd を差し替えて閉じたりする。番号を他に取られない
        // 子プロセス（スレッド 1 本）で本体を走らせる。
        const CHILD_ENV: &str = "VEIL_B544_REUSED_FD_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            b337_reused_fd_body();
            return;
        }
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_b337_a_failed_flush_never_reaches_a_reused_fd"
            );
            return;
        }
        // 理由: 試験。fd の番号を専有するため、自分を子プロセスとして起動する
        #[allow(clippy::disallowed_methods)]
        let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                "runtime::uring::tcp::tests::test_b337_a_failed_flush_never_reaches_a_reused_fd",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn child");
        assert!(
            out.status.success(),
            "child failed: stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// B-337 の試験の本体（B-544: 子プロセスで走る）。
    fn b337_reused_fd_body() {
        for errno in [libc::EBUSY, libc::EAGAIN, libc::ENOMEM] {
            let (addr, handle) = spawn_sink_server();
            crate::runtime::block_on(async move {
                let mut pair = [0i32; 2];
                // SAFETY: `pair` は 2 要素の有効な配列
                let made = unsafe {
                    libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr())
                };
                assert_eq!(made, 0);

                let stream = TcpStream::connect(addr).await.expect("connect");
                let fd = stream.fd;
                let mut write = Box::pin(stream.write(b"secret".to_vec()));
                std::future::poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                crate::runtime::ring::inject_enter_errors(1, errno);
                drop(write);
                assert_eq!(
                    with_ring(|r| r.sq_pending()),
                    2,
                    "the flush must have failed"
                );
                drop(stream);

                // 別の接続が同じ番号を受け取る
                // SAFETY: どちらも有効な fd で、`fd` は上の drop で閉じた
                assert_eq!(unsafe { libc::dup2(pair[1], fd) }, fd);
                // park が SQ を流す
                crate::runtime::sleep(std::time::Duration::from_millis(5)).await;

                let mut got = [0u8; 16];
                // SAFETY: `got` は有効なバッファで、`pair[0]` は有効な fd
                let n = unsafe {
                    libc::recv(
                        pair[0],
                        got.as_mut_ptr().cast(),
                        got.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                assert_eq!(n, -1, "the reused fd got the closed connection's data");
                // SAFETY: このテストが開いた fd を 1 度だけ閉じる
                unsafe {
                    libc::close(fd);
                    libc::close(pair[0]);
                    libc::close(pair[1]);
                }
            });
            assert!(handle.join().expect("join").is_empty());
        }
    }

    /// F-300: 自分を起こし続けるタスクがいても、積まれた SQE は周回の途中で提出される。
    #[test]
    fn test_f300_a_spinning_task_does_not_hold_back_sqes() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_f300_a_spinning_task_does_not_hold_back_sqes"
            );
            return;
        }
        let (addr, handle) = spawn_sink_server();
        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let mut read = Box::pin(stream.read(vec![0u8; 16]));
            std::future::poll_fn(|cx| {
                assert!(read.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            for _ in 0..crate::runtime::executor::SUBMIT_INTERVAL {
                crate::runtime::executor::yield_now().await;
            }
            assert_eq!(with_ring(|r| r.sq_pending()), 0);
        });
        handle.join().expect("join");
    }

    /// F-59: ボディが空でも SENDMSG（iovec 1 本）で送出できること。
    #[test]
    fn test_writev2_sendmsg_empty_body() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping test_writev2_sendmsg_empty_body");
            return;
        }
        let (addr, handle) = spawn_sink_server();

        let header = b"HTTP/1.1 204 No Content\r\n\r\n".to_vec();
        let expected = header.clone();

        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (res, _h, _b) = stream.write_all_vectored(header, bytes::Bytes::new()).await;
            res.expect("write_all_vectored");
        });

        let received = handle.join().expect("join");
        assert_eq!(received, expected);
    }

    /// F-59: ソケット送信バッファを大きく超えるデータで部分送信（short write）が発生しても、
    /// skip 進行の再発行で全量が順序どおり送出されること。
    #[test]
    fn test_write_all_vectored_short_write_continuation() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_write_all_vectored_short_write_continuation"
            );
            return;
        }
        let (addr, handle) = spawn_sink_server();

        // ヘッダ 1KB + ボディ 4MB（送信バッファを大きく超え、確実に複数回の SENDMSG になる）
        let header = vec![b'H'; 1024];
        let mut body_vec = Vec::with_capacity(4 * 1024 * 1024);
        for i in 0..4 * 1024 * 1024usize {
            body_vec.push((i % 251) as u8); // 素数周期でオフセットずれを検出しやすくする
        }
        let body = bytes::Bytes::from(body_vec);

        let mut expected = header.clone();
        expected.extend_from_slice(&body);

        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (res, _h, _b) = stream.write_all_vectored(header, body).await;
            res.expect("write_all_vectored");
        });

        let received = handle.join().expect("join");
        assert_eq!(received.len(), expected.len());
        assert_eq!(
            received, expected,
            "byte order must be preserved across short writes"
        );
    }

    /// B-1363: 前置き・複数の本文の断片・後置きが順序どおりに全量届く（送信バッファを超える大きさで、部分書きも通る。
    /// iovec の本数の上限を超える断片の数も送り切る）
    #[cfg(feature = "http2")]
    #[test]
    fn b1363_write_all_batch_sends_every_part_in_order() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping b1363_write_all_batch_sends_every_part_in_order"
            );
            return;
        }
        let (addr, handle) = spawn_sink_server();

        let body: Vec<bytes::Bytes> = (0..13u8)
            .map(|i| bytes::Bytes::from(vec![i; 512 * 1024 + usize::from(i)]))
            .collect();
        let batch = crate::runtime::buf::WriteBatch {
            head: b"head".to_vec(),
            body,
            tail: b"\r\n",
        };
        let expected: Vec<u8> = batch.slices_from(0).flatten().copied().collect();

        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (res, batch) = stream.write_all_batch(batch).await;
            res.expect("write_all_batch");
            assert_eq!(batch.body.len(), 13, "the batch comes back");
        });

        let received = handle.join().expect("join");
        assert_eq!(received.len(), expected.len());
        assert!(
            received == expected,
            "byte order must be preserved across short writes"
        );
    }

    /// B-1363: 束の書きを in-flight のまま落とすと（受け手が読まず、送信バッファが満ちて期限で打ち切る）、状態は
    /// 取り消しの完了の後でプールへ返り、同じスレッドの次の束の書き・2 バッファの書きが使い回して正しく動く
    #[cfg(feature = "http2")]
    #[test]
    // 理由付き allow: テストの受け側（別スレッドのブロッキング I/O）。
    #[allow(clippy::disallowed_methods)]
    fn b1363_a_dropped_batch_write_returns_its_state_to_the_pool() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping b1363_a_dropped_batch_write_returns_its_state_to_the_pool"
            );
            return;
        }
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let stalled_addr = stalled.local_addr().expect("local_addr");
        let (release, released) = std::sync::mpsc::channel::<()>();
        // 受けるだけで読まない
        let peer = std::thread::spawn(move || {
            let (s, _) = stalled.accept().expect("accept");
            let _ = released.recv();
            drop(s);
        });
        let (addr, handle) = spawn_sink_server();

        let big = crate::runtime::buf::WriteBatch {
            head: b"head".to_vec(),
            body: (0..8u8)
                .map(|i| bytes::Bytes::from(vec![i; 4 * 1024 * 1024]))
                .collect(),
            tail: b"\r\n",
        };
        let small = crate::runtime::buf::WriteBatch {
            head: b"head".to_vec(),
            body: vec![bytes::Bytes::from_static(b"body")],
            tail: b"\r\n",
        };

        crate::runtime::block_on(async move {
            let pooled = || SENDMSG_STATE_POOL.with(|p| p.borrow().len());
            let stream = TcpStream::connect(stalled_addr).await.expect("connect");
            let res = crate::runtime::timeout(
                std::time::Duration::from_millis(300),
                stream.write_all_batch(big),
            )
            .await;
            assert!(res.is_err(), "the write did not stall");
            // 状態は、取り消しの完了まで後始末が持つ
            assert_eq!(pooled(), 0);
            for _ in 0..500 {
                if pooled() != 0 {
                    break;
                }
                crate::runtime::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(pooled(), 1, "the state did not come back to the pool");
            drop(stream);

            let stream = TcpStream::connect(addr).await.expect("connect");
            let (res, _) = stream.write_all_batch(small).await;
            res.expect("write_all_batch");
            let (res, _, _) = stream
                .write_all_vectored(b"-a".to_vec(), bytes::Bytes::from_static(b"-b"))
                .await;
            res.expect("write_all_vectored");
            assert_eq!(pooled(), 1, "the state was not reused");
        });

        release.send(()).expect("release");
        peer.join().expect("join");
        assert_eq!(handle.join().expect("join"), b"headbody\r\n-a-b");
    }

    /// F-164: AF_UNIX リスナー fd から `TcpListener` を作り、accept が成功すること
    /// （peer_addr はプレースホルダ `127.0.0.1:0` を返す）。
    ///
    /// `server::bind_unix_listener` 相当のセットアップ（bind+listen）を生の libc で行い、
    /// `from_raw_fd_unix` に渡す（`server.rs` 側のテストはコールドパスの起動配線を、
    /// こちらは accept 経路のプレースホルダ分岐そのものを検証する）。
    #[test]
    // 理由付き allow: テストのソケットパス後始末（起動/イベントループ外のテストコード）。
    #[allow(clippy::disallowed_methods)]
    fn test_unix_listener_accept_placeholder_peer_addr() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_unix_listener_accept_placeholder_peer_addr"
            );
            return;
        }

        let mut path = std::env::temp_dir();
        path.push(format!("veil-f164-uring-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let listener = bind_raw_unix_listener(&path);
        let fd = listener.as_raw_fd();
        // TcpListener が fd の所有権を持つため、生の RawFd の二重 close を避けるべく
        // 元の値を into_raw_fd 相当で手放す（Drop で close されないよう mem::forget）。
        std::mem::forget(listener);
        // SAFETY: fd は bind_raw_unix_listener が作った listen 済みの有効な AF_UNIX ソケットで、元の所有者は mem::forget 済み。所有権は TcpListener だけが持つ。
        let uds_listener = unsafe { TcpListener::from_raw_fd_unix(fd) };

        let connect_path = path.clone();
        let client = std::thread::spawn(move || {
            std::os::unix::net::UnixStream::connect(&connect_path).expect("client connect")
        });

        let peer_addr = crate::runtime::block_on(async move {
            let (_stream, peer_addr) = uds_listener.accept().await.expect("accept");
            peer_addr
        });

        client.join().expect("client thread join");
        let _ = std::fs::remove_file(&path);

        assert_eq!(peer_addr, SocketAddr::from(([127, 0, 0, 1], 0)));
    }

    /// テスト専用: `libc` で直接 AF_UNIX SOCK_STREAM ノンブロッキングソケットを
    /// bind + listen し、`std::os::unix::net::UnixListener` として返す（`as_raw_fd`
    /// で fd を取り出して `from_raw_fd_unix` へ渡すために使う）。
    fn bind_raw_unix_listener(path: &std::path::Path) -> std::os::unix::net::UnixListener {
        // std の UnixListener は bind 時点で非ブロッキング化されないため、
        // bind 後に O_NONBLOCK を設定する（本番の `bind_unix_listener` は生成時点で
        // SOCK_NONBLOCK を使うが、テストでは std の型で十分）。
        let listener = std::os::unix::net::UnixListener::bind(path).expect("unix bind");
        listener.set_nonblocking(true).expect("set_nonblocking");
        listener
    }

    /// F-170: `TcpStream::connect_unix` が UDS へ正常に接続できること
    /// （io_uring CONNECT 経路）。対向は別スレッドの std blocking `UnixListener::accept`
    /// （テスト専用。accept 側の非同期経路は `test_unix_listener_accept_placeholder_peer_addr`
    /// が別途カバーする）。
    #[test]
    // 理由付き allow: テストのソケットパス後始末（起動/イベントループ外のテストコード）。
    #[allow(clippy::disallowed_methods)]
    fn test_connect_unix_success() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping test_connect_unix_success");
            return;
        }

        let mut path = std::env::temp_dir();
        path.push(format!(
            "veil-f170-uring-connect-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let listener = std::os::unix::net::UnixListener::bind(&path).expect("unix bind");
        let accept_path = path.clone();
        let acceptor = std::thread::spawn(move || {
            let _ = accept_path;
            listener.accept().expect("accept")
        });

        let connect_path = path.clone();
        let connect_result =
            crate::runtime::block_on(async move { TcpStream::connect_unix(&connect_path).await });

        acceptor.join().expect("acceptor thread join");
        let _ = std::fs::remove_file(&path);
        connect_result.expect("connect_unix should succeed");
    }

    /// F-170: 存在しないソケットパスへの `connect_unix` は `ENOENT` で失敗すること。
    #[test]
    // 理由付き allow: テストのソケットパス後始末（起動/イベントループ外のテストコード）。
    #[allow(clippy::disallowed_methods)]
    fn test_connect_unix_enoent() {
        if !io_uring_available() {
            eprintln!("io_uring unavailable; skipping test_connect_unix_enoent");
            return;
        }

        let mut path = std::env::temp_dir();
        path.push(format!(
            "veil-f170-uring-connect-enoent-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let result = crate::runtime::block_on(async move { TcpStream::connect_unix(&path).await });
        match result {
            Ok(_) => panic!("connect to nonexistent socket must fail"),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        }
    }

    /// B-475: 待ちの区切り（timeout）が先に来ても、同じ Accept を poll し続ければ区切りと行き違って来た接続を
    /// 受け取れる。accept のループはこれを頼りに、停止の確認の区切りで受理の要求を取り消さない。ここで Accept を
    /// 落とすと（修正前のループ）、提出された ACCEPT がバックログの接続をすぐに受理し、後始末がその fd を閉じる。
    #[test]
    // 理由付き allow: テストのクライアント（ループバックの connect はその場で終わる）。
    #[allow(clippy::disallowed_methods)]
    fn test_b475_accept_kept_across_a_timeout_delivers_the_connection() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_b475_accept_kept_across_a_timeout_delivers_the_connection"
            );
            return;
        }
        use futures::FutureExt as _;
        crate::runtime::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("local_addr");
            let mut accept = std::pin::pin!(listener.accept());
            for _ in 0..3 {
                // timeout と同じ順（内側の accept が先）に poll し、区切りの枝が勝つ直前に接続が来る
                let client = futures::select_biased! {
                    _ = accept.as_mut().fuse() => panic!("accepted before any client connected"),
                    c = async { std::net::TcpStream::connect(addr).expect("connect") }.fuse() => c,
                };
                let (stream, peer) =
                    crate::runtime::timeout(std::time::Duration::from_secs(5), accept.as_mut())
                        .await
                        .expect("the connection that raced the timeout was lost")
                        .expect("accept");
                assert_eq!(peer, client.local_addr().expect("client addr"));
                drop(stream);
                accept.set(listener.accept());
            }
        });
    }

    /// B-475: 提出した Accept を落とすと、行き違ってカーネルが受理した接続は後始末が閉じる（fd を漏らさない）。
    /// 修正前の accept のループ（区切りのたびに Accept を落とす）で接続が応答無しで切られた形をそのまま再現する。
    #[test]
    // 理由付き allow: テストのクライアント（ループバックの connect はその場で終わる）。
    #[allow(clippy::disallowed_methods)]
    fn test_b475_dropping_an_in_flight_accept_closes_the_raced_connection() {
        if !io_uring_available() {
            eprintln!(
                "io_uring unavailable; skipping test_b475_dropping_an_in_flight_accept_closes_the_raced_connection"
            );
            return;
        }
        use futures::FutureExt as _;
        let mut client = crate::runtime::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("local_addr");
            let client = futures::select_biased! {
                _ = listener.accept().fuse() => panic!("accepted before any client connected"),
                c = async { std::net::TcpStream::connect(addr).expect("connect") }.fuse() => c,
            };
            // 落とした Accept の ACCEPT は取り消しと一緒に提出され、バックログの接続をその場で受理していた
            let next =
                crate::runtime::timeout(std::time::Duration::from_millis(300), listener.accept())
                    .await;
            assert!(
                next.is_err(),
                "the raced connection was not consumed by the dropped accept"
            );
            client
        });
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        let mut buf = [0u8; 1];
        assert_eq!(
            client.read(&mut buf).expect("read"),
            0,
            "the accepted fd was not closed"
        );
    }

    /// B-497: 溜まった接続を待たずにまとめて受理し、列が空なら待たずに 0 を返す（io_uring を使わない。リスナーは
    /// 非ブロッキング）。
    #[test]
    #[allow(clippy::disallowed_methods)] // テストのクライアント（同期 connect）
    fn test_b497_accept_batch_takes_the_backlog_without_waiting() {
        let listener = TcpListener::bind_reuse_port("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        // 列が空なら待たずに返る
        assert_eq!(
            listener
                .accept_batch(31, |_, _| panic!("nothing queued"))
                .unwrap(),
            0
        );

        let clients: Vec<_> = (0..40)
            .map(|_| std::net::TcpStream::connect(addr).expect("connect"))
            .collect();
        let mut peers = Vec::new();
        let n = listener
            .accept_batch(31, |stream, peer| {
                assert!(stream.fd >= 0);
                peers.push(peer);
            })
            .unwrap();
        // 上限で区切る（残りは次の周回）
        assert_eq!(n, 31);
        let rest = listener
            .accept_batch(31, |_, peer| peers.push(peer))
            .unwrap();
        assert_eq!(rest, 9);
        assert_eq!(
            listener.accept_batch(31, |_, _| panic!("drained")).unwrap(),
            0
        );
        // 相手のアドレスは接続した側のアドレス
        let mut want: Vec<_> = clients.iter().map(|c| c.local_addr().unwrap()).collect();
        want.sort();
        peers.sort();
        assert_eq!(peers, want);
    }
}
