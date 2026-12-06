//! B-522: File のルートの `path` がシンボリックリンク（`current -> releases/1`）のとき、リンクを付け替えて設定を
//! リロード（SIGHUP）すると、新しい先を配信する。以前は再起動するまで古い先を配信し続けた（起動時に開いた静的ルートの
//! dirfd を開き直さず、リロードのスレッドのメモも前の解決を持ち続けた）。
//!
//! - リンクの先は設定の読み込み（起動・リロード）の時に解決する。付け替えてからリロードまでは新しい先を配信しない
//!   （Linux は起動時に開いたルートなら読み込んだ時の先を返し続ける）。
//! - リロードの後は HTTP/1.1・h2c・HTTP/2・HTTP/3 で新しい先を返す。2 回目の付け替え（`releases/3`）も追う。
//! - キャッシュ（`open_file_cache`・`static_file_cache`）の有無、`mode = "memory"`、リロードで足したルート（起動時に
//!   dirfd を開いていないルート）、seccomp（filter）と Landlock の下でも同じ。
//! - FreeBSD は起動時に開いたディレクトリのルートを開き直さない（ガイドの約束は再起動。B-547）ので、そのルートは
//!   リロードの後も起動時の先を返すことを確かめる（FreeBSD では未実行）。

// 理由付き allow: テストのクライアントは同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;
use std::time::Duration;

/// 試験の組み合わせ
struct Case {
    name: &'static str,
    /// `[[route]]` の前に入れる節（`[performance]`・`[static_file_cache]`・`[security]`）。`{DIR}` は試験の
    /// ディレクトリ（`current`・`releases` の親）に置き換える
    sections: String,
    /// `mode = "memory"`（`path` は `current/index.html`）
    memory: bool,
    /// 起動時は File のルートを持たず、最初のリロードで足す（起動時に dirfd を開いていないルート）
    added_by_reload: bool,
}

/// `releases/1`〜`releases/3` を作り、`current -> releases/1` にする
fn make_releases(dir: &Path) {
    for n in 1..=3 {
        let d = dir.join("releases").join(n.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), format!("release-{n}")).unwrap();
    }
    switch_link(dir, 1);
}

/// `current` を `releases/<n>` へ付け替える（`ln -sfn` と同じ結果を、名前の差し替えで原子的に）
fn switch_link(dir: &Path, n: u32) {
    let tmp = dir.join("current.tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(format!("releases/{n}"), &tmp).unwrap();
    std::fs::rename(&tmp, dir.join("current")).unwrap();
}

fn config(
    ports: Ports,
    cert: &Path,
    key: &Path,
    dir: &Path,
    case: &Case,
    with_file: bool,
) -> String {
    let current = dir.join("current");
    let file_route = if !with_file {
        String::new()
    } else if case.memory {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\nmode = \"memory\"\n",
            tp(&current.join("index.html"))
        )
    } else {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            tp(&current)
        )
    };
    format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 2
[logging]
level = "info"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
{sections}
{file_route}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "no-file-route"
"#,
        tls = ports.tls,
        clear = ports.clear,
        cert = tp(cert),
        key = tp(key),
        sections = case.sections.replace("{DIR}", &tp(dir)),
    )
}

/// 全プロトコルで `/index.html` の (status, 本文)
fn fetch_all(ports: Ports) -> Vec<(Proto, u16, String)> {
    all_protos()
        .into_iter()
        .map(|p| {
            let r = fetch(p, ports, "GET", "/index.html", &[], b"");
            (p, r.status, r.text())
        })
        .collect()
}

/// 全プロトコルで `release-<n>` を返す
fn assert_serves(ports: Ports, n: u32, what: &str, case: &Case, veil: &VeilProcess) {
    let want = format!("release-{n}");
    for (p, status, body) in fetch_all(ports) {
        assert!(
            status == 200 && body == want,
            "{}: {what}: {p:?} returned {status} {body:?}, want 200 {want:?}\n{}",
            case.name,
            veil.log()
        );
    }
}

/// リロードの成功を待つ（`New requests will use updated routes` の行が増える）。失敗の行が出たら落とす
fn reload(veil: &VeilProcess, case: &Case) {
    const DONE: &str = "New requests will use updated routes";
    let before = veil.log().matches(DONE).count();
    veil.sighup();
    let ok = wait_until(Duration::from_secs(20), || {
        veil.log().matches(DONE).count() > before
    });
    let log = veil.log();
    assert!(
        ok && !log.contains("Failed to reload configuration"),
        "{}: the reload did not succeed\n{log}",
        case.name
    );
}

/// Landlock を使う組み合わせなら、掛かったことを待つ（使えない環境では `None` で試験を飛ばす）
#[cfg(target_os = "linux")]
fn sandbox_started(mut veil: VeilProcess, case: &Case, ports: Ports) -> Option<VeilProcess> {
    if case.sections.contains("enable_landlock = true")
        && !super::privilege_tests::landlock_started(&mut veil, ports.clear)
    {
        return None;
    }
    Some(veil)
}

#[cfg(not(target_os = "linux"))]
fn sandbox_started(veil: VeilProcess, _case: &Case, _ports: Ports) -> Option<VeilProcess> {
    Some(veil)
}

fn run(case: Case) {
    let dir = tempfile::tempdir().unwrap();
    // `/tmp` の下の一時ディレクトリの実体（Landlock の許可に入れるパスと揃える）
    let dir_path = dir.path().canonicalize().unwrap();
    let dir = dir_path.as_path();
    make_releases(dir);
    let (cert, key) = write_self_signed(dir);
    let ports = Ports::alloc();
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        config(ports, &cert, &key, dir, &case, !case.added_by_reload),
    )
    .unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    let Some(veil) = sandbox_started(veil, &case, ports) else {
        return;
    };
    assert!(
        wait_for_port(ports.clear, Duration::from_secs(30))
            && wait_for_port(ports.tls, Duration::from_secs(10)),
        "{}: {}",
        case.name,
        veil.log()
    );
    if case.added_by_reload {
        assert_eq!(
            http1_get(ports.clear, "/index.html").unwrap().text(),
            "no-file-route"
        );
        std::fs::write(&cfg_path, config(ports, &cert, &key, dir, &case, true)).unwrap();
        reload(&veil, &case);
    }
    assert_serves(ports, 1, "at startup", &case, &veil);

    // FreeBSD の起動時に開いたディレクトリのルートは、再起動まで起動時の先（B-547）
    let follows = !(cfg!(target_os = "freebsd") && !case.memory && !case.added_by_reload);
    for n in 2..=3 {
        switch_link(dir, n);
        // リロードまでは新しい先を配信しない（起動時に dirfd を開いたルート・メモリのモードは読み込んだ時の先を返し
        // 続ける。リロードで足したルートは名前で開くので、封じ込めの検査が断ることもある）
        std::thread::sleep(Duration::from_millis(300));
        let want_old = format!("release-{}", if follows { n - 1 } else { 1 });
        let new = format!("release-{n}");
        for (p, status, body) in fetch_all(ports) {
            assert_ne!(
                body,
                new,
                "{}: {p:?} served the new target before the reload ({status})\n{}",
                case.name,
                veil.log()
            );
            if cfg!(any(target_os = "linux", target_os = "freebsd")) && !case.added_by_reload {
                assert!(
                    status == 200 && body == want_old,
                    "{}: before the reload {p:?} returned {status} {body:?}, want 200 {want_old:?}\n{}",
                    case.name,
                    veil.log()
                );
            }
        }
        reload(&veil, &case);
        assert_serves(
            ports,
            if follows { n } else { 1 },
            "after the reload",
            &case,
            &veil,
        );
    }

    let log = veil.log();
    assert!(
        !log.contains("Permission denied"),
        "{}: the log contains Permission denied\n{log}",
        case.name
    );
    if case.sections.contains("enable_seccomp = true") {
        assert!(
            log.contains("seccomp: mode=Filter"),
            "{}: seccomp was not applied\n{log}",
            case.name
        );
    }
    // Linux: 起動時に dirfd を開いたディレクトリのルートは、リロードでその dirfd を開き直す
    if cfg!(target_os = "linux") && !case.memory && !case.added_by_reload {
        assert_eq!(
            log.matches("now refers to a different directory; reopened")
                .count(),
            2,
            "{}: the static root was not reopened on each reload\n{log}",
            case.name
        );
    }
    drop(veil);
}

/// 既定（キャッシュ無し、`mode` は既定の sendfile）
#[test]
fn b522_symlink_switch_is_followed_on_reload() {
    run(Case {
        name: "no caches",
        sections: "[performance]\nopen_file_cache_enabled = false\n".to_string(),
        memory: false,
        added_by_reload: false,
    });
}

/// `open_file_cache` と `static_file_cache` を有効にしたルート（古い先のエントリを捨てる）
#[test]
fn b522_symlink_switch_is_followed_on_reload_with_file_caches() {
    run(Case {
        name: "file caches",
        sections:
            "[performance]\nopen_file_cache_enabled = true\n[static_file_cache]\nenabled = true\n"
                .to_string(),
        memory: false,
        added_by_reload: false,
    });
}

/// `mode = "memory"`（読み込みの時にファイルを読む）
#[test]
fn b522_symlink_switch_is_followed_on_reload_in_memory_mode() {
    run(Case {
        name: "memory mode",
        sections: String::new(),
        memory: true,
        added_by_reload: false,
    });
}

/// リロードで足したルート（起動時に dirfd を開いていない。名前で開いて、読み込みの時に解決した先で封じ込めを検査する）
#[test]
fn b522_symlink_switch_is_followed_on_reload_for_a_route_added_by_reload() {
    for caches in [false, true] {
        run(Case {
            name: if caches {
                "added by reload, file caches"
            } else {
                "added by reload, no caches"
            },
            sections: format!(
                "[performance]\nopen_file_cache_enabled = {caches}\n[static_file_cache]\nenabled = {caches}\n"
            ),
            memory: false,
            added_by_reload: true,
        });
    }
}

/// seccomp（filter）と Landlock（新しい先は許可の中）の下でも、リロードのスレッドがルートを開き直せる
#[cfg(target_os = "linux")]
#[test]
fn b522_symlink_switch_is_followed_on_reload_under_seccomp_and_landlock() {
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    for allowed in ["/etc", "/usr", "/lib", "/lib64"] {
        if tmp.starts_with(allowed) {
            eprintln!(
                "skipped: the temporary directory {} is under the allowed path {allowed}",
                tmp.display()
            );
            return;
        }
    }
    // 読み取りの許可は試験のディレクトリ（`current` と `releases` の親）だけ。書き込みの許可は空（既定の `/tmp` は
    // 読み取りも許す）。ログは標準出力へ出す
    run(Case {
        name: "seccomp and landlock",
        sections: "[performance]\nopen_file_cache_enabled = true\n[static_file_cache]\nenabled = true\n\
                   [security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\nenable_landlock = true\n\
                   landlock_read_paths = [\"{DIR}\", \"/etc\", \"/usr\", \"/lib\", \"/lib64\"]\n\
                   landlock_write_paths = []\n"
            .to_string(),
        memory: false,
        added_by_reload: false,
    });
}
