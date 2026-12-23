//! TLS 終端の L4 の中継（B-774）: 復号したクライアントの側と平文の上流の間を、両方向とも独立に流す。
//!
//! 2 つの方向（[`client_to_upstream`]・[`upstream_to_client`]）を、接続の 1 つのタスクの中で別々に進める（タスクは分けない。
//! rustls の状態を共有できない）。片方向が書き込みや相手のデータを待つ間も、もう片方向は流れる。
//!
//! 不変条件:
//!
//! - **TLS のストリームを待ちをまたいで借りない**: 両方向が同じ rustls の状態を使うので、`RefCell` の借用は 1 回の poll の中の
//!   同期の区間だけ。待つもの（可読・書き込み・受信の操作）は方向の側に持つ。
//! - **ユーザー空間の TLS は、可読の待ちを張っていない間だけ読む**（B-833）。待ちは張ったら終わるまで持ち続け（別の方向で起きても
//!   張り直さない）、終わってから読む。待たずに読むのは、続きが在る見込みのとき（rustls が復号済みの平文か close_notify を
//!   持っている = ソケットの可読では通知されない・直前の読みが満杯のレコード 1 つ分以上だった）だけで、`WouldBlock` なら必ず
//!   待ちへ戻る。[`ReadableFd`] は poll されたときだけ待ちを張り、終わると張っていない状態に戻るので、待たない読みの後に古い
//!   完了は残らない。
//! - **平文・kTLS のソケットの受信（io_uring の RECV）は、始めたら完了まで持ち続ける**（途中で捨てると、カーネルが受け取った
//!   データを失う）。捨てるのは接続を終えるときだけ。
//! - **起きた方向だけを poll する**（[`Signals`]）。両方を poll すると、reactor では起きていない側が `read(2)` を空打ちする（F-173）。
//!   読む側が書く側を起こすのは、書く側が TLS の送信の空きを待っている間だけ（[`Shared::tls_write_waiting`]）。
//! - 断片ごとの確保・タイマー・ロックは無い。バッファは方向ごとに 1 つ、アイドルの期限は接続に 1 つ。

use std::cell::{Cell, RefCell};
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
use crate::tls_writev::{answer_records_now, ClientTlsWrite, FILL_READS};

/// 中継のクライアントの側（TLS のサーバ側のストリーム）。どの操作も待たず、終わった後に借用を残さない。
pub(crate) trait RelayClient {
    /// 下のソケット
    fn socket(&self) -> &TcpStream;

    /// ユーザー空間の TLS の状態。kTLS（カーネルが暗号化・復号する）なら `None`
    fn tls(&mut self) -> Option<&mut rustls::ServerConnection>;

    /// ソケットの可読では通知されないもの（復号済みの平文・受けた close_notify）が残っているか
    fn take_unread(&mut self) -> bool;

    /// 待たずに 1 回読む（`buf` は空）。届いているものが無ければ `WouldBlock`、生の読み 1 回分を取り込んで平文が出なければ
    /// `Interrupted`。協調の予算を数えない（1 回の poll で終わる。B-816）
    fn read_step(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>>;

    /// 待たずに読む（`buf` は空）。平文が出なければ `WouldBlock`。ユーザー空間の TLS か、[`Self::take_unread`] が真のときだけ呼ぶ
    ///
    /// 生の読みは [`FILL_READS`] 回まで。平文の出ないレコード（KeyUpdate と空のデータの交互は、rustls の回数の制限に掛からない）
    /// を途切れずに送る相手には `WouldBlock` が来ない。上限で戻ったときも、続きはソケットに在るので可読の待ちがすぐ終わる。
    /// 満杯のレコードは生の読み 1 回（16 KiB）より大きいので、1 回では区切らない
    fn read_now(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        for _ in 0..FILL_READS {
            let (res, returned) = self.read_step(buf);
            buf = returned;
            match res {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                res => return (res, buf),
            }
        }
        // `WouldBlock` で戻る読みと同じく、取り込んだ KeyUpdate に答える
        let fd = self.socket().as_raw_fd();
        if let Some(conn) = self.tls() {
            answer_records_now(fd, conn);
        }
        (Err(io::ErrorKind::WouldBlock.into()), buf)
    }

    /// kTLS のソケットの読み取りの誤り: 平文以外のレコードなら取り出す。`Ok(true)` は close_notify、`Ok(false)` は読み捨てた
    /// （読み直す）
    fn kernel_read_error(&mut self, e: io::Error) -> io::Result<bool> {
        Err(e)
    }

    /// 上流が途中で切れた: 閉じるときに close_notify を送らない（クライアントに、切り詰めを正しい終わりと見せない）
    fn mark_truncated(&self);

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

/// 方向の間で見せ合う状態（どちらの方向も同じタスクの中なので、`Cell` で足りる）
#[derive(Default)]
struct Shared {
    /// 上流 → クライアントが、TLS の暗号文を書く空きを待っている
    tls_write_waiting: Cell<bool>,
    /// 上流への書き込みが、接続の失敗（リセット・時間切れなど）を受け取った。カーネルは失敗を 1 度しか返さず、この後の読みは
    /// 残りのデータの後に EOF になるので、その EOF は正しい終わりではない（[`upstream_may_end_cleanly`]）
    upstream_failed: Cell<bool>,
}

/// 上流への書き込みの誤り `e` の後の、上流の EOF が正しい終わりであり得るか。上流が応答と FIN を送った後に受け取らなくなった
/// 形（`BrokenPipe`）だけ。0 バイトの書き込み（`WriteZero`）は相手が閉じた印ではないので、失敗の側に入れる
fn upstream_may_end_cleanly(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::BrokenPipe
}

/// 直前の読みがこれ以上なら、続きが在る見込みとみなして待たずに読む（TLS の満杯のレコード 1 つ分の平文）。往復の形の短い読みは
/// これに届かず、空振りの `read(2)` をしない
const FULL_RECORD: usize = 16 * 1024;

/// 接続を終える（クライアントの側の誤り・上流の読み取りの誤り・フィルタの Close）。両側を閉じる
struct Stop;

/// クライアントと上流の間を、両側が閉じるまで中継する。
///
/// 片側の終わり（EOF・close_notify）は、もう片側の書き込みを閉じて伝え、残った方向は続ける。上流への書き込みの誤りは
/// クライアント → 上流だけを終え、上流から届いている応答は渡し切る。ほかの誤りは両方を閉じ、上流の読み取りの誤りでは
/// close_notify を送らない。`idle_timeout` の間どちらの方向も進まなければ閉じる（片方向だけが流れている間は閉じない）。戻った後、
/// 呼び出し側がストリームを落とす。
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
    let shared = Shared::default();
    let mut c2u = std::pin::pin!(client_to_upstream(
        &client,
        upstream,
        &signals,
        &shared,
        &mut downstream_filter
    ));
    let mut u2c = std::pin::pin!(upstream_to_client(
        &client,
        upstream,
        &shared,
        &mut upstream_filter
    ));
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
        if ready & UPSTREAM_TO_CLIENT != 0 && u2c_bytes.is_none() {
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

/// クライアントから読んで上流へ書く。クライアントの終わり（close_notify・EOF）で上流の書き込みの側を閉じ、読んだバイト数を返す。
/// 上流へ書けなくなったときも、この方向だけを終える（この後はクライアントから読まない）
async fn client_to_upstream<C: RelayClient>(
    client: &RefCell<&mut C>,
    upstream: &TcpStream,
    signals: &Signals,
    shared: &Shared,
    filter: &mut impl DataFilter,
) -> Result<u64, Stop> {
    let (fd, user_space) = {
        let mut client = client.borrow_mut();
        (client.socket().as_raw_fd(), client.tls().is_some())
    };
    let mut readable = wait_readable_fd(fd);
    let mut buf = relay_buf();
    let mut total = 0;
    // 続きが在る見込み（可読を待たずに読む）
    let mut more = false;
    loop {
        let (res, returned) = if user_space {
            read_tls(client, &mut readable, signals, shared, more, buf).await
        } else {
            read_ktls(client, buf).await
        };
        buf = returned;
        match res {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                more = n >= FULL_RECORD;
            }
            Err(_) => return Err(Stop),
        }
        buf = filter.apply(buf).await.ok_or(Stop)?;
        // 書く物が無い周は書き込みで実行器へ戻らないので、続きが在る見込みでも可読を待つ（もう片方の方向を待たせない）
        more &= !buf.is_empty();
        buf = match write_socket(|buf| upstream.write(buf), buf).await {
            Ok(buf) => buf,
            Err(e) => {
                // 上流が要求を読み切らずに応答して閉じた形: 届いている応答は、もう片方の方向が渡し切る
                shared.upstream_failed.set(!upstream_may_end_cleanly(&e));
                let _ = upstream.shutdown(std::net::Shutdown::Write);
                return Ok(total);
            }
        };
        buf.clear();
    }
    recycle(buf);
    let _ = upstream.shutdown(std::net::Shutdown::Write);
    Ok(total)
}

/// 上流から読んでクライアントへ書く。上流の EOF でクライアントへ close_notify を送って書き込みの側を閉じ、流したバイト数を返す。
/// 上流が途中で切れたら、close_notify を送らずに接続を終える
async fn upstream_to_client<C: RelayClient>(
    client: &RefCell<&mut C>,
    upstream: &TcpStream,
    shared: &Shared,
    filter: &mut impl DataFilter,
) -> Result<u64, Stop> {
    let user_space = client.borrow_mut().tls().is_some();
    let mut buf = relay_buf();
    let mut total = 0;
    loop {
        let (res, returned) = read_socket(|buf| upstream.read(buf), buf).await;
        buf = returned;
        match res {
            Ok(0) if !shared.upstream_failed.get() => break,
            Ok(n) if n > 0 => total += n as u64,
            _ => {
                client.borrow().mark_truncated();
                return Err(Stop);
            }
        }
        buf = filter.apply(buf).await.ok_or(Stop)?;
        buf = if user_space {
            write_tls(client, shared, buf).await?
        } else {
            // kTLS: カーネルが暗号化する
            write_socket(|buf| client.borrow().socket().write(buf), buf)
                .await
                .map_err(|_| Stop)?
        };
        buf.clear();
    }
    recycle(buf);
    close_client_write(client, shared, user_space).await;
    Ok(total)
}

/// 方向ごとのバッファ（長さ 0、容量は `pool::BUF_SIZE`）。スレッドローカルのプールから借り、方向が正しく終わったら返す
fn relay_buf() -> Vec<u8> {
    let mut buf = crate::pool::buf_get().into_pool_vec();
    buf.clear();
    buf
}

/// 方向のバッファをプールへ返す。フィルタが容量を伸ばした `Vec` は返さずに落とす（プールは容量の上限を見ない）
fn recycle(buf: Vec<u8>) {
    if buf.capacity() <= crate::pool::BUF_SIZE {
        crate::pool::buf_put_vec(buf);
    }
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

/// ユーザー空間の TLS のクライアントから 1 回読む。`Ok(0)` はクライアントの終わり。`more` なら、最初の 1 回は可読を待たずに読む
/// （空振りの `read(2)` は 1 回まで）
async fn read_tls<C: RelayClient>(
    client: &RefCell<&mut C>,
    readable: &mut ReadableFd,
    signals: &Signals,
    shared: &Shared,
    mut more: bool,
    mut buf: Vec<u8>,
) -> BufResult<usize, Vec<u8>> {
    loop {
        if !client.borrow_mut().take_unread() && !more {
            wait_readable(readable).await;
        }
        // reactor の可読の待ちは、可読なら予算を数えずにその場で終わる。平文の出ない読み・フィルタが捨てた周が続く間も
        // 実行器へ戻るように、読む前に数える（B-816・B-865。`read_now` の中では数えられない。io_uring は待ちが必ず戻る）
        #[cfg(veil_rt_reactor)]
        crate::tls_writev::CoopTick.await;
        let (res, returned) = client.borrow_mut().read_now(buf);
        buf = returned;
        match res {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                more = false;
                // 平文の出ないレコードだけだった（か、読みの回数の上限で戻った）。rustls が返事と一緒に、待たされていた暗号文も
                // 書き切ったかもしれない（`answer_records_now`）ので、書く空きを待っている側にも見せる
                if shared.tls_write_waiting.get() {
                    signals.raise(UPSTREAM_TO_CLIENT);
                }
            }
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

/// `buf` を全部、ソケットへ書いて返す（残りは詰めずに、オフセットで続ける）
async fn write_socket<F>(
    start: impl Fn(SlicedIoBuf<Vec<u8>>) -> F,
    buf: Vec<u8>,
) -> io::Result<Vec<u8>>
where
    F: Future<Output = BufResult<usize, SlicedIoBuf<Vec<u8>>>>,
{
    let mut left = buf.len();
    let mut buf = SlicedIoBuf::new(buf);
    while left > 0 {
        let (res, returned) = start(buf).await;
        buf = returned;
        match res {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf.advance(n);
                left = left.saturating_sub(n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => yield_once().await,
            Err(e) => return Err(e),
        }
    }
    Ok(buf.into_inner())
}

/// `buf` を全部、ユーザー空間の TLS で書いて返す。送信バッファの空きを待つ間は、接続を借りない
async fn write_tls<C: RelayClient>(
    client: &RefCell<&mut C>,
    shared: &Shared,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, Stop> {
    let mut at = 0;
    while at < buf.len() {
        let mut write = {
            let mut client = client.borrow_mut();
            let fd = client.socket().as_raw_fd();
            ClientTlsWrite::begin(fd, client.tls().map(|conn| &mut **conn), buf, at)
        };
        let (res, returned) = finish_tls_write(client, shared, &mut write).await;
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
    shared: &Shared,
    write: &mut ClientTlsWrite,
) -> BufResult<usize, Vec<u8>> {
    poll_fn(|cx| {
        let mut client = client.borrow_mut();
        let fd = client.socket().as_raw_fd();
        let polled = write.poll(fd, client.tls().map(|conn| &mut **conn), cx);
        shared.tls_write_waiting.set(polled.is_pending());
        polled
    })
    .await
}

/// クライアントへ close_notify を送り、書き込みの側を閉じる（クライアントからの読み取りは続けられる）。送信バッファの空きを待つ
/// 上限は、接続のアイドルの期限。送れなくても閉じることに変わりは無い
async fn close_client_write<C: RelayClient>(
    client: &RefCell<&mut C>,
    shared: &Shared,
    user_space: bool,
) {
    if user_space {
        let mut write = {
            let mut client = client.borrow_mut();
            let fd = client.socket().as_raw_fd();
            ClientTlsWrite::close_notify(fd, client.tls().map(|conn| &mut **conn))
        };
        let _ = finish_tls_write(client, shared, &mut write).await;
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::pool::idle_tls_test_util as util;
    use std::io::{Read, Write};

    #[cfg(veil_ktls)]
    use crate::ktls_rustls::KtlsServerStream as ServerTls;
    #[cfg(not(veil_ktls))]
    use crate::simple_tls::SimpleTlsServerStream as ServerTls;

    // 理由付き allow: 試験のスレッド
    #[allow(clippy::disallowed_methods)]
    fn pause(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn pattern(at: usize) -> u8 {
        (at ^ (at >> 8) ^ (at >> 16)) as u8
    }

    /// 上流が応答を書いて閉じ、上流への書き込みが誤りになっても、読まずにいたクライアントへ残りが全部届き、close_notify で
    /// 終わる
    #[test]
    fn b774_an_upstream_write_error_keeps_the_response() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (mut client, server, _) = util::handshake(0);
        let (ours, mut client_sock) = util::plain_pair();
        let (upstream, mut up) = util::plain_pair();
        let peer = std::thread::spawn(move || {
            // クライアントは読まない。書けなくなったまま 1 秒進まなければ、中継はクライアントへの書き込みで止まっている
            up.set_nonblocking(true).unwrap();
            let (mut sent, mut stalled) = (0, 0);
            while stalled < 100 {
                let block: Vec<u8> = (sent..sent + 8192).map(pattern).collect();
                match up.write(&block) {
                    Ok(n) => (sent, stalled) = (sent + n, 0),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        stalled += 1;
                        pause(10);
                    }
                    Err(e) => panic!("upstream write: {e}"),
                }
            }
            drop(up);
            // 上流が閉じた後の要求の続きが、書き込みの誤りになる
            client.writer().write_all(b"rest of the request").unwrap();
            while client.wants_write() {
                client.write_tls(&mut client_sock).unwrap();
            }
            pause(300);
            let mut got = Vec::new();
            let clean = loop {
                if client.read_tls(&mut client_sock).unwrap() == 0 {
                    break false;
                }
                let state = client.process_new_packets().unwrap();
                let at = got.len();
                got.resize(at + state.plaintext_bytes_to_read(), 0);
                client.reader().read_exact(&mut got[at..]).unwrap();
                if state.peer_has_closed() {
                    break true;
                }
            };
            (sent, got, clean)
        });
        crate::runtime::block_on(async move {
            let mut client = ServerTls::for_test(ours, server);
            relay(
                &mut client,
                &upstream,
                Duration::from_secs(20),
                "test",
                PassThrough,
                PassThrough,
            )
            .await;
        });
        let (sent, got, clean) = peer.join().unwrap();
        assert_eq!(got.len(), sent, "close_notify: {clean}");
        assert!(got.iter().enumerate().all(|(i, b)| *b == pattern(i)));
        assert!(clean, "the response ended without close_notify");
    }

    /// 途中までのレコードが届いても、書く側を起こすのは、書く側が TLS の送信の空きを待っている間だけ
    #[test]
    fn b774_a_partial_record_wakes_only_a_waiting_writer() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        for waiting in [false, true] {
            let (mut client, server, _) = util::handshake(0);
            let (ours, mut client_sock) = util::plain_pair();
            let peer = std::thread::spawn(move || {
                client.writer().write_all(&[7; 1000]).unwrap();
                let mut record = Vec::new();
                client.write_tls(&mut record).unwrap();
                for part in record.chunks(400) {
                    client_sock.write_all(part).unwrap();
                    pause(100);
                }
                client_sock
            });
            let (n, bits) = crate::runtime::block_on(async move {
                let mut client = ServerTls::for_test(ours, server);
                let mut readable = wait_readable_fd(client.socket().as_raw_fd());
                let client = RefCell::new(&mut client);
                let signals = Signals {
                    bits: AtomicU8::new(0),
                    task: poll_fn(|cx| Poll::Ready(cx.waker().clone())).await,
                };
                let shared = Shared::default();
                shared.tls_write_waiting.set(waiting);
                let (res, _) = read_tls(
                    &client,
                    &mut readable,
                    &signals,
                    &shared,
                    false,
                    relay_buf(),
                )
                .await;
                (res.unwrap(), signals.take())
            });
            drop(peer.join().unwrap());
            assert_eq!(n, 1000);
            assert_eq!(bits, if waiting { UPSTREAM_TO_CLIENT } else { 0 });
        }
    }

    /// 上流への書き込みの誤りの後の EOF を正しい終わりとみなすのは、EPIPE のときだけ
    #[test]
    fn b774_only_a_broken_pipe_leaves_a_clean_end() {
        for (code, clean) in [
            (libc::EPIPE, true),
            (libc::ECONNRESET, false),
            (libc::ETIMEDOUT, false),
            (libc::EHOSTUNREACH, false),
            (libc::ENETDOWN, false),
        ] {
            let e = io::Error::from_raw_os_error(code);
            assert_eq!(upstream_may_end_cleanly(&e), clean, "{e}");
        }
        assert!(!upstream_may_end_cleanly(&io::ErrorKind::WriteZero.into()));
    }

    /// 呼ばれた方向を記し、`keep` が偽なら全部捨てるフィルタ
    #[cfg(veil_rt_uring)]
    struct Recorder {
        name: char,
        keep: bool,
        calls: std::rc::Rc<RefCell<String>>,
    }

    #[cfg(veil_rt_uring)]
    impl DataFilter for Recorder {
        fn apply(&mut self, mut buf: Vec<u8>) -> impl Future<Output = Option<Vec<u8>>> {
            self.calls.borrow_mut().push(self.name);
            if !self.keep {
                buf.clear();
            }
            std::future::ready(Some(buf))
        }
    }

    /// フィルタが満杯のレコードを捨て続けても、続きが在る間ずっと回らず、もう片方の方向が進む（reactor は可読の待ちがその場で
    /// 終わるので、協調の予算で戻る。
    /// [`b774_discarded_plaintext_lets_the_neighbor_run`]）
    #[cfg(veil_rt_uring)]
    #[test]
    fn b774_discarded_records_do_not_hold_the_other_direction() {
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        const RECORDS: usize = 6;
        let (mut client, server, _) = util::handshake(0);
        let (ours, mut client_sock) = util::plain_pair();
        let (upstream, mut up) = util::plain_pair();
        // どちらの方向も、中継を始める前に全部届いている
        client.set_buffer_limit(None);
        client
            .writer()
            .write_all(&vec![7; RECORDS * FULL_RECORD])
            .unwrap();
        client.send_close_notify();
        while client.wants_write() {
            client.write_tls(&mut client_sock).unwrap();
        }
        up.write_all(b"reply").unwrap();
        up.shutdown(std::net::Shutdown::Write).unwrap();
        let calls = crate::runtime::block_on(async move {
            let calls = std::rc::Rc::new(RefCell::new(String::new()));
            let filter = |name, keep| Recorder {
                name,
                keep,
                calls: calls.clone(),
            };
            let mut client = ServerTls::for_test(ours, server);
            relay(
                &mut client,
                &upstream,
                Duration::from_secs(20),
                "test",
                filter('c', false),
                filter('u', true),
            )
            .await;
            calls.take()
        });
        assert_eq!(calls.matches('c').count(), RECORDS, "{calls}");
        assert!(calls.find('u').unwrap() < 3, "{calls}");
    }

    /// 常に可読のクライアント。隣のタスクが走るか、安全弁の回数に達したら終わる（EOF）
    struct AlwaysReadable {
        sock: TcpStream,
        conn: rustls::ServerConnection,
        /// 読むたびに満杯のレコードの平文が出る（偽なら、平文の出ないレコードだけ）
        plaintext: bool,
        calls: std::rc::Rc<Cell<u32>>,
        neighbor_ran: std::rc::Rc<Cell<bool>>,
    }

    /// 直っていない輪はハングさせずにここで落とす
    const SAFETY_LIMIT: u32 = 10_000;

    impl RelayClient for AlwaysReadable {
        fn socket(&self) -> &TcpStream {
            &self.sock
        }

        fn tls(&mut self) -> Option<&mut rustls::ServerConnection> {
            Some(&mut self.conn)
        }

        fn take_unread(&mut self) -> bool {
            false
        }

        fn read_step(&mut self, mut buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
            if self.neighbor_ran.get() || self.calls.get() >= SAFETY_LIMIT {
                return (Ok(0), buf);
            }
            self.calls.set(self.calls.get() + 1);
            if !self.plaintext {
                return (Err(io::ErrorKind::WouldBlock.into()), buf);
            }
            buf.resize(FULL_RECORD, 7);
            (Ok(FULL_RECORD), buf)
        }

        fn mark_truncated(&self) {}
    }

    /// 全部捨てるフィルタ
    struct Discard;

    impl DataFilter for Discard {
        fn apply(&mut self, mut buf: Vec<u8>) -> impl Future<Output = Option<Vec<u8>>> {
            buf.clear();
            std::future::ready(Some(buf))
        }
    }

    /// 書く物の出ない可読が続く間も、同じ実行器のほかのタスクが走る（reactor の可読の待ちは予算を数えない）
    fn the_neighbor_runs(plaintext: bool) {
        use std::rc::Rc;
        if !util::runtime_available() {
            eprintln!("skip: async runtime unavailable (io_uring denied in this sandbox)");
            return;
        }
        let (_client, conn, _) = util::handshake(0);
        let (sock, mut peer) = util::plain_pair();
        // 読まれないまま残るので、ずっと可読
        peer.write_all(b"x").unwrap();
        let (upstream, up) = util::plain_pair();
        drop(up);
        let (calls, ran) = crate::runtime::block_on(async move {
            let calls = Rc::new(Cell::new(0));
            let ran = Rc::new(Cell::new(false));
            let mut client = AlwaysReadable {
                sock,
                conn,
                plaintext,
                calls: calls.clone(),
                neighbor_ran: ran.clone(),
            };
            let neighbor = ran.clone();
            crate::runtime::spawn(async move { neighbor.set(true) });
            relay(
                &mut client,
                &upstream,
                Duration::from_secs(10),
                "test",
                Discard,
                PassThrough,
            )
            .await;
            (calls.get(), ran.get())
        });
        drop(peer);
        assert!(
            ran && calls < SAFETY_LIMIT,
            "the neighbor did not run within {SAFETY_LIMIT} reads (ran: {ran}, reads: {calls})"
        );
    }

    /// 平文の出ないレコードの列（B-865 と同じ形）
    #[test]
    fn b774_records_without_plaintext_let_the_neighbor_run() {
        the_neighbor_runs(false);
    }

    /// フィルタが捨て続ける平文の列
    #[test]
    fn b774_discarded_plaintext_lets_the_neighbor_run() {
        the_neighbor_runs(true);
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

    /// クライアントが [`EmptyRecords`] で書く接続
    fn handshake_with_empty_records() -> (rustls::ClientConnection, rustls::ServerConnection) {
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
        let (client, server, _) = util::handshake_as(0, Arc::new(provider));
        (client, server)
    }

    /// 平文の出ないレコード（KeyUpdate と空のデータの交互。互いに rustls の回数の制限を戻すので、相手は続けられる）が
    /// 溜まっていても、1 回の `read_now` は決まった回数の読みで戻る。続きは失われない
    #[test]
    fn b774_read_now_caps_reads_without_plaintext() {
        let (mut client, server) = handshake_with_empty_records();
        let mut wire = Vec::new();
        while wire.len() < 96 * 1024 {
            client.refresh_traffic_keys().unwrap();
            client.writer().write_all(EMPTY).unwrap();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
        }
        client.writer().write_all(b"end").unwrap();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let (ours, mut sock) = util::plain_pair();
        // 読む前に全部書き終えている。相手は開けたまま
        sock.write_all(&wire).expect("the records did not fit");
        let mut server = ServerTls::for_test(ours, server);
        let (res, mut buf) = server.read_now(relay_buf());
        let e = res.expect_err("the whole stream was read in one call");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
        let mut calls = 1;
        let n = loop {
            let (res, returned) = server.read_now(buf);
            buf = returned;
            calls += 1;
            match res {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && calls < 10 => {}
                res => break res.unwrap(),
            }
        };
        assert_eq!((n, &buf[..]), (3, &b"end"[..]), "after {calls} calls");
    }

    /// 協調の予算を使い切った poll の中でも、`read_now`（1 回だけ poll して終える）は誤りにならず、データもバッファも失わない
    /// （B-816 の `try_read` と同じ）
    #[cfg(veil_rt_reactor)]
    #[test]
    fn b774_read_now_never_pends_when_the_budget_is_spent() {
        let (mut client, server, _) = util::handshake(0);
        let (ours, mut sock) = util::plain_pair();
        let mut take = |data: &[u8], key_update: bool| {
            if key_update {
                client.refresh_traffic_keys().unwrap();
            }
            client.writer().write_all(data).unwrap();
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            wire
        };
        let key_update = take(b"", true);
        let data = take(&[7; FULL_RECORD], false);
        let (first, rest) = data.split_at(1000);
        crate::runtime::block_on(async move {
            let mut server = ServerTls::for_test(ours, server);
            // 何も届いていない・平文の出ないレコードだけ・途中までのレコード・残り
            for (sent, plaintext) in [
                (&[][..], 0),
                (&key_update[..], 0),
                (first, 0),
                (rest, FULL_RECORD),
            ] {
                sock.write_all(sent).unwrap();
                poll_fn(|cx| {
                    while crate::runtime::executor::coop_proceed(cx) {}
                    let (res, buf) = server.read_now(relay_buf());
                    match res {
                        Ok(n) => assert_eq!((n, buf.len()), (plaintext, plaintext)),
                        Err(e) => {
                            assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
                            assert_eq!(plaintext, 0);
                        }
                    }
                    assert_eq!(buf.capacity(), crate::pool::BUF_SIZE, "the buffer was lost");
                    Poll::Ready(())
                })
                .await;
            }
        });
    }

    /// フィルタが伸ばした `Vec` はプールへ返らない
    #[test]
    fn b774_an_oversized_buffer_does_not_enter_the_pool() {
        recycle(relay_buf());
        recycle(Vec::with_capacity(crate::pool::BUF_SIZE * 2));
        assert_eq!(relay_buf().capacity(), crate::pool::BUF_SIZE);
    }
}
