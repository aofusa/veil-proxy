//! B-972 の調査の probe（**製品へは入れない**枝だけのファイル）
//!
//! - 本文の読みの期限が切れて 408 を決める時に、実際に待った時間・粗い時計の遅れ・ソケットの未読のバイト数を `warn!` で出す
//! - 「データは期限の中に届いていたが、ワーカーが走れなかった」と「待ち始める前にワーカーが止まっていた」の再現の試験

use std::cell::Cell;
use std::time::{Duration, Instant};

thread_local! {
    static LAST_READ_FD: Cell<i64> = const { Cell::new(-1) };
    /// io_uring の直近の park: (enter の戻り値〈負は errno〉, 戻った時の CQ の完了の数, park の回数)
    static LAST_PARK: Cell<(i64, u32, u64)> = const { Cell::new((0, 0, 0)) };
}

#[cfg(veil_rt_uring)]
pub(crate) fn note_park(ret: i64, cqes: u32) {
    LAST_PARK.with(|c| {
        let parks = c.get().2 + 1;
        c.set((ret, cqes, parks));
    });
}

#[cfg(unix)]
fn fionread(fd: i64) -> i64 {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD は int を 1 つ書くだけ。fd が無効ならエラーを返す
    let rc = unsafe { libc::ioctl(fd as libc::c_int, libc::FIONREAD as _, &mut n) };
    if rc == 0 {
        i64::from(n)
    } else {
        -1
    }
}

/// 読みの Future の poll の入口で fd を控える（期限の切れた poll では、直前に poll した読みの fd）
#[inline]
pub(crate) fn note_read_fd(fd: i64) {
    LAST_READ_FD.with(|c| c.set(fd));
}

/// 1 回の読みの待ちの始まり
#[derive(Clone, Copy)]
pub(crate) struct WaitStart {
    now: Instant,
    coarse: Instant,
}

pub(crate) fn wait_start() -> WaitStart {
    WaitStart {
        now: Instant::now(),
        coarse: crate::runtime::time::coarse_now(),
    }
}

impl WaitStart {
    /// 期限が切れた（408 を決めた）時に呼ぶ
    #[cold]
    pub(crate) fn report(&self, site: &str, idle: Duration) {
        let fd = LAST_READ_FD.with(|c| c.get());
        #[cfg(unix)]
        let pending: i64 = fionread(fd);
        #[cfg(not(unix))]
        let pending: i64 = -1;
        // 相手（試験のクライアント）のポート。クライアントの側の `B972-CLIENT` の `port` と突き合わせる
        #[cfg(unix)]
        let peer_port: u16 = if fd >= 0 {
            use std::os::unix::io::FromRawFd as _;
            // SAFETY: この poll で読んでいた生きた接続の fd。`ManuallyDrop` なので閉じない
            let socket = std::mem::ManuallyDrop::new(unsafe {
                std::net::TcpStream::from_raw_fd(fd as libc::c_int)
            });
            socket.peer_addr().map_or(0, |a| a.port())
        } else {
            0
        };
        #[cfg(not(unix))]
        let peer_port: u16 = 0;
        let epoch_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        ftlog::warn!(
            "B972-PROBE site={} waited_us={} idle_ms={} coarse_lag_us={} fionread={} fd={} peer_port={} epoch_ms={}",
            site,
            self.now.elapsed().as_micros(),
            idle.as_millis(),
            self.now.saturating_duration_since(self.coarse).as_micros(),
            pending,
            fd,
            peer_port,
            epoch_ms
        );
        #[cfg(veil_rt_uring)]
        {
            let (parked, state) = (
                LAST_PARK.with(|c| c.get()),
                crate::runtime::executor::b972_ring_state(),
            );
            ftlog::warn!(
                "B972-URING site={} peer_port={} last_enter={} cqes_at_wake={} parks={} cq_ready={} taskrun={} cq_ready_after_run={} fionread_after_run={}",
                site,
                peer_port,
                parked.0,
                parked.1,
                parked.2,
                state.0,
                state.1,
                state.2,
                fionread(fd)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::io::Write;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use crate::runtime::io::AsyncReadRent;
    use crate::runtime::tcp::TcpStream;
    use crate::runtime::time::{sleep, timeout};

    /// 本文の期限（ルートの `client_body_timeout_secs = 1` と同じ）
    const IDLE: Duration = Duration::from_secs(1);

    /// つないだ veil の側のソケットと相手の端で `f` を走らせる
    fn with_pair<F: Future<Output = ()> + 'static>(
        f: impl FnOnce(TcpStream, std::net::TcpStream) -> F + 'static,
    ) {
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        crate::runtime::block_on(async move {
            let stream = TcpStream::connect(addr).await.unwrap();
            let (peer, _) = listener.accept().unwrap();
            f(stream, peer).await;
        });
    }

    /// 期限つきの読みを 1 回。結果（読めたバイト数か期限切れ）と待った時間
    async fn idle_read(stream: &mut TcpStream) -> (Option<usize>, Duration) {
        let started = Instant::now();
        let got = match timeout(IDLE, stream.read(Vec::with_capacity(16))).await {
            Ok((res, _buf)) => Some(res.expect("read")),
            Err(_) => None,
        };
        (got, started.elapsed())
    }

    /// 読みの待ちを置いた後に、相手が 1 バイトを書き、ワーカーが期限より長く走れない。`yields` が 0 でなければ、
    /// 走れるようになった後も ready の列を空にしない（park せずに期限と完了を取り込む経路）
    fn data_arrives_while_the_worker_is_blocked(yields: u32) {
        with_pair(move |mut stream, peer| async move {
            let peer = Rc::new(peer);
            let writer = peer.clone();
            crate::runtime::spawn(async move {
                sleep(Duration::from_millis(100)).await;
                (&*writer).write_all(b"x").unwrap();
                std::thread::sleep(Duration::from_millis(1500));
                for _ in 0..yields {
                    crate::runtime::yield_now().await;
                }
            });
            let (got, waited) = idle_read(&mut stream).await;
            eprintln!("B972 blocked (yields={yields}): got={got:?} waited={waited:?}");
            assert_eq!(
                got,
                Some(1),
                "408 with the data already received; waited {waited:?}"
            );
            drop(peer);
        });
    }

    #[test]
    fn b972_data_that_arrived_while_the_worker_was_blocked_beats_the_expired_timer() {
        data_arrives_while_the_worker_is_blocked(0);
    }

    #[test]
    fn b972_data_that_arrived_while_blocked_beats_the_timer_with_a_busy_queue() {
        data_arrives_while_the_worker_is_blocked(500);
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
            let (got, waited) = idle_read(&mut stream).await;
            eprintln!(
                "B972 stale clock: blocked={blocked:?} write_after={after:?} got={got:?} waited={waited:?}"
            );
            let peer = writer.join().unwrap();
            assert_eq!(
                got,
                Some(1),
                "the idle deadline fired {waited:?} after the wait started (idle {IDLE:?})"
            );
            drop(peer);
        });
    }

    /// 対照: 止まらなければ、500ms 後に届くデータは読める
    #[test]
    fn b972_control_data_after_500ms_is_read() {
        worker_blocked_before_the_wait(Duration::ZERO, Duration::from_millis(500));
    }

    #[test]
    fn b972_worker_blocked_1200ms_before_the_wait_does_not_shorten_the_idle_deadline() {
        worker_blocked_before_the_wait(Duration::from_millis(1200), Duration::from_millis(200));
    }

    #[test]
    fn b972_worker_blocked_700ms_before_the_wait_does_not_shorten_the_idle_deadline() {
        worker_blocked_before_the_wait(Duration::from_millis(700), Duration::from_millis(500));
    }
}
