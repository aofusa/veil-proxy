//! F-425: `instance_reuse = true` のモジュールは、起動とリロードの後、要求を待たずに各ワーカーでインスタンスを作る。起動の検査は
//! ルートの `module_configuration` も見る（B-986）。使い回さないモジュールの root への届かないコールバックは警告する。リロードで
//! 番地の空間に収まらなくなる枠は断る（B-1107）。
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
        let c = config(self.dir.path(), self.ports, base, extra, routes);
        std::fs::write(self.dir.path().join("config.toml"), c).unwrap();
        self.veil.sighup();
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
        let out = Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&path)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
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
    // B-1107: リロードで番地の空間に収まらない枠
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    for (slots, fits) in [(20_000, false), (8, true)] {
        let c = config(dir.path(), Ports::alloc(), "a", "", &bad[..1]).replace(
            "[wasm]\nenabled = true\n",
            &format!(
                "[wasm]\nenabled = true\n[wasm.defaults.pooling]\ntotal_memories = {slots}\n\
                 total_tables = {slots}\n"
            ),
        );
        let (ok, text) = test(c);
        assert_eq!(ok, fits, "{text}");
        assert_eq!(text.contains("lower total_memories"), !fits, "{text}");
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

/// 使い回さないモジュールが起動の間に周期を頼むと、起動とリロードのたびに 1 行の警告が出る（ルートごとの設定が 2 つ頼んでも 1 行）。
/// 使い回すモジュールには出ない
#[test]
fn f425_an_unreachable_tick_is_reported_once_per_load() {
    const WARNING: &str = "sets a tick period (proxy_on_tick)";
    let routes = [("a", "m", "t"), ("b", "n", "t1"), ("c", "n", "t2")];
    let s = Site::start("t", "", &routes);
    // 警告は、ワーカーがインスタンスを作るより前に出ている
    s.wait("conf=[t]", 1 + WORKERS);
    s.wait(WARNING, 1);
    s.wait("[wasm:n] the module sets a tick period", 1);
    #[cfg(unix)]
    {
        s.reload("t", "", &routes);
        s.wait("conf=[t]", 2 * (1 + WORKERS));
        s.wait(WARNING, 2);
    }
}
