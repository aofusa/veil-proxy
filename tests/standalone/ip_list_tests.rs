//! B-781: IP・CIDR の一覧の項目は、検査（`-t`・起動・リロード・VDS の適用）を通ったら、同じ読み方で適用される。
//! 前後の空白の付いた項目が、検査だけを通って黙って効かないことが無いこと。

use super::standalone::*;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

/// ファイルの `[security] blocked_ips`。同じ形で、当たらない範囲なら応答する（対照）。
#[test]
fn b781_blocked_ips_with_surrounding_spaces_are_applied() {
    for (entry, expect_blocked) in [
        (r#"" 192.0.2.0/24 ""#, false),
        (r#"" 127.0.0.0/8""#, true),
        (r#""\t127.0.0.1\n""#, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let config = format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[security]
blocked_ips = [{entry}]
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
        assert!(wait_for_port(port, WAIT), "{entry}: {}", veil.log());
        let served = || http1_get(port, "/x").is_ok_and(|r| r.status == 200);
        if expect_blocked {
            assert!(
                !served() && !served(),
                "{entry}: a blocked client was served; log:\n{}",
                veil.log()
            );
        } else {
            assert!(served(), "{entry}: not served; log:\n{}", veil.log());
        }
    }
}

/// ルートの条件の `source_ip`。拒否の応答を返すルートの項目が効かないと、後ろのルートへ流れる。
/// 前後の空白のほか、検査は読めてルーターの文字列の解析では読めなかった表記（IPv4 射影の CIDR）も確かめる。
#[test]
fn b781_source_ip_entries_accepted_by_validation_are_applied() {
    let entries = [
        r#"" 127.0.0.0/8 ""#,
        r#""\t127.0.0.1\n""#,
        r#""::ffff:127.0.0.0/104""#,
    ];
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
"#
    );
    for (i, entry) in entries.iter().enumerate() {
        config.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "/c{i}"
source_ip = [{entry}]
[route.action]
type = "Respond"
status = 403
body = "denied"
"#
        ));
    }
    config.push_str(
        r#"
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(wait_for_port(port, WAIT), "{}", veil.log());
    let mut ignored = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let status = http1_get(port, &format!("/c{i}")).map(|r| r.status).ok();
        if status != Some(403) {
            ignored.push(format!("{entry}: status {status:?}"));
        }
    }
    assert!(
        ignored.is_empty(),
        "source_ip entries were accepted but not applied: {ignored:?}; log:\n{}",
        veil.log()
    );
}

/// 制御プレーンから配った `blocked_ips`（F-391）。
#[cfg(feature = "vds")]
#[test]
fn b781_vds_blocked_ips_with_surrounding_spaces_are_applied() {
    let dir = tempfile::tempdir().unwrap();
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, "[runtime]\n").unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let cp_port = free_port();
    let _cp =
        super::spawn_vds_control_plane(super::VdsControlPlane::Rust, &snap, cp_port, &token, None);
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
token_file = "{token}"
poll_timeout_secs = 5
retry_initial_ms = 100
retry_max_ms = 1000
runtime_keys = ["security.blocked_ips"]
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        token = tp(&token),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(wait_for_port(port, WAIT), "{}", veil.log());
    let served = || http1_get(port, "/x").is_ok_and(|r| r.status == 200);
    assert!(wait_until(WAIT, served), "not served; log:\n{}", veil.log());
    super::replace_file_atomically(
        &snap,
        "[runtime.security]\nblocked_ips = [\" 127.0.0.0/8 \"]\n",
    );
    assert!(
        wait_until(WAIT, || !served()) && !served(),
        "the delivered blocked_ips entry was not applied; log:\n{}",
        veil.log()
    );
}

/// B-822 のメトリクス・管理の口の設定。`listen` は平文のリスナーの番地
fn b822_config(listen: &str, entry: &str) -> String {
    format!(
        r#"
[server]
listen_cleartext = "{listen}"
enable_secure_redirect = false
threads = 1
[prometheus]
enabled = true
allowed_ips = [{entry}]
[admin]
enabled = true
secret = "s3cret"
allowed_ips = [{entry}]
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#
    )
}

/// B-822: 二重スタックのリスナーで受けた IPv4 のクライアント（接続元は `::ffff:127.0.0.1`）に、IPv4 の項目が当たる。
/// 一覧に無い接続元は断る。
// `[::]` で IPv4 も受けるのは、ソケットの IPV6_V6ONLY の既定が 0 の OS だけ
#[cfg(target_os = "linux")]
#[test]
fn b822_dual_stack_listener_applies_ipv4_allowed_ips() {
    for (entry, status) in [
        (r#""127.0.0.1""#, 200),
        (r#"" 127.0.0.0/8 ""#, 200),
        (r#""192.0.2.1""#, 403),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, b822_config(&format!("[::]:{port}"), entry)).unwrap();
        let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
        assert!(wait_for_port(port, WAIT), "{entry}: {}", veil.log());
        let metrics = http1_get(port, "/__metrics").map(|r| r.status).ok();
        assert_eq!(
            metrics,
            Some(status),
            "{entry}: metrics; log:\n{}",
            veil.log()
        );
        #[cfg(feature = "admin")]
        {
            let auth = [("Authorization", "Bearer s3cret")];
            let admin = http1_request(port, "GET", "/__admin/stats", &auth, b"")
                .map(|r| r.status)
                .ok();
            assert_eq!(admin, Some(status), "{entry}: admin; log:\n{}", veil.log());
        }
    }
}

/// B-822: 読めない項目の在る `[prometheus]`・`[admin]` の `allowed_ips` は、`veil -t` が断る。
#[test]
fn b822_unreadable_allowed_ips_entry_fails_config_test() {
    let tables: &[&str] = if cfg!(feature = "admin") {
        &["prometheus", "admin"]
    } else {
        &["prometheus"]
    };
    for table in tables {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let good = b822_config("127.0.0.1:18822", r#""127.0.0.1""#);
        // その表の `allowed_ips` だけを壊す
        let table_at = good.find(&format!("[{table}]")).unwrap();
        let list_at = table_at + good[table_at..].find(r#"["127.0.0.1"]"#).unwrap();
        let mut bad = good.clone();
        bad.insert_str(list_at + r#"["127.0.0.1""#.len(), r#", "10.0.0.0/8x""#);
        for (text, ok) in [(good, true), (bad, false)] {
            std::fs::write(&cfg_path, text).unwrap();
            let out = std::process::Command::new(veil_bin())
                .arg("-c")
                .arg(&cfg_path)
                .arg("-t")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), ok, "[{table}]: {stderr}");
            if !ok {
                let want =
                    format!("[{table}] allowed_ips: invalid IP address or CIDR range at entry 2");
                assert!(stderr.contains(&want), "{stderr}");
            }
        }
    }
}
