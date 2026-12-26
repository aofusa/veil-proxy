//! F-425: `instance_reuse = true` のモジュールは、ワーカーの処理中の要求で 1 つのインスタンスを共有する。`http_call` の応答を
//! 待つ間はほかの要求が進み、トラップはそのインスタンスに context を持つ要求だけに及ぶ。`false` は要求ごとに別のインスタンス。
//!
//! veil は `threads = 1`。ワーカーはリスナーごとなので、同じインスタンスを使うのは [`workers`] の組の中の要求。

use super::b1167_diag::diagnose;
use super::b950_http_call_tests::{get_headers, spawn_upstream_counted};
use super::standalone::parity::*;
use super::standalone::*;
use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// `x-do: h` の要求がインスタンスを使う時間
const HOLD: Duration = Duration::from_millis(500);

/// 要求ヘッダ `x-do` で振る舞いを変えるモジュール（名前と同じ名前の上流を呼ぶ）。`c`: `http_call` を出して待ち、応答で続ける。
/// `t`: トラップ。`h`: 譲りながら [`HOLD`] の間走って続ける。`r`: `on_configure` の回数と要求の段の回数を 2 文字（`'0'` からの
/// 差）で返す。`o`: 同じく、`on_configure` の回数と、要求の段を始めてログの段がまだの要求の数（自分を含む）を返す。ほか:
/// 続ける（ルートの固定の応答）
fn module(upstream: &str) -> String {
    let (hex, map_len) = get_headers(&format!("/{upstream}"));
    format!(
        r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_value"
    (func $header (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (import "env" "proxy_get_current_time_nanoseconds" (func $now (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "x-do")
  (data (i32.const 32) "{upstream}")
  (data (i32.const 256) "{hex}")
  (global $conf (mut i32) (i32.const 0))
  (global $reqs (mut i32) (i32.const 0))
  (global $logs (mut i32) (i32.const 0))
  (func $time (result i64)
    (if (call $now (i32.const 144)) (then unreachable))
    (i64.load (i32.const 144)))
  (func $hold (local $until i64) (local $spin i32)
    (local.set $until (i64.add (call $time) (i64.const {hold})))
    (loop $l
      ;; 時計を 1 回読むごとに、約 1,000 の燃料ぶんの命令を走らせる
      (local.set $spin (i32.const 200))
      (loop $s (br_if $s (local.tee $spin (i32.sub (local.get $spin) (i32.const 1)))))
      (br_if $l (i64.lt_u (call $time) (local.get $until)))))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (global.set $conf (i32.add (global.get $conf) (i32.const 1)))
    (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $do i32)
    (if (i32.eqz (call $header (i32.const 0) (i32.const 16) (i32.const 4) (i32.const 136) (i32.const 140)))
      (then (local.set $do (i32.load8_u (i32.load (i32.const 136))))))
    (global.set $reqs (i32.add (global.get $reqs) (i32.const 1)))
    (if (i32.eq (local.get $do) (i32.const 116)) (then unreachable))
    (if (i32.eq (local.get $do) (i32.const 104)) (then (call $hold)))
    (if (i32.or (i32.eq (local.get $do) (i32.const 114)) (i32.eq (local.get $do) (i32.const 111)))
      (then
        (i32.store8 (i32.const 0) (i32.add (i32.const 48) (global.get $conf)))
        (i32.store8 (i32.const 1) (i32.add (i32.const 48) (global.get $reqs)))
        (if (i32.eq (local.get $do) (i32.const 111))
          (then
            (i32.store8 (i32.const 1)
              (i32.add (i32.const 48) (i32.sub (global.get $reqs) (global.get $logs))))))
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 2)
          (i32.const 0) (i32.const 0) (i32.const -1)))))
    (if (i32.eq (local.get $do) (i32.const 99))
      (then
        (if (call $http_call (i32.const 32) (i32.const {name_len}) (i32.const 256) (i32.const {map_len})
            (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 60000) (i32.const 128))
          (then unreachable))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_log") (param i32)
    (global.set $logs (i32.add (global.get $logs) (i32.const 1))))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (drop (call $continue (i32.const 0))))
)"#,
        name_len = upstream.len(),
        hold = HOLD.as_nanos(),
    )
}

/// 呼び出しを受けると知らせ、門が開いてから答える上流
struct Gate {
    port: u16,
    asked: mpsc::Receiver<()>,
    open: Arc<(Mutex<bool>, Condvar)>,
    /// 上流が受理した接続の数（B-1167 の診断）
    accepted: Arc<AtomicUsize>,
    /// 届いた知らせの数
    arrived: Cell<usize>,
    /// veil の平文のポート
    veil_port: u16,
}

impl Gate {
    fn new(veil_port: u16) -> Self {
        let (tx, asked) = mpsc::channel();
        let tx = Mutex::new(tx);
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&open);
        let accepted = Arc::new(AtomicUsize::new(0));
        let port = spawn_upstream_counted(Arc::clone(&accepted), move |mut s, _| {
            let _ = tx.lock().unwrap().send(());
            let (open, changed) = &*gate;
            let open = open.lock().unwrap();
            drop(changed.wait_while(open, |open| !*open).unwrap());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });
        Self {
            port,
            asked,
            open,
            accepted,
            arrived: Cell::new(0),
            veil_port,
        }
    }

    /// 呼び出しが 1 本届くまで待つ。`expected` はこの門で待っている呼び出しの数（診断の文に出す）
    fn wait_for_call(&self, veil: &VeilProcess, expected: usize) {
        if let Err(e) = self.asked.recv_timeout(Duration::from_secs(30)) {
            let diagnosis = diagnose(
                &self.asked,
                self.arrived.get(),
                expected,
                self.port,
                self.veil_port,
                &self.accepted,
            );
            panic!(
                "no call reached the upstream: {e}\n{diagnosis}\n{}",
                veil.log()
            );
        }
        self.arrived.set(self.arrived.get() + 1);
    }

    fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
}

/// 応答が届かなかったルートの固定の応答
const PASSED: &str = "passed";

/// `(名前, instance_reuse, failure_policy)` のモジュールと、そのモジュールだけのルート `/<名前>`、上流の門
fn start(modules: &[(&str, bool, &str)]) -> (tempfile::TempDir, Ports, Vec<Gate>, VeilProcess) {
    start_with(modules, "")
}

/// [`start`] に、`[wasm.defaults]` へ足す行 `defaults` を渡せる形
fn start_with(
    modules: &[(&str, bool, &str)],
    defaults: &str,
) -> (tempfile::TempDir, Ports, Vec<Gate>, VeilProcess) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    // `h` の要求が CPU の上限に当たらない
    config.push_str("\n[wasm]\nenabled = true\n[wasm.defaults]\nmax_execution_time_ms = 10000\n");
    config.push_str(defaults);
    let mut rest = String::new();
    let mut gates = Vec::new();
    for (name, reuse, policy) in modules {
        let path = dir.path().join(format!("{name}.wat"));
        std::fs::write(&path, module(name)).unwrap();
        config.push_str(&format!(
            "\n[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\ninstance_reuse = {reuse}\n\
             failure_policy = \"{policy}\"\n[wasm.modules.capabilities]\nallow_http_calls = true\n\
             allow_send_local_response = true\nallow_request_headers_read = true\n",
            tp(&path)
        ));
        let gate = Gate::new(ports.clear);
        // `loop` の上流は veil 自身
        let upstream = if *name == "loop" {
            ports.clear
        } else {
            gate.port
        };
        rest.push_str(&format!(
            "\n[upstreams.\"{name}\"]\nservers = [\"http://127.0.0.1:{}\"]\n\
             [[route]]\nmodules = [\"{name}\"]\n[route.conditions]\npath = \"/{name}\"\n\
             [route.action]\ntype = \"Respond\"\nbody = \"{PASSED}\"\n",
            upstream
        ));
        gates.push(gate);
    }
    config.push_str(&rest);
    let veil = spawn_config(dir.path(), ports, &config);
    (dir, ports, gates, veil)
}

/// `x-do: <what>` の要求の応答（ステータスと本文）
fn ask(proto: Proto, ports: Ports, module: &str, what: &str) -> (u16, String) {
    let path = format!("/{module}");
    let r = fetch(proto, ports, "GET", &path, &[("x-do", what)], b"");
    (r.status, String::from_utf8_lossy(&r.body).into_owned())
}

/// 同じワーカーが受けるプロトコルの組（平文の TCP・TLS の TCP・HTTP/3）
fn workers() -> Vec<Vec<Proto>> {
    let mut v = vec![vec![Proto::H1, Proto::H2c]];
    v.extend(
        all_protos()
            .into_iter()
            .filter(|p| !matches!(p, Proto::H1 | Proto::H2c))
            .map(|p| vec![p]),
    );
    v
}

/// `protos` のそれぞれで 2 つずつ、`http_call` を出して待つ要求を送る（全部の呼び出しが上流に届くまで待つ）
fn wait_in_calls(
    protos: &[Proto],
    ports: Ports,
    module: &'static str,
    gate: &Gate,
    veil: &VeilProcess,
) -> Vec<std::thread::JoinHandle<(u16, String)>> {
    let waiting: Vec<_> = protos
        .iter()
        .flat_map(|&proto| [proto, proto])
        .map(|proto| std::thread::spawn(move || ask(proto, ports, module, "c")))
        .collect();
    // 1 つがインスタンスを占有していれば、2 つ目は届かない
    for _ in &waiting {
        gate.wait_for_call(veil, waiting.len());
    }
    waiting
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_string())
}

/// `http_call` の応答を待つ要求は、同じインスタンスを使うほかの要求を止めない
#[test]
fn f425_other_requests_run_in_the_instance_while_an_http_call_waits() {
    for protos in workers() {
        let modules = [
            ("shared", true, "fail_closed"),
            ("fresh", false, "fail_closed"),
        ];
        let (_dir, ports, gates, veil) = start(&modules);
        for (gate, (name, shared, _)) in gates.iter().zip(modules) {
            let waiting = wait_in_calls(&protos, ports, name, gate, &veil);
            let mut seen = waiting.len() as u8;
            for &proto in &protos {
                seen = if shared { seen + 1 } else { 1 };
                let expected = format!("1{}", char::from(b'0' + seen));
                let r = ask(proto, ports, name, "r");
                assert_eq!(r, ok(&expected), "{name} {proto:?}\n{}", veil.log());
            }
            gate.open();
            for w in waiting {
                let r = w.join().unwrap();
                assert_eq!(r, ok(PASSED), "{name} {protos:?}\n{}", veil.log());
            }
        }
    }
}

/// トラップは、同じインスタンスに context を持つ処理中の要求にだけ及ぶ（`failure_policy` に従う）。後から来る要求は新しい
/// インスタンスで進み、別のモジュールの要求と、使い回さないモジュールの処理中の要求は影響を受けない
#[test]
fn f425_a_trap_reaches_only_requests_sharing_the_instance() {
    for protos in workers() {
        let modules = [
            ("closed", true, "fail_closed"),
            ("open", true, "fail_open"),
            ("fresh", false, "fail_closed"),
            ("bystander", true, "fail_closed"),
        ];
        let (_dir, ports, gates, veil) = start(&modules);
        let bystanders = wait_in_calls(&protos, ports, "bystander", &gates[3], &veil);
        for (gate, (name, reuse, policy)) in gates.iter().zip(modules).take(3) {
            let what = format!("{name} {protos:?}");
            let open = policy == "fail_open";
            let waiting = wait_in_calls(&protos, ports, name, gate, &veil);
            let (status, _) = ask(protos[0], ports, name, "t");
            assert_eq!(
                status,
                if open { 200 } else { 503 },
                "{what}\n{}",
                veil.log()
            );
            // 後から来る要求
            let r = ask(protos[0], ports, name, "r");
            assert_eq!(r, ok("11"), "{what}\n{}", veil.log());
            gate.open();
            for w in waiting {
                let (status, body) = w.join().unwrap();
                if reuse && !open {
                    assert_eq!(status, 503, "{what}\n{}", veil.log());
                } else {
                    assert_eq!((status, body), ok(PASSED), "{what}\n{}", veil.log());
                }
            }
        }
        gates[3].open();
        // 別のモジュールのインスタンスは替わっていない
        let seen = char::from(b'0' + bystanders.len() as u8 + 1);
        for w in bystanders {
            assert_eq!(w.join().unwrap(), ok(PASSED), "{protos:?}\n{}", veil.log());
        }
        let r = ask(protos[0], ports, "bystander", "r");
        assert_eq!(r, ok(&format!("1{seen}")), "{protos:?}\n{}", veil.log());
    }
}

/// 応答を待つ途中でクライアントが接続を切っても、その要求の段は最後（ログの段）まで走り、インスタンスは替わらない（要求を
/// またぐ状態が消えない）
#[test]
fn f425_a_request_runs_to_its_end_after_the_client_disconnects() {
    let (_dir, ports, gates, veil) = start(&[("shared", true, "fail_closed")]);
    for i in 0..3 {
        let mut s = connect_local(ports.clear, Duration::from_secs(5)).unwrap();
        s.write_all(b"GET /shared HTTP/1.1\r\nHost: localhost\r\nx-do: c\r\n\r\n")
            .unwrap();
        gates[0].wait_for_call(&veil, i + 1);
        drop(s);
    }
    // 切れた 3 つはまだ途中（自分を入れて 4 つ）
    let r = ask(Proto::H1, ports, "shared", "o");
    assert_eq!(r, ok("14"), "{}", veil.log());
    gates[0].open();
    // 応答が届くと、3 つとも最後まで進む
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut asked = 1;
    loop {
        let r = ask(Proto::H1, ports, "shared", "o");
        asked += 1;
        if r == ok("11") {
            break;
        }
        assert!(r.0 == 200 && r.1.starts_with('1'), "{r:?}\n{}", veil.log());
        assert!(Instant::now() < deadline, "{r:?}\n{}", veil.log());
        std::thread::sleep(Duration::from_millis(200));
    }
    // 同じインスタンスのまま: 切れた 3 つ・数を読んだ要求・自分
    let seen = char::from(b'0' + 3 + asked + 1);
    let r = ask(Proto::H1, ports, "shared", "r");
    assert_eq!(r, ok(&format!("1{seen}")), "{}", veil.log());
}

/// `http_call` で自分自身の、同じモジュールのルートを呼べる（ワーカーは 1 本。待つ要求がインスタンスを占有していれば、
/// 呼ばれた側が進めずに期限切れになる）
#[test]
fn f425_an_http_call_can_reach_the_same_module() {
    let (_dir, ports, _gates, veil) = start(&[("loop", true, "fail_closed")]);
    // 上流は平文のリスナーなので、同じワーカーになるのは平文の要求
    for proto in [Proto::H1, Proto::H2c] {
        let r = ask(proto, ports, "loop", "c");
        assert_eq!(r, ok(PASSED), "{proto:?}\n{}", veil.log());
    }
    // 呼んだ側と呼ばれた側が、同じインスタンスで 1 回ずつ
    assert_eq!(
        ask(Proto::H1, ports, "loop", "r"),
        ok("15"),
        "{}",
        veil.log()
    );
}

/// 同じモジュールの重い要求が並ぶと、約 1 秒待っても進めない要求は 503 になり（`fail_open` でも、フィルタを素通ししない）、
/// インスタンスは替わらず、その後の要求は進む
#[test]
fn b1065_a_request_that_waits_too_long_for_the_instance_gets_503() {
    let modules = [("closed", true, "fail_closed"), ("open", true, "fail_open")];
    // この試験は、`h` の要求が何度も譲りながら走ることが前提。譲らなければ、ワーカー（1 本）はほかの要求を読まないので、待つ
    // 要求はインスタンスの順番でなくソケットで待ち、順に全部通る。`fuel` の計り方（インタープリタで動かす OS の既定）は、
    // ホスト関数の中の時間を数えずに燃料の量で譲るので、時計の読みが遅い機械では、既定の間隔だと走っている間に 1 度も
    // 譲らない。また io_uring の実行器は、起き続けるタスクがある間、1,024 回の poll ごとにしか I/O を取り込まない。そこで
    // 間隔を最小にし、`h` は時計を読むごとに約 1,000 の燃料を使って、走る速さ・OS・計り方によらず譲る回数が多くなる形に
    // する（製品の側は B-1143。B-1143 が入ったら、既定の間隔の版を足して退行の試験にする）
    let (_dir, ports, _gates, veil) = start_with(&modules, "yield_interval_us = 1\n");
    for proto in [Proto::H1, Proto::H2c] {
        for (module, ..) in modules {
            let what = format!("{module} {proto:?}");
            let (_, before) = ask(proto, ports, module, "r");
            // 全部を順に通せば 5 秒
            let requests: Vec<_> = (0..10)
                .map(|_| {
                    std::thread::spawn(move || {
                        let started = Instant::now();
                        (ask(proto, ports, module, "h"), started.elapsed())
                    })
                })
                .collect();
            let mut served = 0;
            for r in requests {
                let (r, waited) = r.join().unwrap();
                if r == ok(PASSED) {
                    served += 1;
                } else {
                    assert_eq!(r.0, 503, "{what} {r:?}\n{}", veil.log());
                    let limit = Duration::from_millis(900);
                    assert!(waited >= limit, "{what} {waited:?}\n{}", veil.log());
                }
            }
            assert!((1..10).contains(&served), "{what} {served}\n{}", veil.log());
            // 断られた要求で、モジュールは呼ばれていない
            let seen = char::from(before.as_bytes()[1] + served + 1);
            let r = ask(proto, ports, module, "r");
            assert_eq!(r, ok(&format!("1{seen}")), "{what}\n{}", veil.log());
        }
    }
}

/// 実行可能なメモリを作れない（seccomp）リロードはエンジンを引き継ぐ: 中身の同じ設定のルートは 1 つのインスタンスを使い、
/// 中身の変わらないリロードでは root の数えも残る。設定の替わったルートは新しいインスタンスで数え始める。起動時より組が増える
/// リロードは断り、前の設定のまま動く
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn f425_a_reload_under_seccomp_keeps_the_instances() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let wat = dir.path().join("m.wat");
    std::fs::write(&wat, module("m")).unwrap();
    // `(パス, 設定の上書き)` のルート
    let config = |routes: &[(&str, &str)]| {
        // リロードの終わりと seccomp の行は info
        let mut c =
            listeners_toml(ports, &cert, &key).replace("level = \"warn\"", "level = \"info\"");
        c.push_str(&format!(
            "\n[security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\n\
             [wasm]\nenabled = true\n[wasm.defaults.pooling]\ntotal_memories = 1\ntotal_tables = 1\n\
             [[wasm.modules]]\nname = \"m\"\npath = \"{}\"\ninstance_reuse = true\n\
             configuration = \"base\"\n[wasm.modules.capabilities]\nallow_http_calls = true\n\
             allow_send_local_response = true\nallow_request_headers_read = true\n",
            tp(&wat)
        ));
        for (path, over) in routes {
            c.push_str(&format!(
                "\n[[route]]\nmodules = [\"m\"]\nmodule_configuration = {{ m = \"{over}\" }}\n\
                 [route.conditions]\npath = \"/{path}\"\n\
                 [route.action]\ntype = \"Respond\"\nbody = \"{PASSED}\"\n"
            ));
        }
        c
    };
    let veil = spawn_config(
        dir.path(),
        ports,
        &config(&[("a", "base"), ("b", "base"), ("c", "c")]),
    );
    let log = || veil.log();
    // ログは非同期に書かれるので、起動の直後にはまだ無いことがある（B-1168）
    let filtered = wait_until(Duration::from_secs(30), || {
        log().contains("seccomp: mode=Filter")
    });
    assert!(filtered, "{}", log());
    let seen = |path: &str| ask(Proto::H1, ports, path, "r");
    assert_eq!(
        ["a", "b", "c"].map(seen),
        ["11", "12", "11"].map(ok),
        "{}",
        log()
    );

    // 起動時の設定ファイルは `spawn_config` が書いた物
    let path = dir.path().join("config.toml");
    assert!(path.exists());
    const DONE: &str = "New requests will use updated routes";
    let reload = |routes: &[(&str, &str)]| {
        let before = log().matches(DONE).count();
        std::fs::write(&path, config(routes)).unwrap();
        veil.sighup();
        let ok = wait_until(Duration::from_secs(30), || {
            log().matches(DONE).count() > before
        });
        assert!(ok, "the reload did not finish\n{}", log());
    };
    reload(&[("a", "base"), ("b", "base"), ("c", "c")]);
    assert_eq!(
        ["a", "b", "c"].map(seen),
        ["13", "14", "12"].map(ok),
        "{}",
        log()
    );
    // "c" が "d" に替わる
    reload(&[("a", "base"), ("d", "d")]);
    assert_eq!(
        ["a", "d", "d"].map(seen),
        ["15", "11", "12"].map(ok),
        "{}",
        log()
    );

    // 組が 3 つになる
    std::fs::write(&path, config(&[("a", "base"), ("d", "d"), ("e", "e")])).unwrap();
    veil.sighup();
    let refused = wait_until(Duration::from_secs(30), || {
        log().contains("the routes use 3 configurations")
    });
    assert!(refused, "the reload was not refused\n{}", log());
    assert_eq!(["a", "d"].map(seen), ["16", "13"].map(ok), "{}", log());
    assert_ne!(seen("e").0, 200, "{}", log());
}
