//! B-1067: Wasm の重いコールバックが走っている間も、同じワーカーの Wasm を使わない要求が進む。
//!
//! ワーカーは 1 つ。終わらないコールバック（CPU の上限で切れる）を起こす要求を接続 A で出し、その応答が返るまでに、接続 B で
//! Wasm を使わないルートの要求が何往復できたかを数える。1 往復ごとに、読みと書きの完了の取り込みが要る。取り込みが実行器の
//! 決まった回数の poll ごと（io_uring は 1,024 回・reactor は 61 回）だけだと、コールバックが譲る約 1,000 回の間に、io_uring で
//! 0〜1 往復、reactor で 17 往復ほどしかできない。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 要求ヘッダの段で終わらないモジュール
const SPIN: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (loop $l (br $l))
    (i32.const 0)))"#;

/// コールバックが走っている間に要る往復の数（取り込まない形の最大の約 2 倍。取り込む形は 1〜3 回の譲りで 1 往復 = 数百）。
/// 直す前と後の見分けは Linux（JIT）の CI が受け持つ
#[cfg(target_os = "linux")]
const MIN_ROUND_TRIPS: u32 = 40;
/// ほかの OS では止まらない事だけを見る（BSD のゲストは、E2E の全部を並べて回すと 1 往復が 25 ms を超え得る）
#[cfg(not(target_os = "linux"))]
const MIN_ROUND_TRIPS: u32 = 3;

fn send(s: &mut TcpStream, path: &str) {
    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
}

/// 応答を 1 つ読み、ステータスを返す
fn receive(s: &mut TcpStream) -> u16 {
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let body: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse().unwrap());
            if buf.len() >= end + 4 + body {
                return head.split(' ').nth(1).unwrap().parse().unwrap();
            }
        }
        let n = s.read(&mut tmp).unwrap();
        assert!(n > 0, "closed before the response");
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn check(metering: &str) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let wat = dir.path().join("spin.wat");
    std::fs::write(&wat, SPIN).unwrap();
    // `threads = 1`: 平文の接続は全部同じワーカー
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        "\n[wasm]\nenabled = true\nmetering = \"{metering}\"\n\
         [wasm.defaults]\nmax_execution_time_ms = 1000\nyield_interval_us = 1000\n"
    ));
    let cases = [("fresh", false), ("reused", true)];
    for (name, reuse) in cases {
        config.push_str(&format!(
            "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\ninstance_reuse = {reuse}\n\
             failure_policy = \"fail_closed\"\n",
            tp(&wat)
        ));
    }
    for (path, modules) in [
        ("fresh", "modules = [\"fresh\"]\n"),
        ("reused", "modules = [\"reused\"]\n"),
        ("light", ""),
    ] {
        config.push_str(&format!(
            "\n[[route]]\n{modules}[route.conditions]\npath = \"/{path}\"\n\
             [route.action]\ntype = \"Respond\"\nbody = \"ok\"\n"
        ));
    }
    let veil = spawn_config(dir.path(), ports, &config);

    for (name, _) in cases {
        let open = || {
            let mut s = connect(ports.clear).unwrap();
            s.set_nodelay(true).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            // 受け入れまで済ませる
            send(&mut s, "/light");
            assert_eq!(receive(&mut s), 200, "{}", veil.log());
            s
        };
        // 機械の止まり（数秒も起きる）は、コールバックの実時間だけを過ぎさせる: 足りない回はやり直す。取り込まない形は、
        // どの回も足りない
        let mut served = Vec::new();
        for _ in 0..3 {
            let (mut heavy, mut light) = (open(), open());
            let done = Arc::new(AtomicBool::new(false));
            // A の要求が先に届くので、B の最初の要求より先にコールバックが始まる
            send(&mut heavy, &format!("/{name}"));
            let waiter = {
                let done = done.clone();
                std::thread::spawn(move || {
                    let status = receive(&mut heavy);
                    done.store(true, Ordering::SeqCst);
                    status
                })
            };
            let mut round_trips = 0u32;
            loop {
                send(&mut light, "/light");
                assert_eq!(receive(&mut light), 200, "{}", veil.log());
                if done.load(Ordering::SeqCst) {
                    break;
                }
                round_trips += 1;
            }
            let status = waiter.join().unwrap();
            println!(
                "B-1067: metering={metering} {name}: {round_trips} round trips, then {status}"
            );
            // コールバックは上限で切られている（譲る間にほかの接続が進んでも、上限は緩まない）
            assert_eq!(status, 503, "{}", veil.log());
            served.push(round_trips);
            if round_trips >= MIN_ROUND_TRIPS {
                break;
            }
        }
        assert!(
            served.last() >= Some(&MIN_ROUND_TRIPS),
            "metering={metering} {name}: only {served:?} requests without Wasm were served \
             while the callback ran"
        );
    }
}

#[test]
fn b1067_requests_without_wasm_are_served_while_a_callback_runs_clock() {
    check("clock");
}

/// `fuel` の 1 区間は命令数で決まるので、Wasm をインタープリタ（Pulley）で回す OS（製品の `uses_pulley` と同じ条件）では、
/// 実時間の上限までに入る区間が足りない。譲りの回数で縛る単体の試験は、全部の OS で回る
#[cfg(not(any(target_os = "openbsd", target_os = "netbsd", veil_wasm_nosignals)))]
#[test]
fn b1067_requests_without_wasm_are_served_while_a_callback_runs_fuel() {
    check("fuel");
}

/// 使い回さないモジュールの要求が、インスタンスの枠より多く同時に来ても、枠を持つゲストが譲り合っているだけなら 503 に
/// しない（HTTP/2。TLS と平文）。
///
/// 枠を待つ時間には約 1 秒の上限が在るので、仕事の合計が 1 秒より十分に短い Linux（JIT）だけで回す。上限に掛からない形は、
/// 単体の `b1067_requests_wait_for_the_slots_of_yielding_guests` が全部の OS で見る
#[cfg(target_os = "linux")]
#[test]
fn b1067_more_requests_than_slots_are_all_served() {
    /// 起動時のコールバックが 30 ms 走るモジュール（インスタンスを作るたびに走る）。最初の検査（長くても 10 ms 後）では
    /// 譲らないので、それより十分に長くして必ず何度も譲らせる（譲らないゲストは枠を持ったまま止まらず、枠が尽きない）。
    /// 長さは輪の回数でなく時計で決める（機械の速さに依らない）
    const BUSY_START: &str = r#"(module
  (import "env" "proxy_get_current_time_nanoseconds" (func $now (param i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (local $end i64)
    (drop (call $now (i32.const 16)))
    (local.set $end (i64.add (i64.load (i32.const 16)) (i64.const 30000000)))
    (loop $l
      (drop (call $now (i32.const 16)))
      (br_if $l (i64.lt_u (i64.load (i32.const 16)) (local.get $end))))
    (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0)))"#;
    // 枠 2 つに 16 本。2 つずつ重なって進むので仕事の合計は約 0.3 秒（待つ時間の上限の約 1 秒より十分に短い）。待たない形は
    // 3 本目から断り、順番を待たない形（約 127 ms）も後ろの要求を断る
    const CONNECTIONS: usize = 2;
    const STREAMS: usize = 8;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let wat = dir.path().join("busy.wat");
    std::fs::write(&wat, BUSY_START).unwrap();
    let mut config = listeners_toml(ports, &cert, &key);
    config.push_str(&format!(
        "\n[wasm]\nenabled = true\n[wasm.defaults.pooling]\ntotal_memories = 2\n\
         \n[[wasm.modules]]\nname = \"busy\"\npath = \"{}\"\nfailure_policy = \"fail_closed\"\n\
         \n[[route]]\nmodules = [\"busy\"]\n[route.conditions]\npath = \"/busy\"\n\
         [route.action]\ntype = \"Respond\"\nbody = \"ok\"\n",
        tp(&wat)
    ));
    let veil = spawn_config(dir.path(), ports, &config);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for tls in [true, false] {
        let port = if tls { ports.tls } else { ports.clear };
        // 機械が約 1 秒を超えて止まると、枠を待つ時間の上限で断り得る: 断りの出た回はやり直す。順番を待たない形は、どの回も断る
        let mut rejected_each = Vec::new();
        for _ in 0..3 {
            let statuses = runtime.block_on(async {
                let mut requests = tokio::task::JoinSet::new();
                for _ in 0..CONNECTIONS {
                    let client = h2_connect(tls, port).await.unwrap();
                    for _ in 0..STREAMS {
                        let client = client.clone();
                        requests.spawn(async move {
                            let mut client = client.ready().await.unwrap();
                            let request = h2_request(tls, port, "GET", "/busy", &[]);
                            let (response, _) = client.send_request(request, true).unwrap();
                            response.await.unwrap().status().as_u16()
                        });
                    }
                }
                requests.join_all().await
            });
            assert_eq!(statuses.len(), CONNECTIONS * STREAMS);
            rejected_each.push(statuses.iter().filter(|&&s| s != 200).count());
            if rejected_each.last() == Some(&0) {
                break;
            }
        }
        assert_eq!(
            rejected_each.last(),
            Some(&0),
            "tls={tls}: {rejected_each:?} {}",
            veil.log()
        );
    }
}
