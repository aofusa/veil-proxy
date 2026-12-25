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
        connect_once(tls_port, Duration::from_millis(500)).is_err(),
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
        connect_once(port, Duration::from_millis(500)).is_err(),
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
            connect_once(http_port, Duration::from_millis(500)).is_err(),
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
#[cfg(all(target_os = "linux", feature = "http3", feature = "l4-proxy"))]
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
    let incoming = incoming_until_test_end(echo);
    std::thread::spawn(move || {
        for mut c in incoming.flatten() {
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

/// 平文のリスナー 1 つに `[security]` の行を足した設定を書く（使う試験はどれも Linux だけ）
#[cfg(target_os = "linux")]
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

/// B-663: root で起動して降格する構成で、ACME の準備が root で作った置き場所・仮の証明書と鍵を、起動をやめるとき
/// （ここでは VDS の最初のスナップショットの待ちの間の SIGTERM）にも降格先の持ち物にする。以前は降格の直前にしか
/// 渡さず、root の持ち物のまま残って、次の起動の発行が書けなかった。
#[cfg(all(target_os = "linux", feature = "acme", feature = "vds"))]
#[test]
fn privileged_acme_files_are_handed_over_when_the_start_is_abandoned() {
    use std::os::unix::fs::MetadataExt;
    if !privileged_ready(&[]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = tp(dir.path());
    let (tls, clear, challenge, cp) = (free_port(), free_port(), free_port(), free_port());
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[tls]
cert_path = "{d}/tls/cert.pem"
key_path = "{d}/tls/key.pem"
ktls_enabled = false
[acme]
enabled = true
domains = ["veil.localhost"]
accept_terms_of_service = true
directory_url = "https://127.0.0.1:1/dir"
storage_dir = "{d}/acme"
challenge_listen = "127.0.0.1:{challenge}"
[security]
drop_privileges_user = "nobody"
[vds]
enabled = true
server = "http://127.0.0.1:{cp}"
node_id = "e2e"
initial_fetch_timeout_ms = 60000
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_until(Duration::from_secs(60), || veil
            .log()
            .contains("waiting up to")),
        "veil did not start waiting for the initial snapshot\n{}",
        veil.log()
    );
    // SAFETY: 自分が起動した子プロセス（まだ回収していない）へシグナルを送るだけ
    unsafe {
        libc::kill(veil.pid(), libc::SIGTERM);
    }
    let status = veil.wait_exit(Duration::from_secs(30));
    let log = veil.log();
    assert_eq!(status.and_then(|s| s.code()), Some(0), "{log}");
    assert!(!log.contains("Dropped user privileges"), "{log}");
    let nobody = {
        let name = std::ffi::CString::new("nobody").unwrap();
        // SAFETY: 有効な C 文字列を渡す。戻り値は null を確かめてから読む
        let pw = unsafe { libc::getpwnam(name.as_ptr()) };
        assert!(!pw.is_null(), "no user named nobody");
        // SAFETY: null でないことを確かめた
        unsafe { (*pw).pw_uid }
    };
    for p in [
        "acme",
        "acme/placeholder",
        "tls",
        "tls/cert.pem",
        "tls/key.pem",
    ] {
        let m = std::fs::symlink_metadata(dir.path().join(p))
            .unwrap_or_else(|e| panic!("{p}: {e}\n{log}"));
        assert_eq!(
            m.uid(),
            nobody,
            "{p} is still owned by uid {}\n{log}",
            m.uid()
        );
    }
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

// ===================== B-514: Landlock の外に残るスレッド =====================

/// 各スレッドの名前（`comm`。15 文字まで）と `NoNewPrivs` の値
#[cfg(all(
    target_os = "linux",
    any(feature = "acme", feature = "wasm", feature = "vds")
))]
fn thread_no_new_privs(pid: i32) -> Vec<(String, String)> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .filter_map(|e| {
            let p = e.ok()?.path();
            let comm = std::fs::read_to_string(p.join("comm")).ok()?;
            let status = std::fs::read_to_string(p.join("status")).ok()?;
            let nnp = status
                .lines()
                .find_map(|l| l.strip_prefix("NoNewPrivs:"))?
                .trim()
                .to_string();
            Some((comm.trim().to_string(), nnp))
        })
        .collect()
}

/// seccomp を切って Landlock だけを有効にする `[security]`（`paths` を読み書きの許可に足す）。
///
/// この構成では、no_new_privs を持つのは Landlock を掛けたスレッドと、その後にそのスレッドが作ったスレッドだけ
/// なので（seccomp の TSYNC は全スレッドへ配る）、スレッドごとに Landlock の中か外かを `/proc` で見分けられる。
#[cfg(all(target_os = "linux", any(feature = "acme", feature = "wasm")))]
fn landlock_only_security(paths: &str) -> String {
    format!(
        r#"[security]
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "{paths}"]
landlock_write_paths = ["{paths}"]
"#
    )
}

/// Landlock の試験を確かめられないとき: 既定は理由を出して飛ばす。`VEIL_E2E_REQUIRE_LANDLOCK=1` なら失敗させる（Landlock の
/// 無い試験機が、何も確かめずに合格と報告しない。GitHub の nightly はこれで回す）
#[cfg(target_os = "linux")]
pub(crate) fn landlock_cannot_run(reason: &str) {
    if std::env::var("VEIL_E2E_REQUIRE_LANDLOCK").as_deref() == Ok("1") {
        panic!("VEIL_E2E_REQUIRE_LANDLOCK=1 but the Landlock test cannot run: {reason}");
    }
    eprintln!("skipped: {reason}");
}

/// カーネルが Landlock を持たない環境では確かめられない（起動が止まる）。そのときは理由を出して飛ばす
/// （`landlock_cannot_run`）。
///
/// INET の待ち受けはサンドボックスより前に bind されるので、ポートに繋がることは Landlock が掛かった証拠にならない
/// （Landlock が無いカーネルでは、繋がった直後に veil が止まる）。判定はログの行で行う（`info!` なので、
/// 呼び出す設定のログのレベルは info 以下にしておく）。
#[cfg(target_os = "linux")]
pub(crate) fn landlock_started(veil: &mut VeilProcess, port: u16) -> bool {
    landlock_started_within(veil, port, Duration::from_secs(30))
}

/// `landlock_started` の待ち時間を指定する版（Wasm のコンパイルが遅い debug ビルド用）
#[cfg(target_os = "linux")]
pub(crate) fn landlock_started_within(
    veil: &mut VeilProcess,
    port: u16,
    timeout: Duration,
) -> bool {
    const APPLIED: &str = "Landlock filesystem restrictions applied";
    const FAILED: &str = "Failed to apply security restrictions";
    wait_until(timeout, || {
        let log = veil.log();
        log.contains(APPLIED) || log.contains(FAILED)
    });
    let log = veil.log();
    if log.contains(FAILED) {
        landlock_cannot_run(&format!("Landlock is not available here\n{log}"));
        return false;
    }
    assert!(
        log.contains(APPLIED),
        "veil logged neither the Landlock result nor a failure:\n{log}"
    );
    assert!(
        wait_for_port(port, Duration::from_secs(30)),
        "veil does not listen on port {port}:\n{}",
        veil.log()
    );
    true
}

/// ACME の HTTP-01 の応答のスレッドは、サンドボックスを掛けた後に作られて Landlock を継ぐ（インターネットからの
/// 要求を読んで解析するスレッド）。以前は待ち受けの bind と一緒に、特権の降格・サンドボックスの前に作っていて、
/// Landlock の外にいた。F-345: CA と話す発行のスレッド（`veil-acme`）もサンドボックスの後に作り、さらにファイルを
/// 開けなくする。証明書と置き場所を読み書きする手伝いのスレッド（`veil-acme-files`）は外に置く。
#[cfg(all(target_os = "linux", feature = "acme"))]
#[test]
fn b514_acme_http01_responder_starts_inside_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let d = tp(dir.path());
    // 置き場所は Landlock の許可（`d` と既定の場所）の外に置く。アカウントの鍵を書けるのは、Landlock の外の手伝いの
    // スレッドだけになる（許可の下に置くと、発行のスレッドが書いたのか手伝いが書いたのかを見分けられない）
    let storage = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(storage.path()) {
        return;
    }
    let s = tp(storage.path());
    let (tls, clear, challenge) = (free_port(), free_port(), free_port());
    // 発行は届かない宛先へ試みて失敗し続ける（仮の証明書で動く）。応答のスレッドの置き場所だけを見る
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
threads = 2
[tls]
cert_path = "{d}/tls/cert.pem"
key_path = "{d}/tls/key.pem"
ktls_enabled = false
[acme]
enabled = true
domains = ["veil.localhost"]
accept_terms_of_service = true
directory_url = "https://127.0.0.1:1/dir"
storage_dir = "{s}/acme"
challenge_listen = "127.0.0.1:{challenge}"
{security}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        security = landlock_only_security(&d),
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    if !landlock_started(&mut veil, clear) {
        return;
    }
    assert_eq!(http1_get(clear, "/").unwrap().status, 200, "{}", veil.log());
    // 応答のスレッドが動いている（知らないトークンは 404）
    assert!(
        wait_until(Duration::from_secs(10), || {
            http1_get(challenge, "/.well-known/acme-challenge/none")
                .map(|r| r.status == 404)
                .unwrap_or(false)
        }),
        "the HTTP-01 responder does not answer\n{}",
        veil.log()
    );

    let threads = thread_no_new_privs(veil.pid());
    let of = |name: &str| -> Vec<&str> {
        threads
            .iter()
            .filter(|(comm, _)| comm == name)
            .map(|(_, nnp)| nnp.as_str())
            .collect()
    };
    // スレッドの名前は 15 文字で切られる（veil-acme-http01 → veil-acme-http0）
    assert_eq!(
        of("veil-acme-http0"),
        ["1"],
        "the HTTP-01 responder must be created after the sandbox: {threads:?}\n{}",
        veil.log()
    );
    // 手伝いのスレッドはサンドボックスの前に作る（no_new_privs がプロセス全体の値でないことの確かめにもなる）
    assert_eq!(of("veil-acme-files"), ["0"], "{threads:?}\n{}", veil.log());
    // F-345: 発行のスレッドはサンドボックスの後に作る（no_new_privs の 1 は、全体の Landlock を継いだことだけを示す）。
    // ファイルを開けなくしたことは、次のログの行と、単体試験 `security::landlock_f345_tests` が示す
    assert_eq!(of("veil-acme"), ["1"], "{threads:?}\n{}", veil.log());
    assert!(
        wait_until(Duration::from_secs(10), || veil.log().contains(
            "Landlock: the ACME issuance thread can no longer open, create, remove or rename files"
        )),
        "{}",
        veil.log()
    );
    // ファイルの仕事は手伝いが行う: 発行の試みは CA に繋がらずに失敗するが、その前にアカウントの鍵を置き場所へ書く。
    // 置き場所は全体の Landlock の許可の外なので、書けるのは Landlock の外の手伝いのスレッドだけ
    assert!(
        wait_until(Duration::from_secs(20), || {
            storage.path().join("acme/account.key").exists()
                && veil.log().contains("[ACME] issuance failed")
        }),
        "the ACME file thread did not write the account key\n{}",
        veil.log()
    );
    let log = veil.log();
    assert!(
        !log.lines().any(|l| l.contains("[ACME]")
            && (l.contains("Permission denied") || l.contains("the ACME file thread"))),
        "{log}"
    );
    assert!(
        veil.log()
            .contains("Security restrictions applied successfully"),
        "{}",
        veil.log()
    );
}

/// Proxy-Wasm のエポックを進めるスレッド（`veil-wasm-epoch`）は、設定の読み込みで、サンドボックスより前に作られる。
/// ファイルを使わないので、サンドボックスができたら自分に Landlock を掛ける。以前は外に残っていた。
#[cfg(all(target_os = "linux", feature = "wasm"))]
#[test]
fn b514_wasm_epoch_thread_restricts_itself() {
    const MODULE: &str = r#"
(module
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_log") (param i32))
  (func (export "proxy_on_delete") (param i32)))
"#;
    let dir = tempfile::tempdir().unwrap();
    let d = tp(dir.path());
    let wat = dir.path().join("noop.wat");
    std::fs::write(&wat, MODULE).unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 2
[wasm]
enabled = true
[[wasm.modules]]
name = "noop"
path = "{wat}"
{security}
[[route]]
modules = ["noop"]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        wat = tp(&wat),
        security = landlock_only_security(&d),
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    // debug ビルドの veil は Wasm のコンパイルに時間がかかる
    if !landlock_started_within(&mut veil, port, Duration::from_secs(90)) {
        return;
    }
    assert_eq!(http1_get(port, "/").unwrap().status, 200, "{}", veil.log());
    let pid = veil.pid();
    let epoch = || -> Vec<String> {
        thread_no_new_privs(pid)
            .into_iter()
            .filter(|(comm, _)| comm == "veil-wasm-epoch")
            .map(|(_, nnp)| nnp)
            .collect()
    };
    // 次にエポックを進めるとき（100ms ごと）に自分へ掛ける
    assert!(
        wait_until(Duration::from_secs(15), || {
            let e = epoch();
            !e.is_empty() && e.iter().all(|nnp| nnp == "1")
        }),
        "the Wasm epoch thread stays outside Landlock: {:?}\n{}",
        thread_no_new_privs(pid),
        veil.log()
    );
}

/// B-508: `token_file` の置き場所を `landlock_read_paths` に入れなくても、要求ごとの読み直しが効く。F-345 からは、
/// 読むのは手伝いのスレッド（`veil-vds-files`。サンドボックスの前に作るので Landlock の外）で、VDS のスレッド
/// （`veil-vds`）は自分からファイルを何も開けなくする。ワーカーは Landlock の中にいる（対照）。制御プレーンは 503 を
/// 返すだけの代役で、受け取った `Authorization` を記録する（veil は警告を出して間隔を空けて繰り返し、そのたびに
/// トークンを読み直す）
#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn b508_vds_token_file_is_reread_outside_landlock() {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    std::fs::create_dir(dir.path().join("vds")).unwrap();
    let token = dir.path().join("vds/token");
    std::fs::write(&token, "first-token").unwrap();

    // 代役の制御プレーン
    let stub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stub_port = stub.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&seen);
        // テストの終了でプロセスごと消えるので、止める手順は持たない
        let incoming = incoming_until_test_end(stub);
        std::thread::spawn(move || {
            for conn in incoming {
                let Ok(mut conn) = conn else { continue };
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head);
                for line in text.lines() {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            seen.lock().unwrap().push(value.trim().to_string());
                        }
                    }
                }
                let _ = conn.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
    }

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 2
[logging]
level = "info"
[vds]
enabled = true
transport = "rest"
server = "http://127.0.0.1:{stub_port}"
token_file = "{d}/vds/token"
retry_initial_ms = 100
retry_max_ms = 200
initial_fetch_timeout_ms = 0
[security]
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    if !landlock_started(&mut veil, port) {
        return;
    }
    let wait_for_token = |want: &str| {
        wait_until(Duration::from_secs(15), || {
            seen.lock().unwrap().iter().any(|a| a == want)
        })
    };
    // サンドボックスが掛かった後の要求だけを数える
    seen.lock().unwrap().clear();
    assert!(
        wait_for_token("Bearer first-token"),
        "the VDS thread did not send the token after Landlock was applied: {:?}\n{}",
        seen.lock().unwrap(),
        veil.log()
    );
    // 要求ごとに読み直す
    std::fs::write(&token, "second-token").unwrap();
    assert!(
        wait_for_token("Bearer second-token"),
        "the VDS thread did not re-read the token file: {:?}\n{}",
        seen.lock().unwrap(),
        veil.log()
    );

    let threads = thread_no_new_privs(veil.pid());
    let of = |name: &str| -> Vec<&str> {
        threads
            .iter()
            .filter(|(comm, _)| comm == name)
            .map(|(_, nnp)| nnp.as_str())
            .collect()
    };
    assert_eq!(
        of("veil-vds-files"),
        ["0"],
        "the VDS file thread must stay outside Landlock: {threads:?}\n{}",
        veil.log()
    );
    // F-345: 要求を送るスレッドはファイルを何も開けない（no_new_privs は Landlock を掛けたスレッドだけが持つ）
    assert_eq!(
        of("veil-vds"),
        ["1"],
        "the VDS thread must take file access away from itself: {threads:?}\n{}",
        veil.log()
    );
    assert!(
        // ワーカーは名前を付けていないので、実行ファイルの名前（`veil`）のまま
        threads
            .iter()
            .any(|(comm, nnp)| comm == "veil" && nnp == "1"),
        "no worker thread is inside Landlock, so the check proves nothing: {threads:?}"
    );
    assert!(
        !veil.log().contains("cannot read token_file"),
        "{}",
        veil.log()
    );
}

// ===================== F-345・B-657: VDS の通信のスレッドはファイルを開かない =====================

/// `/proc/<pid>/task/*/status` の `key` の値を、スレッドの名前（`comm`）と組にして集める
#[cfg(all(target_os = "linux", feature = "vds"))]
fn thread_status_field(pid: i32, key: &str) -> Vec<(String, String)> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .filter_map(|e| {
            let p = e.ok()?.path();
            let comm = std::fs::read_to_string(p.join("comm")).ok()?;
            let status = std::fs::read_to_string(p.join("status")).ok()?;
            let v = status
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
                .trim()
                .to_string();
            Some((comm.trim().to_string(), v))
        })
        .collect()
}

/// 一時ディレクトリが既定の許可の下（`/etc`・`/usr`・`/lib`・`/lib64`）なら、許可の外のファイルを作れないので飛ばす
/// （`landlock_cannot_run`。`VEIL_E2E_REQUIRE_LANDLOCK=1` なら失敗）。Landlock の自己完結型 E2E の全部がここを通る
#[cfg(target_os = "linux")]
pub(crate) fn temp_dir_outside_the_allowed_paths(dir: &std::path::Path) -> bool {
    for allowed in ["/etc", "/usr", "/lib", "/lib64"] {
        if dir.starts_with(allowed) {
            landlock_cannot_run(&format!(
                "the temporary directory {} is under the allowed path {allowed}",
                dir.display()
            ));
            return false;
        }
    }
    true
}

/// Kubernetes の Secret と同じ形のトークン（`token` → `..data/token`、`..data` → 版のディレクトリ）を置く・付け替える
#[cfg(all(target_os = "linux", feature = "vds"))]
fn switch_secret(dir: &std::path::Path, version: &str, token: &str) {
    let v = dir.join(version);
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("token"), token).unwrap();
    let tmp = dir.join("..data_tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(version, &tmp).unwrap();
    // 付け替えは rename で 1 度に（kubelet と同じ）
    std::fs::rename(&tmp, dir.join("..data")).unwrap();
    if std::fs::symlink_metadata(dir.join("token")).is_err() {
        std::os::unix::fs::symlink("..data/token", dir.join("token")).unwrap();
    }
}

/// F-345: Landlock を掛ける設定で、VDS（`transport`）の通信のスレッドは、サンドボックスができたらファイルを何も
/// 開けなくする。`token_file`（Kubernetes の Secret の `..data` の付け替え）の読み直しとスナップショットの適用は、
/// Landlock の外の手伝いのスレッドが行うので、今までどおり効く。REST は制御プレーンを名前（`localhost`）で引く
/// （名前解決は制御プレーンの名前解決のスレッド〈専用の ruleset〉で行い、ファイルを開けない通信のスレッドでは引かない）。
/// `seccomp` なら seccomp も掛け、全部のスレッドに同じフィルタが掛かっていることを確かめる（掛けないときは、
/// no_new_privs で Landlock を掛けたスレッドを見分ける）
#[cfg(all(target_os = "linux", feature = "vds"))]
fn f345_vds_scenario(transport: &str, seccomp: bool) {
    use super::{replace_file_atomically, spawn_vds_control_plane, VdsControlPlane};

    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    for (name, body) in [("a", "A"), ("b", "B")] {
        let p = dir.path().join("www").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("index.html"), body).unwrap();
    }
    let secret = dir.path().join("secret");
    std::fs::create_dir_all(&secret).unwrap();
    switch_secret(&secret, "..2026_12_13_a", "first-token\n");
    let cp_token = dir.path().join("cp-token");
    std::fs::write(&cp_token, "first-token\n").unwrap();
    let route = |name: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{d}/www/{name}\"\n"
        )
    };
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, route("a")).unwrap();
    let cp_port = free_port();
    let mut cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &cp_token, None);

    let port = free_port();
    // REST は名前で引く（gRPC は IP で書き、名前を引かない形も確かめる）
    let host = if transport == "rest" {
        "localhost"
    } else {
        "127.0.0.1"
    };
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 2
[logging]
level = "info"
[vds]
enabled = true
transport = "{transport}"
server = "http://{host}:{cp_port}"
node_id = "e2e"
token_file = "{d}/secret/token"
poll_timeout_secs = 5
retry_initial_ms = 100
retry_max_ms = 500
[security]
enable_seccomp = {seccomp}
seccomp_mode = "filter"
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "{d}/www"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    if !landlock_started(&mut veil, port) {
        return;
    }
    let body_is = |want: &'static str| {
        move || {
            http1_get(port, "/index.html")
                .map(|r| r.text() == want)
                .unwrap_or(false)
        }
    };
    assert!(
        wait_until(Duration::from_secs(20), body_is("A")),
        "snapshot A not applied ({transport})\n{}",
        veil.log()
    );
    assert!(
        wait_until(Duration::from_secs(10), || veil.log().contains(
            "Landlock: the VDS thread can no longer open, create, remove or rename files"
        )),
        "the VDS thread did not take file access away from itself\n{}",
        veil.log()
    );

    // Secret の付け替え（`..data` を新しい版へ）と、新しいトークンだけを受ける制御プレーン（新しい版のスナップショット）
    switch_secret(&secret, "..2026_12_13_b", "second-token\n");
    let _ = std::fs::remove_dir_all(secret.join("..2026_12_13_a"));
    drop(cp);
    std::fs::write(&cp_token, "second-token\n").unwrap();
    replace_file_atomically(&snap, &route("b"));
    cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &cp_token, None);
    assert!(
        wait_until(Duration::from_secs(30), body_is("B")),
        "snapshot B not applied after the token switch ({transport})\n{}",
        veil.log()
    );
    let log = veil.log();
    assert!(!log.contains("cannot read token_file"), "{log}");

    let pid = veil.pid();
    if seccomp {
        // seccomp は TSYNC で全部のスレッドに掛かる（ファイルを開かないスレッドと手伝いのスレッドも）
        let threads = thread_status_field(pid, "Seccomp");
        for name in ["veil-vds", "veil-vds-files"] {
            assert!(
                threads.iter().any(|(c, _)| c == name),
                "no thread named {name}: {threads:?}"
            );
        }
        assert!(
            threads.iter().all(|(_, v)| v == "2"),
            "every thread must run under the seccomp filter: {threads:?}\n{log}"
        );
    } else {
        let threads = thread_status_field(pid, "NoNewPrivs");
        let of = |name: &str| -> Vec<&str> {
            threads
                .iter()
                .filter(|(comm, _)| comm == name)
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(of("veil-vds"), ["1"], "{threads:?}\n{log}");
        assert_eq!(of("veil-vds-files"), ["0"], "{threads:?}\n{log}");
        assert!(
            threads.iter().any(|(c, v)| c == "veil" && v == "1"),
            "no worker thread is inside Landlock: {threads:?}"
        );
    }
    drop(cp);
}

#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn f345_vds_rest_runs_without_file_access_under_landlock() {
    f345_vds_scenario("rest", false);
}

#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn f345_vds_grpc_runs_without_file_access_under_landlock() {
    f345_vds_scenario("grpc", false);
}

#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn f345_vds_grpc_with_seccomp_and_landlock() {
    f345_vds_scenario("grpc", true);
}

/// F-345: `landlock_read_paths` を絞って名前解決のファイル（`/etc` 全体も）を外しても、ホスト名（`localhost`）で書いた
/// REST の VDS のサーバと ACME の `directory_url` を引ける（アップグレードした構成）。制御プレーンの名前解決のスレッドは、
/// 全体の ruleset でなく、名前解決の読む場所の読み取りだけを許す専用の ruleset を自分に掛ける。2 回目の見直しの版は
/// 全体の ruleset の中で引いたので、この構成では `/etc/hosts` を読めずに失敗した。ACME の CA の代わりは、繋がれたことを
/// 数えるだけの待ち受け（名前を引けたことの証拠。TLS の前に切るので発行は失敗し続ける）
#[cfg(all(target_os = "linux", feature = "vds", feature = "acme"))]
#[test]
fn f345_control_plane_host_names_resolve_without_resolver_files_listed() {
    use super::{replace_file_atomically, spawn_vds_control_plane, VdsControlPlane};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    for (name, body) in [("a", "A"), ("b", "B")] {
        let p = dir.path().join("www").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("index.html"), body).unwrap();
    }
    let route = |name: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{d}/www/{name}\"\n"
        )
    };
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, route("a")).unwrap();
    let cp_token = dir.path().join("cp-token");
    std::fs::write(&cp_token, "t\n").unwrap();
    std::fs::write(dir.path().join("token"), "t\n").unwrap();
    let cp_port = free_port();
    let cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &cp_token, None);

    // ACME の CA の代わり: 繋がれたら数えて切る
    let ca = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ca_port = ca.local_addr().unwrap().port();
    ca.set_nonblocking(true).unwrap();
    let accepted = std::sync::Arc::new(AtomicUsize::new(0));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ca_thread = {
        let (accepted, stop) = (accepted.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match ca.accept() {
                    Ok((s, _)) => {
                        accepted.fetch_add(1, Ordering::Relaxed);
                        drop(s);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        })
    };

    let (tls, clear, challenge) = (free_port(), free_port(), free_port());
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[tls]
cert_path = "{d}/tls/cert.pem"
key_path = "{d}/tls/key.pem"
ktls_enabled = false
[acme]
enabled = true
domains = ["veil.localhost"]
accept_terms_of_service = true
directory_url = "https://localhost:{ca_port}/dir"
storage_dir = "{d}/acme"
challenge_listen = "127.0.0.1:{challenge}"
[vds]
enabled = true
transport = "rest"
server = "http://localhost:{cp_port}"
node_id = "e2e"
token_file = "{d}/token"
poll_timeout_secs = 5
retry_initial_ms = 100
retry_max_ms = 500
[security]
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/usr", "/lib", "/lib64", "{d}/www"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    let started = landlock_started(&mut veil, clear);
    let finish = |stop: &std::sync::atomic::AtomicBool| stop.store(true, Ordering::Relaxed);
    if !started {
        finish(&stop);
        let _ = ca_thread.join();
        return;
    }
    // VDS: REST は要求ごとに名前を引く。最初のスナップショットはサンドボックスの前に引いたかもしれないので、VDS の
    // スレッドがファイルを開けなくした（= サンドボックスの後の）要求で、差し替えたスナップショットが当たるのを見る
    let body_is = |want: &'static str| {
        move || {
            http1_get(clear, "/index.html")
                .map(|r| r.text() == want)
                .unwrap_or(false)
        }
    };
    assert!(
        wait_until(Duration::from_secs(30), body_is("A")),
        "the snapshot from the VDS server given by host name was not applied\n{}",
        veil.log()
    );
    assert!(
        wait_until(Duration::from_secs(10), || veil.log().contains(
            "Landlock: the VDS thread can no longer open, create, remove or rename files"
        )),
        "{}",
        veil.log()
    );
    replace_file_atomically(&snap, &route("b"));
    assert!(
        wait_until(Duration::from_secs(30), body_is("B")),
        "a snapshot fetched after the sandbox from the VDS server given by host name was not applied\n{}",
        veil.log()
    );
    // ACME: 発行のスレッドはサンドボックスの後に作るので、名前解決は必ずサンドボックスの後
    assert!(
        wait_until(Duration::from_secs(30), || accepted.load(Ordering::Relaxed)
            > 0),
        "the ACME issuance thread did not connect to the directory given by host name\n{}",
        veil.log()
    );
    let log = veil.log();
    assert!(!log.contains("resolve localhost"), "{log}");
    // 名前解決のスレッドは 4 本。サンドボックスの後に引いたスレッドは専用の ruleset を掛けた（no_new_privs が 1）
    let threads = thread_status_field(veil.pid(), "NoNewPrivs");
    let dns: Vec<&(String, String)> = threads
        .iter()
        .filter(|(c, _)| c.starts_with("veil-ctrl-dns-"))
        .collect();
    assert_eq!(dns.len(), 4, "{threads:?}\n{log}");
    assert!(dns.iter().any(|(_, v)| v == "1"), "{threads:?}\n{log}");
    finish(&stop);
    let _ = ca_thread.join();
    drop(cp);
}

/// B-657: Landlock を掛ける設定で、制御プレーンが `mode = "memory"` の File のルートでワーカーの読めない場所のファイル
/// （許可から外した鍵のつもり）を指すスナップショットを送ると、スナップショットごと拒む（NACK。動いている設定は
/// そのまま）。許可の下の memory のルートは今までどおり配信する。許可の下のシンボリックリンクで外を指しても拒む。
/// 上流の mTLS の鍵に読めないファイルを指させても、NACK の文にファイルの中身が載らない
#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn b657_vds_memory_route_outside_landlock_is_rejected() {
    use super::{replace_file_atomically, spawn_vds_control_plane, VdsControlPlane};

    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    std::fs::create_dir_all(dir.path().join("www")).unwrap();
    std::fs::write(dir.path().join("www/page.html"), "inside").unwrap();
    std::fs::create_dir_all(dir.path().join("secret")).unwrap();
    const KEY: &str = "PRIVATE-KEY-MATERIAL-0123";
    std::fs::write(dir.path().join("secret/key.pem"), KEY).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("secret/key.pem"),
        dir.path().join("www/link.html"),
    )
    .unwrap();
    // 壊れた BEGIN の行（PEM の解析の誤りは、以前は行のバイトを誤りの文に載せた）
    const LINE: &str = "LEAKED-LINE-CONTENT";
    std::fs::write(
        dir.path().join("secret/bad.pem"),
        format!("-----BEGIN {LINE}\n"),
    )
    .unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let memory = |p: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/page\"\n[route.action]\ntype = \"File\"\npath = \"{p}\"\nmode = \"memory\"\n"
        )
    };
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, memory(&format!("{d}/www/page.html"))).unwrap();
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{d}/token"
retry_initial_ms = 100
retry_max_ms = 500
[security]
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "{d}/www"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    if !landlock_started(&mut veil, port) {
        return;
    }
    let page = || http1_get(port, "/page").map(|r| (r.status, r.text())).ok();
    assert!(
        wait_until(Duration::from_secs(20), || page()
            == Some((200, "inside".to_string()))),
        "the memory route under the allowed path was not served: {:?}\n{}",
        page(),
        veil.log()
    );
    let status = || {
        http1_request(
            cp_port,
            "GET",
            "/v1/status",
            &[("Authorization", "Bearer s3cret")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    let nacks = |n: usize| {
        let s = status();
        s.contains(&format!("\"nacks\":{n}")) || s.contains(&format!("\"nacks\": {n}"))
    };

    // 外のファイル・外を指すシンボリックリンク: 拒む
    for (i, p) in [format!("{d}/secret/key.pem"), format!("{d}/www/link.html")]
        .iter()
        .enumerate()
    {
        replace_file_atomically(&snap, &memory(p));
        assert!(
            wait_until(Duration::from_secs(20), || nacks(i + 1)),
            "the snapshot naming {p} was not rejected: {}\n{}",
            status(),
            veil.log()
        );
        let s = status();
        assert!(
            s.contains("is outside landlock_read_paths"),
            "{s}\n{}",
            veil.log()
        );
        assert!(!s.contains(KEY), "{s}");
        // 動いている設定（許可の下のファイル）のまま
        assert_eq!(page(), Some((200, "inside".to_string())), "{}", veil.log());
    }

    // 上流の mTLS の鍵に読めない PEM を指させる: 拒むが、NACK の文に中身が載らない
    replace_file_atomically(
        &snap,
        &format!(
            "[[route]]\n[route.conditions]\npath = \"/up\"\n[route.action]\ntype = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_client_cert = \"{d}/secret/bad.pem\"\ntls_client_key = \"{d}/secret/bad.pem\"\n"
        ),
    );
    assert!(
        wait_until(Duration::from_secs(20), || nacks(3)),
        "the snapshot with an unreadable client key was not rejected: {}\n{}",
        status(),
        veil.log()
    );
    let s = status();
    assert!(s.contains("tls_client_cert"), "{s}");
    // 文字のままでも、バイトの並び（`[76, 69, 65, ...]`）でも載らない
    let bytes: Vec<String> = LINE.bytes().take(4).map(|b| b.to_string()).collect();
    for text in [s, veil.log()] {
        assert!(!text.contains(LINE), "{text}");
        assert!(!text.contains(&bytes.join(", ")), "{text}");
        assert!(!text.contains(KEY), "{text}");
    }
    assert_eq!(page(), Some((200, "inside".to_string())), "{}", veil.log());
}

/// B-657: 受け入れたスナップショットのルート（memory。許可の下のシンボリックリンク）の先を、後から許可の外へ付け替えて
/// ローカルのリロード（SIGHUP。管理 API の `POST /reload` も同じリロードのスレッド）をしても、外のファイルを読まない
/// （リロードを断り、動いている設定のまま）。以前はスナップショットの適用の読み込みだけを限ったので、リロードのスレッドの
/// 読み込みは外の鍵を読んで配信した。リンクを許可の下へ戻せばリロードは通る
#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn b657_local_reload_keeps_snapshot_routes_below_landlock() {
    use super::{spawn_vds_control_plane, VdsControlPlane};

    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    std::fs::create_dir_all(dir.path().join("www")).unwrap();
    std::fs::write(dir.path().join("www/page.html"), "inside").unwrap();
    std::fs::write(dir.path().join("www/other.html"), "other").unwrap();
    std::fs::create_dir_all(dir.path().join("secret")).unwrap();
    const KEY: &str = "PRIVATE-KEY-MATERIAL-4567";
    std::fs::write(dir.path().join("secret/key.pem"), KEY).unwrap();
    let link = dir.path().join("www/link.html");
    let repoint = |to: &str| {
        let tmp = dir.path().join("www/link.tmp");
        std::os::unix::fs::symlink(to, &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
    };
    repoint(&format!("{d}/www/page.html"));
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(
        &snap,
        format!(
            "[[route]]\n[route.conditions]\npath = \"/page\"\n[route.action]\ntype = \"File\"\npath = \"{d}/www/link.html\"\nmode = \"memory\"\n"
        ),
    )
    .unwrap();
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{d}/token"
retry_initial_ms = 100
retry_max_ms = 500
[security]
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "{d}/www"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    if !landlock_started(&mut veil, port) {
        return;
    }
    let page = || http1_get(port, "/page").map(|r| (r.status, r.text())).ok();
    assert!(
        wait_until(Duration::from_secs(20), || page()
            == Some((200, "inside".to_string()))),
        "the snapshot's memory route under the allowed path was not served: {:?}\n{}",
        page(),
        veil.log()
    );

    // 受け入れたルートのリンクを外の鍵へ付け替えて SIGHUP: リロードのスレッドの読み込みが断る
    repoint(&format!("{d}/secret/key.pem"));
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(20), || veil
            .log()
            .contains("Failed to reload configuration")),
        "the local reload with the snapshot route's link repointed outside was not refused: {:?}\n{}",
        page(),
        veil.log()
    );
    let log = veil.log();
    assert!(
        log.contains(&format!(
            "the memory file {d}/www/link.html is outside landlock_read_paths"
        )),
        "{log}"
    );
    assert!(!log.contains(KEY), "{log}");
    assert_eq!(page(), Some((200, "inside".to_string())), "{log}");

    // 許可の下へ戻すと、ローカルのリロードは通る
    repoint(&format!("{d}/www/other.html"));
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(20), || page()
            == Some((200, "other".to_string()))),
        "the local reload with the link back under the allowed path did not apply: {:?}\n{}",
        page(),
        veil.log()
    );
}

/// B-657: root で起動して降格する構成では、最初のスナップショットの待ち（降格の前）に届いたスナップショットも、降格先の
/// 読めるファイルしか読ませられない。以前は降格の前の手伝いのスレッドが root のまま適用し、Landlock の許可の下にある
/// root だけが読めるファイル（0600 の鍵）を memory のルートで配信させられた。ファイルの身元（fsuid・fsgid）だけを降格先に
/// しても、実効の uid・gid で判定する `/proc/sys` の 0600 のエントリと、ptrace の判定（実効の `CAP_SYS_PTRACE`）の
/// `/proc/1/maps` は読めた。今は手伝いのスレッドが降格先の利用者の実効の身元で読むので、待ちの間にこれらを指す
/// スナップショットは全部拒まれ（降格の前に NACK）、ファイルの設定で始まる。待ちの間の手伝いの資格（実効の uid・gid と
/// ケイパビリティ）も確かめる。降格の後は全スレッドの 4 つの uid・gid が降格先で、実効のケイパビリティは無い。降格先が読めるファイルは、降格の後のスナップショットで今までどおり配信する。
#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn privileged_b657_initial_snapshot_reads_files_as_the_drop_user() {
    use super::{replace_file_atomically, spawn_vds_control_plane, VdsControlPlane};
    use std::os::unix::fs::PermissionsExt;

    if !privileged_ready(&[]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    let mode = |p: &std::path::Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
    };
    // 降格先（nobody）が設定・トークン・公開のページを読めるようにし、鍵だけを root の 0600 にする
    mode(dir.path(), 0o755);
    for sub in ["www", "secret"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
        mode(&dir.path().join(sub), 0o755);
    }
    std::fs::write(dir.path().join("www/page.html"), "public").unwrap();
    mode(&dir.path().join("www/page.html"), 0o644);
    const KEY: &str = "ROOT-ONLY-KEY-MATERIAL-0123";
    let key = dir.path().join("secret/key.pem");
    std::fs::write(&key, KEY).unwrap();
    mode(&key, 0o600);
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    mode(&token, 0o644);
    let memory = |p: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/page\"\n[route.action]\ntype = \"File\"\npath = \"{p}\"\nmode = \"memory\"\n"
        )
    };
    // 待ちの間に 1 つずつ指す、降格先が読めないファイル: root の 0600 の鍵（ファイルの権限）、root の 0600 の
    // `/proc/sys` のエントリ（実効の uid・gid で判定）、`/proc/1/maps`（ptrace の判定）。どれも Landlock の許可の下
    let mut cases = vec![format!("{d}/secret/key.pem")];
    match root_only_proc_sys_entry() {
        Some(p) => cases.push(p),
        None => eprintln!(
            "NOTE: no /proc/sys entry on this kernel is 0600, owned by root and readable by root; the /proc/sys case did not run"
        ),
    }
    cases.push("/proc/1/maps".to_string());
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, memory(&cases[0])).unwrap();
    // root で cargo を回さないよう、Python の参照の制御プレーン（標準ライブラリだけ）を使う
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Python, &snap, cp_port, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
transport = "rest"
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{d}/token"
initial_fetch_timeout_ms = 20000
retry_initial_ms = 100
retry_max_ms = 500
[security]
drop_privileges_user = "nobody"
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "/proc", "{d}/www", "{d}/secret"]
landlock_write_paths = []
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    mode(&cfg, 0o644);
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    let page = || http1_get(port, "/page").map(|r| (r.status, r.text())).ok();
    // 待ちの間（降格の前）に、1 つずつ指して、そのファイルを示す拒みの行（Permission denied）が出るのを待つ
    let rejected_at = |log: &str, path: &str| {
        let mut at = 0;
        for line in log.split_inclusive('\n') {
            if line.contains("[VDS] rejected snapshot")
                && line.contains(path)
                && line.contains("ermission denied")
            {
                return Some(at);
            }
            at += line.len();
        }
        None
    };
    for (i, case) in cases.iter().enumerate() {
        if i > 0 {
            replace_file_atomically(&snap, &memory(case));
        }
        if !wait_until(Duration::from_secs(8), || {
            rejected_at(&veil.log(), case).is_some()
        }) {
            // 拒まれずに適用されたなら、待ち受けが開いて配信している（中身の先頭だけを出す）
            let served =
                page().map(|(status, body)| (status, body.chars().take(80).collect::<String>()));
            panic!(
                "the snapshot naming {case} was not rejected during the initial wait (GET /page: {served:?})\n{}",
                veil.log()
            );
        }
    }
    let (nobody_uid, nobody_gid) = {
        let name = std::ffi::CString::new("nobody").unwrap();
        // SAFETY: 有効な C 文字列を渡す。戻り値は null を確かめてから読む
        let pw = unsafe { libc::getpwnam(name.as_ptr()) };
        assert!(!pw.is_null(), "no user named nobody");
        // SAFETY: null でないことを確かめた
        unsafe { ((*pw).pw_uid, (*pw).pw_gid) }
    };
    let pid = veil.pid();
    // 待ちの間（降格の前）の手伝いのスレッド: 実効とファイルの uid・gid が降格先、実と保存は root、補助グループ無し、
    // 実効のケイパビリティは CAP_SETUID・CAP_SETGID だけ。main はまだ root
    assert!(
        !veil.log().contains("Dropped user privileges"),
        "the wait ended before the checks\n{}",
        veil.log()
    );
    let helper = |key: &str| {
        thread_status_field(pid, key)
            .into_iter()
            .find(|(comm, _)| comm == "veil-vds-files")
            .map(|(_, v)| v.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    let (u, g) = (nobody_uid, nobody_gid);
    assert_eq!(
        helper("Uid"),
        Some(format!("0 {u} 0 {u}")),
        "{}",
        veil.log()
    );
    assert_eq!(
        helper("Gid"),
        Some(format!("0 {g} 0 {g}")),
        "{}",
        veil.log()
    );
    assert_eq!(helper("Groups"), Some(String::new()));
    assert_eq!(helper("CapEff"), Some("00000000000000c0".to_string()));
    assert_eq!(proc_status(pid, "Uid"), ["0", "0", "0", "0"]);
    assert!(
        !veil.log().contains("Dropped user privileges"),
        "the drop happened during the checks\n{}",
        veil.log()
    );
    if !landlock_started(&mut veil, port) {
        return;
    }
    let log = veil.log();
    // どれも降格の前に拒み、期限が来てファイルの設定で始めた
    let dropped = log
        .find("Dropped user privileges")
        .unwrap_or_else(|| panic!("privileges were not dropped\n{log}"));
    for case in &cases {
        let rejected = rejected_at(&log, case).unwrap();
        assert!(
            rejected < dropped,
            "{case} was rejected after the drop\n{log}"
        );
    }
    assert!(
        log.contains("[VDS] no snapshot within initial_fetch_timeout_ms"),
        "{log}"
    );
    assert!(!log.contains("[VDS] initial snapshot applied"), "{log}");
    assert_eq!(page(), Some((200, "file".to_string())), "{}", veil.log());
    let status = || {
        http1_request(
            cp_port,
            "GET",
            "/v1/status",
            &[("Authorization", "Bearer s3cret")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    let s = status();
    assert!(
        s.contains("/proc/1/maps") && s.contains("ermission denied"),
        "{s}\n{}",
        veil.log()
    );

    // 降格の後: 全スレッド（VDS のファイルの手伝いを含む）の実・実効・保存・ファイルの uid・gid が降格先で、実効の
    // ケイパビリティは無い
    let uids = thread_status_field(pid, "Uid");
    assert!(
        uids.iter().any(|(comm, _)| comm == "veil-vds-files"),
        "the VDS file thread is not running: {uids:?}"
    );
    for (key, want) in [("Uid", nobody_uid), ("Gid", nobody_gid)] {
        let want = want.to_string();
        for (comm, v) in thread_status_field(pid, key) {
            let ids: Vec<&str> = v.split_whitespace().collect();
            assert_eq!(
                ids,
                [want.as_str(); 4],
                "{key} of thread {comm} after the drop"
            );
        }
    }
    for (comm, v) in thread_status_field(pid, "CapEff") {
        assert_eq!(
            v, "0000000000000000",
            "CapEff of thread {comm} after the drop"
        );
    }

    // 降格の後: 降格先が読めるファイルは今までどおり配信する（手伝いのスレッドは降格先として読み続ける）
    replace_file_atomically(&snap, &memory(&format!("{d}/www/page.html")));
    assert!(
        wait_until(Duration::from_secs(20), || page()
            == Some((200, "public".to_string()))),
        "the memory route readable by the drop user was not served: {:?}\n{}",
        page(),
        veil.log()
    );
    for text in [status(), veil.log()] {
        assert!(!text.contains(KEY), "{text}");
    }
}

/// B-696: 起動の途中（VDS の最初のスナップショットの待ち。降格の前）に届いた SIGHUP は、起動を終えてから 1 回だけ
/// 処理する。以前はリロードのスレッドが降格とサンドボックスの前から働き、起動の途中の要求を root のまま処理し得た。
/// 待ちの間、制御プレーンは root だけが読める鍵（Landlock の許可の下の 0600）を `memory` のルートに指すスナップショットを
/// 出し続け（手伝いのスレッドが降格先として断る）、ローカルの設定もその鍵を指すように書き換えてから SIGHUP を 3 回
/// 送る。起動の後、リロードは 1 回だけで、降格の後に走り、降格先として鍵を読めずに断る（前の設定のまま）。鍵の中身は
/// どこにも出ない。旧版の窓（リロードのスレッドを作ってから降格まで）は、起動のその区間が 500 ms を超えるときだけ
/// 開くので、この試験は旧版でも通り得る（旧版で必ず落ちるのは単体試験 `b696_reload_gate_tests`）
#[cfg(all(target_os = "linux", feature = "vds"))]
#[test]
fn privileged_b696_sighup_during_startup_reloads_once_after_the_drop() {
    use super::{replace_file_atomically, spawn_vds_control_plane, VdsControlPlane};
    use std::os::unix::fs::PermissionsExt;

    if !privileged_ready(&[]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    if !temp_dir_outside_the_allowed_paths(dir.path()) {
        return;
    }
    let d = tp(dir.path());
    let mode = |p: &std::path::Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
    };
    mode(dir.path(), 0o755);
    for sub in ["www", "secret"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
        mode(&dir.path().join(sub), 0o755);
    }
    std::fs::write(dir.path().join("www/page.html"), "public").unwrap();
    mode(&dir.path().join("www/page.html"), 0o644);
    const KEY: &str = "ROOT-ONLY-KEY-MATERIAL-0696";
    let key = format!("{d}/secret/key.pem");
    std::fs::write(&key, KEY).unwrap();
    mode(std::path::Path::new(&key), 0o600);
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    mode(&token, 0o644);
    let memory = |p: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/page\"\n[route.action]\ntype = \"File\"\npath = \"{p}\"\nmode = \"memory\"\n"
        )
    };
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, memory(&key)).unwrap();
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Python, &snap, cp_port, &token, None);

    let port = free_port();
    let config = |page: &str| {
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
transport = "rest"
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{d}/token"
initial_fetch_timeout_ms = 10000
retry_initial_ms = 100
retry_max_ms = 500
[security]
drop_privileges_user = "nobody"
enable_seccomp = false
enable_landlock = true
landlock_read_paths = ["/etc", "/usr", "/lib", "/lib64", "/proc", "{d}/www", "{d}/secret"]
landlock_write_paths = []
{route}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "file"
"#,
            route = memory(page)
        )
    };
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config(&format!("{d}/www/page.html"))).unwrap();
    mode(&cfg, 0o644);
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    // 待ちに入り、制御プレーンの鍵を指すスナップショットを手伝いのスレッドが断るまで待つ（降格の前）
    assert!(
        wait_until(Duration::from_secs(8), || {
            let log = veil.log();
            log.contains("waiting up to")
                && log
                    .lines()
                    .any(|l| l.contains("[VDS] rejected snapshot") && l.contains(&key))
        }),
        "the snapshot naming the key was not rejected during the initial wait\n{}",
        veil.log()
    );
    // ローカルの設定も鍵を指すように書き換え、SIGHUP を 3 回送る（まだ起動の途中）
    replace_file_atomically(&cfg, &config(&key));
    mode(&cfg, 0o644);
    for _ in 0..3 {
        veil.sighup();
    }
    assert!(
        !veil.log().contains("Dropped user privileges"),
        "the start passed the privilege drop before the SIGHUPs were sent\n{}",
        veil.log()
    );
    if !landlock_started(&mut veil, port) {
        return;
    }
    const RELOAD: &str = "SIGHUP received, reloading configuration";
    assert!(
        wait_until(Duration::from_secs(20), || veil.log().contains(RELOAD)),
        "the SIGHUP sent during startup was not handled after startup\n{}",
        veil.log()
    );
    // 起動の後の要求の確かめの周期（500 ms）の 4 回分待って、2 回目のリロードが無いことを確かめる
    assert!(
        !wait_until(Duration::from_secs(2), || veil
            .log()
            .matches(RELOAD)
            .count()
            > 1),
        "the SIGHUPs sent during startup were handled more than once\n{}",
        veil.log()
    );
    assert!(
        wait_until(Duration::from_secs(10), || veil
            .log()
            .contains("Failed to reload configuration")),
        "the deferred reload did not finish\n{}",
        veil.log()
    );
    let log = veil.log();
    let dropped = log
        .find("Dropped user privileges")
        .unwrap_or_else(|| panic!("privileges were not dropped\n{log}"));
    let reload = log.find(RELOAD).unwrap();
    assert!(
        reload > dropped,
        "the reload ran before the privilege drop\n{log}"
    );
    // 降格先として読んだので、鍵を読めずに断った（root なら読めて、設定に入っていた）
    let failed = log
        .lines()
        .find(|l| l.contains("Failed to reload configuration"))
        .unwrap();
    assert!(
        failed.contains(&key) && failed.contains("ermission denied"),
        "the deferred reload did not read the key as the drop user\n{log}"
    );
    assert_eq!(
        http1_get(port, "/page").map(|r| (r.status, r.text())).ok(),
        Some((200, "public".to_string())),
        "{log}"
    );
    let status = http1_request(
        cp_port,
        "GET",
        "/v1/status",
        &[("Authorization", "Bearer s3cret")],
        b"",
    )
    .map(|r| r.text())
    .unwrap_or_default();
    for text in [status, veil.log()] {
        assert!(!text.contains(KEY), "{text}");
    }
}

/// root の 0600 で root が読める `/proc/sys` のエントリ（実効の uid・gid で判定するので、ファイルの身元だけを変えた
/// スレッドには読めてしまう）。よく在るものを先に見て、無ければ `/proc/sys` の下を浅く探す
#[cfg(all(target_os = "linux", feature = "vds"))]
fn root_only_proc_sys_entry() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let fits = |p: &std::path::Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o777 == 0o600 && m.uid() == 0)
            && std::fs::read(p).is_ok()
    };
    for p in [
        "/proc/sys/kernel/cad_pid",
        "/proc/sys/net/ipv4/tcp_fastopen_key",
        "/proc/sys/kernel/usermodehelper/bset",
        "/proc/sys/kernel/usermodehelper/inheritable",
    ] {
        if fits(std::path::Path::new(p)) {
            return Some(p.to_string());
        }
    }
    let mut dirs = vec![(std::path::PathBuf::from("/proc/sys"), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                if depth < 3 {
                    dirs.push((p, depth + 1));
                }
            } else if fits(&p) {
                return p.to_str().map(str::to_string);
            }
        }
    }
    None
}

// ===================== B-525: 乱数生成器の最初の利用 =====================

/// 乱数生成器の最初の利用（暗号ライブラリが CPU のジッタから種を集める。空いた機械で約 150ms、混んだ機械では
/// 1 秒ほど）は、待ち受けを開く前に起動のスレッドで済ませる。`session_resumption = "off"`（TLS のチケットの鍵を
/// 作らないので、設定の読み込みでは乱数を引かない）では、以前は待ち受けを開いた後のワーカーの最初の TLS
/// ハンドシェイクで起き、その間ワーカーが止まっていた。掛かる時間は機械の混み具合で変わるので、時間ではなく
/// 起動の順（ログ）で確かめる。
#[test]
fn b525_rng_is_ready_before_the_listeners_open() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{port}"
threads = 2
[logging]
level = "info"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
session_resumption = "off"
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
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let (_, resp) =
        tls_alpn_get(port, &[b"http/1.1"], "/").unwrap_or_else(|e| panic!("{e}\n{}", veil.log()));
    assert_eq!(resp.map(|r| r.status), Some(200), "{}", veil.log());

    // ログは別のスレッドが書く。ワーカーの起動の行まで出るのを待つ
    assert!(
        wait_until(Duration::from_secs(10), || veil
            .log()
            .contains("Worker started")),
        "{}",
        veil.log()
    );
    let log = veil.log();
    let ready = log
        .find("Random number generator ready")
        .unwrap_or_else(|| panic!("the startup log has no RNG line\n{log}"));
    // 「Listening sockets bound」は、INET のリスナーを全部 bind した直後に起動のスレッドが出す
    let listener = log
        .find("Listening sockets bound")
        .unwrap_or_else(|| panic!("the startup log has no bind line\n{log}"));
    assert!(
        ready < listener,
        "the RNG must be warmed up before the listeners open\n{log}"
    );
}
