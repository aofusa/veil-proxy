//! B-516: ルートのバックエンドを組み立てられない設定（存在しない upstream・ルートに書いた上流の mTLS のファイルの
//! 誤り・`mode = "memory"` のディレクトリ）は、`veil -t`・起動・リロードの誤りになる。
//!
//! 以前は `veil -t` が「successful」と報告し、起動もリロードも通って、そのルートへの要求は黙って後ろの合うルート
//! （`/*` の受け皿など）へ流れた。
//!
//! - `veil -t` は理由を出して終了コード 1、同じ設定の起動も終了コード 1 で止まる。
//! - 動いている veil の設定をこれらの誤りのある設定に書き換えて SIGHUP すると、リロードは拒まれ、前のルートで
//!   応え続ける（その後の正しい設定のリロードは通る）。

// 理由付き allow: テストのクライアントは同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::*;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 平文のリスナーと、`/*` の受け皿のルート（前のルートを組み立てられないとき、以前は要求がここへ流れた）
fn config(port: u16, routes: &str) -> String {
    format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[upstreams."real-pool"]
servers = ["http://127.0.0.1:1"]
{routes}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "fallback"
"#
    )
}

/// `/api/*` のルート（`action` は TOML の `[route.action]` の中身）
fn api_route(action: &str) -> String {
    format!("[[route]]\n[route.conditions]\npath = \"/api/*\"\n[route.action]\n{action}\n")
}

/// 組み立てられないルートの設定（名前・`/api/*` のルート・誤りの文に入るはずの文字列）
struct Broken {
    name: &'static str,
    route: String,
    reason: String,
}

fn broken_cases(dir: &Path) -> Vec<Broken> {
    let missing = dir.join("missing-upstream-ca.pem");
    let not_pem = dir.join("not-pem-ca.pem");
    std::fs::write(&not_pem, "this is not a certificate\n").unwrap();
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    vec![
        Broken {
            name: "unknown upstream",
            route: api_route("type = \"Proxy\"\nupstream = \"real-pooll\""),
            reason: "real-pooll".to_string(),
        },
        Broken {
            name: "route tls_ca that does not exist",
            route: api_route(&format!(
                "type = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = \"{}\"",
                tp(&missing)
            )),
            reason: tp(&missing),
        },
        Broken {
            name: "route tls_ca that is not PEM",
            route: api_route(&format!(
                "type = \"Proxy\"\nurl = \"https://127.0.0.1:1\"\ntls_ca = \"{}\"",
                tp(&not_pem)
            )),
            reason: tp(&not_pem),
        },
        Broken {
            name: "memory mode on a directory",
            route: api_route(&format!(
                "type = \"File\"\npath = \"{}\"\nmode = \"memory\"",
                tp(&www)
            )),
            reason: "Memory mode not supported for directories".to_string(),
        },
    ]
}

fn write(path: &PathBuf, body: &str) {
    std::fs::write(path, body).unwrap();
}

/// `veil -t` と起動の両方が、理由を出して終了コード 1 で止まる
#[test]
fn b516_unbuildable_routes_fail_the_test_and_startup() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    for case in broken_cases(dir.path()) {
        let port = free_port();
        write(&cfg, &config(port, &case.route));

        let out = std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg)
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(1), "{}: veil -t:\n{all}", case.name);
        assert!(
            all.contains("test failed"),
            "{}: veil -t:\n{all}",
            case.name
        );
        assert!(all.contains("route[0]"), "{}: veil -t:\n{all}", case.name);
        assert!(all.contains(&case.reason), "{}: veil -t:\n{all}", case.name);

        let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
        let status = veil.wait_exit(Duration::from_secs(30));
        let log = veil.log();
        let status = status.unwrap_or_else(|| {
            panic!(
                "{}: veil kept running with the configuration:\n{log}",
                case.name
            )
        });
        assert_eq!(
            status.code(),
            Some(1),
            "{}: exit {status:?}:\n{log}",
            case.name
        );
        let line = log
            .lines()
            .find(|l| l.contains("Config load error"))
            .unwrap_or_else(|| panic!("{}: no load error line:\n{log}", case.name));
        assert!(line.contains("route[0]"), "{}: {line}", case.name);
        assert!(line.contains(&case.reason), "{}: {line}", case.name);
    }
}

/// 動いている veil の設定を組み立てられないルートのある設定に書き換えて SIGHUP すると、リロードは拒まれ、前のルートで
/// 応え続ける（要求は受け皿へ流れない）。その後の正しい設定のリロードは通る
#[cfg(unix)]
#[test]
fn b516_reload_with_unbuildable_route_keeps_the_old_routes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let port = free_port();
    let good = |body: &str| {
        config(
            port,
            &api_route(&format!(
                "type = \"Respond\"\nstatus = 200\nbody = \"{body}\""
            )),
        )
    };
    write(&cfg, &good("api-v1"));
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let body = |path: &str| http1_get(port, path).map(|r| (r.status, r.text()));
    assert_eq!(body("/api/x").unwrap(), (200, "api-v1".to_string()));

    for case in broken_cases(dir.path()) {
        write(&cfg, &config(port, &case.route));
        veil.sighup();
        let rejected = wait_until(Duration::from_secs(10), || {
            veil.log()
                .lines()
                .any(|l| l.contains("Failed to reload configuration") && l.contains(&case.reason))
        });
        assert!(
            rejected,
            "{}: reload was not rejected; log:\n{}",
            case.name,
            veil.log()
        );
        // 前のルートのまま（受け皿の `fallback` へ流れない）
        assert_eq!(
            body("/api/x").unwrap(),
            (200, "api-v1".to_string()),
            "{}: {}",
            case.name,
            veil.log()
        );
    }

    // 正しい設定のリロードは通る
    write(&cfg, &good("api-v2"));
    veil.sighup();
    let applied = wait_until(Duration::from_secs(10), || {
        body("/api/x").is_ok_and(|b| b == (200, "api-v2".to_string()))
    });
    assert!(
        applied,
        "valid reload was not applied; log:\n{}",
        veil.log()
    );
    assert_eq!(body("/other").unwrap(), (200, "fallback".to_string()));
}
