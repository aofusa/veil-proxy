//! F-425: `instance_reuse = true` のモジュールは、起動とリロードの後、要求を待たずに各ワーカーでインスタンスを作る。起動の検査は
//! ルートの `module_configuration` も見る（B-986）。使い回さないモジュールの root への届かないコールバックは警告する。新旧の
//! エンジン（前のものを要求が持つ間はそれも）が収まらない枠は、起動で警告してリロードを断る（B-1107）。リロードの検査は、動いている `[[l4]]` の設定を見る。
//!
//! `on_configure` の回数は、モジュールが出す info のログの行 `conf=[<設定>]` で数える（要求では数えられない）。ログは遅れて
//! 書かれるので、足りるまで待つ。

use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;
use std::process::Command;

/// `on_configure` で設定の中身をログに出す。`x` で始まる設定は断り、`t` で始まる設定では周期を頼む。要求には、このインスタンスが
/// 見た要求の数（1 文字）を返す
const MODULE: &str = r#"(module
  (import "env" "proxy_get_buffer_bytes"
    (func $buffer (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_log" (func $log (param i32 i32 i32) (result i32)))
  (import "env" "proxy_set_tick_period_milliseconds" (func $tick (param i32) (result i32)))
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1018) "conf=[")
  (global $requests (mut i32) (i32.const 48))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32) (param $size i32) (result i32)
    (if (call $buffer (i32.const 7) (i32.const 0) (local.get $size) (i32.const 128) (i32.const 132))
      (then unreachable))
    (i32.store8 (i32.add (i32.const 1024) (local.get $size)) (i32.const 93))
    (drop (call $log (i32.const 2) (i32.const 1018) (i32.add (local.get $size) (i32.const 7))))
    (if (i32.eq (i32.load8_u (i32.const 1024)) (i32.const 116))
      (then (drop (call $tick (i32.const 1000)))))
    (i32.ne (i32.load8_u (i32.const 1024)) (i32.const 120)))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (global.set $requests (i32.add (global.get $requests) (i32.const 1)))
    (i32.store8 (i32.const 0) (global.get $requests))
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1)
      (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)))"#;

/// 要求の段を走らせるワーカーの数（平文・TLS・HTTP/3 のリスナーに 1 つずつ）
const WORKERS: usize = 2 + cfg!(feature = "http3") as usize;

/// 使い回すモジュール `m`（設定 `base`）と使い回さないモジュール `n`（設定 `n`）、ルート `(パス, モジュール, 設定の上書き)`
fn config(
    dir: &Path,
    ports: Ports,
    base: &str,
    extra: &str,
    routes: &[(&str, &str, &str)],
) -> String {
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    let (cert, key) = if cert.exists() {
        (cert, key)
    } else {
        write_self_signed(dir)
    };
    let wat = dir.join("m.wat");
    // 書き直すと、エンジンを引き継ぐリロードがモジュールの変更と見る
    if !wat.exists() {
        std::fs::write(&wat, MODULE).unwrap();
    }
    let mut c = listeners_toml(ports, &cert, &key).replace("level = \"warn\"", "level = \"info\"");
    c.push_str(extra);
    c.push_str("\n[wasm]\nenabled = true\n");
    for (name, conf, reuse) in [("m", base, true), ("n", "n", false)] {
        c.push_str(&format!(
            "[[wasm.modules]]\nname = \"{name}\"\npath = \"{}\"\nconfiguration = \"{conf}\"\n\
             instance_reuse = {reuse}\nfailure_policy = \"fail_closed\"\n\
             [wasm.modules.capabilities]\nallow_logging = true\nallow_send_local_response = true\n",
            tp(&wat)
        ));
    }
    for (path, module, over) in routes {
        c.push_str(&format!(
            "\n[[route]]\nmodules = [\"{module}\"]\nmodule_configuration = {{ {module} = \"{over}\" }}\n\
             [route.conditions]\npath = \"/{path}\"\n\
             [route.action]\ntype = \"Respond\"\nbody = \"passed\"\n"
        ));
    }
    c
}

struct Site {
    dir: tempfile::TempDir,
    ports: Ports,
    veil: VeilProcess,
}

impl Site {
    fn start(base: &str, extra: &str, routes: &[(&str, &str, &str)]) -> Self {
        Self::start_as(base, extra, routes, |c| c)
    }

    /// 設定の全文を `edit` で直して起動する
    fn start_as(
        base: &str,
        extra: &str,
        routes: &[(&str, &str, &str)],
        edit: impl FnOnce(String) -> String,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let config = edit(config(dir.path(), ports, base, extra, routes));
        let veil = spawn_config(dir.path(), ports, &config);
        Self { dir, ports, veil }
    }

    /// 設定を書き換えて SIGHUP を送る（終わりは待たない）
    #[cfg(unix)]
    fn reload(&self, base: &str, extra: &str, routes: &[(&str, &str, &str)]) {
        self.reload_as(base, extra, routes, |c| c);
    }

    /// [`Self::reload`] で、設定の全文を `edit` で直す
    #[cfg(unix)]
    fn reload_as(
        &self,
        base: &str,
        extra: &str,
        routes: &[(&str, &str, &str)],
        edit: impl FnOnce(String) -> String,
    ) {
        let c = edit(config(self.dir.path(), self.ports, base, extra, routes));
        std::fs::write(self.dir.path().join("config.toml"), c).unwrap();
        self.veil.sighup();
    }

    /// 次のリロードが終わるまで待つ（`reload` を呼ぶ前に数える）
    #[cfg(unix)]
    fn reloaded(&self, reload: impl FnOnce(&Self)) {
        const DONE: &str = "Configuration reloaded successfully";
        let before = self.lines(DONE);
        reload(self);
        wait_until(WASM_STARTUP, || self.lines(DONE) > before);
        assert!(self.lines(DONE) > before, "{}", self.veil.log());
    }

    fn lines(&self, what: &str) -> usize {
        self.veil.log().matches(what).count()
    }

    /// `what` の行が `n` 回になるまで待つ（多すぎれば落ちる）
    fn wait(&self, what: &str, n: usize) {
        wait_until(WASM_STARTUP, || self.lines(what) >= n);
        assert_eq!(self.lines(what), n, "{what}\n{}", self.veil.log());
    }

    fn body(&self, proto: Proto, path: &str) -> String {
        let r = fetch(proto, self.ports, "GET", &format!("/{path}"), &[], b"");
        assert_eq!(r.status, 200, "{proto:?} {path}\n{}", self.veil.log());
        r.text()
    }
}

/// 要求を 1 つも送らないうちに、使い回すモジュールの組は起動の検査の 1 回と全ワーカーの 1 回ずつ設定され、使い回さないモジュールは
/// 検査の 1 回だけ。要求はその同じインスタンスに当たる（HTTP/3 も）。リロードの後も、要求なしに新しい組ができる
#[test]
fn f425_every_worker_configures_before_the_first_request() {
    let routes = [("a", "m", "a"), ("b", "m", "b"), ("n", "n", "n")];
    let s = Site::start("a", "", &routes);
    for conf in ["conf=[a]", "conf=[b]"] {
        s.wait(conf, 1 + WORKERS);
    }
    s.wait("conf=[n]", 1);
    let mut seen = [0u8; 2];
    for proto in all_protos() {
        // 平文のリスナーの 2 つのプロトコルは、同じワーカーが受ける
        let first = !matches!(proto, Proto::H2c);
        for (path, seen) in ["a", "b"].iter().zip(&mut seen) {
            *seen = if first { 1 } else { *seen + 1 };
            let want = char::from(b'0' + *seen).to_string();
            assert_eq!(
                s.body(proto, path),
                want,
                "{proto:?} {path}\n{}",
                s.veil.log()
            );
        }
        assert_eq!(s.body(proto, "n"), "1");
    }
    for conf in ["conf=[a]", "conf=[b]"] {
        s.wait(conf, 1 + WORKERS);
    }
    #[cfg(unix)]
    {
        s.reload("a", "", &[("a", "m", "a"), ("c", "m", "c")]);
        // エンジンを作り直すので、変わらない組も作り直す
        s.wait("conf=[c]", 1 + WORKERS);
        s.wait("conf=[a]", 2 * (1 + WORKERS));
        s.wait("conf=[b]", 1 + WORKERS);
        for proto in all_protos() {
            let want = if proto == Proto::H2c { "2" } else { "1" };
            assert_eq!(s.body(proto, "c"), want, "{proto:?}\n{}", s.veil.log());
        }
    }
}

/// 受けた要求を全部 https へ返す平文のリスナーのワーカーは、Wasm の段を通らないので作らない。リロードで返さなくなれば作る
#[test]
fn f425_a_redirecting_listener_starts_no_instances() {
    const OFF: &str = "enable_secure_redirect = false";
    let routes = [("a", "m", "a")];
    let s = Site::start_as("a", "", &routes, |c| {
        assert!(c.contains(OFF));
        c.replace(OFF, "enable_secure_redirect = true")
    });
    s.wait("conf=[a]", WORKERS);
    // アイドル点（1 秒ごと）でも作らない
    std::thread::sleep(std::time::Duration::from_millis(2500));
    s.wait("conf=[a]", WORKERS);
    let r = fetch(Proto::H1, s.ports, "GET", "/a", &[], b"");
    assert_eq!(r.status, 301, "{}", s.veil.log());
    #[cfg(unix)]
    {
        s.reload("a", "", &routes);
        s.wait("conf=[a]", WORKERS + 1 + WORKERS);
        assert_eq!(s.body(Proto::H1, "a"), "1");
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const SECCOMP: &str = "\n[security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\n";

/// B-1179: 要求を処理したワーカーも、エンジンを引き継ぐリロード（seccomp）の後、要求が来なくても新しい組を作り、変わらない組の
/// インスタンスと root の状態（見た要求の数）を残す
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn b1179_a_reload_keeps_the_instances_of_workers_that_served_requests() {
    let s = Site::start("a", SECCOMP, &[("a", "m", "a"), ("b", "m", "b")]);
    s.wait("conf=[a]", 1 + WORKERS);
    s.wait("conf=[b]", 1 + WORKERS);
    let ask = |round: usize| {
        for proto in all_protos() {
            // 平文のリスナーの 2 つのプロトコルは、同じワーカーが受ける
            let (per_round, nth) = match proto {
                Proto::H1 => (2, 1),
                Proto::H2c => (2, 2),
                _ => (1, 1),
            };
            let want = (round * per_round + nth).to_string();
            let log = || s.veil.log();
            assert_eq!(s.body(proto, "a"), want, "{proto:?} {round}\n{}", log());
        }
    };
    ask(0);
    for (round, conf) in [(1, "c"), (2, "d")] {
        s.reload("a", SECCOMP, &[("a", "m", "a"), ("x", "m", conf)]);
        s.wait(&format!("conf=[{conf}]"), 1 + WORKERS);
        ask(round);
    }
    s.wait("conf=[a]", 1 + WORKERS);
}

/// 受け付けの途切れない（アイドル点を通らない）ワーカーも、エンジンを引き継ぐリロードの後の最初の要求で新しい組を作り始め、
/// 変わらない組を残す
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn f425_a_busy_worker_starts_new_configurations() {
    let routes = |conf| [("a", "m", "a"), ("x", "m", conf), ("n", "n", "n")];
    let s = Site::start("a", SECCOMP, &routes("c"));
    s.wait("conf=[a]", 1 + WORKERS);
    assert_eq!(s.body(Proto::H1, "a"), "1");
    s.reload("a", SECCOMP, &routes("b"));
    let since = std::time::Instant::now();
    while s.lines("conf=[b]") < 1 + WORKERS && since.elapsed() < WASM_STARTUP {
        // 接続ごとに、受け付けの 1 秒の待ちが始めからになる
        assert_eq!(s.body(Proto::H1, "n"), "1");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // 要求を止めて待つと、アイドル点が作ってしまう
    assert_eq!(s.lines("conf=[b]"), 1 + WORKERS, "{}", s.veil.log());
    s.wait("conf=[a]", 1 + WORKERS);
    assert_eq!(s.body(Proto::H1, "a"), "2");
}

/// エンジンを引き継ぐリロード（seccomp）は、新しい組だけを検査して作る。断られる設定のリロードは拒否し、前の設定のまま動く
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn f425_a_reload_under_seccomp_starts_only_new_configurations() {
    let s = Site::start("a", SECCOMP, &[("a", "m", "a"), ("b", "m", "b")]);
    s.wait("seccomp: mode=Filter", 1);
    s.wait("conf=[b]", 1 + WORKERS);
    s.wait("conf=[a]", 1 + WORKERS);
    s.reload("a", SECCOMP, &[("a", "m", "a"), ("c", "m", "c")]);
    s.wait("conf=[c]", 1 + WORKERS);
    s.wait("conf=[a]", 1 + WORKERS);
    s.reload("a", SECCOMP, &[("a", "m", "a"), ("c", "m", "x")]);
    s.wait("Keeping previous configuration", 1);
    s.wait("with the module_configuration of route[1]", 1);
    assert_eq!(s.body(Proto::H1, "c"), "1");
}

/// B-986: ルートの設定の上書きをモジュールが断れば、起動も `veil -t` もリロードも拒否し、文がルートを示す
#[test]
fn b986_a_rejected_route_configuration_is_refused() {
    const WHY: &str = "failed to start with the module_configuration of route[1] (path \"/b\")";
    let bad = [("a", "m", "a"), ("b", "n", "x-secret")];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config(dir.path(), Ports::alloc(), "a", "", &bad)).unwrap();
    let mut veil = VeilProcess::spawn(&path, &[], &[]);
    let status = veil.wait_exit(WASM_STARTUP);
    let log = veil.log();
    let status = status.unwrap_or_else(|| panic!("veil must not start\n{log}"));
    assert!(!status.success(), "{status}\n{log}");
    assert!(log.contains(WHY), "{log}");
    let test = |config: String| {
        std::fs::write(&path, config).unwrap();
        veil_test(&path)
    };
    let (ok, text) = test(config(dir.path(), Ports::alloc(), "a", "", &bad));
    assert!(!ok && text.contains(WHY), "{text}");
    let open =
        config(dir.path(), Ports::alloc(), "a", "", &bad).replace("fail_closed", "fail_open");
    let (ok, text) = test(open);
    assert!(
        ok && text.contains("startup check failed with the module_configuration of route[1]"),
        "{text}"
    );
    // B-1107: エンジン 1 つ分も収まらない枠は断り、2 つ分だけ収まらない枠は通して警告する
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    for (slots, fits, warned) in [
        (40_000, false, false),
        (17_000, true, true),
        (8, true, false),
    ] {
        let c = config(dir.path(), Ports::alloc(), "a", "", &bad[..1]);
        let (ok, text) = test(with_slots(c, slots));
        assert_eq!(ok, fits, "{text}");
        let warning = "veil: warning: ";
        assert_eq!(
            text.contains(warning) && text.contains("veil will refuse such a reload"),
            warned,
            "{text}"
        );
        assert_eq!(
            text.contains("lower total_memories"),
            !fits || warned,
            "{text}"
        );
    }

    #[cfg(unix)]
    {
        let s = Site::start("a", "", &bad[..1]);
        s.reload("a", "", &bad);
        s.wait("Keeping previous configuration", 1);
        s.wait(WHY, 1);
        assert_eq!(s.body(Proto::H1, "a"), "1");
    }
}

/// 使い回さないモジュールが起動の間に周期を頼むと、警告が 1 行出る（ルートごとの設定が 2 つ頼んでも 1 行。`veil -t` にも出る）。
/// 同じ中身のリロードは繰り返さず、頼まなくなった後にまた頼めば、もう 1 回出す。使い回すモジュールには出ない
#[test]
fn f425_an_unreachable_tick_is_reported_once_per_process() {
    const WARNING: &str = "sets a tick period (proxy_on_tick)";
    let routes = [("a", "m", "t"), ("b", "n", "t1"), ("c", "n", "t2")];
    let s = Site::start("t", "", &routes);
    // 警告は、ワーカーがインスタンスを作るより前に出ている
    s.wait("conf=[t]", 1 + WORKERS);
    s.wait(WARNING, 1);
    s.wait("[wasm:n] the module sets a tick period", 1);
    let (ok, text) = veil_test(&s.dir.path().join("config.toml"));
    assert!(
        ok && text.contains("veil: warning: [wasm:n] the module sets a tick period"),
        "{text}"
    );
    assert_eq!(text.matches(WARNING).count(), 1, "{text}");
    #[cfg(unix)]
    {
        s.reloaded(|s| s.reload("t", "", &routes));
        s.wait("conf=[t1]", 2);
        s.wait(WARNING, 1);
        s.reloaded(|s| s.reload("t", "", &[("a", "m", "t"), ("b", "n", "u")]));
        s.wait("conf=[u]", 1);
        s.wait(WARNING, 1);
        s.reloaded(|s| s.reload("t", "", &routes));
        s.wait("conf=[t1]", 3);
        s.wait(WARNING, 2);
    }
}

/// `veil -t` の結果（成功と、標準出力・標準エラー）
fn veil_test(path: &Path) -> (bool, String) {
    let out = Command::new(veil_bin())
        .arg("-t")
        .arg("-c")
        .arg(path)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// 使い回さないインスタンスの枠を `slots` にする
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn with_slots(config: String, slots: u32) -> String {
    config.replace(
        "[wasm]\nenabled = true\n",
        &format!(
            "[wasm]\nenabled = true\n[wasm.defaults.pooling]\ntotal_memories = {slots}\n\
             total_tables = {slots}\n"
        ),
    )
}

/// B-1107: エンジン 1 つ分が収まる構成は、起動して警告する。作り直すリロードは作る前に断る（前の設定のまま）。小さい構成へ
/// 直すリロードは通る
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn b1107_a_large_pool_starts_and_refuses_only_the_rebuild() {
    let routes = [("a", "m", "a")];
    let more = [("a", "m", "a"), ("c", "m", "c")];
    let s = Site::start_as("a", "", &routes, |c| with_slots(c, 17_000));
    s.wait("a reload that rebuilds the WASM engine holds", 1);
    s.wait("conf=[a]", 1 + WORKERS);
    s.reload_as("a", "", &more, |c| with_slots(c, 17_000));
    s.wait("Keeping previous configuration", 1);
    s.wait("instances of the WASM engines still loaded", 1);
    s.wait("conf=[c]", 0);
    assert_eq!(s.body(Proto::H1, "a"), "1");
    s.reloaded(|s| s.reload_as("a", "", &more, |c| with_slots(c, 8)));
    s.wait("conf=[c]", 1 + WORKERS);
}

/// 要求を続けるだけのモジュール（要求の間、エンジンを持つ）
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const CONTINUES: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_context_create") (param i32 i32)))"#;

/// 間隔の長いヘルスチェック（`hc`）がある構成で、前のエンジンを処理中の要求が持つ間の作り直しは、生きている全部を数えて、収まらなければ作る前に断る。要求が終われば通る
/// （B-1107）。起動のエンジンも、持つ要求が無くなれば数から外れる
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn b1107_an_engine_held_by_a_request_counts_in_the_next_reload() {
    // 起動の構成は約 75 TiB の番地を予約する。小さい構成へのリロードの後、約 55 TiB の構成へ戻すリロードは、起動のエンジンが
    // 残る間は、合計が 128 TiB を超える（起動のエンジンが落ちれば収まる）。番地は実行ファイルの前後に分かれるので、1 つの
    // 予約がそれぞれの隙間に収まる大きさにする
    const BIG: u32 = 19_000;
    const AFTER: u32 = 14_000;
    // 理由付き allow: 試験の中の読み（データプレーン外）
    #[allow(clippy::disallowed_methods)]
    let max_map_count = std::fs::read_to_string("/proc/sys/vm/max_map_count")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    // 写像の上限が小さい環境では、番地より先に写像の検査が断るので、この試験の形にならない
    if max_map_count.is_some_and(|n| n < 400_000) {
        eprintln!("vm.max_map_count is too small for this test; skipping");
        return;
    }
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = upstream.local_addr().unwrap().port();
    let (arrived, at_upstream) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = upstream.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8];
        while !head.ends_with(b"\r\n\r\n") {
            std::io::Read::read_exact(&mut conn, &mut byte).unwrap();
            head.push(byte[0]);
        }
        arrived.send(()).unwrap();
        released.recv().unwrap();
        std::io::Write::write_all(
            &mut conn,
            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
        )
        .unwrap();
    });
    let modules = tempfile::tempdir().unwrap();
    let wat = modules.path().join("c.wat");
    std::fs::write(&wat, CONTINUES).unwrap();
    let add_slow = |c: String| {
        c + &format!(
            "\n[[wasm.modules]]\nname = \"c\"\npath = \"{}\"\n\
             \n[[route]]\nmodules = [\"c\"]\n[route.conditions]\npath = \"/slow\"\n\
             [route.action]\ntype = \"Proxy\"\nurl = \"http://127.0.0.1:{port}/\"\n\
             \n[upstreams.hc]\nservers = [\"http://127.0.0.1:1\"]\n[upstreams.hc.health_check]\n\
             interval_secs = 3600\ntimeout_secs = 1\n",
            tp(&wat)
        )
    };
    let edit = |c: String| add_slow(with_slots(c, BIG));
    let small = |c: String| add_slow(with_slots(c, 8));
    let after = |c: String| add_slow(with_slots(c, AFTER));
    let routes = [("a", "m", "a")];
    let s = Site::start_as("a", "", &routes, edit);
    let clear = s.ports.clear;
    let held = std::thread::spawn(move || {
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", clear)).unwrap();
        conn.set_read_timeout(Some(WASM_STARTUP)).unwrap();
        std::io::Write::write_all(
            &mut conn,
            b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut conn, &mut raw).unwrap();
        String::from_utf8_lossy(&raw).into_owned()
    });
    at_upstream
        .recv_timeout(WASM_STARTUP)
        .unwrap_or_else(|_| panic!("the request did not reach the upstream\n{}", s.veil.log()));
    // 1 回目: 起動のエンジン（要求が持つ）と小さい新しいエンジンは収まる
    let second = [("a", "m", "a"), ("c", "m", "c")];
    s.reloaded(|s| s.reload_as("a", "", &second, small));
    // 2 回目: 要求が持つ起動のエンジン + 動いている小さいエンジン + 新しいエンジン
    let third = [("a", "m", "a"), ("d", "m", "d")];
    s.reload_as("a", "", &third, after);
    s.wait("Keeping previous configuration", 1);
    s.wait("instances of the WASM engines still loaded", 1);
    s.wait("conf=[d]", 0);
    release.send(()).unwrap();
    server.join().unwrap();
    let response = held.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    // 前のエンジンは、次のアイドル点（1 秒ごと）で落ちる
    const DONE: &str = "Configuration reloaded successfully";
    let before = s.lines(DONE);
    wait_until(WASM_STARTUP, || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        s.reload_as("a", "", &third, after);
        wait_until(std::time::Duration::from_secs(10), || {
            s.lines(DONE) > before
        })
    });
    assert!(s.lines(DONE) > before, "{}", s.veil.log());
}

/// 起動の警告とリロードの拒否に使う、多めの見積もりの「プール以外の写像」は、動いている veil の実際の写像より少なくない
/// （`resident_set::other_mappings_max` と合わせる: 固定 512 と、要求の段のスレッド 1 本ごとに 32）
#[cfg(target_os = "linux")]
#[test]
fn b1107_the_rest_of_the_process_stays_under_the_estimate() {
    for threads in [1usize, 32] {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let (cert, key) = write_self_signed(dir.path());
        let config = listeners_toml(ports, &cert, &key)
            .replace("threads = 1", &format!("threads = {threads}"))
            + "\n[[route]]\n[route.conditions]\npath = \"/a\"\n[route.action]\n\
               type = \"Respond\"\nbody = \"ok\"\n";
        let veil = spawn_config(dir.path(), ports, &config);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for i in 0..20 {
                        let proto = all_protos()[i % all_protos().len()];
                        assert_eq!(fetch(proto, ports, "GET", "/a", &[], b"").status, 200);
                    }
                });
            }
        });
        // 理由付き allow: 試験の中の読み（データプレーン外）
        #[allow(clippy::disallowed_methods)]
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", veil.pid()))
            .expect("maps")
            .lines()
            .count();
        let estimate = 512 + 32 * WORKERS * threads;
        println!("threads = {threads}: {maps} mappings, estimate {estimate}");
        assert!(
            maps <= estimate,
            "threads = {threads}: {maps} mappings are more than the estimate {estimate}\n{}",
            veil.log()
        );
    }
}

/// ポート `port` で待ち受ける `[[l4]]` のリスナー `db`（モジュール `n` を、設定の上書き `over` で通す）を足す
#[cfg(all(unix, feature = "l4-proxy"))]
fn with_l4(config: String, port: u16, over: &str) -> String {
    format!(
        "{config}\n[[l4]]\nname = \"db\"\nlisten = \"127.0.0.1:{port}\"\nwasm_modules = [\"n\"]\n\
         module_configuration = {{ n = \"{over}\" }}\n[[l4.upstreams]]\naddr = \"127.0.0.1:1\"\n"
    )
}

/// ファイルの `[[l4]]` はリロードで使われないので、モジュールが断る値に変えてもリロードは通り、再起動が要ると警告する
/// （B-1182）。起動と `veil -t` はファイルの物を見る
#[cfg(all(unix, feature = "l4-proxy"))]
#[test]
fn b1182_a_changed_l4_filter_configuration_is_warned_and_not_checked_by_a_reload() {
    let port = free_port();
    let s = Site::start_as("a", "", &[("a", "m", "a")], |c| with_l4(c, port, "l"));
    s.wait("conf=[l]", 1);
    s.reloaded(|s| {
        s.reload_as("a", "", &[("a", "m", "a"), ("c", "m", "c")], |c| {
            with_l4(c, port, "x-secret")
        })
    });
    s.wait("conf=[c]", 1 + WORKERS);
    s.wait("Listener settings changed (l4)", 1);
    // 検査したのは、動いている設定
    s.wait("conf=[l]", 2);
    assert!(!s.veil.log().contains("secret"), "{}", s.veil.log());
    let (ok, text) = veil_test(&s.dir.path().join("config.toml"));
    assert!(
        !ok && text.contains("the module_configuration of the [[l4]] listener \"db\""),
        "{text}"
    );
}

/// リロードは、動いている `[[l4]]` の設定を新しいモジュールで検査する（ファイルの `[[l4]]` が新しい版に合わせてあっても）。
/// 断られれば前の設定のまま。`fail_open` は使う。動いているリスナーのモジュールを消すリロードも断る
#[cfg(all(unix, feature = "l4-proxy"))]
#[test]
fn f425_a_reload_checks_the_running_l4_listeners() {
    const ACCEPTS: &str = "(i32.ne (i32.load8_u (i32.const 1024)) (i32.const 120))";
    // 新しい版は `l` で始まる設定も断る
    let newer = MODULE.replace(
        ACCEPTS,
        &format!("(i32.and {ACCEPTS} (i32.ne (i32.load8_u (i32.const 1024)) (i32.const 108)))"),
    );
    assert_ne!(newer, MODULE);
    const RUNNING: &str = "the module_configuration of the running [[l4]] listener \"db\"";
    let routes = [("a", "m", "a")];
    for open in [false, true] {
        let port = free_port();
        // モジュール `n` の失敗の方針
        let policy = move |c: String| {
            let (head, n) = c.split_once("name = \"n\"").expect("the module n");
            let n = if open {
                n.replacen("fail_closed", "fail_open", 1)
            } else {
                n.to_string()
            };
            format!("{head}name = \"n\"{n}")
        };
        let s = Site::start_as("a", "", &routes, |c| with_l4(policy(c), port, "l"));
        s.wait("conf=[l]", 1);
        std::fs::write(s.dir.path().join("m.wat"), &newer).unwrap();
        let reload = |s: &Site| {
            s.reload_as("a", "", &routes, |c| with_l4(policy(c), port, "b"));
        };
        if open {
            s.reloaded(reload);
            s.wait(&format!("startup check failed with {RUNNING}"), 1);
        } else {
            reload(&s);
            s.wait("Keeping previous configuration", 1);
            s.wait(RUNNING, 1);
            assert_eq!(s.body(Proto::H1, "a"), "1");
        }
    }

    // `n` を消すと、動いているリスナーの接続がフィルタを通らなくなる
    let port = free_port();
    let s = Site::start_as("a", "", &routes, |c| with_l4(c, port, "l"));
    s.wait("conf=[l]", 1);
    s.reload_as("a", "", &routes, |c| {
        c.replace("name = \"n\"", "name = \"o\"")
    });
    s.wait("Keeping previous configuration", 1);
    s.wait(
        "uses the wasm module 'n', which the new [wasm] section does not define",
        1,
    );
}
