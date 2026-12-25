//! B-774: L4 の TLS 終端の中継で、片側だけが続けて送るときに 2 回目以降が待たされないこと。
//!
//! 上流と下流のどちらか一方だけが間を置いて 5 回送り、毎回、送ってから [`MAX_LATENCY`] の中に相手へ届くことを
//! 確かめる。`idle_timeout` は既定（600 秒）のままで、待たされる中継は読み取りの期限（[`READ_DEADLINE`]）で失敗する。
//! 同じ上流を TLS 無しの L4（splice の経路）へつないだ試験は、治具の側の対照。
//!
//! ほかに、片方向の書き込みが止まっている間ももう片方向が流れること・半クローズ・TLS の中に残った平文・`idle_timeout` を、
//! ユーザー空間の TLS・kTLS（カーネルが対応するとき）・Proxy-Wasm のネットワークフィルタのある接続で確かめる。

#![cfg(feature = "l4-proxy")]

use super::standalone::parity::tls_client_config;
use super::standalone::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const MESSAGES: usize = 5;
const GAP: Duration = Duration::from_millis(200);
/// 1 件が届くまでの上限（送りの間隔の 25 倍。負荷の高いランナーでも超えない余裕）
const MAX_LATENCY: Duration = Duration::from_secs(5);
/// 読み取りの期限（これを超えたら届かないとみなす）
const READ_DEADLINE: Duration = Duration::from_secs(10);
/// 1 件の長さ: `番号2桁:送った時刻(ms)12桁\n`
const RECORD: usize = 16;

fn record(base: Instant, i: usize) -> String {
    format!("{i:02}:{:012}\n", base.elapsed().as_millis())
}

/// 1 件を読み、送ってから届くまでの時間を返す
fn read_record(r: &mut impl Read, base: Instant, i: usize) -> Result<Duration, String> {
    let mut buf = [0u8; RECORD];
    let started = Instant::now();
    r.read_exact(&mut buf).map_err(|e| {
        format!(
            "message {i}: not received after {:?}: {e}",
            started.elapsed()
        )
    })?;
    let now = base.elapsed();
    let text = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
    let (n, sent) = text.trim_end().split_once(':').ok_or("bad record")?;
    if n.parse::<usize>() != Ok(i) {
        return Err(format!("message {i}: got {text:?}"));
    }
    let sent = Duration::from_millis(sent.parse().map_err(|_| "bad time")?);
    Ok(now.saturating_sub(sent))
}

#[derive(Clone, Copy)]
enum Upstream {
    /// 接続を受けたら、間を置いて送る（相手のデータを待たない）
    Stream,
    /// 1 件を受け取ってから、間を置いて送る
    StreamAfterRequest,
    /// 送らず、受け取った件ごとの遅れを知らせる
    Sink,
}

fn spawn_upstream(
    kind: Upstream,
    base: Instant,
) -> (u16, mpsc::Receiver<Result<Duration, String>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for mut c in incoming.flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; RECORD];
                if matches!(kind, Upstream::Sink) {
                    c.set_read_timeout(Some(READ_DEADLINE)).unwrap();
                    // 起動の待ちの接続（何も送らずに閉じる）は数えない
                    if !matches!(c.peek(&mut buf), Ok(n) if n > 0) {
                        return;
                    }
                    for i in 0..MESSAGES {
                        let got = read_record(&mut c, base, i);
                        let failed = got.is_err();
                        if tx.send(got).is_err() || failed {
                            break;
                        }
                    }
                } else {
                    if matches!(kind, Upstream::StreamAfterRequest)
                        && c.read_exact(&mut buf).is_err()
                    {
                        return;
                    }
                    for i in 0..MESSAGES {
                        std::thread::sleep(GAP);
                        if c.write_all(record(base, i).as_bytes()).is_err() {
                            return;
                        }
                    }
                }
                // veil が閉じるまで開けておく（上流の EOF で中継が終わらないように）
                c.set_read_timeout(None).unwrap();
                while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
            });
        }
    });
    (port, rx)
}

struct Relay {
    veil: VeilProcess,
    l4: u16,
    _dir: tempfile::TempDir,
}

/// 中継の作り
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// ユーザー空間の TLS
    Rustls,
    /// カーネルの TLS
    #[cfg(unix)]
    Ktls,
    /// ユーザー空間の TLS + Proxy-Wasm のネットワークフィルタ（[`FILTER`]）
    #[cfg(feature = "wasm")]
    Filter,
}

fn spawn_relay(tls_mode: &str, upstream: u16) -> Relay {
    spawn_relay_with(tls_mode, upstream, Kind::Rustls, "")
}

/// `l4_extra` は `[[l4]]` に足すキー
fn spawn_relay_with(tls_mode: &str, upstream: u16, kind: Kind, l4_extra: &str) -> Relay {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (https, l4) = (free_port(), free_port());
    #[cfg(unix)]
    let ktls = kind == Kind::Ktls;
    #[cfg(not(unix))]
    let ktls = false;
    let (mut wasm, mut l4_extra) = (String::new(), l4_extra.to_owned());
    #[cfg(feature = "wasm")]
    if kind == Kind::Filter {
        let wat = dir.path().join("filter.wat");
        std::fs::write(&wat, FILTER).unwrap();
        l4_extra.push_str("\nwasm_modules = [\"filter\"]");
        wasm = format!(
            r#"
[wasm]
enabled = true
[[wasm.modules]]
name = "filter"
path = "{}"
[wasm.modules.capabilities]
allow_downstream_data_read = true
allow_downstream_data_write = true
allow_upstream_data_read = true
allow_upstream_data_write = true
"#,
            tp(&wat)
        );
    }
    // feature が無いビルドで使わない変数にしない
    let _ = (&mut wasm, &mut l4_extra, kind);
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{https}"
threads = 1
[logging]
level = "debug"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = {ktls}
ktls_fallback_enabled = {fallback}
{wasm}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"

[[l4]]
name = "relay"
listen = "127.0.0.1:{l4}"
tls = "{tls_mode}"
{l4_extra}
  [[l4.upstreams]]
  addr = "127.0.0.1:{upstream}"
"#,
        // kTLS の筋書きが、黙ってユーザー空間の TLS で走らないように
        fallback = !ktls,
        cert = tp(&cert),
        key = tp(&key),
    );
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let veil = VeilProcess::spawn(&path, &[], &[]);
    assert!(
        wait_for_port(https, Duration::from_secs(30)) && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    Relay {
        veil,
        l4,
        _dir: dir,
    }
}

fn tcp_client(port: u16) -> TcpStream {
    let c = connect_local(port, Duration::from_secs(5)).unwrap();
    c.set_read_timeout(Some(READ_DEADLINE)).unwrap();
    c
}

/// ハンドシェイクまで済ませた TLS のクライアント
fn tls_client(port: u16) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut config = tls_client_config(b"http/1.1");
    config.alpn_protocols.clear();
    let mut conn = rustls::ClientConnection::new(
        Arc::new(config),
        rustls::pki_types::ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut sock = tcp_client(port);
    while conn.is_handshaking() {
        conn.complete_io(&mut sock).unwrap();
    }
    rustls::StreamOwned::new(conn, sock)
}

fn check(scenario: &str, results: Vec<Result<Duration, String>>, log: &str) {
    eprintln!("b774 {scenario}: {results:?}");
    let ok = results.len() == MESSAGES
        && results
            .iter()
            .all(|r| matches!(r, Ok(d) if *d <= MAX_LATENCY));
    assert!(ok, "b774 {scenario}: {results:?}\n{log}");
}

/// クライアントの側で読む（最初の失敗で打ち切る）
fn read_all(c: &mut impl Read, base: Instant) -> Vec<Result<Duration, String>> {
    let mut out = Vec::new();
    for i in 0..MESSAGES {
        let got = read_record(c, base, i);
        let failed = got.is_err();
        out.push(got);
        if failed {
            break;
        }
    }
    out
}

/// 対照: TLS 無しの L4 では、上流だけが送っても届く
#[test]
fn b774_control_plain_l4_upstream_only() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::Stream, base);
    let relay = spawn_relay("none", up);
    let mut c = tcp_client(relay.l4);
    let got = read_all(&mut c, base);
    check("plain upstream only", got, &relay.veil.log());
}

/// A: クライアントは握手の後に黙り、上流だけが送る
#[test]
fn b774_tls_upstream_only_after_handshake() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::Stream, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    let got = read_all(&mut c, base);
    check("A (upstream only)", got, &relay.veil.log());
}

/// A': クライアントが 1 回送った後に黙り、上流が続けて送る
#[test]
fn b774_tls_upstream_stream_after_one_request() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::StreamAfterRequest, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    c.write_all(record(base, 0).as_bytes()).unwrap();
    let got = read_all(&mut c, base);
    check("A' (one request, then upstream)", got, &relay.veil.log());
}

/// B: 上流は黙り、クライアントだけが続けて送る
#[test]
fn b774_tls_client_only_stream() {
    let base = Instant::now();
    let (up, rx) = spawn_upstream(Upstream::Sink, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    for i in 0..MESSAGES {
        std::thread::sleep(GAP);
        c.write_all(record(base, i).as_bytes()).unwrap();
    }
    let mut got = Vec::new();
    for i in 0..MESSAGES {
        let r = rx
            .recv_timeout(READ_DEADLINE + Duration::from_secs(2))
            .unwrap_or_else(|e| Err(format!("message {i}: nothing reported: {e}")));
        let failed = r.is_err();
        got.push(r);
        if failed {
            break;
        }
    }
    check("B (client only)", got, &relay.veil.log());
}

/// C: クライアントが 1 回送って close_notify で半クローズした後、上流が続けて送る
#[test]
fn b774_tls_half_close_then_upstream_stream() {
    let base = Instant::now();
    let (up, _rx) = spawn_upstream(Upstream::StreamAfterRequest, base);
    let relay = spawn_relay("terminate", up);
    let mut c = tls_client(relay.l4);
    c.write_all(record(base, 0).as_bytes()).unwrap();
    c.conn.send_close_notify();
    c.flush().unwrap();
    let got = read_all(&mut c, base);
    check("C (close_notify, then upstream)", got, &relay.veil.log());
}

// ---- 片方向が止まっている間・半クローズ・TLS の中の平文・アイドルの期限 ----

/// 先頭の 1 バイトで振る舞いを変えるネットワークフィルタ（どちらの方向も同じ）: `m` は `!` に書き換える、`P` は Pause（次に
/// 読んだ分と合わせてもう一度呼ばれる）、`C` は接続を閉じる。それ以外は変えない
#[cfg(feature = "wasm")]
const FILTER: &str = r#"(module
  (import "env" "proxy_get_buffer_bytes"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_buffer_bytes"
    (func $set (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_close_stream" (func $close (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "!")
  (func (export "proxy_abi_version_0_2_1"))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_new_connection") (param i32) (result i32) (i32.const 0))
  (func $data (param $which i32) (param $len i32) (result i32)
    (local $first i32)
    (drop (call $get (local.get $which) (i32.const 0) (i32.const 1) (i32.const 16) (i32.const 20)))
    (local.set $first (i32.load8_u (i32.load (i32.const 16))))
    ;; `P` だけの 1 件は持たせ、続きが付いたら `!` に書き換えて通す
    (if (i32.and (i32.eq (local.get $first) (i32.const 0x50)) (i32.eq (local.get $len) (i32.const 4)))
      (then (return (i32.const 1))))
    (if (i32.eq (local.get $first) (i32.const 0x43))
      (then (drop (call $close (i32.const 0))) (return (i32.const 0))))
    (if (i32.or (i32.eq (local.get $first) (i32.const 0x6d)) (i32.eq (local.get $first) (i32.const 0x50)))
      (then (drop (call $set (local.get $which) (i32.const 0) (i32.const 1) (i32.const 32) (i32.const 1)))))
    (i32.const 0))
  (func (export "proxy_on_downstream_data") (param i32 i32 i32) (result i32)
    (call $data (i32.const 2) (local.get 1)))
  (func (export "proxy_on_upstream_data") (param i32 i32 i32) (result i32)
    (call $data (i32.const 3) (local.get 1)))
)"#;

/// 待ちの上限（届かなければ失敗。負荷の高いランナーでも超えない余裕）
const DEADLINE: Duration = Duration::from_secs(60);
/// 止まっている方向と反対に流す量
const BULK: usize = 2 << 20;

/// `at` バイト目の中身（位置で決まる。フィルタの `m`・`P`・`C` に当たらないよう 0x80 以上）
fn pattern(at: usize) -> u8 {
    0x80 | ((at ^ (at >> 8) ^ (at >> 16)) as u8 & 0x7f)
}

fn pattern_chunk(at: usize, len: usize) -> Vec<u8> {
    (at..at + len).map(pattern).collect()
}

fn check_pattern(what: &str, got: &[u8]) {
    if let Some(at) = got.iter().enumerate().position(|(i, b)| *b != pattern(i)) {
        panic!("{what}: wrong byte at {at} of {}", got.len());
    }
}

/// 待たずに読み書きする TLS のクライアント（読まずに送り続ける・送りが止まったまま読む）
struct Duplex {
    conn: rustls::ClientConnection,
    sock: TcpStream,
    /// 相手から届いた平文
    got: Vec<u8>,
    /// 相手の close_notify を受けた
    closed: bool,
    /// 接続が切れてもよい（[`Self::ended`] に記す）。偽なら、書き込みの誤りと close_notify の無い終わりは失敗
    may_cut: bool,
    /// 接続が終わった（EOF か読み取りの誤り）
    ended: bool,
    /// もう書けない
    write_failed: bool,
}

impl Duplex {
    /// ハンドシェイクを済ませる。`early` は Finished と同じ便で送る
    fn connect(port: u16, early: &[u8]) -> Self {
        let mut config = tls_client_config(b"http/1.1");
        config.alpn_protocols.clear();
        let mut conn = rustls::ClientConnection::new(
            Arc::new(config),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        conn.set_buffer_limit(None);
        conn.writer().write_all(early).unwrap();
        let mut sock = tcp_client(port);
        while conn.is_handshaking() {
            conn.complete_io(&mut sock).unwrap();
        }
        while conn.wants_write() {
            conn.write_tls(&mut sock).unwrap();
        }
        sock.set_nonblocking(true).unwrap();
        Self {
            conn,
            sock,
            got: Vec::new(),
            closed: false,
            may_cut: false,
            ended: false,
            write_failed: false,
        }
    }

    /// 送信待ちの暗号文を、待たずに書けるだけ書く。進んだら真
    fn flush(&mut self) -> bool {
        let mut moved = false;
        while self.conn.wants_write() && !self.write_failed {
            match self.conn.write_tls(&mut self.sock) {
                Ok(_) => moved = true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) if self.may_cut => self.write_failed = true,
                Err(e) => panic!("client write: {e}"),
            }
        }
        moved
    }

    /// 待たずに 1 回読む。進んだら真
    fn fill(&mut self) -> bool {
        if self.ended {
            return false;
        }
        if self.closed {
            // rustls は close_notify の後のソケットを読まないので、接続の終わりは直接見る
            self.ended = match self.sock.read(&mut [0; 16]) {
                Ok(n) => n == 0,
                Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
            };
            return false;
        }
        match self.conn.read_tls(&mut self.sock) {
            Ok(0) if self.may_cut => {
                self.ended = true;
                return false;
            }
            Ok(0) => panic!("the connection ended without close_notify"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
            Err(_) if self.may_cut => {
                self.ended = true;
                return false;
            }
            Err(e) => panic!("client read: {e}"),
        }
        let state = self.conn.process_new_packets().unwrap();
        let at = self.got.len();
        self.got.resize(at + state.plaintext_bytes_to_read(), 0);
        self.conn.reader().read_exact(&mut self.got[at..]).unwrap();
        self.closed |= state.peer_has_closed();
        true
    }

    /// `done` まで、送信待ちを書きながら読む
    fn run_until(&mut self, what: &str, log: &dyn Fn() -> String, done: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            assert!(
                started.elapsed() < DEADLINE,
                "{what}: got {} bytes, closed {}\n{}",
                self.got.len(),
                self.closed,
                log()
            );
            let moved = self.flush();
            if (!self.closed && self.fill()) || moved {
                continue;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// `done` まで、読みながら送り続ける（中身は何でもよい）
    fn send_until(&mut self, what: &str, log: &dyn Fn() -> String, done: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            assert!(
                started.elapsed() < DEADLINE,
                "{what}: got {} bytes, closed {}\n{}",
                self.got.len(),
                self.closed,
                log()
            );
            if !self.conn.wants_write() && !self.write_failed {
                self.conn
                    .writer()
                    .write_all(&pattern_chunk(0, 16 * 1024))
                    .unwrap();
            }
            let moved = self.flush();
            if !self.fill() && !moved {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn send(&mut self, data: &[u8]) {
        self.conn.writer().write_all(data).unwrap();
        while self.conn.wants_write() {
            if !self.flush() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// veil からの上流への接続を 1 つ受ける
fn accept(l: &TcpListener) -> TcpStream {
    l.set_nonblocking(true).unwrap();
    let started = Instant::now();
    loop {
        match l.accept() {
            Ok((c, _)) => {
                c.set_nonblocking(false).unwrap();
                c.set_read_timeout(Some(DEADLINE)).unwrap();
                c.set_write_timeout(Some(DEADLINE)).unwrap();
                return c;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    started.elapsed() < DEADLINE,
                    "veil did not connect upstream"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

/// `step`（送った量を返す。送れなければ 0）を、2 秒進まなくなるまで続ける。送った量の合計を返す
fn send_until_stalled(mut step: impl FnMut(usize) -> usize) -> usize {
    // 相手も veil も読み続けてしまう作りでも終わるように、上限を置く
    const LIMIT: usize = 256 << 20;
    let (mut sent, mut last) = (0, Instant::now());
    while last.elapsed() < Duration::from_secs(2) {
        assert!(sent < LIMIT, "the write never stalled");
        match step(sent) {
            0 => std::thread::sleep(Duration::from_millis(5)),
            n => {
                sent += n;
                last = Instant::now();
            }
        }
    }
    sent
}

/// 片方向の書き込みが止まる（受け手が読まない）まで送り、その間にもう片方向で [`BULK`] を流し切る。両方の向きで行い、その後に
/// 止まっていた分も欠けずに届くこと・両側の半クローズで終わることを確かめる
fn run_stalled(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();

    // 1. 上流が読まない間に、上流 → クライアント
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    let sent = send_until_stalled(|at| {
        // 前の分が書けるまで次を積まない
        if c.conn.wants_write() {
            c.flush();
            return 0;
        }
        c.conn
            .writer()
            .write_all(&pattern_chunk(at, 16 * 1024))
            .unwrap();
        c.flush();
        16 * 1024
    });
    let mut writer = up.try_clone().unwrap();
    let t = std::thread::spawn(move || writer.write_all(&pattern_chunk(0, BULK)).unwrap());
    c.run_until("client reads while its writes are stalled", &log, |c| {
        c.got.len() >= BULK
    });
    t.join().unwrap();
    check_pattern("upstream to client", &c.got);
    // 上流が読み始めると、止まっていた分が全部届く
    c.conn.send_close_notify();
    let t = std::thread::spawn(move || {
        let mut got = Vec::new();
        up.read_to_end(&mut got).unwrap();
        (got, up)
    });
    c.run_until("client drains", &log, |c| !c.conn.wants_write());
    let (got, up) = t.join().unwrap();
    assert_eq!(got.len(), sent, "{}", log());
    check_pattern("client to upstream", &got);
    drop(up);
    c.run_until("client sees the end", &log, |c| c.closed);
    assert_eq!(c.got.len(), BULK);

    // 2. クライアントが読まない間に、クライアント → 上流
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    up.set_nonblocking(true).unwrap();
    let sent = send_until_stalled(|at| match up.write(&pattern_chunk(at, 16 * 1024)) {
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
        Err(e) => panic!("upstream write: {e}"),
    });
    up.set_nonblocking(false).unwrap();
    c.conn.writer().write_all(&pattern_chunk(0, BULK)).unwrap();
    let t = std::thread::spawn(move || {
        let mut got = vec![0; BULK];
        up.read_exact(&mut got).map(|()| (got, up))
    });
    let started = Instant::now();
    while !t.is_finished() {
        assert!(started.elapsed() < DEADLINE * 2, "{}", log());
        if !c.flush() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let (got, up) = t
        .join()
        .unwrap()
        .unwrap_or_else(|e| panic!("upstream reads while the client does not: {e}\n{}", log()));
    check_pattern("client to upstream", &got);
    drop(up);
    c.run_until("client drains", &log, |c| c.closed);
    assert_eq!(c.got.len(), sent, "{}", log());
    check_pattern("upstream to client", &c.got);
}

/// 上流が先に半クローズする: クライアントは close_notify を受け、その後もクライアント → 上流は届く
fn run_upstream_half_close(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    up.write_all(b"bye").unwrap();
    up.shutdown(std::net::Shutdown::Write).unwrap();
    c.run_until("the upstream's half close", &log, |c| c.closed);
    assert_eq!(c.got, b"bye");
    for i in 0..3 {
        c.conn.writer().write_all(b"still").unwrap();
        while c.conn.wants_write() {
            c.flush();
        }
        let mut got = [0; 5];
        up.read_exact(&mut got)
            .unwrap_or_else(|e| panic!("write {i} after the half close: {e}\n{}", log()));
        assert_eq!(&got, b"still");
        std::thread::sleep(GAP);
    }
    c.conn.send_close_notify();
    while c.conn.wants_write() {
        c.flush();
    }
    let n = up.read(&mut [0; 8]);
    assert!(matches!(n, Ok(0)), "{n:?}\n{}", log());
}

/// ソケットの可読では通知されないもの: Finished と同じ便で届いたデータ、1 回の読み取りより大きい塊、その塊と同じ便の
/// close_notify（TCP は開けたまま）
fn run_buffered(kind: Kind) {
    const BLOCK: usize = 300 * 1024;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();
    for early in [16, BLOCK] {
        // ハンドシェイクの間は、送信待ちが空くまで書く（塊がソケットのバッファより大きいことがある）
        let port = relay.l4;
        let t = std::thread::spawn(move || Duplex::connect(port, &pattern_chunk(0, early)));
        let mut up = accept(&l);
        let mut got = vec![0; early];
        up.read_exact(&mut got)
            .unwrap_or_else(|e| panic!("{early} bytes with Finished: {e}\n{}", log()));
        check_pattern("sent with Finished", &got);
        let mut c = t.join().unwrap();

        // 塊はソケットのバッファより大きいことがあるので、書きながら読む（B-921）
        std::thread::scope(|s| {
            let t = s.spawn(|| (&up).write_all(&pattern_chunk(0, BLOCK)));
            c.run_until("a block from the upstream", &log, |c| c.got.len() >= BLOCK);
            t.join()
                .unwrap()
                .unwrap_or_else(|e| panic!("writing a block from the upstream: {e}\n{}", log()));
        });
        check_pattern("a block from the upstream", &c.got);

        c.conn.writer().write_all(&pattern_chunk(0, early)).unwrap();
        c.conn.send_close_notify();
        let t = std::thread::spawn(move || {
            let mut got = Vec::new();
            up.read_to_end(&mut got).map(|_| (got, up))
        });
        c.run_until("client drains", &log, |c| !c.conn.wants_write());
        let (got, up) = t
            .join()
            .unwrap()
            .unwrap_or_else(|e| panic!("data and close_notify in one flight: {e}\n{}", log()));
        assert_eq!(got.len(), early, "{}", log());
        check_pattern("sent with close_notify", &got);
        drop(up);
        c.run_until("the end", &log, |c| c.closed);
    }
}

/// アイドルの期限（秒）と、片方向だけに流す間隔・回数（合わせて期限より長く流す。間隔の余裕は 5.5 秒）
const IDLE: u64 = 6;
const TICK: Duration = Duration::from_millis(500);
const TICKS: usize = 16;

/// `last` から `idle_timeout` だけ待って閉じた（期限は粗い時計で測るので、少し早まることがある）
fn check_idle_wait(last: Instant, log: &dyn Fn() -> String) {
    let waited = last.elapsed();
    assert!(
        waited > Duration::from_secs(IDLE - 1),
        "closed after {waited:?}\n{}",
        log()
    );
}

/// 片方向だけに流れている間は閉じず、どちらも黙ると `idle_timeout` で閉じる
fn run_idle(kind: Kind, from_client: bool) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let extra = format!("idle_timeout_secs = {IDLE}");
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, &extra);
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    // 最後に送る前の時刻から測る（中継が最後に進むのは、その後）
    let mut last = Instant::now();
    for i in 0..TICKS {
        std::thread::sleep(TICK);
        last = Instant::now();
        if from_client {
            c.conn.writer().write_all(b"t").unwrap();
            while c.conn.wants_write() {
                c.flush();
            }
            up.read_exact(&mut [0])
                .unwrap_or_else(|e| panic!("tick {i}: {e}\n{}", log()));
        } else {
            up.write_all(b"t").unwrap();
            c.run_until("a tick", &log, |c| c.got.len() > i || c.closed);
            assert!(!c.closed, "closed at tick {i}\n{}", log());
        }
    }
    c.run_until("the idle timeout", &log, |c| c.closed);
    check_idle_wait(last, &log);
    let n = up.read(&mut [0; 8]);
    assert!(matches!(n, Ok(0)), "{n:?}\n{}", log());
}

/// 半クローズの後、残った方向が黙っていれば `idle_timeout` で閉じる
fn run_idle_after_half_close(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let extra = format!("idle_timeout_secs = {IDLE}");
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, &extra);
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    let last = Instant::now();
    c.conn.send_close_notify();
    while c.conn.wants_write() {
        c.flush();
    }
    let n = up.read(&mut [0; 8]);
    assert!(matches!(n, Ok(0)), "{n:?}\n{}", log());
    c.run_until("the idle timeout", &log, |c| c.closed);
    check_idle_wait(last, &log);
}

/// 上流が要求を読み切らずに返す応答の長さ
const EARLY_RESPONSE: usize = 300 * 1024;

/// 上流が要求の途中で応答を書いて半クローズし、クライアントが送り続ける: 応答の全部と close_notify が届き、上流が閉じると接続も
/// 終わる
fn run_early_response(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    let (close, closing) = mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        up.read_exact(&mut [0; 1024]).unwrap();
        up.write_all(&pattern_chunk(0, EARLY_RESPONSE)).unwrap();
        up.shutdown(std::net::Shutdown::Write).unwrap();
        // 応答が届くまで、要求の残りを読み捨てる
        let mut buf = vec![0; 64 * 1024];
        while closing.try_recv() == Err(mpsc::TryRecvError::Empty) {
            assert!(up.read(&mut buf).unwrap() > 0, "the request ended");
        }
    });
    c.send_until("an early response", &log, |c| c.closed);
    assert_eq!(c.got.len(), EARLY_RESPONSE, "{}", log());
    check_pattern("an early response", &c.got);
    c.may_cut = true;
    close.send(()).unwrap();
    c.send_until("the end of the connection", &log, |c| c.ended);
    t.join().unwrap();
}

/// 上流が要求の途中で応答を書いてすぐ閉じ（未読が残るので、たいてい RST になる）、クライアントが送り続ける: 止まらず、
/// close_notify が届くのは応答の全部が届いたときだけ
fn run_early_response_and_close(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();
    for _ in 0..5 {
        let mut c = Duplex::connect(relay.l4, b"");
        c.may_cut = true;
        let mut up = accept(&l);
        let t = std::thread::spawn(move || {
            up.read_exact(&mut [0; 1024]).unwrap();
            up.write_all(&pattern_chunk(0, EARLY_RESPONSE)).unwrap();
        });
        c.send_until("an early response and a close", &log, |c| {
            c.closed || c.ended
        });
        t.join().unwrap();
        check_pattern("an early response and a close", &c.got);
        assert!(
            !c.closed || c.got.len() == EARLY_RESPONSE,
            "close_notify after {} of {EARLY_RESPONSE} bytes\n{}",
            c.got.len(),
            log()
        );
    }
}

/// RST で閉じる。unix は `SO_LINGER` 0 で確実に出す（未読を残した close が FIN になる OS がある）。Windows は未読を残して
/// 閉じると RST になる
fn close_with_reset(s: TcpStream) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: 有効なソケット fd と、正しい大きさの `linger`
        let r = unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(r, 0);
    }
    drop(s);
}

/// 上流が応答の途中でリセットする: クライアントには close_notify の無い終わり（切り詰め）に見える
fn run_upstream_reset(kind: Kind) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();

    // 1. 読み取りがリセットを受け取る
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    c.send(b"unread");
    up.peek(&mut [0]).unwrap();
    up.write_all(b"part").unwrap();
    c.run_until("a part of the response", &log, |c| c.got.len() == 4);
    c.may_cut = true;
    close_with_reset(up);
    c.run_until("the reset", &log, |c| c.closed || c.ended);
    assert!(!c.closed, "a reset looked like a clean end\n{}", log());

    // 2. 書き込みがリセットを受け取る: クライアントが読まず、中継はクライアントへの書き込みで止まっている。読み取りは残りの
    //    データの後に EOF になる
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    c.send(b"unread");
    up.peek(&mut [0]).unwrap();
    up.set_nonblocking(true).unwrap();
    let sent = send_until_stalled(|at| match up.write(&pattern_chunk(at, 16 * 1024)) {
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
        Err(e) => panic!("upstream write: {e}"),
    });
    c.may_cut = true;
    close_with_reset(up);
    std::thread::sleep(GAP);
    c.send(b"after the reset");
    std::thread::sleep(GAP);
    c.run_until("the reset", &log, |c| c.closed || c.ended);
    check_pattern("before the reset", &c.got);
    assert!(
        !c.closed || c.got.len() == sent,
        "close_notify after {} of {sent} bytes\n{}",
        c.got.len(),
        log()
    );
}

/// 満杯のレコードちょうどで（または 1 バイト違いで）終わる塊の往復: 続きを待たずに読みに行っても止まらない
fn run_full_records(kind: Kind) {
    const RECORD: usize = 16 * 1024;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with("terminate", l.local_addr().unwrap().port(), kind, "");
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let up = accept(&l);
    for len in [RECORD - 1, RECORD, RECORD + 1, 2 * RECORD, 4 * RECORD] {
        for _ in 0..3 {
            c.got.clear();
            c.conn.writer().write_all(&pattern_chunk(0, len)).unwrap();
            // 送る側と受ける側を並行に回す（B-921）
            let got = std::thread::scope(|s| {
                let t = s.spawn(|| {
                    let mut got = vec![0; len];
                    (&up).read_exact(&mut got).map(|()| got)
                });
                c.run_until("client sends", &log, |c| !c.conn.wants_write());
                t.join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("{len} bytes: {e}\n{}", log()))
            });
            check_pattern("full records", &got);
            std::thread::scope(|s| {
                let t = s.spawn(|| (&up).write_all(&got));
                c.run_until("the echo", &log, |c| c.got.len() >= len);
                t.join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("echoing {len} bytes: {e}\n{}", log()));
            });
            check_pattern("the echo", &c.got);
        }
    }
}

#[test]
fn b774_one_stalled_direction_does_not_stop_the_other() {
    run_stalled(Kind::Rustls);
}

#[test]
fn b774_upstream_half_close_keeps_the_client_direction() {
    run_upstream_half_close(Kind::Rustls);
}

#[test]
fn b774_buffered_plaintext_is_not_left_behind() {
    run_buffered(Kind::Rustls);
}

#[test]
fn b774_idle_timeout_counts_both_directions() {
    run_idle(Kind::Rustls, false);
    run_idle(Kind::Rustls, true);
}

#[test]
fn b774_idle_timeout_after_a_half_close() {
    run_idle_after_half_close(Kind::Rustls);
}

#[test]
fn b774_an_early_response_is_delivered() {
    run_early_response(Kind::Rustls);
    run_early_response_and_close(Kind::Rustls);
}

#[test]
fn b774_an_upstream_reset_is_not_a_clean_end() {
    run_upstream_reset(Kind::Rustls);
}

#[test]
fn b774_full_records_do_not_stall() {
    run_full_records(Kind::Rustls);
}

/// 同じ筋書きを kTLS で（カーネルが対応していなければ飛ばす）
#[cfg(unix)]
#[test]
fn b774_ktls_relay() {
    if !ktls_case_runs() {
        return;
    }
    run_stalled(Kind::Ktls);
    run_upstream_half_close(Kind::Ktls);
    run_buffered(Kind::Ktls);
    run_idle(Kind::Ktls, false);
    run_idle_after_half_close(Kind::Ktls);
    run_early_response(Kind::Ktls);
    run_early_response_and_close(Kind::Ktls);
    run_upstream_reset(Kind::Ktls);
    run_full_records(Kind::Ktls);
}

/// 同じ筋書きを、Proxy-Wasm のネットワークフィルタのある接続で
#[cfg(feature = "wasm")]
#[test]
fn b774_filtered_relay() {
    run_stalled(Kind::Filter);
    run_upstream_half_close(Kind::Filter);
    run_buffered(Kind::Filter);
    run_idle(Kind::Filter, false);
    run_early_response(Kind::Filter);
    run_upstream_reset(Kind::Filter);
}

/// フィルタは方向ごとに、書き換え・Pause（次の分と合わせてもう一度）・Close が今までどおり効く。片側だけが続けて送っても届く
#[cfg(feature = "wasm")]
#[test]
fn b774_filter_actions() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = spawn_relay_with(
        "terminate",
        l.local_addr().unwrap().port(),
        Kind::Filter,
        "",
    );
    let log = || relay.veil.log();
    let mut c = Duplex::connect(relay.l4, b"");
    let mut up = accept(&l);
    // 上流だけが続けて送る（書き換え）
    for i in 1..=MESSAGES {
        up.write_all(b"mmm\n").unwrap();
        c.run_until("a rewritten message", &log, |c| c.got.len() >= 4 * i);
    }
    assert_eq!(c.got, b"!mm\n".repeat(MESSAGES));
    // Pause した分は、次の分と一緒に届く
    up.write_all(b"Pau\n").unwrap();
    std::thread::sleep(GAP);
    up.write_all(b"se\n").unwrap();
    c.got.clear();
    c.run_until("a paused message", &log, |c| c.got.len() >= 7);
    assert_eq!(c.got, b"!au\nse\n");
    // クライアントだけが続けて送る
    for _ in 0..MESSAGES {
        c.conn.writer().write_all(b"mmm\n").unwrap();
        while c.conn.wants_write() {
            c.flush();
        }
        let mut got = [0; 4];
        up.read_exact(&mut got)
            .unwrap_or_else(|e| panic!("{e}\n{}", log()));
        assert_eq!(&got, b"!mm\n");
    }
    // Pause は、この方向でも同じ
    c.send(b"Pau\n");
    std::thread::sleep(GAP);
    c.send(b"se\n");
    let mut got = [0; 7];
    up.read_exact(&mut got)
        .unwrap_or_else(|e| panic!("a paused message: {e}\n{}", log()));
    assert_eq!(&got, b"!au\nse\n");
    // Close は両側を閉じ、そのデータは届かない
    c.conn.writer().write_all(b"Close").unwrap();
    while c.conn.wants_write() {
        c.flush();
    }
    let n = up.read(&mut [0; 8]);
    assert!(matches!(n, Ok(0)), "{n:?}\n{}", log());
    c.run_until("the filter's close", &log, |c| c.closed);
}
