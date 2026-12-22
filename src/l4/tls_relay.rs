//! TLS 終端の L4 の中継（B-774）: 復号したクライアントの側と平文の上流の間を、両方向とも独立に流す。
//!
//! 2 つの方向（[`client_to_upstream`]・[`upstream_to_client`]）を、接続の 1 つのタスクの中で別々に進める（タスクは分けない。
//! rustls の状態を共有できない）。片方向が書き込みや相手のデータを待つ間も、もう片方向は流れる。
//!
//! 不変条件:
//!
//! - **TLS のストリームを待ちをまたいで借りない**: 両方向が同じ rustls の状態を使うので、`RefCell` の借用は 1 回の poll の中の
//!   同期の区間だけ。待つもの（可読・書き込み・受信の操作）は方向の側に持つ。
//! - **ユーザー空間の TLS を読むのは、可読の待ちが終わった直後の 1 回だけ**（B-833）。待ちは終わるまで張ったままにし、別の方向で
//!   起きても張り直さない。待つ前に、rustls が復号済みで持っている平文と close_notify を見る（ソケットの可読では通知されない）。
//! - **平文・kTLS のソケットの受信（io_uring の RECV）は、始めたら完了まで持ち続ける**（途中で捨てると、カーネルが受け取った
//!   データを失う）。捨てるのは接続を終えるときだけ。
//! - **起きた方向だけを poll する**（[`Signals`]）。両方を poll すると、reactor では起きていない側が `read(2)` を空打ちする（F-173）。
//! - 断片ごとの確保・タイマー・ロックは無い。バッファは方向ごとに 1 つ、アイドルの期限は接続に 1 つ。

use std::cell::RefCell;
use std::future::{poll_fn, Future};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use ftlog::debug;

use crate::runtime::buf::SlicedIoBuf;
use crate::runtime::handle::AsRawFd;
use crate::runtime::io::BufResult;
use crate::runtime::tcp::{wait_readable_fd, wait_writable_fd, ReadableFd, TcpStream};
use crate::runtime::time::{coarse_now, sleep};
use crate::tls_writev::ClientTlsWrite;

/// 中継のクライアントの側（TLS のサーバ側のストリーム）。どの操作も待たず、終わった後に借用を残さない。
pub(crate) trait RelayClient {
    /// 下のソケット
    fn socket(&self) -> &TcpStream;

    /// ユーザー空間の TLS の状態。kTLS（カーネルが暗号化・復号する）なら `None`
    fn tls(&mut self) -> Option<&mut rustls::ServerConnection>;

    /// ソケットの可読では通知されないもの（復号済みの平文・受けた close_notify）が残っているか
    fn take_unread(&mut self) -> bool;

    /// 待たずに 1 回読む（`buf` は空）。平文が出なければ `WouldBlock`。ユーザー空間の TLS か、[`Self::take_unread`] が真のとき
    /// だけ呼ぶ
    fn read_now(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>>;

    /// kTLS のソケットの読み取りの誤り: 平文以外のレコードなら取り出す。`Ok(true)` は close_notify、`Ok(false)` は読み捨てた
    /// （読み直す）
    fn kernel_read_error(&mut self, e: io::Error) -> io::Result<bool> {
        Err(e)
    }

    /// kTLS の接続に close_notify を送る（送り済みなら何もしない）。送信バッファが一杯なら `WouldBlock`
    fn send_kernel_close_notify(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 読んだデータを、書く前に通すもの（Proxy-Wasm のネットワークフィルタ）。フィルタの無い接続は [`PassThrough`] で、その
/// フューチャにはフィルタの状態が載らない（B-562）
pub(super) trait DataFilter {
    /// 書くデータ（空なら書かずに次を読む）。`None` は接続を閉じる
    fn apply(&mut self, buf: Vec<u8>) -> impl Future<Output = Option<Vec<u8>>>;
}

pub(super) struct PassThrough;

impl DataFilter for PassThrough {
    #[inline]
    fn apply(&mut self, buf: Vec<u8>) -> impl Future<Output = Option<Vec<u8>>> {
        std::future::ready(Some(buf))
    }
}

/// クライアント → 上流の方向が起きた
const CLIENT_TO_UPSTREAM: u8 = 1;
/// 上流 → クライアントの方向が起きた
const UPSTREAM_TO_CLIENT: u8 = 1 << 1;
/// アイドルのタイマーが満了した
const TIMER: u8 = 1 << 2;

/// 接続のタスクが、どの待ちで起きたか。
///
/// タスクは移らず Waker も変わらないので、始めに取った Waker を持ち続けてよい。立てる・下ろすのは全部ワーカーのスレッド
/// （ソケットの完了・タイマーの Waker はワーカーの実行器が呼ぶ）なので、読んで書くだけにする（`http2::upstream_mux` の
/// `Alarm` と同じ）。
struct Signals {
    bits: AtomicU8,
    task: Waker,
}

impl Signals {
    #[inline]
    fn raise(&self, bit: u8) {
        let bits = self.bits.load(Ordering::Relaxed);
        self.bits.store(bits | bit, Ordering::Relaxed);
        self.task.wake_by_ref();
    }

    #[inline]
    fn take(&self) -> u8 {
        let bits = self.bits.load(Ordering::Relaxed);
        self.bits.store(0, Ordering::Relaxed);
        bits
    }
}

/// `BIT` を立ててから接続のタスクを起こす Waker
struct SignalWake<const BIT: u8>(Arc<Signals>);

impl<const BIT: u8> Wake for SignalWake<BIT> {
    fn wake(self: Arc<Self>) {
        self.0.raise(BIT);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.raise(BIT);
    }
}

fn signal_waker<const BIT: u8>(signals: &Arc<Signals>) -> Waker {
    Waker::from(Arc::new(SignalWake::<BIT>(signals.clone())))
}

/// 接続を終える（読み書きの誤り・フィルタの Close）。両側を閉じる
struct Stop;

thread_local!(static WRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

/// クライアントと上流の間を、両側が閉じるまで中継する。
///
/// 片側の終わり（EOF・close_notify）は、もう片側の書き込みを閉じて伝え、残った方向は続ける。誤りは両方を閉じる。`idle_timeout`
/// の間どちらの方向も進まなければ閉じる（片方向だけが流れている間は閉じない）。戻った後、呼び出し側がストリームを落とす。
pub(super) async fn relay<C: RelayClient>(
    client: &mut C,
    upstream: &TcpStream,
    idle_timeout: Duration,
    name: &str,
    mut downstream_filter: impl DataFilter,
    mut upstream_filter: impl DataFilter,
) {
    // 確保は接続ごとに 1 回（印と 3 つの Waker）
    let task = poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
    let signals = Arc::new(Signals {
        bits: AtomicU8::new(CLIENT_TO_UPSTREAM | UPSTREAM_TO_CLIENT | TIMER),
        task,
    });
    let c2u_waker = signal_waker::<CLIENT_TO_UPSTREAM>(&signals);
    let u2c_waker = signal_waker::<UPSTREAM_TO_CLIENT>(&signals);
    let timer_waker = signal_waker::<TIMER>(&signals);

    let client = RefCell::new(client);
    let mut c2u = std::pin::pin!(client_to_upstream(
        &client,
        upstream,
        &signals,
        &mut downstream_filter
    ));
    let mut u2c = std::pin::pin!(upstream_to_client(&client, upstream, &mut upstream_filter));
    let (mut c2u_bytes, mut u2c_bytes) = (None, None);

    // 期限は接続に 1 つ: 進むたびに張り直さず、満了したときに、最後に進んでからの時間を見て残りで張り直す
    let mut last_active = coarse_now();
    let mut timer = sleep(idle_timeout);

    let end = poll_fn(|_| {
        let ready = signals.take();
        if ready & (CLIENT_TO_UPSTREAM | UPSTREAM_TO_CLIENT) != 0 {
            // 方向の待ちが終わった = データが届いたか、相手が読んで送信バッファが空いた。1 回の書き込みが終わるまで待つと、
            // 少しずつ読む相手を止まったとみなす
            last_active = coarse_now();
        }
        if ready & CLIENT_TO_UPSTREAM != 0 && c2u_bytes.is_none() {
            match c2u.as_mut().poll(&mut Context::from_waker(&c2u_waker)) {
                Poll::Ready(Ok(n)) => c2u_bytes = Some(n),
                Poll::Ready(Err(Stop)) => return Poll::Ready("stopped"),
                Poll::Pending => {}
            }
        }
        if ready & UPSTREAM_TO_CLIENT != 0 && WRITING.with(|w| w.get()) {
            let bits = signals.bits.load(Ordering::Relaxed);
            signals
                .bits
                .store(bits | UPSTREAM_TO_CLIENT, Ordering::Relaxed);
        } else if ready & UPSTREAM_TO_CLIENT != 0 && u2c_bytes.is_none() {
            match u2c.as_mut().poll(&mut Context::from_waker(&u2c_waker)) {
                Poll::Ready(Ok(n)) => u2c_bytes = Some(n),
                Poll::Ready(Err(Stop)) => return Poll::Ready("stopped"),
                Poll::Pending => {}
            }
        }
        if c2u_bytes.is_some() && u2c_bytes.is_some() {
            return Poll::Ready("both sides finished");
        }
        if ready & TIMER != 0 {
            while Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&timer_waker))
                .is_ready()
            {
                let idle_for = coarse_now().saturating_duration_since(last_active);
                if idle_for >= idle_timeout {
                    return Poll::Ready("idle timeout");
                }
                timer = sleep(idle_timeout - idle_for);
            }
        }
        Poll::Pending
    })
    .await;
    debug!(
        "[L4:{}] TLS terminate relay ended: {} (finished directions: c→u {:?} bytes, u→c {:?} bytes)",
        name, end, c2u_bytes, u2c_bytes
    );
}

/// クライアントから読んで上流へ書く。クライアントの終わり（close_notify・EOF）で上流の書き込みの側を閉じ、流したバイト数を返す
async fn client_to_upstream<C: RelayClient>(
    client: &RefCell<&mut C>,
    upstream: &TcpStream,
    signals: &Signals,
    filter: &mut impl DataFilter,
) -> Result<u64, Stop> {
    let (fd, user_space) = {
        let mut client = client.borrow_mut();
        (client.socket().as_raw_fd(), client.tls().is_some())
    };
    let mut readable = wait_readable_fd(fd);
    let mut buf = relay_buf();
    let mut total = 0;
    loop {
        let (res, returned) = if user_space {
            read_tls(client, &mut readable, signals, buf).await
        } else {
            read_ktls(client, buf).await
        };
        buf = returned;
        match res {
            Ok(0) => break,
            Ok(n) => total += n as u64,
            Err(_) => return Err(Stop),
        }
        buf = filter.apply(buf).await.ok_or(Stop)?;
        WRITING.with(|w| w.set(true));
        let written = write_socket(upstream, buf).await;
        WRITING.with(|w| w.set(false));
        buf = written?;
        buf.clear();
    }
    crate::pool::buf_put_vec(buf);
    let _ = upstream.shutdown(std::net::Shutdown::Write);
    Ok(total)
}

/// 上流から読んでクライアントへ書く。上流の EOF でクライアントへ close_notify を送って書き込みの側を閉じ、流したバイト数を返す
async fn upstream_to_client<C: RelayClient>(
    client: &RefCell<&mut C>,
    upstream: &TcpStream,
    filter: &mut impl DataFilter,
) -> Result<u64, Stop> {
    let user_space = client.borrow_mut().tls().is_some();
    let mut buf = relay_buf();
    let mut total = 0;
    loop {
        let (res, returned) = read_socket(|buf| upstream.read(buf), buf).await;
        buf = returned;
        match res {
            Ok(0) => break,
            Ok(n) => total += n as u64,
            Err(_) => return Err(Stop),
        }
        buf = filter.apply(buf).await.ok_or(Stop)?;
        buf = if user_space {
            write_tls(client, buf).await?
        } else {
            // kTLS: カーネルが暗号化する
            write_socket_with(|buf| client.borrow().socket().write(buf), buf).await?
        };
        buf.clear();
    }
    crate::pool::buf_put_vec(buf);
    close_client_write(client, user_space).await;
    Ok(total)
}

/// 方向ごとのバッファ（長さ 0、容量は `pool::BUF_SIZE`）。スレッドローカルのプールから借り、方向が正しく終わったら返す
fn relay_buf() -> Vec<u8> {
    let mut buf = crate::pool::buf_get().into_pool_vec();
    buf.clear();
    buf
}

/// 実行器へ 1 回戻る。SQE が取れなかった操作（B-24。`WouldBlock`）のやり直しの前だけに使う
async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// ソケットの受信 1 回（完了まで持ち続ける）
async fn read_socket<F>(start: impl Fn(Vec<u8>) -> F, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>>
where
    F: Future<Output = BufResult<usize, Vec<u8>>>,
{
    loop {
        let (res, returned) = start(buf).await;
        buf = returned;
        match res {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => yield_once().await,
            res => return (res, buf),
        }
    }
}

/// kTLS のクライアントから 1 回読む。`Ok(0)` はクライアントの終わり
async fn read_ktls<C: RelayClient>(
    client: &RefCell<&mut C>,
    mut buf: Vec<u8>,
) -> BufResult<usize, Vec<u8>> {
    loop {
        // kTLS へ移る前に rustls が復号した分
        if client.borrow_mut().take_unread() {
            return client.borrow_mut().read_now(buf);
        }
        let (res, returned) = read_socket(|buf| client.borrow().socket().read(buf), buf).await;
        buf = returned;
        let Err(e) = res else {
            return (res, buf);
        };
        match client.borrow_mut().kernel_read_error(e) {
            Ok(true) => return (Ok(0), buf),
            Ok(false) => {}
            Err(e) => return (Err(e), buf),
        }
    }
}

/// ユーザー空間の TLS のクライアントから 1 回読む。`Ok(0)` はクライアントの終わり
async fn read_tls<C: RelayClient>(
    client: &RefCell<&mut C>,
    readable: &mut ReadableFd,
    signals: &Signals,
    mut buf: Vec<u8>,
) -> BufResult<usize, Vec<u8>> {
    loop {
        if !client.borrow_mut().take_unread() {
            wait_readable(readable).await;
        }
        let (res, returned) = client.borrow_mut().read_now(buf);
        buf = returned;
        match res {
            // 平文の出ないレコードだけだった。rustls が返事と一緒に、待たされていた暗号文も書き切ったかもしれない
            // （`answer_records_now`）ので、クライアントへ書く側にも見せる
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => signals.raise(UPSTREAM_TO_CLIENT),
            res => return (res, buf),
        }
    }
}

/// ソケットの可読を待つ。待ちそのものの誤りは可読とみなす（続く読み取りが、その誤りを見る）。待ちを張れなかっただけ
/// （SQE が取れない。B-24）なら、実行器へ戻って張り直す
async fn wait_readable(readable: &mut ReadableFd) {
    poll_fn(|cx| match Pin::new(&mut *readable).poll(cx) {
        Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
        polled => polled.map(|_| ()),
    })
    .await
}

#[inline]
async fn write_socket(io: &TcpStream, buf: Vec<u8>) -> Result<Vec<u8>, Stop> {
    write_socket_with(|buf| io.write(buf), buf).await
}

/// `buf` を全部、ソケットへ書いて返す（残りは詰めずに、オフセットで続ける）
async fn write_socket_with<F>(
    start: impl Fn(SlicedIoBuf<Vec<u8>>) -> F,
    buf: Vec<u8>,
) -> Result<Vec<u8>, Stop>
where
    F: Future<Output = BufResult<usize, SlicedIoBuf<Vec<u8>>>>,
{
    let mut left = buf.len();
    let mut buf = SlicedIoBuf::new(buf);
    while left > 0 {
        let (res, returned) = start(buf).await;
        buf = returned;
        match res {
            Ok(n) if n > 0 => {
                buf.advance(n);
                left = left.saturating_sub(n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => yield_once().await,
            _ => return Err(Stop),
        }
    }
    Ok(buf.into_inner())
}

/// `buf` を全部、ユーザー空間の TLS で書いて返す。送信バッファの空きを待つ間は、接続を借りない
async fn write_tls<C: RelayClient>(
    client: &RefCell<&mut C>,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, Stop> {
    let mut at = 0;
    while at < buf.len() {
        let mut write = {
            let mut client = client.borrow_mut();
            let fd = client.socket().as_raw_fd();
            ClientTlsWrite::begin(fd, client.tls().map(|conn| &mut **conn), buf, at)
        };
        let (res, returned) = finish_tls_write(client, &mut write).await;
        buf = returned;
        match res {
            Ok(n) if n > 0 => at += n,
            _ => return Err(Stop),
        }
    }
    Ok(buf)
}

async fn finish_tls_write<C: RelayClient>(
    client: &RefCell<&mut C>,
    write: &mut ClientTlsWrite,
) -> BufResult<usize, Vec<u8>> {
    poll_fn(|cx| {
        let mut client = client.borrow_mut();
        let fd = client.socket().as_raw_fd();
        write.poll(fd, client.tls().map(|conn| &mut **conn), cx)
    })
    .await
}

/// クライアントへ close_notify を送り、書き込みの側を閉じる（クライアントからの読み取りは続けられる）。送信バッファの空きを待つ
/// 上限は、接続のアイドルの期限。送れなくても閉じることに変わりは無い
async fn close_client_write<C: RelayClient>(client: &RefCell<&mut C>, user_space: bool) {
    if user_space {
        let mut write = {
            let mut client = client.borrow_mut();
            let fd = client.socket().as_raw_fd();
            ClientTlsWrite::close_notify(fd, client.tls().map(|conn| &mut **conn))
        };
        let _ = finish_tls_write(client, &mut write).await;
    } else {
        let mut writable = wait_writable_fd(client.borrow().socket().as_raw_fd());
        loop {
            let sent = client.borrow_mut().send_kernel_close_notify();
            match sent {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => break,
            }
            match (&mut writable).await {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => yield_once().await,
                _ => {}
            }
        }
    }
    let _ = client.borrow().socket().shutdown(std::net::Shutdown::Write);
}
