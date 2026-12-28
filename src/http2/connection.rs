//! # HTTP/2 コネクション管理 (RFC 7540)
//!
//! HTTP/2 コネクションの確立、フレーム処理、ストリーム管理を行います。
//! veil の独自ランタイム（`src/runtime/`）と統合して動作します。

use std::io;

use bytes::Bytes;

use crate::runtime::buf::OffsetBufMut;
use crate::runtime::io::{AsyncReadRent, AsyncWriteRentExt};

use crate::http2::error::{Http2Error, Http2ErrorCode, Http2Result};
use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder, FrameFlags, FrameHeader, FrameType};
use crate::http2::hpack::{HpackDecoder, HpackEncoder};
use crate::http2::settings::{defaults, Http2Settings};
use crate::http2::stream::{Stream, StreamManager, StreamState};

/// HTTP/2 コネクションプリフェース
pub const CONNECTION_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// 接続の受信ウィンドウに使う値: 設定の値を 65,535〜2^31-1 に丸める（B-926）
pub(crate) fn effective_connection_window(configured: u32) -> u32 {
    configured.clamp(defaults::CONNECTION_WINDOW_SIZE, i32::MAX as u32)
}

/// HTTP/2 コネクション (サーバー側)
/// CONNECT の要求（RFC 9113 §8.5）を受け付けるか（メッシュのデータプレーンだけが立てる。F-224）。
#[cfg(feature = "mesh")]
pub static ALLOW_CONNECT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 試験が [`ALLOW_CONNECT`]（プロセス全体の印）を決めて持つ間、同じ印を見るほかの試験を待たせる。捨てると既定（受けない）へ戻す
#[cfg(all(test, feature = "mesh"))]
pub(crate) struct AllowConnectForTest {
    _one_at_a_time: std::sync::MutexGuard<'static, ()>,
}

#[cfg(all(test, feature = "mesh"))]
impl AllowConnectForTest {
    pub(crate) fn set(on: bool) -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ALLOW_CONNECT.store(on, std::sync::atomic::Ordering::Relaxed);
        Self {
            _one_at_a_time: guard,
        }
    }
}

#[cfg(all(test, feature = "mesh"))]
impl Drop for AllowConnectForTest {
    fn drop(&mut self) {
        ALLOW_CONNECT.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

pub struct Http2Connection<S> {
    /// TLS ストリーム
    stream: S,
    /// ローカル設定 (サーバー)
    local_settings: Http2Settings,
    /// リモート設定 (クライアント)
    remote_settings: Http2Settings,
    /// ストリームマネージャー
    streams: StreamManager,
    /// HPACK デコーダ
    hpack_decoder: HpackDecoder,
    /// HPACK エンコーダ
    hpack_encoder: HpackEncoder,
    /// フレームエンコーダ
    frame_encoder: FrameEncoder,
    /// フレームデコーダ
    frame_decoder: FrameDecoder,
    /// コネクションレベル送信ウィンドウ
    conn_send_window: i32,
    /// コネクションレベル受信ウィンドウ
    conn_recv_window: i32,
    /// 受け取った要求の本文のうち、まだ受け手へ渡していないバイト数（全ストリームの合計。B-1038）。
    /// 返せるクレジットは「目標 − 残り − この値」で決まる（渡した分を別に数えない）
    recv_held: i32,
    /// 尽きていた接続の受信ウィンドウを、最後に開けた時刻（B-1038）。ウィンドウを待っていたストリームの受信の止まりは、
    /// ここから数える（[`StreamManager::collect_stalled_receiving`]）
    ///
    /// 接続に 1 つなので、接続のウィンドウが 65,535 に近い設定では、速い本文 1 本が進むだけでこの時刻が進み、止まったほかの
    /// ストリームの打ち切りが延び得る。既定（10 MiB）で尽きるのは、溜まりがウィンドウの近くまで在る時だけ。
    conn_window_reopened: std::time::Instant,
    /// GOAWAY 送信済みフラグ
    goaway_sent: bool,
    /// 接続を終えるために処理せず断った最初のストリーム（0 = 無い。[`Self::refuse_from`]）
    #[cfg(feature = "mesh")]
    refused_from: u32,
    /// 送った GOAWAY が、断りの NO_ERROR だけ（真の間は、接続のエラーの GOAWAY をもう 1 回だけ送れる）
    #[cfg(feature = "mesh")]
    refusal_goaway: bool,
    /// GOAWAY 受信済みフラグ
    goaway_received: bool,
    /// GOAWAY で受信した last_stream_id (RFC 7540 Section 6.8)
    goaway_last_stream_id: Option<u32>,
    /// SETTINGS ACK 待ち
    settings_ack_pending: bool,
    /// 読み込みバッファ
    read_buf: Vec<u8>,
    /// バッファ内の有効データ開始位置
    buf_start: usize,
    /// バッファ内の有効データ終了位置
    buf_end: usize,

    // ====================
    // DoS 対策用状態
    // ====================
    /// RST_STREAM カウンター (Rapid Reset 対策)
    rst_stream_count: u32,
    /// RST_STREAM ウィンドウ開始時刻
    rst_stream_window_start: std::time::Instant,

    /// 制御フレームカウンター (Control Frame Flooding 対策)
    control_frame_count: u32,
    /// 制御フレームウィンドウ開始時刻
    control_frame_window_start: std::time::Instant,

    /// 現在のストリームの CONTINUATION カウンター
    continuation_count: u32,

    /// 送信フレーム連結バッファ（送信ホットパス最適化）
    ///
    /// 1 レスポンス分の HEADERS/DATA/トレイラーを連結し、io_uring への書き込みを
    /// 1 回にまとめる再利用バッファ。呼び出し境界では常に空（`flush_write_buf` 済み）。
    /// 接続をまたいでスレッドローカルプールで再利用する（F-73 続き）。
    write_buf: Vec<u8>,

    /// FreeBSD の平文 h2c のゼロコピーの送出（v0.8.0）: ソケットの fd（`enable_zero_copy` で設定）
    #[cfg(all(target_os = "freebsd", feature = "cache"))]
    zc_sock: Option<std::os::unix::io::RawFd>,
    /// `write_buf` のどの位置に、どの共有メモリの範囲を `sendfile(2)` で差し込むか（位置の昇順）。
    /// 各要素のフレームのヘッダは `write_buf` に積んである（本体だけを差し込む）。
    #[cfg(all(target_os = "freebsd", feature = "cache"))]
    zc_segs: Vec<ZcSeg>,
    /// `zc_segs` の本体の合計（フラッシュの閾値に数える）
    #[cfg(all(target_os = "freebsd", feature = "cache"))]
    zc_bytes: usize,

    /// ソケットへの書き込みの止まりの見張り（[`watch_write`]。B-487）。最初に書き込みが待たされたときに張る
    write_watch: Option<crate::runtime::time::Sleep>,
    /// 書き終えた回数（見張りを張った時点の値 `write_watch_mark` と比べる）
    writes_done: u32,
    write_watch_mark: u32,
}

/// 共有メモリの範囲（`write_buf` の `at` の位置に差し込む DATA の本体）
#[cfg(all(target_os = "freebsd", feature = "cache"))]
struct ZcSeg {
    at: usize,
    fd: std::os::unix::io::RawFd,
    off: u64,
    len: usize,
    /// 送り終えるまで共有メモリの領域（と fd）を生かしておく
    _hold: Bytes,
}

/// `TCP_NOPUSH` を切り替える（失敗は無視する。ゼロコピーの送出の間だけ立てる）
#[cfg(all(target_os = "freebsd", feature = "cache"))]
fn set_tcp_nopush(fd: std::os::unix::io::RawFd, on: bool) {
    let v: libc::c_int = on as libc::c_int;
    // SAFETY: fd は接続のソケット（Http2Connection が生きている間は閉じない）。v は生存する c_int。
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NOPUSH,
            &v as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// この大きさ以上の DATA の本体だけをゼロコピーで送る（小さいとコピーの方が安い）
#[cfg(all(target_os = "freebsd", feature = "cache"))]
const ZC_MIN_CHUNK: usize = 4096;

/// 書き込みが止まったら接続を閉じるまでの時間（HTTP/1.1 の応答の書き込みの時間切れと同じ。B-487）
const WRITE_STALL_TIMEOUT: std::time::Duration = crate::pool::WRITE_TIMEOUT;

/// 書き込みの止まりで閉じるときのエラー（呼び出し側は `TimedOut` を相手の都合として debug! で記録する）
fn write_stalled() -> Http2Error {
    Http2Error::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "HTTP/2 write stalled",
    ))
}

/// ソケットへの書き込み `fut` を、止まりの見張り `watch` を見ながら待つ（B-487）。見張りが満了した時点で、張ってから
/// 書き込みが 1 回も終わっていなければ（`*mark == done`）`None`（時間切れ。呼び出し側は接続を閉じる）。終わって
/// いれば張り直す。止まった書き込みは `WRITE_STALL_TIMEOUT` からその 2 倍までの間に切れる。
///
/// 費用は書き込みが待たされたときだけ: その場で終わる書き込み（reactor の大半）は見張りに触れない。待たされた
/// 書き込み（io_uring では毎回）は見張りを 1 回 poll するだけで、タイマーを張るのは接続で最初の 1 回と、満了の後の
/// 最初の 1 回（HTTP/1.1 の `timeout(WRITE_TIMEOUT, ..)` のように書き込みごとにタイマーを張らない。
/// `flush_write_buf` はメインループの周回ごとに呼ばれる）。
async fn watch_write<F: std::future::Future>(
    fut: F,
    watch: &mut Option<crate::runtime::time::Sleep>,
    mark: &mut u32,
    done: u32,
) -> Option<F::Output> {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;

    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(move |cx| {
        if let Poll::Ready(out) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(out));
        }
        let w = watch.get_or_insert_with(|| {
            *mark = done;
            crate::runtime::time::sleep(WRITE_STALL_TIMEOUT)
        });
        // 毎回 poll して待ち手（このタスク）を登録し直す（満了の通知を取りこぼさない）
        if Pin::new(&mut *w).poll(cx).is_ready() {
            if *mark == done {
                *watch = None;
                return Poll::Ready(None);
            }
            *mark = done;
            *w = crate::runtime::time::sleep(WRITE_STALL_TIMEOUT);
            let _ = Pin::new(&mut *w).poll(cx);
        }
        Poll::Pending
    })
    .await
}

// ====================
// コネクション読み込みバッファのスレッドローカル再利用プール（F-34）
// ====================
// HTTP/2 コネクションは 64KB の読み込みバッファを 1 本確保する。同時接続数が多いと
// 接続ごとの malloc/free が増えるため、スレッドローカルなフリーリストで再利用して
// 確保・解放コストを排除する（thread-per-core 設計のためロック不要）。

const H2_READ_BUF_SIZE: usize = 65536;
/// プールに保持する最大本数（過剰なメモリ保持を防ぐ。B-101 で 256 → 64 = 4MB/スレッド）
const H2_READ_BUF_POOL_MAX: usize = 64;
/// これを超える肥大化バッファはプールに戻さず解放する（1MB）
const H2_READ_BUF_RETAIN_MAX: usize = 1 << 20;

/// 送信連結バッファの途中フラッシュ閾値（128KB）。
///
/// 大きなボディのストリーミング時に連結バッファが無制限に肥大化しないよう、
/// この閾値を超えたら 1 回書き込んでバッファを空にする。小〜中サイズのレスポンスは
/// 閾値未満のため HEADERS + 全 DATA が 1 回の書き込みにまとまる。
const WRITE_BUF_FLUSH_THRESHOLD: usize = 128 * 1024;

/// 大きい静的配信の 1 単位（256 KiB）と、その DATA フレームの見出し（最小の上限 16 KiB ずつで 16 個）。静的配信の本文は、送信
/// バッファをこれより太らせない（[`Http2Connection::reserve_unit`]）
pub(crate) const UNIT_FRAMES_MAX: usize = 256 * 1024 + 16 * FrameHeader::SIZE;

thread_local! {
    static H2_READ_BUF_POOL: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// プールから読み込みバッファを取得する（無ければ新規確保）。`len` は `H2_READ_BUF_SIZE`。
fn acquire_h2_read_buf() -> Vec<u8> {
    let mut buf = H2_READ_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_default();
    buf.clear();
    buf.resize(H2_READ_BUF_SIZE, 0);
    buf
}

/// 読み込みバッファをプールへ返却して次の接続で再利用する。空/肥大バッファは戻さない。
fn release_h2_read_buf(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap == 0 || cap > H2_READ_BUF_RETAIN_MAX {
        return;
    }
    buf.clear();
    // B-729: 接続の drop から呼ばれ、接続はスレッドの終わりの破棄の中で落とされることがある（タスクの列・プールに
    // 残った接続）。プールが先に破棄されていたら返さずに解放する（閉包ごと `buf` が落ちる）
    let _ = H2_READ_BUF_POOL.try_with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < H2_READ_BUF_POOL_MAX {
            pool.push(buf);
        }
    });
}

// ====================
// 送信連結バッファのスレッドローカル再利用プール（F-73 続き）
// ====================
// 送信ホットパスの HEADERS/DATA/トレイラー連結バッファを接続をまたいで再利用し、
// 接続ごとの確保・解放コストを排除する（thread-per-core 設計のためロック不要）。

thread_local! {
    static H2_WRITE_BUF_POOL: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// プールから送信連結バッファを取得する（無ければ新規確保・空）。
fn acquire_h2_write_buf() -> Vec<u8> {
    let mut buf = H2_WRITE_BUF_POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_default();
    buf.clear();
    buf
}

/// 送信連結バッファをプールへ返却する。空/肥大バッファは戻さない。
fn release_h2_write_buf(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap == 0 || cap > H2_READ_BUF_RETAIN_MAX {
        return;
    }
    buf.clear();
    // B-729: 接続の drop から呼ばれ、接続はスレッドの終わりの破棄の中で落とされることがある（タスクの列・プールに
    // 残った接続）。プールが先に破棄されていたら返さずに解放する（閉包ごと `buf` が落ちる）
    let _ = H2_WRITE_BUF_POOL.try_with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < H2_READ_BUF_POOL_MAX {
            pool.push(buf);
        }
    });
}

/// [`Http2Connection::close_with_goaway`] の読み捨ての量の上限
const MAX_DRAIN: usize = 64 * 1024;

/// 閉じる前の読み捨て（EOF・読み取りの失敗・`max` バイトのどれかで終わる。時間の上限は呼び出し側）。
/// 毎回 `buf` の先頭から上書きし、終わったら返す
async fn discard_input<R: AsyncReadRent>(input: &mut R, mut buf: Vec<u8>, max: usize) -> Vec<u8> {
    let mut drained = 0usize;
    while drained < max {
        let (result, view) = input.read(OffsetBufMut::new(buf, 0)).await;
        buf = view.into_inner();
        match result {
            Ok(n) if n > 0 => drained += n,
            _ => break,
        }
    }
    buf
}

impl<S> Drop for Http2Connection<S> {
    fn drop(&mut self) {
        // 接続終了時に読み込みバッファをプールへ返却（再利用）。fill_read_buf の最中に
        // drop された場合は read_buf が空（take 済み）のため pool には戻らない。
        release_h2_read_buf(std::mem::take(&mut self.read_buf));
        // 送信連結バッファも同様にプールへ返却する。
        release_h2_write_buf(std::mem::take(&mut self.write_buf));
    }
}

impl<S> Http2Connection<S>
where
    S: AsyncReadRent + AsyncWriteRentExt + Unpin,
{
    /// 新しいコネクションを作成
    pub fn new(stream: S, settings: Http2Settings) -> Self {
        Self::new_with_initial_buffer(stream, settings, Vec::new())
    }

    /// 初期バッファデータ付きでコネクションを作成
    ///
    /// プロトコル検出で既に読み込んだデータがある場合に使用します。
    /// これにより、不要な再読み込みを回避できます。
    pub fn new_with_initial_buffer(
        stream: S,
        settings: Http2Settings,
        initial_data: Vec<u8>,
    ) -> Self {
        let mut hpack_decoder = HpackDecoder::new(settings.header_table_size as usize);
        // B-482: 復号したヘッダリストの上限は広告する SETTINGS_MAX_HEADER_LIST_SIZE（`[http2] max_header_list_size`）。
        // 以前はデコーダの既定の 16 KB のままで、広告した 64 KB より手前で接続ごと COMPRESSION_ERROR にしていた
        // （HTTP/3 は `max_field_section_size` まで受けて、veil の上限を超えた要求を 431 で断る）
        hpack_decoder.set_max_header_list_size(settings.max_header_list_size as usize);
        let hpack_encoder = HpackEncoder::new(settings.header_table_size as usize);
        let frame_encoder = FrameEncoder::new(settings.max_frame_size);
        let frame_decoder = FrameDecoder::new(settings.max_frame_size);
        let streams = StreamManager::new(
            settings.max_concurrent_streams,
            settings.initial_window_size as i32,
        );

        // コネクションウィンドウサイズを設定から取得。
        // B-926: 接続のウィンドウは SETTINGS で縮められない（RFC 9113 §6.9.2。相手は 65,535 まで送ってよい）ので下限は
        // 65,535、上限は 2^31-1（§6.9.1）。補充（DATA の受信ごと）はこの丸めた値を目標にする
        let mut settings = settings;
        settings.connection_window_size =
            effective_connection_window(settings.connection_window_size);
        let conn_window = settings.connection_window_size as i32;

        // DoS 対策用のタイムスタンプを初期化
        let now = std::time::Instant::now();

        // 初期バッファを準備（スレッドローカルプールから再利用、F-34）
        let mut read_buf = acquire_h2_read_buf();
        let buf_end = if !initial_data.is_empty() {
            let len = initial_data.len().min(65536);
            read_buf[..len].copy_from_slice(&initial_data[..len]);
            len
        } else {
            0
        };

        Self {
            stream,
            local_settings: settings,
            remote_settings: Http2Settings::default(),
            streams,
            hpack_decoder,
            hpack_encoder,
            frame_encoder,
            frame_decoder,
            conn_send_window: 65535, // RFC 7540 initial window size
            conn_recv_window: conn_window,
            recv_held: 0,
            conn_window_reopened: now,
            goaway_sent: false,
            #[cfg(feature = "mesh")]
            refused_from: 0,
            #[cfg(feature = "mesh")]
            refusal_goaway: false,
            goaway_received: false,
            goaway_last_stream_id: None,
            settings_ack_pending: false,
            read_buf,
            buf_start: 0,
            buf_end,
            // DoS 対策
            rst_stream_count: 0,
            rst_stream_window_start: now,
            control_frame_count: 0,
            control_frame_window_start: now,
            continuation_count: 0,
            write_buf: acquire_h2_write_buf(),
            #[cfg(all(target_os = "freebsd", feature = "cache"))]
            zc_sock: None,
            #[cfg(all(target_os = "freebsd", feature = "cache"))]
            zc_segs: Vec::new(),
            #[cfg(all(target_os = "freebsd", feature = "cache"))]
            zc_bytes: 0,
            write_watch: None,
            writes_done: 0,
            write_watch_mark: 0,
        }
    }

    /// FreeBSD の平文 h2c で、静的コンテンツキャッシュ（共有メモリ）の DATA を `sendfile(2)` で送る。
    ///
    /// **平文の接続だけで呼ぶこと**（TLS の接続で呼ぶと本体を暗号化せずに送る）。呼び出し側は h2c の
    /// 平文のリスナー（`handle_h2c_connection`）だけ。
    #[cfg(all(target_os = "freebsd", feature = "cache"))]
    pub fn enable_zero_copy(&mut self, sock_fd: std::os::unix::io::RawFd) {
        self.zc_sock = Some(sock_fd);
    }

    /// HTTP/2 ハンドシェイクを実行
    ///
    /// 1. クライアントプリフェースを受信
    /// 2. サーバー SETTINGS を送信
    /// 3. コネクションウィンドウを拡張 (必要な場合)
    /// 4. クライアント SETTINGS を受信して ACK (run() ループで処理)
    pub async fn handshake(&mut self) -> Http2Result<()> {
        // 1. クライアントプリフェースを受信
        if let Err(e) = self.expect_preface().await {
            if matches!(e, Http2Error::InvalidPreface) {
                self.reject_invalid_preface().await;
            }
            return Err(e);
        }

        // 2. サーバー SETTINGS を送信
        self.send_settings().await?;

        // 3. コネクションウィンドウを拡張
        // RFC 7540: デフォルトの 65535 から設定値まで拡張
        let target_window = self.local_settings.connection_window_size as i32;
        let default_window = defaults::CONNECTION_WINDOW_SIZE as i32;
        if target_window > default_window {
            let increment = (target_window - default_window) as u32;
            let frame = self.frame_encoder.encode_window_update(0, increment);
            self.write_all(frame).await?;
        }

        Ok(())
    }

    /// クライアントプリフェースを確認
    async fn expect_preface(&mut self) -> Http2Result<()> {
        let preface_len = CONNECTION_PREFACE.len();

        // プリフェースを読み込む（初期バッファに既にある場合は再読み込み不要）
        while self.buf_end - self.buf_start < preface_len {
            self.fill_read_buf().await?;
        }

        // プリフェースを確認
        let received = &self.read_buf[self.buf_start..self.buf_start + preface_len];
        if received != CONNECTION_PREFACE {
            ftlog::error!("Invalid preface received: {:?}", received);
            return Err(Http2Error::InvalidPreface);
        }

        self.buf_start += preface_len;
        Ok(())
    }

    /// 不正なプリフェースを受けた接続を閉じる（エラー経路のみ）。
    ///
    /// RFC 9113 §3.4: 不正なプリフェースは PROTOCOL_ERROR のコネクションエラー。
    /// GOAWAY を送ってから送信側を閉じ、相手が閉じるまで（時間・量の上限付きで）読み捨てる。
    /// 未読データを残したまま close すると TCP は FIN ではなく RST を送り、相手が GOAWAY を
    /// 読む前に捨てられ得る（h2spec 3.5/2 が h2c で「connection reset by peer」になった）。
    async fn reject_invalid_preface(&mut self) {
        self.close_with_goaway(Http2ErrorCode::ProtocolError, b"invalid connection preface")
            .await;
    }

    /// GOAWAY を送って接続を閉じる（未読データで RST にならないよう、送信側を閉じてから
    /// 時間・量の上限付きで読み捨てる。B-102）。アイドルタイムアウト・graceful shutdown
    /// （B-119 / F-187）と不正なプリフェースの拒否で使う。
    ///
    /// 受信をユーザー空間の rustls が復号する接続は、復号せずに生のソケットを読み捨てる（B-687。close_notify を送った後の
    /// rustls へ受信を渡さない。HTTP/1.1 の `lingering_drain_before_close` と同じ）。平文と kTLS はストリームの `read`。
    /// ただし平文の h2c の `TcpStream` は `shutdown` が受信側も閉じる（`SHUT_RDWR`）ので、送信側だけを閉じるのは TLS の接続
    pub async fn close_with_goaway(&mut self, error_code: Http2ErrorCode, debug_data: &[u8]) {
        const LINGER: std::time::Duration = std::time::Duration::from_millis(500);
        let _ = self.send_goaway(error_code, debug_data).await;
        let _ = self.stream.shutdown().await;
        // この接続の読み込みはもう終わり: 読み込みバッファを読み捨てに使う（期限で打ち切った読み取りのバッファは戻らない）
        let buf = std::mem::take(&mut self.read_buf);
        self.buf_start = 0;
        self.buf_end = 0;
        if let Ok(buf) = crate::runtime::time::timeout(LINGER, async {
            match self.stream.socket_under_user_space_tls() {
                Some(socket) => discard_input(socket, buf, MAX_DRAIN).await,
                None => discard_input(&mut self.stream, buf, MAX_DRAIN).await,
            }
        })
        .await
        {
            self.read_buf = buf;
        }
    }

    /// 応答を送り終えた直後の接続を閉じる: GOAWAY を送り（まだなら）、相手が閉じるのを待ってから閉じる。GOAWAY を受けた
    /// クライアントは、残りの応答を読み終えて自分で閉じる。閉じなければ、待つのは `GRACE` まで
    // B-1251: すぐ閉じると、応答を読んでいる途中の相手が送る WINDOW_UPDATE に RST を返し、送信バッファに残る応答を失わせる
    #[cfg(feature = "mesh")]
    pub(crate) async fn retire(&mut self) {
        const GRACE: std::time::Duration = std::time::Duration::from_secs(5);
        let _ = self.send_goaway(Http2ErrorCode::NoError, b"").await;
        let buf = std::mem::take(&mut self.read_buf);
        self.buf_start = 0;
        self.buf_end = 0;
        if let Ok(buf) = crate::runtime::time::timeout(GRACE, async {
            match self.stream.socket_under_user_space_tls() {
                Some(socket) => discard_input(socket, buf, usize::MAX).await,
                None => discard_input(&mut self.stream, buf, usize::MAX).await,
            }
        })
        .await
        {
            self.read_buf = buf;
        }
        // B-1251: 期限で打ち切った読み取りのバッファは戻らない。空のままだと、続く読み捨てが長さ 0 の読み取りを終わりと見なして
        // すぐ閉じる
        if self.read_buf.capacity() == 0 {
            self.read_buf = acquire_h2_read_buf();
        }
        self.close_with_goaway(Http2ErrorCode::NoError, b"").await;
    }

    /// SETTINGS フレームを送信
    async fn send_settings(&mut self) -> Http2Result<()> {
        let settings_payload = self.local_settings.encode();
        let settings: Vec<(u16, u32)> = settings_payload
            .chunks(6)
            .map(|c| {
                let id = u16::from_be_bytes([c[0], c[1]]);
                let val = u32::from_be_bytes([c[2], c[3], c[4], c[5]]);
                (id, val)
            })
            .collect();

        let frame = self.frame_encoder.encode_settings(&settings, false);
        self.write_all(frame).await?;
        self.settings_ack_pending = true;

        Ok(())
    }

    /// フレームを読み込み（外部からアクセス可能）
    ///
    /// HTTP/2 フレームを1つ読み込んでデコードします。
    /// コネクションがクローズされた場合は ConnectionClosed エラーを返します。
    ///
    /// F-116: 同期パース（[`try_read_frame_buffered`](Self::try_read_frame_buffered)）と
    /// 1 回読み込み（[`fill_read_buf`](Self::fill_read_buf)）の合成として再構成した。
    /// ハンドシェイク等の既存呼び出しの挙動は従来と同一。
    pub async fn read_frame(&mut self) -> Http2Result<Frame> {
        loop {
            if let Some(frame) = self.try_read_frame_buffered()? {
                return Ok(frame);
            }
            self.fill_read_buf().await?;
        }
    }

    /// 読み込みバッファ内のデータから完全フレームを 1 つ同期パースする（await しない）。
    ///
    /// `read_buf[buf_start..buf_end]` にフレームヘッダー（9 バイト）+ ペイロード全量が
    /// 揃っていればデコードして `Ok(Some(frame))` を返し、足りなければ I/O を発行せず
    /// `Ok(None)` を返す（呼び出し側が [`fill_read_buf`](Self::fill_read_buf) で追加読み込み
    /// してから再試行する）。HTTP/2 多重化メインループ（F-116）は本 API で「バッファに
    /// 溜まった複数フレームを I/O なしで連続処理」する。
    pub fn try_read_frame_buffered(&mut self) -> Http2Result<Option<Frame>> {
        // フレームヘッダー (9 bytes) が未達なら不完全
        if self.buf_end - self.buf_start < FrameHeader::SIZE {
            return Ok(None);
        }

        // ヘッダーをデコード
        let header = self
            .frame_decoder
            .decode_header(&self.read_buf[self.buf_start..])?;
        let total_len = FrameHeader::SIZE + header.length as usize;

        // ペイロードが未達なら不完全
        if self.buf_end - self.buf_start < total_len {
            return Ok(None);
        }

        // フレームをデコード (安全なスライスアクセス)
        let payload_start = self.buf_start + FrameHeader::SIZE;
        let payload_end = self.buf_start + total_len;

        // バッファ境界チェック
        if payload_end > self.buf_end || payload_end > self.read_buf.len() {
            return Err(Http2Error::InvalidFrame(format!(
                "Buffer underflow: expected {} bytes, available {}",
                total_len,
                self.buf_end - self.buf_start
            )));
        }

        let payload = &self.read_buf[payload_start..payload_end];
        let frame = self.frame_decoder.decode(&header, payload)?;

        self.buf_start += total_len;

        // バッファをコンパクト化
        if self.buf_start > 32768 {
            self.compact_buffer();
        }

        Ok(Some(frame))
    }

    /// 読み込みバッファの次のフレームが `stream_id` の END_STREAM 付き DATA で、全量が届いているか（F-298）。
    ///
    /// HEADERS の直後に本文の全量が見えている要求（unary の gRPC 等）を、本文を流すチャネルなしで処理する判定に
    /// 使う。バッファを消費しない。壊れたフレームは false（続きの [`try_read_frame_buffered`](Self::try_read_frame_buffered)
    /// がエラーにする）。
    pub fn next_buffered_frame_ends_stream(&self, stream_id: u32) -> bool {
        let buf = &self.read_buf[self.buf_start..self.buf_end];
        let Ok(header) = self.frame_decoder.decode_header(buf) else {
            return false;
        };
        header.frame_type == FrameType::Data as u8
            && header.stream_id == stream_id
            && header.flags & FrameFlags::END_STREAM != 0
            && buf.len() >= FrameHeader::SIZE + header.length as usize
    }

    /// 追加データを読み込みバッファへ 1 回だけ読み込む（読み込んだバイト数を返す）。
    ///
    /// `stream.read` をちょうど 1 回発行する。0 バイト（EOF）は従来どおり
    /// `ConnectionClosed` エラー。バッファ不足時のコンパクト化・拡張（最大フレームサイズ +
    /// ヘッダー + マージン）は従来の `read_more` と同一。
    pub async fn fill_read_buf(&mut self) -> Http2Result<usize> {
        let view = self.begin_fill();
        let (result, view) = self.stream.read(view).await;
        self.end_fill(result, view)
    }

    /// ソケットの可読を見た後の [`fill_read_buf`](Self::fill_read_buf)（B-769）。ユーザー空間の TLS の接続で、届いたのが平文の
    /// 出ないレコード（KeyUpdate 等）だけなら、次の可読を待たずに `WouldBlock` の誤りを返す（接続のループは、応答の送信・
    /// 通知・期限も見る待ちへ戻る）。平文・kTLS の接続では `fill_read_buf` と同じ。
    pub async fn fill_read_buf_ready(&mut self) -> Http2Result<usize> {
        let view = self.begin_fill();
        let (result, view) = self.stream.read_ready(view).await;
        self.end_fill(result, view)
    }

    /// 中の接続のとおり（ユーザー空間の TLS だけが `true`。B-769）
    #[inline]
    pub(crate) fn reads_may_complete_inline(&self) -> bool {
        self.stream.reads_may_complete_inline()
    }

    /// 読み込み先のビュー（バッファの末尾 `buf_end` 以降）を用意する
    #[inline]
    fn begin_fill(&mut self) -> OffsetBufMut {
        // バッファが不足している場合は拡張
        if self.buf_end >= self.read_buf.len() {
            if self.buf_start > 0 {
                self.compact_buffer();
            } else {
                // バッファを拡張 - 最大フレームサイズ + ヘッダー + マージンを確保
                let min_capacity =
                    self.frame_decoder.max_frame_size() as usize + FrameHeader::SIZE + 1024;
                let new_capacity = std::cmp::max(self.read_buf.len() * 2, min_capacity);
                self.read_buf.resize(new_capacity, 0);
            }
        }

        // 読み込み用のビューを準備 (バッファの末尾 buf_end 以降に読み込む)。
        //
        // F-157: 従来は `split_off` で buf_end 以降を新しいバッファへ確保・コピーして
        // 渡し、読み込み完了後に `extend_from_slice` で結合し直しており、read のたびに
        // malloc + memcpy が発生していた。`OffsetBufMut` は `Vec<u8>` の所有権を
        // そのまま保持しつつ offset 位置から書き込ませるビューのため、そのコピーを
        // 完全に排除できる。
        let full_buf = std::mem::take(&mut self.read_buf);
        OffsetBufMut::new(full_buf, self.buf_end)
    }

    /// 読み込みの結果を読み込みバッファへ反映する
    #[inline]
    fn end_fill(
        &mut self,
        result: std::io::Result<usize>,
        view: OffsetBufMut,
    ) -> Http2Result<usize> {
        match result {
            Ok(0) => {
                self.read_buf = view.into_inner();
                Err(Http2Error::ConnectionClosed)
            }
            Ok(n) => {
                // 実際に読み込んだのは n バイトのみ。IoBufMut::set_init が grow-only
                // のため（compact 後の残留データを含み）バッファの len は n より大きく
                // なり得るが、有効データ長は buf_end += n で管理する（さもないと残留
                // バイトを取り込みフレーム解析が壊れて "Frame too large" になる）。
                self.read_buf = view.into_inner();
                self.buf_end += n;
                Ok(n)
            }
            Err(e) => {
                self.read_buf = view.into_inner();
                Err(Http2Error::Io(e))
            }
        }
    }

    /// バッファをコンパクト化
    fn compact_buffer(&mut self) {
        if self.buf_start > 0 {
            let remaining = self.buf_end - self.buf_start;
            self.read_buf.copy_within(self.buf_start..self.buf_end, 0);
            self.buf_start = 0;
            self.buf_end = remaining;
        }
    }

    /// データを送信（所有バッファを io_uring stream へ直接委譲）
    ///
    /// runtime の `write_all`（`AsyncWriteRentExt`）は所有バッファ（`IoBuf`）を取り
    /// 完了時に返す。フレームエンコード結果の `Vec<u8>` をそのままムーブで渡すことで、
    /// 従来の per-frame `data[..].to_vec()` に由来するアロケーション + 全コピーを排除する
    /// （HTTP/2 送信ホットパス最適化）。runtime の write_all は short write を内部で
    /// 継続する（B-27）ため、`Ok` は常に完全書き込みを意味する。
    async fn write_all(&mut self, buf: Vec<u8>) -> Http2Result<()> {
        // 呼び出し境界では write_buf は空である不変条件（各送信 API は復帰前に flush する）。
        // 直接 write_all する制御フレーム等が連結バッファを追い越して順序が壊れないよう保証する。
        debug_assert!(
            self.write_buf.is_empty(),
            "write_all called with pending coalesced write_buf"
        );
        let returned = self.write_all_raw(buf).await?;
        // 所有バッファの容量を再利用のため回収（write_buf が空のときのみ）。
        if self.write_buf.is_empty() && returned.capacity() > self.write_buf.capacity() {
            self.write_buf = returned;
            self.write_buf.clear();
        }
        Ok(())
    }

    /// 所有バッファを io_uring stream へ書き込み、完了後にバッファを返す（容量再利用用）。
    ///
    /// runtime の write_all は「全書き込み or WriteZero」のため、`Ok` は常に完全書き込みを
    /// 意味する。`WouldBlock` のみ同一バッファで再試行する。
    async fn write_all_raw(&mut self, mut buf: Vec<u8>) -> Http2Result<Vec<u8>> {
        loop {
            // B-487: 読まないクライアントで書き込みが止まったら接続を閉じる（HTTP/1.1 の `WRITE_TIMEOUT` と同じ）
            let Some((result, returned)) = watch_write(
                self.stream.write_all(buf),
                &mut self.write_watch,
                &mut self.write_watch_mark,
                self.writes_done,
            )
            .await
            else {
                return Err(write_stalled());
            };
            match result {
                Ok(_) => {
                    self.writes_done = self.writes_done.wrapping_add(1);
                    return Ok(returned);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    buf = returned;
                    continue;
                }
                Err(e) => return Err(Http2Error::Io(e)),
            }
        }
    }

    /// 連結バッファ `write_buf` に溜まったフレームを 1 回の書き込みで送出する。
    ///
    /// 送信ホットパスの HEADERS/DATA/トレイラーを 1 本にまとめて io_uring 書き込み回数を
    /// 削減する。バッファは書き込み後に空にして容量を再利用する。
    ///
    /// F-116: 多重化メインループが `drive_streams` 後に 1 イテレーション 1 回、および
    /// `queue_data_frames` で `write_buf` が閾値超過した際に明示フラッシュするため `pub`。
    pub async fn flush_write_buf(&mut self) -> Http2Result<()> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        #[cfg(all(target_os = "freebsd", feature = "cache"))]
        if !self.zc_segs.is_empty() {
            return self.flush_zero_copy().await;
        }
        let buf = std::mem::take(&mut self.write_buf);
        let mut returned = self.write_all_raw(buf).await?;
        returned.clear();
        self.write_buf = returned;
        Ok(())
    }

    /// `write_buf` と共有メモリの範囲を交互に送る（各範囲は、その前の `write_buf` の分を `sf_hdtr` のヘッダに
    /// した `sendfile(2)` 1 回。範囲の後ろの残りは `write(2)`）。
    #[cfg(all(target_os = "freebsd", feature = "cache"))]
    async fn flush_zero_copy(&mut self) -> Http2Result<()> {
        let Some(sock) = self.zc_sock else {
            return Err(Http2Error::Io(io::Error::other(
                "zero-copy flush without socket",
            )));
        };
        let segs = std::mem::take(&mut self.zc_segs);
        self.zc_bytes = 0;
        // TCP_NOPUSH: sendfile(2) を何回かに分けて送る間、セグメントを MSS 一杯まで溜めてから出させる（nginx の
        // `tcp_nopush on` と同じ。外すと sendfile の呼び出しの境目ごとに短いセグメントが出て、受け手の処理が増える。
        // FreeBSD の h2c 54KB。解除で残りが出る）。フラッシュ 1 回あたり 2 回の setsockopt
        set_tcp_nopush(sock, true);
        let mut cursor = 0usize;
        let mut result = Ok(());
        for seg in &segs {
            if result.is_ok() {
                // B-487: 書き込みの止まりの見張り（`write_all_raw` と同じ）
                result = match watch_write(
                    crate::runtime::sendfile::sendfile_all_with_header(
                        sock,
                        seg.fd,
                        seg.off as i64,
                        seg.len,
                        &self.write_buf[cursor..seg.at],
                    ),
                    &mut self.write_watch,
                    &mut self.write_watch_mark,
                    self.writes_done,
                )
                .await
                {
                    Some(r) => r,
                    None => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "HTTP/2 write stalled",
                    )),
                };
                if result.is_ok() {
                    self.writes_done = self.writes_done.wrapping_add(1);
                }
            }
            cursor = seg.at;
        }
        // 範囲の領域は、ここまで送り終えたので放す（容量は使い回す）
        let mut segs = segs;
        segs.clear();
        self.zc_segs = segs;
        if let Err(e) = result {
            set_tcp_nopush(sock, false);
            self.write_buf.clear();
            return Err(Http2Error::Io(e));
        }
        let mut buf = std::mem::take(&mut self.write_buf);
        buf.drain(..cursor);
        if buf.is_empty() {
            set_tcp_nopush(sock, false);
            self.write_buf = buf;
            return Ok(());
        }
        let written = self.write_all_raw(buf).await;
        set_tcp_nopush(sock, false);
        let mut returned = written?;
        returned.clear();
        self.write_buf = returned;
        Ok(())
    }

    /// フレームを処理（外部からアクセス可能）
    ///
    /// 受信したフレームを処理し、リクエストが完了した場合は ProcessedRequest を返します。
    pub async fn process_frame(&mut self, frame: Frame) -> Http2Result<Option<ProcessedRequest>> {
        // RFC 7540 Section 4.3: ヘッダーブロック受信中は CONTINUATION のみ許可
        if let Some(pending_stream_id) = self.streams.receiving_headers_stream() {
            match &frame {
                Frame::Continuation { stream_id, .. } if *stream_id == pending_stream_id => {
                    // 正しい CONTINUATION - 処理を続行
                }
                _ => {
                    return Err(Http2Error::connection_error(
                        Http2ErrorCode::ProtocolError,
                        "Expected CONTINUATION frame during header block",
                    ));
                }
            }
        }

        match frame {
            Frame::Settings { ack, settings } => {
                self.handle_settings(ack, &settings).await?;
                Ok(None)
            }
            Frame::Headers {
                stream_id,
                end_stream,
                end_headers,
                priority,
                header_block,
            } => {
                // RFC 7540 Section 5.3.1: 自己依存チェック
                // B-416: ストリームのエラーで断るブロックも HPACK で読む（`reject_header_block`）
                if let Some(ref p) = priority {
                    if p.dependency == stream_id {
                        return Err(self.reject_header_block(
                            end_headers,
                            &header_block,
                            Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "Stream cannot depend on itself",
                            ),
                        ));
                    }
                }
                self.handle_headers(stream_id, end_stream, end_headers, priority, &header_block)
                    .await
            }
            Frame::Data {
                stream_id,
                end_stream,
                data,
            } => {
                // RFC 7540 Section 5.1: DATA on idle stream = connection error
                self.validate_stream_not_idle(stream_id, "DATA")?;
                self.handle_data(stream_id, end_stream, &data).await
            }
            Frame::WindowUpdate {
                stream_id,
                increment,
            } => {
                // RFC 7540 Section 5.1: WINDOW_UPDATE on idle stream = connection error
                if stream_id != 0 {
                    self.validate_stream_not_idle(stream_id, "WINDOW_UPDATE")?;
                }
                self.handle_window_update(stream_id, increment)?;
                Ok(None)
            }
            Frame::Ping { ack, data } => {
                self.handle_ping(ack, &data).await?;
                Ok(None)
            }
            Frame::GoAway {
                last_stream_id,
                error_code,
                debug_data,
            } => {
                self.handle_goaway(last_stream_id, error_code, &debug_data)?;
                Ok(None)
            }
            Frame::RstStream {
                stream_id,
                error_code,
            } => {
                // RFC 7540 Section 6.4: RST_STREAM on stream 0 is connection error
                if stream_id == 0 {
                    return Err(Http2Error::protocol_error("RST_STREAM with stream ID 0"));
                }
                // RFC 7540 Section 5.1: RST_STREAM on idle stream = connection error
                // A stream is truly idle if it has never been opened (stream_id > max seen)
                // We accept RST_STREAM on previously opened streams even if cleaned up
                if self.streams.get_ref(stream_id).is_none()
                    && stream_id > self.streams.max_client_stream_id()
                {
                    return Err(Http2Error::connection_error(
                        Http2ErrorCode::ProtocolError,
                        format!("RST_STREAM on idle stream {}", stream_id),
                    ));
                }
                self.handle_rst_stream(stream_id, error_code)?;
                Ok(None)
            }
            Frame::Priority {
                stream_id,
                priority,
            } => {
                // RFC 7540 Section 5.3.1: 自己依存チェック
                if priority.dependency == stream_id {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Stream cannot depend on itself",
                    ));
                }
                self.handle_priority(stream_id, priority)?;
                Ok(None)
            }
            Frame::Continuation {
                stream_id,
                end_headers,
                header_block,
            } => {
                self.handle_continuation(stream_id, end_headers, &header_block)
                    .await
            }
            Frame::PushPromise { .. } => {
                // クライアントからの PUSH_PROMISE は無効
                Err(Http2Error::protocol_error("Client sent PUSH_PROMISE"))
            }
            Frame::Unknown { .. } => {
                // 未知のフレームは無視 (RFC 7540 Section 4.1)
                Ok(None)
            }
        }
    }

    /// ストリームがアイドル状態でないことを検証 (RFC 7540 Section 5.1)
    fn validate_stream_not_idle(&self, stream_id: u32, frame_type: &str) -> Http2Result<()> {
        // 表に無いストリームでも、開いたことのある ID（クライアント起点で最大 ID 以下）は idle ではなく
        // closed（RFC 9113 §5.1）。閉じた直後のストリームへの WINDOW_UPDATE・DATA は普通に届く
        // （応答を送り終えた後のアップロードの残り、クライアントの取り消し直後等）ので接続エラーにしない。
        if self.streams.get_ref(stream_id).is_none()
            && (stream_id.is_multiple_of(2) || stream_id > self.streams.max_client_stream_id())
        {
            // 一度も開かれていない = idle 状態
            return Err(Http2Error::connection_error(
                Http2ErrorCode::ProtocolError,
                format!("{} frame on idle stream {}", frame_type, stream_id),
            ));
        }
        Ok(())
    }

    /// SETTINGS フレームを処理 (Control Frame Flooding 対策付き)
    async fn handle_settings(&mut self, ack: bool, settings: &[(u16, u32)]) -> Http2Result<()> {
        if ack {
            // ACK を受信
            self.settings_ack_pending = false;
            return Ok(());
        }

        // レート制限チェック (非ACK の SETTINGS フレーム)
        self.check_control_frame_rate()?;

        // クライアントの設定を適用
        for &(id, value) in settings {
            match id {
                0x1 => {
                    // HEADER_TABLE_SIZE
                    // RFC 7540 Section 6.5.2: This informs our encoder of the remote decoder's limit
                    self.hpack_encoder.set_max_table_size(value as usize);
                    // Note: Our hpack_decoder limit is set when we send our own SETTINGS to the remote.
                }
                0x2 => {
                    // ENABLE_PUSH - RFC 7540 Section 6.5.2: 0 または 1 のみ有効
                    if value > 1 {
                        return Err(Http2Error::connection_error(
                            Http2ErrorCode::ProtocolError,
                            "ENABLE_PUSH must be 0 or 1",
                        ));
                    }
                    // サーバーでは ENABLE_PUSH の値自体は使用しない
                }
                0x3 => {
                    // MAX_CONCURRENT_STREAMS
                    // クライアントが許可する最大ストリーム数（サーバーからのプッシュ用）
                }
                0x4 => {
                    // INITIAL_WINDOW_SIZE
                    if value > 0x7FFFFFFF {
                        return Err(Http2Error::connection_error(
                            Http2ErrorCode::FlowControlError,
                            "INITIAL_WINDOW_SIZE too large",
                        ));
                    }
                    self.streams.update_initial_window_size(value as i32)?;
                    self.remote_settings.initial_window_size = value;
                }
                0x5 => {
                    // MAX_FRAME_SIZE
                    if !(defaults::MAX_FRAME_SIZE..=defaults::MAX_FRAME_SIZE_UPPER_LIMIT)
                        .contains(&value)
                    {
                        return Err(Http2Error::protocol_error("Invalid MAX_FRAME_SIZE"));
                    }
                    self.frame_encoder.set_max_frame_size(value);
                    // RFC 7540 Section 6.5.2:
                    // SETTINGS_MAX_FRAME_SIZE indicates the sender's maximum frame size.
                    // It does NOT affect our receiving limit (which is local_settings.max_frame_size).
                    // So we do NOT update frame_decoder.max_frame_size here.
                    self.remote_settings.max_frame_size = value;
                }
                0x6 => {
                    // MAX_HEADER_LIST_SIZE
                    self.remote_settings.max_header_list_size = value;
                }
                0x8 => {
                    // ENABLE_CONNECT_PROTOCOL（RFC 8441 §3）: 0・1 以外と、1 の後の 0 は PROTOCOL_ERROR。
                    // サーバは相手の値を使わない（検査だけ。F-288）
                    if value > 1 || (value == 0 && self.remote_settings.enable_connect_protocol) {
                        return Err(Http2Error::connection_error(
                            Http2ErrorCode::ProtocolError,
                            "Invalid ENABLE_CONNECT_PROTOCOL",
                        ));
                    }
                    self.remote_settings.enable_connect_protocol = value == 1;
                }
                _ => {
                    // 未知の設定は無視
                }
            }
        }

        // SETTINGS ACK を送信
        let ack_frame = self.frame_encoder.encode_settings_ack();
        self.write_all(ack_frame).await?;

        Ok(())
    }

    /// HEADERS フレームを処理 (CONTINUATION Flood 対策付き)
    ///
    /// CVE-2024-24786 対策として、ヘッダーブロックサイズと CONTINUATION フレーム数を制限。
    async fn handle_headers(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        end_headers: bool,
        priority: Option<crate::http2::frame::types::PrioritySpec>,
        header_block: &[u8],
    ) -> Http2Result<Option<ProcessedRequest>> {
        // CONTINUATION 中に他のフレームを受信したらエラー
        if let Some(pending_id) = self.streams.receiving_headers_stream() {
            if pending_id != stream_id {
                return Err(Http2Error::protocol_error("Expected CONTINUATION frame"));
            }
        }

        // CONTINUATION カウンターをリセット (新しいヘッダーブロック開始)
        self.continuation_count = 0;

        // ヘッダーブロックサイズチェック (HPACK Bomb 対策)
        // B-416: 読まないブロックは相手のエンコーダと動的表を揃えられないので、接続のエラーにする（以前はストリームの
        // エラーで接続を続け、同じ接続の後の要求のインデックスが別のフィールドを指した）
        if header_block.len() > self.local_settings.max_header_block_size {
            ftlog::warn!(
                "[HTTP/2] Header block too large: {} bytes (limit: {})",
                header_block.len(),
                self.local_settings.max_header_block_size
            );
            return Err(Http2Error::connection_error(
                Http2ErrorCode::EnhanceYourCalm,
                "Header block size limit exceeded",
            ));
        }

        // Check if this is a trailer (second HEADERS on existing stream)
        // Trailers MUST have END_STREAM set (RFC 7540 §8.1)
        let is_trailer = if let Some(stream) = self.streams.get_ref(stream_id) {
            // Stream exists - this is a trailer if:
            // 1. Stream is in Open or HalfClosedLocal state (headers already received)
            // 2. And this HEADERS has END_STREAM set
            matches!(
                stream.state,
                StreamState::Open | StreamState::HalfClosedLocal
            ) && end_stream
        } else {
            false
        };

        // RFC 7540 §8.1: A second HEADERS frame without END_STREAM is a protocol error
        // (except for trailers which must have END_STREAM)
        if let Some(stream) = self.streams.get_ref(stream_id) {
            if matches!(
                stream.state,
                StreamState::Open | StreamState::HalfClosedLocal
            ) && !end_stream
            {
                // Second HEADERS without END_STREAM - must be a protocol error
                return Err(self.reject_header_block(
                    end_headers,
                    header_block,
                    Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Second HEADERS frame without END_STREAM",
                    ),
                ));
            }
        }

        // ストリームを取得または作成
        // エラー発生時（例: 同時ストリーム数制限超過）はRST_STREAMを送信
        let stream_result = self.streams.get_or_create_client_stream(stream_id);

        let stream = match stream_result {
            Ok(s) => s,
            Err(e) => {
                // エラーが発生した場合、RST_STREAMを送信
                // ストリームが作成されていない場合でも、ストリームIDは有効
                if let Some(id) = e.rst_stream_id() {
                    let _ = self.send_rst_stream(id, e.error_code()).await;
                }
                return Err(self.reject_header_block(end_headers, header_block, e));
            }
        };

        // 状態遷移（B-416: 閉じたストリーム（veil がリセットした直後のトレーラ等）へのブロックも読んでから断る）
        if let Err(e) = stream.recv_headers(end_stream) {
            return Err(self.reject_header_block(end_headers, header_block, e));
        }

        // Priority を設定
        if let Some(p) = priority {
            stream.dependency = p.dependency;
            stream.weight = p.weight;
            stream.exclusive = p.exclusive;
        }

        // ヘッダーブロックを追加
        stream.append_header_fragment(header_block, end_headers);

        if end_headers {
            self.streams.set_receiving_headers(None);
            self.continuation_count = 0; // リセット
            self.decode_and_set_headers(stream_id, is_trailer, end_stream)?;

            // リクエストが完了したかチェック
            if end_stream {
                return Ok(Some(ProcessedRequest {
                    stream_id,
                    body_pending: false,
                }));
            } else if !is_trailer {
                // ヘッダー完了・ボディ継続: 呼び出し側にストリーミング判断の機会を与える
                // （F-32）。適格でなければ呼び出し側は無視し、DATA は request_body へ蓄積される。
                return Ok(Some(ProcessedRequest {
                    stream_id,
                    body_pending: true,
                }));
            }
        } else {
            // CONTINUATION が続く場合、receiving_headers_stream を設定
            self.streams.set_receiving_headers(Some(stream_id));
        }

        Ok(None)
    }

    /// CONTINUATION フレームを処理 (CONTINUATION Flood 対策付き)
    ///
    /// CVE-2024-24786 対策として、CONTINUATION フレーム数と累積ヘッダーブロックサイズを制限。
    async fn handle_continuation(
        &mut self,
        stream_id: u32,
        end_headers: bool,
        header_block: &[u8],
    ) -> Http2Result<Option<ProcessedRequest>> {
        // CONTINUATION 中でなければエラー
        let pending_id = self
            .streams
            .receiving_headers_stream()
            .ok_or_else(|| Http2Error::protocol_error("Unexpected CONTINUATION"))?;

        if pending_id != stream_id {
            return Err(Http2Error::protocol_error("CONTINUATION for wrong stream"));
        }

        // CONTINUATION フレーム数チェック (CONTINUATION Flood 対策)
        self.continuation_count += 1;
        if self.continuation_count > self.local_settings.max_continuation_frames {
            ftlog::warn!(
                "[HTTP/2] CONTINUATION Flood detected: {} frames (limit: {})",
                self.continuation_count,
                self.local_settings.max_continuation_frames
            );
            return Err(Http2Error::connection_error(
                Http2ErrorCode::EnhanceYourCalm,
                "CONTINUATION frame limit exceeded",
            ));
        }

        // ストリームを取得 - CONTINUATION中はストリームが必ず存在するはず
        // RFC 7540: ストリームが見つからない場合は接続エラー
        let stream = self
            .streams
            .get(stream_id)
            .ok_or_else(|| Http2Error::protocol_error("Stream not found during CONTINUATION"))?;

        // 累積ヘッダーブロックサイズチェック (HPACK Bomb 対策)
        let current_size = stream.pending_header_len();
        let new_size = current_size + header_block.len();
        if new_size > self.local_settings.max_header_block_size {
            ftlog::warn!(
                "[HTTP/2] Cumulative header block too large: {} bytes (limit: {})",
                new_size,
                self.local_settings.max_header_block_size
            );
            // B-416: 読まないブロックは動的表を揃えられないので接続のエラー
            return Err(Http2Error::connection_error(
                Http2ErrorCode::EnhanceYourCalm,
                "Cumulative header block size limit exceeded",
            ));
        }

        // end_stream: HalfClosedRemote means END_STREAM was set on HEADERS
        let end_stream = matches!(
            stream.state,
            StreamState::HalfClosedRemote | StreamState::Closed
        );

        // Trailers: A CONTINUATION is for trailers ONLY if we already have decoded request headers.
        // Just being HalfClosedRemote is NOT sufficient - that could just mean HEADERS had END_STREAM
        // but END_HEADERS will come in CONTINUATION (normal case for split headers).
        let is_trailer = !stream.request_headers.is_empty();

        stream.append_header_fragment(header_block, end_headers);

        if end_headers {
            self.streams.set_receiving_headers(None);
            self.continuation_count = 0; // リセット
            self.decode_and_set_headers(stream_id, is_trailer, end_stream)?;

            if end_stream {
                return Ok(Some(ProcessedRequest {
                    stream_id,
                    body_pending: false,
                }));
            } else if !is_trailer {
                // 分割ヘッダー完了・ボディ継続: ストリーミング起点（F-32）
                return Ok(Some(ProcessedRequest {
                    stream_id,
                    body_pending: true,
                }));
            }
        }

        Ok(None)
    }

    // B-416: ストリームのエラーで断る HEADERS のブロックも HPACK で読んで捨て、相手のエンコーダと動的表を揃える
    // （RFC 9113 §4.3。以前は読まずに捨てて接続を続け、同じ接続の後の要求のインデックスが別のフィールドを指した。
    // 前段の多重化プロキシの後ろでは別の利用者のヘッダと入れ替わる）。
    //
    // ブロックがこのフレームで終わるなら読んでから `err` を返す。CONTINUATION が続くブロックは読めないので接続の
    // エラー（COMPRESSION_ERROR）にする（以前も後ろの CONTINUATION が接続のエラーになっていた）。`err` が接続の
    // エラーなら読まない（接続ごと閉じる）。
    fn reject_header_block(
        &mut self,
        end_headers: bool,
        header_block: &[u8],
        err: Http2Error,
    ) -> Http2Error {
        if err.rst_stream_id().is_none() {
            return err;
        }
        if !end_headers || header_block.len() > self.local_settings.max_header_block_size {
            return Http2Error::compression_error("Refused header block was not decoded");
        }
        match self.hpack_decoder.decode(header_block) {
            Ok(_) => err,
            Err(e) => Http2Error::compression_error(format!("HPACK decode error: {}", e)),
        }
    }

    /// ヘッダーブロックをデコードしてストリームに設定
    ///
    /// `end_stream` はこのブロックで要求が終わる（END_STREAM の HEADERS・トレーラ）か。終わるなら `content-length` と
    /// 受け取った DATA の合計を照らし合わせる（B-556。DATA の END_STREAM と同じ検査）
    fn decode_and_set_headers(
        &mut self,
        stream_id: u32,
        is_trailer: bool,
        end_stream: bool,
    ) -> Http2Result<()> {
        let stream = self.streams.get(stream_id).ok_or_else(|| {
            Http2Error::stream_error(stream_id, Http2ErrorCode::StreamClosed, "Stream not found")
        })?;

        let header_block = stream.take_header_block();
        let mut headers = self.hpack_decoder.decode(&header_block).map_err(|e| {
            // HPACKエラーを適切に処理（相手が要求ごとに起こせるので debug!。B-235・B-482）
            ftlog::debug!(
                "[HTTP/2] HPACK decode error for stream {}: {}",
                stream_id,
                e
            );
            Http2Error::compression_error(format!("HPACK decode error: {}", e))
        })?;

        // ヘッダーを検証 (RFC 7540 Section 8.1.2)。拡張 CONNECT（`:protocol`）は 0x8 を広告したときだけ受ける（F-288）。
        // `content-length` も同じ走査で読む（B-556）
        let (extended_connect, content_length) = Self::validate_request_headers(
            &headers,
            stream_id,
            is_trailer,
            self.local_settings.enable_connect_protocol,
        )?;
        // :path を正規化する（ルートの照合・検査・上流への要求に同じパスを使う。F-236 の再走査の F7）
        if !is_trailer {
            if let Some(h) = headers.iter_mut().find(|h| h.name.as_ref() == b":path") {
                match crate::path_norm::normalize_request_path(&h.value) {
                    Ok(Some(n)) => h.value = bytes::Bytes::from(n),
                    Ok(None) => {}
                    // B-385: `[security] escaped_slashes` で断るパス
                    Err(_) => {
                        return Err(Http2Error::stream_error(
                            stream_id,
                            Http2ErrorCode::ProtocolError,
                            "Invalid :path",
                        ))
                    }
                }
            }
        }

        // B-489: 分けて送られた cookie（RFC 9113 §8.2.3）を 1 つにつなぐ
        if !is_trailer {
            merge_cookie_crumbs(&mut headers);
        }

        let stream = self.streams.get(stream_id).unwrap();

        // トレイラー（2 番目の HEADERS、END_STREAM 付き）は request_headers を上書きせず
        // request_trailers へ保存する（F-133: gRPC リクエストトレイラーの WASM フィルタ適用。
        // wasm feature 無効時は従来どおり検証のみで破棄する）。
        if is_trailer {
            #[cfg(feature = "wasm")]
            {
                stream.request_trailers = headers;
            }
        } else {
            stream.request_headers = headers;
            // F-288: トンネル（拡張 CONNECT）のストリームは受信の打ち切り（B-274・B-276）の対象にしない
            stream.tunnel = extended_connect;
            stream.content_length = content_length;
        }
        // B-556: END_STREAM が HEADERS（本文の無い要求）やトレーラに付いたときも、宣言した長さと DATA の合計を照らし
        // 合わせる（以前は DATA の END_STREAM でだけ見ていて、`content-length: 5` の本文の無い要求・トレーラで終わる
        // 短い本文を通した）
        if end_stream {
            stream.check_content_length()?;
        }

        Ok(())
    }

    /// リクエストヘッダーを検証 (RFC 7540 Section 8.1.2)
    ///
    /// CONNECT（`:scheme`・`:path` なし、`:authority` 必須。RFC 9113 §8.5）は [`ALLOW_CONNECT`] が立っている
    /// プロセス（メッシュのデータプレーン。ambient の HBONE を受ける waypoint）でだけ受け付ける。`:scheme`・`:path` の在る
    /// CONNECT（`:protocol` なし）は、どのプロセスでも断る（B-941）。
    ///
    /// バリデーション項目:
    /// - ヘッダー名の大文字チェック (8.1.2)
    /// - 擬似ヘッダーの順序 (8.1.2.1)
    /// - 必須擬似ヘッダーの存在確認 (8.1.2.3)
    /// - 擬似ヘッダーの重複チェック (8.1.2.3)
    /// - 接続固有ヘッダーの禁止 (8.1.2.2)
    /// - TE ヘッダーの値チェック (8.1.2.2)
    /// - `:protocol`（RFC 8441 §4）は `extended_connect`（SETTINGS_ENABLE_CONNECT_PROTOCOL を広告した）ときの
    ///   CONNECT だけ。拡張 CONNECT には `:scheme`・`:path`・`:authority` が要る（F-288）
    ///
    /// - `content-length`（トレーラでないとき）の値は `1*DIGIT`、重複は同じ値だけ（RFC 9110 §8.6・RFC 9113 §8.1.1。
    ///   B-556。以前は最初の値だけを別の走査で読み、読めなければ宣言なしにしていた）
    ///
    /// 戻り値は (拡張 CONNECT（`:protocol` 付き）か, `content-length` の値)。
    fn validate_request_headers(
        headers: &[crate::http2::hpack::HeaderField],
        stream_id: u32,
        is_trailer: bool,
        extended_connect: bool,
    ) -> Http2Result<(bool, Option<u64>)> {
        let mut seen_regular = false;
        let mut method_count = 0u8;
        let mut scheme_count = 0u8;
        let mut path_count = 0u8;
        let mut authority_count = 0u8;
        let mut protocol_count = 0u8;
        let mut is_connect = false;
        let mut content_length: Option<u64> = None;

        for header in headers {
            let name = &header.name;

            // F-236（F1）: 値に CR・LF・NUL・前後の空白があれば malformed（RFC 9113 §8.2.1）。HPACK は任意の
            // バイトを運べるので、そのまま HTTP/1.1 の上流へ渡すと要求の密輸になる
            if !crate::http_utils::is_valid_h2_field_value(&header.value) {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    "Invalid header field value",
                ));
            }

            // ヘッダー名に大文字が含まれていないことを確認 (RFC 7540 8.1.2)
            if name.iter().any(|&b| b.is_ascii_uppercase()) {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    "Header name contains uppercase characters",
                ));
            }

            if name.starts_with(b":") {
                // 擬似ヘッダーの処理

                // トレーラーに擬似ヘッダーは禁止 (RFC 7540 8.1.2.1)
                if is_trailer {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Pseudo-header in trailer",
                    ));
                }

                // 通常ヘッダーの後に擬似ヘッダーは禁止 (RFC 7540 8.1.2.1)
                if seen_regular {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Pseudo-header after regular header",
                    ));
                }

                match name.as_ref() {
                    b":method" => {
                        method_count = method_count.saturating_add(1);
                        if !crate::http_utils::is_valid_method(&header.value) {
                            return Err(Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "Invalid :method",
                            ));
                        }
                        if header.value.as_ref() == b"CONNECT" {
                            is_connect = true;
                        }
                    }
                    b":scheme" => {
                        scheme_count = scheme_count.saturating_add(1);
                    }
                    b":path" => {
                        path_count = path_count.saturating_add(1);
                        // 空の :path は禁止 (RFC 7540 8.1.2.3)
                        if header.value.is_empty() {
                            return Err(Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "Empty :path pseudo-header",
                            ));
                        }
                        // origin 形式か `*` だけ（RFC 9113 §8.3.1。絶対形式はルートの照合を素通りする）
                        if !crate::http_utils::is_valid_request_target(&header.value)
                            || (header.value[0] != b'/' && header.value.as_ref() != b"*")
                        {
                            return Err(Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "Invalid :path",
                            ));
                        }
                    }
                    b":authority" => {
                        authority_count = authority_count.saturating_add(1);
                    }
                    b":protocol" if extended_connect => {
                        protocol_count = protocol_count.saturating_add(1);
                        // 値は token（上流へ `Upgrade` として渡し得る）
                        if !crate::http_utils::is_valid_header_name(&header.value) {
                            return Err(Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "Invalid :protocol",
                            ));
                        }
                    }
                    b":status" => {
                        // リクエストにレスポンス用擬似ヘッダーは禁止 (RFC 7540 8.1.2.1)
                        return Err(Http2Error::stream_error(
                            stream_id,
                            Http2ErrorCode::ProtocolError,
                            "Response pseudo-header :status in request",
                        ));
                    }
                    _ => {
                        // 未知の擬似ヘッダーは禁止 (RFC 7540 8.1.2.1)
                        return Err(Http2Error::stream_error(
                            stream_id,
                            Http2ErrorCode::ProtocolError,
                            "Unknown pseudo-header",
                        ));
                    }
                }
            } else {
                // 通常ヘッダーの処理
                seen_regular = true;

                // 名前は token（RFC 9113 §8.2.1。大文字は上で拒否済み）
                if !crate::http_utils::is_valid_header_name(name) {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Invalid header field name",
                    ));
                }

                // 接続固有ヘッダーの禁止 (RFC 7540 8.1.2.2)。名前は大文字を拒否済みなので小文字にし直さない
                // （以前は要求のヘッダごとに to_ascii_lowercase で確保していた）
                match name.as_ref() {
                    b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding"
                    | b"upgrade" => {
                        return Err(Http2Error::stream_error(
                            stream_id,
                            Http2ErrorCode::ProtocolError,
                            "Connection-specific header field",
                        ));
                    }
                    b"te"
                        // TE ヘッダーは "trailers" 以外禁止 (RFC 7540 8.1.2.2)
                        if !header.value.eq_ignore_ascii_case(b"trailers") => {
                            return Err(Http2Error::stream_error(
                                stream_id,
                                Http2ErrorCode::ProtocolError,
                                "TE header with value other than 'trailers'",
                            ));
                        }
                    // B-556: 不正な値・食い違う重複は malformed（同じ値の重複・並びは 1 つの値）
                    b"content-length" if !is_trailer => {
                        match crate::http_utils::parse_content_length_field(&header.value) {
                            Some(n) if content_length.is_none_or(|prev| prev == n) => {
                                content_length = Some(n)
                            }
                            _ => {
                                return Err(Http2Error::stream_error(
                                    stream_id,
                                    Http2ErrorCode::ProtocolError,
                                    "Invalid content-length",
                                ))
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // 必須擬似ヘッダーの確認 (RFC 7540 8.1.2.3)
        // トレーラーでは擬似ヘッダーは不要
        if !is_trailer {
            // :method, :scheme, :path は必須かつ1つのみ
            if method_count != 1 {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    if method_count == 0 {
                        "Missing :method pseudo-header"
                    } else {
                        "Duplicate :method pseudo-header"
                    },
                ));
            }
            // CONNECT か `:protocol` の在る要求。ほかの要求はこの分岐 1 つだけ（2 つの条件を 1 つの分岐にする）
            if u8::from(is_connect) | protocol_count != 0 {
                // 素の CONNECT（RFC 9113 §8.5）は `:method`・`:authority` だけ。B-941: `:scheme`・`:path` の在るものは malformed。
                // 以前は普通の要求として通し、認可とルートはパスで評価するのに、HTTP/2 の上流へはパスの無い CONNECT
                // （`:authority` へのトンネルの要求）を送った。正しい形も、受けるのは `ALLOW_CONNECT` のプロセスだけ
                if protocol_count == 0 {
                    #[cfg(feature = "mesh")]
                    if scheme_count == 0
                        && path_count == 0
                        && authority_count == 1
                        && ALLOW_CONNECT.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        return Ok((false, content_length));
                    }
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "CONNECT is malformed or not accepted",
                    ));
                }
                // 拡張 CONNECT（RFC 8441 §4）: CONNECT だけで、:scheme・:path・:authority がそれぞれ 1 つ要る
                if protocol_count > 1
                    || !is_connect
                    || scheme_count != 1
                    || path_count != 1
                    || authority_count != 1
                {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::ProtocolError,
                        "Malformed extended CONNECT",
                    ));
                }
                return Ok((true, content_length));
            }
            if scheme_count != 1 {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    if scheme_count == 0 {
                        "Missing :scheme pseudo-header"
                    } else {
                        "Duplicate :scheme pseudo-header"
                    },
                ));
            }
            if path_count != 1 {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    if path_count == 0 {
                        "Missing :path pseudo-header"
                    } else {
                        "Duplicate :path pseudo-header"
                    },
                ));
            }
            // :authority は任意だが複数は禁止
            if authority_count > 1 {
                return Err(Http2Error::stream_error(
                    stream_id,
                    Http2ErrorCode::ProtocolError,
                    "Duplicate :authority pseudo-header",
                ));
            }
        }

        Ok((false, content_length))
    }

    /// DATA フレームを処理
    async fn handle_data(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        data: &[u8],
    ) -> Http2Result<Option<ProcessedRequest>> {
        // コネクションレベルフロー制御
        let data_len = data.len() as i32;
        if data_len > self.conn_recv_window {
            return Err(Http2Error::connection_error(
                Http2ErrorCode::FlowControlError,
                "Connection flow control window exceeded",
            ));
        }
        self.conn_recv_window -= data_len;

        // ストリームレベルフロー制御（表の検索は 1 回）
        let Some(stream) = self.streams.get(stream_id) else {
            // 閉じたストリームへの DATA: 読み捨て、コネクションのクレジットは返す（返さないと
            // 取り消し・打ち切りのたびに接続の受信ウィンドウが減り続け、いずれ全ストリームが止まる）。
            self.maybe_send_window_update(stream_id).await?;
            return Err(Http2Error::stream_error(
                stream_id,
                Http2ErrorCode::StreamClosed,
                "DATA on closed stream",
            ));
        };

        // アクティビティ更新 (Slow Loris 対策)
        stream.update_activity();

        if let Err(e) = stream.recv_data(data, end_stream) {
            // B-130: 表に残っているが閉じた（こちらが RST_STREAM を送った・応答を終えた）ストリームへの
            // 行き違いの DATA。接続のクレジットは返す（返さないと、応答を先に返して要求本文の残りを
            // 断るたびに接続の受信ウィンドウが減り、同じ接続の全ストリームが止まる）。
            self.maybe_send_window_update(stream_id).await?;
            return Err(e);
        }

        // WINDOW_UPDATE を送信 (必要に応じて)
        self.maybe_send_window_update(stream_id).await?;

        if end_stream {
            Ok(Some(ProcessedRequest {
                stream_id,
                body_pending: false,
            }))
        } else {
            Ok(None)
        }
    }

    /// ストリーミング転送用の DATA 受信処理（F-32 リクエスト方向ストリーミング）
    ///
    /// 通常の DATA 処理（`process_frame` → `handle_data`）と同等のフロー制御・
    /// 状態遷移・content-length 検証を行うが、受信データを `Stream::request_body` へ
    /// **バッファしない**。呼び出し側（proxy）は受信した DATA フレームの所有バッファを
    /// そのままゼロコピーでバックエンドへ転送できる。
    ///
    /// **WINDOW_UPDATE（recv ウィンドウ補充）は行わない**（F-116）。受信時に即補充すると
    /// クライアントが常に新規クレジットを得て送信し続けられ、バックエンドが遅い場合に
    /// 未転送ボディが際限なく滞留する（バックプレッシャ喪失）。補充は呼び出し側が
    /// **受け手へ渡した（か捨てた）タイミング**で [`replenish_recv_window`](Self::replenish_recv_window)
    /// により行うこと。それまで、この分は接続の `recv_held` に数える。ストリームの誤りで断った DATA は溜まらないので
    /// 数えない（呼び出し側が次に補充するときに、接続のクレジットとして返る）。
    ///
    /// 戻り値は、このストリームで受け取った本文の累計。
    ///
    /// `data_len` には受信した DATA ペイロード長を渡す。`process_frame` の DATA アーム
    /// と同じ事前検証（ヘッダーブロック受信中でないこと・idle ストリームでないこと）を行う。
    pub fn recv_data_for_streaming(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        data_len: usize,
    ) -> Http2Result<u64> {
        // RFC 7540 §4.3: ヘッダーブロック受信中は CONTINUATION 以外を受け付けない
        if self.streams.receiving_headers_stream().is_some() {
            return Err(Http2Error::connection_error(
                Http2ErrorCode::ProtocolError,
                "Expected CONTINUATION frame during header block",
            ));
        }
        // RFC 7540 §5.1: idle ストリームへの DATA は接続エラー
        self.validate_stream_not_idle(stream_id, "DATA")?;

        // コネクションレベルフロー制御
        let dl = data_len as i32;
        if dl > self.conn_recv_window {
            return Err(Http2Error::connection_error(
                Http2ErrorCode::FlowControlError,
                "Connection flow control window exceeded",
            ));
        }
        self.conn_recv_window -= dl;

        // ストリームレベル: アカウンティング（バッファリングなし）
        let stream = self.streams.get(stream_id).ok_or_else(|| {
            Http2Error::stream_error(stream_id, Http2ErrorCode::StreamClosed, "Stream not found")
        })?;
        stream.update_activity();
        stream.recv_data_accounting(data_len, end_stream)?;
        self.recv_held += dl;

        Ok(stream.received_body_size)
    }

    /// 受信のクレジットを、受け手へ渡した分だけ返す（必要なら WINDOW_UPDATE を **write_buf へ積む**。F-116・B-1038）。
    ///
    /// `released` は、今回受け手へ渡した（か、受け手がいなくなって捨てた）バイト数、`held` は、このストリームの本文で
    /// まだ溜まっているバイト数。溜まっている分は、このストリームの分もほかのストリームの分も返さない（返すと、遅い受け手と
    /// 速いクライアントで、溜まりが本文の大きさまで伸びる）。表から外したストリームは `held = 0` で呼び、溜まりの分を
    /// 接続へ返す（返さないと、接続のウィンドウが減ったまま戻らない）。
    ///
    /// `write_all` ではなく連結バッファ `write_buf` へ追記する（await しない）。多重化
    /// メインループの drive 中は `write_buf` に他ストリームのフレームが積まれていることが
    /// あり、直接 `write_all` すると順序が壊れるため。送出は次回の `flush_write_buf` で行われる。
    pub fn replenish_recv_window(&mut self, stream_id: u32, released: usize, held: usize) {
        self.replenish_conn_recv_window(released);
        debug_assert!(self.recv_held >= held as i32);
        if let Some(credit) = self.take_stream_recv_credit(stream_id, held as i32) {
            let frame = self
                .frame_encoder
                .encode_window_update(stream_id, credit as u32);
            self.write_buf.extend_from_slice(&frame);
        }
    }

    /// [`replenish_recv_window`](Self::replenish_recv_window) の接続のレベルだけ。応答の途中で本文を読むのをやめたストリームの
    /// 溜まりを捨てる時に使う（ほかのストリームは進め、このストリームには続きを送らせない。B-1047）
    pub fn replenish_conn_recv_window(&mut self, released: usize) {
        self.recv_held -= released as i32;
        if let Some(credit) = self.take_conn_recv_credit() {
            let frame = self.frame_encoder.encode_window_update(0, credit as u32);
            self.write_buf.extend_from_slice(&frame);
        }
    }

    /// 接続のレベルで今返すクレジットを、ウィンドウに足して返す（返さないなら `None`）。
    ///
    /// 相手に残っているウィンドウより多く返せるようになったら返す。溜まりが無ければ「目標の半分を超えたら」と同じで、溜まりが
    /// ある間は、残りの使える分の半分になる（目標の半分に固定すると、遅いストリームの溜まりが目標の半分に届いたとき、ほかの
    /// ストリームが渡し終えた分をいつまでも返せずに止まる）。下限は、ストリームのレベルの 1 回分（ストリームのウィンドウの
    /// 半分）: 接続の WINDOW_UPDATE が、ストリームのものより細かくならない。
    ///
    /// 尽きていたウィンドウを開けた時だけ、時刻を記す（待っていたストリームの DATA は、まだ往復の途中）。尽きていない接続の
    /// 補充では記さない: 記すと、ほかの要求が進んでいるだけで、止まったストリームがいつまでも打ち切られない。
    #[inline]
    fn take_conn_recv_credit(&mut self) -> Option<i32> {
        let target = self.local_settings.connection_window_size;
        let credit = target as i32 - self.conn_recv_window - self.recv_held;
        let floor = (self.local_settings.initial_window_size.min(target) / 2) as i32;
        if credit <= self.conn_recv_window || credit <= floor {
            return None;
        }
        if self.conn_recv_window_exhausted() {
            self.conn_window_reopened = std::time::Instant::now();
        }
        self.conn_recv_window += credit;
        Some(credit)
    }

    /// 接続の受信ウィンドウが尽きているか（標準の大きさの DATA 1 つを受けられない）
    #[inline]
    fn conn_recv_window_exhausted(&self) -> bool {
        self.conn_recv_window < defaults::MAX_FRAME_SIZE as i32
    }

    /// ストリームのレベルで今返すクレジットを、ウィンドウに足して返す（返さないなら `None`）。`held` は溜まっているバイト数。
    ///
    /// ウィンドウの半分を超えたら返す。溜まりが半分より多い間は返さないが、受け手には渡す物があるので待たせない。
    /// 本文を受け終えた・閉じたストリームには返さない（相手はもう送らない）。
    ///
    /// 返したら、ストリームの最終アクティビティも今にする。溜まりでウィンドウが尽きて止まっていた相手の DATA は、これから
    /// 往復して届くので、その前に見回りが受信の止まりとして打ち切らないようにする（B-1038）。
    #[inline]
    fn take_stream_recv_credit(&mut self, stream_id: u32, held: i32) -> Option<i32> {
        let target = self.local_settings.initial_window_size as i32;
        let stream = self.streams.get(stream_id)?;
        let credit = target - stream.recv_window - held;
        if credit > target / 2
            && matches!(
                stream.state,
                StreamState::Open | StreamState::HalfClosedLocal
            )
        {
            stream.update_recv_window(credit);
            stream.update_activity();
            return Some(credit);
        }
        None
    }

    /// 溜める経路（受けた時点で `request_body` へ写すか捨てる）の DATA の分の WINDOW_UPDATE を送信（必要に応じて）。
    /// 接続のレベルでは、流す経路のストリームに溜まっている分を返さない（B-1038）。
    async fn maybe_send_window_update(&mut self, stream_id: u32) -> Http2Result<()> {
        if let Some(credit) = self.take_conn_recv_credit() {
            let frame = self.frame_encoder.encode_window_update(0, credit as u32);
            self.write_all(frame).await?;
        }
        if let Some(credit) = self.take_stream_recv_credit(stream_id, 0) {
            let frame = self
                .frame_encoder
                .encode_window_update(stream_id, credit as u32);
            self.write_all(frame).await?;
        }
        Ok(())
    }

    /// ストリームの本文が届かないのは、溜まっている本文で接続の受信ウィンドウが尽きているためか（B-1038）。
    /// クライアントの止まりではないので、受信の打ち切りの対象にしない。ヘッダの続きはウィンドウに数えないので対象のまま。
    pub fn body_waits_for_connection_window(&self, stream_id: u32) -> bool {
        self.recv_held > 0
            && self.conn_recv_window_exhausted()
            && self
                .streams
                .get_ref(stream_id)
                .is_some_and(|s| !s.is_receiving_headers())
    }

    /// WINDOW_UPDATE を処理
    fn handle_window_update(&mut self, stream_id: u32, increment: u32) -> Http2Result<()> {
        if stream_id == 0 {
            // コネクションレベル
            let new_window = self.conn_send_window.checked_add(increment as i32);
            match new_window {
                Some(w) if (w as i64) <= 0x7FFFFFFF => {
                    self.conn_send_window = w;
                }
                _ => {
                    return Err(Http2Error::connection_error(
                        Http2ErrorCode::FlowControlError,
                        "Connection window overflow",
                    ));
                }
            }
        } else {
            // ストリームレベル
            if let Some(stream) = self.streams.get(stream_id) {
                stream.recv_window_update(increment)?;
            }
        }

        Ok(())
    }

    /// PING を処理 (Control Frame Flooding 対策付き)
    ///
    /// 制御フレームのレート制限を適用し、フラッド攻撃を防止。
    async fn handle_ping(&mut self, ack: bool, data: &[u8; 8]) -> Http2Result<()> {
        // レート制限チェック (ACK でない場合のみカウント)
        if !ack {
            self.check_control_frame_rate()?;

            // PING ACK を送信
            let frame = self.frame_encoder.encode_ping(data, true);
            self.write_all(frame).await?;
        }
        Ok(())
    }

    pub async fn send_response(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(&[u8], &[u8])],
        body: Option<&[u8]>,
    ) -> Http2Result<()> {
        let empty_body = body.is_none() || body.map(|b| b.is_empty()).unwrap_or(true);

        // HEADERS を連結バッファへ積む。ボディがあるときはフラッシュせず、続く DATA と
        // 1 回の書き込みにまとめる（送信ホットパスのシステムコール削減・F-73 続き）。
        self.send_headers_internal(
            stream_id, status, headers, empty_body,
            empty_body, // flush: ボディ無しなら即フラッシュ
        )
        .await?;

        if let Some(body_data) = body {
            if !body_data.is_empty() {
                self.send_data(stream_id, body_data, true).await?;
            }
        }

        Ok(())
    }

    /// ヘッダーのみを送信 (ステータスコード付き)
    ///
    /// F-157/A-3: `headers` は `AsRef<[u8]>` を実装する任意の名前/値ペア列を受け付ける
    /// ジェネリクスにしてある。呼び出し側が既に `Vec<(Vec<u8>, Vec<u8>)>` のような
    /// 所有型でヘッダーを保持している場合（`H2RespMsg::Head` 等）、`&[u8]` へ変換する
    /// 中間 `Vec<(&[u8], &[u8])>` を `collect()` する必要が無くなり、1 レスポンスあたり
    /// 1 回のヒープ確保が消える。
    pub async fn send_headers<K, V>(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(K, V)],
        end_stream: bool,
    ) -> Http2Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        self.send_headers_internal(stream_id, status, headers, end_stream, true)
            .await
    }

    /// ヘッダーを連結バッファへ積む（`end_stream` 指定可能）。即送出しない（F-116）。
    ///
    /// 多重化メインループの `drive_streams` が、複数ストリームの HEADERS/DATA を
    /// `write_buf` へ合流させ 1 回の書き込みでフラッシュするために使う。`end_stream=true` で
    /// ボディ無し応答（リダイレクト・304 等）の HEADERS に END_STREAM を付与する。
    ///
    /// `headers` のジェネリクス化の理由は `send_headers` の doc コメント参照（F-157/A-3）。
    pub async fn send_headers_buffered_end<K, V>(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(K, V)],
        end_stream: bool,
    ) -> Http2Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        self.send_headers_internal(stream_id, status, headers, end_stream, false)
            .await
    }

    /// 連結バッファ `write_buf` に現在積まれているバイト数（F-116）。
    ///
    /// `queue_data_frames` は決してフラッシュしないため、メインループは本値が
    /// フラッシュ閾値（128KB）を超えたら明示的に `flush_write_buf` する。
    pub fn pending_write_len(&self) -> usize {
        #[cfg(all(target_os = "freebsd", feature = "cache"))]
        return self.write_buf.len() + self.zc_bytes;
        #[cfg(not(all(target_os = "freebsd", feature = "cache")))]
        self.write_buf.len()
    }

    /// 試験用: 要求を受け終えたストリームを 1 本開く
    #[cfg(test)]
    pub(crate) fn open_stream_for_test(&mut self, stream_id: u32) {
        let stream = self.streams.get_or_create_client_stream(stream_id).unwrap();
        stream.recv_headers(true).unwrap();
    }

    /// 接続の送信ウィンドウ（静的配信の本文を、送れる分だけ読ませるのに使う。F-408）
    pub(crate) fn conn_send_window(&self) -> i32 {
        self.conn_send_window
    }

    /// 大きい静的配信の 1 単位（`len` バイト）を積む前に、置き場所を 1 回で用意する（F-408）。前に積んだ物と合わせて
    /// [`UNIT_FRAMES_MAX`] を超えるなら、先に flush する。伸ばす時は倍（上限まで）にして、単位の大きさが少しずつ増えても
    /// 毎回は確保しない
    pub(crate) async fn reserve_unit(&mut self, len: usize) -> Http2Result<()> {
        let max_frame = self.remote_settings.max_frame_size as usize;
        let need = len + len.div_ceil(max_frame) * FrameHeader::SIZE;
        if self.write_buf.len() + need > UNIT_FRAMES_MAX {
            self.flush_write_buf().await?;
        }
        let (used, cap) = (self.write_buf.len(), self.write_buf.capacity());
        if cap - used < need {
            let target = (2 * cap).min(UNIT_FRAMES_MAX).max(used + need);
            if used == 0 {
                // 空なら、前の中身を写す伸ばし直しにしない
                self.write_buf = Vec::new();
            }
            self.write_buf.reserve_exact(target - used);
        }
        Ok(())
    }

    /// 大きい静的配信が終わった時に、太った送信バッファを放す（F-408）。静的配信の本文（[`UNIT_FRAMES_MAX`] まで）と、中継の塊
    /// （flush の閾 + 64 KiB を倍々で積む）で太る大きさは残す: 応答ごとに放すと、次の応答がまた伸ばす
    pub(crate) fn trim_write_buf(&mut self) {
        if self.write_buf.is_empty() && self.write_buf.capacity() > 3 * WRITE_BUF_FLUSH_THRESHOLD {
            self.write_buf = Vec::new();
        }
    }

    /// 試験用: 送信バッファの番地と容量
    #[cfg(test)]
    pub(crate) fn write_buf_for_test(&self) -> (*const u8, usize) {
        (self.write_buf.as_ptr(), self.write_buf.capacity())
    }

    /// 接続の送信ウィンドウから `n` を取り分ける（読み終わった時に、ほかのストリームが使い切っていないように。F-408）
    pub(crate) fn hold_conn_send_window(&mut self, n: u32) {
        self.conn_send_window -= n as i32;
    }

    /// 取り分けた分を戻す。その間の WINDOW_UPDATE と合わせて上限を超えたら、WINDOW_UPDATE で超えた時と同じ誤り（呼び出し側が
    /// [`Self::fail`] で GOAWAY を送る）
    pub(crate) fn release_conn_send_window(&mut self, n: u32) -> Http2Result<()> {
        match self.conn_send_window.checked_add(n as i32) {
            Some(w) => {
                self.conn_send_window = w;
                Ok(())
            }
            None => Err(Http2Error::connection_error(
                Http2ErrorCode::FlowControlError,
                "Connection window overflow",
            )),
        }
    }

    /// 積んだ物の後に `e` の GOAWAY を送り、`e` を返す（呼び出し側は接続を閉じる）
    pub(crate) async fn fail(&mut self, e: Http2Error) -> Http2Error {
        if self.flush_write_buf().await.is_ok() {
            let _ = self
                .send_goaway(e.error_code(), e.to_string().as_bytes())
                .await;
        }
        e
    }

    /// 試験用: GOAWAY を送ったか
    #[cfg(test)]
    pub(crate) fn goaway_sent_for_test(&self) -> bool {
        self.goaway_sent
    }

    /// ストリームの送信ウィンドウ（ストリームが無ければ 0）。応答を送れないストリームが、自分のウィンドウを
    /// 待つのか接続のウィンドウを待つのかを送信の止まりの見回りが見分けるのに使う（B-487）
    pub fn stream_send_window(&self, stream_id: u32) -> i32 {
        self.streams
            .get_ref(stream_id)
            .map(|s| s.send_window)
            .unwrap_or(0)
    }

    /// ヘッダーを連結バッファへ積むだけで即送出しない（ストリーミング応答の HEADERS +
    /// 最初の DATA 連結用）。
    ///
    /// 送信ホットパス最適化。呼び出し後は **必ず** 同一ストリームの `send_data`（末尾で
    /// フラッシュする）を続けて呼ぶこと。途中で `write_all` を伴う制御フレーム送出
    /// （`send_rst_stream` 等）を挟んではならない（連結バッファに HEADERS が残っているため
    /// 順序が壊れる）。`end_stream=false` 固定（ボディが続く前提）。
    pub async fn send_headers_buffered<K, V>(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(K, V)],
    ) -> Http2Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        self.send_headers_internal(stream_id, status, headers, false, false)
            .await
    }

    /// ヘッダー送信の内部実装
    ///
    /// `flush` が `true` のとき連結バッファを即座に書き込む。`false` のときは
    /// 続く DATA/トレイラーと 1 回の書き込みにまとめるためバッファに残す。
    ///
    /// `headers` のジェネリクス化の理由は `send_headers` の doc コメント参照（F-157/A-3）。
    async fn send_headers_internal<K, V>(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(K, V)],
        end_stream: bool,
        flush: bool,
    ) -> Http2Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        // ステータスコードを文字列に変換
        let mut status_buf = [0u8; 3];
        let status_str: &[u8] = match status {
            200 => b"200",
            204 => b"204",
            206 => b"206",
            301 => b"301",
            302 => b"302",
            304 => b"304",
            400 => b"400",
            401 => b"401",
            403 => b"403",
            404 => b"404",
            500 => b"500",
            502 => b"502",
            503 => b"503",
            504 => b"504",
            _ => {
                let s = status.to_string();
                let b = s.as_bytes();
                let len = b.len().min(3);
                status_buf[..len].copy_from_slice(&b[..len]);
                &status_buf[..len]
            }
        };

        // ステータスとヘッダーをエンコード
        //
        // F-168 H-2: HTTP/2 はヘッダ名の小文字必須（RFC 9113 §8.2）。内部生成ヘッダーや
        // 通常のバックエンド応答ヘッダーは大半が既に小文字であるため、まず全体を走査して
        // 大文字を含む名前が 1 つも無ければ元スライスを借用するだけでエンコードする
        // （追加アロケーションゼロ）。大文字を含む名前がある稀なケースのみ、
        // `client.rs`（F-166/F-165 A1）と同じ再利用プールへ小文字化コピーを取る。
        let needs_lowering = headers
            .iter()
            .any(|(name, _)| name.as_ref().iter().any(|b| b.is_ascii_uppercase()));

        let header_block = if !needs_lowering {
            let mut header_list: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(headers.len() + 1);
            header_list.push((b":status", status_str, false));
            for (name, value) in headers {
                header_list.push((name.as_ref(), value.as_ref(), false));
            }

            self.hpack_encoder
                .encode(&header_list)
                .map_err(|e| Http2Error::HpackEncode(e.to_string()))?
        } else {
            let mut lowered_names: Vec<crate::http2::NameSlot> = Vec::with_capacity(headers.len());
            for (name, _) in headers {
                let name = name.as_ref();
                if name.iter().any(|b| b.is_ascii_uppercase()) {
                    let mut buf = crate::pool::lowered_header_name_buf_get();
                    buf.extend_from_slice(name);
                    buf.make_ascii_lowercase();
                    lowered_names.push(crate::http2::NameSlot::Owned(buf));
                } else {
                    lowered_names.push(crate::http2::NameSlot::Borrowed(name));
                }
            }

            let mut header_list: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(headers.len() + 1);
            header_list.push((b":status", status_str, false));
            for (slot, (_, value)) in lowered_names.iter().zip(headers.iter()) {
                header_list.push((slot.as_slice(), value.as_ref(), false));
            }

            let header_block = self
                .hpack_encoder
                .encode(&header_list)
                .map_err(|e| Http2Error::HpackEncode(e.to_string()))?;

            // HPACK エンコード完了（`header_list` の借用終了）後、小文字化に使った
            // プールバッファをここで返却する。
            for slot in lowered_names {
                if let crate::http2::NameSlot::Owned(buf) = slot {
                    crate::pool::lowered_header_name_buf_put(buf);
                }
            }

            header_block
        };

        self.frame_encoder.encode_headers_into(
            &mut self.write_buf,
            stream_id,
            &header_block,
            end_stream,
            true, // end_headers
            None,
        );

        if flush {
            self.flush_write_buf().await?;
        }

        // ストリーム状態を更新
        if let Some(stream) = self.streams.get(stream_id) {
            stream.send_headers(end_stream)?;
        }

        Ok(())
    }

    /// 制御フレームのレート制限をチェック
    ///
    /// PING, SETTINGS, WINDOW_UPDATE(stream_id=0) などの制御フレームを
    /// 対象としてレート制限を適用。
    fn check_control_frame_rate(&mut self) -> Http2Result<()> {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.control_frame_window_start);

        if elapsed.as_secs() >= 1 {
            // ウィンドウをリセット
            self.control_frame_count = 1;
            self.control_frame_window_start = now;
        } else {
            self.control_frame_count += 1;

            // 閾値超過チェック
            if self.control_frame_count > self.local_settings.max_control_frames_per_second {
                ftlog::warn!(
                    "[HTTP/2] Control frame flood detected: {} frames in 1 second (limit: {})",
                    self.control_frame_count,
                    self.local_settings.max_control_frames_per_second
                );
                return Err(Http2Error::connection_error(
                    Http2ErrorCode::EnhanceYourCalm,
                    "Control frame rate limit exceeded",
                ));
            }
        }

        Ok(())
    }

    /// GOAWAY を処理 (RFC 7540 Section 6.8)
    ///
    /// GOAWAY 受信後は last_stream_id より大きい ID のストリームを
    /// 開始してはならない。
    fn handle_goaway(
        &mut self,
        last_stream_id: u32,
        error_code: u32,
        debug_data: &[u8],
    ) -> Http2Result<()> {
        self.goaway_received = true;
        self.goaway_last_stream_id = Some(last_stream_id);

        // ストリームマネージャーにも GOAWAY 状態を伝播
        self.streams.set_goaway_last_stream_id(last_stream_id);

        // エラーコードが 0 以外の場合はログを出力
        if error_code != 0 {
            // B-318: 相手の送るデバッグデータは改行・制御文字をエスケープし、長さも切って書く
            // （そのまま書くとログの行を偽造できた。F36）
            ftlog::warn!(
                "HTTP/2 GOAWAY received: error_code={}, last_stream_id={}, debug={}",
                error_code,
                last_stream_id,
                debug_data[..debug_data.len().min(256)].escape_ascii()
            );
        } else {
            ftlog::debug!("HTTP/2 GOAWAY received: last_stream_id={}", last_stream_id);
        }

        Ok(())
    }

    /// RST_STREAM を処理 (Rapid Reset 対策付き)
    ///
    /// CVE-2023-44487 (Rapid Reset) 対策として、RST_STREAM のレート制限を実装。
    /// 閾値を超えた場合は ENHANCE_YOUR_CALM (0xb) エラーで接続を切断。
    fn handle_rst_stream(&mut self, stream_id: u32, error_code: u32) -> Http2Result<()> {
        // レート制限チェック (Rapid Reset 対策)
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.rst_stream_window_start);

        if elapsed.as_secs() >= 1 {
            // ウィンドウをリセット
            self.rst_stream_count = 1;
            self.rst_stream_window_start = now;
        } else {
            self.rst_stream_count += 1;

            // 閾値超過チェック
            if self.rst_stream_count > self.local_settings.max_rst_stream_per_second {
                ftlog::warn!(
                    "[HTTP/2] Rapid Reset attack detected: {} RST_STREAM frames in 1 second (limit: {})",
                    self.rst_stream_count,
                    self.local_settings.max_rst_stream_per_second
                );
                return Err(Http2Error::connection_error(
                    Http2ErrorCode::EnhanceYourCalm,
                    "RST_STREAM rate limit exceeded",
                ));
            }
        }

        if let Some(stream) = self.streams.get(stream_id) {
            stream.recv_rst_stream(error_code);
        }
        Ok(())
    }

    /// PRIORITY を処理
    fn handle_priority(
        &mut self,
        stream_id: u32,
        priority: crate::http2::frame::types::PrioritySpec,
    ) -> Http2Result<()> {
        if let Some(stream) = self.streams.get(stream_id) {
            stream.dependency = priority.dependency;
            stream.weight = priority.weight;
            stream.exclusive = priority.exclusive;
        }
        Ok(())
    }

    /// gRPC レスポンスを送信 (トレイラー付き)
    ///
    /// gRPC プロトコルでは、レスポンス終了時に grpc-status と grpc-message を
    /// HTTP/2 トレイラーとして送信する必要があります。
    ///
    /// # 引数
    /// * `stream_id` - ストリーム ID
    /// * `headers` - レスポンスヘッダー (content-type 等)
    /// * `body` - レスポンスボディ (gRPC フレーム済み)
    /// * `grpc_status` - gRPC ステータスコード (0 = OK)
    /// * `grpc_message` - gRPC エラーメッセージ (オプション)
    #[cfg(feature = "grpc")]
    pub async fn send_grpc_response(
        &mut self,
        stream_id: u32,
        headers: &[(&[u8], &[u8])],
        body: Option<&[u8]>,
        grpc_status: u32,
        grpc_message: Option<&str>,
    ) -> Http2Result<()> {
        // 1. HEADERS フレーム送信 (200 OK + content-type: application/grpc)
        let mut header_list: Vec<(&[u8], &[u8], bool)> = Vec::with_capacity(headers.len() + 2);
        header_list.push((b":status", b"200", false));
        header_list.push((b"content-type", b"application/grpc+proto", false));

        for &(name, value) in headers {
            header_list.push((name, value, false));
        }

        let header_block = self
            .hpack_encoder
            .encode(&header_list)
            .map_err(|e| Http2Error::HpackEncode(e.to_string()))?;

        // HEADERS with end_stream=false (body + trailers follow)。連結バッファへ積み、
        // フラッシュせず続く DATA と 1 回の書き込みにまとめる（送信ホットパス最適化）。
        self.frame_encoder.encode_headers_into(
            &mut self.write_buf,
            stream_id,
            &header_block,
            false, // end_stream
            true,  // end_headers
            None,
        );

        // ストリーム状態を更新
        if let Some(stream) = self.streams.get(stream_id) {
            stream.send_headers(false)?;
        }

        // 2. DATA フレーム送信（send_data が末尾でまとめてフラッシュする）
        if let Some(body) = body {
            if !body.is_empty() {
                self.send_data(stream_id, body, false).await?;
            } else {
                // 空ボディ: HEADERS を先に送出しておく（トレイラーは別途送出）。
                self.flush_write_buf().await?;
            }
        } else {
            self.flush_write_buf().await?;
        }

        // 3. TRAILERS フレーム送信 (grpc-status, grpc-message)
        self.send_grpc_trailers(stream_id, grpc_status, grpc_message)
            .await
    }

    /// 任意のトレーラ（名前は小文字）を END_STREAM 付き HEADERS として連結バッファへ積む（ハンドラの
    /// ストリーミング応答、F-197）。即送出しない（B-333: 応答ごとに `send(2)` を 2 回呼んでいた）。
    /// 先に積んだ DATA の後ろへ並ぶので、送出の順序は積んだ順のまま。
    #[cfg(feature = "handler")]
    pub fn queue_trailers<K, V>(&mut self, stream_id: u32, trailers: &[(K, V)]) -> Http2Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        let trailer_list: Vec<(&[u8], &[u8], bool)> = trailers
            .iter()
            .map(|(n, v)| (n.as_ref(), v.as_ref(), false))
            .collect();
        let trailer_block = self
            .hpack_encoder
            .encode(&trailer_list)
            .map_err(|e| Http2Error::HpackEncode(e.to_string()))?;
        self.frame_encoder.encode_headers_into(
            &mut self.write_buf,
            stream_id,
            &trailer_block,
            true,
            true,
            None,
        );
        if let Some(stream) = self.streams.get(stream_id) {
            stream.send_headers(true)?;
        }
        Ok(())
    }

    /// gRPC トレイラーを送信
    ///
    /// grpc-status と grpc-message をトレイラーとして送信し、
    /// ストリームを END_STREAM でクローズします。
    #[cfg(feature = "grpc")]
    pub async fn send_grpc_trailers(
        &mut self,
        stream_id: u32,
        grpc_status: u32,
        grpc_message: Option<&str>,
    ) -> Http2Result<()> {
        self.queue_grpc_trailers(stream_id, grpc_status, grpc_message)?;
        self.flush_write_buf().await
    }

    /// gRPC トレイラーを連結バッファへ積む（送出は次の `flush_write_buf`。B-333）
    #[cfg(feature = "grpc")]
    pub fn queue_grpc_trailers(
        &mut self,
        stream_id: u32,
        grpc_status: u32,
        grpc_message: Option<&str>,
    ) -> Http2Result<()> {
        use crate::grpc::status::{GrpcStatus, GrpcStatusCode};

        let code = GrpcStatusCode::from_u8(grpc_status as u8).unwrap_or(GrpcStatusCode::Unknown);

        let status = if let Some(msg) = grpc_message {
            GrpcStatus::error(code, msg)
        } else {
            GrpcStatus::from_code(code)
        };
        let trailers = status.to_trailers();

        // トレイラーをエンコード
        let trailer_list: Vec<(&[u8], &[u8], bool)> = trailers
            .iter()
            .map(|(n, v)| (n.as_slice(), v.as_slice(), false))
            .collect();

        let trailer_block = self
            .hpack_encoder
            .encode(&trailer_list)
            .map_err(|e| Http2Error::HpackEncode(e.to_string()))?;

        // HEADERS (as trailers) with end_stream=true
        self.frame_encoder.encode_headers_into(
            &mut self.write_buf,
            stream_id,
            &trailer_block,
            true, // end_stream
            true, // end_headers
            None,
        );

        // ストリーム状態を更新
        if let Some(stream) = self.streams.get(stream_id) {
            stream.send_headers(true)?;
            if let Some(grpc_state) = stream.grpc_state_mut() {
                grpc_state.on_trailers_sent();
            }
        }

        Ok(())
    }
    ///
    /// フロー制御ウィンドウを考慮してデータを分割送信します。
    /// ウィンドウが不足した場合は WINDOW_UPDATE を待機します。
    pub async fn send_data(
        &mut self,
        stream_id: u32,
        data: &[u8],
        end_stream: bool,
    ) -> Http2Result<()> {
        let max_frame_size = self.remote_settings.max_frame_size as usize;
        let mut offset = 0;
        let mut window_update_wait_count = 0;
        const MAX_WINDOW_UPDATE_WAITS: usize = 100; // 無限ループ防止

        while offset < data.len() {
            // 送信可能な最大サイズを計算（フレームサイズとウィンドウの両方を考慮）
            let remaining = data.len() - offset;

            // ストリームウィンドウを取得
            let stream_window = self
                .streams
                .get_ref(stream_id)
                .map(|s| s.send_window)
                .unwrap_or(0);

            // コネクションとストリームの両方のウィンドウを考慮
            let available_window = self.conn_send_window.min(stream_window).max(0) as usize;

            if available_window == 0 {
                // ウィンドウが0の場合、WINDOW_UPDATEを待つ。ブロックする前に、連結バッファに
                // 溜めた DATA を必ず送出しておく（順序保証 + 相手のウィンドウ回復を促す）。
                self.flush_write_buf().await?;

                window_update_wait_count += 1;
                if window_update_wait_count > MAX_WINDOW_UPDATE_WAITS {
                    return Err(Http2Error::stream_error(
                        stream_id,
                        Http2ErrorCode::FlowControlError,
                        "Flow control window exhausted after max waits",
                    ));
                }

                // WINDOW_UPDATE フレームを読み込む
                match self.read_frame().await {
                    Ok(frame) => {
                        // WINDOW_UPDATE の処理
                        if let Frame::WindowUpdate {
                            stream_id: wid,
                            increment,
                        } = frame
                        {
                            self.handle_window_update(wid, increment)?;
                        } else {
                            // 他のフレームも処理（PING、SETTINGS など）
                            let _ = self.process_frame(frame).await;
                        }
                    }
                    Err(Http2Error::ConnectionClosed) => {
                        return Err(Http2Error::ConnectionClosed);
                    }
                    Err(e) => {
                        // 読み取りエラーの場合は続行を試みる
                        if !matches!(e, Http2Error::Io(ref io_err) if io_err.kind() == io::ErrorKind::WouldBlock)
                        {
                            return Err(e);
                        }
                    }
                }
                continue;
            }

            // 送信可能なチャンクサイズを決定
            let chunk_len = remaining.min(max_frame_size).min(available_window);
            let is_last = offset + chunk_len >= data.len();
            let chunk = &data[offset..offset + chunk_len];
            let len = chunk.len() as i32;

            // ウィンドウを減少
            self.conn_send_window -= len;
            if let Some(stream) = self.streams.get(stream_id) {
                stream.send_window -= len;
            }

            // DATA フレームを連結バッファへ追記（per-frame Vec 確保を排除）。HEADERS と
            // 同一バッファに載せることで 1 レスポンスの書き込みを 1 回にまとめる。
            self.frame_encoder.encode_data_into(
                &mut self.write_buf,
                stream_id,
                chunk,
                end_stream && is_last,
            );

            // 連結バッファが閾値を超えたら途中フラッシュしてメモリを抑え、送信をパイプライン化。
            if self.write_buf.len() >= WRITE_BUF_FLUSH_THRESHOLD {
                self.flush_write_buf().await?;
            }

            offset += chunk_len;
            window_update_wait_count = 0; // 送信成功したのでリセット
        }

        // 空ボディ + END_STREAM: 上のループは data.len()==0 で回らないため、ここで
        // 0 長 DATA フレームを明示送出して END_STREAM を伝える。ストリーミング転送
        // （F-32）でバックエンドが content-length 未達で切断した際などの終端クローズに使う。
        if data.is_empty() && end_stream {
            self.frame_encoder
                .encode_data_into(&mut self.write_buf, stream_id, &[], true);
        }

        // 連結バッファに残ったフレーム（HEADERS + 全 DATA）を 1 回で送出する。
        self.flush_write_buf().await?;

        // 状態更新
        if end_stream {
            if let Some(stream) = self.streams.get(stream_id) {
                stream.send_end_stream()?;
            }
        }

        Ok(())
    }

    /// `stream_id` から後のストリームを処理しない（最初の呼び出しだけが効く）。この後に送る GOAWAY は、それより前の番号を
    /// 最後に処理したストリームとして伝える（クライアントは、断られた要求を別の接続でやり直せる。RFC 9113 §6.8）
    // B-1251
    #[cfg(feature = "mesh")]
    pub(crate) fn refuse_from(&mut self, stream_id: u32) {
        if self.refused_from == 0 {
            self.refused_from = stream_id;
        }
    }

    /// GOAWAY を送信
    pub async fn send_goaway(
        &mut self,
        error_code: Http2ErrorCode,
        debug_data: &[u8],
    ) -> Http2Result<()> {
        // B-1251: 断りの NO_ERROR の後の接続のエラーは、理由を伝えるためにもう 1 回送る（RFC 9113 §6.8。最後の番号は
        // 同じ `refused_from` から決まるので、最初に伝えた番号を超えない）
        #[cfg(feature = "mesh")]
        let sent =
            self.goaway_sent && !(self.refusal_goaway && error_code != Http2ErrorCode::NoError);
        #[cfg(not(feature = "mesh"))]
        let sent = self.goaway_sent;
        if sent {
            return Ok(());
        }

        let last_stream_id = self.streams.max_client_stream_id();
        #[cfg(feature = "mesh")]
        let last_stream_id = match self.refused_from {
            0 => last_stream_id,
            // クライアントのストリームは奇数で、開いた番号より小さい番号は後から開けない
            first => first.saturating_sub(2),
        };
        let frame = self
            .frame_encoder
            .encode_goaway(last_stream_id, error_code as u32, debug_data);
        self.write_all(frame).await?;
        self.goaway_sent = true;
        #[cfg(feature = "mesh")]
        {
            self.refusal_goaway = self.refused_from != 0 && error_code == Http2ErrorCode::NoError;
        }

        Ok(())
    }

    /// RST_STREAM を送信
    pub async fn send_rst_stream(
        &mut self,
        stream_id: u32,
        error_code: Http2ErrorCode,
    ) -> Http2Result<()> {
        let frame = self
            .frame_encoder
            .encode_rst_stream(stream_id, error_code as u32);
        self.write_all(frame).await?;

        if let Some(stream) = self.streams.get(stream_id) {
            stream.send_rst_stream();
        }

        Ok(())
    }

    /// アイドルタイムアウトを超過したストリームをクリーンアップ (Slow Loris 対策)
    ///
    /// リクエストが完了しないストリームを検出し、RST_STREAM(CANCEL) で閉じる。
    /// この関数は定期的に呼び出す必要がある（例: 10秒ごと）。
    ///
    /// 戻り値: クリーンアップしたストリーム数
    pub async fn cleanup_idle_streams(&mut self) -> Http2Result<usize> {
        let timeout_secs = self.local_settings.stream_idle_timeout_secs;

        // タイムアウトが0の場合は無効
        if timeout_secs == 0 {
            return Ok(0);
        }

        let idle_streams = self.streams.get_idle_streams(timeout_secs);
        let count = idle_streams.len();

        for stream_id in idle_streams {
            ftlog::debug!(
                "[HTTP/2] Closing idle stream {} (timeout: {}s)",
                stream_id,
                timeout_secs
            );
            self.send_rst_stream(stream_id, Http2ErrorCode::Cancel)
                .await?;
        }

        if count > 0 {
            ftlog::info!(
                "[HTTP/2] Cleaned up {} idle streams (timeout: {}s)",
                count,
                timeout_secs
            );
        }

        Ok(count)
    }

    /// メインループ: フレームを読み込んで処理
    ///
    /// 各リクエストに対してデフォルトのレスポンス（200 OK）を返します。
    pub async fn run_simple(&mut self) -> Http2Result<()> {
        loop {
            // GOAWAY 受信後は新しいストリームを受け付けない
            if self.goaway_received {
                break;
            }

            // フレームを読み込み
            let frame = match self.read_frame().await {
                Ok(f) => f,
                Err(Http2Error::ConnectionClosed) => break,
                Err(Http2Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => {
                    // エラー時は GOAWAY を送信
                    let _ = self
                        .send_goaway(e.error_code(), e.to_string().as_bytes())
                        .await;
                    return Err(e);
                }
            };

            // フレームを処理
            match self.process_frame(frame).await {
                Ok(Some(req)) if !req.body_pending => {
                    // リクエストが完了 - デフォルトレスポンスを送信
                    let headers: &[(&[u8], &[u8])] =
                        &[(b"content-type", b"text/plain"), (b"server", b"veil/http2")];
                    if let Err(e) = self
                        .send_response(req.stream_id, 200, headers, Some(b"HTTP/2 OK"))
                        .await
                    {
                        // ストリームエラーの場合は RST_STREAM を送信
                        if let Some(id) = e.rst_stream_id() {
                            let _ = self.send_rst_stream(id, e.error_code()).await;
                        } else if e.should_goaway() {
                            let _ = self
                                .send_goaway(e.error_code(), e.to_string().as_bytes())
                                .await;
                            return Err(e);
                        }
                    }
                }
                Ok(Some(_)) => {
                    // body_pending: ヘッダーのみ完了。ボディ受信を待つ（簡易サーバーは
                    // ストリーミングしないため END_STREAM まで蓄積させる）。
                }
                Ok(None) => {
                    // フレーム処理完了、次のフレームへ
                }
                Err(e) => {
                    if e.should_goaway() {
                        let _ = self
                            .send_goaway(e.error_code(), e.to_string().as_bytes())
                            .await;
                        return Err(e);
                    } else if let Some(id) = e.rst_stream_id() {
                        let _ = self.send_rst_stream(id, e.error_code()).await;
                    }
                }
            }

            // クリーンアップ
            self.streams.cleanup_closed();
        }

        Ok(())
    }

    /// ストリームを取得
    pub fn get_stream(&self, stream_id: u32) -> Option<&Stream> {
        self.streams.get_ref(stream_id)
    }

    /// 要求の受信が止まったストリーム（[`StreamManager::collect_stalled_receiving`]）を `out` へ集める。
    /// 既定の秒数は `[http2] stream_idle_timeout_secs`（B-276）。
    pub fn collect_stalled_receiving_streams(&self, out: &mut Vec<u32>) {
        self.streams.collect_stalled_receiving(
            self.local_settings.stream_idle_timeout_secs,
            self.conn_window_reopened,
            out,
        );
    }

    /// ストリームの要求の受信を打ち切るまでの秒数を設定する（ルートの `client_body_timeout_secs`。B-274）
    pub fn set_stream_recv_timeout(&mut self, stream_id: u32, secs: u64) {
        if let Some(s) = self.streams.get(stream_id) {
            s.set_recv_timeout(secs);
        }
    }

    /// ストリームの最終アクティビティを今にする（こちらの都合で受信を止めている間は打ち切らない）
    pub fn touch_stream(&mut self, stream_id: u32) {
        if let Some(s) = self.streams.get(stream_id) {
            s.update_activity();
        }
    }

    /// 要求の受信が続いているストリームがあるか（[`StreamManager::has_receiving`]）
    pub fn has_receiving_streams(&self) -> bool {
        self.streams.has_receiving()
    }

    /// 開いているストリームが無いか（`cleanup_closed` の後に見る）
    pub fn has_no_streams(&self) -> bool {
        self.streams.is_empty()
    }

    /// ストリームを可変で取得
    pub fn get_stream_mut(&mut self, stream_id: u32) -> Option<&mut Stream> {
        self.streams.get(stream_id)
    }

    /// 基盤ストリームへの参照を取得
    pub fn get_inner(&self) -> &S {
        &self.stream
    }

    /// クローズ済みストリームをクリーンアップ（外部からアクセス可能）
    pub fn cleanup_closed(&mut self) {
        self.streams.cleanup_closed();
    }

    /// DATA フレームを送信ウィンドウの許す範囲だけ連結バッファへ積む（await しない、F-116）。
    ///
    /// `min(コネクション送信ウィンドウ, ストリーム送信ウィンドウ)` の範囲を
    /// `max_frame_size` で分割して `write_buf` へ追記し、両ウィンドウを減算して
    /// **積めたバイト数を返す**。I/O（読み書き）は一切行わず、実際の送出はメインループが
    /// [`flush_write_buf`](Self::flush_write_buf) で明示的に行う。
    ///
    /// - END_STREAM は「`data` の残り全量を積み切った」場合のみ、最終バイトを運ぶフレームに
    ///   付与する。ウィンドウ不足で途中までしか積めなかった場合は付与せず、呼び出し側が
    ///   WINDOW_UPDATE 受信後に残りを再度渡す（END_STREAM 遅延）。
    /// - `data` が空で `end_stream=true` の場合は 0 長の END_STREAM DATA フレームを積む
    ///   （空ボディの終端クローズ用）。
    ///
    /// 既存の [`send_data`](Self::send_data)（ウィンドウ枯渇時に内部で `read_frame` する
    /// ブロッキング版）はクライアント/非多重化経路用に無改変で残す。
    pub fn queue_data_frames(
        &mut self,
        stream_id: u32,
        data: &[u8],
        end_stream: bool,
    ) -> Http2Result<usize> {
        self.queue_data_inner(stream_id, data, None, end_stream)
    }

    /// [`queue_data_frames`](Self::queue_data_frames) と同じだが、本体の持ち主（`Bytes`）を受け取る。FreeBSD の
    /// 平文 h2c（[`enable_zero_copy`](Self::enable_zero_copy) 済み）で本体が静的コンテンツキャッシュの共有メモリ
    /// なら、本体をコピーせずに `sendfile(2)` で送る。それ以外は `queue_data_frames` と同じ。
    pub fn queue_data_frames_bytes(
        &mut self,
        stream_id: u32,
        data: &Bytes,
        end_stream: bool,
    ) -> Http2Result<usize> {
        self.queue_data_inner(stream_id, data, Some(data), end_stream)
    }

    fn queue_data_inner(
        &mut self,
        stream_id: u32,
        data: &[u8],
        #[cfg_attr(
            not(all(target_os = "freebsd", feature = "cache")),
            allow(unused_variables)
        )]
        owner: Option<&Bytes>,
        end_stream: bool,
    ) -> Http2Result<usize> {
        // ゼロコピーで送れる本体なら、その共有メモリの fd と先頭のオフセット
        #[cfg(all(target_os = "freebsd", feature = "cache"))]
        let zc_src = match (self.zc_sock, owner) {
            (Some(_), Some(_)) if data.len() >= ZC_MIN_CHUNK => crate::cache::shm::lookup(data),
            _ => None,
        };
        // 空ボディ + END_STREAM: 0 長 DATA フレームで終端を伝える（send_data と同挙動）。
        if data.is_empty() {
            if end_stream {
                self.frame_encoder
                    .encode_data_into(&mut self.write_buf, stream_id, &[], true);
                if let Some(stream) = self.streams.get(stream_id) {
                    stream.send_end_stream()?;
                }
            }
            return Ok(0);
        }

        let max_frame_size = self.remote_settings.max_frame_size as usize;
        let mut offset = 0;

        while offset < data.len() {
            // ストリームウィンドウを取得
            let stream_window = self
                .streams
                .get_ref(stream_id)
                .map(|s| s.send_window)
                .unwrap_or(0);

            // コネクションとストリームの両方のウィンドウを考慮
            let available_window = self.conn_send_window.min(stream_window).max(0) as usize;
            if available_window == 0 {
                // ウィンドウ枯渇: 待たずに「ここまで積めた」を返す（非ブロッキング）。
                break;
            }

            let remaining = data.len() - offset;
            let chunk_len = remaining.min(max_frame_size).min(available_window);
            let is_last = offset + chunk_len >= data.len();
            let chunk = &data[offset..offset + chunk_len];
            let len = chunk_len as i32;

            // ウィンドウを減少
            self.conn_send_window -= len;
            if let Some(stream) = self.streams.get(stream_id) {
                stream.send_window -= len;
            }

            // FreeBSD の平文 h2c: 共有メモリの本体はフレームのヘッダだけを積み、本体は flush で sendfile(2)
            #[cfg(all(target_os = "freebsd", feature = "cache"))]
            if let (Some((fd, base)), Some(owner)) = (zc_src, owner) {
                if chunk_len >= ZC_MIN_CHUNK {
                    self.frame_encoder.encode_data_header_into(
                        &mut self.write_buf,
                        stream_id,
                        chunk_len,
                        end_stream && is_last,
                    );
                    self.zc_segs.push(ZcSeg {
                        at: self.write_buf.len(),
                        fd,
                        off: base + offset as u64,
                        len: chunk_len,
                        _hold: owner.slice(offset..offset + chunk_len),
                    });
                    self.zc_bytes += chunk_len;
                    offset += chunk_len;
                    continue;
                }
            }

            // DATA フレームを連結バッファへ追記（per-frame Vec 確保を排除）。
            // END_STREAM は全量積み切りが確定した最終フレームのみに付与。
            self.frame_encoder.encode_data_into(
                &mut self.write_buf,
                stream_id,
                chunk,
                end_stream && is_last,
            );

            offset += chunk_len;
        }

        // 全量積み切って END_STREAM を付与した場合のみ状態遷移。
        if end_stream && offset == data.len() {
            if let Some(stream) = self.streams.get(stream_id) {
                stream.send_end_stream()?;
            }
        }

        Ok(offset)
    }

    /// ストリームからリクエスト情報を所有権ごと取り出す（F-116、コピーなし）。
    ///
    /// per-stream リクエストタスクへ conn 非依存でリクエストを引き渡すため、
    /// `Stream` に蓄積された疑似ヘッダー・通常ヘッダー・ボディを `std::mem::take` で
    /// 移動する（クローンしない）。ストリーム自体は `StreamManager` に残り、
    /// 状態遷移・フロー制御・`cleanup_closed` は従来どおり機能する。
    ///
    /// ストリームが存在しない場合は `None`。`:scheme` 等の抽出対象外の疑似ヘッダーは
    /// `headers` にそのまま残る（呼び出し側は従来どおり `:` プレフィックスで除外できる）。
    pub fn take_request_parts(&mut self, stream_id: u32) -> Option<H2RequestParts> {
        let stream = self.streams.get(stream_id)?;
        let all_headers = std::mem::take(&mut stream.request_headers);
        #[cfg(feature = "wasm")]
        let trailers = std::mem::take(&mut stream.request_trailers);
        let body = std::mem::take(&mut stream.request_body);

        let mut method = bytes::Bytes::new();
        let mut path = bytes::Bytes::new();
        let mut authority = None;
        let mut protocol = None;
        let mut headers = Vec::with_capacity(all_headers.len());
        // B-482: 要求ヘッダの大きさ（名前と値の合計。擬似ヘッダを含む。HTTP/3 と同じ数え方）と、擬似ヘッダを除く数
        let mut header_size = 0usize;
        let mut header_count = 0usize;
        for h in all_headers {
            header_size += h.name.len() + h.value.len();
            header_count += usize::from(!h.name.starts_with(b":"));
            match h.name.as_ref() {
                b":method" => method = h.value,
                b":path" => path = h.value,
                b":authority" => authority = Some(h.value),
                // 拡張 CONNECT（F-288。検査で 0x8 を広告した接続の CONNECT にだけ許している）
                b":protocol" => protocol = Some(h.value),
                _ => headers.push(h),
            }
        }

        Some(H2RequestParts {
            method,
            path,
            authority,
            protocol,
            headers,
            header_size,
            header_count,
            body,
            #[cfg(feature = "wasm")]
            trailers,
        })
    }
}

impl<S: crate::runtime::handle::AsRawFd> Http2Connection<S> {
    /// 基盤ストリームの生ファイルディスクリプタ（Windows はソケットハンドル）を取得する
    /// （F-116）。
    ///
    /// HTTP/2 多重化メインループが `wait_readable_fd`（`POLL_ADD`）でソケット可読を
    /// 待機するために使う（`ReadFuture` の drop は既読データを破棄するため、
    /// `read` と notify の `select` は禁止。データ転送を伴わない POLL_ADD で待つ）。
    pub fn raw_fd(&self) -> crate::runtime::handle::RawFd {
        self.stream.as_raw_fd()
    }
}

impl<S: crate::runtime::io::BufferedReadState> Http2Connection<S> {
    /// 「POLLIN では通知されない、既に手元にある未消費入力」が残っているか（F-116）。
    ///
    /// 読み込みバッファ（`read_buf[buf_start..buf_end]`）の未消化バイト、または基盤
    /// ストリームの復号済み/先読みバッファ
    /// （[`BufferedReadState::has_buffered_read_data`]）のいずれかが残っていれば `true`。
    /// メインループはこれが `false` のときのみ `wait_readable_fd` で待機してよい
    /// （さもないと既読データが残ったまま POLLIN を待ってデッドロックする）。
    pub fn has_pending_input(&self) -> bool {
        self.buf_end > self.buf_start || self.stream.has_buffered_read_data()
    }

    /// 基盤ストリームに復号済み/先読みバッファが残っているか（F-116）。
    ///
    /// TLS フォールバック経路では復号済み平文がストリーム内部に滞留し、POLLIN では
    /// 通知されない。メインループはこれが `true` の間 `wait_readable_fd` を当てにできず、
    /// `fill_read_buf` で能動的に読み出す必要がある（`read_buf` の未消化バイト＝分割フレーム
    /// 待ちとは区別する。後者は POLLIN が発火するため通常の待機で拾える）。
    pub fn has_stream_buffered_read_data(&self) -> bool {
        self.stream.has_buffered_read_data()
    }

    /// 読み込みバッファに未処理のバイト（分割フレームの続き待ち）があるか（B-119 / F-187:
    /// これが `true` の接続はアイドルとみなさない）。
    pub fn has_partial_frame(&self) -> bool {
        self.buf_end > self.buf_start
    }
}

/// 処理済みリクエスト
#[derive(Debug)]
pub struct ProcessedRequest {
    /// ストリーム ID
    pub stream_id: u32,
    /// ヘッダーは完了したがボディ（DATA フレーム）が継続中かどうか。
    ///
    /// `true` の場合、HEADERS（+ CONTINUATION）が完了し疑似ヘッダーがデコード済みだが、
    /// END_STREAM はまだ受信していない（リクエストボディが後続する）ことを示す。
    /// F-32 リクエスト方向ストリーミングの起点で、呼び出し側はこの時点でバックエンド
    /// 接続を開始し DATA フレームを逐次転送できる。ストリーミング非適格なら呼び出し側は
    /// 無視してよく、その場合 DATA は従来どおり `Stream::request_body` に蓄積され、
    /// END_STREAM 受信時に `body_pending: false` の `ProcessedRequest` が返る。
    pub body_pending: bool,
}

/// 分けて送られた `cookie` のフィールド（RFC 9113 §8.2.3 の crumb）を `"; "` でつないで 1 つにする（B-489）。
///
/// HTTP/1.1 の上流へ複数の `Cookie` 行で渡すと、1 行目しか読まない実装がある（RFC 6265 §5.4 は 1 行に限る）。
/// ルートの条件・一貫性ハッシュの `cookie:` キー・Proxy-Wasm も 1 つ目のかけらしか見ていなかった。2 つ以上あるときだけ
/// つなぐ（ブラウザはかけらに分けて送ることが多い）。名前は小文字であることを検査で確かめてある
pub(crate) fn merge_cookie_crumbs(headers: &mut Vec<crate::http2::hpack::HeaderField>) {
    let mut first = None;
    let mut crumbs = 0usize;
    let mut total = 0usize;
    for (i, h) in headers.iter().enumerate() {
        if h.name.as_ref() == b"cookie" {
            first.get_or_insert(i);
            crumbs += 1;
            total += h.value.len();
        }
    }
    let Some(first) = first else {
        return;
    };
    if crumbs < 2 {
        return;
    }
    let mut merged = bytes::BytesMut::with_capacity(total + 2 * (crumbs - 1));
    for (n, h) in headers
        .iter()
        .filter(|h| h.name.as_ref() == b"cookie")
        .enumerate()
    {
        if n > 0 {
            merged.extend_from_slice(b"; ");
        }
        merged.extend_from_slice(&h.value);
    }
    headers[first].value = merged.freeze();
    let mut i = 0usize;
    headers.retain(|h| {
        let keep = i == first || h.name.as_ref() != b"cookie";
        i += 1;
        keep
    });
}

/// ストリームから所有権ごと取り出したリクエスト情報（F-116）。
///
/// [`Http2Connection::take_request_parts`] が `Stream` の蓄積状態から `std::mem::take` で
/// 移動して構築する（クローンなし）。per-stream リクエストタスクは本構造体だけを受け取り、
/// `Http2Connection` に触れずにルーティング・バックエンド往復を実行できる。
#[derive(Debug)]
pub struct H2RequestParts {
    /// `:method` 疑似ヘッダーの値。デコーダのアリーナ由来 `Bytes`
    /// （参照カウント clone のみでここまで運ばれる、R2/F-165）。
    pub method: bytes::Bytes,
    /// `:path` 疑似ヘッダーの値（`method` と同様、R2/F-165）。
    pub path: bytes::Bytes,
    /// `:authority` 疑似ヘッダーの値（無ければ `None`。host ヘッダーへの
    /// フォールバックは呼び出し側で行う）。
    pub authority: Option<bytes::Bytes>,
    /// `:protocol` 疑似ヘッダーの値（拡張 CONNECT のときだけ `Some`。F-288）
    pub protocol: Option<bytes::Bytes>,
    /// 抽出済み疑似ヘッダー（`:method`/`:path`/`:authority`）以外のヘッダー一覧
    /// （`:scheme` 等の残余疑似ヘッダーを含む）。
    pub headers: Vec<crate::http2::hpack::HeaderField>,
    /// 要求ヘッダの大きさ（復号した後の名前と値の合計。擬似ヘッダを含む。B-482）
    pub header_size: usize,
    /// 擬似ヘッダを除くフィールドの数（B-482）
    pub header_count: usize,
    /// 蓄積済みリクエストボディ（`Stream::request_body` からの移動。
    /// `freeze()` でゼロコピーに `Bytes` 化できる）。
    pub body: bytes::BytesMut,
    /// リクエストトレイラー（`Stream::request_trailers` からの移動。gRPC 等が
    /// 使う 2 番目の HEADERS。通常のリクエストでは空、F-133）。wasm feature 無効時は
    /// 誰も読まないためフィールド自体を無くす（dead_code 回避）。
    #[cfg(feature = "wasm")]
    pub trailers: Vec<crate::http2::hpack::HeaderField>,
}

// ====================
// F-279: 接続状態機械の fuzz（`fuzz_api::http2_connection_state_smoke`。ホットパス外）
// ====================

/// 渡されたバイト列を少しずつ返し、書いたものは捨てるソケット（fuzz 専用）。
struct FuzzIo {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
}

impl AsyncReadRent for FuzzIo {
    async fn read<T: crate::runtime::buf::IoBufMut>(
        &mut self,
        mut buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        let n = (self.data.len() - self.pos)
            .min(self.chunk)
            .min(buf.bytes_total());
        // SAFETY: 書き込み先は buf の容量の内側（n <= bytes_total）。
        unsafe {
            std::ptr::copy_nonoverlapping(self.data.as_ptr().add(self.pos), buf.write_ptr(), n);
            buf.set_init(n);
        }
        self.pos += n;
        (Ok(n), buf)
    }
}

impl crate::runtime::io::AsyncWriteRent for FuzzIo {
    async fn write<T: crate::runtime::buf::IoBuf>(
        &mut self,
        buf: T,
    ) -> crate::runtime::io::BufResult<usize, T> {
        let n = buf.bytes_init();
        (Ok(n), buf)
    }
    async fn shutdown(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// クライアントのプリフェースの後ろに `data` を続けて `Http2Connection` に流し、フレームを処理するたびに
/// 資源の上限（HPACK の動的表・同時ストリーム数・CONTINUATION で溜めるヘッダブロック）を確かめる。
/// 先頭の 1 バイトは読み取りの区切りの大きさ（1〜256 バイト）。panic・上限超過を不具合とする。
pub(crate) fn fuzz_connection_state(data: &[u8]) {
    let Some((&chunk, rest)) = data.split_first() else {
        return;
    };
    let mut input = CONNECTION_PREFACE.to_vec();
    input.extend_from_slice(rest);
    let io = FuzzIo {
        data: input,
        pos: 0,
        chunk: chunk as usize + 1,
    };
    let settings = Http2Settings::default();
    futures::executor::block_on(async {
        let mut conn = Http2Connection::new(io, settings.clone());
        if conn.handshake().await.is_err() {
            return;
        }
        for _ in 0..4096 {
            let Ok(frame) = conn.read_frame().await else {
                return;
            };
            if let Err(e) = conn.process_frame(frame).await {
                if e.should_goaway() {
                    return;
                }
            }
            let table = conn.hpack_decoder.dynamic_table();
            assert!(table.size() <= table.max_size());
            assert!(table.max_size() <= settings.header_table_size as usize);
            assert!(conn.streams.active_stream_count() <= settings.max_concurrent_streams as usize);
            if let Some(id) = conn.streams.receiving_headers_stream() {
                if let Some(st) = conn.streams.get_ref(id) {
                    assert!(st.pending_header_len() <= settings.max_header_block_size);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-236 の F1: HTTP/1.1 の上流へ渡すと要求の密輸になるフィールドを拒否する
    #[test]
    fn request_headers_reject_smuggling_fields() {
        use crate::http2::hpack::HeaderField as HF;
        let req = |extra: &[(&[u8], &[u8])], method: &[u8], path: &[u8]| {
            let mut h = vec![
                HF::new(b":method".to_vec(), method.to_vec()),
                HF::new(b":scheme".to_vec(), b"https".to_vec()),
                HF::new(b":path".to_vec(), path.to_vec()),
                HF::new(b":authority".to_vec(), b"example.com".to_vec()),
            ];
            for (n, v) in extra {
                h.push(HF::new(n.to_vec(), v.to_vec()));
            }
            Http2Connection::<NullIo>::validate_request_headers(&h, 1, false, false)
        };
        assert!(req(&[(b"x-a", b"ok value")], b"GET", b"/").is_ok());
        assert!(req(&[(b"x-a", b"v\r\nx-injected: 1")], b"GET", b"/").is_err());
        assert!(req(&[(b"x-a", b"v\nx")], b"GET", b"/").is_err());
        assert!(req(&[(b"x-a", b"v\0")], b"GET", b"/").is_err());
        assert!(req(&[(b"x-a", b" lead")], b"GET", b"/").is_err());
        assert!(req(&[(b"x-a", b"trail\t")], b"GET", b"/").is_err());
        assert!(req(&[(b"x a", b"v")], b"GET", b"/").is_err());
        assert!(req(&[], b"GET /x HTTP/1.1\r\n", b"/").is_err());
        assert!(req(&[], b"GET", b"/a b").is_err());
        assert!(req(&[], b"GET", b"/a\r\nb").is_err());
    }

    /// B-556: `content-length` は検査と同じ走査で読む。値は `1*DIGIT`、重複は同じ値だけ（RFC 9110 §8.6）。不正な値は
    /// ストリームの PROTOCOL_ERROR（RFC 9113 §8.1.1）
    #[test]
    fn request_headers_content_length() {
        use crate::http2::hpack::HeaderField as HF;
        let req = |cls: &[&[u8]]| {
            let mut h = vec![
                HF::new(b":method".to_vec(), b"POST".to_vec()),
                HF::new(b":scheme".to_vec(), b"https".to_vec()),
                HF::new(b":path".to_vec(), b"/".to_vec()),
                HF::new(b":authority".to_vec(), b"example.com".to_vec()),
            ];
            for v in cls {
                h.push(HF::new(b"content-length".to_vec(), v.to_vec()));
            }
            Http2Connection::<NullIo>::validate_request_headers(&h, 1, false, false)
        };
        assert!(matches!(req(&[]), Ok((false, None))));
        assert!(matches!(req(&[b"5"]), Ok((false, Some(5)))));
        assert!(matches!(req(&[b"5", b"5"]), Ok((false, Some(5)))));
        assert!(matches!(req(&[b"5, 5"]), Ok((false, Some(5)))));
        let bads: [&[&[u8]]; 6] = [
            &[b"abc"],
            &[b"1, 2"],
            &[b"1", b"2"],
            &[b"+5"],
            &[b"18446744073709551616"],
            &[b""],
        ];
        for bad in bads {
            let e = req(bad).unwrap_err();
            assert_eq!(e.rst_stream_id(), Some(1), "{bad:?}");
            assert_eq!(e.error_code(), Http2ErrorCode::ProtocolError, "{bad:?}");
        }
        // トレーラの `content-length` は見ない
        let t = vec![HF::new(b"content-length".to_vec(), b"abc".to_vec())];
        assert!(matches!(
            Http2Connection::<NullIo>::validate_request_headers(&t, 1, true, false),
            Ok((false, None))
        ));
    }

    /// F-288: `:protocol` は 0x8 を広告したときの CONNECT だけ（RFC 8441 §4）
    #[test]
    fn request_headers_extended_connect() {
        use crate::http2::hpack::HeaderField as HF;
        let req = |fields: &[(&[u8], &[u8])], ext: bool| {
            let h: Vec<HF> = fields
                .iter()
                .map(|(n, v)| HF::new(n.to_vec(), v.to_vec()))
                .collect();
            Http2Connection::<NullIo>::validate_request_headers(&h, 1, false, ext)
        };
        let ws: &[(&[u8], &[u8])] = &[
            (b":method", b"CONNECT"),
            (b":protocol", b"websocket"),
            (b":scheme", b"https"),
            (b":path", b"/chat"),
            (b":authority", b"example.com"),
        ];
        assert!(matches!(req(ws, true), Ok((true, None))));
        // 広告していなければ未知の擬似ヘッダ
        assert!(req(ws, false).is_err());
        // CONNECT 以外・必須の擬似ヘッダの欠け・重複・不正な値
        let mut get = ws.to_vec();
        get[0] = (b":method", b"GET");
        assert!(req(&get, true).is_err());
        for i in 2..5 {
            let mut f = ws.to_vec();
            f.remove(i);
            assert!(req(&f, true).is_err());
        }
        let mut dup = ws.to_vec();
        dup.push((b":protocol", b"websocket"));
        assert!(req(&dup, true).is_err());
        let mut bad = ws.to_vec();
        bad[1] = (b":protocol", b"web socket");
        assert!(req(&bad, true).is_err());
        // 通常の要求は拡張 CONNECT ではない
        let get_ok: &[(&[u8], &[u8])] = &[
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/"),
        ];
        assert!(matches!(req(get_ok, true), Ok((false, None))));
    }

    /// B-941: CONNECT の形ごとに検査を通るか。拡張 CONNECT を広告した・しない接続と、素の CONNECT を受ける（Envoy として動く
    /// メッシュ）・受けない（本体・Linkerd）プロセスの組
    #[test]
    fn b941_connect_request_forms() {
        use crate::http2::hpack::HeaderField as HF;
        type Fields = &'static [(&'static [u8], &'static [u8])];
        const PLAIN: Fields = &[(b":method", b"CONNECT"), (b":authority", b"internal:22")];
        const PATH: Fields = &[
            (b":method", b"CONNECT"),
            (b":scheme", b"https"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        const PATH_WITHOUT_AUTHORITY: Fields = &[
            (b":method", b"CONNECT"),
            (b":scheme", b"https"),
            (b":path", b"/public/x"),
        ];
        const ONLY_SCHEME: Fields = &[
            (b":method", b"CONNECT"),
            (b":scheme", b"https"),
            (b":authority", b"internal:22"),
        ];
        const ONLY_PATH: Fields = &[
            (b":method", b"CONNECT"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        const NO_AUTHORITY: Fields = &[(b":method", b"CONNECT")];
        const EXTENDED: Fields = &[
            (b":method", b"CONNECT"),
            (b":protocol", b"websocket"),
            (b":scheme", b"https"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        // メソッドは大文字と小文字を区別する（RFC 9110 §9.1）。`connect` は CONNECT でない普通の要求
        const LOWER: Fields = &[
            (b":method", b"connect"),
            (b":scheme", b"https"),
            (b":path", b"/public/x"),
            (b":authority", b"internal:22"),
        ];
        const LOWER_PLAIN: Fields = &[(b":method", b"connect"), (b":authority", b"internal:22")];
        // 検査の結果: 通れば拡張 CONNECT か、断れば RST_STREAM のコード（接続のエラーなら落ちる）
        let check = |fields: Fields, advertised: bool| {
            let h: Vec<HF> = fields
                .iter()
                .map(|(n, v)| HF::new(n.to_vec(), v.to_vec()))
                .collect();
            match Http2Connection::<NullIo>::validate_request_headers(&h, 1, false, advertised) {
                Ok((extended, _)) => Ok(extended),
                Err(Http2Error::StreamError(id, code, _)) => {
                    assert_eq!(id, 1);
                    Err(code)
                }
                Err(e) => panic!("not a stream error: {e}"),
            }
        };
        let refused = Err(Http2ErrorCode::ProtocolError);
        for allow in [false, true] {
            #[cfg(feature = "mesh")]
            let _allow = AllowConnectForTest::set(allow);
            // 素の CONNECT を受けるのは、メッシュの印が立っているときだけ
            let plain = if allow && cfg!(feature = "mesh") {
                Ok(false)
            } else {
                refused
            };
            for advertised in [false, true] {
                let at = format!("allow={allow} advertised={advertised}");
                assert_eq!(check(PLAIN, advertised), plain, "{at}");
                // 以前は `:scheme`・`:path` の両方が在る CONNECT が、普通の要求として通った
                assert_eq!(check(PATH, advertised), refused, "{at}");
                assert_eq!(check(PATH_WITHOUT_AUTHORITY, advertised), refused, "{at}");
                assert_eq!(check(ONLY_SCHEME, advertised), refused, "{at}");
                assert_eq!(check(ONLY_PATH, advertised), refused, "{at}");
                assert_eq!(check(NO_AUTHORITY, advertised), refused, "{at}");
                let extended = if advertised { Ok(true) } else { refused };
                assert_eq!(check(EXTENDED, advertised), extended, "{at}");
                assert_eq!(check(LOWER, advertised), Ok(false), "{at}");
                assert_eq!(check(LOWER_PLAIN, advertised), refused, "{at}");
            }
        }
    }

    /// 読むと EOF、書いたものは捨てるだけのソケット（フレーム処理の単体テスト用）。
    struct NullIo;

    /// B-729: 接続（読み・送りのバッファをスレッドのプールから借りている）を、スレッドの終わりまでスレッドローカルに
    /// 持たせても、スレッドは abort せずに終わる（プールが先に破棄されていたらバッファは返さずに解放する。保持が先 =
    /// プールが先に破棄される順で、直す前は abort した）。送りのバッファは借りた時点では容量が 0 で、0 のバッファは
    /// プールに触らずに捨てる（`release_h2_write_buf` の最初の分岐）ので、容量を持たせて送りのプールの返却まで通す
    fn b729_connection() -> Http2Connection<NullIo> {
        let mut conn = Http2Connection::new(NullIo, Http2Settings::default());
        conn.write_buf.reserve(64);
        conn
    }
    crate::runtime::exit_order::exit_order_tests!(b729_connection_at_thread_exit, b729_connection);

    impl crate::runtime::io::AsyncReadRent for NullIo {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            (Ok(0), buf)
        }
    }

    impl crate::runtime::io::AsyncWriteRent for NullIo {
        async fn write<T: crate::runtime::buf::IoBuf>(
            &mut self,
            buf: T,
        ) -> crate::runtime::io::BufResult<usize, T> {
            let n = buf.bytes_init();
            (Ok(n), buf)
        }
        async fn shutdown(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// F-298: 次のフレームが同じストリームの END_STREAM 付き DATA で、全量が見えているときだけ true。
    /// 覗くだけでバッファは消費しない。
    #[test]
    fn next_buffered_frame_ends_stream_needs_the_whole_final_data() {
        let enc = FrameEncoder::new(16384);
        let conn = |bytes: &[u8]| {
            Http2Connection::new_with_initial_buffer(
                NullIo,
                Http2Settings::default(),
                bytes.to_vec(),
            )
        };
        let last = enc.encode_data(1, b"hello", true);

        let mut c = conn(&last);
        assert!(c.next_buffered_frame_ends_stream(1));
        assert!(!c.next_buffered_frame_ends_stream(3), "another stream");
        assert!(matches!(
            c.try_read_frame_buffered(),
            Ok(Some(Frame::Data { .. }))
        ));
        assert!(!c.next_buffered_frame_ends_stream(1), "nothing left");

        assert!(!conn(&last[..last.len() - 1]).next_buffered_frame_ends_stream(1));
        assert!(!conn(&last[..4]).next_buffered_frame_ends_stream(1));
        assert!(!conn(&enc.encode_data(1, b"hello", false)).next_buffered_frame_ends_stream(1));
        assert!(!conn(&enc.encode_ping(&[0; 8], false)).next_buffered_frame_ends_stream(1));
    }

    /// 閉じて表から消えたストリームへの WINDOW_UPDATE・DATA は接続エラーにしない（RFC 9113 §5.1）。
    /// 開いたことの無い ID は従来どおり idle として接続エラー。
    #[test]
    fn frames_on_closed_streams_are_not_connection_errors() {
        futures::executor::block_on(async {
            let mut conn = Http2Connection::new(NullIo, Http2Settings::default());
            conn.streams.get_or_create_client_stream(1).unwrap();
            conn.streams.get_or_create_client_stream(3).unwrap();
            for id in [1, 3] {
                conn.streams.get(id).unwrap().send_rst_stream();
            }
            conn.streams.cleanup_closed();
            assert!(conn.streams.get_ref(1).is_none());

            let r = conn
                .process_frame(Frame::WindowUpdate {
                    stream_id: 1,
                    increment: 100,
                })
                .await;
            assert!(matches!(r, Ok(None)), "{:?}", r.err());

            let window = conn.conn_recv_window;
            let r = conn
                .process_frame(Frame::Data {
                    stream_id: 3,
                    end_stream: false,
                    data: vec![0u8; 1000],
                })
                .await;
            let e = r.expect_err("stream error");
            assert!(!e.should_goaway(), "must not be a connection error: {}", e);
            assert_eq!(e.rst_stream_id(), Some(3));
            // 閉じたストリームの DATA もコネクションの受信ウィンドウを消費する（補充は閾値で行う）
            assert_eq!(conn.conn_recv_window, window - 1000);

            // 一度も開いていない ID は idle
            for id in [5, 2] {
                let r = conn
                    .process_frame(Frame::WindowUpdate {
                        stream_id: id,
                        increment: 1,
                    })
                    .await;
                assert!(r.is_err_and(|e| e.should_goaway()), "stream {}", id);
            }
        });
    }

    /// B-416: ストリームのエラーで断る HEADERS のブロックも HPACK で読む。読まずに捨てると、相手のエンコーダが表に
    /// 入れたフィールドが veil の表に無く、同じ接続の後の要求のインデックスが別のフィールドを指す
    #[test]
    fn refused_header_blocks_keep_the_hpack_table_in_sync() {
        futures::executor::block_on(async {
            use crate::http2::frame::types::PrioritySpec;
            let mut conn = Http2Connection::new(NullIo, Http2Settings::default());
            let mut enc = crate::http2::hpack::HpackEncoder::new(4096);
            let headers =
                |stream_id: u32, priority: Option<PrioritySpec>, block: &[u8]| Frame::Headers {
                    stream_id,
                    end_stream: true,
                    end_headers: true,
                    priority,
                    header_block: block.to_vec(),
                };
            // 1. veil がリセットした直後（表に残る閉じたストリーム）へのトレーラ
            conn.streams.get_or_create_client_stream(1).unwrap();
            conn.streams.get(1).unwrap().send_rst_stream();
            let b = enc.encode(&[(b"x-user", b"alice", false)]).unwrap();
            let e = conn
                .process_frame(headers(1, None, &b))
                .await
                .expect_err("stream error");
            assert!(!e.should_goaway(), "{}", e);
            // 2. 自分に依存する優先度の要求
            let b = enc.encode(&[(b"x-role", b"admin", false)]).unwrap();
            let self_dep = PrioritySpec {
                dependency: 3,
                exclusive: false,
                weight: 16,
            };
            let e = conn
                .process_frame(headers(3, Some(self_dep), &b))
                .await
                .expect_err("stream error");
            assert!(!e.should_goaway(), "{}", e);
            // 3. 次の要求は相手の表のエントリをインデックスで参照する
            let b = enc
                .encode(&[
                    (b":method", b"GET", false),
                    (b":scheme", b"https", false),
                    (b":path", b"/", false),
                    (b":authority", b"example.com", false),
                    (b"x-user", b"alice", false),
                    (b"x-role", b"admin", false),
                ])
                .unwrap();
            let r = conn.process_frame(headers(5, None, &b)).await;
            assert!(matches!(r, Ok(Some(_))), "{:?}", r.err());
            let got = &conn.streams.get_ref(5).unwrap().request_headers;
            for (n, v) in [(&b"x-user"[..], &b"alice"[..]), (b"x-role", b"admin")] {
                assert!(got.iter().any(|f| f.name == n && f.value == v), "{:?}", got);
            }
            // CONTINUATION の続く断るブロックは読めないので接続のエラー
            let b = enc.encode(&[(b"x-a", b"b", false)]).unwrap();
            let e = conn
                .process_frame(Frame::Headers {
                    stream_id: 7,
                    end_stream: true,
                    end_headers: false,
                    priority: Some(PrioritySpec {
                        dependency: 7,
                        exclusive: false,
                        weight: 16,
                    }),
                    header_block: b.to_vec(),
                })
                .await
                .expect_err("connection error");
            assert!(e.should_goaway(), "{}", e);
        });
    }

    /// B-130: 表に残っているが閉じたストリーム（こちらが RST_STREAM を送った直後等）への DATA も、
    /// 閾値を超えたら接続の受信ウィンドウを補充する（補充しないと同じ接続の後続の要求が止まる）。
    #[test]
    fn data_on_closed_stream_still_in_table_replenishes_connection_window() {
        futures::executor::block_on(async {
            let mut conn = Http2Connection::new(NullIo, Http2Settings::default());
            conn.streams.get_or_create_client_stream(1).unwrap();
            conn.streams.get(1).unwrap().send_rst_stream();
            assert!(conn.streams.get_ref(1).is_some());

            let full = conn.conn_recv_window;
            let r = conn
                .process_frame(Frame::Data {
                    stream_id: 1,
                    end_stream: false,
                    data: vec![0u8; (full as usize / 2) + 1],
                })
                .await;
            let e = r.expect_err("stream error");
            assert!(!e.should_goaway(), "must not be a connection error: {}", e);
            assert_eq!(e.rst_stream_id(), Some(1));
            assert_eq!(
                conn.conn_recv_window, full,
                "connection window must be replenished"
            );
        });
    }

    // ====================
    // CONNECTION_PREFACE テスト
    // ====================

    #[test]
    fn test_connection_preface_value() {
        // HTTP/2 コネクションプリフェースの正確な値を検証
        assert_eq!(CONNECTION_PREFACE, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    }

    #[test]
    fn test_connection_preface_length() {
        // プリフェースの長さは24バイト
        assert_eq!(CONNECTION_PREFACE.len(), 24);
    }

    // ====================
    // ProcessedRequest テスト
    // ====================

    #[test]
    fn test_processed_request_creation() {
        // ProcessedRequestの作成
        let req = ProcessedRequest {
            stream_id: 1,
            body_pending: false,
        };
        assert_eq!(req.stream_id, 1);
        assert!(!req.body_pending);

        // ヘッダー完了・ボディ継続（ストリーミング起点）
        let req2 = ProcessedRequest {
            stream_id: 3,
            body_pending: true,
        };
        assert_eq!(req2.stream_id, 3);
        assert!(req2.body_pending);
    }

    #[test]
    fn test_processed_request_odd_stream_ids() {
        // クライアント開始ストリームは奇数ID
        let req = ProcessedRequest {
            stream_id: 1,
            body_pending: false,
        };
        assert!(req.stream_id % 2 == 1);

        let req2 = ProcessedRequest {
            stream_id: 5,
            body_pending: false,
        };
        assert!(req2.stream_id % 2 == 1);
    }

    // ====================
    // Http2Settings 統合テスト
    // ====================

    #[test]
    fn test_default_settings() {
        // デフォルト設定の検証
        let settings = Http2Settings::default();

        // RFC 7540 デフォルト値
        assert!(settings.max_concurrent_streams > 0);
        assert!(settings.initial_window_size > 0);
        assert!(settings.max_frame_size >= 16384); // 最小値
        assert!(settings.max_frame_size <= 16777215); // 最大値
    }

    #[test]
    fn test_settings_encode_decode() {
        // 設定のエンコード
        let settings = Http2Settings::default();
        let encoded = settings.encode();

        // エンコード結果は6の倍数（各設定は6バイト: ID 2バイト + 値 4バイト）
        assert!(encoded.len() % 6 == 0);
    }

    // ====================
    // フレームサイズ制約テスト
    // ====================

    #[test]
    fn test_frame_size_constraints() {
        // RFC 7540 Section 4.2: フレームサイズ制約
        let min_frame_size = 16384u32; // 2^14
        let max_frame_size = 16777215u32; // 2^24 - 1

        let settings = Http2Settings::default();

        assert!(settings.max_frame_size >= min_frame_size);
        assert!(settings.max_frame_size <= max_frame_size);
    }

    // ====================
    // ウィンドウサイズテスト
    // ====================

    #[test]
    fn test_window_size_constraints() {
        // RFC 7540 Section 6.9.2: ウィンドウサイズ制約
        let max_window_size = 2147483647i32; // 2^31 - 1

        let settings = Http2Settings::default();

        assert!(settings.initial_window_size > 0);
        assert!((settings.initial_window_size as i32) <= max_window_size);
    }

    // ====================
    // 送信ホットパス連結（coalescing）テスト
    // ====================
    //
    // モックストリームで `write` 呼び出し回数と送出バイト列を捕捉し、送信ホットパスの
    // フレーム連結（HEADERS + DATA を 1 回の書き込みにまとめる最適化・F-73 続き）が
    // 実際に機能していること、およびフレーム内容が RFC 準拠であることを検証する。

    use crate::runtime::buf::IoBuf;
    use crate::runtime::io::{AsyncReadRent, AsyncWriteRent, BufResult};
    use std::future::Future;

    /// 送出バイト列と write 呼び出し回数を記録するモックストリーム。
    ///
    /// - `write`: 呼び出しごとに渡されたバイト列を 1 要素として `writes` に記録する
    ///   （= 何回の書き込みに分割されたかを厳密に観測できる）。常に全長書き込み成功を返す。
    /// - `read`: 送信専用テストでは呼ばれない前提（ウィンドウ枯渇待ちに入ると呼ばれるが、
    ///   本テストは十分なウィンドウ内でのみ送信する）。呼ばれた場合は EOF(0) を返す。
    struct RecordingStream {
        writes: Vec<Vec<u8>>,
    }

    impl RecordingStream {
        fn new() -> Self {
            Self { writes: Vec::new() }
        }

        /// 記録された全書き込みを連結したバイト列。
        fn concat(&self) -> Vec<u8> {
            self.writes.iter().flatten().copied().collect()
        }
    }

    impl AsyncReadRent for RecordingStream {
        async fn read<T: crate::runtime::buf::IoBufMut>(&mut self, buf: T) -> BufResult<usize, T> {
            // 送信専用テストでは読み取りは EOF 扱い（ウィンドウ枯渇待ちに入らせない）。
            (Ok(0), buf)
        }
    }

    impl crate::runtime::io::BufferedReadState for RecordingStream {
        // モックは復号済み/先読みバッファを持たない（has_pending_input テスト用）。
        fn has_buffered_read_data(&self) -> bool {
            false
        }
    }

    impl AsyncWriteRent for RecordingStream {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let len = buf.bytes_init();
            // SAFETY: read_ptr()..len は IoBuf の初期化済み領域。write 完了までバッファは生存。
            let slice = unsafe { std::slice::from_raw_parts(buf.read_ptr(), len) };
            self.writes.push(slice.to_vec());
            (Ok(len), buf)
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// B-333: トレーラは連結バッファへ積むだけ。先に積んだ応答の後ろに並び、1 回の書き込みで出る
    #[cfg(feature = "handler")]
    #[test]
    fn queued_trailers_follow_the_response_in_one_write() {
        futures::executor::block_on(async {
            let mut conn = conn_with_open_stream(1);
            let head: [(&[u8], &[u8]); 1] = [(b"content-type", b"application/grpc")];
            conn.send_headers_buffered_end(1, 200, &head, false)
                .await
                .unwrap();
            assert_eq!(conn.queue_data_frames(1, b"payload", false).unwrap(), 7);
            let trailers: [(&[u8], &[u8]); 1] = [(b"grpc-status", b"0")];
            conn.queue_trailers(1, &trailers).unwrap();
            assert!(conn.stream.writes.is_empty(), "queued, not sent");
            conn.flush_write_buf().await.unwrap();
            assert_eq!(conn.stream.writes.len(), 1);

            let mut dec = Http2Connection::new_with_initial_buffer(
                NullIo,
                Http2Settings::default(),
                conn.stream.concat(),
            );
            let frames: Vec<Frame> =
                std::iter::from_fn(|| dec.try_read_frame_buffered().unwrap()).collect();
            assert!(matches!(
                frames[..],
                [
                    Frame::Headers {
                        end_stream: false,
                        ..
                    },
                    Frame::Data {
                        end_stream: false,
                        ..
                    },
                    Frame::Headers {
                        end_stream: true,
                        ..
                    }
                ]
            ));
        });
    }

    /// 単純な同期ドライバ（io_uring 不要な送信テスト用）。Pending は自己 wake 前提で即再試行。
    fn drive<F: Future>(mut fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => {}
            }
        }
    }

    /// 連結バイト列を HTTP/2 フレーム列 (type, flags, stream_id, payload) にパースする。
    fn parse_frames(bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 9 <= bytes.len() {
            let len = ((bytes[i] as usize) << 16)
                | ((bytes[i + 1] as usize) << 8)
                | bytes[i + 2] as usize;
            let ftype = bytes[i + 3];
            let flags = bytes[i + 4];
            let sid = u32::from_be_bytes([
                bytes[i + 5] & 0x7f,
                bytes[i + 6],
                bytes[i + 7],
                bytes[i + 8],
            ]);
            assert!(i + 9 + len <= bytes.len(), "truncated frame payload");
            let payload = bytes[i + 9..i + 9 + len].to_vec();
            out.push((ftype, flags, sid, payload));
            i += 9 + len;
        }
        assert_eq!(i, bytes.len(), "trailing bytes not frame-aligned");
        out
    }

    const FRAME_DATA: u8 = 0x0;
    const FRAME_HEADERS: u8 = 0x1;
    const FLAG_END_STREAM: u8 = 0x1;
    const FLAG_END_HEADERS: u8 = 0x4;

    /// HalfClosedRemote（= リクエスト受信済み）状態のストリームを 1 本持つ接続を用意する。
    fn conn_with_open_stream(stream_id: u32) -> Http2Connection<RecordingStream> {
        let mut conn = Http2Connection::new(RecordingStream::new(), Http2Settings::default());
        let stream = conn
            .streams
            .get_or_create_client_stream(stream_id)
            .expect("create stream");
        // リクエストを END_STREAM 付きで受信した想定（ボディ無しリクエスト）。
        stream.recv_headers(true).expect("recv_headers");
        conn
    }

    #[test]
    fn send_response_coalesces_headers_and_data_into_one_write() {
        let mut conn = conn_with_open_stream(1);
        let body = b"hello world";
        drive(conn.send_response(1, 200, &[(b"content-type", b"text/plain")], Some(body)))
            .expect("send_response");

        // HEADERS + DATA が 1 回の write に連結されていること（システムコール削減の核心）。
        assert_eq!(
            conn.stream.writes.len(),
            1,
            "HEADERS と DATA は 1 回の書き込みに連結されるべき"
        );

        let frames = parse_frames(&conn.stream.concat());
        assert_eq!(frames.len(), 2, "HEADERS + DATA の 2 フレーム");

        // 1 フレーム目: HEADERS（END_HEADERS 有・END_STREAM 無）
        assert_eq!(frames[0].0, FRAME_HEADERS);
        assert_eq!(frames[0].1 & FLAG_END_HEADERS, FLAG_END_HEADERS);
        assert_eq!(frames[0].1 & FLAG_END_STREAM, 0);
        assert_eq!(frames[0].2, 1);

        // 2 フレーム目: DATA（END_STREAM 有・ボディ一致）
        assert_eq!(frames[1].0, FRAME_DATA);
        assert_eq!(frames[1].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        assert_eq!(frames[1].2, 1);
        assert_eq!(frames[1].3, body);
    }

    #[test]
    fn send_response_empty_body_is_single_headers_frame() {
        let mut conn = conn_with_open_stream(1);
        drive(conn.send_response(1, 204, &[(b"x-test", b"1")], None)).expect("send_response");

        assert_eq!(conn.stream.writes.len(), 1, "ヘッダのみで 1 write");
        let frames = parse_frames(&conn.stream.concat());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, FRAME_HEADERS);
        // ボディ無しは HEADERS に END_STREAM が立つ。
        assert_eq!(frames[0].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        assert_eq!(frames[0].1 & FLAG_END_HEADERS, FLAG_END_HEADERS);
    }

    #[test]
    fn send_headers_buffered_then_data_coalesces_into_one_write() {
        // ストリーミング応答経路の連結（send_headers_buffered → send_data）を検証。
        let mut conn = conn_with_open_stream(1);
        let body = b"streamed-body-chunk";
        drive(async {
            conn.send_headers_buffered(1, 200, &[(b"content-type", b"application/octet-stream")])
                .await?;
            conn.send_data(1, body, true).await
        })
        .expect("streaming send");

        assert_eq!(
            conn.stream.writes.len(),
            1,
            "buffered HEADERS と続く DATA は 1 write に連結されるべき"
        );
        let frames = parse_frames(&conn.stream.concat());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0, FRAME_HEADERS);
        assert_eq!(frames[0].1 & FLAG_END_STREAM, 0);
        assert_eq!(frames[1].0, FRAME_DATA);
        assert_eq!(frames[1].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        assert_eq!(frames[1].3, body);
    }

    #[test]
    fn send_data_splits_by_max_frame_size_but_still_one_write() {
        // remote の max_frame_size を小さくし、ボディが複数 DATA フレームに分割されても
        // ウィンドウ内なら 1 write に連結され、ボディ整合性と END_STREAM 位置が正しいこと。
        let mut conn = conn_with_open_stream(1);
        conn.remote_settings.max_frame_size = 4; // 4 バイトごとに分割
        let body = b"0123456789"; // 10 バイト → 4,4,2 の 3 フレーム
        drive(async {
            conn.send_headers_buffered(1, 200, &[(b"content-type", b"text/plain")])
                .await?;
            conn.send_data(1, body, true).await
        })
        .expect("send");

        assert_eq!(conn.stream.writes.len(), 1, "閾値未満なので 1 write に連結");
        let frames = parse_frames(&conn.stream.concat());
        // HEADERS + 3 DATA
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0].0, FRAME_HEADERS);

        let data_frames: Vec<_> = frames[1..].iter().collect();
        assert_eq!(data_frames.len(), 3);
        // 各 DATA は max_frame_size 以下。
        for f in &data_frames {
            assert_eq!(f.0, FRAME_DATA);
            assert!(f.3.len() <= 4);
        }
        // END_STREAM は最後の DATA にのみ立つ。
        assert_eq!(data_frames[0].1 & FLAG_END_STREAM, 0);
        assert_eq!(data_frames[1].1 & FLAG_END_STREAM, 0);
        assert_eq!(data_frames[2].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        // ボディ全体を連結すると元データに一致（ゼロコピー分割の整合性）。
        let reassembled: Vec<u8> = data_frames.iter().flat_map(|f| f.3.clone()).collect();
        assert_eq!(reassembled, body);
    }

    #[test]
    fn write_buf_is_returned_to_pool_and_reused() {
        // 送信後に write_buf が空へ戻り（呼び出し境界の不変条件）、容量が再利用可能なこと。
        let mut conn = conn_with_open_stream(1);
        drive(conn.send_response(1, 200, &[(b"a", b"b")], Some(b"body"))).expect("send");
        assert!(
            conn.write_buf.is_empty(),
            "呼び出し境界では write_buf は空であるべき"
        );
        assert!(
            conn.write_buf.capacity() > 0,
            "書き込み後にバッファ容量が再利用のため保持されるべき"
        );
    }

    // ====================
    // F-116 Stage 2: 同期フレームパース / 非ブロッキング DATA 送出 / リクエスト取り出し
    // ====================

    /// 読み込みバッファ末尾へバイト列を直接追記する（I/O なしでの受信をシミュレート）。
    fn feed_read_buf(conn: &mut Http2Connection<RecordingStream>, data: &[u8]) {
        conn.read_buf[conn.buf_end..conn.buf_end + data.len()].copy_from_slice(data);
        conn.buf_end += data.len();
    }

    #[test]
    fn try_read_frame_buffered_partial_then_complete() {
        // 部分フレーム → Ok(None)、残りのバイトが揃うと Ok(Some) になること。
        let ping = FrameEncoder::new(16384).encode_ping(&[0xAB; 8], false);
        // 先頭 5 バイト（ヘッダー 9 バイトにも満たない）だけ投入。
        let mut conn = Http2Connection::new_with_initial_buffer(
            RecordingStream::new(),
            Http2Settings::default(),
            ping[..5].to_vec(),
        );
        assert!(
            matches!(conn.try_read_frame_buffered(), Ok(None)),
            "ヘッダー未達は Ok(None)"
        );

        // ヘッダーは揃うがペイロードが未達。
        feed_read_buf(&mut conn, &ping[5..12]);
        assert!(
            matches!(conn.try_read_frame_buffered(), Ok(None)),
            "ペイロード未達は Ok(None)"
        );

        // 全量揃うとフレームが返る。
        feed_read_buf(&mut conn, &ping[12..]);
        let frame = conn
            .try_read_frame_buffered()
            .expect("parse")
            .expect("complete frame");
        assert!(matches!(frame, Frame::Ping { ack: false, data } if data == [0xAB; 8]));
        // 消費済み: 次は Ok(None)。
        assert!(matches!(conn.try_read_frame_buffered(), Ok(None)));
        // RecordingStream の read は一度も呼ばれていない（同期パースのみ）。
        assert!(conn.stream.writes.is_empty());
    }

    #[test]
    fn try_read_frame_buffered_multiple_frames_without_io() {
        // 1 バッファに載った複数フレームを I/O なしで連続パースできること。
        let encoder = FrameEncoder::new(16384);
        let mut bytes = encoder.encode_ping(&[1u8; 8], false);
        bytes.extend_from_slice(&encoder.encode_ping(&[2u8; 8], true));
        bytes.extend_from_slice(&encoder.encode_window_update(0, 1000));

        let mut conn = Http2Connection::new_with_initial_buffer(
            RecordingStream::new(),
            Http2Settings::default(),
            bytes,
        );
        let f1 = conn.try_read_frame_buffered().unwrap().expect("frame 1");
        assert!(matches!(f1, Frame::Ping { ack: false, data } if data == [1u8; 8]));
        let f2 = conn.try_read_frame_buffered().unwrap().expect("frame 2");
        assert!(matches!(f2, Frame::Ping { ack: true, data } if data == [2u8; 8]));
        let f3 = conn.try_read_frame_buffered().unwrap().expect("frame 3");
        assert!(matches!(
            f3,
            Frame::WindowUpdate {
                stream_id: 0,
                increment: 1000
            }
        ));
        assert!(matches!(conn.try_read_frame_buffered(), Ok(None)));
    }

    /// F-408: 送信バッファは、空で太っている時だけ放す
    #[test]
    fn f408_trim_write_buf_releases_only_large_empty_buffers() {
        let mut conn = conn_with_open_stream(1);
        conn.write_buf = Vec::with_capacity(4 * WRITE_BUF_FLUSH_THRESHOLD);
        conn.write_buf.push(1);
        conn.trim_write_buf();
        assert_eq!(conn.write_buf, [1]);
        conn.write_buf.clear();
        conn.trim_write_buf();
        assert_eq!(conn.write_buf.capacity(), 0);
        conn.write_buf.reserve_exact(UNIT_FRAMES_MAX);
        conn.trim_write_buf();
        assert!(conn.write_buf.capacity() >= UNIT_FRAMES_MAX);
    }

    /// F-408: 前の単位が送信バッファに残っていても、次の単位で [`UNIT_FRAMES_MAX`] より太らない。収まる分は 1 回で書く
    #[test]
    fn f408_units_do_not_grow_the_write_buffer_past_one_unit() {
        futures::executor::block_on(async {
            let mut conn = conn_with_open_stream(1);
            conn.conn_send_window = i32::MAX;
            conn.streams.get(1).unwrap().send_window = i32::MAX;
            // (単位の大きさ, その単位を積んだ後の書き込みの回数)
            for (len, writes) in [
                (60_000, 0),
                (60_000, 0),
                (256 * 1024, 1),
                (1, 2),
                (256 * 1024, 3),
            ] {
                conn.reserve_unit(len).await.unwrap();
                let at = conn.write_buf_for_test();
                assert!(at.1 <= UNIT_FRAMES_MAX, "capacity {} for {len}", at.1);
                let body = bytes::Bytes::from(vec![5; len]);
                assert_eq!(conn.queue_data_frames_bytes(1, &body, false).unwrap(), len);
                assert_eq!(conn.write_buf_for_test(), at, "grew while queueing {len}");
                assert_eq!(conn.stream.writes.len(), writes, "after {len}");
            }
        });
    }

    #[test]
    fn queue_data_frames_clamps_to_connection_window() {
        // コネクションウィンドウ < ストリームウィンドウのとき、conn 側で制限されること。
        let mut conn = conn_with_open_stream(1);
        conn.conn_send_window = 6; // ストリームは 65535
        let data = b"0123456789";
        let queued = conn.queue_data_frames(1, data, true).expect("queue");
        assert_eq!(queued, 6, "conn ウィンドウ分だけ積まれる");
        assert_eq!(conn.conn_send_window, 0);
        assert_eq!(conn.streams.get_ref(1).unwrap().send_window, 65535 - 6);

        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, FRAME_DATA);
        assert_eq!(frames[0].3, b"012345");
        // 全量積み切れていないので END_STREAM は付かない（遅延）。
        assert_eq!(frames[0].1 & FLAG_END_STREAM, 0);
    }

    #[test]
    fn queue_data_frames_clamps_to_stream_window() {
        // ストリームウィンドウ < コネクションウィンドウのとき、ストリーム側で制限されること。
        let mut conn = conn_with_open_stream(1);
        conn.streams.get(1).unwrap().send_window = 4;
        let data = b"0123456789";
        let queued = conn.queue_data_frames(1, data, true).expect("queue");
        assert_eq!(queued, 4, "ストリームウィンドウ分だけ積まれる");
        assert_eq!(conn.streams.get_ref(1).unwrap().send_window, 0);
        assert_eq!(conn.conn_send_window, 65535 - 4);

        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].3, b"0123");
        assert_eq!(frames[0].1 & FLAG_END_STREAM, 0);
    }

    #[test]
    fn queue_data_frames_splits_by_max_frame_size() {
        // max_frame_size で分割され、END_STREAM が最終フレームのみに立つこと。
        let mut conn = conn_with_open_stream(1);
        conn.remote_settings.max_frame_size = 4;
        let data = b"0123456789"; // 10 バイト → 4,4,2
        let queued = conn.queue_data_frames(1, data, true).expect("queue");
        assert_eq!(queued, 10, "ウィンドウ内なら全量積まれる");

        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 3);
        for f in &frames {
            assert_eq!(f.0, FRAME_DATA);
            assert!(f.3.len() <= 4);
        }
        assert_eq!(frames[0].1 & FLAG_END_STREAM, 0);
        assert_eq!(frames[1].1 & FLAG_END_STREAM, 0);
        assert_eq!(frames[2].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        let reassembled: Vec<u8> = frames.iter().flat_map(|f| f.3.clone()).collect();
        assert_eq!(reassembled, data);
        // 全量 + END_STREAM 送出でストリームはクローズ（HalfClosedRemote → Closed）。
        assert_eq!(conn.streams.get_ref(1).unwrap().state, StreamState::Closed);
    }

    #[test]
    fn queue_data_frames_defers_end_stream_until_fully_queued() {
        // ウィンドウ枯渇で途中まで → END_STREAM なし。回復後の残量で END_STREAM が立つこと。
        let mut conn = conn_with_open_stream(1);
        conn.conn_send_window = 4;
        let data = b"0123456789";
        let queued = conn.queue_data_frames(1, data, true).expect("queue");
        assert_eq!(queued, 4);
        {
            let frames = parse_frames(&conn.write_buf);
            assert_eq!(frames.len(), 1);
            assert_eq!(
                frames[0].1 & FLAG_END_STREAM,
                0,
                "部分送出に END_STREAM 禁止"
            );
        }
        // まだ END_STREAM を送っていないので状態は据え置き。
        assert_eq!(
            conn.streams.get_ref(1).unwrap().state,
            StreamState::HalfClosedRemote
        );

        // WINDOW_UPDATE 相当でウィンドウ回復 → 残りを積むと最終フレームに END_STREAM。
        conn.conn_send_window = 100;
        conn.write_buf.clear();
        let queued2 = conn
            .queue_data_frames(1, &data[queued..], true)
            .expect("queue rest");
        assert_eq!(queued2, 6);
        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].3, b"456789");
        assert_eq!(frames[0].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        assert_eq!(conn.streams.get_ref(1).unwrap().state, StreamState::Closed);
    }

    #[test]
    fn queue_data_frames_empty_body_end_stream() {
        // 空ボディ + END_STREAM は 0 長 END_STREAM DATA フレームを積むこと。
        let mut conn = conn_with_open_stream(1);
        let queued = conn.queue_data_frames(1, &[], true).expect("queue");
        assert_eq!(queued, 0);
        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, FRAME_DATA);
        assert!(frames[0].3.is_empty());
        assert_eq!(frames[0].1 & FLAG_END_STREAM, FLAG_END_STREAM);
        assert_eq!(conn.streams.get_ref(1).unwrap().state, StreamState::Closed);
        // ウィンドウは消費されない。
        assert_eq!(conn.conn_send_window, 65535);
    }

    #[test]
    fn queue_data_frames_empty_body_without_end_stream_is_noop() {
        // 空ボディ + end_stream=false は何も積まない。
        let mut conn = conn_with_open_stream(1);
        let queued = conn.queue_data_frames(1, &[], false).expect("queue");
        assert_eq!(queued, 0);
        assert!(conn.write_buf.is_empty());
    }

    #[test]
    fn take_request_parts_moves_data_and_leaves_stream_reusable() {
        use crate::http2::hpack::HeaderField;

        let mut conn = conn_with_open_stream(1);
        {
            let stream = conn.streams.get(1).unwrap();
            stream.request_headers = vec![
                HeaderField::new(b":method".to_vec(), b"POST".to_vec()),
                HeaderField::new(b":scheme".to_vec(), b"https".to_vec()),
                HeaderField::new(b":path".to_vec(), b"/api/echo".to_vec()),
                HeaderField::new(b":authority".to_vec(), b"example.com".to_vec()),
                HeaderField::new(b"content-type".to_vec(), b"text/plain".to_vec()),
            ];
            stream.request_body.extend_from_slice(b"hello body");
        }

        let parts = conn.take_request_parts(1).expect("parts");
        assert_eq!(parts.method.as_ref(), b"POST".as_ref());
        assert_eq!(parts.path.as_ref(), b"/api/echo".as_ref());
        assert_eq!(parts.authority.as_deref(), Some(&b"example.com"[..]));
        assert_eq!(&parts.body[..], b"hello body");
        // 抽出対象外（:scheme・通常ヘッダー）は headers に残る。
        assert_eq!(parts.headers.len(), 2);
        assert!(parts
            .headers
            .iter()
            .any(|h| h.name.as_ref() == b":scheme".as_ref()));
        assert!(parts
            .headers
            .iter()
            .any(|h| h.name.as_ref() == b"content-type".as_ref()));

        // ストリーム側は空へ移動済みで、マネージャには残っている（クリーンアップ可能）。
        let stream = conn.streams.get_ref(1).unwrap();
        assert!(stream.request_headers.is_empty(), "ヘッダーは移動済み");
        assert!(stream.request_body.is_empty(), "ボディは移動済み");
        assert_eq!(stream.state, StreamState::HalfClosedRemote, "状態は不変");

        // 存在しないストリームは None。
        assert!(conn.take_request_parts(99).is_none());
    }

    #[test]
    fn has_pending_input_reflects_read_buf_and_stream_state() {
        // read_buf の未消化バイトの有無で has_pending_input が変化すること
        // （RecordingStream は BufferedReadState = false）。
        let ping = FrameEncoder::new(16384).encode_ping(&[7u8; 8], false);
        let mut conn = Http2Connection::new_with_initial_buffer(
            RecordingStream::new(),
            Http2Settings::default(),
            ping,
        );
        assert!(conn.has_pending_input(), "初期データが未消化なら true");
        let _ = conn.try_read_frame_buffered().unwrap().expect("frame");
        assert!(!conn.has_pending_input(), "全消化後は false");
    }

    #[test]
    fn recv_data_for_streaming_defers_window_update_until_replenish() {
        // F-116 バックプレッシャ: recv_data_for_streaming は WINDOW_UPDATE を送らず
        // （受信即補充だとバックエンドが遅い場合に未転送ボディが際限なく滞留する）、
        // replenish_recv_window（下流への消費連動）で初めて write_buf へ積まれること。
        const FRAME_WINDOW_UPDATE: u8 = 0x8;
        let mut conn = Http2Connection::new(RecordingStream::new(), Http2Settings::default());
        let stream = conn.streams.get_or_create_client_stream(1).expect("create");
        stream.recv_headers(false).expect("recv_headers"); // ボディ継続（Open）

        // conn/stream 両ウィンドウ（初期 65535）の過半を消費する。
        conn.recv_data_for_streaming(1, false, 40000).expect("recv");
        assert_eq!(conn.conn_recv_window, 65535 - 40000);
        assert_eq!(conn.streams.get_ref(1).unwrap().recv_window, 65535 - 40000);
        // 受信時点では WINDOW_UPDATE を送らない（write_buf にも直接書き込みにも出ない）。
        assert!(
            conn.write_buf.is_empty(),
            "受信時に WINDOW_UPDATE を積まない"
        );
        assert!(conn.stream.writes.is_empty(), "受信時に直接送信しない");

        // 消費連動の補充: conn（stream 0）/ stream 1 両レベルの WINDOW_UPDATE が
        // write_buf へ積まれ、ウィンドウが回復すること（送出は次回 flush）。
        conn.replenish_recv_window(1, 40000, 0);
        let frames = parse_frames(&conn.write_buf);
        assert_eq!(frames.len(), 2, "conn + stream の WINDOW_UPDATE");
        assert!(frames
            .iter()
            .all(|(t, _, _, payload)| *t == FRAME_WINDOW_UPDATE && payload.len() == 4));
        assert!(frames.iter().any(|(_, _, sid, _)| *sid == 0));
        assert!(frames.iter().any(|(_, _, sid, _)| *sid == 1));
        assert_eq!(conn.conn_recv_window, 65535);
        assert_eq!(conn.streams.get_ref(1).unwrap().recv_window, 65535);

        // 消費が閾値（半分）未満なら何も積まれない（スパムしない）。
        conn.write_buf.clear();
        conn.recv_data_for_streaming(1, false, 100).expect("recv 2");
        conn.replenish_recv_window(1, 100, 0);
        assert!(conn.write_buf.is_empty(), "閾値未満では補充しない");
    }

    /// 接続とストリームの受信ウィンドウを 1 MiB にした接続（ストリーム 1 は本文の続きを待つ）。
    fn b926_conn_with_large_window() -> Http2Connection<RecordingStream> {
        let settings = Http2Settings {
            initial_window_size: 1024 * 1024,
            connection_window_size: 1024 * 1024,
            ..Http2Settings::default()
        };
        let mut conn = Http2Connection::new(RecordingStream::new(), settings);
        let stream = conn.streams.get_or_create_client_stream(1).expect("create");
        stream.recv_headers(false).expect("recv_headers");
        conn
    }

    /// `frames` の中の接続レベルの WINDOW_UPDATE の増分。
    fn b926_connection_increments(frames: &[(u8, u8, u32, Vec<u8>)]) -> Vec<u32> {
        frames
            .iter()
            .filter(|(t, _, sid, _)| *t == 0x8 && *sid == 0)
            .map(|(_, _, _, p)| u32::from_be_bytes([p[0], p[1], p[2], p[3]]))
            .collect()
    }

    #[test]
    fn b926_replenish_restores_the_configured_connection_window() {
        let mut conn = b926_conn_with_large_window();
        conn.recv_data_for_streaming(1, false, 600_000)
            .expect("recv");
        conn.replenish_recv_window(1, 600_000, 0);
        assert_eq!(
            b926_connection_increments(&parse_frames(&conn.write_buf)),
            [600_000]
        );
        assert_eq!(conn.conn_recv_window, 1024 * 1024);

        // 消費が半分以下なら積まない。
        conn.write_buf.clear();
        conn.recv_data_for_streaming(1, false, 100).expect("recv 2");
        conn.replenish_recv_window(1, 100, 0);
        assert!(conn.write_buf.is_empty());
    }

    #[test]
    fn b926_handle_data_restores_the_configured_connection_window() {
        let mut conn = b926_conn_with_large_window();
        let data = vec![0u8; 600_000];
        drive(conn.handle_data(1, false, &data)).expect("data");
        let out = conn.stream.concat();
        assert_eq!(b926_connection_increments(&parse_frames(&out)), [600_000]);
        assert_eq!(conn.conn_recv_window, 1024 * 1024);
    }

    const B1038_STREAM: u32 = 1024 * 1024;

    /// ストリームの受信ウィンドウが 1 MiB、接続のウィンドウが `conn_window` で、本文の続きを待つストリーム `ids` を持つ接続。
    fn b1038_conn(conn_window: u32, ids: &[u32]) -> Http2Connection<RecordingStream> {
        let settings = Http2Settings {
            initial_window_size: B1038_STREAM,
            connection_window_size: conn_window,
            ..Http2Settings::default()
        };
        let mut conn = Http2Connection::new(RecordingStream::new(), settings);
        for &id in ids {
            let stream = conn.streams.get_or_create_client_stream(id).expect("id");
            stream.recv_headers(false).expect("recv_headers");
        }
        conn
    }

    /// `write_buf` の WINDOW_UPDATE を (ストリーム, 増分) で取り出して空にする。
    fn b1038_take_updates(conn: &mut Http2Connection<RecordingStream>) -> Vec<(u32, u32)> {
        let buf = std::mem::take(&mut conn.write_buf);
        parse_frames(&buf)
            .iter()
            .map(|(kind, _, sid, p)| {
                assert_eq!(*kind, 0x8, "only WINDOW_UPDATE frames");
                (*sid, u32::from_be_bytes([p[0], p[1], p[2], p[3]]))
            })
            .collect()
    }

    #[test]
    fn b1038_only_the_bytes_handed_over_are_returned() {
        const WINDOW: usize = B1038_STREAM as usize;
        let mut conn = b1038_conn(B1038_STREAM, &[1]);
        conn.recv_data_for_streaming(1, false, WINDOW)
            .expect("a full window");
        // 半分まで渡しても、まだ返さない（DATA ごとに WINDOW_UPDATE を出さない）
        conn.replenish_recv_window(1, 16_384, WINDOW - 16_384);
        assert!(b1038_take_updates(&mut conn).is_empty());
        conn.replenish_recv_window(1, WINDOW / 2 - 16_384, WINDOW / 2);
        assert!(b1038_take_updates(&mut conn).is_empty());
        // 半分を超えたら、渡した分だけを返す（溜まっている分は返さない）
        conn.replenish_recv_window(1, 1, WINDOW / 2 - 1);
        let half = B1038_STREAM / 2 + 1;
        assert_eq!(b1038_take_updates(&mut conn), [(0, half), (1, half)]);
        // 相手が送れるのは返した分まで
        assert!(conn
            .recv_data_for_streaming(1, false, half as usize + 1)
            .is_err());
    }

    #[test]
    fn b1038_backlog_of_other_streams_is_not_returned() {
        let mut conn = b1038_conn(2 * B1038_STREAM, &[1, 3]);
        // ストリーム 1 は溜まったまま
        conn.recv_data_for_streaming(1, false, B1038_STREAM as usize)
            .expect("stream 1");
        conn.recv_data_for_streaming(3, false, 600_000)
            .expect("stream 3");
        conn.replenish_recv_window(3, 600_000, 0);
        assert_eq!(
            b1038_take_updates(&mut conn),
            [(0, 600_000), (3, 600_000)],
            "流す経路"
        );
        // 溜める経路の DATA が返すのも、自分の分だけ
        let data = vec![0u8; 600_000];
        drive(conn.handle_data(3, false, &data)).expect("data");
        assert_eq!(
            b926_connection_increments(&parse_frames(&conn.stream.concat())),
            [600_000],
            "溜める経路"
        );
    }

    #[test]
    fn b1038_discarded_backlog_returns_to_the_connection() {
        let mut conn = b1038_conn(2 * B1038_STREAM, &[1, 3]);
        conn.recv_data_for_streaming(1, false, B1038_STREAM as usize)
            .expect("stream 1");
        conn.recv_data_for_streaming(3, false, 100_000)
            .expect("stream 3");
        conn.streams.get(1).unwrap().recv_rst_stream(8);
        conn.replenish_recv_window(1, B1038_STREAM as usize, 0);
        // 閉じたストリームへは送らない
        assert_eq!(b1038_take_updates(&mut conn), [(0, B1038_STREAM)]);
        assert_eq!(conn.recv_held, 100_000);

        // ストリームの誤りで断った DATA は溜まらないので、次の補充で返る
        let mut conn = b1038_conn(B1038_STREAM, &[1]);
        conn.streams.get(1).unwrap().recv_rst_stream(8);
        assert!(conn.recv_data_for_streaming(1, false, 600_000).is_err());
        conn.replenish_recv_window(1, 0, 0);
        assert_eq!(b1038_take_updates(&mut conn), [(0, 600_000)]);
    }

    #[test]
    fn b1038_no_stream_credit_after_the_end_of_the_body() {
        let mut conn = b1038_conn(B1038_STREAM, &[1]);
        conn.recv_data_for_streaming(1, true, 600_000)
            .expect("the whole body");
        conn.replenish_recv_window(1, 600_000, 0);
        assert_eq!(b1038_take_updates(&mut conn), [(0, 600_000)]);
    }

    /// 接続のウィンドウがストリームのウィンドウの (k + 1) 倍あれば、k 本が 1 バイトも渡らないまま止まっていても、ほかの
    /// 1 本は最後まで進む。返す WINDOW_UPDATE は、どちらのレベルもストリームのウィンドウの半分ごとより細かくならない。
    #[test]
    fn b1038_stuck_streams_do_not_stop_the_others() {
        const BODY: usize = 20 * B1038_STREAM as usize;
        for stuck in 1..=9u32 {
            let ids: Vec<u32> = (0..=stuck).map(|i| 2 * i + 1).collect();
            let mut conn = b1038_conn((stuck + 1) * B1038_STREAM, &ids);
            for &id in &ids[1..] {
                conn.recv_data_for_streaming(id, false, B1038_STREAM as usize)
                    .expect("stuck stream");
            }
            let mut sent = 0;
            let (mut on_conn, mut on_stream) = (0, 0);
            while sent < BODY {
                let window = conn.streams.get_ref(1).unwrap().recv_window;
                let n = window.min(conn.conn_recv_window).min(16_384) as usize;
                assert!(n > 0, "{stuck} stuck streams stop another at {sent} bytes");
                conn.recv_data_for_streaming(1, false, n).expect("data");
                conn.replenish_recv_window(1, n, 0);
                sent += n;
                for (id, _) in b1038_take_updates(&mut conn) {
                    if id == 0 {
                        on_conn += 1;
                    } else {
                        on_stream += 1;
                    }
                }
            }
            let most = BODY / (B1038_STREAM as usize / 2);
            assert!(
                on_conn <= most && on_stream <= most,
                "{stuck} stuck streams: {on_conn} + {on_stream} WINDOW_UPDATE frames"
            );
        }
    }

    #[test]
    fn b1038_a_body_blocked_by_the_connection_window_is_not_a_stall() {
        let mut conn = b1038_conn(B1038_STREAM, &[1, 3]);
        assert!(!conn.body_waits_for_connection_window(3));
        conn.recv_data_for_streaming(1, false, B1038_STREAM as usize)
            .expect("stream 1");
        assert!(conn.body_waits_for_connection_window(3));
        // ヘッダの続きはウィンドウに数えない
        conn.streams
            .get(3)
            .unwrap()
            .append_header_fragment(b"x", false);
        assert!(!conn.body_waits_for_connection_window(3));
        conn.replenish_recv_window(1, B1038_STREAM as usize, 0);
        assert!(!conn.body_waits_for_connection_window(1));
    }

    /// `ids` のストリームに 5 秒前から何も届いていない事にして、3 秒の期限の見回りが選ぶストリームを返す。`credit` は、その
    /// 5 秒の後・見回りの前にする事
    fn b1038_stalled_after(
        conn: &mut Http2Connection<RecordingStream>,
        ids: &[u32],
        credit: impl FnOnce(&mut Http2Connection<RecordingStream>),
    ) -> Vec<u32> {
        let past = std::time::Instant::now() - std::time::Duration::from_secs(5);
        conn.local_settings.stream_idle_timeout_secs = 3;
        conn.conn_window_reopened = past;
        for &id in ids {
            conn.streams.get(id).unwrap().last_activity = past;
        }
        credit(conn);
        let mut out = Vec::new();
        conn.collect_stalled_receiving_streams(&mut out);
        out.sort_unstable();
        out
    }

    /// 溜まりで止まっていたストリームは、クレジットを返した後の最初の DATA が往復して届くまで、受信の止まりとして選ばれない
    #[test]
    fn b1038_a_stream_is_not_stalled_right_after_its_credit_returns() {
        const WINDOW: usize = B1038_STREAM as usize;
        // 接続のウィンドウは余っている（ストリームの側の時刻だけが効く）
        let mut conn = b1038_conn(4 * B1038_STREAM, &[1, 3]);
        conn.recv_data_for_streaming(1, false, WINDOW)
            .expect("a full window");
        // 返さなければ、どちらも止まっている
        assert_eq!(b1038_stalled_after(&mut conn, &[1, 3], |_| {}), [1, 3]);
        // 上流が一気に読んだ: 1 は待つ。関わりの無い 3 は止まったまま
        let stalled = b1038_stalled_after(&mut conn, &[1, 3], |conn| {
            conn.replenish_recv_window(1, WINDOW, 0);
        });
        assert_eq!(stalled, [3]);
        assert_eq!(b1038_take_updates(&mut conn), [(1, B1038_STREAM)]);
        // その後も届かなければ、止まりになる
        assert_eq!(b1038_stalled_after(&mut conn, &[1, 3], |_| {}), [1, 3]);
    }

    /// 接続のウィンドウが尽きて送れなかったストリームも、開けた後の最初の DATA が届くまで選ばれない。尽きていない接続の補充は、
    /// 止まったストリームを延ばさない
    #[test]
    fn b1038_a_stream_is_not_stalled_right_after_the_connection_window_reopens() {
        const WINDOW: usize = B1038_STREAM as usize;
        let mut conn = b1038_conn(B1038_STREAM, &[1, 3, 5]);
        // 5 はヘッダの続きを待っている（ウィンドウに数えない）
        conn.streams
            .get(5)
            .unwrap()
            .append_header_fragment(b"x", false);
        conn.recv_data_for_streaming(1, false, WINDOW)
            .expect("the whole connection window");
        assert!(conn.body_waits_for_connection_window(3));
        let stalled = b1038_stalled_after(&mut conn, &[3, 5], |conn| {
            conn.replenish_recv_window(1, WINDOW, 0);
        });
        assert!(!conn.body_waits_for_connection_window(3));
        assert_eq!(stalled, [5], "the window was exhausted");

        conn.recv_data_for_streaming(1, false, 600_000)
            .expect("a part of the window");
        b1038_take_updates(&mut conn);
        let stalled = b1038_stalled_after(&mut conn, &[3, 5], |conn| {
            conn.replenish_recv_window(1, 600_000, 0);
        });
        assert_eq!(b1038_take_updates(&mut conn), [(0, 600_000), (1, 600_000)]);
        assert_eq!(stalled, [3, 5], "the window was open");
    }

    #[test]
    fn b926_connection_window_stays_in_the_protocol_range() {
        // 接続のウィンドウは SETTINGS で縮められないので、相手は 65,535 まで送ってよい（RFC 9113 §6.9.2）。
        for (configured, effective) in [(16_384, 65_535), (u32::MAX, i32::MAX)] {
            let settings = Http2Settings {
                connection_window_size: configured,
                ..Http2Settings::default()
            };
            let mut conn = Http2Connection::new(RecordingStream::new(), settings);
            assert_eq!(conn.conn_recv_window, effective, "configured {configured}");
            let stream = conn.streams.get_or_create_client_stream(1).expect("create");
            stream.recv_headers(false).expect("recv_headers");
            conn.recv_data_for_streaming(1, false, 40_000)
                .expect("within the protocol's initial window");
        }
    }

    #[test]
    fn invalid_preface_sends_goaway_protocol_error() {
        // RFC 9113 §3.4 / h2spec 3.5/2: 不正なプリフェースには GOAWAY(PROTOCOL_ERROR) を返す。
        let mut conn = Http2Connection::new_with_initial_buffer(
            RecordingStream::new(),
            Http2Settings::default(),
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
        );
        let result = drive(conn.handshake());
        assert!(matches!(result, Err(Http2Error::InvalidPreface)));
        let out = conn.stream.concat();
        // フレームヘッダ: length(3) type(1) flags(1) stream_id(4)、GOAWAY = 0x7。
        assert!(out.len() >= 9 + 8, "GOAWAY が送られていない: {out:?}");
        assert_eq!(out[3], 0x7, "先頭フレームが GOAWAY ではない");
        let error_code = u32::from_be_bytes([out[13], out[14], out[15], out[16]]);
        assert_eq!(error_code, Http2ErrorCode::ProtocolError as u32);
        // GOAWAY 1 フレームだけで、SETTINGS 等は送らない（ハンドシェイクを続けない）。
        assert_eq!(out.len(), 9 + 8 + b"invalid connection preface".len());
    }

    /// 送信側が閉じられた後の読み取りの回数を数える、送り続ける相手（1 回に 1000 バイト）
    #[derive(Default)]
    struct EndlessPeer {
        shut: bool,
        reads_before_shutdown: usize,
        reads_after_shutdown: usize,
    }

    impl AsyncReadRent for EndlessPeer {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> BufResult<usize, T> {
            if self.shut {
                self.reads_after_shutdown += 1;
            } else {
                self.reads_before_shutdown += 1;
            }
            assert!(buf.bytes_total() >= 1000);
            // SAFETY: 書き込み先は buf の容量の内側（すぐ上で確かめた）
            unsafe {
                std::ptr::write_bytes(buf.write_ptr(), b'x', 1000);
                buf.set_init(1000);
            }
            (Ok(1000), buf)
        }
    }

    impl AsyncWriteRent for EndlessPeer {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let n = buf.bytes_init();
            (Ok(n), buf)
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            self.shut = true;
            Ok(())
        }
    }

    /// B-687: 生のソケットを返さないストリーム（平文・kTLS）は、送信側を閉じた後にストリームの `read` で読み捨て、
    /// 64 KiB を超えたところでやめる（1000 バイトずつなら 66 回）
    #[test]
    fn b687_goaway_drain_reads_the_stream_up_to_the_limit() {
        let mut conn = Http2Connection::new(EndlessPeer::default(), Http2Settings::default());
        drive(conn.close_with_goaway(Http2ErrorCode::NoError, b""));
        assert!(conn.stream.shut);
        assert_eq!(conn.stream.reads_before_shutdown, 0);
        assert_eq!(conn.stream.reads_after_shutdown, 66);
        // 接続の読み込みバッファで読み、終わったら戻す（接続の drop がプールへ返す）
        assert!(conn.read_buf.capacity() >= H2_READ_BUF_SIZE);
    }

    /// 送信側が閉じられるまで何も届けず（`retire` の期限を迎える）、閉じられた後に 1 回だけ 1000 バイトを届ける相手
    #[cfg(feature = "mesh")]
    #[derive(Default)]
    struct SilentPeer {
        shut: bool,
        /// 閉じられた後の読み取りが渡した空きの大きさ
        reads_after_shutdown: Vec<usize>,
    }

    #[cfg(feature = "mesh")]
    impl AsyncReadRent for SilentPeer {
        async fn read<T: crate::runtime::buf::IoBufMut>(
            &mut self,
            mut buf: T,
        ) -> BufResult<usize, T> {
            if !self.shut {
                std::future::pending::<()>().await;
            }
            let space = buf.bytes_total();
            self.reads_after_shutdown.push(space);
            let n = if self.reads_after_shutdown.len() == 1 {
                space.min(1000)
            } else {
                0
            };
            // SAFETY: 書き込むのは buf の空き（`space`）の内側
            unsafe {
                std::ptr::write_bytes(buf.write_ptr(), b'x', n);
                buf.set_init(n);
            }
            (Ok(n), buf)
        }
    }

    #[cfg(feature = "mesh")]
    impl crate::runtime::io::BufferedReadState for SilentPeer {
        fn has_buffered_read_data(&self) -> bool {
            false
        }
    }

    #[cfg(feature = "mesh")]
    impl AsyncWriteRent for SilentPeer {
        async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
            let n = buf.bytes_init();
            (Ok(n), buf)
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            self.shut = true;
            Ok(())
        }
    }

    /// B-1251: 相手が閉じないまま `retire` の期限が来た後も、送信側を閉じてからの読み捨てがバッファを持って働く
    #[cfg(feature = "mesh")]
    #[test]
    fn b1251_retire_drains_the_input_after_the_grace_period() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        crate::runtime::block_on(async {
            let mut conn = Http2Connection::new(SilentPeer::default(), Http2Settings::default());
            conn.retire().await;
            assert!(conn.stream.shut);
            let reads = &conn.stream.reads_after_shutdown;
            assert_eq!(reads.len(), 2, "data and then the end: {reads:?}");
            assert!(reads.iter().all(|&n| n >= H2_READ_BUF_SIZE), "{reads:?}");
        });
    }

    /// B-489: 分けて送られた cookie は `"; "` でつないで最初の位置の 1 つにする（1 つだけ・無いときは触らない）
    #[test]
    fn cookie_crumbs_are_merged_into_one_field() {
        use crate::http2::hpack::HeaderField;
        let mut headers = vec![
            HeaderField::new(&b":method"[..], &b"GET"[..]),
            HeaderField::new(&b"cookie"[..], &b"a=1"[..]),
            HeaderField::new(&b"accept"[..], &b"*/*"[..]),
            HeaderField::new(&b"cookie"[..], &b"b=2"[..]),
            HeaderField::new(&b"cookie"[..], &b"sid=x"[..]),
        ];
        merge_cookie_crumbs(&mut headers);
        let names: Vec<&[u8]> = headers.iter().map(|h| h.name.as_ref()).collect();
        assert_eq!(names, vec![&b":method"[..], b"cookie", b"accept"]);
        assert_eq!(headers[1].value.as_ref(), b"a=1; b=2; sid=x");

        let mut one = vec![HeaderField::new(&b"cookie"[..], &b"a=1"[..])];
        merge_cookie_crumbs(&mut one);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].value.as_ref(), b"a=1");
        let mut none = vec![HeaderField::new(&b"accept"[..], &b"*/*"[..])];
        merge_cookie_crumbs(&mut none);
        assert_eq!(none.len(), 1);
    }
}
