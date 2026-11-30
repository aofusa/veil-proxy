//! B-507: INET のリスナー（HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP と UDP）は、特権の降格の前に起動のスレッドが
//! bind する。bind の失敗は起動の失敗（終了コード 1）にする。
//!
//! - どこでも回る試験: 塞いだポートがあると起動が止まること（以前は残りのリスナーだけで動き続けるか、全部
//!   失敗しても終了コード 0 で終わった）と、起動のスレッドがワーカーの順に bind して渡す形での接続の集約の回帰。
//! - root で回る試験（Linux。名前が `privileged_` で始まる）: 1024 未満のポートと `drop_privileges_user` の
//!   組み合わせ。root でない、または 1024 未満のポートが特権でない環境（Docker の私的な netns は
//!   `net.ipv4.ip_unprivileged_port_start = 0`）では確かめられないので飛ばす。`VEIL_E2E_REQUIRE_ROOT=1` のときは
//!   飛ばさずに失敗させる（飛ばしたまま合格に見せない。nightly の段はこれで回す）。

// 理由付き allow: テストのクライアントは同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::*;
use std::time::Duration;

/// veil が自分で終わるのを待ち、終了コード 1 と `needle` を含む bind のエラーの行を確かめる
fn assert_startup_stops(mut veil: VeilProcess, needle: &str) {
    let status = veil.wait_exit(Duration::from_secs(30));
    let log = veil.log();
    let status = status.unwrap_or_else(|| panic!("veil kept running after a bind failure:\n{log}"));
    assert_eq!(status.code(), Some(1), "exit status {status:?}:\n{log}");
    let line = log
        .lines()
        .find(|l| l.contains("Bind error on"))
        .unwrap_or_else(|| panic!("no bind error line:\n{log}"));
    assert!(
        line.contains(needle),
        "bind error line {line:?} lacks {needle:?}"
    );
}

/// HTTP の TCP: 2 つのリスナーの片方のポートが塞がっていたら、もう片方だけで動き続けずに終了コード 1 で止まる。
#[test]
fn b507_tcp_bind_failure_stops_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let tls_port = free_port();
    let taken = free_port();
    // SO_REUSEPORT を付けずに塞ぐ（veil の SO_REUSEPORT の bind は「使用中」になる）
    let _holder = std::net::TcpListener::bind(("127.0.0.1", taken)).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{taken}"
enable_secure_redirect = false
threads = 2
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert_startup_stops(veil, &format!("127.0.0.1:{taken}"));
    // 塞がっていない方のリスナーも残っていない（プロセスごと終わっている）
    assert!(
        connect_local(tls_port, Duration::from_millis(500)).is_err(),
        "the TLS listener is still accepting"
    );
}

/// HTTP/3 の UDP: TCP は開けても UDP のポートが塞がっていたら起動が止まる（以前は HTTP/3 無しで動き続けた）。
#[cfg(feature = "http3")]
#[test]
fn b507_http3_udp_bind_failure_stops_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let port = free_port();
    let _holder = std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{port}"
threads = 2
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert_startup_stops(veil, "HTTP/3");
    assert!(
        connect_local(port, Duration::from_millis(500)).is_err(),
        "the TCP listener is still accepting"
    );
}

/// `[[l4]]` の TCP・UDP: ポートが塞がっていたら起動が止まる（以前は L4 のスレッドがログを出すだけだった）。
#[cfg(feature = "l4-proxy")]
#[test]
fn b507_l4_bind_failure_stops_startup() {
    for protocol in ["tcp", "udp"] {
        let dir = tempfile::tempdir().unwrap();
        let http_port = free_port();
        let taken = free_port();
        let _tcp_holder;
        let _udp_holder;
        if protocol == "tcp" {
            _tcp_holder = std::net::TcpListener::bind(("127.0.0.1", taken)).unwrap();
        } else {
            _udp_holder = std::net::UdpSocket::bind(("127.0.0.1", taken)).unwrap();
        }
        let upstream = free_port();
        let config = format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{http_port}"
enable_secure_redirect = false
threads = 2

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"

[[l4]]
name = "taken"
listen = "127.0.0.1:{taken}"
protocol = "{protocol}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{upstream}"
"#
        );
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, config).unwrap();
        let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
        assert_startup_stops(veil, "L4 listener \"taken\"");
        assert!(
            connect_local(http_port, Duration::from_millis(500)).is_err(),
            "the HTTP listener is still accepting ({protocol})"
        );
    }
}

/// 接続の集約（F-303）の回帰: 起動のスレッドがワーカーの順に bind したグループへ振り分けを付け、全部の接続が
/// 応答を受ける（以前は各ワーカーが順番を待って自分で bind していた）。
#[cfg(target_os = "linux")]
#[test]
fn b507_prebound_group_still_concentrates_connections() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 4

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    // 送信元のポートが変わるたびに 4 タプルのハッシュが変わり、グループの 4 本へ散る
    for i in 0..64 {
        let resp =
            http1_get(port, "/").unwrap_or_else(|e| panic!("request {i}: {e}\n{}", veil.log()));
        assert_eq!(resp.status, 200, "request {i}");
    }
    let log = veil.log();
    assert!(
        log.contains("connections are concentrated"),
        "the steering program was not attached to the listener group:\n{log}"
    );
    for worker in 0..4 {
        assert!(
            log.contains(&format!("{worker}] Worker started")),
            "worker {worker} did not start:\n{log}"
        );
    }
    assert!(!log.contains("Bind error"), "{log}");
}

// ===================== root で回る試験（Linux） =====================

/// root の試験の前提を確かめる。満たさなければ理由を返す
#[cfg(target_os = "linux")]
fn privileged_precondition(ports: &[u16]) -> Result<(), String> {
    // SAFETY: 引数の無い読み取りだけの呼び出し
    if unsafe { libc::geteuid() } != 0 {
        return Err("not running as root".into());
    }
    let start = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start")
        .map_err(|e| format!("cannot read ip_unprivileged_port_start: {e}"))?;
    let start: u32 = start
        .trim()
        .parse()
        .map_err(|e| format!("ip_unprivileged_port_start: {e}"))?;
    let lowest = ports.iter().copied().min().unwrap_or(0) as u32;
    if start <= lowest {
        return Err(format!(
            "ports from {start} are unprivileged in this network namespace \
             (use a new network namespace or --sysctl net.ipv4.ip_unprivileged_port_start=1024)"
        ));
    }
    for port in ports {
        std::net::TcpListener::bind(("127.0.0.1", *port))
            .map_err(|e| format!("TCP port {port} is not free: {e}"))?;
        std::net::UdpSocket::bind(("127.0.0.1", *port))
            .map_err(|e| format!("UDP port {port} is not free: {e}"))?;
    }
    Ok(())
}

/// 前提を満たさないとき: 既定では飛ばし（false）、`VEIL_E2E_REQUIRE_ROOT=1` なら失敗させる
#[cfg(target_os = "linux")]
fn privileged_ready(ports: &[u16]) -> bool {
    match privileged_precondition(ports) {
        Ok(()) => true,
        Err(reason) => {
            if std::env::var("VEIL_E2E_REQUIRE_ROOT").as_deref() == Ok("1") {
                panic!("VEIL_E2E_REQUIRE_ROOT=1 but the privileged test cannot run: {reason}");
            }
            eprintln!("skipped: {reason}");
            false
        }
    }
}

/// `/proc/<pid>/status` の `key:` の行の値（空白区切り）
#[cfg(target_os = "linux")]
fn proc_status(pid: i32, key: &str) -> Vec<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(':')))
        .unwrap_or_else(|| panic!("no {key} in /proc/{pid}/status"))
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// `/proc/net/tcp`・`/proc/net/udp` から、`127.0.0.1:port` で待ち受けているソケットの持ち主の uid を集める
/// （TCP は LISTEN のものだけ。確立済み・TIME_WAIT の接続のソケットも同じローカルのアドレスで並ぶ）
#[cfg(target_os = "linux")]
fn socket_owner_uids(table: &str, port: u16) -> Vec<u32> {
    let want = format!("0100007F:{port:04X}");
    std::fs::read_to_string(format!("/proc/net/{table}"))
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // sl local_address rem_address st tx_queue:rx_queue tr:tm->when retrnsmt uid ...
            let listening = table != "tcp" || f.get(3) == Some(&"0A");
            (f.get(1) == Some(&want.as_str()) && listening).then(|| f[7].parse().unwrap())
        })
        .collect()
}

/// HTTPS（HTTP/1.1・h2）・平文・HTTP/3・`[[l4]]` の TCP と UDP を全部持つ veil を起動し、全部が応答することを確かめて
/// プロセスを返す。`security` は `[security]` に足す行。root の試験（1024 未満のポートと降格）と、root の要らない
/// 試験（空いている高いポート）が同じ手順を通る。
#[cfg(all(feature = "http3", feature = "l4-proxy"))]
fn spawn_with_every_listener_kind(https: u16, http: u16, l4: u16, security: &str) -> VeilProcess {
    use std::io::{Read, Write};
    // L4 の TCP の上流（1 接続を受けて 4 バイトを返す）と UDP の上流（届いたデータグラムをそのまま返す）
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut c in echo.incoming().flatten() {
            let mut buf = [0u8; 4];
            if c.read_exact(&mut buf).is_ok() {
                let _ = c.write_all(&buf);
            }
        }
    });
    let udp_echo = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_echo_port = udp_echo.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        while let Ok((n, peer)) = udp_echo.recv_from(&mut buf) {
            let _ = udp_echo.send_to(&buf[..n], peer);
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{https}"
listen_cleartext = "127.0.0.1:{http}"
enable_secure_redirect = false
http2_enabled = true
threads = 3
[security]
{security}
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"

[[l4]]
name = "tcp-low"
listen = "127.0.0.1:{l4}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo_port}"

[[l4]]
name = "udp-low"
listen = "127.0.0.1:{l4}"
protocol = "udp"
  [[l4.upstreams]]
  addr = "127.0.0.1:{udp_echo_port}"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(http, Duration::from_secs(30))
            && wait_for_port(https, Duration::from_secs(30))
            && wait_for_port(l4, Duration::from_secs(30)),
        "{}",
        veil.log()
    );

    // 平文・HTTPS（HTTP/1.1 と、ALPN で h2 が選ばれること）・HTTP/3
    assert_eq!(http1_get(http, "/").unwrap().status, 200, "{}", veil.log());
    let (alpn, resp) = tls_alpn_get(https, &[b"http/1.1"], "/").unwrap();
    assert_eq!(
        alpn.as_deref(),
        Some(b"http/1.1".as_slice()),
        "{}",
        veil.log()
    );
    assert_eq!(resp.unwrap().status, 200);
    let (alpn, _) = tls_alpn_get(https, &[b"h2", b"http/1.1"], "/").unwrap();
    assert_eq!(alpn.as_deref(), Some(b"h2".as_slice()));
    assert_eq!(h3_get_status(https, "/"), Ok(200), "{}", veil.log());

    // `[[l4]]` の TCP と UDP
    let mut c = connect_local(l4, Duration::from_secs(5)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    c.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    u.send_to(b"pong", ("127.0.0.1", l4)).unwrap();
    let mut got = [0u8; 16];
    let (n, _) = u
        .recv_from(&mut got)
        .unwrap_or_else(|e| panic!("{e}\n{}", veil.log()));
    assert_eq!(&got[..n], b"pong");

    let log = veil.log();
    assert!(!log.contains("Bind error"), "{log}");
    // 設定の置き場所（tempdir）は起動の後は要らない
    drop(dir);
    veil
}

/// 起動のスレッドが bind して渡したリスナーで、全部の種類（HTTPS・平文・HTTP/3・`[[l4]]` の TCP と UDP）が応答する
/// （root の要らない確かめ。下の root の試験と同じ手順を、空いている高いポートで通す）。
#[cfg(all(feature = "http3", feature = "l4-proxy"))]
#[test]
fn b507_every_listener_kind_serves_on_prebound_sockets() {
    let (https, http, l4) = (free_port(), free_port(), free_port());
    let veil = spawn_with_every_listener_kind(https, http, l4, "");
    // root の試験が使う /proc の読み方を、ここでも通しておく（降格しないので、どれも起動した利用者のまま）
    #[cfg(target_os = "linux")]
    {
        // SAFETY: 引数の無い読み取りだけの呼び出し
        let me = unsafe { libc::getuid() };
        assert_eq!(proc_status(veil.pid(), "Uid"), vec![me.to_string(); 4]);
        for (table, port, at_least) in [
            ("tcp", http, 3),
            ("tcp", https, 3),
            ("tcp", l4, 3),
            ("udp", https, 3),
            ("udp", l4, 1),
        ] {
            let owners = socket_owner_uids(table, port);
            assert!(
                owners.len() >= at_least && owners.iter().all(|uid| *uid == me),
                "{table} port {port}: socket owners {owners:?}"
            );
        }
    }
    drop(veil);
}

/// root で起動して `drop_privileges_user` で降格する構成で、1024 未満の TCP・UDP（HTTPS・平文・HTTP/3・`[[l4]]`）を
/// 開けて応答し、降格の後のプロセスに capability が残っていない。
#[cfg(all(target_os = "linux", feature = "http3", feature = "l4-proxy"))]
#[test]
fn privileged_ports_are_bound_before_privileges_are_dropped() {
    const HTTPS: u16 = 443;
    const HTTP: u16 = 80;
    const L4: u16 = 853;
    if !privileged_ready(&[HTTP, HTTPS, L4]) {
        return;
    }
    let veil = spawn_with_every_listener_kind(HTTPS, HTTP, L4, "drop_privileges_user = \"nobody\"");

    // 降格している（実・実効・保存・ファイルシステムの uid が全部 nobody）。capability は残っていない
    let pid = veil.pid();
    let nobody = {
        let name = std::ffi::CString::new("nobody").unwrap();
        // SAFETY: 有効な C 文字列を渡す。戻り値は null を確かめてから読む
        let pw = unsafe { libc::getpwnam(name.as_ptr()) };
        assert!(!pw.is_null(), "no user named nobody");
        // SAFETY: null でないことを確かめた
        unsafe { (*pw).pw_uid }
    };
    let uids = proc_status(pid, "Uid");
    assert_eq!(uids, vec![nobody.to_string(); 4], "{}", veil.log());
    for key in ["CapPrm", "CapEff"] {
        let caps = proc_status(pid, key);
        assert_eq!(caps, ["0000000000000000"], "{key} after the privilege drop");
    }
    // リスナーのソケットの持ち主は降格の前の利用者（root）。降格後の利用者の別のプロセスは同じ reuseport の
    // グループへ入れない
    for (table, port, at_least) in [
        ("tcp", HTTP, 3),
        ("tcp", HTTPS, 3),
        ("tcp", L4, 3),
        ("udp", HTTPS, 3),
        ("udp", L4, 1),
    ] {
        let owners = socket_owner_uids(table, port);
        assert!(
            owners.len() >= at_least && owners.iter().all(|uid| *uid == 0),
            "{table} port {port}: socket owners {owners:?}"
        );
    }
    let log = veil.log();
    assert!(log.contains("Dropped user privileges to 'nobody'"), "{log}");
}

/// root で起動して降格する構成でも、bind の失敗は終了コード 1 になる（降格の前に確かめるので、降格に進まない）。
#[cfg(target_os = "linux")]
#[test]
fn privileged_bind_failure_stops_before_the_privilege_drop() {
    const HTTP: u16 = 80;
    if !privileged_ready(&[HTTP]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let _holder = std::net::TcpListener::bind(("127.0.0.1", HTTP)).unwrap();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{HTTP}"
enable_secure_redirect = false
threads = 2
[security]
drop_privileges_user = "nobody"

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    let status = veil.wait_exit(Duration::from_secs(30));
    let log = veil.log();
    assert_eq!(status.and_then(|s| s.code()), Some(1), "{log}");
    assert!(log.contains("Bind error on listener"), "{log}");
    assert!(!log.contains("Dropped user privileges"), "{log}");
}

// ===================== B-512: サンドボックスの名前空間 =====================

/// 平文のリスナー 1 つに `[security]` の行を足した設定を書く
fn sandbox_config(dir: &std::path::Path, port: u16, security: &str) -> std::path::PathBuf {
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 2
[security]
{security}

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    );
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    cfg_path
}

/// 働かない名前空間の設定（`sandbox_unshare_user`・`sandbox_unshare_pid`）は、`veil -t` でも起動でも設定の誤りに
/// なる（以前は検証を通り、起動の途中で的外れなヒントの付いた EINVAL や、スレッドを作れない panic になった）。
#[cfg(target_os = "linux")]
#[test]
fn b512_unsupported_namespaces_are_configuration_errors() {
    for key in ["sandbox_unshare_user", "sandbox_unshare_pid"] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = sandbox_config(
            dir.path(),
            free_port(),
            &format!("enable_sandbox = true\n{key} = true"),
        );
        let out = std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(1), "{key}: {text}");
        assert!(
            text.contains(&format!("[security] {key} = true is not supported")),
            "{key}: {text}"
        );
        // 起動も同じ理由で終了コード 1
        let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
        let status = veil.wait_exit(Duration::from_secs(30));
        let log = veil.log();
        assert_eq!(status.and_then(|s| s.code()), Some(1), "{key}: {log}");
        assert!(log.contains("is not supported"), "{key}: {log}");
    }
}

/// 名前空間を作れないとき（root でも CAP_SYS_ADMIN でもない）は、ログの初期化の前でも理由を標準エラーに出して
/// 終了コード 1 で止まる。`allow_security_failures = true` なら、名前空間・マウント無しで動き続ける。
#[cfg(target_os = "linux")]
#[test]
fn b512_namespace_failure_is_reported_before_logging_starts() {
    // SAFETY: 引数の無い読み取りだけの呼び出し
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: running as root (unshare would succeed)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let cfg = sandbox_config(dir.path(), port, "enable_sandbox = true");
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    let status = veil.wait_exit(Duration::from_secs(30));
    let log = veil.log();
    assert_eq!(status.and_then(|s| s.code()), Some(1), "{log}");
    assert!(
        log.contains("veil: failed to create the sandbox namespaces")
            && log.contains("needs root or CAP_SYS_ADMIN"),
        "{log}"
    );

    let cfg = sandbox_config(
        dir.path(),
        port,
        "enable_sandbox = true\nallow_security_failures = true",
    );
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    assert_eq!(http1_get(port, "/").unwrap().status, 200);
    let log = veil.log();
    assert!(
        log.contains("continuing without namespaces, mounts and hostname"),
        "{log}"
    );
    // 作れなかった名前空間に対して、マウント・ホスト名を適用していない
    assert!(
        !log.contains("Sandbox restrictions applied successfully"),
        "{log}"
    );
}

/// `/proc/<pid>/task/<tid>/ns/<kind>` の指す先を全スレッドぶん集める
#[cfg(target_os = "linux")]
fn thread_namespaces(pid: i32, kind: &str) -> Vec<String> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .map(|e| {
            let link = e.unwrap().path().join("ns").join(kind);
            std::fs::read_link(&link)
                .unwrap_or_else(|e| panic!("{}: {e}", link.display()))
                .display()
                .to_string()
        })
        .collect()
}

/// root で `enable_sandbox = true`（既定の mount・UTS・IPC）と降格を組み合わせて起動すると、veil の全部の
/// スレッド（ログ・シグナル・リロード等の、ワーカーより先に作られるスレッドも含む）が同じ新しい名前空間に入る。
/// 以前は名前空間をスレッドの後に作っていて、先に作ったスレッドは元の名前空間に残っていた。
#[cfg(target_os = "linux")]
#[test]
fn privileged_sandbox_namespaces_cover_every_thread() {
    const PORT: u16 = 80;
    if !privileged_ready(&[PORT]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = sandbox_config(
        dir.path(),
        PORT,
        "enable_sandbox = true\ndrop_privileges_user = \"nobody\"",
    );
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(PORT, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    assert_eq!(http1_get(PORT, "/").unwrap().status, 200, "{}", veil.log());

    let pid = veil.pid();
    for kind in ["mnt", "uts", "ipc"] {
        let ours = std::fs::read_link(format!("/proc/self/ns/{kind}"))
            .unwrap()
            .display()
            .to_string();
        let theirs = thread_namespaces(pid, kind);
        assert!(theirs.len() >= 4, "{kind}: only {} threads", theirs.len());
        assert!(
            theirs.iter().all(|ns| *ns == theirs[0]),
            "{kind}: threads are in different namespaces: {theirs:?}"
        );
        assert_ne!(
            theirs[0], ours,
            "{kind}: veil is still in the namespace of the test"
        );
    }
    // ネットワークの名前空間は既定では分けない（試験のプロセスと同じ）
    let net = thread_namespaces(pid, "net");
    let ours = std::fs::read_link("/proc/self/ns/net")
        .unwrap()
        .display()
        .to_string();
    assert!(net.iter().all(|ns| *ns == ours), "net: {net:?}");

    let log = veil.log();
    assert!(
        log.contains("Sandbox: namespaces created before any other thread started"),
        "{log}"
    );
    assert!(
        log.contains("Sandbox restrictions applied successfully"),
        "{log}"
    );
    assert_eq!(proc_status(pid, "CapEff"), ["0000000000000000"]);
}
