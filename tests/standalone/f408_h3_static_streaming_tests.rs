//! F-408 の第 2 段: HTTP/3 の静的配信も、本体のキャッシュに入らない大きいファイルを塊で読んで送る（256 KiB までは、ワーカーの枠が
//! 空いていれば丸ごと読む。B-932）。
//!
//! 確かめる筋書きは第 1 段（`f408_h2_static_streaming_tests`）と同じで、道具もそこから使う。クライアントは quinn。
//! veil の `/proc` を読む試験だけは Linux に限る。

#[cfg(target_os = "linux")]
use super::b893_static_large_file_tests::rss;
use super::f408_h2_static_streaming_tests::*;
use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use bytes::{Buf, Bytes};
use h3::error::StreamError;
use std::cell::Cell;
use std::future::Future;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

type H3Send = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type H3Stream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

/// QUIC の駆動は別のスレッドで動き続ける（試験が `/proc` を待って止まっている間も ACK を返す）
fn run<T>(f: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(150), f)
                .await
                .expect("timed out")
        })
}

/// ストリーム・接続の受信の窓を決めた接続
async fn open(
    ports: Ports,
    stream_window: usize,
    conn_window: usize,
) -> (quinn::Endpoint, quinn::Connection, H3Send) {
    let mut t = quinn::TransportConfig::default();
    t.stream_receive_window((stream_window as u32).into());
    t.receive_window((conn_window as u32).into());
    t.keep_alive_interval(Some(Duration::from_secs(5)));
    h3_connect_raw(ports.tls, t).await.unwrap()
}

async fn ask(send: &mut H3Send, ports: Ports, path: &str) -> H3Stream {
    let req = h3_request(ports.tls, "GET", path, &[]);
    let mut stream = send.send_request(req).await.unwrap();
    stream.finish().await.unwrap();
    stream
}

/// 届いている本文を 1 つ受ける。データが届き続けても、同じタスクのほかの待ち（並ぶストリーム・期限）を止めない
async fn chunk(stream: &mut H3Stream) -> Result<Option<Bytes>, StreamError> {
    tokio::task::yield_now().await;
    Ok(stream
        .recv_data()
        .await?
        .map(|mut b| b.copy_to_bytes(b.remaining())))
}

/// ステータスを確かめて本文を終わりまで受ける
async fn finish(stream: &mut H3Stream) -> Vec<u8> {
    assert_eq!(stream.recv_response().await.unwrap().status(), 200);
    let mut body = Vec::new();
    while let Some(b) = chunk(stream).await.unwrap() {
        body.extend_from_slice(&b);
    }
    body
}

#[test]
fn f408_h3_whole_files_of_every_size_match() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let sizes = [
        0,
        1,
        64 * KIB,
        64 * KIB + 1,
        CACHE_LIMIT,
        CACHE_LIMIT + 1,
        256 * KIB,
        256 * KIB + 1,
        5 * MIB,
        16 * MIB,
    ];
    let files: Vec<(String, Vec<u8>)> = sizes
        .iter()
        .map(|&n| (format!("f{n}.bin"), noise(n, n as u64 + 1)))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let (veil, ports) = spawn(dir.path(), &refs);
    run(async {
        let (_endpoint, _conn, mut send) = open(ports, 2 * MIB, 16 * MIB).await;
        for (name, data) in &files {
            // 2 回目は（キャッシュのルートでは）キャッシュの当たり・同じ版の fd の使い回し
            for path in ["plain", "cached", "cached"] {
                let body =
                    finish(&mut ask(&mut send, ports, &format!("/{path}/{name}")).await).await;
                assert_eq!(body.len(), data.len(), "{path}/{name}\n{}", veil.log());
                assert!(body == *data, "{path}/{name}: content differs");
            }
        }
    });
}

#[test]
fn f408_h3_ranges_conditions_and_head_match() {
    check_ranges_conditions_and_head(&[Proto::H3]);
}

#[test]
fn f408_h3_midsize_files_and_ranges_match() {
    check_midsize_files_and_ranges(&[Proto::H3]);
}

#[test]
fn f408_h3_precompressed_sibling_is_streamed() {
    check_precompressed_siblings(&[Proto::H3]);
}

#[cfg(feature = "compression")]
#[test]
fn f408_h3_on_the_fly_compression_is_kept() {
    check_on_the_fly_compression(&[Proto::H3]);
}

/// 送っている途中でファイルが縮んだらリセット（H3_INTERNAL_ERROR。切り詰めた本文を完結した応答に見せない）。接続は使える
#[test]
fn f408_h3_truncated_file_resets_the_stream() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let data = noise(8 * MIB, 31);
    let (veil, ports) = spawn(dir.path(), &[("cut.bin", &data), ("ok.bin", b"ok")]);
    run(async {
        let (_endpoint, _conn, mut send) = open(ports, MIB, 64 * MIB).await;
        let mut stream = ask(&mut send, ports, "/plain/cut.bin").await;
        assert_eq!(stream.recv_response().await.unwrap().status(), 200);
        // ストリームの窓（1 MiB）の分だけ送って止まる
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("www/cut.bin"))
            .unwrap()
            .set_len(512 * KIB as u64)
            .unwrap();
        let mut got = Vec::new();
        let error = loop {
            match chunk(&mut stream).await {
                Ok(Some(b)) => got.extend_from_slice(&b),
                Ok(None) => panic!("{} bytes looked complete\n{}", got.len(), veil.log()),
                Err(e) => break e,
            }
        };
        assert!(
            matches!(error, StreamError::RemoteTerminate { code, .. }
                if code == h3::error::Code::H3_INTERNAL_ERROR),
            "{error:?}\n{}",
            veil.log()
        );
        // 届いた分は正しい中身
        assert!(got.len() < 2 * MIB && got == data[..got.len()]);
        let ok = finish(&mut ask(&mut send, ports, "/plain/ok.bin").await).await;
        assert_eq!(ok, b"ok");
    });
}

/// `held.bin` を `streams` 本求める（どれも読まない）
#[cfg(target_os = "linux")]
async fn hold(send: &mut H3Send, ports: Ports, streams: usize) -> Vec<H3Stream> {
    let mut held = Vec::new();
    for _ in 0..streams {
        held.push(ask(send, ports, "/plain/held.bin").await);
    }
    held
}

/// 読まないクライアント: 切断すればすぐ、つないだままでも送れない状態の期限（30 秒）で、ストリームと fd が片付く
#[cfg(target_os = "linux")]
#[test]
fn f408_h3_non_reading_client_releases_streams_and_fds() {
    const STREAMS: usize = 16;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(dir.path(), &[("held.bin", &noise(2 * MIB, 41))]);
    run(async {
        let (_endpoint, conn, mut send) = open(ports, MIB, 64 * KIB).await;
        let _held = hold(&mut send, ports, STREAMS).await;
        wait_fds(&veil, STREAMS, Duration::from_secs(20));
        conn.close(0u32.into(), b"");
        wait_fds(&veil, 0, Duration::from_secs(20));

        let (_endpoint, _conn, mut send) = open(ports, MIB, 64 * KIB).await;
        let _held = hold(&mut send, ports, STREAMS).await;
        wait_fds(&veil, STREAMS, Duration::from_secs(20));
        wait_fds(&veil, 0, Duration::from_secs(60));
    });
}

/// 送れるのを待っているストリームをクライアントが打ち切る（STOP_SENDING）と、すぐ片付く（接続はそのまま使える）
#[cfg(target_os = "linux")]
#[test]
fn f408_h3_reset_of_waiting_streams_releases_fds() {
    const STREAMS: usize = 16;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(
        dir.path(),
        &[("held.bin", &noise(2 * MIB, 71)), ("ok.bin", b"ok")],
    );
    run(async {
        let (_endpoint, _conn, mut send) = open(ports, MIB, 64 * KIB).await;
        let held = hold(&mut send, ports, STREAMS).await;
        wait_fds(&veil, STREAMS, Duration::from_secs(20));
        // 受信側を落とすと quinn が STOP_SENDING を送る。送れない状態の期限（30 秒）を待たずに片付く
        drop(held);
        wait_fds(&veil, 0, Duration::from_secs(10));
        let ok = finish(&mut ask(&mut send, ports, "/plain/ok.bin").await).await;
        assert_eq!(ok, b"ok");
    });
}

/// 1 接続で `streams` 本が `held.bin` を求め、少しずつ読む間の RSS の増え（最大）
#[cfg(target_os = "linux")]
fn growth_with_held_streams(streams: usize) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(dir.path(), &[("held.bin", &noise(2 * MIB, 61))]);
    run(async {
        // 起動の後の最初の接続の分を先に払う
        let (_endpoint, _conn, mut send) = open(ports, MIB, 64 * KIB).await;
        finish(&mut ask(&mut send, ports, "/plain/held.bin").await).await;
        let before = rss(veil.pid()).0;
        let (_endpoint, _conn, mut send) = open(ports, MIB, 64 * KIB).await;
        let mut held = hold(&mut send, ports, streams).await;
        wait_fds(&veil, streams, Duration::from_secs(20));
        let since = Instant::now();
        let (mut peak, mut got) = (0, 0usize);
        // 先頭の 1 本だけを少しずつ読む（ほかは窓の中で待つ）
        let first = &mut held[0];
        assert_eq!(first.recv_response().await.unwrap().status(), 200);
        while since.elapsed() < Duration::from_secs(6) {
            let read = tokio::time::timeout(Duration::from_millis(50), chunk(first)).await;
            if let Ok(b) = read {
                got += b.unwrap().expect("the file ended early").len();
            }
            peak = peak.max(rss(veil.pid()).0);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(got > 0, "nothing moved\n{}", veil.log());
        assert_eq!(open_fds(&veil, "held.bin"), streams);
        peak.saturating_sub(before)
    })
}

/// 1 接続が持つメモリは、止まっている静的配信の数に比例しない（ストリームの上限は既定の 100）
#[cfg(target_os = "linux")]
#[test]
fn f408_h3_held_streams_do_not_hold_file_contents() {
    let _serial = serial();
    let few = growth_with_held_streams(24);
    let many = growth_with_held_streams(96);
    note(format!(
        "F-408 h3 held streams: VmRSS growth 24 streams {few}, 96 streams {many} bytes"
    ));
    assert!(
        few < 16 * MIB as u64 && many < 16 * MIB as u64,
        "24 streams: {few}, 96 streams: {many}"
    );
    assert!(
        many < few + 6 * MIB as u64,
        "24 streams: {few}, 96 streams: {many}"
    );
}

/// 大きいファイルを送っている間も、同じ接続の小さい応答と、別の大きいファイルが進む
#[test]
fn f408_h3_other_responses_progress_during_a_large_download() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let big = noise(32 * MIB, 51);
    let (veil, ports) = spawn(dir.path(), &[("big.bin", &big), ("small.bin", b"small")]);
    run(async {
        let (_endpoint, _conn, mut send) = open(ports, 4 * MIB, 64 * MIB).await;
        // 1 本を受けながら、小さい応答を続けて求める
        let got = Cell::new(0usize);
        let mut stream = ask(&mut send, ports, "/plain/big.bin").await;
        let download = async {
            assert_eq!(stream.recv_response().await.unwrap().status(), 200);
            while let Some(b) = chunk(&mut stream).await.unwrap() {
                assert!(b[..] == big[got.get()..got.get() + b.len()]);
                got.set(got.get() + b.len());
            }
        };
        let (mut small, mut lag) = (0, 0);
        let others = async {
            while got.get() < big.len() {
                let asked_at = got.get();
                let body = finish(&mut ask(&mut send, ports, "/plain/small.bin").await).await;
                assert_eq!(body, b"small");
                small += 1;
                lag = lag.max(got.get() - asked_at);
            }
        };
        tokio::select! {
            () = download => {}
            () = others => {}
        }
        assert_eq!(got.get(), big.len(), "{}", veil.log());
        note(format!(
            "F-408 h3 small responses during a 32 MiB download: {small} finished, at most {lag} bytes behind"
        ));
        assert!(small > 0, "no small response finished before the large one");
        assert!(lag <= LAG_LIMIT, "a small response was {lag} bytes behind");

        // 同時の 2 本は交互に進む
        let got = [Cell::new(0usize), Cell::new(0usize)];
        let mut a = ask(&mut send, ports, "/plain/big.bin").await;
        let mut b = ask(&mut send, ports, "/plain/big.bin").await;
        tokio::select! {
            () = receive_all(&mut a, &got[0]) => {}
            () = receive_all(&mut b, &got[1]) => {}
        }
        assert!(
            got.iter().all(|n| n.get() > big.len() / 2),
            "{got:?}\n{}",
            veil.log()
        );
    });
}

/// 途中でパケットが落ちても、同じ接続の小さい応答は、大きいファイルの終わりを待たない
#[test]
fn f408_h3_small_responses_progress_after_a_packet_loss() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let big = noise(32 * MIB, 51);
    let (veil, ports) = spawn(dir.path(), &[("big.bin", &big), ("small.bin", b"small")]);
    for _ in 0..3 {
        run(async {
            small_responses_next_to(&veil, ports, "/plain/big.bin", big.len()).await;
        });
    }
}

/// 長さ `len` の応答 `big` を受けながら、小さい応答を求め続ける。途中でパケットが 3 個落ち、その後に求めた小さい応答も、大きい
/// 応答の終わりを待たない
async fn small_responses_next_to(veil: &VeilProcess, ports: Ports, big: &str, len: usize) {
    let mut path = ports;
    let lost;
    (path.tls, lost) = delayed_path(ports.tls, Duration::from_millis(2), 3000).await;
    let (_endpoint, _conn, mut send) = open(path, 4 * MIB, 64 * MIB).await;
    let got = Cell::new(0usize);
    let mut stream = ask(&mut send, ports, big).await;
    // 落ちる前・落ちた後に求めて、大きい応答より先に終わった数
    let (mut small, mut lag) = ([0, 0], 0);
    let others = async {
        while got.get() < len {
            let asked_at = got.get();
            let after = usize::from(lost.load(Ordering::Relaxed) == LOST);
            let body = finish(&mut ask(&mut send, ports, "/plain/small.bin").await).await;
            assert_eq!(body, b"small");
            small[after] += 1;
            lag = lag.max(got.get() - asked_at);
        }
    };
    tokio::select! {
        () = receive_all(&mut stream, &got) => {}
        () = others => {}
    }
    assert_eq!(got.get(), len, "{big}\n{}", veil.log());
    let dropped = lost.load(Ordering::Relaxed);
    note(format!(
        "h3 small responses next to {big}: {small:?} finished before/after {dropped} lost packets, \
         at most {lag} bytes behind"
    ));
    assert_eq!(dropped, LOST, "{big}: the path did not lose the packets");
    assert!(
        small[1] > 0 && lag <= LAG_LIMIT,
        "{big}: {small:?} finished, {lag} bytes behind"
    );
}

/// 本文を終わりまで受け、受けた量を `got` へ足す
async fn receive_all(stream: &mut H3Stream, got: &Cell<usize>) {
    assert_eq!(stream.recv_response().await.unwrap().status(), 200);
    while let Some(b) = chunk(stream).await.unwrap() {
        got.set(got.get() + b.len());
    }
}

/// 小さい窓のクライアント（ストリームの窓・接続の窓）: 正しい中身が届き、窓が閉じている間 veil は回り続けない
#[test]
fn f408_h3_small_windows_deliver_the_right_bytes() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let data = noise(300 * KIB, 81);
    let (veil, ports) = spawn(dir.path(), &[("t.bin", &data)]);
    for (stream_window, conn_window) in [(1000, MIB), (MIB, 1000), (5000, 7000)] {
        run(async {
            let (_endpoint, _conn, mut send) = open(ports, stream_window, conn_window).await;
            let mut stream = ask(&mut send, ports, "/plain/t.bin").await;
            assert_eq!(stream.recv_response().await.unwrap().status(), 200);
            // CPU 時間は `/proc` から読む
            #[cfg(target_os = "linux")]
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let before = cpu_ticks(veil.pid());
                tokio::time::sleep(Duration::from_secs(2)).await;
                let used = cpu_ticks(veil.pid()) - before;
                // 1 刻みは 10 ms: 2 秒のうち 0.5 秒まで
                assert!(
                    used < 50,
                    "veil used {used} ticks while the window was closed"
                );
            }
            let mut got = Vec::new();
            while let Some(b) = chunk(&mut stream).await.unwrap() {
                got.extend_from_slice(&b);
            }
            let ctx = format!("windows {stream_window}/{conn_window}\n{}", veil.log());
            assert_eq!(got.len(), data.len(), "{ctx}");
            assert!(got == data, "{ctx}");
        });
    }
}

/// 接続の窓（64 KiB）が律速の時、同じ接続で途切れない中継と大きい静的配信がどちらも進む
#[test]
fn f408_h3_static_file_progresses_next_to_an_endless_relay() {
    check_file_next_to_an_endless_relay(None);
}

/// 往復に 20 ms かかる回線でも同じ。veil が枠を使い切ってから次の ACK が届くまでの間に、何も送れない駆動が必ず挟まる
#[test]
fn f408_h3_static_file_progresses_next_to_an_endless_relay_on_a_long_path() {
    check_file_next_to_an_endless_relay(Some(Duration::from_millis(10)));
}

/// [`delayed_path`] が捨てるパケットの数
const LOST: usize = 3;

/// `port` への UDP を、どちらの向きも `delay` だけ遅らせて順に渡す中継のポート（クライアントは 1 つ。実行器と一緒に終わる）。
/// veil からの `lose` 番目からの [`LOST`] 個は捨てる（0 なら捨てない）。2 つ目の値は、捨てた数
async fn delayed_path(port: u16, delay: Duration, lose: usize) -> (u16, Arc<AtomicUsize>) {
    use tokio::net::UdpSocket;
    let near = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let far = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    far.connect(("127.0.0.1", port)).await.unwrap();
    let near_port = near.local_addr().unwrap().port();
    let client = Arc::new(std::sync::OnceLock::new());
    let lost = Arc::new(AtomicUsize::new(0));
    for to_veil in [true, false] {
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
        let (near_rx, far_rx, seen) = (near.clone(), far.clone(), client.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                // 相手が閉じた後の ICMP の誤りは読み飛ばす
                let n = if to_veil {
                    let Ok((n, from)) = near_rx.recv_from(&mut buf).await else {
                        continue;
                    };
                    let _ = seen.set(from);
                    n
                } else {
                    let Ok(n) = far_rx.recv(&mut buf).await else {
                        continue;
                    };
                    n
                };
                let due = tokio::time::Instant::now() + delay;
                if tx.send((due, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
        });
        let (near, far, client) = (near.clone(), far.clone(), client.clone());
        let lost = lost.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while let Some((due, data)) = rx.recv().await {
                n += 1;
                if !to_veil && lose > 0 && (lose..lose + LOST).contains(&n) {
                    lost.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                tokio::time::sleep_until(due).await;
                let _ = if to_veil {
                    far.send(&data).await
                } else {
                    near.send_to(&data, *client.get().unwrap()).await
                };
            }
        });
    }
    (near_port, lost)
}

fn check_file_next_to_an_endless_relay(delay: Option<Duration>) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let file = noise(2 * MIB, 91);
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    put(&www, "f.bin", &file);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/relay"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
[[route]]
[route.conditions]
path = "/plain/*"
[route.action]
type = "File"
path = "{www}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        up = endless_upstream(),
        www = tp(&www),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // 交互に進む: どちらも相手を待たせきらない
    let max = file.len() * if cfg!(target_os = "linux") { 8 } else { 64 };
    let during = run(async {
        let mut path = ports;
        if let Some(delay) = delay {
            path.tls = delayed_path(ports.tls, delay, 0).await.0;
        }
        let (_endpoint, _conn, mut send) = open(path, 64 * KIB, 64 * KIB).await;
        let relayed = Cell::new(0usize);
        let asked_at = Cell::new(None);
        let mut relay = ask(&mut send, ports, "/relay").await;
        let download = async {
            while relayed.get() < MIB {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            asked_at.set(Some(relayed.get()));
            let body = finish(&mut ask(&mut send, ports, "/plain/f.bin").await).await;
            assert!(body == file, "content differs\n{}", veil.log());
            relayed.get() - asked_at.get().unwrap()
        };
        // ファイルが止まった時は、期限でなく中継の進んだ量で終える
        let starved = async {
            while asked_at.get().is_none_or(|at| relayed.get() - at < max) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            () = receive_all(&mut relay, &relayed) => panic!("the relay ended\n{}", veil.log()),
            during = download => during,
            () = starved => panic!("the file did not finish while the relay moved {max} bytes"),
        }
    });
    note(format!(
        "F-408 h3 relay next to a 2 MiB file (one-way delay {delay:?}): relay moved {during} bytes"
    ));
    assert!(
        (file.len() / 8..max).contains(&during),
        "the relay moved {during} bytes (upper bound {max})"
    );
}

/// B-1239: 落ちた時に、受け側と偽の上流のどちらが止まっていたかを分ける記録。1 MiB ごとに、そこまで進んだ時刻
/// （基準からのミリ秒。0 = 届いていない）を固定の大きさの配列に持つ。通る時は何も出さない
#[derive(Default)]
struct Series {
    at_ms: [AtomicU32; LONG / MIB],
    /// 1 回の書き込みで待った最長のミリ秒（上流だけ）
    longest_write_ms: AtomicU32,
}

impl Series {
    fn reach(&self, bytes: usize, epoch: Instant) {
        let now = (epoch.elapsed().as_millis() as u32).max(1);
        for slot in self.at_ms[..bytes / MIB].iter().rev() {
            let first = slot.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
            if first.is_err() {
                break;
            }
        }
    }

    /// `n` 個目が、`n` MiB まで進んだ時刻。`-` は届いていない
    fn times(&self) -> String {
        let at: Vec<String> = self
            .at_ms
            .iter()
            .map(|a| match a.load(Ordering::Relaxed) {
                0 => "-".to_string(),
                ms => ms.to_string(),
            })
            .collect();
        at.join(" ")
    }
}

/// 偽の上流が、接続ごとに書いた量の時系列
struct UpstreamTrace {
    epoch: Instant,
    conns: Mutex<Vec<(&'static str, Arc<Series>)>>,
}

impl UpstreamTrace {
    fn open(&self, path: &'static str) -> Arc<Series> {
        let series = Arc::new(Series::default());
        let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        conns.push((path, series.clone()));
        series
    }

    fn count(&self) -> usize {
        self.conns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// `from` 番目からの接続と、下流の 2 本の時系列
    fn report(&self, from: usize, pair: [&str; 2], received: &[Series; 2]) -> String {
        let mut out = format!(
            "now {} ms; the n-th value is when n MiB was reached (ms)\n",
            self.epoch.elapsed().as_millis()
        );
        for (path, series) in pair.iter().zip(received) {
            out += &format!("received {path}: {}\n", series.times());
        }
        let conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        for (path, series) in conns.iter().skip(from) {
            out += &format!(
                "upstream wrote {path} (longest write {} ms): {}\n",
                series.longest_write_ms.load(Ordering::Relaxed),
                series.times()
            );
        }
        out
    }
}

/// [`receive_all`] と同じで、進みを `series` にも残す
async fn receive_traced(stream: &mut H3Stream, got: &Cell<usize>, series: &Series, epoch: Instant) {
    assert_eq!(stream.recv_response().await.unwrap().status(), 200);
    while let Some(b) = chunk(stream).await.unwrap() {
        got.set(got.get() + b.len());
        series.reach(got.get().min(LONG), epoch);
    }
}

/// `/sized`（`Content-Length` 付き）・それ以外（chunked）で、[`LONG`] バイトを返す上流
fn long_upstream(trace: Arc<UpstreamTrace>) -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            let trace = trace.clone();
            std::thread::spawn(move || {
                let mut req = [0u8; 4096];
                let n = s.read(&mut req).unwrap_or(0);
                let sized = req[..n].starts_with(b"GET /sized");
                let (framing, mut piece) = if sized {
                    (format!("Content-Length: {LONG}"), Vec::new())
                } else {
                    (
                        "Transfer-Encoding: chunked".to_string(),
                        b"10000\r\n".to_vec(),
                    )
                };
                let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{framing}\r\n\r\n");
                let _ = s.write_all(head.as_bytes());
                let series = trace.open(if sized { "/sized" } else { "/chunked" });
                piece.resize(piece.len() + 64 * KIB, b'x');
                if !sized {
                    piece.extend_from_slice(b"\r\n");
                }
                for i in 0..LONG / (64 * KIB) {
                    let asked = Instant::now();
                    if s.write_all(&piece).is_err() {
                        return;
                    }
                    let waited = asked.elapsed().as_millis() as u32;
                    series.longest_write_ms.fetch_max(waited, Ordering::Relaxed);
                    series.reach((i + 1) * 64 * KIB, trace.epoch);
                }
                if !sized {
                    let _ = s.write_all(b"0\r\n\r\n");
                }
            });
        }
    });
    port
}

const LONG: usize = 32 * MIB;

/// 中継の `/sized`・`/chunked` と、静的配信の `/plain/`（`big.bin`・`small.bin`）
fn spawn_long(dir: &std::path::Path) -> (VeilProcess, Ports, Arc<UpstreamTrace>) {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    put(&www, "big.bin", &noise(LONG, 51));
    put(&www, "small.bin", b"small");
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let trace = Arc::new(UpstreamTrace {
        epoch: Instant::now(),
        conns: Mutex::new(Vec::new()),
    });
    let up = long_upstream(trace.clone());
    for path in ["/sized", "/chunked"] {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Proxy\"\n\
             url = \"http://127.0.0.1:{up}{path}\"\n"
        ));
    }
    config.push_str(&format!(
        "[[route]]\n[route.conditions]\npath = \"/plain/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
        tp(&www)
    ));
    (spawn_config(dir, ports, &config), ports, trace)
}

/// 途中でパケットが落ちても、同じ接続の小さい応答は、長い中継の終わりを待たない（長さの分かる中継・分からない中継）
#[test]
fn b938_h3_small_responses_pass_a_long_relay_after_a_packet_loss() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports, _) = spawn_long(dir.path());
    for big in ["/sized", "/chunked"] {
        run(small_responses_next_to(&veil, ports, big, LONG));
    }
}

/// 同時の長い応答 2 本は、中継・静的配信のどの組でも、求めた順に依らず両方が進む
#[test]
fn b938_h3_long_responses_progress_together() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports, trace) = spawn_long(dir.path());
    for pair in [
        ["/sized", "/sized"],
        ["/chunked", "/sized"],
        ["/sized", "/plain/big.bin"],
        ["/plain/big.bin", "/chunked"],
    ] {
        run(async {
            let mut path = ports;
            path.tls = delayed_path(ports.tls, Duration::from_millis(2), 3000)
                .await
                .0;
            let (_endpoint, _conn, mut send) = open(path, 4 * MIB, 64 * MIB).await;
            let got = [Cell::new(0usize), Cell::new(0usize)];
            let received = [Series::default(), Series::default()];
            let conns = trace.count();
            let mut a = ask(&mut send, ports, pair[0]).await;
            let mut b = ask(&mut send, ports, pair[1]).await;
            tokio::select! {
                () = receive_traced(&mut a, &got[0], &received[0], trace.epoch) => {}
                () = receive_traced(&mut b, &got[1], &received[1], trace.epoch) => {}
            }
            note(format!("B-938 h3 {pair:?} together: {got:?} bytes"));
            assert!(
                got.iter().all(|n| n.get() > LONG / 4),
                "{pair:?}: {got:?}\n{}{}",
                trace.report(conns, pair, &received),
                veil.log()
            );
        });
    }
}
