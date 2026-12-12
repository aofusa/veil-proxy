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
//!
//! B-546（Linux）: `watch = true` なら、リンクの付け替えをリロード無しで追う（ディスクの監視のスレッドがリロードと同じ
//! 関数でルートの dirfd を開き直す）。以前は監視が世代を進めても、作り直すエントリは古い dirfd から開いていた。
//! - 付け替え（`releases/2`）・戻す（`releases/1`）・まだ無い先（前の先のまま、警告 1 回）→ 作ると追う。キャッシュの
//!   有無の両方。`watch` が無ければリロードまで追わない（今までどおり）。
//! - seccomp と Landlock の下: 許可の中の付け替えは追う。許可の外への付け替えは、監視のスレッド（Landlock の中）が
//!   開けないので前の先のまま警告し、リロード（リロードのスレッドは Landlock の外）の後はワーカーが読めずに 404。
//!   リロードで初めて監視を付けた（監視のスレッドをリロードのスレッドが作った）ときも同じ。
//!
//! B-583（Linux）: `watch = true` なら `path` の途中の段のシンボリックリンク（`current/public` の `current`）の付け替えも
//! リロード無しで追う。先がまだ無ければ先が現れたときに追う。seccomp と Landlock の下でも同じ。
//!
//! B-584: 監視が追った付け替えの後のリロードは、同じ付け替えをもう一度数えない（キャッシュを捨て直さない）。圧縮結果の
//! キャッシュは、大きさと更新時刻が同じ別のファイル（名前を差し替えた先）へ前のファイルの圧縮結果を返さない。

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
    point_current(dir, Path::new(&format!("releases/{n}")));
}

/// `current` を `target` へ付け替える（`ln -sfn <target> current.tmp && mv -T current.tmp current` と同じ）
fn point_current(dir: &Path, target: &Path) {
    let tmp = dir.join("current.tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).unwrap();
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

// ============================================================================
// B-546: `watch = true` なら、リンクの付け替えをリロード無しで追う（Linux）
// ============================================================================

/// 付け替えでルートの dirfd を開き直した印（`cache::resolve` の info。リロードと監視で同じ関数）
#[cfg(target_os = "linux")]
const REOPENED: &str = "now refers to a different directory; reopened";
/// 付け替えた先を開けなかった警告（`cache::watch`）
#[cfg(target_os = "linux")]
const SWITCH_FAILED: &str = "was switched to a target that cannot be opened as a directory";
/// リロードがルートのパスの指す先が変わったと数えて静的配信のキャッシュを捨てた印（`cache::resolve` の info）
#[cfg(target_os = "linux")]
const ROOT_MOVED: &str = "now refers to a different directory or file; cached entries are dropped";
/// 監視が付け替えを追うまで待つ上限（debug ビルド・全プロトコル。普通は 1 秒かからない）
#[cfg(target_os = "linux")]
const FOLLOW_WAIT: Duration = Duration::from_secs(20);

/// `open_file_cache`・`static_file_cache` の有無と、両方の `watch`
#[cfg(target_os = "linux")]
fn watch_sections(caches: bool, watch: bool) -> String {
    format!(
        "[performance]\nopen_file_cache_enabled = {caches}\nopen_file_cache_watch = {watch}\n\
         [static_file_cache]\nenabled = {caches}\nwatch = {watch}\n"
    )
}

/// 試験のリリースの `index.html` の更新時刻を揃える。どのリリースの `index.html` も大きさが同じ（`release-<n>`）なので、
/// 大きさと更新時刻では見分けられない（更新時刻を揃える再現可能なビルドと同じ）。揃えないと、同じ時刻の刻みに書いた
/// かどうかで結果が変わる
#[cfg(target_os = "linux")]
fn same_mtime(file: &Path) {
    let t = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// 起動した veil と試験のディレクトリ
#[cfg(target_os = "linux")]
struct Fixture {
    _tmp: tempfile::TempDir,
    dir: std::path::PathBuf,
    ports: Ports,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    veil: VeilProcess,
}

#[cfg(target_os = "linux")]
impl Fixture {
    /// `releases/1`〜`3`・`current -> releases/1` を作り、`case` の設定で起動する（Landlock が使えなければ `None`）
    fn start(case: &Case) -> Option<Self> {
        let tmp = tempfile::tempdir().unwrap();
        // `/tmp` の下の一時ディレクトリの実体（Landlock の許可に入れるパスと揃える）
        let dir = tmp.path().canonicalize().unwrap();
        make_releases(&dir);
        for n in 1..=3 {
            same_mtime(&dir.join("releases").join(n.to_string()).join("index.html"));
        }
        let (cert, key) = write_self_signed(&dir);
        let ports = Ports::alloc();
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, config(ports, &cert, &key, &dir, case, true)).unwrap();
        let veil = sandbox_started(VeilProcess::spawn(&cfg_path, &[], &[]), case, ports)?;
        assert!(
            wait_for_port(ports.clear, Duration::from_secs(30))
                && wait_for_port(ports.tls, Duration::from_secs(10)),
            "{}: {}",
            case.name,
            veil.log()
        );
        assert_serves(ports, 1, "at startup", case, &veil);
        Some(Self {
            _tmp: tmp,
            dir,
            ports,
            cert,
            key,
            cfg_path,
            veil,
        })
    }

    /// 設定を `case` に書き換えてリロードする
    fn reload_as(&self, case: &Case) {
        std::fs::write(
            &self.cfg_path,
            config(self.ports, &self.cert, &self.key, &self.dir, case, true),
        )
        .unwrap();
        reload(&self.veil, case);
    }

    /// 全プロトコルが `200 want` を返すまで待つ（リロードはしない）
    fn wait_serves(&self, want: &str, what: &str, case: &Case) {
        let mut last = Vec::new();
        let ok = wait_until(FOLLOW_WAIT, || {
            last = fetch_all(self.ports);
            last.iter()
                .all(|(_, status, body)| *status == 200 && body == want)
        });
        assert!(
            ok,
            "{}: {what}: not every protocol returned 200 {want:?} within {FOLLOW_WAIT:?}: {last:?}\n{}",
            case.name,
            self.veil.log()
        );
    }

    /// `period` の間、全プロトコルが `200 want` を返し続ける
    fn keeps_serving(&self, want: &str, period: Duration, what: &str, case: &Case) {
        let deadline = std::time::Instant::now() + period;
        loop {
            for (p, status, body) in fetch_all(self.ports) {
                assert!(
                    status == 200 && body == want,
                    "{}: {what}: {p:?} returned {status} {body:?}, want 200 {want:?}\n{}",
                    case.name,
                    self.veil.log()
                );
            }
            if std::time::Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// 全プロトコルが `200 want` を返すまで待つ。待つ間の応答は全部 `200 want` か `200 old`（付け替えを追うまでの間も
    /// 403 を返さない）
    fn follows_without_refusal(&self, want: &str, old: &str, what: &str, case: &Case) {
        let ok = wait_until(FOLLOW_WAIT, || {
            let all = fetch_all(self.ports);
            for (p, status, body) in &all {
                assert!(
                    *status == 200 && (body == want || body == old),
                    "{}: {what}: {p:?} returned {status} {body:?}, want 200 {want:?} (or {old:?} until the switch is followed)\n{}",
                    case.name,
                    self.veil.log()
                );
            }
            all.iter().all(|(_, _, body)| body == want)
        });
        assert!(
            ok,
            "{}: {what}: not every protocol returned {want:?} within {FOLLOW_WAIT:?}\n{}",
            case.name,
            self.veil.log()
        );
    }

    /// ログに `needle` が出るまで待つ
    fn wait_log(&self, needle: &str, case: &Case) {
        assert!(
            wait_until(FOLLOW_WAIT, || self.veil.log().contains(needle)),
            "{}: the log does not contain {needle:?}\n{}",
            case.name,
            self.veil.log()
        );
    }
}

/// `watch = true`: 付け替え・戻す・消してから作る・まだ無い先（警告 1 回）→ 作ると追う・ディレクトリを移して差し替える
#[cfg(target_os = "linux")]
fn run_watch(case: Case) {
    let Some(f) = Fixture::start(&case) else {
        return;
    };
    // リロード無しで付け替える（`ln -sfn releases/2 current.tmp && mv -T current.tmp current`）
    switch_link(&f.dir, 2);
    f.wait_serves("release-2", "after switching to releases/2", &case);
    switch_link(&f.dir, 1);
    f.wait_serves("release-1", "after switching back to releases/1", &case);
    // 消してから作る（`rm current && ln -s releases/3 current`）
    std::fs::remove_file(f.dir.join("current")).unwrap();
    std::os::unix::fs::symlink("releases/3", f.dir.join("current")).unwrap();
    f.wait_serves(
        "release-3",
        "after re-creating the link to releases/3",
        &case,
    );
    // まだ無い先: 前の先のまま配信し、警告は 1 回
    switch_link(&f.dir, 4);
    f.wait_log(SWITCH_FAILED, &case);
    f.keeps_serving(
        "release-3",
        Duration::from_secs(1),
        "while releases/4 does not exist",
        &case,
    );
    // 作ると追う（ディレクトリを作ってから中身を書く）
    let r4 = f.dir.join("releases").join("4");
    std::fs::create_dir(&r4).unwrap();
    std::fs::write(r4.join("index.html"), "release-4").unwrap();
    same_mtime(&r4.join("index.html"));
    f.wait_serves("release-4", "after releases/4 was created", &case);
    // リンクを消して、ディレクトリそのものを `current` へ移す（`mv next current`）
    let next = f.dir.join("next");
    std::fs::create_dir(&next).unwrap();
    std::fs::write(next.join("index.html"), "release-5").unwrap();
    same_mtime(&next.join("index.html"));
    std::fs::remove_file(f.dir.join("current")).unwrap();
    std::fs::rename(&next, f.dir.join("current")).unwrap();
    f.wait_serves(
        "release-5",
        "after moving a directory to the name of the root",
        &case,
    );

    let log = f.veil.log();
    assert_eq!(
        log.matches(SWITCH_FAILED).count(),
        1,
        "{}: want one warning for the switch to a missing target\n{log}",
        case.name
    );
    // 開き直しはリロードと同じ関数（2・1・3・4・移したディレクトリの 5 回）
    assert_eq!(
        log.matches(REOPENED).count(),
        5,
        "{}: the static root was not reopened on each switch\n{log}",
        case.name
    );
    assert!(
        !log.contains("Failed to reload configuration") && !log.contains("Permission denied"),
        "{}: unexpected errors\n{log}",
        case.name
    );

    // B-584: 監視が追った付け替えの後のリロードは、同じ付け替えを数え直さない（ルートの指す先の記録を監視が開き直したときに
    // 書き換える）。以前は起動時の記録（releases/1）と比べて「別のディレクトリを指すようになった」と info を出し、静的配信の
    // キャッシュを全部捨て直した
    reload(&f.veil, &case);
    assert_serves(
        f.ports,
        5,
        "after a reload that follows the watched switches",
        &case,
        &f.veil,
    );
    let log = f.veil.log();
    assert!(
        !log.contains(ROOT_MOVED),
        "{}: the reload counted a switch the watch had already followed\n{log}",
        case.name
    );
    assert_eq!(
        log.matches(REOPENED).count(),
        5,
        "{}: the reload reopened a root the watch had already reopened\n{log}",
        case.name
    );
}

/// `open_file_cache` と `static_file_cache` を有効にして、両方とも `watch = true`
#[cfg(target_os = "linux")]
#[test]
fn b546_watch_follows_symlink_switch_without_reload() {
    run_watch(Case {
        name: "watch, file caches",
        sections: watch_sections(true, true),
        memory: false,
        added_by_reload: false,
    });
}

/// キャッシュ無しで `watch = true`（監視はキャッシュの有無に関わらず付き、静的ルートの dirfd を開き直す）
#[cfg(target_os = "linux")]
#[test]
fn b546_watch_follows_symlink_switch_without_reload_without_file_caches() {
    run_watch(Case {
        name: "watch, no file caches",
        sections: watch_sections(false, true),
        memory: false,
        added_by_reload: false,
    });
}

/// `watch` が無ければ、付け替えはリロードまで追わない（今までどおり。B-522）
#[cfg(target_os = "linux")]
#[test]
fn b546_without_watch_symlink_switch_waits_for_reload() {
    for caches in [true, false] {
        let case = Case {
            name: if caches {
                "no watch, file caches"
            } else {
                "no watch, no file caches"
            },
            sections: watch_sections(caches, false),
            memory: false,
            added_by_reload: false,
        };
        let Some(f) = Fixture::start(&case) else {
            return;
        };
        switch_link(&f.dir, 2);
        // 監視が追うのにかかる時間より長く見る
        f.keeps_serving(
            "release-1",
            Duration::from_secs(2),
            "before the reload without watch",
            &case,
        );
        reload(&f.veil, &case);
        assert_serves(f.ports, 2, "after the reload", &case, &f.veil);
        let log = f.veil.log();
        assert_eq!(
            log.matches(REOPENED).count(),
            1,
            "{}: want one reopen (on the reload)\n{log}",
            case.name
        );
    }
}

/// リロードで足したルート（起動時に dirfd を開いていない。名前で開き、最後の読み込みで解決した先で封じ込めを検査する）は、
/// `watch = true` でもリンクの付け替えをリロードまで追わない: 監視がエントリを作り直させると、新しい先のファイルは封じ込めの
/// 外になって 403。リロードの後は新しい先（B-522）
#[cfg(target_os = "linux")]
#[test]
fn b546_watch_on_a_route_added_by_reload_needs_a_reload() {
    let case = Case {
        name: "watch, route added by a reload",
        sections: watch_sections(true, true),
        memory: false,
        added_by_reload: true,
    };
    let dir_tmp = tempfile::tempdir().unwrap();
    let dir = dir_tmp.path().canonicalize().unwrap();
    make_releases(&dir);
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, config(ports, &cert, &key, &dir, &case, false)).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(ports.clear, Duration::from_secs(30))
            && wait_for_port(ports.tls, Duration::from_secs(10)),
        "{}",
        veil.log()
    );
    std::fs::write(&cfg_path, config(ports, &cert, &key, &dir, &case, true)).unwrap();
    reload(&veil, &case);
    assert_serves(
        ports,
        1,
        "after the reload that added the route",
        &case,
        &veil,
    );
    switch_link(&dir, 2);
    let mut last = Vec::new();
    let refused = wait_until(FOLLOW_WAIT, || {
        last = fetch_all(ports);
        last.iter().all(|(_, status, _)| *status == 403)
    });
    assert!(
        refused,
        "{}: after the switch every protocol should return 403 until a reload: {last:?}\n{}",
        case.name,
        veil.log()
    );
    reload(&veil, &case);
    assert_serves(ports, 2, "after the next reload", &case, &veil);
}

/// 一時ディレクトリが Landlock の試験で許す既定のパス（`/etc` 等）の下にあるか（あれば許可の外を作れないので試験を飛ばす）
#[cfg(target_os = "linux")]
fn tmp_under_allowed_paths() -> bool {
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    for allowed in ["/etc", "/usr", "/lib", "/lib64"] {
        if tmp.starts_with(allowed) {
            eprintln!(
                "skipped: the temporary directory {} is under the allowed path {allowed}",
                tmp.display()
            );
            return true;
        }
    }
    false
}

/// seccomp（filter）と Landlock（読み取りの許可は試験のディレクトリと実行に要る場所だけ）の節
#[cfg(target_os = "linux")]
fn sandbox_sections() -> &'static str {
    "[security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\nenable_landlock = true\n\
     landlock_read_paths = [\"{DIR}\", \"/etc\", \"/usr\", \"/lib\", \"/lib64\"]\n\
     landlock_write_paths = []\n"
}

// ============================================================================
// B-583: `path` の途中のシンボリックリンクの付け替えも監視が追う
// ============================================================================

/// `path = <dir>/current/public`（`current -> releases/N`。どのリリースの `public/index.html` も大きさと更新時刻が同じ）で
/// `watch = true`: `current` の付け替えをリロード無しで追う（付け替えてから追うまでの間も前の先を 200 で返す）。先がまだ無い
/// リリースへ付け替えると前のディレクトリのまま警告を 1 回出し、先が現れたら追う。その後のリロードは同じ付け替えを数え直さない。
/// キャッシュの有無の両方。
///
/// 以前は監視が最後の段 `public` の親（`current` の先＝付け替える前のリリースのディレクトリ）だけを見ていたので、`current` の
/// 付け替えを捉えず、リロードまで前の先を返した（`follows_without_refusal` が `FOLLOW_WAIT` まで待って落ちた）
#[cfg(target_os = "linux")]
fn run_link_above_last_component(sandbox: bool) {
    if sandbox && tmp_under_allowed_paths() {
        return;
    }
    for caches in [false, true] {
        let case = Case {
            name: match (sandbox, caches) {
                (false, false) => "link above the last component, no file caches",
                (false, true) => "link above the last component, file caches",
                (true, false) => {
                    "link above the last component, no file caches, seccomp and landlock"
                }
                (true, true) => "link above the last component, file caches, seccomp and landlock",
            },
            sections: format!(
                "{}{}",
                watch_sections(caches, true),
                if sandbox { sandbox_sections() } else { "" }
            ),
            memory: false,
            added_by_reload: false,
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let release = |root: &Path, n: u32| {
            let public = root.join(n.to_string()).join("public");
            std::fs::create_dir_all(&public).unwrap();
            std::fs::write(public.join("index.html"), format!("release-{n}")).unwrap();
            same_mtime(&public.join("index.html"));
        };
        for n in 1..=3 {
            release(&dir.join("releases"), n);
        }
        switch_link(&dir, 1);
        let (cert, key) = write_self_signed(&dir);
        let ports = Ports::alloc();
        let cfg_path = dir.join("config.toml");
        let current = format!("path = \"{}\"", tp(&dir.join("current")));
        let text = config(ports, &cert, &key, &dir, &case, true).replace(
            &current,
            &format!("path = \"{}\"", tp(&dir.join("current").join("public"))),
        );
        assert!(text.contains("/current/public\""), "{text}");
        std::fs::write(&cfg_path, text).unwrap();
        let Some(veil) = sandbox_started(VeilProcess::spawn(&cfg_path, &[], &[]), &case, ports)
        else {
            return;
        };
        assert!(
            wait_for_port(ports.clear, Duration::from_secs(30))
                && wait_for_port(ports.tls, Duration::from_secs(10)),
            "{}: {}",
            case.name,
            veil.log()
        );
        let f = Fixture {
            _tmp: tmp,
            dir,
            ports,
            cert,
            key,
            cfg_path,
            veil,
        };
        assert_serves(f.ports, 1, "at startup", &case, &f.veil);
        for n in 2..=3 {
            switch_link(&f.dir, n);
            f.follows_without_refusal(
                &format!("release-{n}"),
                &format!("release-{}", n - 1),
                "after switching `current` above the last component, without a reload",
                &case,
            );
        }
        // 先がまだ無いリリースへ: 前のディレクトリのまま警告し、先が現れたら追う（待つ場所は `releases`）
        switch_link(&f.dir, 4);
        f.wait_log(SWITCH_FAILED, &case);
        f.keeps_serving(
            "release-3",
            Duration::from_secs(1),
            "while the target of `current` does not exist",
            &case,
        );
        // 別の場所で作ってから名前を移す（作る途中のリリースを配信しない）
        release(&f.dir.join("staging"), 4);
        std::fs::rename(
            f.dir.join("staging").join("4"),
            f.dir.join("releases").join("4"),
        )
        .unwrap();
        f.follows_without_refusal(
            "release-4",
            "release-3",
            "after the missing target appeared",
            &case,
        );
        // 監視が追った後のリロードは、同じ付け替えを数え直さない（B-584）
        reload(&f.veil, &case);
        assert_serves(f.ports, 4, "after a reload", &case, &f.veil);
        let log = f.veil.log();
        assert_eq!(
            log.matches(REOPENED).count(),
            3,
            "{}: want one reopen per followed switch\n{log}",
            case.name
        );
        assert_eq!(
            log.matches(SWITCH_FAILED).count(),
            1,
            "{}: want one warning for the switch to the missing target\n{log}",
            case.name
        );
        assert!(
            !log.contains(ROOT_MOVED)
                && !log.contains("Permission denied")
                && !log.contains("Failed to reload configuration"),
            "{}: unexpected log lines\n{log}",
            case.name
        );
        if sandbox {
            assert!(
                log.contains("seccomp: mode=Filter"),
                "{}: seccomp was not applied\n{log}",
                case.name
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn b583_watch_follows_a_switch_of_a_link_above_the_last_component() {
    run_link_above_last_component(false);
}

/// 同じことを seccomp（filter）と Landlock の下で（途中の段をたどり、監視を付け、開き直すのは監視のスレッド〈Landlock の中〉）
#[cfg(target_os = "linux")]
#[test]
fn b583_watch_follows_a_link_above_the_last_component_under_seccomp_and_landlock() {
    run_link_above_last_component(true);
}

/// seccomp（filter）と Landlock の下。許可の中の付け替えは追う。許可の外への付け替えは、監視のスレッド（Landlock の
/// 中）が開けないので前の先のまま配信して警告し、リロードの後は（リロードのスレッドは Landlock の外で開き直すが）
/// ワーカーが許可の外を読めないので 404。`watch_from_reload` は、起動時は監視を付けず、リロードで付ける（監視の
/// スレッドを作るのはリロードのスレッド）
#[cfg(target_os = "linux")]
fn run_watch_landlock(watch_from_reload: bool) {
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
    // 許可の外のディレクトリ（試験のディレクトリとは別の一時ディレクトリ）
    let outside_tmp = tempfile::tempdir().unwrap();
    let outside = outside_tmp.path().canonicalize().unwrap().join("release");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("index.html"), "outside").unwrap();
    // 読み取りの許可は試験のディレクトリ（`current` と `releases` の親）だけ。書き込みの許可は空
    let sections = |watch: bool| {
        format!(
            "{}[security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\nenable_landlock = true\n\
             landlock_read_paths = [\"{{DIR}}\", \"/etc\", \"/usr\", \"/lib\", \"/lib64\"]\n\
             landlock_write_paths = []\n",
            watch_sections(true, watch)
        )
    };
    let case = Case {
        name: if watch_from_reload {
            "landlock, watch added by a reload"
        } else {
            "landlock, watch from startup"
        },
        sections: sections(!watch_from_reload),
        memory: false,
        added_by_reload: false,
    };
    let Some(f) = Fixture::start(&case) else {
        return;
    };
    let case = if watch_from_reload {
        let watched = Case {
            sections: sections(true),
            ..case
        };
        f.reload_as(&watched);
        watched
    } else {
        case
    };
    switch_link(&f.dir, 2);
    f.wait_serves(
        "release-2",
        "after switching to releases/2 (inside landlock_read_paths)",
        &case,
    );
    // 許可の外へ付け替える
    point_current(&f.dir, &outside);
    f.wait_log(SWITCH_FAILED, &case);
    f.keeps_serving(
        "release-2",
        Duration::from_secs(1),
        "after switching to a directory outside landlock_read_paths",
        &case,
    );
    let log = f.veil.log();
    let warning = log
        .lines()
        .find(|l| l.contains(SWITCH_FAILED))
        .unwrap_or("");
    assert!(
        warning.contains("Permission denied"),
        "{}: the warning does not say why: {warning}\n{log}",
        case.name
    );
    assert!(
        log.contains("seccomp: mode=Filter"),
        "{}: seccomp was not applied\n{log}",
        case.name
    );
    // リロードは開き直すが、ワーカーは許可の外のファイルを開けない
    reload(&f.veil, &case);
    for (p, status, body) in fetch_all(f.ports) {
        assert!(
            status == 404 && body != "outside",
            "{}: after the reload {p:?} returned {status} {body:?}, want 404\n{}",
            case.name,
            f.veil.log()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn b546_watch_under_seccomp_and_landlock() {
    run_watch_landlock(false);
}

/// リロードで初めて監視を付けたとき（監視のスレッドはリロードのスレッドが作る）も、監視のスレッドは Landlock の中
#[cfg(target_os = "linux")]
#[test]
fn b546_watch_added_by_reload_runs_inside_landlock() {
    run_watch_landlock(true);
}

/// B-584: 圧縮結果のキャッシュは、大きさと更新時刻が同じ別のファイルへ前のファイルの圧縮結果を返さない（どのファイルか
/// 〈装置と inode〉も比べる）。名前の差し替え（`rsync` のように一時ファイルへ書いて更新時刻を写してから `rename`）で
/// 入れ替えたファイルに、監視の無いルートで当てる。本体は静的コンテンツキャッシュの上限より大きくして本体のキャッシュを
/// 通さない（本体が入れ替わると圧縮結果も捨てるので、本体がキャッシュに入る大きさでは前から起きない）。以前は
/// `valid_duration_secs` まで前のファイルの圧縮結果を返した（差し替えの後の要求が全部 `old-...` を返した）
#[cfg(all(feature = "cache", feature = "compression"))]
#[test]
fn b584_compressed_cache_tells_apart_files_with_the_same_size_and_mtime() {
    fn gunzip(data: &[u8]) -> String {
        use std::io::Read;
        let mut out = String::new();
        flate2::read::GzDecoder::new(data)
            .read_to_string(&mut out)
            .expect("gzip body");
        out
    }
    // 同じ更新時刻・同じ大きさ（40 バイト）で中身が違うファイル
    fn put(path: &Path, text: &str) {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    let old = format!("old-{}", "a".repeat(36));
    let new = format!("new-{}", "b".repeat(36));
    assert_eq!(old.len(), new.len());
    put(&www.join("app.txt"), &old);
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[performance]
open_file_cache_enabled = false
[static_file_cache]
enabled = true
max_file_size_bytes = 16
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
[route.compression]
enabled = true
preferred_encodings = ["gzip"]
min_size = 1
"#,
        listeners = listeners_toml(ports, &cert, &key),
        www = tp(&www),
    );
    let veil = spawn_config(&dir, ports, &config);
    let check = |p: Proto, want: &str, what: &str| {
        let r = fetch(
            p,
            ports,
            "GET",
            "/app.txt",
            &[("accept-encoding", "gzip")],
            b"",
        );
        assert!(
            r.status == 200 && r.header("content-encoding") == Some("gzip"),
            "{what}: {p:?} returned {} {:?}\n{}",
            r.status,
            r.headers,
            veil.log()
        );
        let body = gunzip(&r.body);
        assert_eq!(body, want, "{what}: {p:?}\n{}", veil.log());
    };
    for p in all_protos() {
        check(p, &old, "before the file was replaced");
    }
    put(&www.join("app.txt"), &new);
    for p in all_protos() {
        check(
            p,
            &new,
            "after the file was replaced by one of the same size and mtime",
        );
    }
    // B-584 の見直し（N11）: 上の確かめでは最初の HTTP/1.1 が作り直した結果に後のプロトコルが当たるだけで、HTTP/2・HTTP/3 の
    // 「どのファイルか」の比べ方を通らない。プロトコルごとに置き換えてから、そのプロトコルで最初に求める（置き換えるファイルは
    // 前のファイルがまだ在るうちに作るので、直前のファイルと inode の番号が重ならない）
    for (i, p) in all_protos().into_iter().enumerate() {
        let text = format!("n{i:02}-{}", "c".repeat(36));
        assert_eq!(text.len(), old.len());
        put(&www.join("app.txt"), &text);
        check(
            p,
            &text,
            "after a replacement asked first over this protocol",
        );
    }
}
