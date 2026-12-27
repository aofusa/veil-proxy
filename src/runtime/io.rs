//! 非同期 I/O トレイト（所有権ベース）
//!
//! `AsyncReadRent` / `AsyncWriteRentExt` を自前定義する。io_uring の完了型 I/O に合わせ、
//! バッファの所有権を I/O の間カーネル側へ渡し、完了時に返す。

use super::buf::{IoBuf, IoBufMut};
use std::io;

// ====================
// IoVec トレイト（readv/writev 用、stub 実装）
// ====================

/// 複数バッファの読み取り用トレイト（stub）
///
/// # Safety
///
/// 実装型は readv 系 API がバッファポインタ/長さを信頼できることを保証すること
/// （現状 stub のため実装型なし）。
pub unsafe trait IoVecBufMut: 'static {}

/// 複数バッファの書き込み用トレイト（stub）
///
/// # Safety
///
/// 実装型は writev 系 API がバッファポインタ/長さを信頼できることを保証すること
/// （現状 stub のため実装型なし）。
pub unsafe trait IoVecBuf: 'static {}

// BufResult: 結果とバッファを一緒に返す型エイリアス
pub type BufResult<T, B> = (io::Result<T>, B);

/// 非同期読み取りトレイト（所有権ベース）
pub trait AsyncReadRent {
    /// バッファに読み取る（バッファの所有権を取る）
    fn read<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = BufResult<usize, T>>;

    /// ソケットの可読を見た後の読み取り（B-769）。ユーザー空間の TLS は、届いたレコードを取り込んでも平文が 1 バイトも
    /// 出なければ（KeyUpdate・NewSessionTicket・途中までのレコード）、`read` のように次の可読を待たずに `WouldBlock` を返す。
    /// 読み取りの外で書き込み・通知・期限も待つループ（HTTP/2 の接続）が使い、`WouldBlock` なら自分の待ちへ戻る。`WouldBlock` を
    /// 返すのは、受信の列を空まで読んだときか、平文の出ない読みが上限まで続いたとき（io_uring。続きがあれば次の可読の待ちが
    /// すぐ終わる。B-880）。
    ///
    /// 既定は `read` のまま（平文の接続の生成物は変わらない）。kTLS で受信している接続も `read` と同じ
    #[inline]
    fn read_ready<T: IoBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = BufResult<usize, T>> {
        self.read(buf)
    }

    /// 複数バッファに読み取る（stub - 現在は unimplemented）
    fn readv<T: IoVecBufMut>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = BufResult<usize, T>> {
        async move { (Err(std::io::Error::other("readv not implemented")), buf) }
    }

    /// 直前に `read` が返した EOF（`Ok(0)`）が相手の正しい終了か（F-282）。TLS は close_notify を受けたときだけ
    /// `true`（受けずに TCP が閉じたら切り詰めの可能性がある）。TLS 以外は常に `true`
    fn eof_was_clean(&self) -> bool {
        true
    }

    /// `read` が実行器を通らずに（`Pending` を返さずに）終わり続けることがあるか（B-612）。ユーザー空間の TLS の接続は、受信の
    /// 列にデータがある間 `read(2)` と復号をその場で回して返すので `true`（reactor は生の `read(2)` ごとに協調の予算を数え、
    /// 使い切ると `Pending` を返す〈B-816〉。復号済みの平文を返すだけの読み取りは数えないので、値は `true` のまま）。平文・kTLS の読み取りは実行器を通る（io_uring は
    /// 読み取りごとに完了を待ち、reactor は協調的な予算〈B-332〉で譲る）ので `false`（既定）。本文を読み続けるループは、
    /// `true` の接続でだけ読み取りを数えて譲る（`proxy::h1` の `drain_loop!`）
    #[inline]
    fn reads_may_complete_inline(&self) -> bool {
        false
    }

    /// 送信側を閉じた（`shutdown`）後の読み捨てが、`read` の代わりに直に読むソケット（B-687）。受信をユーザー空間の rustls が
    /// 復号する接続だけが返す: rustls は close_notify を送った後に致命的なアラートを送る理由（壊れたレコード・復号の失敗）に
    /// 出会うと、debug ビルドでは `debug_assert!` で panic する。捨てるデータの復号も要らない。平文・kTLS（制御のレコードを
    /// 知る読み取りが要る）と、それ以外は `None`（既定。今までどおり `read` で読み捨てる）。閉じる経路だけから呼ぶ
    #[inline]
    fn socket_under_user_space_tls(&mut self) -> Option<&mut super::tcp::TcpStream> {
        None
    }
}

/// 非同期書き込みトレイト（所有権ベース）
pub trait AsyncWriteRent {
    /// バッファを書き込む（バッファの所有権を取る）
    fn write<T: IoBuf>(&mut self, buf: T)
        -> impl std::future::Future<Output = BufResult<usize, T>>;

    /// 複数バッファを書き込む（stub - 現在は unimplemented）
    fn writev<T: IoVecBuf>(
        &mut self,
        buf: T,
    ) -> impl std::future::Future<Output = BufResult<usize, T>> {
        async move { (Err(io::Error::other("writev not implemented")), buf) }
    }

    /// フラッシュ（デフォルト実装は no-op）
    fn flush(&mut self) -> impl std::future::Future<Output = io::Result<()>> {
        async move { Ok(()) }
    }

    /// シャットダウン
    fn shutdown(&mut self) -> impl std::future::Future<Output = io::Result<()>>;
}

/// AsyncWriteRent の拡張メソッド
///
/// バイナリクレート内部専用のトレイトのため、auto trait 境界（Send 等）を
/// 呼び出し側で指定する必要がなく、`async fn` のままで問題ない。
#[allow(async_fn_in_trait)]
pub trait AsyncWriteRentExt: AsyncWriteRent {
    /// バッファを全て書き込む（ループで write を呼ぶ）
    ///
    /// B-27: 部分書き込み（short write）時は `SlicedIoBuf` で送信済みオフセットを進め、
    /// **残りを追加アロケーションなしで書き続ける**。旧実装は 1 回の `write` で書き
    /// 切れないと WriteZero エラーを返しており、kTLS 経路（`write` が単発 io_uring
    /// SEND のため sndbuf 満杯で部分書き込みが起こる）の高並行 HTTP/2 送信で、
    /// 送信済みプレフィックスだけがワイヤに残ってフレーム同期が壊れていた。
    async fn write_all<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        let total = buf.bytes_init();
        let mut sliced = super::buf::SlicedIoBuf::new(buf);
        let mut written = 0usize;

        while written < total {
            let (result, returned) = self.write(sliced).await;
            sliced = returned;
            match result {
                Ok(0) => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "write returned 0 bytes",
                        )),
                        sliced.into_inner(),
                    );
                }
                Ok(n) => {
                    written += n;
                    sliced.advance(n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // 同一オフセットで再試行（送信バッファの空き待ちは write 実装側の
                    // POLL_ADD / io_uring 完了に委ねる）
                    continue;
                }
                Err(e) => return (Err(e), sliced.into_inner()),
            }
        }

        (Ok(written), sliced.into_inner())
    }
}

// AsyncWriteRent を実装する型は自動的に AsyncWriteRentExt も実装する
impl<T: AsyncWriteRent> AsyncWriteRentExt for T {}

// ====================
// 復号済み・先読みバッファの残量問い合わせ（F-116 HTTP/2 多重化）
// ====================

/// ストリームが「POLLIN では通知されない、既に手元にある未消費バイト」を保持しているか
/// を問い合わせるトレイト。
///
/// HTTP/2 多重化メインループは、完全フレームが読めず・書くものも無いとき
/// `wait_readable_fd`（`POLL_ADD`）でソケット可読を待つ。しかし TLS ストリーム
/// （ユーザ空間 rustls）は復号済み平文を内部バッファに退避し得るし、
/// [`BufferedStream`](crate::proxy::BufferedStream) はプロトコル検出時の先読みデータを
/// 抱え得る。これらが残っている間は `POLLIN` が発火しない（既にカーネルから読み終えている）
/// ため、待機前に本メソッドで「未消費データ無し」を確認しないとデッドロックする。
///
/// kTLS で受信オフロード済みのストリームはカーネルが復号するため内部退避を持たず、
/// `false` を返す（`POLLIN` が信頼できる）。
pub trait BufferedReadState {
    /// 復号済み／先読み済みで、まだ読み出されていないバイトを保持していれば `true`。
    fn has_buffered_read_data(&self) -> bool;
}

impl BufferedReadState for super::tcp::TcpStream {
    /// 生 TCP は内部退避バッファを持たない（全て `POLLIN` で通知される）。
    #[inline]
    fn has_buffered_read_data(&self) -> bool {
        false
    }
}

// ====================
// 非同期ファイル I/O
// ====================

/// ファイルを読み取る（std::fs::read の非同期版）
///
/// ファイル全体の読み込み。ホットパス（静的ファイル配信の memory モード等）からも
/// 呼ばれるため、ブロッキング FS を offload（専用スレッドプール + eventfd 完了待機）へ
/// 退避してイベントループを塞がない（B-26。リング未初期化のコンテキストでは inline 実行）。
pub async fn read(path: impl AsRef<std::path::Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref().to_owned();
    // 理由付き allow: offload ワーカースレッド内で実行されるためイベントループ非ブロック。
    #[allow(clippy::disallowed_methods)]
    crate::runtime::offload::offload(move || std::fs::read(path)).await
}

/// ファイルを削除する
///
/// B-26: offload 経由でイベントループを塞がない。
pub async fn remove_file(path: impl AsRef<std::path::Path>) -> io::Result<()> {
    let path = path.as_ref().to_owned();
    // 理由付き allow: offload ワーカースレッド内で実行されるためイベントループ非ブロック。
    #[allow(clippy::disallowed_methods)]
    crate::runtime::offload::offload(move || std::fs::remove_file(path)).await
}

// ====================
// 非同期ファイル
// ====================

/// 非同期ファイル（簡略実装、コールドパスのみ使用）
pub struct File {
    inner: FileInner,
}

/// 所有する fd か、open_file_cache と共有する fd（静的配信の fd キャッシュ）か、ワーカーの索引のエントリが持つ fd か。
enum FileInner {
    Owned(std::fs::File),
    Shared(std::sync::Arc<std::fs::File>),
    /// F-361: ワーカーの索引のエントリから借りた fd（複製・破棄はこのスレッドの参照カウントだけ）
    Local(std::rc::Rc<dyn LocalFd>),
}

/// ワーカーのスレッドの中だけで貸し借りする、開いた fd の持ち主（F-361。静的配信のキャッシュのワーカーの索引のエントリ）。
///
/// fd を使うのは、持ち主を持つ間のオフセットを明示した同期の読み取り（`pread`・`sendfile`）だけで、カーネルの非同期の
/// 操作（io_uring）に渡さない。ページキャッシュに無い範囲を offload で読むときは [`LocalFd::shared`] の共有の参照を
/// 閉包に渡す
pub trait LocalFd {
    /// 開いた fd
    fn file(&self) -> &std::fs::File;
    /// 別のスレッドへ渡す共有の参照（offload で読むとき）
    fn shared(&self) -> std::sync::Arc<std::fs::File>;
}

impl FileInner {
    #[inline]
    fn get(&self) -> &std::fs::File {
        match self {
            FileInner::Owned(f) => f,
            FileInner::Shared(f) => f,
            FileInner::Local(f) => f.file(),
        }
    }
}

impl File {
    /// ファイルを開く
    pub async fn open(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let inner = std::fs::File::open(path)?;
        Ok(Self {
            inner: FileInner::Owned(inner),
        })
    }

    /// open_file_cache が保持する開いた fd を共有する（open/close を伴わない）。
    ///
    /// 読み取りは `pread`/`sendfile` のようにオフセットを明示する API だけを使うため、
    /// 複数のリクエストが同じ fd を同時に使ってもファイル位置を奪い合わない。
    #[inline]
    pub fn from_shared(file: std::sync::Arc<std::fs::File>) -> Self {
        Self {
            inner: FileInner::Shared(file),
        }
    }

    /// ワーカーの索引のエントリが持つ fd を借りる（[`Self::from_shared`] と同じく open/close を伴わない。参照カウントは
    /// このスレッドの中だけ。F-361）
    #[inline]
    pub fn from_local(file: std::rc::Rc<dyn LocalFd>) -> Self {
        Self {
            inner: FileInner::Local(file),
        }
    }

    /// ファイルを読み取る
    pub async fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        use std::io::Read;
        let mut f: &std::fs::File = self.inner.get();
        f.read_to_end(buf)
    }

    /// オフセット位置から読み取る（Unix: `pread`、Windows: `seek_read`）。
    ///
    /// F-304: Linux はページキャッシュにある分を `preadv2(RWF_NOWAIT)` でワーカーの上で読み、ディスクを待つときだけ
    /// offload で読む（ワーカーを塞がない）。`RWF_NOWAIT` を受け付けないファイルシステム（overlayfs 等）は従来の `pread`
    #[cfg(unix)]
    pub async fn read_at<T: IoBufMut>(&self, mut buf: T, offset: u64) -> BufResult<usize, T> {
        use std::os::unix::io::AsRawFd;
        let fd = self.inner.get().as_raw_fd();
        #[cfg(target_os = "linux")]
        {
            let len = buf.bytes_total();
            match nowait::pread(fd, buf.write_ptr(), len, offset) {
                nowait::Read::Done(n) => {
                    // SAFETY: カーネルが先頭 n バイトを書いた
                    unsafe {
                        buf.set_init(n);
                    }
                    return (Ok(n), buf);
                }
                nowait::Read::Miss => {
                    return match self.read_offloaded(offset, len, false).await {
                        Ok(data) => {
                            // SAFETY: data.len() <= len（offload は len までしか読まない）
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    data.as_ptr(),
                                    buf.write_ptr(),
                                    data.len(),
                                );
                                buf.set_init(data.len());
                            }
                            (Ok(data.len()), buf)
                        }
                        Err(e) => (Err(e), buf),
                    };
                }
                nowait::Read::Unsupported => {}
            }
        }
        let ret = unsafe {
            libc::pread(
                fd,
                buf.write_ptr() as *mut libc::c_void,
                buf.bytes_total(),
                offset as libc::off_t,
            )
        };
        if ret < 0 {
            return (Err(io::Error::last_os_error()), buf);
        }
        unsafe {
            buf.set_init(ret as usize);
        }
        (Ok(ret as usize), buf)
    }

    /// ページキャッシュに無い範囲を offload で読む（F-304）。書き込み先は閉包が持つ `Vec`（offload の途中で要求が
    /// 取り消されても、呼び出し側のバッファへ書かない）。`exact` なら `len` まで（EOF で止まる）読み切る
    #[cfg(target_os = "linux")]
    async fn read_offloaded(&self, offset: u64, len: usize, exact: bool) -> io::Result<Vec<u8>> {
        let file = match &self.inner {
            FileInner::Shared(f) => std::sync::Arc::clone(f),
            FileInner::Local(f) => f.shared(),
            FileInner::Owned(f) => std::sync::Arc::new(f.try_clone()?),
        };
        crate::runtime::offload::offload(move || {
            use std::os::unix::fs::FileExt;
            let mut data = vec![0u8; len];
            let mut n = 0;
            while n < len {
                match file.read_at(&mut data[n..], offset + n as u64) {
                    Ok(0) => break,
                    Ok(k) => {
                        n += k;
                        if !exact {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            data.truncate(n);
            Ok(data)
        })
        .await
    }

    /// オフセット位置から読み取る（Windows 版: `FileExt::seek_read`）。
    #[cfg(windows)]
    pub async fn read_at<T: IoBufMut>(&self, mut buf: T, offset: u64) -> BufResult<usize, T> {
        use std::os::windows::fs::FileExt;
        let slice = unsafe { std::slice::from_raw_parts_mut(buf.write_ptr(), buf.bytes_total()) };
        match self.inner.get().seek_read(slice, offset) {
            Ok(n) => {
                unsafe {
                    buf.set_init(n);
                }
                (Ok(n), buf)
            }
            Err(e) => (Err(e), buf),
        }
    }

    /// オフセット位置からバッファを全部読む（Unix: pread ループ。F-304: Linux は [`File::read_at`] と同じく
    /// ページキャッシュにある分をワーカーの上で読み、残りがディスクを待つなら残りを 1 回の offload で読む）
    #[cfg(unix)]
    pub async fn read_exact_at<T: IoBufMut>(&self, mut buf: T, offset: u64) -> BufResult<usize, T> {
        use std::os::unix::io::AsRawFd;
        #[cfg(all(test, feature = "http3", unix))]
        chunk_reads::pause().await;
        let fd = self.inner.get().as_raw_fd();
        let total = buf.bytes_total();
        let mut read = 0;
        while read < total {
            #[cfg(target_os = "linux")]
            {
                // SAFETY: read < total なので書き込み先はバッファの中
                let ptr = unsafe { buf.write_ptr().add(read) };
                match nowait::pread(fd, ptr, total - read, offset + read as u64) {
                    nowait::Read::Done(0) => break, // EOF
                    nowait::Read::Done(n) => {
                        read += n;
                        continue;
                    }
                    nowait::Read::Miss => {
                        match self
                            .read_offloaded(offset + read as u64, total - read, true)
                            .await
                        {
                            Ok(data) => {
                                // SAFETY: data.len() <= total - read（offload は残りの長さまでしか読まない）
                                unsafe {
                                    std::ptr::copy_nonoverlapping(
                                        data.as_ptr(),
                                        buf.write_ptr().add(read),
                                        data.len(),
                                    );
                                }
                                read += data.len();
                            }
                            Err(e) => return (Err(e), buf),
                        }
                        // offload は EOF か残り全部まで読んだ
                        break;
                    }
                    nowait::Read::Unsupported => {}
                }
            }
            let ret = unsafe {
                libc::pread(
                    fd,
                    buf.write_ptr().add(read) as *mut libc::c_void,
                    total - read,
                    (offset + read as u64) as libc::off_t,
                )
            };
            if ret < 0 {
                return (Err(io::Error::last_os_error()), buf);
            }
            if ret == 0 {
                break; // EOF
            }
            read += ret as usize;
        }
        unsafe {
            buf.set_init(read);
        }
        (Ok(read), buf)
    }

    /// オフセット位置からバッファを全部読む（Windows 版: `seek_read` ループ）。
    #[cfg(windows)]
    pub async fn read_exact_at<T: IoBufMut>(&self, mut buf: T, offset: u64) -> BufResult<usize, T> {
        use std::os::windows::fs::FileExt;
        let total = buf.bytes_total();
        let mut read = 0usize;
        while read < total {
            let slice =
                unsafe { std::slice::from_raw_parts_mut(buf.write_ptr().add(read), total - read) };
            match self.inner.get().seek_read(slice, offset + read as u64) {
                Ok(0) => break, // EOF
                Ok(n) => read += n,
                Err(e) => return (Err(e), buf),
            }
        }
        unsafe {
            buf.set_init(read);
        }
        (Ok(read), buf)
    }
}

/// `len` バイトのファイル全体をページキャッシュだけから読む（F-304。`preadv2(RWF_NOWAIT)` なのでワーカーの上で呼べる）。
/// ページキャッシュに無い・`RWF_NOWAIT` を受け付けない・ファイルが縮んだときは `None`（呼び出し側は offload の経路で読む）。
/// 使うのは静的配信の本体キャッシュ（`cache` feature）だけ
#[cfg(all(target_os = "linux", feature = "cache"))]
pub(crate) fn read_cached_exact(file: &std::fs::File, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let mut buf: Vec<u8> = Vec::with_capacity(len);
    let mut read = 0usize;
    while read < len {
        // SAFETY: read < len <= capacity なので書き込み先は確保済みの領域の中
        let ptr = unsafe { buf.as_mut_ptr().add(read) };
        match nowait::pread(fd, ptr, len - read, read as u64) {
            nowait::Read::Done(0) => return None,
            nowait::Read::Done(n) => read += n,
            nowait::Read::Miss | nowait::Read::Unsupported => return None,
        }
    }
    // SAFETY: 先頭 len バイトをカーネルが書いた
    unsafe { buf.set_len(len) };
    Some(buf)
}

/// `file` の先頭が `body` と同じ中身かを、ページキャッシュにある分だけで比べる（B-1220。[`read_cached_exact`] と同じく、ワーカーの
/// 上で呼べる。読み先はプールのバッファ 1 本）。短ければ違うとみなす。`None` は、ページキャッシュに無い・`RWF_NOWAIT` を受け付けない
#[cfg(all(target_os = "linux", feature = "cache"))]
pub(crate) fn same_as_cached(file: &std::fs::File, body: &[u8]) -> Option<bool> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let mut buf = crate::pool::buf_get();
    let mut rest = body;
    let same = loop {
        if rest.is_empty() {
            break Some(true);
        }
        let (at, room) = ((body.len() - rest.len()) as u64, buf.bytes_total());
        match nowait::pread(fd, buf.write_ptr(), room, at) {
            nowait::Read::Done(n) => buf.set_valid_len(n.min(rest.len())),
            nowait::Read::Miss | nowait::Read::Unsupported => break None,
        }
        let got = buf.as_valid_slice();
        if got.is_empty() || !rest.starts_with(got) {
            break Some(false);
        }
        rest = &rest[got.len()..];
    };
    crate::pool::buf_put(buf);
    same
}

/// `file` の `offset` から `len` バイトを `buf` の後ろへ読み足して返す（F-408。静的配信が大きいファイルを塊で送る）。
///
/// Linux はページキャッシュにある分を `preadv2(RWF_NOWAIT)` でワーカーの上で読み、残り（ディスクを待つ分・`RWF_NOWAIT` を
/// 受け付けないファイル）と、ほかの OS では全部を offload で読む（ワーカーの上でブロックする読み方をしない）。
/// `len` に届かずに終わったら（ファイルが縮んだ）`UnexpectedEof`
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) async fn read_chunk_at(
    file: &std::sync::Arc<std::fs::File>,
    mut buf: bytes::BytesMut,
    offset: u64,
    len: usize,
) -> io::Result<bytes::BytesMut> {
    let n = read_chunk_now(file, &mut buf, offset, len)?;
    if n == len {
        return Ok(buf);
    }
    read_chunk_offloaded(file, buf, offset + n as u64, len - n).await
}

/// [`read_chunk_at`] の、待たずに読める分。`len` までの読めた量を返す（Linux 以外では常に 0。残りは [`read_chunk_offloaded`]）
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) fn read_chunk_now(
    file: &std::fs::File,
    buf: &mut bytes::BytesMut,
    offset: u64,
    len: usize,
) -> io::Result<usize> {
    #[cfg(all(test, feature = "http3", unix))]
    if chunk_reads::all_offloaded() {
        return Ok(0);
    }
    buf.reserve(len);
    let mut done = 0;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        while done < len {
            // 空きは `reserve` した残り以上ある（`spare` の長さが足りなければここで panic する）
            let spare = &mut buf.spare_capacity_mut()[..len - done];
            match nowait::pread(
                fd,
                spare.as_mut_ptr().cast(),
                spare.len(),
                offset + done as u64,
            ) {
                nowait::Read::Done(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                nowait::Read::Done(n) => {
                    done += n;
                    // SAFETY: カーネルが空きの先頭 n バイト（n <= spare.len()）を書いた
                    unsafe { buf.set_len(buf.len() + n) };
                }
                nowait::Read::Miss | nowait::Read::Unsupported => break,
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, offset, &mut done);
    Ok(done)
}

/// [`read_chunk_at`] の、待つ読み（全部を offload のスレッドで読む）。呼んだタスクが終わりを待つ間、バッファは読みの側が持つ
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) async fn read_chunk_offloaded(
    file: &std::sync::Arc<std::fs::File>,
    mut buf: bytes::BytesMut,
    offset: u64,
    len: usize,
) -> io::Result<bytes::BytesMut> {
    #[cfg(all(test, feature = "http3", unix))]
    {
        chunk_reads::count(len);
        chunk_reads::pause().await;
    }
    let file = std::sync::Arc::clone(file);
    // バッファごと渡す（途中で要求が取り消されても、閉包が持つバッファに書くだけ）
    crate::runtime::offload::offload(move || {
        let at = buf.len();
        buf.resize(at + len, 0);
        read_exact_at_blocking(&file, &mut buf[at..], offset)?;
        Ok(buf)
    })
    .await
}

/// 試験の道具: このスレッドの塊の読みを、Linux でも全部 offload で読ませる・offload で読んだ量を数える・読みの手前で 1 回譲らせる
#[cfg(all(test, feature = "http3", unix))]
pub(crate) mod chunk_reads {
    use std::cell::Cell;

    thread_local! {
        static ALL_OFFLOADED: Cell<bool> = const { Cell::new(false) };
        static OFFLOADED: Cell<u64> = const { Cell::new(0) };
        static PAUSING: Cell<bool> = const { Cell::new(false) };
    }

    /// 在る間、このスレッドの読み（塊の offload の読みと `File::read_exact_at`）は、読む前に 1 回だけ譲る。ランタイムの無い
    /// 試験が、2 本の読みの手前で交互に進められる
    #[cfg(all(feature = "compression", feature = "cache"))]
    pub(crate) struct Pausing(());

    #[cfg(all(feature = "compression", feature = "cache"))]
    impl Pausing {
        pub(crate) fn start() -> Self {
            PAUSING.with(|p| p.set(true));
            Self(())
        }
    }

    #[cfg(all(feature = "compression", feature = "cache"))]
    impl Drop for Pausing {
        fn drop(&mut self) {
            PAUSING.with(|p| p.set(false));
        }
    }

    pub(super) async fn pause() {
        let mut pause = PAUSING.with(Cell::get);
        std::future::poll_fn(|cx| {
            if std::mem::take(&mut pause) {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(())
        })
        .await
    }

    /// 在る間、[`super::read_chunk_now`] は 1 バイトも読まない（Linux 以外・`RWF_NOWAIT` を受け付けないファイルと同じ）
    pub(crate) struct AllOffloaded(());

    impl AllOffloaded {
        pub(crate) fn start() -> Self {
            ALL_OFFLOADED.with(|a| a.set(true));
            Self(())
        }
    }

    impl Drop for AllOffloaded {
        fn drop(&mut self) {
            ALL_OFFLOADED.with(|a| a.set(false));
        }
    }

    pub(super) fn all_offloaded() -> bool {
        ALL_OFFLOADED.with(Cell::get)
    }

    pub(super) fn count(len: usize) {
        OFFLOADED.with(|n| n.set(n.get() + len as u64));
    }

    /// このスレッドが offload へ出した塊の読みの、バイト数の合計
    pub(crate) fn offloaded_bytes() -> u64 {
        OFFLOADED.with(Cell::get)
    }
}

/// `file` の `offset` から `out` を全部読む（offload のスレッドで呼ぶ）
#[cfg(all(any(feature = "http2", feature = "http3"), unix))]
fn read_exact_at_blocking(file: &std::fs::File, out: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, out, offset)
}

/// `file` の `offset` から `out` を全部読む（offload のスレッドで呼ぶ。Windows 版）
#[cfg(all(any(feature = "http2", feature = "http3"), windows))]
fn read_exact_at_blocking(file: &std::fs::File, out: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut n = 0;
    while n < out.len() {
        match file.seek_read(&mut out[n..], offset + n as u64) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// このプロセスが `RWF_NOWAIT` を使わないと決めた後か（[`read_cached_exact`] は、長さが 0 でなければ `None` を返す。長さ 0 は
/// 読まずに空を返す。B-960: 呼び出し側は、読めないと分かっている読みの支度〈兄弟を開く・バッファの確保〉をせずに offload の
/// 経路へ回る）
#[cfg(all(target_os = "linux", feature = "cache"))]
pub(crate) fn read_cached_unsupported() -> bool {
    nowait::unsupported()
}

/// 試験用: このスレッドでは `RWF_NOWAIT` を受け付けないことにする（Linux 以外はいつもワーカーの上で読まないので何もしない）
#[cfg(all(test, feature = "cache", any(feature = "http2", feature = "http3")))]
pub(crate) fn assume_nowait_unsupported() {
    #[cfg(target_os = "linux")]
    nowait::set_unsupported()
}

/// ページキャッシュにある分だけを読む `preadv2(RWF_NOWAIT)`（F-304。Linux 4.14+）
#[cfg(target_os = "linux")]
mod nowait {
    use std::io;
    use std::os::unix::io::RawFd;

    /// `<linux/fs.h>` の `RWF_NOWAIT`
    const RWF_NOWAIT: libc::c_int = 0x8;

    /// `RWF_NOWAIT` を受け付けないファイル（`FMODE_NOWAIT` を持たない overlayfs・9p 等）・`preadv2` の無いカーネル・
    /// seccomp で拒否する環境を一度でも見たか。見たら以後は従来の `pread` だけを使う（失敗する syscall を毎回足さない。
    /// 対応するファイルシステムと混在する配置では、そちらも従来の `pread` になる）
    #[cfg(not(test))]
    static UNSUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    // B-960: 試験ではスレッドごとに覚える（`/proc` を読む試験が、同じプロセスのほかの試験を offload の経路へ回さないように。
    // 受け付けないファイルへの読みは、覚えていなくても毎回 `Unsupported` になる）
    #[cfg(test)]
    thread_local! {
        static UNSUPPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(not(test))]
    #[inline]
    pub(super) fn unsupported() -> bool {
        UNSUPPORTED.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(not(test))]
    pub(super) fn set_unsupported() {
        UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn unsupported() -> bool {
        UNSUPPORTED.get()
    }

    #[cfg(test)]
    pub(super) fn set_unsupported() {
        UNSUPPORTED.set(true);
    }

    pub(super) enum Read {
        /// 読めた（0 は EOF）
        Done(usize),
        /// 先頭がページキャッシュに無い（読むにはディスクを待つ）
        Miss,
        /// ここでは決めない（呼び出し側の従来の `pread` が読み、エラーも従来どおりに返す）
        Unsupported,
    }

    /// `fd` の `offset` から `ptr..ptr+len` へ、ページキャッシュにある分だけ読む
    pub(super) fn pread(fd: RawFd, ptr: *mut u8, len: usize, offset: u64) -> Read {
        if unsupported() {
            return Read::Unsupported;
        }
        let iov = libc::iovec {
            iov_base: ptr.cast(),
            iov_len: len,
        };
        loop {
            // SAFETY: ptr..ptr+len は呼び出し側が持つ書き込み可能な領域、iov はこの呼び出しの間だけ有効なスタックの値。
            // 位置は (pos_l, pos_h) で渡す（64 ビットのカーネルは pos_l だけを使い、32 ビットは上位を pos_h から取る）
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_preadv2,
                    fd,
                    &iov as *const libc::iovec,
                    1 as libc::c_int,
                    offset as libc::c_ulong,
                    ((offset >> 16) >> 16) as libc::c_ulong,
                    RWF_NOWAIT,
                )
            };
            if ret >= 0 {
                return Read::Done(ret as usize);
            }
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::EAGAIN) => Read::Miss,
                Some(libc::EINTR) => continue,
                Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EPERM) => {
                    set_unsupported();
                    Read::Unsupported
                }
                _ => Read::Unsupported,
            };
        }
    }
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for File {
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.inner.get().as_raw_fd()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawHandle for File {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        std::os::windows::io::AsRawHandle::as_raw_handle(self.inner.get())
    }
}

/// OpenOptions
pub struct OpenOptions {
    inner: std::fs::OpenOptions,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self {
            inner: std::fs::OpenOptions::new(),
        }
    }

    pub fn read(mut self, read: bool) -> Self {
        self.inner.read(read);
        self
    }

    pub fn write(mut self, write: bool) -> Self {
        self.inner.write(write);
        self
    }

    pub fn create(mut self, create: bool) -> Self {
        self.inner.create(create);
        self
    }

    pub fn append(mut self, append: bool) -> Self {
        self.inner.append(append);
        self
    }

    /// 開く（ディスクを読み得る open なので offload で開く。ワーカーを塞がない）。
    ///
    /// B-621: 静的配信はここを使わない（ルートのハンドルの下だけを開く。`cache::root`）。以前の、パスで静的ルートを
    /// 選んで開く分岐は消した
    // 理由付き allow: 開くのは offload の中
    #[allow(clippy::disallowed_methods)]
    pub async fn open(self, path: impl AsRef<std::path::Path>) -> io::Result<File> {
        let path = path.as_ref().to_path_buf();
        let opened = crate::runtime::offload::offload(move || self.inner.open(&path)).await;
        opened.map(|inner| File {
            inner: FileInner::Owned(inner),
        })
    }
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 回の write で最大 `max_per_write` バイトしか書けないモックストリーム。
    /// B-27: write_all が short write の残りを正しいオフセットから書き続けることを検証する。
    struct ShortWriteStream {
        written: Vec<u8>,
        max_per_write: usize,
    }

    impl AsyncWriteRent for ShortWriteStream {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let len = buf.bytes_init().min(self.max_per_write);
            let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), len) };
            self.written.extend_from_slice(slice);
            (Ok(len), buf)
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_all_continues_after_short_write() {
        let mut stream = ShortWriteStream {
            written: Vec::new(),
            max_per_write: 7,
        };
        let data: Vec<u8> = (0..100u8).collect();
        let fut = stream.write_all(data.clone());
        let (result, returned) = futures::executor::block_on(fut);
        assert_eq!(result.unwrap(), 100, "write_all は全量書き込みを返す");
        assert_eq!(
            stream.written, data,
            "short write 継続でバイト列が欠落・重複しない"
        );
        assert_eq!(returned, data, "元のバッファがそのまま返却される");
    }

    #[test]
    fn write_all_single_full_write() {
        let mut stream = ShortWriteStream {
            written: Vec::new(),
            max_per_write: usize::MAX,
        };
        let data = b"hello".to_vec();
        let (result, _) = futures::executor::block_on(stream.write_all(data.clone()));
        assert_eq!(result.unwrap(), 5);
        assert_eq!(stream.written, data);
    }

    /// F-408: 塊の読みは求めた範囲をちょうど返し、前の内容の後ろへ足す。ファイルの終わりに届いたら誤り
    #[cfg(any(feature = "http2", feature = "http3"))]
    #[test]
    fn f408_read_chunk_at_returns_the_exact_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f408.bin");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, &data).unwrap();
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let file = std::sync::Arc::new(std::fs::File::open(&path).unwrap());
        let read = |buf: bytes::BytesMut, off: usize, len: usize| {
            futures::executor::block_on(read_chunk_at(&file, buf, off as u64, len))
        };
        for (off, len) in [(0, 65_536), (65_537, 65_536), (199_999, 1), (0, 200_000)] {
            let got = read(bytes::BytesMut::new(), off, len).unwrap();
            assert_eq!(&got[..], &data[off..off + len]);
        }
        let got = read(bytes::BytesMut::from(&b"head"[..]), 100, 50).unwrap();
        assert_eq!(&got[..4], b"head");
        assert_eq!(&got[4..], &data[100..150]);
        for (off, len) in [(199_999, 2), (200_000, 1), (300_000, 10)] {
            let err = read(bytes::BytesMut::new(), off, len).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
        // offload のスレッドで使う読み方
        let mut out = vec![0u8; 100];
        read_exact_at_blocking(&file, &mut out, 1234).unwrap();
        assert_eq!(out, &data[1234..1334]);
        let err = read_exact_at_blocking(&file, &mut out, 199_950).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// F-304: `read_at`・`read_exact_at` が位置・長さ・EOF を従来の `pread` と同じに扱うこと（ページキャッシュに
    /// ある分は `preadv2(RWF_NOWAIT)`、無ければ offload）。ページキャッシュを捨てた後も同じ内容を返す
    #[cfg(target_os = "linux")]
    #[test]
    fn read_at_and_read_exact_at_match_file_contents() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f304_read.bin");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        {
            // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
            #[allow(clippy::disallowed_methods)]
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(&data).unwrap();
            f.sync_all().unwrap();
        }
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let std_file = std::fs::File::open(&path).unwrap();
        let check = |file: &File| {
            for &(off, len) in &[(0usize, 4096usize), (70_000, 65_536), (199_000, 4096)] {
                let (res, buf) =
                    futures::executor::block_on(file.read_at(Vec::with_capacity(len), off as u64));
                let n = res.unwrap();
                assert!(n > 0 && n <= len);
                assert_eq!(&buf[..n], &data[off..off + n]);
            }
            let (res, buf) =
                futures::executor::block_on(file.read_exact_at(Vec::with_capacity(data.len()), 0));
            assert_eq!(res.unwrap(), data.len());
            assert_eq!(buf, data);
            // EOF を越える長さは EOF まで
            let (res, buf) =
                futures::executor::block_on(file.read_exact_at(Vec::with_capacity(8192), 196_000));
            assert_eq!(res.unwrap(), 4000);
            assert_eq!(buf, &data[196_000..]);
            // EOF の位置は 0
            let (res, _) =
                futures::executor::block_on(file.read_at(Vec::with_capacity(16), 200_000));
            assert_eq!(res.unwrap(), 0);
        };
        let shared = File::from_shared(std::sync::Arc::new(std_file.try_clone().unwrap()));
        check(&shared);
        // ページキャッシュを捨てる（書き戻し済みのページは特権なしで捨てられる）。対応するファイルシステムでは
        // RWF_NOWAIT が EAGAIN になり、offload の経路で読む
        // SAFETY: 開いている fd への助言だけ
        unsafe {
            libc::posix_fadvise(std_file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        let owned = File {
            inner: FileInner::Owned(std_file),
        };
        check(&owned);
    }

    /// F-304: offload の読み取りは呼び出し側のバッファへ書かず、`exact` なら EOF まで・そうでなければ 1 回だけ読む
    #[cfg(target_os = "linux")]
    #[test]
    fn read_offloaded_reads_requested_range() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f304_offload.bin");
        let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        // 理由付き allow: テストのフィクスチャ（ホットパス外）
        #[allow(clippy::disallowed_methods)]
        let file = File {
            inner: FileInner::Owned(std::fs::File::open(&path).unwrap()),
        };
        let got = futures::executor::block_on(file.read_offloaded(1000, 5000, true)).unwrap();
        assert_eq!(got, &data[1000..6000]);
        let got = futures::executor::block_on(file.read_offloaded(9000, 5000, true)).unwrap();
        assert_eq!(got, &data[9000..]);
        let got = futures::executor::block_on(file.read_offloaded(2000, 100, false)).unwrap();
        assert_eq!(got, &data[2000..2100]);
        let got = futures::executor::block_on(file.read_offloaded(10_000, 100, true)).unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn write_all_zero_write_is_error() {
        let mut stream = ShortWriteStream {
            written: Vec::new(),
            max_per_write: 0,
        };
        let data = b"x".to_vec();
        let (result, _) = futures::executor::block_on(stream.write_all(data));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
    }
}
