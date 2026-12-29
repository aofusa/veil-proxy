//! # rustls + 独自ランタイム + kTLS 統合モジュール
//!
//! このモジュールは、rustls を veil の独自ランタイム（`src/runtime/`）と統合し、
//! 自前実装の kTLS（Kernel TLS）サポートを提供します。
//!
//! ## 主要コンポーネント
//!
//! - `RustlsConfig`: TLS 設定を管理
//! - `KtlsTlsStream`: ランタイムの AsyncReadRent/AsyncWriteRent を実装した TLS ストリーム
//! - [`RustlsAcceptor`]: サーバー側の TLS アクセプター
//! - [`RustlsConnector`]: クライアント側の TLS コネクター
//!
//! ## kTLS サポート
//!
//! TLS ハンドシェイク完了後、自前実装の ktls モジュールを使用して kTLS を有効化し、
//! データ転送フェーズの暗号化/復号化をカーネルにオフロードします。。
//!
//! ### メリット
//!
//! - CPU 使用率の削減（20-40%）
//! - sendfile(2) によるゼロコピー送信
//! - コンテキストスイッチの削減
//!
//! ### 要件
//!
//! - Linux 5.15+（推奨）
//! - `modprobe tls` でカーネルモジュールをロード
//! - AES-GCM 暗号スイート

use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::Arc;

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

/// kTLS が有効化された後の TLS ストリーム状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// rustls によるユーザーランド TLS（ハンドシェイク中またはフォールバック）
    Rustls,
    /// kTLS によるカーネルオフロード（送信のみ）
    KtlsTxOnly,
    /// kTLS によるカーネルオフロード（送受信両方）
    KtlsFull,
    /// 平文 HTTP/1.1（TLSなし）
    Plain,
}

// ====================
// サーバー側 TLS ストリーム
// ====================

/// rustls + kTLS TLS ストリーム（サーバー側）
pub struct KtlsServerStream {
    /// 基盤となる TCP ストリーム
    inner: TcpStream,
    /// rustls サーバーコネクション（kTLS 有効化前は Some、有効化後は None）。
    /// `ServerConnection` は 1KB 超あるため Box で持つ。ストリームは HTTP/1.1 の各ハンドラへ
    /// 値でムーブされ、各 async 関数のフューチャにも埋め込まれるため、インラインだと
    /// 1 リクエストあたり何度も 1.2KB の memcpy になる（FreeBSD のプロファイルで memcpy が
    /// 最大のホットスポットだった）。Box 化は接続あたり 1 回の確保で済む。
    conn: Option<Box<ServerConnection>>,
    /// 現在の TLS モード
    mode: TlsMode,
    /// ALPN でネゴシエートされたプロトコル（kTLS 有効化後も保持）
    alpn_protocol: Option<Vec<u8>>,
    /// kTLS 有効化前に rustls が復号したデータ（ドレインバッファ）
    drained_buffer: Vec<u8>,
    /// kTLS で送信しているとき、close_notify を送った（B-401。rustls で送るときは rustls が覚えている）
    sent_close_notify: bool,
    /// 応答の本文が途中で切れた: 閉じるときに close_notify を送らない（F-284。[`Self::skip_close_notify`]）
    truncated: std::cell::Cell<bool>,
    /// HTTP/1.1 のパイプラインで溜めた応答（F-322。[`Self::write_or_hold`]）
    held: crate::response_hold::ResponseHold,
    /// 要求の本文の残りを読まずに応えた: 閉じる前に、送られてくる本文を読み捨てる（B-600・B-599。
    /// [`Self::defer_body_drain`]）
    drain_body_before_close: bool,
}

impl crate::runtime::io::BufferedReadState for KtlsServerStream {
    /// kTLS 受信オフロード済み（`KtlsFull`）ではカーネルが復号するため内部退避を持たず
    /// `false`。それ以外（rustls / kTLS 送信のみ）は復号済みドレインバッファの残量を返す。
    /// F-116: HTTP/2 多重化メインループの可読待機前チェックに使う。
    #[inline]
    fn has_buffered_read_data(&self) -> bool {
        !self.is_ktls_recv_enabled() && !self.drained_buffer.is_empty()
    }
}

impl KtlsServerStream {
    /// 試験用: ハンドシェイクの済んだ rustls のセッションと接続（非ブロッキングのソケット）から、ユーザー空間の TLS で
    /// 読み書きするストリームを作る（使う試験は socketpair を使うので unix だけ）
    #[cfg(all(test, unix))]
    pub(crate) fn for_test(inner: TcpStream, conn: ServerConnection) -> Self {
        KtlsServerStream {
            inner,
            conn: Some(Box::new(conn)),
            mode: TlsMode::Rustls,
            alpn_protocol: None,
            drained_buffer: Vec::new(),
            sent_close_notify: false,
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

    /// 今の要求の後ろに次の要求が届いているか（HTTP/1.1 のパイプライン。F-322）。届いていれば
    /// [`Self::write_or_hold`] は応答を送らずに溜める。要求の処理が要求ごとに設定する
    #[inline]
    pub fn set_hold_next(&mut self, next_ready: bool) {
        self.held.set_next_ready(next_ready);
    }

    // B-600・B-599: 要求の本文の残りを読まずに応えた経路（キャッシュの当たり・上流から応答を得られなかった 502・504・
    // 本文の読み捨ての失敗）が印を付け、HTTP/1.1 の要求の処理のループが閉じる箇所で（記録の後に）読み捨てる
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
        let (res, data) = if self.mode == TlsMode::Rustls {
            let res = match self.conn.as_mut() {
                Some(conn) => match push_plaintext_server(&self.inner, conn, &data).await {
                    Ok(()) => crate::tls_writev::flush_tls_writev(&self.inner, conn).await,
                    Err(e) => Err(e),
                },
                None => Err(io::Error::other("No TLS connection")),
            };
            (res, data)
        } else {
            // 平文・kTLS（カーネルが暗号化する）
            let (res, data) =
                crate::runtime::io::AsyncWriteRentExt::write_all(&mut self.inner, data).await;
            (res.map(|_| ()), data)
        };
        crate::response_hold::recycle(data);
        res
    }

    /// 溜めた応答を待たずに送る（`Drop`。溜めたまま閉じる経路の保険）
    fn flush_held_now(&mut self) {
        let data = self.held.take();
        let fd = self.inner.as_raw_fd();
        match (self.mode, self.conn.as_mut()) {
            (TlsMode::Rustls, Some(conn)) => {
                if std::io::Write::write_all(&mut conn.writer(), &data).is_ok() {
                    let _ = crate::tls_writev::write_tls_now(fd, conn);
                }
            }
            (TlsMode::Rustls, None) => {}
            _ => crate::tls_writev::write_now(fd, &data),
        }
        crate::response_hold::recycle(data);
    }

    /// rustls が復号済みで抱えている平文をドレインバッファへ移し、未読があるか相手が close_notify を送っていれば
    /// `true`（どちらも `read` が待たずに返る。メッシュの L4 転送。
    /// ハンドシェイクと同じ便で届いたアプリデータはソケットの可読では通知されない）。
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

    /// 基盤となる TCP ストリームへの参照を取得
    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }

    /// 基盤となる TCP ストリームへの可変参照を取得
    pub fn get_mut(&mut self) -> &mut TcpStream {
        &mut self.inner
    }

    /// 現在の TLS モードを取得
    pub fn mode(&self) -> TlsMode {
        self.mode
    }

    /// kTLS が有効かどうか（送信または送受信）
    pub fn is_ktls_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsTxOnly | TlsMode::KtlsFull)
    }

    /// kTLS 送信が有効かどうか
    pub fn is_ktls_send_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsTxOnly | TlsMode::KtlsFull)
    }

    /// kTLS 受信が有効かどうか
    pub fn is_ktls_recv_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsFull)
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

    /// ファイルディスクリプタを取得
    pub fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    /// rustls コネクションへの参照を取得（kTLS 有効化後は None）
    pub fn rustls_conn(&self) -> Option<&ServerConnection> {
        self.conn.as_deref()
    }

    /// ALPN でネゴシエートされたプロトコルを取得
    ///
    /// TLS ハンドシェイク完了後に呼び出すことで、
    /// クライアントと合意したプロトコルを取得できます。
    /// kTLS 有効化後もキャッシュされた値を返します。
    ///
    /// # Returns
    ///
    /// - `Some(b"h2")`: HTTP/2 がネゴシエートされた
    /// - `Some(b"http/1.1")`: HTTP/1.1 がネゴシエートされた
    /// - `None`: ALPN 未設定または未ネゴシエート
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.alpn_protocol.as_deref()
    }

    /// HTTP/2 がネゴシエートされたかどうか
    #[inline]
    pub fn is_http2(&self) -> bool {
        self.alpn_protocol() == Some(b"h2")
    }

    /// 2 つの不連続バッファ（ヘッダ + ボディ）を全量書き込む（F-59、F-150 改修 2）
    ///
    /// 平文（`TlsMode::Plain`）接続では 1 回の `IORING_OP_SENDMSG`（scatter-gather）で
    /// 送出し、syscall/SQE を半減する（ゼロコピー・連結コピーなし）。
    /// kTLS はカーネルバージョン/NIC ドライバ依存の挙動差異（断片化・EAGAIN 多発）が
    /// あるため従来の 2 回書き込みへフォールバックする（この分岐は無変更）。
    /// rustls フォールバック経路（`TlsMode::Rustls`）は両方の平文を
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
        if self.mode != TlsMode::Rustls {
            // kTLS 有効時（送受信いずれか）は変更しない
            use crate::runtime::io::AsyncWriteRentExt;
            let (res, a) = self.write_all(a).await;
            if let Err(e) = res {
                return (Err(e), a, b);
            }
            if b.bytes_init() > 0 {
                let (res, b) = self.write_all(b).await;
                if let Err(e) = res {
                    return (Err(e), a, b);
                }
                return (Ok(()), a, b);
            }
            return (Ok(()), a, b);
        }

        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => return (Err(io::Error::other("No TLS connection")), a, b),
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
    /// 平文の列として送る。kTLS の送信は、[`Self::write_all_vectored`] と同じく区切りを順に書く。`batch` は返す
    #[cfg(feature = "http2")]
    pub(crate) async fn write_all_batch(
        &mut self,
        mut batch: WriteBatch,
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
        if self.mode != TlsMode::Rustls {
            use crate::runtime::io::AsyncWriteRentExt;
            if !batch.head.is_empty() {
                let (res, head) = self.write_all(std::mem::take(&mut batch.head)).await;
                batch.head = head;
                if let Err(e) = res {
                    return (Err(e), batch);
                }
            }
            for i in 0..batch.body.len() {
                let (res, chunk) = self.write_all(std::mem::take(&mut batch.body[i])).await;
                batch.body[i] = chunk;
                if let Err(e) = res {
                    return (Err(e), batch);
                }
            }
            if !batch.tail.is_empty() {
                let (res, _) = self.write_all(bytes::Bytes::from_static(batch.tail)).await;
                if let Err(e) = res {
                    return (Err(e), batch);
                }
            }
            return (Ok(()), batch);
        }

        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => return (Err(io::Error::other("No TLS connection")), batch),
        };
        let res = crate::tls_writev::push_plaintext_batch(&self.inner, conn, &batch).await;
        (res, batch)
    }
}

impl AsRawFd for KtlsServerStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

// ====================
// クライアント側 TLS ストリーム
// ====================

/// rustls + kTLS TLS ストリーム（クライアント側）
pub struct KtlsClientStream {
    /// 基盤となる TCP ストリーム
    inner: TcpStream,
    /// rustls クライアントコネクション（kTLS 有効化前は Some、有効化後は None）
    conn: Option<ClientConnection>,
    /// 現在の TLS モード
    mode: TlsMode,
    /// kTLS 有効化前に rustls が復号したデータ（ドレインバッファ）
    drained_buffer: Vec<u8>,
    /// ALPN で `h2` が選ばれたか（F-175。kTLS 移行で rustls セッションを手放す前に記録する）。
    negotiated_h2: bool,
    /// 相手の close_notify を受けた（F-282: EOF で区切る応答の切り詰めを見分ける）
    close_notify: bool,
    /// kTLS で送信しているとき、close_notify を送った（B-401。rustls で送るときは rustls が覚えている）
    sent_close_notify: bool,
}

impl crate::runtime::io::BufferedReadState for KtlsClientStream {
    /// 復号済みで未消費の平文（ドレインバッファ）を保持していれば `true`（F-175: 上流 HTTP/2
    /// アクターの可読待機前チェック）。`read()` は rustls の平文を毎回ドレインバッファへ排出する。
    #[inline]
    fn has_buffered_read_data(&self) -> bool {
        !self.drained_buffer.is_empty()
    }
}

impl KtlsClientStream {
    /// [`KtlsServerStream::take_pending_plaintext`] のクライアント側。
    pub fn take_pending_plaintext(&mut self) -> bool {
        if let Some(conn) = self.conn.as_mut() {
            drain_rustls_into(
                &mut self.drained_buffer,
                &mut self.close_notify,
                conn.reader(),
            );
            // B-691: close_notify はソケットの可読では通知されない（平文と一緒に読み終えている）
            if self.close_notify {
                return true;
            }
        }
        !self.drained_buffer.is_empty()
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
    /// 平文を残さずに相手が閉じたら誤り。`None` は、カーネルが平文を返す接続（kTLS の受信。ソケットを直に覗く）
    pub(crate) fn unread_plaintext(&mut self) -> io::Result<Option<&mut Vec<u8>>> {
        if self.conn.is_none() && self.drained_buffer.is_empty() {
            return Ok(None);
        }
        if self.fill_plaintext_nonblocking()? && self.drained_buffer.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Some(&mut self.drained_buffer))
    }

    /// ALPN で HTTP/2（`h2`）が選ばれたか（F-175）。
    #[inline]
    pub fn negotiated_h2(&self) -> bool {
        self.negotiated_h2
    }

    /// B-661: プールのアイドルの接続に未読のバイトが届いていたとき、まだ次の要求に使えるか。ユーザー空間の rustls は
    /// 届いたレコードを読んで調べる（[`crate::pool::tls_unread_only_handshake`]。握手のレコードだけがレコードの境目まで
    /// 届いていれば使える）。
    /// kTLS で受信している接続（rustls のセッションが無い）は偽: カーネルは平文だけを返し、制御のレコード
    /// （NewSessionTicket・close_notify）は `MSG_PEEK` が `EIO`（閉じた接続）で返すので、見えている未読のバイトは
    /// 上流が書いた古い応答。`MSG_PEEK` が未読のデータを見つけたときだけ呼ぶ
    pub(crate) fn pooled_unread_reusable(&mut self) -> bool {
        match (self.mode, self.conn.as_mut()) {
            (TlsMode::Rustls, Some(conn)) => {
                crate::pool::tls_unread_only_handshake(self.inner.as_raw_fd(), conn)
            }
            _ => false,
        }
    }

    /// 試験用: ハンドシェイクの済んだ rustls のセッションと接続（非ブロッキングのソケット）から、ユーザー空間の TLS で
    /// 読み書きするストリームを作る
    #[cfg(test)]
    pub(crate) fn for_test(inner: TcpStream, conn: ClientConnection) -> Self {
        let negotiated_h2 = conn.alpn_protocol() == Some(b"h2");
        KtlsClientStream {
            inner,
            conn: Some(conn),
            mode: TlsMode::Rustls,
            drained_buffer: Vec::new(),
            negotiated_h2,
            close_notify: false,
            sent_close_notify: false,
        }
    }

    /// 試験用: kTLS で受信している（rustls のセッションの無い）ストリームを作る。読み取りはソケットの平文をそのまま
    /// 返す（カーネルの復号の代わり）
    #[cfg(test)]
    pub(crate) fn ktls_for_test(inner: TcpStream) -> Self {
        KtlsClientStream {
            inner,
            conn: None,
            mode: TlsMode::KtlsFull,
            drained_buffer: Vec::new(),
            negotiated_h2: false,
            close_notify: false,
            sent_close_notify: false,
        }
    }

    /// 基盤となる TCP ストリームへの参照を取得
    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }

    /// 基盤となる TCP ストリームへの可変参照を取得
    pub fn get_mut(&mut self) -> &mut TcpStream {
        &mut self.inner
    }

    /// 現在の TLS モードを取得
    pub fn mode(&self) -> TlsMode {
        self.mode
    }

    /// kTLS が有効かどうか
    pub fn is_ktls_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsTxOnly | TlsMode::KtlsFull)
    }

    /// kTLS 送信が有効かどうか
    pub fn is_ktls_send_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsTxOnly | TlsMode::KtlsFull)
    }

    /// kTLS 受信が有効かどうか
    pub fn is_ktls_recv_enabled(&self) -> bool {
        matches!(self.mode, TlsMode::KtlsFull)
    }

    /// ファイルディスクリプタを取得
    pub fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    /// F-44: ストリームを構成要素に分解する。
    ///
    /// HTTP/3 ストリーミング経路がアップロード/レスポンス受信を同一タスク内で並行駆動する
    /// ための全二重ラッパー（`http3_stream::TlsBackend`）の構築に使う。戻り値は
    /// `(TCP ストリーム, rustls セッション（kTLS 移行済みなら None）, TLS モード,
    /// 復号済みドレインバッファ)`。
    ///
    /// close_notify（B-401）は受け取った側（`TlsBackend`）が閉じるときに送るので、ここでは `Drop` を通さない。
    pub fn into_parts(self) -> (TcpStream, Option<ClientConnection>, TlsMode, Vec<u8>) {
        let mut this = std::mem::ManuallyDrop::new(self);
        let conn = this.conn.take();
        let drained = std::mem::take(&mut this.drained_buffer);
        // SAFETY: `this` は ManuallyDrop で、以後 drop も参照もしない。`inner` はここで 1 度だけ読み出して所有権を移す
        // （二重に閉じない）。所有権を持つ他のフィールド（conn・drained_buffer）は上で取り出し済みで、残りは Copy なので
        // 何もリークしない
        let inner = unsafe { std::ptr::read(&this.inner) };
        (inner, conn, this.mode, drained)
    }
}

impl AsRawFd for KtlsClientStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

// ====================
// ハンドシェイク実装
// ====================

/// libc::read のラッパー（ノンブロッキング対応）
#[inline]
fn raw_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    let result = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

/// rustls が復号済みの平文を `drained` バッファの**未初期化スペア容量へ直接読み込む**。
///
/// 中間バッファ（`plain` 等）を介さずゼロコピーで取り出し、リードごとのヒープ確保も避ける
/// （`drained` の容量は接続構造体に保持され再利用される）。`received_plaintext`（rustls
/// 既定 16KB 上限）を空に保ち、後続の生 TLS 投入での上限超過を防ぐために使う。
/// SafeReadBuffer / quiche recv_body と同じ uninit 直書き方針。
///
/// 相手の close_notify を受けていて、平文を全部取り出したら `close_notify` を立てる（B-691。下ろさない）。
#[inline]
fn drain_rustls_into<R: std::io::Read>(drained: &mut Vec<u8>, close_notify: &mut bool, mut rd: R) {
    loop {
        drained.reserve(16384);
        let start = drained.len();
        let spare = drained.spare_capacity_mut();
        // SAFETY: read は書き込み専用。戻り値 m バイトのみ初期化済みとして set_len で確定し、
        // 未初期化のままの領域は長さに含めない。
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

/// rustls の送信平文バッファへ `slice` を積む（F-150 改修 2）。
///
/// バッファ上限（既定 64KB）に当たって部分受理された場合は、その時点で
/// `flush_tls_writev` して残りを積む（`write_all` 相当のループ）。
/// `write_all_vectored` がヘッダ・ボディの両方を積んでから最後に 1 回だけ
/// フラッシュするための下請け（rustls フォールバック経路専用、kTLS 経路では未使用）。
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

/// rustls コネクションを使用して非同期ハンドシェイクを実行（サーバー側）
///
/// 重要: ハンドシェイク完了後、kTLS のシークレット抽出に備えて
/// バッファリングされた全ての TLS レコードを送信する必要があります。
/// TLS 1.3 ではハンドシェイク完了後もセッションチケット等が送信されます。
async fn do_server_handshake(
    stream: &TcpStream,
    conn: &mut ServerConnection,
    initial_data: &mut Option<Vec<u8>>,
    align_records: bool,
) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut read_buf = vec![0u8; 16384];
    let mut records = RecordTracker::default();

    while conn.is_handshaking() {
        // 先行読み取りデータがあれば先に処理
        if let Some(data) = initial_data.take() {
            if !data.is_empty() {
                crate::tls_writev::read_tls_all(&mut *conn, &data)?;
                records.feed(&data);
                // データの処理後にハンドシェイクが終わる可能性があるため、ループの先頭に戻る
                continue;
            }
        }

        // 書き込みが必要な場合
        crate::tls_writev::flush_tls_writev(stream, conn).await?;

        // 読み込みが必要な場合
        if conn.wants_read() {
            read_handshake_bytes(
                stream,
                fd,
                &mut *conn,
                &mut read_buf,
                usize::MAX,
                &mut records,
            )
            .await?;
        }
    }
    if align_records {
        finish_partial_record(stream, fd, &mut *conn, &mut read_buf, &mut records).await?;
    }

    // ハンドシェイク完了後、バッファリングされた TLS レコードを全て送信
    // TLS 1.3 ではセッションチケット (NewSessionTicket) がハンドシェイク後に送信される
    // これを送信しないと dangerous_extract_secrets() が失敗する
    crate::tls_writev::flush_tls_writev(stream, conn).await?;

    Ok(())
}

/// rustls へ渡したバイト列の TLS レコードの境界を追う（B-258）。
///
/// ハンドシェイクの最後の読み取りに次のレコードの先頭だけが入っていると、その部分は rustls のデフレーマに残ったまま
/// kTLS へ移り（rustls の秘密の抽出は受信側の未処理バイトを検査しない）、カーネルはレコードの途中から読んで復号に
/// 失敗する。境界まで読み足してから移るために、渡したバイトがどのレコードのどこまでかを数える。
#[derive(Default)]
struct RecordTracker {
    header: [u8; 5],
    header_len: usize,
    body_left: usize,
}

impl RecordTracker {
    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.body_left > 0 {
                let n = self.body_left.min(data.len());
                self.body_left -= n;
                data = &data[n..];
                continue;
            }
            let n = (5 - self.header_len).min(data.len());
            self.header[self.header_len..self.header_len + n].copy_from_slice(&data[..n]);
            self.header_len += n;
            data = &data[n..];
            if self.header_len == 5 {
                self.body_left = u16::from_be_bytes([self.header[3], self.header[4]]) as usize;
                self.header_len = 0;
            }
        }
    }

    /// 今のレコード（ヘッダの途中ならヘッダ）を終えるのに要るバイト数。境界にいれば 0。
    fn remaining(&self) -> usize {
        if self.header_len > 0 {
            5 - self.header_len
        } else {
            self.body_left
        }
    }
}

/// ハンドシェイク中に 1 回読み（最大 `limit` バイト）、rustls へ渡す。
async fn read_handshake_bytes<D>(
    stream: &TcpStream,
    fd: RawFd,
    conn: &mut rustls::ConnectionCommon<D>,
    read_buf: &mut [u8],
    limit: usize,
    records: &mut RecordTracker,
) -> io::Result<()> {
    let want = read_buf.len().min(limit);
    loop {
        match raw_read(fd, &mut read_buf[..want]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during handshake",
                ))
            }
            Ok(n) => {
                crate::tls_writev::read_tls_all(conn, &read_buf[..n])?;
                records.feed(&read_buf[..n]);
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                stream.readable().await?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// kTLS へ移る前に、rustls へ渡した最後のレコードを読み切る（次のレコードへは読み進めない。B-258）。
/// 相手は既にそのレコードを送り始めているので、残りはすぐ届く。
async fn finish_partial_record<D>(
    stream: &TcpStream,
    fd: RawFd,
    conn: &mut rustls::ConnectionCommon<D>,
    read_buf: &mut [u8],
    records: &mut RecordTracker,
) -> io::Result<()> {
    while records.remaining() > 0 {
        let limit = records.remaining();
        read_handshake_bytes(stream, fd, conn, read_buf, limit, records).await?;
    }
    Ok(())
}

/// rustls コネクションを使用して非同期ハンドシェイクを実行（クライアント側）
///
/// 重要: ハンドシェイク完了後、kTLS のシークレット抽出に備えて
/// バッファリングされた全ての TLS レコードを送信する必要があります。
async fn do_client_handshake(
    stream: &TcpStream,
    conn: &mut ClientConnection,
    align_records: bool,
) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut read_buf = vec![0u8; 16384];
    let mut records = RecordTracker::default();

    while conn.is_handshaking() {
        // 書き込みが必要な場合
        crate::tls_writev::flush_tls_writev(stream, conn).await?;

        // 読み込みが必要な場合
        if conn.wants_read() {
            read_handshake_bytes(
                stream,
                fd,
                &mut *conn,
                &mut read_buf,
                usize::MAX,
                &mut records,
            )
            .await?;
        }
    }
    if align_records {
        finish_partial_record(stream, fd, &mut *conn, &mut read_buf, &mut records).await?;
    }

    // ハンドシェイク完了後、バッファリングされた TLS レコードを全て送信
    // これを送信しないと dangerous_extract_secrets() が失敗する
    crate::tls_writev::flush_tls_writev(stream, conn).await?;

    Ok(())
}

// ====================
// kTLS 有効化（低レベル実装）
// ====================

/// kTLS 有効化の結果
#[cfg(feature = "ktls")]
pub enum KtlsEnableResult<C> {
    /// kTLS 有効化成功 + ドレイン済みバッファ
    Enabled(TlsMode, Vec<u8>),
    /// kTLS 有効化失敗、rustls へフォールバック（conn を返す）
    Fallback(C, String),
    /// 致命的エラー（復旧不可）
    Fatal(io::Error),
}

/// kTLS を有効化する（サーバー側）
///
/// ULP設定を先に試み、失敗時はconnを返してrustlsへフォールバック可能にする
/// バッファに残存データがある場合はドレインして返却する
#[cfg(feature = "ktls")]
fn try_enable_ktls_server(
    stream: &TcpStream,
    mut conn: ServerConnection,
    tcp_cork_enabled: bool,
) -> KtlsEnableResult<ServerConnection> {
    use crate::ktls::drain_rustls_plaintext;

    let fd = stream.as_raw_fd();

    // Step 1: ULP設定を試みる（connを消費しない）
    // これが失敗した場合はフォールバック可能
    if let Err(e) = setup_ulp(fd) {
        let msg = format!("ULP setup failed: {}", e);
        ftlog::warn!("kTLS: {}, falling back to rustls", msg);
        return KtlsEnableResult::Fallback(conn, msg);
    }

    // Step 2: 暗号スイートを取得
    let cipher_suite = match conn.negotiated_cipher_suite() {
        Some(cs) => cs,
        None => {
            let msg = "No negotiated cipher suite".to_string();
            ftlog::warn!("kTLS: {}, falling back to rustls", msg);
            return KtlsEnableResult::Fallback(conn, msg);
        }
    };

    // Step 3: rustls バッファから残存データをドレイン
    // kTLS 有効化後はカーネルが直接読み取るため、
    // rustls 内のデータは失われる
    let drained = match drain_rustls_plaintext(&mut conn.reader()) {
        Ok(data) => {
            if !data.is_empty() {
                ftlog::debug!("kTLS: Drained {} bytes from rustls buffer", data.len());
            }
            data
        }
        Err(e) => {
            let msg = format!("Buffer drain failed: {}", e);
            ftlog::warn!("kTLS: {}, falling back to rustls", msg);
            return KtlsEnableResult::Fallback(conn, msg);
        }
    };

    // Step 4: rustls::Connection に変換してシークレット抽出とkTLS設定
    // この時点で conn は消費される
    let rustls_conn = rustls::Connection::Server(conn);
    match setup_ktls_after_ulp(fd, rustls_conn, cipher_suite, tcp_cork_enabled) {
        Ok(()) => KtlsEnableResult::Enabled(TlsMode::KtlsFull, drained),
        Err(e) => {
            // シークレット抽出後の失敗は致命的（connは既に消費済み）
            KtlsEnableResult::Fatal(e)
        }
    }
}

/// kTLS を有効化する（クライアント側）
///
/// ULP設定を先に試み、失敗時はconnを返してrustlsへフォールバック可能にする
#[cfg(feature = "ktls")]
fn try_enable_ktls_client(
    stream: &TcpStream,
    mut conn: ClientConnection,
    tcp_cork_enabled: bool,
) -> KtlsEnableResult<ClientConnection> {
    use crate::ktls::drain_rustls_plaintext;

    let fd = stream.as_raw_fd();

    // Step 1: ULP設定を試みる（connを消費しない）
    if let Err(e) = setup_ulp(fd) {
        let msg = format!("ULP setup failed: {}", e);
        ftlog::warn!("kTLS: {}, falling back to rustls", msg);
        return KtlsEnableResult::Fallback(conn, msg);
    }

    // Step 2: 暗号スイートを取得
    let cipher_suite = match conn.negotiated_cipher_suite() {
        Some(cs) => cs,
        None => {
            let msg = "No negotiated cipher suite".to_string();
            ftlog::warn!("kTLS: {}, falling back to rustls", msg);
            return KtlsEnableResult::Fallback(conn, msg);
        }
    };

    // Step 3: rustls バッファから残存データをドレイン
    let drained = match drain_rustls_plaintext(&mut conn.reader()) {
        Ok(data) => {
            if !data.is_empty() {
                ftlog::debug!("kTLS: Drained {} bytes from rustls buffer", data.len());
            }
            data
        }
        Err(e) => {
            let msg = format!("Buffer drain failed: {}", e);
            ftlog::warn!("kTLS: {}, falling back to rustls", msg);
            return KtlsEnableResult::Fallback(conn, msg);
        }
    };

    // Step 4: rustls::Connection に変換してシークレット抽出とkTLS設定
    let rustls_conn = rustls::Connection::Client(conn);
    match setup_ktls_after_ulp(fd, rustls_conn, cipher_suite, tcp_cork_enabled) {
        Ok(()) => KtlsEnableResult::Enabled(TlsMode::KtlsFull, drained),
        Err(e) => KtlsEnableResult::Fatal(e),
    }
}

/// ULP設定後のkTLS設定（シークレット抽出とTX/RX設定） (Linux)
///
/// 自前実装の ktls モジュールを使用して以下を行います：
/// 1. TCP_CORK を有効化（パケット結合最適化）
/// 2. rustls からシークレットを抽出
/// 3. TX/RX 用の CryptoInfo を構築
/// 4. setsockopt でカーネルに設定
/// 5. 鍵情報をセキュアにゼロ化
/// 6. TCP_CORK を無効化
#[cfg(all(feature = "ktls", target_os = "linux"))]
fn setup_ktls_after_ulp(
    fd: RawFd,
    conn: rustls::Connection,
    _cipher_suite: rustls::SupportedCipherSuite,
    tcp_cork_enabled: bool,
) -> io::Result<()> {
    use crate::ktls::{extract_tx_rx, set_tcp_cork, setup_tls_info, TLS_RX, TLS_TX};

    // TCP_CORK を有効化（パケット結合最適化）
    if tcp_cork_enabled {
        if let Err(e) = set_tcp_cork(fd, true) {
            ftlog::debug!("TCP_CORK enable failed (non-fatal): {}", e);
        }
    }

    // プロトコルバージョンを取得
    let protocol_version = conn.protocol_version();

    // シークレットを抽出
    let secrets = conn
        .dangerous_extract_secrets()
        .map_err(|e| io::Error::other(format!("Failed to extract secrets: {:?}", e)))?;

    // TX/RX バッチ抽出（共有処理で効率化）
    let (mut tx, mut rx) = extract_tx_rx(secrets, protocol_version)
        .map_err(|e| io::Error::other(format!("Failed to build crypto info: {}", e)))?;

    // TX 設定
    setup_tls_info(fd, TLS_TX, &tx)?;
    tx.secure_clear(); // 鍵をセキュアにゼロ化

    // RX 設定
    setup_tls_info(fd, TLS_RX, &rx)?;
    rx.secure_clear(); // 鍵をセキュアにゼロ化

    // TCP_CORK を無効化（バッファリングされたデータを送信）
    if tcp_cork_enabled {
        if let Err(e) = set_tcp_cork(fd, false) {
            ftlog::debug!("TCP_CORK disable failed (non-fatal): {}", e);
        }
    }

    Ok(())
}

/// ULP設定後のkTLS設定（シークレット抽出とTX/RX設定） (FreeBSD, F-126)
///
/// FreeBSD には ULP という概念が無く（前段の `setup_ulp` は no-op）、
/// `TCP_TXTLS_ENABLE` / `TCP_RXTLS_ENABLE` の setsockopt がフレーミング設定と
/// 鍵設定を同時に行う（`src/ktls_freebsd.rs::enable_tx/enable_rx`）。
/// TCP_CORK は Linux 固有のためここでは使用しない（`tcp_cork_enabled` は
/// FreeBSD では常に no-op、kTLS 有効化で送信境界が変わるため保守的に無効化）。
#[cfg(all(feature = "ktls", target_os = "freebsd"))]
fn setup_ktls_after_ulp(
    fd: RawFd,
    conn: rustls::Connection,
    _cipher_suite: rustls::SupportedCipherSuite,
    tcp_cork_enabled: bool,
) -> io::Result<()> {
    use crate::ktls::extract_tx_rx_material;

    let _ = tcp_cork_enabled; // FreeBSD では TCP_CORK 相当の最適化は行わない（設計方針）

    // プロトコルバージョンを取得
    let protocol_version = conn.protocol_version();

    // シークレットを抽出
    let secrets = conn
        .dangerous_extract_secrets()
        .map_err(|e| io::Error::other(format!("Failed to extract secrets: {:?}", e)))?;

    // TX/RX バッチ抽出（生鍵マテリアル、CryptoInfo は経由しない）
    let (mut tx, mut rx) = extract_tx_rx_material(secrets, protocol_version)
        .map_err(|e| io::Error::other(format!("Failed to build key material: {}", e)))?;

    // TX 設定
    crate::ktls_freebsd::enable_tx(fd, &tx)?;
    tx.secure_clear(); // 鍵をセキュアにゼロ化

    // RX 設定
    crate::ktls_freebsd::enable_rx(fd, &rx)?;
    rx.secure_clear(); // 鍵をセキュアにゼロ化

    Ok(())
}

/// setsockopt で TLS ULP を設定
///
/// 注意: この関数は crate::ktls::setup_ulp() を呼び出すラッパーです。
/// 将来的に完全に ktls モジュールに移行する可能性があります。
#[cfg(feature = "ktls")]
fn setup_ulp(fd: RawFd) -> io::Result<()> {
    crate::ktls::setup_ulp(fd)
}

// ====================
// サーバー accept
// ====================

/// 平文 HTTP/1.1 接続をアクセプト（ハンドシェイクなし）
pub async fn accept_plain(
    stream: TcpStream,
    initial_data: Option<Vec<u8>>,
) -> io::Result<KtlsServerStream> {
    Ok(KtlsServerStream {
        inner: stream,
        conn: None,
        mode: TlsMode::Plain,
        alpn_protocol: None,
        drained_buffer: initial_data.unwrap_or_default(),
        sent_close_notify: false,
        truncated: std::cell::Cell::new(false),
        held: Default::default(),
        drain_body_before_close: false,
    })
}

/// TLS ハンドシェイクを実行しサーバー TLS ストリームを作成
///
/// kTLS の有効化に失敗した場合の動作は `allow_fallback` で制御されます：
/// - true: rustls にフォールバックして接続を継続
/// - false: kTLS 必須モード、有効化失敗時はエラーを返す
///
/// 致命的なエラー（シークレット抽出後の失敗等）は常にエラーを返します。
pub async fn accept(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    enable_ktls: bool,
    allow_fallback: bool,
    tcp_cork_enabled: bool,
    mut initial_data: Option<Vec<u8>>,
) -> io::Result<KtlsServerStream> {
    // io_uring's IORING_OP_ACCEPT does not set SOCK_NONBLOCK unlike accept4(2).
    // We use raw_read/tls_writev (writev) on this fd, so we must ensure O_NONBLOCK is set.
    {
        let fd = stream.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
    }

    let mut conn =
        ServerConnection::new(config).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    // ハンドシェイクを実行
    // kTLS へ移るときは最後のレコードを読み切ってから（B-258）
    do_server_handshake(
        &stream,
        &mut conn,
        &mut initial_data,
        cfg!(feature = "ktls") && enable_ktls,
    )
    .await?;

    // ALPN 情報をキャッシュ（kTLS 有効化後も参照できるように）
    let alpn_protocol = conn.alpn_protocol().map(|p| p.to_vec());

    // kTLS の有効化を試みる
    #[cfg(feature = "ktls")]
    let (mode, conn_option, drained_buffer) = if enable_ktls {
        match try_enable_ktls_server(&stream, conn, tcp_cork_enabled) {
            KtlsEnableResult::Enabled(mode, drained) => {
                // kTLS 有効化成功 + ドレイン済みバッファ
                (mode, None, drained)
            }
            KtlsEnableResult::Fallback(returned_conn, reason) => {
                if allow_fallback {
                    // ULP設定失敗等、復旧可能なエラー - rustls にフォールバック
                    // warnログは try_enable_ktls_server 内で既に出力済み
                    let _ = reason;
                    (TlsMode::Rustls, Some(returned_conn), Vec::new())
                } else {
                    // フォールバック無効 - 接続を拒否
                    ftlog::error!(
                        "kTLS unavailable ({}) and fallback disabled, rejecting connection",
                        reason
                    );
                    return Err(io::Error::other(format!(
                        "kTLS required but unavailable: {}",
                        reason
                    )));
                }
            }
            KtlsEnableResult::Fatal(e) => {
                // シークレット抽出後の失敗等、致命的エラー
                ftlog::error!("kTLS fatal error: {}, connection cannot continue", e);
                return Err(e);
            }
        }
    } else {
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    #[cfg(not(feature = "ktls"))]
    let (mode, conn_option, drained_buffer) = {
        let _ = enable_ktls;
        let _ = allow_fallback;
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    Ok(KtlsServerStream {
        inner: stream,
        conn: conn_option.map(Box::new),
        mode,
        alpn_protocol,
        drained_buffer,
        sent_close_notify: false,
        truncated: std::cell::Cell::new(false),
        held: Default::default(),
        drain_body_before_close: false,
    })
}

/// [`accept`] と同じだが、相手のクライアント証明書（leaf の DER）も返す（メッシュの mTLS。F-217）。
///
/// kTLS を有効にすると rustls の接続を手放すため、ハンドシェイクの直後に控える。既存の [`accept`] の
/// 経路（ストリームの構造体）は変えない（証明書を持たせると全 TLS 接続の構造体が大きくなる）。
pub async fn accept_with_peer_cert(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    enable_ktls: bool,
    allow_fallback: bool,
    tcp_cork_enabled: bool,
    mut initial_data: Option<Vec<u8>>,
) -> io::Result<(KtlsServerStream, Option<Vec<u8>>)> {
    // io_uring's IORING_OP_ACCEPT does not set SOCK_NONBLOCK unlike accept4(2).
    // We use raw_read/tls_writev (writev) on this fd, so we must ensure O_NONBLOCK is set.
    {
        let fd = stream.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
    }

    let mut conn =
        ServerConnection::new(config).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    // ハンドシェイクを実行
    // kTLS へ移るときは最後のレコードを読み切ってから（B-258）
    do_server_handshake(
        &stream,
        &mut conn,
        &mut initial_data,
        cfg!(feature = "ktls") && enable_ktls,
    )
    .await?;

    // ALPN 情報をキャッシュ（kTLS 有効化後も参照できるように）
    let alpn_protocol = conn.alpn_protocol().map(|p| p.to_vec());
    // 相手の証明書（leaf）。kTLS を有効にすると rustls の接続を手放すので先に控える
    let peer_cert = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref().to_vec());

    // kTLS の有効化を試みる
    #[cfg(feature = "ktls")]
    let (mode, conn_option, drained_buffer) = if enable_ktls {
        match try_enable_ktls_server(&stream, conn, tcp_cork_enabled) {
            KtlsEnableResult::Enabled(mode, drained) => {
                // kTLS 有効化成功 + ドレイン済みバッファ
                (mode, None, drained)
            }
            KtlsEnableResult::Fallback(returned_conn, reason) => {
                if allow_fallback {
                    // ULP設定失敗等、復旧可能なエラー - rustls にフォールバック
                    // warnログは try_enable_ktls_server 内で既に出力済み
                    let _ = reason;
                    (TlsMode::Rustls, Some(returned_conn), Vec::new())
                } else {
                    // フォールバック無効 - 接続を拒否
                    ftlog::error!(
                        "kTLS unavailable ({}) and fallback disabled, rejecting connection",
                        reason
                    );
                    return Err(io::Error::other(format!(
                        "kTLS required but unavailable: {}",
                        reason
                    )));
                }
            }
            KtlsEnableResult::Fatal(e) => {
                // シークレット抽出後の失敗等、致命的エラー
                ftlog::error!("kTLS fatal error: {}, connection cannot continue", e);
                return Err(e);
            }
        }
    } else {
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    #[cfg(not(feature = "ktls"))]
    let (mode, conn_option, drained_buffer) = {
        let _ = enable_ktls;
        let _ = allow_fallback;
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    Ok((
        KtlsServerStream {
            inner: stream,
            conn: conn_option.map(Box::new),
            mode,
            alpn_protocol,
            drained_buffer,
            sent_close_notify: false,
            truncated: std::cell::Cell::new(false),
            held: Default::default(),
            drain_body_before_close: false,
        },
        peer_cert,
    ))
}

/// TLS ハンドシェイクを実行しクライアント TLS ストリームを作成
///
/// kTLS の有効化に失敗した場合の動作は `allow_fallback` で制御されます：
/// - true: rustls にフォールバックして接続を継続
/// - false: kTLS 必須モード、有効化失敗時はエラーを返す
///
/// 致命的なエラー（シークレット抽出後の失敗等）は常にエラーを返します。
pub async fn connect(
    stream: TcpStream,
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    enable_ktls: bool,
    allow_fallback: bool,
    tcp_cork_enabled: bool,
) -> io::Result<KtlsClientStream> {
    // io_uring's IORING_OP_CONNECT does not guarantee O_NONBLOCK on the stream.
    // Ensure O_NONBLOCK is set before using raw_read/tls_writev (writev).
    {
        let fd = stream.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
    }

    let mut conn = ClientConnection::new(config, server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    // ハンドシェイクを実行
    // kTLS へ移るときは最後のレコードを読み切ってから（B-258）
    do_client_handshake(&stream, &mut conn, cfg!(feature = "ktls") && enable_ktls).await?;

    // F-175: ALPN の結果は kTLS 移行で rustls セッションを手放す前に記録する。
    let negotiated_h2 = conn.alpn_protocol() == Some(b"h2");

    // kTLS の有効化を試みる
    #[cfg(feature = "ktls")]
    let (mode, conn_option, drained_buffer) = if enable_ktls {
        match try_enable_ktls_client(&stream, conn, tcp_cork_enabled) {
            KtlsEnableResult::Enabled(mode, drained) => {
                // kTLS 有効化成功 + ドレイン済みバッファ
                (mode, None, drained)
            }
            KtlsEnableResult::Fallback(returned_conn, reason) => {
                if allow_fallback {
                    // ULP設定失敗等、復旧可能なエラー - rustls にフォールバック
                    // warnログは try_enable_ktls_client 内で既に出力済み
                    let _ = reason;
                    (TlsMode::Rustls, Some(returned_conn), Vec::new())
                } else {
                    // フォールバック無効 - 接続を拒否
                    ftlog::error!(
                        "kTLS unavailable ({}) and fallback disabled, rejecting connection",
                        reason
                    );
                    return Err(io::Error::other(format!(
                        "kTLS required but unavailable: {}",
                        reason
                    )));
                }
            }
            KtlsEnableResult::Fatal(e) => {
                // シークレット抽出後の失敗等、致命的エラー
                ftlog::error!("kTLS fatal error: {}, connection cannot continue", e);
                return Err(e);
            }
        }
    } else {
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    #[cfg(not(feature = "ktls"))]
    let (mode, conn_option, drained_buffer) = {
        let _ = enable_ktls;
        let _ = allow_fallback;
        (TlsMode::Rustls, Some(conn), Vec::new())
    };

    Ok(KtlsClientStream {
        inner: stream,
        conn: conn_option,
        mode,
        drained_buffer,
        negotiated_h2,
        close_notify: false,
        sent_close_notify: false,
    })
}

// ====================
// AsyncReadRent / AsyncWriteRent 実装（サーバー側）
// ====================

impl crate::runtime::io::AsyncReadRent for KtlsServerStream {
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

impl KtlsServerStream {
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
        // 【Phase 2】まずドレインバッファからデータを返す
        if !self.drained_buffer.is_empty() {
            let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
            unsafe {
                std::ptr::copy_nonoverlapping(self.drained_buffer.as_ptr(), buf.write_ptr(), len);
                buf.set_init(len);
            }
            self.drained_buffer.drain(..len);
            return (Ok(len), buf);
        }

        // kTLS が有効な場合は直接 TCP から読み込み（カーネルが復号化）。平文以外のレコード（TLS 1.3 の
        // NewSessionTicket・close_notify）では EIO になるので、そのときだけ取り出して処理する（B-259）
        if self.mode != TlsMode::Rustls {
            #[cfg(target_os = "linux")]
            loop {
                let (res, b) = self.inner.read(buf).await;
                buf = b;
                match res {
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                        match crate::ktls::consume_control_record(self.inner.as_raw_fd(), e) {
                            Ok(crate::ktls::ControlRecord::Skipped) => continue,
                            Ok(crate::ktls::ControlRecord::CloseNotify) => return (Ok(0), buf),
                            Err(e) => return (Err(e), buf),
                        }
                    }
                    res => return (res, buf),
                }
            }
            #[cfg(not(target_os = "linux"))]
            return self.inner.read(buf).await;
        }

        let fd = self.inner.as_raw_fd();
        loop {
            // rustls が復号済みの平文を drained_buffer へ全量取り出す（uninit スペアへ直書き、
            // 中間バッファ無し）。これにより received_plaintext（rustls 既定 16KB 上限）が
            // 溢れず、大容量バースト（HTTP/2 アップロード等）でも read_tls が
            // "received plaintext buffer full" を返さない（F-32 リクエストストリーミング）。
            // 相手の close_notify を受けたかは、ここで毎周分かる（rustls の `Reader` は受けた後ずっと `Ok(0)` を返す）ので、
            // 型に欄を足さない。参照を取る変数はブロックの中に閉じ、待ちをまたいでフューチャに残さない（B-691）
            let close_notify = {
                let conn = match self.conn.as_mut() {
                    Some(c) => c,
                    None => return (Err(io::Error::other("No TLS connection")), buf),
                };
                let mut seen = false;
                drain_rustls_into(&mut self.drained_buffer, &mut seen, conn.reader());
                seen
            };

            // 取り出した平文をユーザーバッファへ返す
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

            // 平文が無い → 生 TLS を読み足してデコードする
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
                            .ok_or_else(|| io::Error::other("No TLS connection"))?;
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

impl crate::runtime::io::AsyncWriteRent for KtlsServerStream {
    async fn write<T: IoBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        if !self.held.is_empty() {
            // F-322: 溜めた応答を先に送る（溜めない読み書きが続いた。まれなので Box に入れてフューチャを太らせない）
            if let Err(e) = Box::pin(self.flush_held()).await {
                return (Err(e), buf);
            }
        }
        // kTLS が有効な場合は直接 TCP に書き込み（カーネルが暗号化）
        if self.mode != TlsMode::Rustls {
            return self.inner.write(buf).await;
        }

        // rustls 経由で書き込み
        let conn = match &mut self.conn {
            Some(c) => c,
            None => return (Err(io::Error::other("No TLS connection")), buf),
        };

        let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };

        // データを TLS レコードにエンコード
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

        // TLS レコードを送信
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
    /// B-626 の見直し 3: HTTP/1.1 の読み捨ての前に送信側を閉じるようにした）。送った後の `Drop` はもう送らない
    /// （rustls は送った印を持ち、kTLS は `sent_close_notify`）
    async fn shutdown(&mut self) -> io::Result<()> {
        // F-322: 溜めた応答を先に送る
        Box::pin(self.flush_held()).await?;
        if self.mode == TlsMode::Plain || self.truncated.get() {
            return self.inner.shutdown(std::net::Shutdown::Write);
        }
        if let Some(conn) = self.conn.as_mut() {
            crate::tls_writev::send_close_notify(
                &self.inner,
                conn,
                crate::tls_writev::CLOSE_NOTIFY_WAIT,
            )
            .await;
        } else if !self.sent_close_notify {
            self.sent_close_notify = true;
            send_ktls_close_notify(&self.inner).await;
        }
        self.inner.shutdown(std::net::Shutdown::Write)
    }
}

/// L4 の TLS 終端の中継（B-774）
#[cfg(feature = "l4-proxy")]
impl crate::l4::tls_relay::RelayClient for KtlsServerStream {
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

    // `read_plaintext` と同じ（平文以外のレコードでは EIO になる。B-259）
    #[cfg(target_os = "linux")]
    fn kernel_read_error(&mut self, e: io::Error) -> io::Result<bool> {
        if e.raw_os_error() != Some(libc::EIO) {
            return Err(e);
        }
        crate::ktls::consume_control_record(self.inner.as_raw_fd(), e)
            .map(|record| record == crate::ktls::ControlRecord::CloseNotify)
    }

    fn send_kernel_close_notify(&mut self) -> io::Result<()> {
        if self.mode == TlsMode::Plain || self.sent_close_notify {
            return Ok(());
        }
        let sent = crate::ktls::send_close_notify_alert(self.inner.as_raw_fd());
        // 一杯で送れなかったときだけ、もう一度送る
        self.sent_close_notify = !matches!(&sent, Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        sent
    }
}

/// 閉じるときに close_notify を送る（B-401）。HTTP/1.1 の `Connection: close`・キープアライブの満了・graceful shutdown・
/// 誤りの応答の後など、どの経路で閉じても通るように `Drop` で送る。待てないので 1 回だけ試す。
impl Drop for KtlsServerStream {
    fn drop(&mut self) {
        if !self.held.is_empty() {
            self.flush_held_now();
        }
        if self.truncated.get() {
            return;
        }
        let fd = self.inner.as_raw_fd();
        match (self.mode, self.conn.as_mut()) {
            (TlsMode::Plain, _) => {}
            (_, Some(conn)) => crate::tls_writev::send_close_notify_now(fd, conn),
            (TlsMode::KtlsTxOnly | TlsMode::KtlsFull, None) if !self.sent_close_notify => {
                self.sent_close_notify = true;
                let _ = crate::ktls::send_close_notify_alert(fd);
            }
            _ => {}
        }
    }
}

/// kTLS で送信している接続に close_notify を送る。送信バッファが空くのを `CLOSE_NOTIFY_WAIT` まで待つ。
async fn send_ktls_close_notify(inner: &TcpStream) {
    let fd = inner.as_raw_fd();
    let _ = crate::runtime::time::timeout(crate::tls_writev::CLOSE_NOTIFY_WAIT, async {
        loop {
            match crate::ktls::send_close_notify_alert(fd) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if inner.writable().await.is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    })
    .await;
}

// ====================
// AsyncReadRent / AsyncWriteRent 実装（クライアント側）
// ====================

impl crate::runtime::io::AsyncReadRent for KtlsClientStream {
    fn eof_was_clean(&self) -> bool {
        self.close_notify
    }

    /// ユーザー空間の TLS（`TlsMode::Rustls`）の読み取りだけが、受信の列にデータがある間は待たずに返る（B-612）
    #[inline]
    fn reads_may_complete_inline(&self) -> bool {
        self.mode == TlsMode::Rustls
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

impl KtlsClientStream {
    /// 書き込みはカーネルが暗号化する（kTLS の送信）
    #[inline]
    pub(crate) fn kernel_encrypts(&self) -> bool {
        self.mode != TlsMode::Rustls
    }

    /// kTLS の受信で、`read` の外（B-911 の覗き）で close_notify を取り出した。`read` が取り出したときと同じ印を付け、
    /// 相手が TCP を開いたままでも後の読みと可読の待ちがすぐ EOF になるよう、受信の側を閉じる（応答の読みに分岐を足さない）
    #[cfg(target_os = "linux")]
    #[cold]
    pub(crate) fn kernel_close_notify_taken(&mut self) {
        self.close_notify = true;
        let _ = self.inner.shutdown(std::net::Shutdown::Read);
    }

    /// ユーザー空間の TLS の状態（メッシュの L4 の中継。B-869。HTTP/1.1 の上流への要求の本文。B-911）。kTLS（カーネルが
    /// 暗号化・復号する）は `None`
    #[inline]
    pub(crate) fn user_space_tls(&mut self) -> Option<&mut rustls::ClientConnection> {
        match self.mode {
            TlsMode::Rustls => self.conn.as_mut(),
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
    /// `READ_READY`・`READ_TRY`（平文が出なければ `WouldBlock` を返す。B-769）。`READ_TRY` は協調の予算で `Pending` を返さない
    async fn read_plaintext<const MODE: u8, T: IoBufMut>(
        &mut self,
        mut buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        // 【Phase 2】まずドレインバッファからデータを返す
        if !self.drained_buffer.is_empty() {
            let len = std::cmp::min(self.drained_buffer.len(), buf.bytes_total());
            unsafe {
                std::ptr::copy_nonoverlapping(self.drained_buffer.as_ptr(), buf.write_ptr(), len);
                buf.set_init(len);
            }
            self.drained_buffer.drain(..len);
            return (Ok(len), buf);
        }

        // kTLS が有効な場合は直接 TCP から読み込み（カーネルが復号化）。平文以外のレコード（TLS 1.3 の
        // NewSessionTicket・close_notify）では EIO になるので、そのときだけ取り出して処理する（B-259）
        if self.mode != TlsMode::Rustls {
            #[cfg(target_os = "linux")]
            loop {
                let (res, b) = self.inner.read(buf).await;
                buf = b;
                match res {
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                        match crate::ktls::consume_control_record(self.inner.as_raw_fd(), e) {
                            Ok(crate::ktls::ControlRecord::Skipped) => continue,
                            Ok(crate::ktls::ControlRecord::CloseNotify) => {
                                self.close_notify = true;
                                return (Ok(0), buf);
                            }
                            Err(e) => return (Err(e), buf),
                        }
                    }
                    // B-1050: 先に届いた応答が列に残っていれば、もう 1 回の読みで返る。残っていなければ元の誤りを返す。
                    // 読み直しは 1 回だけ（輪の先頭へ戻るのは、制御のレコードを 1 つ取り出したときだけ）
                    Err(e) if crate::ktls::may_hide_unread(&e) => {
                        // 次の待ちをまたぐのは errno の 4 バイトだけにする（このフューチャの型は kTLS でない HTTPS の上流も
                        // 同じ）。元の誤りは errno だけを持つので、同じ errno から作り直せば呼び出し側の見分けは変わらない
                        let errno = e.raw_os_error().unwrap_or(libc::ECONNRESET);
                        drop(e);
                        let (again, b) = self.inner.read(buf).await;
                        buf = b;
                        match again {
                            Ok(n) if n > 0 => return (Ok(n), buf),
                            Err(control) if control.raw_os_error() == Some(libc::EIO) => {
                                match crate::ktls::consume_control_record(
                                    self.inner.as_raw_fd(),
                                    control,
                                ) {
                                    Ok(crate::ktls::ControlRecord::Skipped) => continue,
                                    Ok(crate::ktls::ControlRecord::CloseNotify) => {
                                        self.close_notify = true;
                                        return (Ok(0), buf);
                                    }
                                    Err(e) => return (Err(e), buf),
                                }
                            }
                            _ => return (Err(io::Error::from_raw_os_error(errno)), buf),
                        }
                    }
                    res => return (res, buf),
                }
            }
            #[cfg(not(target_os = "linux"))]
            return self.inner.read(buf).await;
        }

        let fd = self.inner.as_raw_fd();
        loop {
            // rustls が復号済みの平文を drained_buffer の uninit スペアへ直書きで取り出す
            // （received_plaintext 既定 16KB 上限の溢れ防止。サーバ側 read と同方針）。
            {
                let conn = match self.conn.as_mut() {
                    Some(c) => c,
                    None => return (Err(io::Error::other("No TLS connection")), buf),
                };
                drain_rustls_into(
                    &mut self.drained_buffer,
                    &mut self.close_notify,
                    conn.reader(),
                );
            }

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
                        let conn = self
                            .conn
                            .as_mut()
                            .ok_or_else(|| io::Error::other("No TLS connection"))?;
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

impl crate::runtime::io::AsyncWriteRent for KtlsClientStream {
    async fn write<T: IoBuf>(&mut self, buf: T) -> crate::runtime::io::BufResult<usize, T> {
        if self.mode != TlsMode::Rustls {
            return self.inner.write(buf).await;
        }

        let conn = match &mut self.conn {
            Some(c) => c,
            None => return (Err(io::Error::other("No TLS connection")), buf),
        };

        let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), buf.bytes_init()) };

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

    /// close_notify を送ってから送信側を閉じる（B-401）。
    async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(conn) = self.conn.as_mut() {
            crate::tls_writev::send_close_notify(
                &self.inner,
                conn,
                crate::tls_writev::CLOSE_NOTIFY_WAIT,
            )
            .await;
        } else if self.mode != TlsMode::Rustls && !self.sent_close_notify {
            self.sent_close_notify = true;
            send_ktls_close_notify(&self.inner).await;
        }
        self.inner.shutdown(std::net::Shutdown::Write)
    }
}

/// 上流の HTTP/2 の接続（B-833）
#[cfg(feature = "http2")]
impl crate::http2::upstream_mux::MuxIo for KtlsClientStream {
    type Write = crate::http2::upstream_mux::MuxWrite;

    #[inline]
    fn begin_write(&mut self, buf: Vec<u8>, at: usize) -> Self::Write {
        if self.mode != TlsMode::Rustls {
            return Self::Write::socket(&self.inner, buf, at);
        }
        let fd = self.inner.as_raw_fd();
        Self::Write::Tls(crate::tls_writev::ClientTlsWrite::begin(
            fd,
            self.conn.as_deref_mut(),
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
        write.poll(self.inner.as_raw_fd(), self.conn.as_mut(), cx)
    }

    #[cfg(veil_rt_uring)]
    fn write_yielded(write: &Self::Write) -> bool {
        write.yielded()
    }

    fn try_read(&mut self, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        if self.mode == TlsMode::Rustls || !self.drained_buffer.is_empty() {
            return crate::tls_writev::read_at_once(
                self.read_plaintext::<{ crate::tls_writev::READ_TRY }, _>(buf),
            );
        }
        let fd = self.inner.as_raw_fd();
        let res = crate::http2::upstream_mux::recv_into(fd, &mut buf);
        // 平文以外のレコード（`read_plaintext` と同じ）。読み捨てた後に続きがあれば、次の可読の待ちがすぐ終わる
        #[cfg(target_os = "linux")]
        let res = match res {
            Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                match crate::ktls::consume_control_record(fd, e) {
                    Ok(crate::ktls::ControlRecord::Skipped) => {
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    Ok(crate::ktls::ControlRecord::CloseNotify) => {
                        self.close_notify = true;
                        Ok(0)
                    }
                    Err(e) => Err(e),
                }
            }
            res => res,
        };
        (res, buf)
    }
}

/// 上流の接続を閉じるときも close_notify を送る（B-401。プールから捨てる・上流の `Connection: close` 等）。
/// 待てないので 1 回だけ試す。
impl Drop for KtlsClientStream {
    fn drop(&mut self) {
        let fd = self.inner.as_raw_fd();
        match (self.mode, self.conn.as_mut()) {
            (_, Some(conn)) => crate::tls_writev::send_close_notify_now(fd, conn),
            (TlsMode::KtlsTxOnly | TlsMode::KtlsFull, None) if !self.sent_close_notify => {
                self.sent_close_notify = true;
                let _ = crate::ktls::send_close_notify_alert(fd);
            }
            _ => {}
        }
    }
}

// ====================
// TLS アクセプター / コネクター
// ====================

/// TLS アクセプター（サーバー側）
#[derive(Clone)]
pub struct RustlsAcceptor {
    config: Arc<ServerConfig>,
    /// ハンドシェイクで読むグローバルの TLS 設定のスロット（ALPN のプロファイル。F-260）
    profile: crate::tls_reload::AlpnProfile,
    /// kTLS を有効化するかどうか
    enable_ktls: bool,
    /// kTLS 有効化失敗時に rustls へフォールバックを許可するかどうか
    allow_fallback: bool,
    /// TCP_CORK を使用するかどうか
    tcp_cork_enabled: bool,
}

impl RustlsAcceptor {
    /// 新しいアクセプターを作成
    pub fn new(config: Arc<ServerConfig>) -> Self {
        RustlsAcceptor {
            config,
            profile: crate::tls_reload::AlpnProfile::H2AndH1,
            enable_ktls: false,
            allow_fallback: true,   // デフォルトはフォールバック有効
            tcp_cork_enabled: true, // デフォルトはTCP_CORK有効
        }
    }

    /// kTLS を有効化
    pub fn with_ktls(mut self, enable: bool) -> Self {
        self.enable_ktls = enable;
        self
    }

    /// kTLS 有効化失敗時のフォールバックを設定
    ///
    /// - true: kTLS 失敗時は rustls で継続（デフォルト）
    /// - false: kTLS 必須（失敗時は接続拒否）
    pub fn with_fallback(mut self, allow: bool) -> Self {
        self.allow_fallback = allow;
        self
    }

    /// TCP_CORK を設定
    ///
    /// - true: TCP_CORK有効（デフォルト、パケット結合最適化）
    /// - false: TCP_CORK無効
    pub fn with_tcp_cork(mut self, enable: bool) -> Self {
        self.tcp_cork_enabled = enable;
        self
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

    /// TLS ハンドシェイクを実行
    pub async fn accept(
        &self,
        stream: TcpStream,
        initial_data: Option<Vec<u8>>,
    ) -> io::Result<KtlsServerStream> {
        // F-03: ホットリロードされた証明書があればそれを使う（毎ハンドシェイクでスナップショット取得）
        let config = crate::tls_reload::current_tls_config(self.profile)
            .unwrap_or_else(|| self.config.clone());
        accept(
            stream,
            config,
            self.enable_ktls,
            self.allow_fallback,
            self.tcp_cork_enabled,
            initial_data,
        )
        .await
    }

    /// 平文（TLSなし）接続をアクセプト（H2C対応用）
    pub async fn accept_plain(
        &self,
        stream: TcpStream,
        initial_data: Option<Vec<u8>>,
    ) -> io::Result<KtlsServerStream> {
        accept_plain(stream, initial_data).await
    }
}

/// TLS コネクター（クライアント側）
#[derive(Clone)]
pub struct RustlsConnector {
    config: Arc<ClientConfig>,
    /// kTLS を有効化するかどうか
    enable_ktls: bool,
    /// kTLS 有効化失敗時に rustls へフォールバックを許可するかどうか
    allow_fallback: bool,
    /// TCP_CORK を使用するかどうか
    tcp_cork_enabled: bool,
}

impl RustlsConnector {
    /// 新しいコネクターを作成
    pub fn new(config: Arc<ClientConfig>) -> Self {
        RustlsConnector {
            config,
            enable_ktls: false,
            allow_fallback: true,   // デフォルトはフォールバック有効
            tcp_cork_enabled: true, // デフォルトはTCP_CORK有効
        }
    }

    /// kTLS を有効化
    pub fn with_ktls(mut self, enable: bool) -> Self {
        self.enable_ktls = enable;
        self
    }

    /// kTLS 有効化失敗時のフォールバックを設定
    ///
    /// - true: kTLS 失敗時は rustls で継続（デフォルト）
    /// - false: kTLS 必須（失敗時は接続拒否）
    pub fn with_fallback(mut self, allow: bool) -> Self {
        self.allow_fallback = allow;
        self
    }

    /// TCP_CORK を設定
    ///
    /// - true: TCP_CORK有効（デフォルト、パケット結合最適化）
    /// - false: TCP_CORK無効
    pub fn with_tcp_cork(mut self, enable: bool) -> Self {
        self.tcp_cork_enabled = enable;
        self
    }

    /// rustls の設定（Proxy-Wasm の `http_call` を tick のスレッドがブロッキングで行うときに使う。B-950）
    #[cfg(feature = "wasm")]
    pub(crate) fn client_config(&self) -> Arc<ClientConfig> {
        self.config.clone()
    }

    /// 試験用: kTLS を使う設定か
    #[cfg(all(test, feature = "wasm"))]
    pub(crate) fn ktls_requested(&self) -> bool {
        self.enable_ktls
    }

    /// TLS ハンドシェイクを実行
    pub async fn connect(
        &self,
        stream: TcpStream,
        server_name: &str,
    ) -> io::Result<KtlsClientStream> {
        let server_name = ServerName::try_from(server_name.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        connect(
            stream,
            self.config.clone(),
            server_name,
            self.enable_ktls,
            self.allow_fallback,
            self.tcp_cork_enabled,
        )
        .await
    }
}

// ====================
// sendfile サポート（kTLS 有効時）
// ====================

/// kTLS が有効なソケットに対して sendfile システムコールを実行（Linux）
///
/// Linux の `sendfile(2)` は `sendfile(out_fd=socket, in_fd=file, offset, count)` の
/// 4 引数で、送信バイト数を返し `offset` ポインタを進める。
#[cfg(target_os = "linux")]
pub fn sendfile_ktls(
    socket_fd: RawFd,
    file_fd: RawFd,
    offset: &mut i64,
    count: usize,
) -> io::Result<usize> {
    let result = unsafe { libc::sendfile(socket_fd, file_fd, offset as *mut i64, count) };

    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

/// kTLS が有効なソケットに対して sendfile システムコールを実行（FreeBSD、F-126）
///
/// FreeBSD の `sendfile(2)` は Linux と引数順・戻り値が異なる 7 引数 API:
/// `sendfile(fd=file, s=socket, offset, nbytes, hdtr, sbytes, flags)`。
/// 戻り値は 0/-1 で、実際に送信したバイト数は `sbytes`（OUT）へ書かれる。offset は
/// 入力のみで進まないため、送信バイト数分だけ呼び出し側の `offset` を進める。
/// FreeBSD の sendfile は **kTLS 対応**（ソケットが kTLS 有効ならカーネル内で暗号化）で、
/// 静的ファイル配信のゼロコピー送信に有効。EAGAIN でも部分送信済みバイトが `sbytes` に
/// 反映されるため、その分を進めて返す（`WouldBlock` は sbytes==0 のときのみ）。
#[cfg(target_os = "freebsd")]
pub fn sendfile_ktls(
    socket_fd: RawFd,
    file_fd: RawFd,
    offset: &mut i64,
    count: usize,
) -> io::Result<usize> {
    let mut sbytes: libc::off_t = 0;
    // SAFETY: file_fd/socket_fd は有効な fd、hdtr は NULL、sbytes は有効なスタック変数。
    // sendfile は呼び出し中のみこれらを参照する。
    let ret = unsafe {
        libc::sendfile(
            file_fd,
            socket_fd,
            *offset,
            count,
            std::ptr::null_mut(),
            &mut sbytes,
            0,
        )
    };

    if ret == 0 {
        *offset += sbytes;
        Ok(sbytes as usize)
    } else {
        let err = io::Error::last_os_error();
        // FreeBSD は EAGAIN でも sbytes に部分送信済みバイトを返す。
        if sbytes > 0 {
            *offset += sbytes;
            Ok(sbytes as usize)
        } else {
            Err(err)
        }
    }
}

impl KtlsServerStream {
    /// sendfile によるゼロコピー送信（kTLS 有効時のみ）
    pub fn sendfile(&self, file_fd: RawFd, offset: &mut i64, count: usize) -> io::Result<usize> {
        if !self.is_ktls_send_enabled() {
            return Err(io::Error::other(
                "kTLS TX is not enabled. Cannot use sendfile.",
            ));
        }

        sendfile_ktls(self.as_raw_fd(), file_fd, offset, count)
    }
}

impl KtlsClientStream {
    /// sendfile によるゼロコピー送信（kTLS 有効時のみ）
    pub fn sendfile(&self, file_fd: RawFd, offset: &mut i64, count: usize) -> io::Result<usize> {
        if !self.is_ktls_send_enabled() {
            return Err(io::Error::other(
                "kTLS TX is not enabled. Cannot use sendfile.",
            ));
        }

        sendfile_ktls(self.as_raw_fd(), file_fd, offset, count)
    }
}

// ====================
// splice サポート（Linux 専用）
// ====================
//
// splice(2) の発行自体は io_uring（`crate::runtime::splice`、IORING_OP_SPLICE）で
// 非同期に行う（F-39）。本モジュールはパイプ（中継バッファ）の管理のみを担う。
//
// splice(2) と `F_SETPIPE_SZ`（パイプ容量変更）は Linux 専用のため、パイプ管理一式を
// `target_os = "linux"` に限定する。FreeBSD/OpenBSD/macOS の kTLS/プロキシは splice を
// 使わずバッファ経由の read/write へフォールバックする（設計 3.3 節 / F-126）。

/// パイプを作成（Linux 専用）
#[cfg(target_os = "linux")]
pub fn create_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds: [libc::c_int; 2] = [0; 2];
    let result = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };

    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok((fds[0], fds[1]))
    }
}

/// パイプを閉じる（Linux 専用）
#[cfg(target_os = "linux")]
pub fn close_pipe(read_fd: RawFd, write_fd: RawFd) {
    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }
}

/// パイプのバッファサイズを設定（Linux 専用、`F_SETPIPE_SZ`）
#[cfg(target_os = "linux")]
pub fn set_pipe_size(pipe_fd: RawFd, size: i32) -> io::Result<i32> {
    let result = unsafe { libc::fcntl(pipe_fd, libc::F_SETPIPE_SZ, size) };

    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// 再利用可能なパイプペアを管理する構造体（Linux 専用）
#[cfg(target_os = "linux")]
pub struct SplicePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

#[cfg(target_os = "linux")]
impl SplicePipe {
    /// 新しいパイプペアを作成
    pub fn new() -> io::Result<Self> {
        let (read_fd, write_fd) = create_pipe()?;
        let _ = set_pipe_size(write_fd, 1024 * 1024);

        Ok(SplicePipe { read_fd, write_fd })
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn write_fd(&self) -> RawFd {
        self.write_fd
    }
}

#[cfg(target_os = "linux")]
impl Drop for SplicePipe {
    fn drop(&mut self) {
        close_pipe(self.read_fd, self.write_fd);
    }
}

#[cfg(target_os = "linux")]
impl Default for SplicePipe {
    fn default() -> Self {
        Self::new().expect("Failed to create splice pipe")
    }
}

// ====================
// kTLS サポートチェック
// ====================

/// kTLS が利用可能かどうかをチェック (Linux)
// 理由付き allow: 起動時に一度だけ /proc を読む可用性プローブ（コールドパス）。
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)]
pub fn is_ktls_available() -> bool {
    // /proc/modules で tls モジュールがロードされているか確認
    if let Ok(modules) = std::fs::read_to_string("/proc/modules") {
        if !modules.lines().any(|line| line.starts_with("tls ")) {
            return false;
        }
    } else {
        return false;
    }

    // カーネルバージョンをチェック
    if let Ok(version) = std::fs::read_to_string("/proc/version") {
        if let Some(ver_str) = version.split_whitespace().nth(2) {
            let parts: Vec<&str> = ver_str.split('.').collect();
            if parts.len() >= 2 {
                if let (Ok(major), Ok(minor)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    if major < 5 || (major == 5 && minor < 15) {
                        ftlog::warn!(
                            "ktls2: Kernel {}.{} detected. kTLS works best on 5.15+",
                            major,
                            minor
                        );
                    }
                }
            }
        }
    }

    true
}

/// kTLS が利用可能かどうかをチェック (FreeBSD, F-126)
///
/// `kern.ipc.tls.enable` sysctl（既定 0）を確認する。0 の場合、
/// `setsockopt(TCP_TXTLS_ENABLE/...)` は失敗し rustls へフォールバックする
/// （`try_enable_ktls_server`/`_client` が実際のゲート）。本関数は起動時の
/// 情報ログ用途のみで、実際の有効化可否は setsockopt の成否で決まる。
#[cfg(target_os = "freebsd")]
pub fn is_ktls_available() -> bool {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let name = c"kern.ipc.tls.enable";

    // SAFETY: name は NUL 終端の静的文字列、value/len は有効なスタック変数への
    // ポインタで sysctlbyname の呼び出し中のみ借用される。
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut _ as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };

    result == 0 && value != 0
}

// ====================
// クライアント設定ヘルパー
// ====================

/// クライアント TLS 設定を作成
///
/// # Arguments
///
/// * `enable_ktls` - kTLS を有効化する場合は true。true の場合、シークレット抽出が有効化される。
pub fn client_config(enable_ktls: bool) -> Arc<ClientConfig> {
    let mut config = ClientConfig::builder()
        .with_root_certificates(crate::trust_store::default_roots())
        .with_no_client_auth();

    // kTLS が有効な場合のみシークレット抽出を有効化
    if enable_ktls {
        config.enable_secret_extraction = true;
    }

    Arc::new(config)
}

/// 証明書検証をスキップするカスタム検証器（テスト/自己署名証明書用）
#[derive(Debug)]
struct SkipServerVerification;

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
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
            .to_vec()
    }
}

/// 証明書検証をスキップするクライアント TLS 設定を作成（テスト用/自己署名証明書）
pub fn insecure_client_config() -> Arc<ClientConfig> {
    let mut config = ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification))
        .with_no_client_auth();

    // kTLS サポートのためシークレット抽出を有効化
    config.enable_secret_extraction = true;

    Arc::new(config)
}

#[cfg(test)]
mod record_tracker_tests {
    use super::RecordTracker;

    fn record(len: usize) -> Vec<u8> {
        let mut r = vec![0x17, 0x03, 0x03];
        r.extend_from_slice(&(len as u16).to_be_bytes());
        r.resize(5 + len, 0xAA);
        r
    }

    #[test]
    fn tracks_record_boundaries_across_reads() {
        let mut stream = record(30);
        stream.extend(record(0));
        stream.extend(record(100));
        // どこで切っても、残りのバイト数が次の境界までの長さになる
        let boundaries = [0usize, 35, 40, 145];
        for cut in 0..=stream.len() {
            let mut t = RecordTracker::default();
            t.feed(&stream[..cut]);
            let next = boundaries.iter().copied().find(|&b| b >= cut).unwrap();
            if boundaries.contains(&cut) {
                assert_eq!(t.remaining(), 0, "cut {cut}");
            } else {
                assert!(t.remaining() > 0, "cut {cut}");
                // 残りを読み足していくと次の境界で止まる
                let mut pos = cut;
                while t.remaining() > 0 {
                    let n = t.remaining();
                    t.feed(&stream[pos..pos + n]);
                    pos += n;
                }
                assert_eq!(pos, next, "cut {cut}");
            }
        }
    }
}

/// B-858・B-865: 相手が途切れずに送る間も、`fill_plaintext_nonblocking` は `mesh::tcp::one_way` の 1 回の読み（64 KiB）に届く前、または
/// 決まった回数の読みで戻る
#[cfg(all(test, unix))]
mod b858_fill_plaintext_tests {
    use super::{KtlsClientStream, KtlsServerStream};
    use crate::pool::idle_tls_test_util as util;
    use std::io::Write;
    use std::os::unix::io::IntoRawFd;

    use crate::tls_writev::{FILL_MAX, FILL_PER_READ};

    /// 測った値を残す（`eprintln!` は成功した試験では表示されないので、stderr へ直接書く）
    fn report(side: &str, took: std::time::Duration, len: usize) {
        let _ = writeln!(
            std::io::stderr(),
            "b858 ktls_rustls {side}: returned after {took:?} with {len} bytes buffered"
        );
    }

    #[test]
    fn b858_server_fill_plaintext_is_bounded_under_flood() {
        let (client, server, _) = util::handshake(0);
        let (ours, sock) = util::plain_pair();
        let mut s = KtlsServerStream::for_test(ours, server);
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
        let mut s = KtlsClientStream::for_test(ours, client);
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
        let mut s = KtlsServerStream::for_test(ours, server);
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
        let mut s = KtlsClientStream::for_test(ours, client);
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
        let mut s = KtlsServerStream::for_test(ours, server);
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
        let mut s = KtlsClientStream::for_test(ours, client);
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
        let mut s = KtlsClientStream::for_test(stream, client);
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

/// B-1050: 上流が応答を書いた直後に RST で閉じても、届いている応答を読む
///
/// カーネルは、kTLS のレコードをまだ解析していなければ、受信の列にあっても先に接続の誤りを返す。ふだんは解析が後回しに
/// なった時（veil がソケットへ書いている間に届いた等）だけの競り合いなので、`SO_RCVLOWAT` を大きくして、届いたことを
/// kTLS の解析へ知らせない形で、いつも起こす
#[cfg(all(test, feature = "ktls", target_os = "linux"))]
pub(crate) mod b1050_reset_tests {
    use super::*;
    use crate::pool::idle_tls_test_util as util;
    use crate::runtime::io::AsyncReadRent;
    use std::io::Write;
    use std::os::unix::io::IntoRawFd;

    const REPLY: &[u8] = b"HTTP/1.1 413 Early\r\nContent-Length: 5\r\n\r\nearly";

    /// 上流が閉じる前に書くもの
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Sent<'a> {
        /// NewSessionTicket の枚数
        pub(crate) tickets: usize,
        /// 応答（レコードごと）
        pub(crate) records: &'a [&'a [u8]],
        pub(crate) close_notify: bool,
    }

    /// 上流の TCP の閉じ方
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Closing {
        /// RST だけ（受け手の誤りは ECONNRESET）
        Reset,
        /// FIN の後に RST（受け手の誤りは EPIPE）
        FinReset,
        /// FIN だけ
        Fin,
    }

    fn set_int(fd: RawFd, name: libc::c_int, value: libc::c_int) {
        // SAFETY: fd は呼び出し側が持つ開いたソケット。value は c_int を指し、長さはその大きさ
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                name,
                (&value as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "setsockopt: {}", io::Error::last_os_error());
    }

    /// SO_LINGER の待ち時間 0 にする（この後の close は FIN でなく RST）
    fn reset_on_close(sock: &std::net::TcpStream) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: sock は開いたソケット。値は呼び出しの間生きる `libc::linger` で、長さはその型の大きさ
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "SO_LINGER: {}", io::Error::last_os_error());
    }

    /// `fd` に `want` のどれか（POLLHUP は指定しなくても返る）が起きるまで待つ
    fn wait_for(fd: RawFd, events: libc::c_short, want: libc::c_short) {
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: p は 1 要素の有効な pollfd
        let n = unsafe { libc::poll(&mut p, 1, 10_000) };
        assert!(
            n == 1 && p.revents & want != 0,
            "the close did not arrive ({n}, {:#x})",
            p.revents
        );
    }

    /// kTLS で受信するクライアントのソケット。`sent` が届いていて、接続は `closing` の形で閉じている。RST で閉じる形では、
    /// 届いたレコードは解析されていない。`None` は、カーネルに tls の ULP が無い（`VEIL_E2E_REQUIRE_KTLS=1` なら落とす）
    // 理由付き allow: テストの模擬上流（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn closed_with_unread(sent: Sent<'_>, closing: Closing) -> Option<KtlsClientStream> {
        let (client, mut server, tickets) = util::handshake(sent.tickets);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        ours.set_nonblocking(true).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let fd = ours.into_raw_fd();
        // SAFETY: 所有権を移す
        let ours = unsafe { TcpStream::from_raw_fd(fd) };
        match try_enable_ktls_client(&ours, client, false) {
            KtlsEnableResult::Enabled(..) => {}
            KtlsEnableResult::Fallback(_, why) => {
                assert_ne!(
                    std::env::var("VEIL_E2E_REQUIRE_KTLS").as_deref(),
                    Ok("1"),
                    "kTLS is required: {why}"
                );
                eprintln!("skipped: {why}");
                return None;
            }
            KtlsEnableResult::Fatal(e) => panic!("kTLS: {e}"),
        }
        if closing != Closing::Fin {
            set_int(fd, libc::SO_RCVLOWAT, 256 * 1024);
        }

        let mut wire = tickets;
        for record in sent.records {
            server.writer().write_all(record).unwrap();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
        }
        if sent.close_notify {
            server.send_close_notify();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
        }
        peer.write_all(&wire).unwrap();
        match closing {
            Closing::Reset => reset_on_close(&peer),
            Closing::FinReset => {
                peer.shutdown(std::net::Shutdown::Write).unwrap();
                wait_for(fd, libc::POLLRDHUP, libc::POLLRDHUP);
                reset_on_close(&peer);
            }
            Closing::Fin => {}
        }
        drop(peer);
        if closing == Closing::Fin {
            wait_for(fd, libc::POLLRDHUP, libc::POLLRDHUP);
        } else {
            wait_for(fd, 0, libc::POLLHUP);
        }
        Some(KtlsClientStream::ktls_for_test(ours))
    }

    /// 平文の TCP で、`data` の後に RST で閉じた接続（受け手は、データを返した後に ECONNRESET を返す）
    // 理由付き allow: テストの模擬上流（std の同期ソケット。データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn plain_reset_with_unread(data: &[u8]) -> TcpStream {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        ours.set_nonblocking(true).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(data).unwrap();
        reset_on_close(&peer);
        drop(peer);
        wait_for(ours.as_raw_fd(), 0, libc::POLLHUP);
        // SAFETY: 所有権を移す
        unsafe { TcpStream::from_raw_fd(ours.into_raw_fd()) }
    }

    /// 閉じるまで読む。読めた平文と、終わり方（EOF か誤り）
    fn read_all(mut s: KtlsClientStream) -> (Vec<u8>, io::Result<()>, bool) {
        crate::runtime::block_on(async move {
            let mut got = Vec::new();
            loop {
                let (res, buf) = s.read(Vec::with_capacity(4096)).await;
                match res {
                    Ok(0) => return (got, Ok(()), s.eof_was_clean()),
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) => return (got, Err(e), s.eof_was_clean()),
                }
            }
        })
    }

    #[test]
    fn b1050_reply_before_the_reset_is_read() {
        if !util::runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let (head, body) = REPLY.split_at(REPLY.len() - 5);
        for tickets in [0, 2] {
            for records in [&[REPLY][..], &[head, body][..]] {
                let sent = Sent {
                    tickets,
                    records,
                    close_notify: false,
                };
                let Some(s) = closed_with_unread(sent, Closing::Reset) else {
                    return;
                };
                let (got, end, clean) = read_all(s);
                assert_eq!(
                    String::from_utf8_lossy(&got),
                    String::from_utf8_lossy(REPLY),
                    "{tickets} tickets, {} records, then {end:?}",
                    records.len()
                );
                // 読み直しが誤りを消した後の読みは、誤りでなく close_notify の無い EOF になる
                assert!(end.is_ok() && !clean, "{end:?} clean={clean}");
            }
        }
    }

    /// 読むものが無ければ、元の誤りのまま（EOF にしない）。読み直しの後に作り直した誤りは、呼び出し側の見分け
    /// （`raw_os_error`・`kind`）が元と同じ
    #[test]
    fn b1050_reset_without_a_reply_stays_an_error() {
        if !util::runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        for (closing, errno, kind) in [
            (
                Closing::Reset,
                libc::ECONNRESET,
                io::ErrorKind::ConnectionReset,
            ),
            (Closing::FinReset, libc::EPIPE, io::ErrorKind::BrokenPipe),
        ] {
            let sent = Sent {
                tickets: 0,
                records: &[],
                close_notify: false,
            };
            let Some(s) = closed_with_unread(sent, closing) else {
                return;
            };
            let (got, end, clean) = read_all(s);
            assert!(got.is_empty() && !clean, "{closing:?}");
            let e = end.expect_err("the reset must be reported");
            assert_eq!(
                (e.raw_os_error(), e.kind()),
                (Some(errno), kind),
                "{closing:?}"
            );
        }
    }

    /// RST の前に close_notify が届いていれば、終わりは EOF（ユーザー空間の TLS と同じ）
    #[test]
    fn b1050_close_notify_before_the_reset_is_a_clean_end() {
        if !util::runtime_available() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let sent = Sent {
            tickets: 0,
            records: &[REPLY],
            close_notify: true,
        };
        let Some(s) = closed_with_unread(sent, Closing::Reset) else {
            return;
        };
        let (got, end, clean) = read_all(s);
        assert_eq!(got, REPLY);
        assert!(end.is_ok() && clean, "{end:?}");
        let sent = Sent {
            tickets: 0,
            records: &[],
            close_notify: true,
        };
        let Some(s) = closed_with_unread(sent, Closing::Reset) else {
            return;
        };
        let (got, end, clean) = read_all(s);
        assert!(got.is_empty() && end.is_ok() && clean, "{end:?}");
    }
}
