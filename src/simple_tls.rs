//! # シンプルな rustls TLS ストリームモジュール
//!
//! kTLS 無効時に使用される、rustls を直接使用した TLS ストリーム実装。
//! ランタイムの AsyncReadRent/AsyncWriteRent（`src/runtime/io.rs`）を実装します.

use std::io;
use std::sync::Arc;

use crate::runtime::handle::{AsRawFd, RawFd};

#[cfg(feature = "http2")]
use crate::runtime::buf::WriteBatch;
use crate::runtime::buf::{IoBuf, IoBufMut};
use crate::runtime::io::{IoVecBuf, IoVecBufMut};
use crate::runtime::tcp::TcpStream;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection};

// ====================
// TLS ストリーム状態
// ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// rustls によるユーザーランド TLS
    Rustls,
    /// 平文 HTTP/1.1（TLSなし）
    Plain,
}

// ====================
// libc ヘルパー
// ====================

#[inline]
#[cfg(unix)]
fn raw_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    let result = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

/// Winsock 版の同期 recv（`WSAGetLastError()` を見る必要がある点が Unix 版と異なる）。
#[inline]
#[cfg(windows)]
fn raw_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    use crate::runtime::handle::win;
    let result = unsafe {
        windows_sys::Win32::Networking::WinSock::recv(
            win::to_socket(fd),
            buf.as_mut_ptr(),
            buf.len() as i32,
            0,
        )
    };
    if result < 0 {
        Err(io::Error::from_raw_os_error(unsafe {
            windows_sys::Win32::Networking::WinSock::WSAGetLastError()
        }))
    } else {
        Ok(result as usize)
    }
}

/// rustls の送信平文バッファへ `slice` を積む（F-150 改修 2）。
///
/// バッファ上限（既定 64KB）に当たって部分受理された場合は、その時点で
/// `flush_tls_writev` して残りを積む（`write_all` 相当のループ）。
/// `write_all_vectored` がヘッダ・ボディの両方を積んでから最後に 1 回だけ
/// フラッシュするための下請け。
async fn push_plaintext_server(
    stream: &TcpStream,
    conn: &mut ServerConnection,
    slice: &[u8],
) -> io::Result<()> {
    push_plaintext_pair_server(stream, conn, slice, &[]).await
}

/// rustls の送信平文バッファへ `a` と `b` を続けて積む（`write_all_vectored`。部分受理は [`push_plaintext_server`] と同じ）。
/// 2 つは 1 つの TLS の記録にまとまる（[`crate::tls_writev::write_plaintext_pair`]。F-330）
async fn push_plaintext_pair_server(
    stream: &TcpStream,
    conn: &mut ServerConnection,
    mut a: &[u8],
    mut b: &[u8],
) -> io::Result<()> {
    while !a.is_empty() || !b.is_empty() {
        let accepted = crate::tls_writev::write_plaintext_pair(conn, a, b)?;
        if accepted == 0 {
            // 送信キューが上限に達していて 1 バイトも受理されなかった。キューを
            // 吐き出して空けてから再試行する。吐き出すものが無いのに 0 受理なら
            // 前進不能なのでエラーにする（無限ループ防止）。
            if !conn.wants_write() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "rustls writer accepted 0 bytes",
                ));
            }
            crate::tls_writev::flush_tls_writev(stream, conn).await?;
            continue;
        }
        crate::tls_writev::advance_pair(&mut a, &mut b, accepted);
        if !a.is_empty() || !b.is_empty() {
            crate::tls_writev::flush_tls_writev(stream, conn).await?;
        }
    }
    Ok(())
}

/// rustls の復号済み平文を `drained` の未初期化スペア容量へ直接読み込む（中間バッファ・
/// リードごとのヒープ確保なし）。`received_plaintext`（rustls 既定 16KB 上限）を空に保つ。
///
/// 相手の close_notify を受けていて、平文を全部取り出したら `close_notify` を立てる（B-691。下ろさない）。
#[inline]
fn drain_rustls_into<R: std::io::Read>(drained: &mut Vec<u8>, close_notify: &mut bool, mut rd: R) {
    loop {
        drained.reserve(16384);
        let start = drained.len();
        let spare = drained.spare_capacity_mut();
        // SAFETY: read は書き込み専用。戻り値 m バイトのみ set_len で確定し、未初期化領域は
        // 長さに含めない。
        let spare_u8 =
            unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), spare.len()) };
        match rd.read(spare_u8) {
            // 空でない buffer への 0 は、相手の close_notify を受けていて取り出せる平文がもう無いとき（rustls の
            // `Reader`。受けていなければ `WouldBlock`）。ここでだけ印を立て、レコードごとの確かめを足さない（B-691）
            Ok(0) => {
                *close_notify = true;
                break;
            }
            Ok(m) => unsafe { drained.set_len(start + m) },
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

// ====================
// サーバー TLS ストリーム
// ====================

pub struct SimpleTlsServerStream {
    inner: TcpStream,
    /// `ServerConnection` は 1KB 超あるため Box で持つ（`ktls_rustls::KtlsServerStream` と同じ理由）。
    conn: Option<Box<ServerConnection>>,
    mode: TlsMode,
    drained_buffer: Vec<u8>,
    /// 応答の本文が途中で切れた: 閉じるときに close_notify を送らない（F-284。[`Self::skip_close_notify`]）
    truncated: std::cell::Cell<bool>,
    /// HTTP/1.1 のパイプラインで溜めた応答（F-322。[`Self::write_or_hold`]）
    held: crate::response_hold::ResponseHold,
    /// 要求の本文の残りを読まずに応えた: 閉じる前に、送られてくる本文を読み捨てる（B-600・B-599。
    /// [`Self::defer_body_drain`]）
    drain_body_before_close: bool,
}

impl crate::runtime::io::BufferedReadState for SimpleTlsServerStream {
    /// ユーザ空間 rustls が復号済みで未消費の平文（ドレインバッファ残量）を保持していれば
    /// `true`。F-116: HTTP/2 多重化メインループの可読待機前チェックに使う。
    #[inline]
    fn has_buffered_read_data(&self) -> bool {
        !self.drained_buffer.is_empty()
    }
}

impl SimpleTlsServerStream {
    /// 試験用: ハンドシェイクの済んだ rustls のセッションと接続（非ブロッキングのソケット）からストリームを作る
    /// （使う試験は socketpair を使うので unix だけ）
    #[cfg(all(test, unix))]
    pub(crate) fn for_test(inner: TcpStream, conn: ServerConnection) -> Self {
        SimpleTlsServerStream {
            inner,
            conn: Some(Box::new(conn)),
            mode: TlsMode::Rustls,
            drained_buffer: Vec::new(),
            truncated: std::cell::Cell::new(false),
            held: Default::default(),
            drain_body_before_close: false,
        }
    }

    /// 応答の本文が途中で切れた（上流が区切りの前に止まった・close_notify 無しで切れた等）: 閉じるときに close_notify を
    /// 送らない（F-284）。送ると、接続の終わりで区切る応答の切り詰めがクライアントからは正しい終わりに見える。
    /// close_notify の無い EOF なら、厳格なクライアント（rustls・OpenSSL 3 等）は不完全と分かる（nginx も誤りで閉じるときは
    /// 送らない）。
    pub fn skip_close_notify(&self) {
        self.truncated.set(true);
    }

    /// 試験用: [`Self::skip_close_notify`] の印
    #[cfg(all(test, unix))]
    pub(crate) fn skips_close_notify(&self) -> bool {
        self.truncated.get()
    }

    /// 今の要求の後ろに次の要求が届いているか（HTTP/1.1 のパイプライン。F-322）。届いていれば
    /// [`Self::write_or_hold`] は応答を送らずに溜める。要求の処理が要求ごとに設定する
    #[inline]
    pub fn set_hold_next(&mut self, next_ready: bool) {
        self.held.set_next_ready(next_ready);
    }

    // B-600・B-599: `ktls_rustls::KtlsServerStream` と同じ
    /// Marks that the answer was written before the rest of the request body was read. The connection must close,
    /// and the HTTP/1.1 request loop drains what the client still sends before closing it.
    // 断る・閉じる経路だけから呼ぶ（要求ごとに回る `poll` に展開させない。B-602 の見直しの A4）
    #[cold]
    #[inline(never)]
    pub fn defer_body_drain(&mut self) {
        self.drain_body_before_close = true;
    }

    /// Takes the mark set by [`Self::defer_body_drain`].
    #[inline]
    pub fn take_body_drain(&mut self) -> bool {
        std::mem::take(&mut self.drain_body_before_close)
    }

    /// 溜めた応答がある（F-322）
    #[inline]
    pub fn has_held(&self) -> bool {
        !self.held.is_empty()
    }

    /// 応答を書く（F-322）。次の要求が届いていれば溜め（送らない）、届いていなければ溜めた分と一緒に 1 回で送る。
    /// 溜めると上限を超える応答は、溜めた分を送ってから書く
    pub async fn write_or_hold<T: IoBuf>(
        &mut self,
        buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        let n = buf.bytes_init();
        if (self.held.next_ready() || !self.held.is_empty()) && self.held.fits(n) {
            // SAFETY: IoBuf は read_ptr() から bytes_init() バイトが初期化済み
            let data = unsafe { std::slice::from_raw_parts(buf.read_ptr(), n) };
            self.held.push(data);
            if self.held.next_ready() {
                return (Ok(n), buf);
            }
            return (self.flush_held().await.map(|()| n), buf);
        }
        crate::runtime::io::AsyncWriteRentExt::write_all(self, buf).await
    }

    /// 溜めた応答を送る（F-322）。溜めていなければ何もしない
    pub async fn flush_held(&mut self) -> io::Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let data = self.held.take();
        let (res, data) = if self.mode == TlsMode::Plain {
            let (res, data) =
                crate::runtime::io::AsyncWriteRentExt::write_all(&mut self.inner, data).await;
            (res.map(|_| ()), data)
        } else {
            let res = match self.conn.as_mut() {
                Some(conn) => match push_plaintext_server(&self.inner, conn, &data).await {
                    Ok(()) => crate::tls_writev::flush_tls_writev(&self.inner, conn).await,
                    Err(e) => Err(e),
                },
                None => Err(io::Error::other("TLS connection closed")),
            };
            (res, data)
        };
        crate::response_hold::recycle(data);
        res
    }

    /// 溜めた応答を待たずに送る（`Drop`。溜めたまま閉じる経路の保険）
    fn flush_held_now(&mut self) {
        let data = self.held.take();
        let fd = self.inner.as_raw_fd();
        if self.mode == TlsMode::Plain {
            crate::tls_writev::write_now(fd, &data);
        } else if let Some(conn) = self.conn.as_mut() {
            if std::io::Write::write_all(&mut conn.writer(), &data).is_ok() {
                let _ = crate::tls_writev::write_tls_now(fd, conn);
            }
        }
        crate::response_hold::recycle(data);
    }

    /// rustls が復号済みで抱えている平文をドレインバッファへ移し、未読があるか相手が close_notify を送っていれば
    /// `true`（どちらも `read` が待たずに返る。メッシュの L4 転送）。
    pub fn take_pending_plaintext(&mut self) -> bool {
        let mut close_notify = false;
        if let Some(conn) = self.conn.as_mut() {
            drain_rustls_into(&mut self.drained_buffer, &mut close_notify, conn.reader());
        }
        // B-691: close_notify はソケットの可読では通知されない（平文と一緒に読み終えている）
        !self.drained_buffer.is_empty() || close_notify
    }

    /// 可読になったソケットから、ブロックせずに TLS レコードを取り込み、復号した平文をドレインバッファへ移す
    /// （メッシュの L4 転送）。読み溜めが `mesh::tcp::one_way` の 1 回の読み（64 KiB）に届く前、または生の読みが
    /// 決まった回数に達したら止まる（B-858・B-865。続きは `read` か次の呼び出しが読む）。
    /// `Ok(true)` は「平文がある・相手が閉じた」
    /// （`read` が待たずに返る）、`Ok(false)` は制御レコード（TLS 1.3 の NewSessionTicket 等）だけで
    /// まだ平文が無い。kTLS で受信している場合はカーネルが平文だけを返すので常に `Ok(true)`。
    pub fn fill_plaintext_nonblocking(&mut self) -> io::Result<bool> {
        if !self.drained_buffer.is_empty() {
            return Ok(true);
        }
        let fd = self.inner.as_raw_fd();
        let Some(conn) = self.conn.as_mut() else {
            return Ok(true);
        };
        // 前の読み取りで close_notify まで読み終えていれば、ここで分かる（rustls の `Reader` は毎回答える。B-691）
        let mut close_notify = false;
        drain_rustls_into(&mut self.drained_buffer, &mut close_notify, conn.reader());
        let mut buf = [0u8; 16384];
        let mut reads = 0;
        loop {
            match raw_read(fd, &mut buf) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    let mut consumed = 0;
                    while consumed < n {
                        let r = conn.read_tls(&mut &buf[consumed..n])?;
                        if r == 0 {
                            // rustls は close_notify の後のデータを受け取らない: `read` は待たずに返る（B-691）
                            return Ok(true);
                        }
                        consumed += r;
                        conn.process_new_packets()
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        drain_rustls_into(
                            &mut self.drained_buffer,
                            &mut close_notify,
                            conn.reader(),
                        );
                    }
                    // B-858: `WouldBlock` まで読むと、相手が途切れずに送る間は戻らず、`drained_buffer` が上限なく伸びる。
                    // 次の 1 回の読みで `one_way` の 1 回の読みを超え得るようになったら戻る
                    if self.drained_buffer.len()
                        > crate::tls_writev::FILL_MAX - crate::tls_writev::FILL_PER_READ
                    {
                        return Ok(true);
                    }
                    // B-865: 平文の出ないレコードの列は大きさの判定に届かないので、読みの回数でも区切る
                    reads += 1;
                    if reads == crate::tls_writev::FILL_READS {
                        return Ok(!self.drained_buffer.is_empty() || close_notify);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(!self.drained_buffer.is_empty() || close_notify);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// HTTP/1.1 keep-alive で次のリクエストを待つ（kqueue では先読みの EAGAIN と
    /// 確認用 `poll(2)` を省く。`runtime::reactor::tcp::TcpStream::readable_lazy` 参照）。
    ///
    /// 復号済みの平文が残っていれば即座に返る。rustls 内部の平文は `read()` が毎回
    /// `drained_buffer` へ排出しているため、2 回目以降のリクエスト待ちでは
    /// `drained_buffer` だけを見ればよい（接続直後の 1 回目には使わないこと）。
    ///
    /// B-101: 全バックエンドで使う（以前は kqueue 限定）。待ってから読み取りバッファを借りる
    /// ことで、アイドルなキープアライブ接続が 64KB のバッファを抱え続けないようにする。
    pub async fn wait_next_request(&self) -> io::Result<()> {
        if crate::runtime::io::BufferedReadState::has_buffered_read_data(self) {
            return Ok(());
        }
        #[cfg(any(veil_poller_kqueue, veil_poller_epoll))]
        {
            self.inner.readable_lazy().await
        }
        #[cfg(not(any(veil_poller_kqueue, veil_poller_epoll)))]
        {
            self.inner.readable().await
        }
    }

    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut TcpStream {
        &mut self.inner
    }

    /// kTLS は無効
    pub fn is_ktls_enabled(&self) -> bool {
        false
    }

    /// kTLS 送信は無効
    pub fn is_ktls_send_enabled(&self) -> bool {
        false
    }

    /// 平文（`TlsMode::Plain`、TLS 終端なし）接続かどうか。
    ///
    /// F-141: FreeBSD の非 kTLS 静的ファイル配信経路で `sendfile(2)` を安全に使って
    /// よいかの判定に使う。`TlsMode::Rustls`（ユーザー空間 TLS）の場合はファイルの
    /// 生バイトを暗号化なしにソケットへ流すことになり平文漏洩になるため、
    /// `sendfile(2)` を使えるのは本メソッドが `true` を返す場合のみ。
    pub fn is_plain(&self) -> bool {
        self.mode == TlsMode::Plain
    }

    /// 受信をユーザー空間の rustls が復号する（`TlsMode::Rustls`）か。kTLS の受信（カーネルが復号）と平文は `false`。
    ///
    /// B-626 の見直し 4: 閉じる前の読み捨て（`proxy::h1::lingering_drain_before_close`）は、これが `true` の接続を
    /// 復号せずに生のソケットで読む（close_notify を送った後の rustls へ受信を渡さない）
    pub fn decrypts_in_user_space(&self) -> bool {
        self.mode == TlsMode::Rustls
    }

    /// ALPN でネゴシエートされたプロトコルを取得
    ///
    /// TLS ハンドシェイク完了後に呼び出すことで、
    /// クライアントと合意したプロトコルを取得できます。
    ///
    /// # Returns
    ///
    /// - `Some(b"h2")`: HTTP/2 がネゴシエートされた
    /// - `Some(b"http/1.1")`: HTTP/1.1 がネゴシエートされた
    /// - `None`: ALPN 未設定または未ネゴシエート
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.conn.as_ref().and_then(|c| c.alpn_protocol())
    }

    /// HTTP/2 がネゴシエートされたかどうか
    #[inline]
    pub fn is_http2(&self) -> bool {
        self.alpn_protocol() == Some(b"h2")
    }

    /// 2 つの不連続バッファ（ヘッダ + ボディ）を全量書き込む（F-59、F-150 改修 2）
    ///
    /// 平文（`TlsMode::Plain`）接続では 1 回の `IORING_OP_SENDMSG`（scatter-gather）で
    /// 送出し、syscall/SQE を半減する。rustls モードは両方の平文を
    /// `conn.writer()`（rustls の送信キュー）へ積んでから `flush_tls_writev` を
    /// 1 回だけ呼ぶ（`writev(2)` 1 回で送出。以前はヘッダ・ボディそれぞれで
    /// フラッシュが走り `write(2)` が 2 回発行されていた）。
    pub async fn write_all_vectored<A: IoBuf, B: IoBuf>(
        &mut self,
        a: A,
        b: B,
    ) -> (io::Result<()>, A, B) {
        if !self.held.is_empty() {
            // F-322: 溜めた応答を先に送る
            if let Err(e) = Box::pin(self.flush_held()).await {
                return (Err(e), a, b);
            }
        }
        if self.mode == TlsMode::Plain {
            return self.inner.write_all_vectored(a, b).await;
        }

        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => return (Err(io::Error::other("TLS connection closed")), a, b),
        };

        let a_slice = unsafe { std::slice::from_raw_parts(a.read_ptr(), a.bytes_init()) };
        let b_slice: &[u8] = if b.bytes_init() > 0 {
            unsafe { std::slice::from_raw_parts(b.read_ptr(), b.bytes_init()) }
        } else {
            &[]
        };
        // ヘッダと本文を 1 つの TLS の記録にまとめる（F-330）
        if let Err(e) = push_plaintext_pair_server(&self.inner, conn, a_slice, b_slice).await {
            return (Err(e), a, b);
        }
        if let Err(e) = crate::tls_writev::flush_tls_writev(&self.inner, conn).await {
            return (Err(e), a, b);
        }
        (Ok(()), a, b)
    }

    /// `batch` の区切り（前置き・本文の断片・後置き）を全量書き込む（B-1363）。平文は 1 回の SENDMSG、rustls は 1 つの
    /// 平文の列として送る。`batch` は返す
    #[cfg(feature = "http2")]
    pub(crate) async fn write_all_batch(
        &mut self,
        batch: WriteBatch,
    ) -> (io::Result<()>, WriteBatch) {
        if !self.held.is_empty() {
            // F-322: 溜めた応答を先に送る
            if let Err(e) = Box::pin(self.flush_held()).await {
                return (Err(e), batch);
            }
        }
        if self.mode == TlsMode::Plain {
            return self.inner.write_all_batch(batch).await;
        }

        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => return (Err(io::Error::other("TLS connection closed")), batch),
        };
        let res = crate::tls_writev::push_plaintext_batch(&self.inner, conn, &batch).await;
        (res, batch)
    }
}

impl AsRawFd for SimpleTlsServerStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

// ====================
// クライアント TLS ストリーム
// ====================

pub struct SimpleTlsClientStream {
    inner: TcpStream,
    conn: ClientConnection,
    /// rustls received_plaintext（既定 16KB 上限）の溢れ防止用に、復号済み平文を
    /// 退避するバッファ。大容量 TLS バックエンド応答の読み取りで上限超過を防ぐ。
    drained_buffer: Vec<u8>,
    /// 相手の close_notify を受けた（F-282: EOF で区切る応答の切り詰めを見分ける）
    close_notify: bool,
}

impl crate::runtime::io::BufferedReadState for SimpleTlsClientStream {
    /// 復号済みで未消費の平文（ドレインバッファ）を保持していれば `true`（F-175: 上流 HTTP/2
    /// アクターの可読待機前チェック）。
    #[inline]
    fn has_buffered_read_data(&self) -> bool {
        !self.drained_buffer.is_empty()
    }
}

impl SimpleTlsClientStream {
    /// [`SimpleTlsServerStream::take_pending_plaintext`] のクライアント側。
    pub fn take_pending_plaintext(&mut self) -> bool {
        drain_rustls_into(
            &mut self.drained_buffer,
            &mut self.close_notify,
            self.conn.reader(),
        );
        // B-691: close_notify はソケットの可読では通知されない（平文と一緒に読み終えている）
        !self.drained_buffer.is_empty() || self.close_notify
    }

    /// 可読になったソケットから、ブロックせずに TLS レコードを取り込み、復号した平文をドレインバッファへ移す
    /// （メッシュの L4 転送）。読み溜めが `mesh::tcp::one_way` の 1 回の読み（64 KiB）に届く前、または生の読みが
    /// 決まった回数に達したら止まる（B-858・B-865。続きは `read` か次の呼び出しが読む）。
    /// `Ok(true)` は「平文がある・相手が閉じた」
    /// （`read` が待たずに返る）、`Ok(false)` は制御レコード（TLS 1.3 の NewSessionTicket 等）だけで
    /// まだ平文が無い。kTLS で受信している場合はカーネルが平文だけを返すので常に `Ok(true)`。
    pub fn fill_plaintext_nonblocking(&mut self) -> io::Result<bool> {
        if !self.drained_buffer.is_empty() {
            return Ok(true);
        }
        let fd = self.inner.as_raw_fd();
        let conn = &mut self.conn;
        let mut buf = [0u8; 16384];
        let mut reads = 0;
        loop {
            match raw_read(fd, &mut buf) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    let mut consumed = 0;
                    while consumed < n {
                        let r = conn.read_tls(&mut &buf[consumed..n])?;
                        if r == 0 {
                            // rustls は close_notify の後のデータを受け取らない: `read` は待たずに返る（B-691）
                            return Ok(true);
                        }
                        consumed += r;
                        conn.process_new_packets()
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        drain_rustls_into(
                            &mut self.drained_buffer,
                            &mut self.close_notify,
                            conn.reader(),
                        );
                    }
                    // B-858: `WouldBlock` まで読むと、相手が途切れずに送る間は戻らず、`drained_buffer` が上限なく伸びる。
                    // 次の 1 回の読みで `one_way` の 1 回の読みを超え得るようになったら戻る
                    if self.drained_buffer.len()
                        > crate::tls_writev::FILL_MAX - crate::tls_writev::FILL_PER_READ
                    {
                        return Ok(true);
                    }
                    // B-865: 平文の出ないレコードの列は大きさの判定に届かないので、読みの回数でも区切る
                    reads += 1;
                    if reads == crate::tls_writev::FILL_READS {
                        return Ok(!self.drained_buffer.is_empty() || self.close_notify);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(!self.drained_buffer.is_empty() || self.close_notify);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 可読になったソケットに届いているレコードを待たずに取り込み、未読の平文を見せる（B-911）。空は、平文がまだ無い。
    /// 平文を残さずに相手が閉じたら誤り。`None` は、カーネルが平文を返す接続（kTLS の受信。この型には無い）
    pub(crate) fn unread_plaintext(&mut self) -> io::Result<Option<&mut Vec<u8>>> {
        if self.fill_plaintext_nonblocking()? && self.drained_buffer.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Some(&mut self.drained_buffer))
    }

    /// ALPN で HTTP/2（`h2`）が選ばれたか（F-175）。
    #[inline]
    pub fn negotiated_h2(&self) -> bool {
        self.conn.alpn_protocol() == Some(b"h2")
    }

    /// B-661: プールのアイドルの接続に未読のバイトが届いていたとき、まだ次の要求に使えるか（届いたレコードを読んで
    /// 調べる。握手のレコードだけがレコードの境目まで届いていれば使える。[`crate::pool::tls_unread_only_handshake`]）。
    /// `MSG_PEEK` が未読のデータを見つけたときだけ呼ぶ
    pub(crate) fn pooled_unread_reusable(&mut self) -> bool {
        crate::pool::tls_unread_only_handshake(self.inner.as_raw_fd(), &mut self.conn)
    }

    /// 試験用: ハンドシェイクの済んだ rustls のセッションと接続（非ブロッキングのソケット）からストリームを作る
    /// （使う試験は socketpair を使うので unix だけ）
    #[cfg(all(test, unix))]
    pub(crate) fn for_test(inner: TcpStream, conn: ClientConnection) -> Self {
        SimpleTlsClientStream {
            inner,
            conn,
            drained_buffer: Vec::new(),
            close_notify: false,
        }
    }

    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut TcpStream {
        &mut self.inner
    }

    /// kTLS は無効
    pub fn is_ktls_enabled(&self) -> bool {
        false
    }

    /// kTLS 送信は無効
    pub fn is_ktls_send_enabled(&self) -> bool {
        false
    }

    /// F-44: ストリームを構成要素に分解する。
    ///
    /// HTTP/3 ストリーミング経路の全二重 TLS ラッパー（`http3_stream::TlsBackend`）構築用。
    /// 戻り値は `(TCP ストリーム, rustls セッション, 復号済みドレインバッファ)`。
    ///
    /// close_notify（B-401）は受け取った側（`TlsBackend`）が閉じるときに送るので、ここでは `Drop` を通さない。
    pub fn into_parts(self) -> (TcpStream, ClientConnection, Vec<u8>) {
        let mut this = std::mem::ManuallyDrop::new(self);
        let drained = std::mem::take(&mut this.drained_buffer);
        // SAFETY: `this` は ManuallyDrop で、以後 drop も参照もしない。`inner`・`conn` はここで 1 度だけ読み出して
        // 所有権を移す（二重に閉じない・二重に解放しない）。所有権を持つ残りのフィールド（drained_buffer）は上で
        // 取り出し済みで、残りは Copy なので何もリークしない
        let (inner, conn) = unsafe { (std::ptr::read(&this.inner), std::ptr::read(&this.conn)) };
        (inner, conn, drained)
    }
}

impl AsRawFd for SimpleTlsClientStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

// ====================
// サーバーハンドシェイク
// ====================

async fn do_server_handshake(
    stream: &TcpStream,
    conn: &mut ServerConnection,
    initial_data: &mut Option<Vec<u8>>,
) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut read_buf = vec![0u8; 16384];

    while conn.is_handshaking() {
        // 先行読み取りデータがあれば先に処理
        if let Some(data) = initial_data.take() {
            if !data.is_empty() {
                crate::tls_writev::read_tls_all(&mut *conn, &data)?;
                // データの処理後にハンドシェイクが終わる可能性があるため、ループの先頭に戻る
                continue;
            }
        }

        crate::tls_writev::flush_tls_writev(stream, conn).await?;

        if conn.wants_read() {
            loop {
                match raw_read(fd, &mut read_buf) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF during handshake",
                        ))
                    }
                    Ok(n) => {
                        crate::tls_writev::read_tls_all(&mut *conn, &read_buf[..n])?;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        stream.readable().await?;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    // ハンドシェイク完了後、バッファリングされた TLS レコードを全て送信
    // TLS 1.3 ではセッションチケット (NewSessionTicket) がハンドシェイク後に送信される
    crate::tls_writev::flush_tls_writev(stream, conn).await?;

    Ok(())
}

async fn do_client_handshake(stream: &TcpStream, conn: &mut ClientConnection) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut read_buf = vec![0u8; 16384];
    while conn.is_handshaking() {
        crate::tls_writev::flush_tls_writev(stream, conn).await?;

        if conn.wants_read() {
            loop {
                match raw_read(fd, &mut read_buf) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF during handshake",
                        ))
                    }
                    Ok(n) => {
                        crate::tls_writev::read_tls_all(&mut *conn, &read_buf[..n])?;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        stream.readable().await?;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    // ハンドシェイク完了後、バッファリングされた TLS レコードを全て送信
    // TLS 1.3 ではクライアントの Finished メッセージがここで送信される
    crate::tls_writev::flush_tls_writev(stream, conn).await?;

    Ok(())
}

// ====================
// accept / connect
// ====================

pub async fn accept(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    mut initial_data: Option<Vec<u8>>,
) -> io::Result<SimpleTlsServerStream> {
    let mut conn =
        ServerConnection::new(config).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    do_server_handshake(&stream, &mut conn, &mut initial_data).await?;

    Ok(SimpleTlsServerStream {
        inner: stream,
        conn: Some(Box::new(conn)),
        mode: TlsMode::Rustls,
        drained_buffer: Vec::new(),
        truncated: std::cell::Cell::new(false),
        held: Default::default(),
        drain_body_before_close: false,
    })
}

/// [`accept`] と同じだが、相手のクライアント証明書（leaf の DER）も返す（メッシュの mTLS。F-217）。
pub async fn accept_with_peer_cert(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    mut initial_data: Option<Vec<u8>>,
) -> io::Result<(SimpleTlsServerStream, Option<Vec<u8>>)> {
    let mut conn =
        ServerConnection::new(config).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    do_server_handshake(&stream, &mut conn, &mut initial_data).await?;
    let peer_cert = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref().to_vec());

    Ok((
        SimpleTlsServerStream {
            inner: stream,
            conn: Some(Box::new(conn)),
            mode: TlsMode::Rustls,
            drained_buffer: Vec::new(),
            truncated: std::cell::Cell::new(false),
            held: Default::default(),
            drain_body_before_close: false,
        },
        peer_cert,
    ))
}

/// 平文（TLSなし）接続をアクセプト（H2C対応用）
pub async fn accept_plain(
    stream: TcpStream,
    initial_data: Option<Vec<u8>>,
) -> io::Result<SimpleTlsServerStream> {
    Ok(SimpleTlsServerStream {
        inner: stream,
        conn: None,
        mode: TlsMode::Plain,
        drained_buffer: initial_data.unwrap_or_default(),
        truncated: std::cell::Cell::new(false),
        held: Default::default(),
        drain_body_before_close: false,
    })
}

pub async fn connect(
    stream: TcpStream,
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
) -> io::Result<SimpleTlsClientStream> {
    let mut conn = ClientConnection::new(config, server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    do_client_handshake(&stream, &mut conn).await?;

    Ok(SimpleTlsClientStream {
        inner: stream,
        conn,
        drained_buffer: Vec::new(),
        close_notify: false,
    })
}

// ====================
// AsyncReadRent 実装（サーバー）
// ====================

impl crate::runtime::io::AsyncReadRent for SimpleTlsServerStream {
    /// ユーザー空間の TLS（`TlsMode::Rustls`）の読み取りだけが、受信の列にデータがある間は待たずに返る（B-612。閉じる前の
    /// 読み捨てが見る [`Self::decrypts_in_user_space`] と同じ値）
    #[inline]
    fn reads_may_complete_inline(&self) -> bool {
        self.decrypts_in_user_space()
    }

    /// HTTP/1.1 の閉じる前の読み捨てと同じ述語（[`Self::decrypts_in_user_space`]）で決める（B-687）
    fn socket_under_user_space_tls(&mut self) -> Option<&mut TcpStream> {
        self.decrypts_in_user_space().then_some(&mut self.inner)
    }

    #[inline]
    fn read<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        self.read_plaintext::<{ crate::tls_writev::READ_WAIT }, T>(buf)
    }

    #[inline]
    fn read_ready<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        self.read_plaintext::<{ crate::tls_writev::READ_READY }, T>(buf)
    }

    async fn readv<T: IoVecBufMut>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        // IoVec stub のため未サポート
        (Err(io::Error::other("readv not supported")), buf)
    }
}

impl SimpleTlsServerStream {
    /// メッシュの L4 の中継（`mesh::tcp`。B-869）: ユーザー空間の TLS の状態。平文と kTLS（カーネルが暗号化・復号する）は `None`
    #[cfg(feature = "mesh")]
    #[inline]
    pub(crate) fn user_space_tls(&mut self) -> Option<&mut rustls::ServerConnection> {
        match self.mode {
            TlsMode::Rustls => self.conn.as_deref_mut(),
            _ => None,
        }
    }

    /// メッシュの L4 の中継: 待たずに 1 回読む。ユーザー空間の TLS か、復号済みの平文が残っているときだけ呼ぶ
    #[cfg(feature = "mesh")]
    pub(crate) fn read_plaintext_now(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        crate::tls_writev::read_at_once(
            self.read_plaintext::<{ crate::tls_writev::READ_TRY }, _>(buf),
        )
    }

    /// `read`・`read_ready`・`try_read` の本体。`MODE` は [`crate::tls_writev`] の `READ_WAIT`（平文が出るまで待つ）か、
    /// `READ_READY`・`READ_TRY`（平文が出なければ `WouldBlock` を返す。B-769）。`READ_TRY` は協調の予算で `Pending` を返さない。
    /// `READ_STEP` は `READ_TRY` で、生の読み 1 回で平文が出なければ `Interrupted` を返す（B-774）
    async fn read_plaintext<const MODE: u8, T: IoBufMut>(
        &mut self,
        mut buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        if !self.held.is_empty() {
            // F-322: 溜めた応答を先に送る（溜めない読み書きが続いた。まれなので Box に入れてフューチャを太らせない）
            if let Err(e) = Box::pin(self.flush_held()).await {
                return (Err(e), buf);
            }
        }
        // ドレインバッファがあれば優先的に返す
        if !self.drained_buffer.is_empty() {
            let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
            unsafe {
                std::ptr::copy_nonoverlapping(self.drained_buffer.as_ptr(), buf.write_ptr(), len);
                buf.set_init(len);
            }
            self.drained_buffer.drain(..len);
            return (Ok(len), buf);
        }

        // 平文モードの場合は直接読み取る
        if self.mode == TlsMode::Plain {
            return self.inner.read(buf).await;
        }

        let fd = self.inner.as_raw_fd();
        loop {
            // rustls が復号済みの平文を drained_buffer の uninit スペアへ直書きで取り出す
            // （received_plaintext 既定 16KB 上限の溢れ防止。大容量 h2/TLS アップロード対応）。
            // 相手の close_notify を受けたかは、ここで毎周分かる（rustls の `Reader` は受けた後ずっと `Ok(0)` を返す）ので、
            // 型に欄を足さない。参照を取る変数はブロックの中に閉じ、待ちをまたいでフューチャに残さない（B-691）
            let close_notify = {
                let conn = match self.conn.as_mut() {
                    Some(c) => c,
                    None => return (Err(io::Error::other("TLS connection closed")), buf),
                };
                let mut seen = false;
                drain_rustls_into(&mut self.drained_buffer, &mut seen, conn.reader());
                seen
            };

            if !self.drained_buffer.is_empty() {
                let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.drained_buffer.as_ptr(),
                        buf.write_ptr(),
                        len,
                    );
                    buf.set_init(len);
                }
                self.drained_buffer.drain(..len);
                return (Ok(len), buf);
            }

            #[cfg(veil_rt_reactor)]
            if MODE != crate::tls_writev::READ_TRY && MODE != crate::tls_writev::READ_STEP {
                crate::tls_writev::CoopTick.await;
            }
            let fed = crate::tls_writev::with_rx_scratch(
                |read_buf| -> io::Result<crate::tls_writev::RxFed> {
                    // B-880: 待たない読みは、平文の出ない生の読みを `FILL_READS` 回まで続ける。数は同期の区間の中だけに置く
                    // （待ちをまたぐ変数は `read` のフューチャを太らせる）
                    let mut quiet = 0;
                    loop {
                        let n = match raw_read(fd, read_buf) {
                            Ok(0) => return Ok(crate::tls_writev::RxFed::Eof),
                            Ok(n) => n,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(crate::tls_writev::RxFed::WouldBlock)
                            }
                            Err(e) => return Err(e),
                        };
                        let conn = self
                            .conn
                            .as_mut()
                            .ok_or_else(|| io::Error::other("TLS connection closed"))?;
                        let mut closed = false;
                        let mut consumed = 0;
                        while consumed < n {
                            let r = conn.read_tls(&mut &read_buf[consumed..n])?;
                            if r == 0 {
                                // rustls は close_notify の後のデータを受け取らない（捨てる）。取り出した平文が無ければ
                                // 読み続けずに EOF を返す（B-691）
                                if self.drained_buffer.is_empty() {
                                    return Ok(crate::tls_writev::RxFed::Eof);
                                }
                                break;
                            }
                            consumed += r;
                            conn.process_new_packets()
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            // 各 process 後に平文を退避し received_plaintext を空に保つ。
                            drain_rustls_into(&mut self.drained_buffer, &mut closed, conn.reader());
                        }
                        if MODE == crate::tls_writev::READ_TRY && self.drained_buffer.is_empty() {
                            if closed {
                                // close_notify は次の可読では通知されない（B-691）
                                return Ok(crate::tls_writev::RxFed::Eof);
                            }
                            quiet += 1;
                            if quiet < crate::tls_writev::FILL_READS {
                                continue;
                            }
                            return Ok(crate::tls_writev::RxFed::WouldBlock);
                        }
                        // B-880: 待つ読みで平文が出なかった。短い読みは受信の列を読み切ったので、空振りの `read(2)` をせずに可読を
                        // 待つ（待ちは必ず実行器へ戻る）。満杯なら続きが在り得るので、譲ってから読む。close_notify は可読では通知されない
                        // （B-691）ので、待たずに輪の先頭で見る
                        #[cfg(veil_rt_uring)]
                        if MODE == crate::tls_writev::READ_WAIT && self.drained_buffer.is_empty() {
                            if n < read_buf.len() && !closed {
                                return Ok(crate::tls_writev::RxFed::WouldBlock);
                            }
                            return Ok(crate::tls_writev::RxFed::FullWithoutPlaintext);
                        }
                        return Ok(crate::tls_writev::RxFed::Fed);
                    }
                },
            );
            match fed {
                // B-774: 平文の出ないレコードの列で、この輪を回り続けない（続けるかは呼び出し側が決める）
                Ok(crate::tls_writev::RxFed::Fed)
                    if MODE == crate::tls_writev::READ_STEP && self.drained_buffer.is_empty() =>
                {
                    return (Err(io::ErrorKind::Interrupted.into()), buf);
                }
                // B-880: 続きがあれば次の生の読みも待たないので、読むたびに実行器へ戻る（reactor は読む前に `CoopTick` で数える）
                #[cfg(veil_rt_uring)]
                Ok(crate::tls_writev::RxFed::FullWithoutPlaintext) => {
                    crate::runtime::yield_now().await;
                }
                Ok(crate::tls_writev::RxFed::Fed) => {}
                Ok(crate::tls_writev::RxFed::Eof) => return (Ok(0), buf),
                // B-691: close_notify を受けていて平文が残っていない: TCP が閉じるのを待たずに EOF を返す（その後の
                // RST も誤りにしない）。kTLS の受信と同じ
                Ok(crate::tls_writev::RxFed::WouldBlock) | Err(_) if close_notify => {
                    return (Ok(0), buf);
                }
                Ok(crate::tls_writev::RxFed::WouldBlock) => {
                    if MODE != crate::tls_writev::READ_WAIT {
                        if let Some(conn) = self.conn.as_mut() {
                            crate::tls_writev::answer_records_now(fd, conn);
                        }
                        return (Err(io::ErrorKind::WouldBlock.into()), buf);
                    }
                    if let Err(e) = self.inner.readable().await {
                        return (Err(e), buf);
                    }
                }
                Err(e) => return (Err(e), buf),
            }
        }
    }
}

impl crate::runtime::io::AsyncWriteRent for SimpleTlsServerStream {
    async fn write<T: IoBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        if !self.held.is_empty() {
            // F-322: 溜めた応答を先に送る（溜めない読み書きが続いた。まれなので Box に入れてフューチャを太らせない）
            if let Err(e) = Box::pin(self.flush_held()).await {
                return (Err(e), buf);
            }
        }
        if self.mode == TlsMode::Plain {
            return self.inner.write(buf).await;
        }

        let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };
        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => return (Err(io::Error::other("TLS connection closed")), buf),
        };

        // rustls の送信平文バッファ（既定 64KB）には上限があり、巨大 slice を
        // `write_all` すると受理不能時に WriteZero（"failed to write whole buffer"）で
        // 失敗する（F-116: HTTP/2 多重化の連結送出は 64KB を超えうる）。`write` は
        // 部分書き込みを返してよい契約のため、rustls が受理できた分だけ書き込み、
        // TLS レコードを送出して受理バイト数を返す（呼び出し側の
        // `AsyncWriteRentExt::write_all`〈B-27 SlicedIoBuf〉が残りを継続する）。
        let accepted = {
            let mut wr = conn.writer();
            match std::io::Write::write(&mut wr, slice) {
                Ok(0) if !slice.is_empty() => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "rustls writer accepted 0 bytes",
                        )),
                        buf,
                    );
                }
                Ok(n) => n,
                Err(e) => return (Err(e), buf),
            }
        };

        if let Err(e) = crate::tls_writev::flush_tls_writev(&self.inner, conn).await {
            return (Err(e), buf);
        }

        (Ok(accepted), buf)
    }

    async fn writev<T: IoVecBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        // IoVec stub のため未サポート
        (Err(io::Error::other("writev not supported")), buf)
    }

    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// close_notify を送ってから送信側を閉じる（B-401。HTTP/2 の GOAWAY の後・HTTP/1.1 の閉じる前の読み捨ての前。
    /// 読み捨ては続けられる）。応答の本文が途中で切れた接続には close_notify を送らない（`Drop` と同じ判断。F-284。
    /// B-626 の見直し 3）。送った後の `Drop` はもう送らない（rustls は送った印を持つ）
    async fn shutdown(&mut self) -> io::Result<()> {
        // F-322: 溜めた応答を先に送る
        Box::pin(self.flush_held()).await?;
        if self.mode == TlsMode::Rustls && !self.truncated.get() {
            if let Some(conn) = self.conn.as_mut() {
                crate::tls_writev::send_close_notify(
                    &self.inner,
                    conn,
                    crate::tls_writev::CLOSE_NOTIFY_WAIT,
                )
                .await;
            }
        }
        self.inner.shutdown(std::net::Shutdown::Write)
    }
}

/// L4 の TLS 終端の中継（B-774）
#[cfg(feature = "l4-proxy")]
impl crate::l4::tls_relay::RelayClient for SimpleTlsServerStream {
    #[inline]
    fn socket(&self) -> &TcpStream {
        &self.inner
    }

    #[inline]
    fn tls(&mut self) -> Option<&mut ServerConnection> {
        self.conn.as_deref_mut()
    }

    #[inline]
    fn take_unread(&mut self) -> bool {
        self.take_pending_plaintext()
    }

    fn read_step(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        crate::tls_writev::read_at_once(
            self.read_plaintext::<{ crate::tls_writev::READ_STEP }, _>(buf),
        )
    }

    fn mark_truncated(&self) {
        self.skip_close_notify();
    }
}

/// 閉じるときに close_notify を送る（B-401）。HTTP/1.1 の `Connection: close`・キープアライブの満了・graceful shutdown・
/// 誤りの応答の後など、どの経路で閉じても通るように `Drop` で送る。待てないので 1 回だけ試す。
impl Drop for SimpleTlsServerStream {
    fn drop(&mut self) {
        if !self.held.is_empty() {
            self.flush_held_now();
        }
        if self.mode == TlsMode::Rustls && !self.truncated.get() {
            if let Some(conn) = self.conn.as_mut() {
                crate::tls_writev::send_close_notify_now(self.inner.as_raw_fd(), conn);
            }
        }
    }
}

// ====================
// AsyncReadRent 実装（クライアント）
// ====================

impl crate::runtime::io::AsyncReadRent for SimpleTlsClientStream {
    fn eof_was_clean(&self) -> bool {
        self.close_notify
    }

    /// 読み取りは常にユーザー空間の TLS で、受信の列にデータがある間は待たずに返る（B-612）
    #[inline]
    fn reads_may_complete_inline(&self) -> bool {
        true
    }

    #[inline]
    fn read<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        self.read_plaintext::<{ crate::tls_writev::READ_WAIT }, T>(buf)
    }

    #[inline]
    fn read_ready<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = crate::runtime::io::BufResult<usize, T>> {
        self.read_plaintext::<{ crate::tls_writev::READ_READY }, T>(buf)
    }

    async fn readv<T: IoVecBufMut>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        // IoVec stub のため未サポート
        (Err(io::Error::other("readv not supported")), buf)
    }
}

impl SimpleTlsClientStream {
    /// ユーザー空間の TLS の状態（メッシュの L4 の中継。B-869。HTTP/1.1 の上流への要求の本文。B-911）
    #[inline]
    pub(crate) fn user_space_tls(&mut self) -> Option<&mut rustls::ClientConnection> {
        Some(&mut self.conn)
    }

    /// メッシュの L4 の中継: 待たずに 1 回読む。ユーザー空間の TLS か、復号済みの平文が残っているときだけ呼ぶ
    #[cfg(feature = "mesh")]
    pub(crate) fn read_plaintext_now(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        crate::tls_writev::read_at_once(
            self.read_plaintext::<{ crate::tls_writev::READ_TRY }, _>(buf),
        )
    }

    /// `read`・`read_ready`・`try_read` の本体。`MODE` は [`crate::tls_writev`] の `READ_WAIT`（平文が出るまで待つ）か、
    /// `READ_READY`・`READ_TRY`（平文が出なければ `WouldBlock` を返す。B-769）。`READ_TRY` は協調の予算で `Pending` を返さない
    async fn read_plaintext<const MODE: u8, T: IoBufMut>(
        &mut self,
        mut buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        // ドレインバッファがあれば優先的に返す
        if !self.drained_buffer.is_empty() {
            let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
            unsafe {
                std::ptr::copy_nonoverlapping(self.drained_buffer.as_ptr(), buf.write_ptr(), len);
                buf.set_init(len);
            }
            self.drained_buffer.drain(..len);
            return (Ok(len), buf);
        }

        let fd = self.inner.as_raw_fd();
        loop {
            // rustls が復号済みの平文を drained_buffer の uninit スペアへ直書きで取り出す
            // （received_plaintext 既定 16KB 上限の溢れ防止）。
            drain_rustls_into(
                &mut self.drained_buffer,
                &mut self.close_notify,
                self.conn.reader(),
            );

            if !self.drained_buffer.is_empty() {
                let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.drained_buffer.as_ptr(),
                        buf.write_ptr(),
                        len,
                    );
                    buf.set_init(len);
                }
                self.drained_buffer.drain(..len);
                return (Ok(len), buf);
            }

            #[cfg(veil_rt_reactor)]
            if MODE != crate::tls_writev::READ_TRY {
                crate::tls_writev::CoopTick.await;
            }
            let fed = crate::tls_writev::with_rx_scratch(
                |read_buf| -> io::Result<crate::tls_writev::RxFed> {
                    // B-880: 待たない読みは、平文の出ない生の読みを `FILL_READS` 回まで続ける。数は同期の区間の中だけに置く
                    // （待ちをまたぐ変数は `read` のフューチャを太らせる）
                    let mut quiet = 0;
                    loop {
                        let n = match raw_read(fd, read_buf) {
                            Ok(0) => return Ok(crate::tls_writev::RxFed::Eof),
                            Ok(n) => n,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(crate::tls_writev::RxFed::WouldBlock)
                            }
                            Err(e) => return Err(e),
                        };
                        let conn = &mut self.conn;
                        let mut consumed = 0;
                        while consumed < n {
                            let r = conn.read_tls(&mut &read_buf[consumed..n])?;
                            if r == 0 {
                                // rustls は close_notify の後のデータを受け取らない（捨てる）。取り出した平文が無ければ
                                // 読み続けずに EOF を返す（B-691）
                                if self.drained_buffer.is_empty() {
                                    return Ok(crate::tls_writev::RxFed::Eof);
                                }
                                break;
                            }
                            consumed += r;
                            conn.process_new_packets()
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            // 各 process 後に平文を退避し received_plaintext を空に保つ。close_notify を受けたかの印
                            // （F-282: EOF で区切る応答の完了の判定に使う）も、ここで立つ
                            drain_rustls_into(
                                &mut self.drained_buffer,
                                &mut self.close_notify,
                                conn.reader(),
                            );
                        }
                        if MODE == crate::tls_writev::READ_TRY && self.drained_buffer.is_empty() {
                            quiet += 1;
                            if quiet < crate::tls_writev::FILL_READS {
                                continue;
                            }
                            return Ok(crate::tls_writev::RxFed::WouldBlock);
                        }
                        // B-880: 待つ読みで平文が出なかった。短い読みは受信の列を読み切ったので、空振りの `read(2)` をせずに可読を
                        // 待つ（待ちは必ず実行器へ戻る）。満杯なら続きが在り得るので、譲ってから読む。close_notify は可読では通知されない
                        // （B-691）ので、待たずに輪の先頭で見る
                        #[cfg(veil_rt_uring)]
                        if MODE == crate::tls_writev::READ_WAIT && self.drained_buffer.is_empty() {
                            if n < read_buf.len() && !self.close_notify {
                                return Ok(crate::tls_writev::RxFed::WouldBlock);
                            }
                            return Ok(crate::tls_writev::RxFed::FullWithoutPlaintext);
                        }
                        return Ok(crate::tls_writev::RxFed::Fed);
                    }
                },
            );
            match fed {
                // B-880: 続きがあれば次の生の読みも待たないので、読むたびに実行器へ戻る（reactor は読む前に `CoopTick` で数える）
                #[cfg(veil_rt_uring)]
                Ok(crate::tls_writev::RxFed::FullWithoutPlaintext) => {
                    crate::runtime::yield_now().await;
                }
                Ok(crate::tls_writev::RxFed::Fed) => {}
                Ok(crate::tls_writev::RxFed::Eof) => return (Ok(0), buf),
                // B-691: close_notify を受けていて平文が残っていない: TCP が閉じるのを待たずに EOF を返す（その後の
                // RST も誤りにしない）。kTLS の受信と同じ
                Ok(crate::tls_writev::RxFed::WouldBlock) | Err(_) if self.close_notify => {
                    return (Ok(0), buf);
                }
                Ok(crate::tls_writev::RxFed::WouldBlock) => {
                    if MODE != crate::tls_writev::READ_WAIT {
                        crate::tls_writev::answer_records_now(fd, &mut self.conn);
                        return (Err(io::ErrorKind::WouldBlock.into()), buf);
                    }
                    if let Err(e) = self.inner.readable().await {
                        return (Err(e), buf);
                    }
                }
                Err(e) => return (Err(e), buf),
            }
        }
    }
}

impl crate::runtime::io::AsyncWriteRent for SimpleTlsClientStream {
    async fn write<T: IoBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };

        // rustls の送信平文バッファ（既定 64KB）には上限があり、巨大 slice を
        // `write_all` すると受理不能時に WriteZero（"failed to write whole buffer"）で
        // 失敗する（F-116: HTTP/2 多重化の連結送出は 64KB を超えうる）。`write` は
        // 部分書き込みを返してよい契約のため、rustls が受理できた分だけ書き込み、
        // TLS レコードを送出して受理バイト数を返す（呼び出し側の
        // `AsyncWriteRentExt::write_all`〈B-27 SlicedIoBuf〉が残りを継続する）。
        let accepted = {
            let mut wr = self.conn.writer();
            match std::io::Write::write(&mut wr, slice) {
                Ok(0) if !slice.is_empty() => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "rustls writer accepted 0 bytes",
                        )),
                        buf,
                    );
                }
                Ok(n) => n,
                Err(e) => return (Err(e), buf),
            }
        };

        if let Err(e) = crate::tls_writev::flush_tls_writev(&self.inner, &mut self.conn).await {
            return (Err(e), buf);
        }

        (Ok(accepted), buf)
    }

    async fn writev<T: IoVecBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        // IoVec stub のため未サポート
        (Err(io::Error::other("writev not supported")), buf)
    }

    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// close_notify を送ってから送信側を閉じる（B-401）。
    async fn shutdown(&mut self) -> io::Result<()> {
        crate::tls_writev::send_close_notify(
            &self.inner,
            &mut self.conn,
            crate::tls_writev::CLOSE_NOTIFY_WAIT,
        )
        .await;
        self.inner.shutdown(std::net::Shutdown::Write)
    }
}

/// 上流の HTTP/2 の接続（B-833）
#[cfg(feature = "http2")]
impl crate::http2::upstream_mux::MuxIo for SimpleTlsClientStream {
    type Write = crate::http2::upstream_mux::MuxWrite;

    #[inline]
    fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write {
        let fd = self.inner.as_raw_fd();
        Self::Write::Tls(crate::tls_writev::ClientTlsWrite::begin(
            fd,
            Some(&mut *self.conn),
            buf,
            at,
        ))
    }

    #[inline]
    fn poll_write(
        &mut self,
        write: &mut Self::Write,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<(io::Result<usize>, Vec<u8>)> {
        write.poll(self.inner.as_raw_fd(), Some(&mut self.conn), cx)
    }

    #[cfg(veil_rt_uring)]
    fn write_yielded(write: &Self::Write) -> bool {
        write.yielded()
    }

    fn try_read(&mut self, buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        crate::tls_writev::read_at_once(
            self.read_plaintext::<{ crate::tls_writev::READ_TRY }, _>(buf),
        )
    }
}

/// 上流の接続を閉じるときも close_notify を送る（B-401。プールから捨てる・上流の `Connection: close` 等）。
/// 待てないので 1 回だけ試す。
impl Drop for SimpleTlsClientStream {
    fn drop(&mut self) {
        crate::tls_writev::send_close_notify_now(self.inner.as_raw_fd(), &mut self.conn);
    }
}

// ====================
// アクセプター / コネクター
// ====================

#[derive(Clone)]
pub struct SimpleTlsAcceptor {
    config: Arc<ServerConfig>,
    /// ハンドシェイクで読むグローバルの TLS 設定のスロット（ALPN のプロファイル。F-260）
    profile: crate::tls_reload::AlpnProfile,
}

impl SimpleTlsAcceptor {
    pub fn new(config: Arc<ServerConfig>) -> Self {
        SimpleTlsAcceptor {
            config,
            profile: crate::tls_reload::AlpnProfile::H2AndH1,
        }
    }

    /// ALPN のプロファイルを設定する（`config` はそのプロファイルの起動時の設定。F-260）
    pub fn with_profile(
        mut self,
        profile: crate::tls_reload::AlpnProfile,
        config: Arc<ServerConfig>,
    ) -> Self {
        self.profile = profile;
        self.config = config;
        self
    }

    /// kTLS 設定は無視（互換性のため）
    pub fn with_ktls(self, _enable: bool) -> Self {
        self
    }

    pub async fn accept(
        &self,
        stream: TcpStream,
        initial_data: Option<Vec<u8>>,
    ) -> io::Result<SimpleTlsServerStream> {
        // F-03: ホットリロードされた証明書があればそれを使う（毎ハンドシェイクでスナップショット取得）
        let config = crate::tls_reload::current_tls_config(self.profile)
            .unwrap_or_else(|| self.config.clone());
        accept(stream, config, initial_data).await
    }

    /// 平文（TLSなし）接続をアクセプト（H2C対応用）
    pub async fn accept_plain(
        &self,
        stream: TcpStream,
        initial_data: Option<Vec<u8>>,
    ) -> io::Result<SimpleTlsServerStream> {
        accept_plain(stream, initial_data).await
    }
}

#[derive(Clone)]
pub struct SimpleTlsConnector {
    config: Arc<ClientConfig>,
}

impl SimpleTlsConnector {
    pub fn new(config: Arc<ClientConfig>) -> Self {
        SimpleTlsConnector { config }
    }

    /// kTLS 設定は無視（互換性のため）
    pub fn with_ktls(self, _enable: bool) -> Self {
        self
    }

    /// rustls の設定（Proxy-Wasm の `http_call` を tick のスレッドがブロッキングで行うときに使う。B-950）
    #[cfg(feature = "wasm")]
    pub(crate) fn client_config(&self) -> Arc<ClientConfig> {
        self.config.clone()
    }

    pub async fn connect(
        &self,
        stream: TcpStream,
        server_name: &str,
    ) -> io::Result<SimpleTlsClientStream> {
        let server_name = ServerName::try_from(server_name.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        connect(stream, self.config.clone(), server_name).await
    }
}

/// デフォルトのクライアント設定を作成
pub fn default_client_config() -> Arc<ClientConfig> {
    let config = ClientConfig::builder()
        .with_root_certificates(crate::trust_store::default_roots())
        .with_no_client_auth();

    Arc::new(config)
}

/// 証明書検証をスキップするカスタム検証器（テスト/自己署名証明書用）
#[derive(Debug)]
pub struct SkipServerVerification;

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        crate::tls_provider::provider::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
            .to_vec()
    }
}

/// 証明書検証をスキップするクライアント設定（テスト用/自己署名証明書）
pub fn insecure_client_config() -> Arc<ClientConfig> {
    let config = ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification))
        .with_no_client_auth();

    Arc::new(config)
}

/// B-858・B-865: 相手が途切れずに送る間も、`fill_plaintext_nonblocking` は `mesh::tcp::one_way` の 1 回の読み（64 KiB）に届く前、または
/// 決まった回数の読みで戻る
#[cfg(all(test, unix))]
mod b858_fill_plaintext_tests {
    use super::{SimpleTlsClientStream, SimpleTlsServerStream};
    use crate::pool::idle_tls_test_util as util;
    use std::io::Write;
    use std::os::unix::io::IntoRawFd;

    use crate::tls_writev::{FILL_MAX, FILL_PER_READ};

    /// 測った値を残す（`eprintln!` は成功した試験では表示されないので、stderr へ直接書く）
    fn report(side: &str, took: std::time::Duration, len: usize) {
        let _ = writeln!(
            std::io::stderr(),
            "b858 simple_tls {side}: returned after {took:?} with {len} bytes buffered"
        );
    }

    #[test]
    fn b858_server_fill_plaintext_is_bounded_under_flood() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsServerStream::for_test(ours, server);
        let peer = util::flood(client, sock);
        let start = std::time::Instant::now();
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let (took, len) = (start.elapsed(), s.drained_buffer.len());
        drop(s);
        peer.join().unwrap();
        report("server", took, len);
        assert!(ready);
        assert!((1..FILL_MAX).contains(&len), "{len} bytes buffered");
    }

    #[test]
    fn b858_client_fill_plaintext_is_bounded_under_flood() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsClientStream::for_test(ours, client);
        let peer = util::flood(server, sock);
        let start = std::time::Instant::now();
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let (took, len) = (start.elapsed(), s.drained_buffer.len());
        drop(s);
        peer.join().unwrap();
        report("client", took, len);
        assert!(ready);
        assert!((1..FILL_MAX).contains(&len), "{len} bytes buffered");
    }

    /// 届いている分はまとめて読む（最初の平文で戻らない = 可読の待ちと書き込みの回数を増やさない）
    #[test]
    fn b858_server_fill_plaintext_batches_up_to_one_pump() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsServerStream::for_test(ours, server);
        // 呼ぶ前に全部書き終えている。相手は開けたまま
        let _sock = util::write_records(client, sock);
        let start = std::time::Instant::now();
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let (took, len) = (start.elapsed(), s.drained_buffer.len());
        report("server batch", took, len);
        assert!(ready);
        assert!(
            len > FILL_MAX - FILL_PER_READ && len < FILL_MAX,
            "{len} bytes buffered"
        );
    }

    /// 届いている分はまとめて読む（最初の平文で戻らない = 可読の待ちと書き込みの回数を増やさない）
    #[test]
    fn b858_client_fill_plaintext_batches_up_to_one_pump() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsClientStream::for_test(ours, client);
        // 呼ぶ前に全部書き終えている。相手は開けたまま
        let _sock = util::write_records(server, sock);
        let start = std::time::Instant::now();
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let (took, len) = (start.elapsed(), s.drained_buffer.len());
        report("client batch", took, len);
        assert!(ready);
        assert!(
            len > FILL_MAX - FILL_PER_READ && len < FILL_MAX,
            "{len} bytes buffered"
        );
    }

    /// B-865: 読みの回数の上限。小さいレコードは大きさの判定に届かなくても、1 回の呼び出しで 64 KiB の暗号文まで
    #[test]
    fn b865_server_fill_plaintext_caps_reads_of_small_records() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsServerStream::for_test(ours, server);
        let _sock = util::write_small_records(client, sock);
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let len = s.drained_buffer.len();
        let _ = writeln!(
            std::io::stderr(),
            "b865 server small records: {len} bytes buffered"
        );
        assert!(ready);
        // 64 KiB の暗号文に入るレコードの数（1 つ 23 バイトで平文 1 バイト）
        assert!((1..=FILL_MAX / 23).contains(&len), "{len} bytes buffered");
    }

    /// B-865: 読みの回数の上限。小さいレコードは大きさの判定に届かなくても、1 回の呼び出しで 64 KiB の暗号文まで
    #[test]
    fn b865_client_fill_plaintext_caps_reads_of_small_records() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = SimpleTlsClientStream::for_test(ours, client);
        let _sock = util::write_small_records(server, sock);
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let len = s.drained_buffer.len();
        let _ = writeln!(
            std::io::stderr(),
            "b865 client small records: {len} bytes buffered"
        );
        assert!(ready);
        // 64 KiB の暗号文に入るレコードの数（1 つ 23 バイトで平文 1 バイト）
        assert!((1..=FILL_MAX / 23).contains(&len), "{len} bytes buffered");
    }

    /// B-865: 平文の出ないレコード（NewSessionTicket）の列でも、決まった回数の読みで戻る。チケットは 1 つの束で、
    /// 64 KiB を超える束は rustls が断るので、量でなく読みの回数で確かめる: 境目を保つソケットの組で 8 つに分けて
    /// 送り、1 回の読みで 1 つを取り出させる
    #[test]
    fn b865_client_fill_plaintext_returns_without_plaintext() {
        let (client, _server, wire) = util::handshake(8);
        let (ours, peer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let fd = ours.into_raw_fd();
        // SAFETY: 所有権を移す
        let stream = unsafe { crate::runtime::tcp::TcpStream::from_raw_fd(fd) };
        let mut s = SimpleTlsClientStream::for_test(stream, client);
        let chunks: Vec<&[u8]> = wire.chunks(wire.len().div_ceil(8)).collect();
        assert_eq!(chunks.len(), 8);
        for chunk in chunks {
            peer.send(chunk).unwrap();
        }
        let ready = s.fill_plaintext_nonblocking().unwrap();
        let mut byte = 0u8;
        // SAFETY: fd は `s` が持つ開いたソケット。1 バイトの有効なバッファへ、取り出さずに待たずに読む
        let unread = unsafe {
            libc::recv(
                fd,
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        let _ = writeln!(
            std::io::stderr(),
            "b865 tickets: ready {ready}, unread {unread}"
        );
        assert!(!ready);
        assert_eq!(unread, 1, "the whole stream was read in one call");
    }
}
