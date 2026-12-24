//! B-982・B-983: ワーカーが走れなかった後も、期限が早く切れない・届いていたデータが期限に勝つ（全部のバックエンド）

// 理由付き allow: ワーカーが走れない間を、テストのスレッドを止めて作る（データプレーンの外）。
#![allow(clippy::disallowed_methods)]

use std::future::Future;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::io::AsyncReadRent;
use super::tcp::TcpStream;
use super::time::{coarse_now, sleep, timeout, timeout_tick, Elapsed, Sleep, COARSE_CLOCK_MIN};

/// 短い期限（ルートの `client_body_timeout_secs = 1` と同じ）
const IDLE: Duration = Duration::from_secs(1);

/// つないだ veil の側のソケットと相手の端で `f` を走らせる
fn with_pair<F: Future<Output = ()> + 'static>(
    f: impl FnOnce(TcpStream, std::net::TcpStream) -> F + 'static,
) {
    #[cfg(veil_rt_uring)]
    if super::ring::IoUring::new(8, 0).is_err() {
        eprintln!("io_uring unavailable; skipping");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    super::block_on(async move {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (peer, _) = listener.accept().unwrap();
        f(stream, peer).await;
    });
}

/// 期限つきの読みを 1 回。読めたバイト数（期限切れは `None`）と待った時間
async fn read_within_limit(stream: &mut TcpStream, limit: Duration) -> (Option<usize>, Duration) {
    let started = Instant::now();
    let got = match timeout(limit, stream.read(Vec::with_capacity(16))).await {
        Ok((res, _buf)) => Some(res.expect("read")),
        Err(Elapsed) => None,
    };
    (got, started.elapsed())
}

/// park の後、読みの待ちを始める前にワーカーが `blocked` の間走れない。相手は待ちの始まりから `after` 後に書く
fn worker_blocked_before_the_wait(blocked: Duration, after: Duration) {
    with_pair(move |mut stream, mut peer| async move {
        // park させて、粗い時計を今にする
        sleep(Duration::from_millis(20)).await;
        std::thread::sleep(blocked);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(after);
            let _ = peer.write_all(b"x");
            peer
        });
        let (got, waited) = read_within_limit(&mut stream, IDLE).await;
        let _peer = writer.join().unwrap();
        assert_eq!(
            got,
            Some(1),
            "the deadline ({IDLE:?}) fired {waited:?} after the wait started"
        );
    });
}

/// 直す前は、待ち始めてすぐ切れた（止まった時間が期限より長い）
#[test]
fn b982_a_wait_after_a_stall_longer_than_the_limit_gets_the_whole_limit() {
    worker_blocked_before_the_wait(Duration::from_millis(1200), Duration::from_millis(200));
}

/// 直す前は、300 ms で切れた
#[test]
fn b982_a_wait_after_a_shorter_stall_gets_the_whole_limit() {
    worker_blocked_before_the_wait(Duration::from_millis(700), Duration::from_millis(500));
}

/// 粗い時計を今から `STALE` だけ古くして `f` を走らせる（スレッドローカルなので、専用のスレッドで）
fn with_stale_clock(f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(|| {
        super::timer::refresh_now();
        std::thread::sleep(STALE);
        f();
    })
    .join()
    .unwrap();
}

const STALE: Duration = Duration::from_millis(50);

/// 下限以上の期限は粗い時計から数える（時計を読まない）。下限より短い期限は、作った時刻から数える
#[test]
fn b982_only_limits_below_the_minimum_read_the_clock() {
    with_stale_clock(|| {
        let coarse = coarse_now();
        for limit in [COARSE_CLOCK_MIN, 2 * COARSE_CLOCK_MIN] {
            assert_eq!(sleep(limit).deadline(), coarse + limit, "{limit:?}");
        }
        for limit in [
            Duration::from_millis(1),
            IDLE,
            COARSE_CLOCK_MIN - Duration::from_millis(1),
        ] {
            assert!(
                sleep(limit).deadline() >= coarse + STALE + limit,
                "{limit:?} was counted from the stale clock"
            );
        }
    });
}

/// 周期の見回りは、短くても粗い時計から数える
#[test]
fn b982_ticks_never_read_the_clock() {
    with_stale_clock(|| {
        let coarse = coarse_now();
        for every in [Duration::from_millis(1), IDLE, COARSE_CLOCK_MIN] {
            assert_eq!(Sleep::tick(every).deadline(), coarse + every, "{every:?}");
        }
    });
}

/// `timeout_tick` は待ちを区切り、先に終わった中身の結果を返す
#[test]
fn b982_timeout_tick_bounds_the_wait() {
    with_pair(|mut stream, mut peer| async move {
        let tick = Duration::from_millis(30);
        let idle = timeout_tick(tick, std::future::pending::<()>()).await;
        assert_eq!(idle, Err(Elapsed));
        peer.write_all(b"x").unwrap();
        let read = timeout_tick(IDLE, stream.read(Vec::with_capacity(16))).await;
        assert_eq!(read.expect("data before the tick").0.unwrap(), 1);
    });
}

/// 読みの待ちを置いた後に、相手が 1 バイトを書き、ワーカーが期限より長く走れない。`yields` が 0 でなければ、
/// 走れるようになった後も実行可能の列を空にしない（park せずに期限と完了を取り込む経路）
fn data_arrives_while_the_worker_is_blocked(yields: u32) {
    with_pair(move |mut stream, peer| async move {
        let peer = Rc::new(peer);
        let writer = peer.clone();
        super::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            (&*writer).write_all(b"x").unwrap();
            std::thread::sleep(Duration::from_millis(500));
            for _ in 0..yields {
                super::yield_now().await;
            }
        });
        let (got, waited) = read_within_limit(&mut stream, Duration::from_millis(300)).await;
        assert_eq!(got, Some(1), "timed out after {waited:?} with data waiting");
        drop(peer);
    });
}

#[test]
fn b983_data_that_arrived_while_the_worker_was_blocked_beats_the_timer() {
    data_arrives_while_the_worker_is_blocked(0);
}

#[test]
fn b983_data_that_arrived_while_blocked_beats_the_timer_with_a_busy_queue() {
    data_arrives_while_the_worker_is_blocked(500);
}

/// 完了を刈り取った後、タイマーを起こす前にワーカーが止まり、その間にデータが届いて期限も切れた形（プロセスの停止では、
/// park の後の `poll_completions` と `fire_expired` の間がこれになる）。直す前は、CQ に残った完了より期限が勝った
#[cfg(veil_rt_uring)]
#[test]
fn b983_a_completion_not_reaped_yet_beats_the_expired_timer() {
    use std::cell::Cell;
    use std::task::Poll;

    with_pair(|mut stream, mut peer| async move {
        let out = Rc::new(Cell::new(None));
        let slot = out.clone();
        super::spawn(async move {
            let limit = Duration::from_millis(200);
            slot.set(Some(read_within_limit(&mut stream, limit).await));
        });
        // park して、読みの SQE をカーネルへ渡す
        sleep(Duration::from_millis(50)).await;
        peer.write_all(b"x").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        super::timer::fire_expired(super::timer::refresh_now());
        // 刈り取らずに実行器へ戻り、起きた読みのタスクを先に poll させる
        let mut returned = false;
        std::future::poll_fn(move |cx| {
            if std::mem::replace(&mut returned, true) {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        let (got, waited) = out.get().expect("the reader must have run");
        assert_eq!(got, Some(1), "timed out after {waited:?} with data waiting");
    });
}
