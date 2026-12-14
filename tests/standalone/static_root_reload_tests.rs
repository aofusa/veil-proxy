//! B-522: File のルートの `path` がシンボリックリンク（`current -> releases/1`）のとき、リンクを付け替えて設定を
//! リロード（SIGHUP）すると、新しい先を配信する。以前は再起動するまで古い先を配信し続けた（起動時に開いた静的ルートの
//! dirfd を開き直さず、リロードのスレッドのメモも前の解決を持ち続けた）。
//!
//! - リンクの先は設定の読み込み（起動・リロード）の時に開く（B-621: ルートのハンドル）。付け替えてからリロードまでは
//!   読み込んだ時の先を 200 で返し続ける（どの OS でも。リロードで足したルートも）。
//! - リロードの後は HTTP/1.1・h2c・HTTP/2・HTTP/3 で新しい先を返す。2 回目の付け替え（`releases/3`）も追う。
//! - キャッシュ（`open_file_cache`・`static_file_cache`）の有無、`mode = "memory"`、リロードで足したルート、seccomp（filter）
//!   と Landlock の下でも同じ。
//! - B-621: FreeBSD（capability mode の外）もリロードでルートを開き直す（B-547 の起動時の dirfd の表は使わない。
//!   FreeBSD では未実行）。
//!
//! B-546（Linux）: `watch = true` なら、リンクの付け替えをリロード無しで追う（ディスクの監視のスレッドがルートの新しい
//! ハンドルを開いてスロットに置く。B-621）。以前は監視が世代を進めても、作り直すエントリは古い dirfd から開いていた。
//! リロードで足したルートも同じ（B-582。以前はリロードまで 403）。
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
    /// 起動時は File のルートを持たず、最初のリロードで足す（起動時に開いていないルート）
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

    for n in 2..=3 {
        switch_link(dir, n);
        // リロードまでは新しい先を配信しない（読み込みで開いたルートのハンドル・メモリのモードは読み込んだ時の先を返し
        // 続ける。B-621: リロードで足したルートも、どの OS でも）
        std::thread::sleep(Duration::from_millis(300));
        let want_old = format!("release-{}", n - 1);
        for (p, status, body) in fetch_all(ports) {
            assert!(
                status == 200 && body == want_old,
                "{}: before the reload {p:?} returned {status} {body:?}, want 200 {want_old:?}\n{}",
                case.name,
                veil.log()
            );
        }
        reload(&veil, &case);
        assert_serves(ports, n, "after the reload", &case, &veil);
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
    // B-621: リロードは指す先の変わったルートの新しいハンドルを開く（付け替え 1 回につき 1 回知らせる。メモリのモードは
    // ハンドルを持たない）
    if !case.memory {
        assert_eq!(
            log.matches(REOPENED).count(),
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

/// リロードで足したルート（起動時に開いていない。B-621: リロードの読み込みでハンドルを開く）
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
// B-546: `watch = true` なら、リンクの付け替えをリロード無しで追う
// ============================================================================
//
// どの unix でも動かす: 監視を使わない試験、監視の最後の段の付け替え（kqueue も捉える）、封じ込め（要求はルートの
// ハンドルの下だけを開く。1 段ずつ開く OS でも同じに成り立つこと）。Linux だけ: まだ無い先が現れるのを待つ監視（inotify の
// 待ちの watch）・途中の段のリンクの監視（B-583。inotify）・seccomp と Landlock・探索の権限だけのディレクトリを通る経路
// （`openat2`・`O_PATH`。B-604）

/// 付け替えでルートの新しいハンドルを開いた印（`cache::root` の info。リロードと監視で同じ文）
const REOPENED: &str = "; new requests are served from there";
/// 付け替えた先を開けなかった警告（`cache::watch`）
#[cfg(target_os = "linux")]
const SWITCH_FAILED: &str = "was switched to a target that cannot be opened as a directory";
/// 監視が付け替えを追うまで待つ上限（debug ビルド・全プロトコル。普通は 1 秒かからない）
const FOLLOW_WAIT: Duration = Duration::from_secs(20);

/// `open_file_cache`・`static_file_cache` の有無と、両方の `watch`
fn watch_sections(caches: bool, watch: bool) -> String {
    format!(
        "[performance]\nopen_file_cache_enabled = {caches}\nopen_file_cache_watch = {watch}\n\
         [static_file_cache]\nenabled = {caches}\nwatch = {watch}\n"
    )
}

/// 試験のリリースの `index.html` の更新時刻を揃える。どのリリースの `index.html` も大きさが同じ（`release-<n>`）なので、
/// 大きさと更新時刻では見分けられない（更新時刻を揃える再現可能なビルドと同じ）。揃えないと、同じ時刻の刻みに書いた
/// かどうかで結果が変わる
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
struct Fixture {
    _tmp: tempfile::TempDir,
    dir: std::path::PathBuf,
    ports: Ports,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    veil: VeilProcess,
}

impl Fixture {
    /// `releases/1`〜`3`・`current -> releases/1` を作り、`case` の設定で起動する（Landlock が使えなければ `None`）。
    /// `added_by_reload` ならファイルのルート無しで起動する（`reload_as` で足す）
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
        std::fs::write(
            &cfg_path,
            config(ports, &cert, &key, &dir, case, !case.added_by_reload),
        )
        .unwrap();
        let veil = sandbox_started(VeilProcess::spawn(&cfg_path, &[], &[]), case, ports)?;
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
        } else {
            assert_serves(ports, 1, "at startup", case, &veil);
        }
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
    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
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
    // 付け替えを追うたびに 1 回（2・1・3・4・移したディレクトリの 5 回。リロードと同じ文）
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

/// キャッシュ無しで `watch = true`（監視はキャッシュの有無に関わらず付き、ルートの新しいハンドルを開く）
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

/// 一時ディレクトリが Landlock の試験で許す既定のパス（`/etc` 等）の下にあるか（あれば許可の外を作れないので試験を飛ばす）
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
fn sandbox_sections() -> &'static str {
    "[security]\nenable_seccomp = true\nseccomp_mode = \"filter\"\nenable_landlock = true\n\
     landlock_read_paths = [\"{DIR}\", \"/etc\", \"/usr\", \"/lib\", \"/lib64\"]\n\
     landlock_write_paths = []\n"
}

// ============================================================================
// B-582・B-621: リロードで足したルート・外したルート
// ============================================================================

/// リロードで足したルートの付け替えを追う: `watch` が無ければ次のリロードで、`watch = true` ならリロード無しで。どちらも
/// 付け替えてから追うまでの間に 403 を返さない（前の先か新しい先を 200 で返す）。キャッシュの有無の両方。足したリロードの
/// 読み込みがルートのハンドルを開き、付け替えはリロード（`watch` 無し）か監視（`watch = true`）が新しいハンドルを置く（B-621）。
///
/// 以前は（`LINUX_ROOTS` が起動時に 1 回だけ作る `OnceLock` で）リロードで足したルートは dirfd の表に無く、名前で開いて最後の
/// 読み込みで解決した先で封じ込めを検査したので、付け替えると次のリロードまで全プロトコルが 403 を返した（`watch` が無い
/// ときは付け替えの直後の `keeps_serving`、`watch = true` のときは `follows_without_refusal` が 403 で落ちた）
fn run_added_by_reload(watch: bool, sandbox: bool) {
    if sandbox && tmp_under_allowed_paths() {
        return;
    }
    for caches in [false, true] {
        let case = Case {
            name: match (watch, caches) {
                (false, false) => "added by a reload, no watch, no file caches",
                (false, true) => "added by a reload, no watch, file caches",
                (true, false) => "added by a reload, watch, no file caches",
                (true, true) => "added by a reload, watch, file caches",
            },
            sections: format!(
                "{}{}",
                watch_sections(caches, watch),
                if sandbox { sandbox_sections() } else { "" }
            ),
            memory: false,
            added_by_reload: true,
        };
        let Some(f) = Fixture::start(&case) else {
            return;
        };
        f.reload_as(&case);
        assert_serves(
            f.ports,
            1,
            "after the reload that added the route",
            &case,
            &f.veil,
        );
        for n in 2..=3 {
            switch_link(&f.dir, n);
            let old = format!("release-{}", n - 1);
            let new = format!("release-{n}");
            if watch {
                f.follows_without_refusal(&new, &old, "after the switch without a reload", &case);
            } else {
                // 監視が追うのにかかる時間より長く、前の先を返し続ける（以前は 403）
                f.keeps_serving(
                    &old,
                    Duration::from_secs(2),
                    "after the switch, before the next reload",
                    &case,
                );
                reload(&f.veil, &case);
                assert_serves(f.ports, n, "after the next reload", &case, &f.veil);
            }
        }
        let log = f.veil.log();
        // 付け替えごとに 1 回（`watch` は監視、無ければリロードが新しいハンドルを開く）
        assert_eq!(
            log.matches(REOPENED).count(),
            2,
            "{}: the added root was not reopened on each switch\n{log}",
            case.name
        );
        assert!(
            !log.contains("Permission denied")
                && !log.contains("cannot open static root")
                && !log.contains("Failed to reload configuration"),
            "{}: unexpected errors\n{log}",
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

/// (a) `watch` が無い: リロードで足したルートは、付け替えの後も次のリロードまで前の先を返し、リロードで新しい先へ
#[test]
fn b582_route_added_by_reload_follows_a_switch_on_the_next_reload() {
    run_added_by_reload(false, false);
}

/// (b) `watch = true`: リロードで足したルートの付け替えを、監視がリロード無しで追う（監視は足したリロードのルートのスロットへ
/// 新しいハンドルを置く）
#[test]
fn b582_watch_follows_a_switch_of_a_route_added_by_reload() {
    run_added_by_reload(true, false);
}

/// 入れ子のルートの設定: 外側 `site`（`/*`）と、`inner` なら内側 `site/b`（`/b/*`。先に書く）
fn nested_config(
    ports: Ports,
    cert: &Path,
    key: &Path,
    dir: &Path,
    sections: &str,
    inner: bool,
) -> String {
    let site = dir.join("site");
    let inner_route = if inner {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/b/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            tp(&site.join("b"))
        )
    } else {
        String::new()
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
{inner_route}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{site}"
"#,
        tls = ports.tls,
        clear = ports.clear,
        cert = tp(cert),
        key = tp(key),
        sections = sections.replace("{DIR}", &tp(dir)),
        site = tp(&site),
    )
}

/// (c) リロードで外した入れ子のルート（`site/b`）の後、外側のルート（`site`）の要求はその下も外側のハンドルから今の
/// ファイルを開く（B-621: 要求は自分のルートのハンドルの下だけを開き、パスでルートを選ばない）。
///
/// 以前は外したルートが表に残り、HTTP/1.1 は外側のルートの要求でも（深い順に前方一致した）外したルートの dirfd で開いた
/// ので、外した後に `site/b` を別のディレクトリに差し替えても、HTTP/1.1 だけ前のディレクトリ（`inner-1`）を返した
fn run_nested_root_removed(sandbox: bool) {
    if sandbox && tmp_under_allowed_paths() {
        return;
    }
    let case = Case {
        name: if sandbox {
            "nested root removed by a reload, seccomp and landlock"
        } else {
            "nested root removed by a reload"
        },
        sections: format!(
            "[performance]\nopen_file_cache_enabled = false\n{}",
            if sandbox { sandbox_sections() } else { "" }
        ),
        memory: false,
        added_by_reload: false,
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let site = dir.join("site");
    // 差し替える前後のファイルは大きさと更新時刻を揃える（どのファイルかだけが違う）
    for (sub, body) in [("b", "inner-1"), ("b-next", "inner-2")] {
        std::fs::create_dir_all(site.join(sub)).unwrap();
        std::fs::write(site.join(sub).join("index.html"), body).unwrap();
        same_mtime(&site.join(sub).join("index.html"));
    }
    std::fs::write(site.join("index.html"), "outer").unwrap();
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        nested_config(ports, &cert, &key, &dir, &case.sections, true),
    )
    .unwrap();
    let Some(veil) = sandbox_started(VeilProcess::spawn(&cfg_path, &[], &[]), &case, ports) else {
        return;
    };
    assert!(
        wait_for_port(ports.clear, Duration::from_secs(30))
            && wait_for_port(ports.tls, Duration::from_secs(10)),
        "{}: {}",
        case.name,
        veil.log()
    );
    let expect = |want: &str, what: &str| {
        for p in all_protos() {
            let r = fetch(p, ports, "GET", "/b/index.html", &[], b"");
            assert!(
                r.status == 200 && r.text() == want,
                "{}: {what}: {p:?} returned {} {:?}, want 200 {want:?}\n{}",
                case.name,
                r.status,
                r.text(),
                veil.log()
            );
        }
    };
    expect("inner-1", "with the nested route");
    // 内側のルートを外す（`/b/index.html` は外側のルートが返す）
    std::fs::write(
        &cfg_path,
        nested_config(ports, &cert, &key, &dir, &case.sections, false),
    )
    .unwrap();
    reload(&veil, &case);
    expect("inner-1", "after the reload that removed the nested route");
    // 外したルートのディレクトリを差し替える（`mv b b-old && mv b-next b`）
    std::fs::rename(site.join("b"), site.join("b-old")).unwrap();
    std::fs::rename(site.join("b-next"), site.join("b")).unwrap();
    expect(
        "inner-2",
        "after replacing the directory of the removed route",
    );
    let log = veil.log();
    assert!(
        !log.contains("Permission denied") && !log.contains("Failed to reload configuration"),
        "{}: unexpected errors\n{log}",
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

#[test]
fn b582_outer_root_sees_current_files_after_a_nested_root_is_removed() {
    run_nested_root_removed(false);
}

/// (d) (a)・(b)・(c) を seccomp（filter）と Landlock の下で（足したルートを開くのはリロードのスレッド〈Landlock の外〉、
/// 付け替えを追って新しいハンドルを開くのは監視のスレッド〈Landlock の中〉）
#[cfg(target_os = "linux")]
#[test]
fn b582_routes_added_and_removed_by_reload_under_seccomp_and_landlock() {
    run_added_by_reload(false, true);
    run_added_by_reload(true, true);
    run_nested_root_removed(true);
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
            !log.contains("Permission denied") && !log.contains("Failed to reload configuration"),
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

// ============================================================================
// B-595・B-621: 要求は自分のルートのハンドルの下だけを開く
// ============================================================================

/// 入れ子のルートの試験の `[server]`・`[tls]`・`[http3]`（リロードの完了を待てるようにログは info）
fn listeners_info(ports: Ports, cert: &Path, key: &Path) -> String {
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
"#,
        tls = ports.tls,
        clear = ports.clear,
        cert = tp(cert),
        key = tp(key),
    )
}

/// root で動いているか（ディレクトリの権限が効かないので、権限で作る試験を飛ばす）
fn running_as_root() -> bool {
    // SAFETY: 引数の無い問い合わせ
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        eprintln!("skipped: running as root (directory permissions are not enforced)");
    }
    root
}

/// 試験の終わりに（落ちても）ディレクトリの権限を戻す（一時ディレクトリを消せるように）
struct RestoreMode(std::path::PathBuf);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// B-595: 開けない内側のルート（読み取りの権限の無い `site/pub`）の要求は 404 で、外側のルートのハンドルを借りない。
/// 内側のルートの外（外側のルートの中）を指す `pub/link -> ../private/secret.txt` を、外側のルート（`/*`）の HTTP/2・HTTP/3 で
/// 先に求め（外側のルートの方針では返してよい）、次に内側のルート（`/inner/*`）の全プロトコルで求める。内側のルートは返さない。
///
/// 以前は外側のルートの要求が外側の dirfd で開いたものを共有のキャッシュへ入れ（最も深い「登録済みの」ルートが外側だった
/// ので共有してよいと判定した）、内側のルートの要求がヒットして 200 で返した。B-621 からはルートの開いたハンドルだけが要求を
/// 開き、開けないルートは 404（読み込みで 1 回警告する）。探索の権限は残す（`open(O_DIRECTORY)` は断られ、名前の解決は通る）
#[test]
fn b595_entry_opened_by_an_outer_route_is_not_served_to_an_unregistered_inner_route() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let site = dir.join("site");
    let public = site.join("pub");
    std::fs::create_dir_all(&public).unwrap();
    std::fs::create_dir_all(site.join("private")).unwrap();
    std::fs::write(site.join("private").join("secret.txt"), "top-secret").unwrap();
    std::os::unix::fs::symlink("../private/secret.txt", public.join("link")).unwrap();
    std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o311)).unwrap();
    let _restore = RestoreMode(public.clone());
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[performance]
open_file_cache_enabled = true
[static_file_cache]
enabled = true
[[route]]
[route.conditions]
path = "/inner/*"
[route.action]
type = "File"
path = "{public}"
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{site}"
"#,
        listeners = listeners_info(ports, &cert, &key),
        public = tp(&public),
        site = tp(&site),
    );
    let veil = spawn_config(&dir, ports, &config);
    let log = veil.log();
    let public_text = public.display().to_string();
    assert!(
        log.lines()
            .any(|l| l.contains("cannot open static root") && l.contains(&public_text)),
        "the inner root without read permission was opened, or no warning was logged\n{log}"
    );
    // 外側のルート: 外側の中を指すリンクなので返す（高速経路で外側のハンドルから開く）。探索の権限だけの `pub` を通るのは
    // Linux（`openat2`・途中の段の `O_PATH`。B-604）だけなので、ほかの OS では外側の応答を確かめずに求めるだけ（開けた
    // ならキャッシュに入る。内側のルートがそれを引かないことは同じに確かめる）
    let outer = [
        Proto::H2Tls,
        #[cfg(feature = "http3")]
        Proto::H3,
    ];
    for p in outer {
        let r = fetch(p, ports, "GET", "/pub/link", &[], b"");
        #[cfg(target_os = "linux")]
        assert!(
            r.status == 200 && r.text() == "top-secret",
            "outer route: {p:?} returned {} {:?}\n{}",
            r.status,
            r.text(),
            veil.log()
        );
        #[cfg(not(target_os = "linux"))]
        let _ = r;
    }
    // 内側のルート: 開けないルートは 404（外側のハンドルを借りない。以前の表の方式では 403）
    for p in all_protos() {
        let r = fetch(p, ports, "GET", "/inner/link", &[], b"");
        assert!(
            r.status == 404 && !r.text().contains("top-secret"),
            "inner route: {p:?} returned {} {:?}, want 404\n{}",
            r.status,
            r.text(),
            veil.log()
        );
    }
    // 警告は読み込みの 1 回だけ（要求ごとに出さない）
    let log = veil.log();
    assert_eq!(
        log.matches("cannot open static root").count(),
        1,
        "want one warning at load\n{log}"
    );
}

/// HTTP/1.1 の要求を本文の 1 バイト目まで送って止める（`len` は本文の全長。経路は見出しで決まる）。`Expect: 100-continue`
/// を付け、`100 Continue` を受け取るまで待つ: veil はルートを選び、そのルートの検査を通した後で `100 Continue` を返すので、
/// 受け取った時にはこの要求の行き先のルートは決まっている（B-621 の 3 回目。見直しの watch-reload-platforms-1: 以前は
/// 送った後に 300 ms 待つだけで、遅い機械ではリロードの後に経路を選ぶことがあった）
fn hold_request(port: u16, path: &str, len: usize) -> std::net::TcpStream {
    use std::io::{Read as _, Write as _};
    let mut s = connect_local(port, Duration::from_secs(5)).unwrap();
    s.write_all(
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\nA"
        )
        .as_bytes(),
    )
    .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = s.read(&mut b).unwrap();
        assert!(
            n == 1 && head.len() < 4096,
            "{path}: no 100 Continue: {:?}",
            String::from_utf8_lossy(&head)
        );
        head.push(b[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 100"),
        "{path}: want 100 Continue before the body, got {:?}",
        String::from_utf8_lossy(&head)
    );
    s
}

/// 止めた要求の本文の残り 1 バイトを送り、閉じられるまで応答を読む
fn finish_request(mut s: std::net::TcpStream) -> HttpResponse {
    use std::io::{Read as _, Write as _};
    s.write_all(b"Z").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    parse_http1_response(&raw).unwrap_or_else(|e| {
        panic!(
            "unparsable response ({e}): {:?}",
            String::from_utf8_lossy(&raw)
        )
    })
}

/// T1（B-621。C1・C4）: 本文を待っている間にリロードで外したルート（`/pub/*` → `site/pub`）の要求は、本文が届いた後も
/// そのルートのハンドルの下だけを開く。自分のファイルは 200、内側の外（外側のルート `site` の中）を指すリンクは 404。外側の
/// ルートは試験のクライアントを断る（`allowed_ips`）ので、外側のハンドルで開けば秘密は外側の方針も通らずに漏れる。
///
/// `hold` は本文を止めておく時間。以前（取り下げた表の方式）は外したルートを猶予（60 秒）の後に表から外し、止めていた
/// 要求は外側のルートの dirfd で開いて `pub/x` を 200 で返した（61 秒で確かめた。B-621 の票）。B-621 からは時間に依らない
fn run_held_request(hold: Duration) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let site = dir.join("site");
    let public = site.join("pub");
    std::fs::create_dir_all(&public).unwrap();
    std::fs::create_dir_all(site.join("private")).unwrap();
    std::fs::write(site.join("private").join("secret.txt"), "top-secret").unwrap();
    std::fs::write(public.join("own.txt"), "own").unwrap();
    std::os::unix::fs::symlink("../private/secret.txt", public.join("x")).unwrap();
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = |inner: bool| {
        let inner_route = if inner {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/pub/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
                tp(&public)
            )
        } else {
            String::new()
        };
        format!(
            "{}{inner_route}[[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n\
             [route.security]\nallowed_ips = [\"192.0.2.1\"]\n",
            listeners_info(ports, &cert, &key),
            tp(&site)
        )
    };
    let case = Case {
        name: "held request of a removed route",
        sections: String::new(),
        memory: false,
        added_by_reload: false,
    };
    let veil = spawn_config(&dir, ports, &config(true));
    // 外側のルートは試験のクライアントを断る。内側のルートは自分のファイルを返し、外を指すリンクは返さない
    let r = http1_get(ports.clear, "/private/secret.txt").unwrap();
    assert_eq!(r.status, 403, "{}", veil.log());
    let r = http1_get(ports.clear, "/pub/own.txt").unwrap();
    assert!(r.status == 200 && r.text() == "own", "{}", veil.log());
    let r = http1_get(ports.clear, "/pub/x").unwrap();
    assert!(
        r.status == 404 && !r.text().contains("top-secret"),
        "before the reload: /pub/x returned {} {:?}\n{}",
        r.status,
        r.text(),
        veil.log()
    );
    // 読み取りの待ちは 1 回 30 秒で切れるので、それより短い間隔で 1 バイトずつ送る
    const TICK: Duration = Duration::from_secs(20);
    let ticks = (hold.as_secs() / TICK.as_secs()) as usize;
    let len = ticks + 2;
    // どちらも `100 Continue` を受け取った（行き先のルートは決まった）後でリロードする
    let mut held_x = hold_request(ports.clear, "/pub/x", len);
    let mut held_own = hold_request(ports.clear, "/pub/own.txt", len);
    // 内側のルートを外す
    std::fs::write(dir.join("config.toml"), config(false)).unwrap();
    reload(&veil, &case);
    assert_eq!(
        http1_get(ports.clear, "/pub/own.txt").unwrap().status,
        403,
        "after the reload a new request goes to the outer route\n{}",
        veil.log()
    );
    for _ in 0..ticks {
        std::thread::sleep(TICK);
        use std::io::Write as _;
        held_x.write_all(b"B").unwrap();
        held_own.write_all(b"B").unwrap();
    }
    std::thread::sleep(hold.saturating_sub(TICK * ticks as u32));
    let own = finish_request(held_own);
    assert!(
        own.status == 200 && own.text() == "own",
        "the held request of the removed route did not get its own file: {} {:?}\n{}",
        own.status,
        own.text(),
        veil.log()
    );
    let x = finish_request(held_x);
    assert!(
        x.status == 404 && !x.text().contains("top-secret"),
        "the held request of the removed route opened outside its root: {} {:?}\n{}",
        x.status,
        x.text(),
        veil.log()
    );
}

#[test]
fn b621_held_request_of_a_removed_route_opens_only_beneath_its_own_root() {
    run_held_request(Duration::from_secs(2));
}

/// T3（B-621。C3）: 入れ子のルート `/app/*` → `www/current/public`（`current -> releases/5`）の下の、内側の外（外側のルート
/// `www` の中）を指すリンクを、索引（`docs/` → `docs/index.html`）でも事前圧縮の兄弟（`app.js.br`）でも返さない。全プロトコル・
/// キャッシュの有無の両方。`search_only` は内側のルートを読み取りの権限の無いディレクトリ（0311）にする（開けないので 404。
/// 外側のハンドルを借りない）。
///
/// 以前は、2 段目（索引・兄弟）を最初の段の実体のパスから組み立て直し、そのパスを含むルートを表から選んだ（開けない内側の
/// ルートは表の穴になり、外側のルートの dirfd で開いて秘密を 200 で返した）
fn run_nested_links(search_only: bool) {
    use std::os::unix::fs::PermissionsExt;
    if search_only && running_as_root() {
        return;
    }
    for caches in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let www = dir.join("www");
        let public = www.join("releases").join("5").join("public");
        std::fs::create_dir_all(public.join("docs")).unwrap();
        std::fs::create_dir_all(www.join("private")).unwrap();
        std::fs::write(www.join("private").join("secret.html"), "top-secret-html").unwrap();
        std::fs::write(public.join("app.js"), "console.log('app');").unwrap();
        std::fs::write(www.join("private").join("secret.br"), "top-secret-br").unwrap();
        std::os::unix::fs::symlink(
            "../../../../private/secret.html",
            public.join("docs").join("index.html"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../../../private/secret.br", public.join("app.js.br")).unwrap();
        std::os::unix::fs::symlink("releases/5", www.join("current")).unwrap();
        let _restore = if search_only {
            std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o311)).unwrap();
            Some(RestoreMode(public.clone()))
        } else {
            None
        };
        let (cert, key) = write_self_signed(&dir);
        let ports = Ports::alloc();
        let config = format!(
            r#"{listeners}
[performance]
open_file_cache_enabled = {caches}
[static_file_cache]
enabled = {caches}
[[route]]
[route.conditions]
path = "/app/*"
[route.action]
type = "File"
path = "{app}"
precompressed = ["br"]
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
"#,
            listeners = listeners_info(ports, &cert, &key),
            app = tp(&www.join("current").join("public")),
            www = tp(&www),
        );
        let veil = spawn_config(&dir, ports, &config);
        let name = format!("search_only={search_only} caches={caches}");
        for p in all_protos() {
            // 外側のルートは自分の中のファイルを返す（リンクの先は外側の方針では返してよい）
            let r = fetch(p, ports, "GET", "/private/secret.html", &[], b"");
            assert_eq!(r.status, 200, "{name}: outer route {p:?}\n{}", veil.log());
            for path in ["/app/docs/", "/app/docs/index.html"] {
                let r = fetch(p, ports, "GET", path, &[], b"");
                assert!(
                    (r.status == 403 || r.status == 404) && !r.text().contains("top-secret"),
                    "{name}: {p:?} {path} returned {} {:?}, want 403 or 404\n{}",
                    r.status,
                    r.text(),
                    veil.log()
                );
            }
            let r = fetch(
                p,
                ports,
                "GET",
                "/app/app.js",
                &[("accept-encoding", "br")],
                b"",
            );
            assert!(
                !r.text().contains("top-secret"),
                "{name}: {p:?} /app/app.js returned the sibling outside the root: {} {:?}\n{}",
                r.status,
                r.headers,
                veil.log()
            );
            if search_only {
                assert_eq!(
                    r.status,
                    404,
                    "{name}: {p:?} /app/app.js of a root that cannot be opened\n{}",
                    veil.log()
                );
            } else {
                assert!(
                    r.status == 200
                        && r.text() == "console.log('app');"
                        && r.header("content-encoding").is_none(),
                    "{name}: {p:?} /app/app.js returned {} {:?} {:?}, want 200 identity\n{}",
                    r.status,
                    r.headers,
                    r.text(),
                    veil.log()
                );
            }
        }
    }
}

#[test]
fn b621_nested_root_index_and_sibling_never_leave_the_root() {
    run_nested_links(false);
}

#[test]
fn b621_nested_root_without_read_permission_never_borrows_the_outer_root() {
    run_nested_links(true);
}

/// B-604（B-621）: 探索の権限だけのディレクトリ（試験は持ち主として動くので `0111`。持ち主でない利用者から見た `0711` と
/// 同じ）の下のファイルを全プロトコルで返す。ルートの中を指す絶対のシンボリックリンク（`alias`）を通る要求は、1 段ずつ
/// たどる経路（`openat2` の `RESOLVE_BENEATH` は絶対のリンクを `EXDEV` で断る）を通り、途中の段を `O_PATH` で開く。
/// キャッシュの有無の両方。
///
/// 以前は 1 段ずつたどる経路が途中の段を読み取りで開いたので、`/alias/index.html` が 404 になった
#[cfg(target_os = "linux")]
#[test]
fn b604_search_only_directory_below_a_root_is_served() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let www = dir.join("www");
    let public = www.join("home").join("user").join("public");
    std::fs::create_dir_all(&public).unwrap();
    std::fs::write(public.join("index.html"), "hello").unwrap();
    std::os::unix::fs::symlink(&public, www.join("alias")).unwrap();
    let user = www.join("home").join("user");
    std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o111)).unwrap();
    let _restore = RestoreMode(user);
    let (cert, key) = write_self_signed(&dir);
    for caches in [false, true] {
        let ports = Ports::alloc();
        let config = format!(
            "{}[performance]\nopen_file_cache_enabled = {caches}\n[static_file_cache]\nenabled = {caches}\n\
             [[route]]\n[route.conditions]\npath = \"/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            listeners_info(ports, &cert, &key),
            tp(&www)
        );
        let veil = spawn_config(&dir, ports, &config);
        for p in all_protos() {
            for path in ["/home/user/public/index.html", "/alias/index.html"] {
                let r = fetch(p, ports, "GET", path, &[], b"");
                assert!(
                    r.status == 200 && r.text() == "hello",
                    "caches={caches}: {p:?} {path} returned {} {:?}, want 200 \"hello\"\n{}",
                    r.status,
                    r.text(),
                    veil.log()
                );
            }
        }
    }
}

// ============================================================================
// N6（B-621 の次）: リロードは監視をそのとき開いたディレクトリへ付け直す（inotify・kqueue）
// ============================================================================

/// `path` の上の段のディレクトリを名前の変更で差し替える（監視は捉えない）→ リロードで新しいディレクトリを配信する →
/// その中のファイルを差し替える。リロードが監視を新しいディレクトリへ付け直していれば、キャッシュの有効期限（1 時間）を
/// 待たずに新しいファイルを返す。以前はリロードの後も監視が前のディレクトリ（名前を変えた `site.old/www`）に付いたままで、
/// 新しいディレクトリの中の変更を捉えず、有効期限まで前のファイルを返した（大きさと更新時刻を揃えるので見分けない）
#[test]
fn b621_reload_moves_the_watch_to_the_directory_it_opened() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let put = |www: &Path, text: &str| {
        std::fs::create_dir_all(www).unwrap();
        // 名前の差し替え（新しい inode）で書く。大きさと更新時刻は揃える
        let tmp_file = www.join("index.html.tmp");
        std::fs::write(&tmp_file, text).unwrap();
        same_mtime(&tmp_file);
        std::fs::rename(&tmp_file, www.join("index.html")).unwrap();
    };
    let www = dir.join("site").join("www");
    put(&www, "release-1");
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[performance]
open_file_cache_enabled = true
open_file_cache_watch = true
open_file_cache_valid_duration_secs = 3600
[static_file_cache]
enabled = true
watch = true
valid_duration_secs = 3600
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
"#,
        listeners = listeners_info(ports, &cert, &key),
        www = tp(&www),
    );
    let veil = spawn_config(&dir, ports, &config);
    let case = Case {
        name: "reload moves the watch",
        sections: String::new(),
        memory: false,
        added_by_reload: false,
    };
    let serves = |want: &str, what: &str| {
        let mut last = Vec::new();
        let ok = wait_until(FOLLOW_WAIT, || {
            last = fetch_all(ports);
            last.iter()
                .all(|(_, status, body)| *status == 200 && body == want)
        });
        assert!(
            ok,
            "{what}: not every protocol returned 200 {want:?} within {FOLLOW_WAIT:?}: {last:?}\n{}",
            veil.log()
        );
    };
    serves("release-1", "at startup");
    // 監視の付いていない上の段（`site`）を名前の変更で差し替える
    std::fs::rename(dir.join("site"), dir.join("site.old")).unwrap();
    put(&www, "release-2");
    reload(&veil, &case);
    serves(
        "release-2",
        "after the reload that opened the new directory",
    );
    // 新しいディレクトリの中のファイルを差し替える（監視が付いていれば有効期限を待たずに追う）
    put(&www, "release-3");
    serves(
        "release-3",
        "after replacing a file inside the new directory",
    );
    let log = veil.log();
    assert_eq!(
        log.matches(REOPENED).count(),
        1,
        "the reload did not open the new directory once\n{log}"
    );
}

/// B-621 の 2 回目: 断られたリロードは監視を動かさない。読み込みの登録は、監視の付いているのと別のディレクトリのハンドルを
/// 記録するだけで、付け直すのは設定を入れ替えた後。以前は登録のときに付け直したので、後の段（別のルートの組み立て）で断られた
/// リロードの後も、監視は新しいディレクトリに付いたまま、動いている設定が配る前のディレクトリの中の変更を捉えず、有効期限まで
/// 前のファイルを返した
#[test]
fn b621_a_refused_reload_keeps_the_watch_on_the_directory_being_served() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let put = |www: &Path, text: &str| {
        std::fs::create_dir_all(www).unwrap();
        let tmp_file = www.join("index.html.tmp");
        std::fs::write(&tmp_file, text).unwrap();
        same_mtime(&tmp_file);
        std::fs::rename(&tmp_file, www.join("index.html")).unwrap();
    };
    let www = dir.join("site").join("www");
    put(&www, "release-1");
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    // `broken` は後ろに組み立てられないルート（`memory` のディレクトリ）を足す
    let config = |broken: bool| {
        let extra = if broken {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/m/*\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\nmode = \"memory\"\n",
                tp(&dir)
            )
        } else {
            String::new()
        };
        format!(
            r#"{listeners}
[performance]
open_file_cache_enabled = true
open_file_cache_watch = true
open_file_cache_valid_duration_secs = 3600
[static_file_cache]
enabled = true
watch = true
valid_duration_secs = 3600
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
{extra}"#,
            listeners = listeners_info(ports, &cert, &key),
            www = tp(&www),
        )
    };
    let veil = spawn_config(&dir, ports, &config(false));
    let serves = |want: &str, what: &str| {
        let mut last = Vec::new();
        let ok = wait_until(FOLLOW_WAIT, || {
            last = fetch_all(ports);
            last.iter()
                .all(|(_, status, body)| *status == 200 && body == want)
        });
        assert!(
            ok,
            "{what}: not every protocol returned 200 {want:?} within {FOLLOW_WAIT:?}: {last:?}\n{}",
            veil.log()
        );
    };
    serves("release-1", "at startup");
    // 監視の付いていない上の段（`site`）を名前の変更で差し替え、新しい `site/www` を作ってから、断られるリロードをする
    std::fs::rename(dir.join("site"), dir.join("site.old")).unwrap();
    put(&www, "release-2");
    std::fs::write(dir.join("config.toml"), config(true)).unwrap();
    const FAILED: &str = "Failed to reload configuration";
    let before = veil.log().matches(FAILED).count();
    veil.sighup();
    let refused = || veil.log().matches(FAILED).count() > before;
    assert!(
        wait_until(Duration::from_secs(20), refused),
        "the reload with an unbuildable route was not refused\n{}",
        veil.log()
    );
    // 動いている設定は前のディレクトリ（`site.old/www`）を配り続ける。その中の差し替えを監視が捉える
    serves("release-1", "after the refused reload");
    put(&dir.join("site.old").join("www"), "release-3");
    serves(
        "release-3",
        "after replacing a file in the directory the running configuration serves",
    );
}

// ============================================================================
// B-621 の 2 回目: 1 つのファイルのルート（`path` がファイル）は、ファイルのあるディレクトリのルートを、その 1 つの名前に
// 限ったもの。名前は要求のたびにディレクトリの下で開く: ディレクトリの中のリンクはたどり（付け替えは監視が追う）、
// 外へ出るリンクは開かない（読み込みのときなら設定の誤り、後から付け替えられたら 404）。`Content-Type` は設定に書いた
// 名前から決める
// ============================================================================

/// 監視が追うまで待つ上限（debug ビルド・全プロトコル）
const SINGLE_FILE_WAIT: Duration = Duration::from_secs(20);
/// 読み込みが外へ出るリンクを断るときの文言
const LEAVES_ITS_DIRECTORY: &str = "outside the directory that holds it";

/// `site/v1.bin`・`site/v2.bin`・`outside/secret.txt` を作り、`site/robots.txt -> v1.bin` にする
fn single_file_tree(dir: &Path) {
    std::fs::create_dir_all(dir.join("site")).unwrap();
    std::fs::create_dir_all(dir.join("outside")).unwrap();
    std::fs::write(dir.join("site/v1.bin"), "robots-v1").unwrap();
    std::fs::write(dir.join("site/v2.bin"), "robots-v2").unwrap();
    std::fs::write(dir.join("outside/secret.txt"), "secret").unwrap();
    point_robots(dir, Path::new("v1.bin"));
}

/// `site/robots.txt` を `target` へ付け替える（名前の差し替えで原子的に）
fn point_robots(dir: &Path, target: &Path) {
    let tmp = dir.join("site/robots.txt.tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).unwrap();
    std::fs::rename(&tmp, dir.join("site/robots.txt")).unwrap();
}

/// `/robots.txt` を 1 つのファイルのルート（`site/robots.txt`）で配る設定。`caches` はキャッシュを有効にし、`watch` も
/// それに付ける（有効期限は長くし、監視が無ければ前の結果を返し続ける）
fn single_file_config(
    ports: Ports,
    cert: &Path,
    key: &Path,
    dir: &Path,
    caches: bool,
    watch: bool,
) -> String {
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
[performance]
open_file_cache_enabled = {caches}
open_file_cache_watch = {watch}
open_file_cache_valid_duration_secs = 3600
[static_file_cache]
enabled = {caches}
watch = {watch}
valid_duration_secs = 3600
[[route]]
[route.conditions]
path = "/robots.txt"
[route.action]
type = "File"
path = "{robots}"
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
        robots = tp(&dir.join("site/robots.txt")),
    )
}

/// 全プロトコルで `/robots.txt` の (プロトコル, status, 本文, Content-Type)
fn fetch_robots(ports: Ports) -> Vec<(Proto, u16, String, String)> {
    all_protos()
        .into_iter()
        .map(|p| {
            let r = fetch(p, ports, "GET", "/robots.txt", &[], b"");
            let ct = r.header("content-type").unwrap_or_default().to_string();
            (p, r.status, r.text(), ct)
        })
        .collect()
}

/// 全プロトコルが `status`（200 なら本文 `want`）を返すまで待つ。待つ間にルートの外のファイルを返したら落とす
fn wait_robots(ports: Ports, status: u16, want: &str, what: &str, veil: &VeilProcess) {
    let mut last = Vec::new();
    let ok = wait_until(SINGLE_FILE_WAIT, || {
        last = fetch_robots(ports);
        for (p, _, body, _) in &last {
            assert!(
                !body.contains("secret"),
                "{what}: {p:?} served a file outside the directory of the single-file route\n{}",
                veil.log()
            );
        }
        last.iter()
            .all(|(_, s, body, _)| *s == status && (status != 200 || body == want))
    });
    assert!(
        ok,
        "{what}: not every protocol returned {status} {want:?} within {SINGLE_FILE_WAIT:?}: {last:?}\n{}",
        veil.log()
    );
}

/// ディレクトリの中のリンクはたどり、その付け替えは監視がリロード無しで追う。外へ出るリンク（相対・絶対）に付け替え
/// られたら 404（ディレクトリの外を開かない）、中へ戻せばまた配る。`Content-Type` は設定に書いた名前（`.txt`）から。
///
/// 以前は読み込みのときに `path` を正規化してリンクの先（`v1.bin`）を持ったので、`Content-Type` は先の名前から決まり、
/// 名前の付け替えはリロードするまで見えず、外へ出るリンクもそのまま配った
#[test]
fn b621_single_file_route_follows_a_link_inside_its_directory_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    single_file_tree(&dir);
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let veil = spawn_config(
        &dir,
        ports,
        &single_file_config(ports, &cert, &key, &dir, true, true),
    );
    for (p, status, body, ct) in fetch_robots(ports) {
        assert!(
            status == 200 && body == "robots-v1" && ct.starts_with("text/plain"),
            "at startup: {p:?} returned {status} {body:?} ({ct}), want 200 \"robots-v1\" (text/plain from the configured name)\n{}",
            veil.log()
        );
    }
    point_robots(&dir, Path::new("v2.bin"));
    wait_robots(
        ports,
        200,
        "robots-v2",
        "after retargeting the link inside the directory (no reload)",
        &veil,
    );
    point_robots(&dir, Path::new("../outside/secret.txt"));
    wait_robots(
        ports,
        404,
        "",
        "after retargeting the link outside the directory (relative)",
        &veil,
    );
    point_robots(&dir, &dir.join("site/v1.bin"));
    wait_robots(
        ports,
        200,
        "robots-v1",
        "after pointing the link back inside (absolute)",
        &veil,
    );
    point_robots(&dir, &dir.join("outside/secret.txt"));
    wait_robots(
        ports,
        404,
        "",
        "after retargeting the link outside the directory (absolute)",
        &veil,
    );
    point_robots(&dir, Path::new("v2.bin"));
    wait_robots(
        ports,
        200,
        "robots-v2",
        "after pointing the link back",
        &veil,
    );
}

/// 読み込みのときに外へ出るリンクは設定の誤り（`veil -t`・起動・リロード）。断ったリロードの後も、動いている設定は
/// ディレクトリの外を開かない（キャッシュ無しで 404）
#[test]
fn b621_single_file_route_whose_link_leaves_its_directory_is_a_config_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    single_file_tree(&dir);
    point_robots(&dir, Path::new("../outside/secret.txt"));
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        single_file_config(ports, &cert, &key, &dir, false, false),
    )
    .unwrap();
    // veil -t
    let out = std::process::Command::new(veil_bin())
        .arg("-t")
        .arg("-c")
        .arg(&cfg_path)
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.code() == Some(1) && all.contains(LEAVES_ITS_DIRECTORY),
        "veil -t accepted a single-file route whose link leaves its directory ({:?}):\n{all}",
        out.status
    );
    // 起動
    let mut veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    let status = veil.wait_exit(Duration::from_secs(30));
    assert!(
        status.is_some_and(|s| !s.success()),
        "veil started with a single-file route whose link leaves its directory ({status:?})\n{}",
        veil.log()
    );
    assert!(veil.log().contains(LEAVES_ITS_DIRECTORY), "{}", veil.log());
    drop(veil);
    // リロード: 中を指して起動し、外へ付け替えてからリロードする
    point_robots(&dir, Path::new("v1.bin"));
    let ports = Ports::alloc();
    let veil = spawn_config(
        &dir,
        ports,
        &single_file_config(ports, &cert, &key, &dir, false, false),
    );
    wait_robots(ports, 200, "robots-v1", "at startup", &veil);
    point_robots(&dir, Path::new("../outside/secret.txt"));
    const FAILED: &str = "Failed to reload configuration";
    let before = veil.log().matches(FAILED).count();
    veil.sighup();
    let refused = || veil.log().matches(FAILED).count() > before;
    assert!(
        wait_until(Duration::from_secs(20), refused),
        "the reload accepted a single-file route whose link leaves its directory\n{}",
        veil.log()
    );
    assert!(veil.log().contains(LEAVES_ITS_DIRECTORY), "{}", veil.log());
    wait_robots(
        ports,
        404,
        "",
        "after the refused reload (the running configuration)",
        &veil,
    );
}

/// 全プロトコルが 404 を返すまで待つ。待つ間にディレクトリの索引を返したら落とす
fn wait_robots_not_found(ports: Ports, what: &str, veil: &VeilProcess) {
    let mut last = Vec::new();
    let ok = wait_until(SINGLE_FILE_WAIT, || {
        last = fetch_robots(ports);
        for (p, status, body, _) in &last {
            assert!(
                !body.contains("index-of"),
                "{what}: {p:?} served a directory index ({status} {body:?}) for a single-file route\n{}",
                veil.log()
            );
        }
        last.iter().all(|(_, s, _, _)| *s == 404)
    });
    assert!(
        ok,
        "{what}: not every protocol returned 404 within {SINGLE_FILE_WAIT:?}: {last:?}\n{}",
        veil.log()
    );
}

/// B-621 の 3 回目（R3-C。見直しの single-file-containment-4）: 1 つのファイルのルートは通常のファイルだけを配る。名前が
/// 同じディレクトリの下のディレクトリへのリンクに付け替えられても、名前そのものがディレクトリに入れ替えられても、全
/// プロトコルで 404（ディレクトリの索引 `index.html` へ回らない）。ファイルへ戻せばまた配る。
///
/// 以前は（0.11.0 から）ディレクトリのルートと同じく索引へ回り、そのディレクトリの `index.html` を 200 で返した
#[test]
fn b621_single_file_route_serves_only_a_regular_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    single_file_tree(&dir);
    std::fs::create_dir_all(dir.join("site/sub")).unwrap();
    std::fs::write(dir.join("site/sub/index.html"), "index-of-sub").unwrap();
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let veil = spawn_config(
        &dir,
        ports,
        &single_file_config(ports, &cert, &key, &dir, false, false),
    );
    wait_robots(ports, 200, "robots-v1", "at startup", &veil);
    // 名前を下のディレクトリへのリンクに付け替える
    point_robots(&dir, Path::new("sub"));
    wait_robots_not_found(ports, "the name links to a subdirectory", &veil);
    // 名前そのものをディレクトリ（索引あり）に入れ替える
    std::fs::remove_file(dir.join("site/robots.txt")).unwrap();
    std::fs::create_dir_all(dir.join("site/robots.txt")).unwrap();
    std::fs::write(dir.join("site/robots.txt/index.html"), "index-of-name").unwrap();
    wait_robots_not_found(ports, "the name is a directory", &veil);
    // ファイルへ戻す
    std::fs::remove_dir_all(dir.join("site/robots.txt")).unwrap();
    point_robots(&dir, Path::new("v2.bin"));
    wait_robots(
        ports,
        200,
        "robots-v2",
        "after the name is a file again",
        &veil,
    );
}

/// B-621 の 3 回目（R3-A）: seccomp（`strict`・`filter`）の下でも、ルートの中を指す絶対リンク（ルートの実体のパスで始まる）
/// を fd からリンクを解決する経路で開いて配る。1 つのファイルのルートの名前（`robots.txt -> <site>/v1.bin`）と、ディレクトリの
/// ルートの途中の段（`abs_sub -> <site>/sub`）・最後の段（`abs_y.txt -> <site>/sub/y.txt`）。キャッシュは無く、要求のたびに
/// その経路を通る（`openat2` の `RESOLVE_BENEATH` は絶対リンクを `EXDEV` で断る）。その経路はディレクトリの fd から
/// `newfstatat` と `readlinkat` を出すので、x86_64 の許可リストに `readlinkat`（267）が無いと、`strict` ではプロセスが
/// `SIGSYS` で落ち、`filter` では 404 になる
#[cfg(target_os = "linux")]
#[test]
fn b621_absolute_link_inside_the_root_is_served_under_seccomp() {
    for mode in ["strict", "filter"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let site = dir.join("site");
        std::fs::create_dir_all(site.join("sub")).unwrap();
        std::fs::write(site.join("v1.bin"), "robots-v1").unwrap();
        std::fs::write(site.join("sub/y.txt"), "y-inside").unwrap();
        std::os::unix::fs::symlink(site.join("v1.bin"), site.join("robots.txt")).unwrap();
        std::os::unix::fs::symlink(site.join("sub"), site.join("abs_sub")).unwrap();
        std::os::unix::fs::symlink(site.join("sub/y.txt"), site.join("abs_y.txt")).unwrap();
        let port = free_port();
        let cfg = format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[security]
enable_seccomp = true
seccomp_mode = "{mode}"
[[route]]
[route.conditions]
path = "/robots.txt"
[route.action]
type = "File"
path = "{robots}"
[[route]]
[route.conditions]
path = "/d/*"
[route.action]
type = "File"
path = "{site}"
"#,
            robots = tp(&site.join("robots.txt")),
            site = tp(&site),
        );
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, cfg).unwrap();
        let mut veil = VeilProcess::spawn(&cfg_path, &[], &[]);
        assert!(
            wait_for_port(port, Duration::from_secs(30)),
            "{mode}: veil did not start\n{}",
            veil.log()
        );
        for (path, want) in [
            ("/robots.txt", "robots-v1"),
            ("/d/abs_sub/y.txt", "y-inside"),
            ("/d/abs_y.txt", "y-inside"),
        ] {
            for round in 0..3 {
                let got = http1_get(port, path);
                // 落ちるなら応答の失敗の直後（strict の SIGSYS）。少し待って確かめる
                let wait = if got.is_err() { 2000 } else { 1 };
                let exited = veil.wait_exit(Duration::from_millis(wait));
                assert!(
                    exited.is_none(),
                    "{mode}: veil exited ({exited:?}) while serving {path} through an absolute link (round {round})\n{}",
                    veil.log()
                );
                let got = got.unwrap_or_else(|e| panic!("{mode}: {path}: {e}\n{}", veil.log()));
                assert!(
                    got.status == 200 && got.text() == want,
                    "{mode}: {path} returned {} {:?}, want 200 {want:?} (round {round})\n{}",
                    got.status,
                    got.text(),
                    veil.log()
                );
            }
        }
        let log = veil.log();
        let applied = if mode == "strict" {
            "seccomp: mode=Strict"
        } else {
            "seccomp: mode=Filter"
        };
        assert!(
            log.contains(applied),
            "{mode}: seccomp was not applied\n{log}"
        );
        drop(veil);
    }
}

// ============================================================================
// B-621 の 2 回目（見直し S2）: Kubernetes の ConfigMap・Secret のボリュームの形（本番で最も多い、リンクの 1 つのファイル）。
// `cm/..ts1/robots.txt`、`cm/..data -> ..ts1`、`cm/robots.txt -> ..data/robots.txt`。kubelet は新しい版を `..ts2` に
// 書き、`..data_tmp -> ..ts2` を作って `..data` の上へ名前を差し替え、`..ts1` を消す。1 つのファイルのルート
// （`cm/robots.txt`）とディレクトリのルート（`cm`）の両方: 設定は読み込め（リンクはディレクトリの中にとどまる）、
// `watch = true` なら更新をすぐ、無ければキャッシュの有効期限の後に配る。`..` で始まる名前は `..` ではないので断らない。
// 1 段ずつ開く OS（openat2 の無い OS）では名前のリンクを fd からリンクを解決する経路で開く（B-621 の 3 回目）
// ============================================================================

/// `cm/..ts1/robots.txt`（`configmap-v1`）・`cm/..data -> ..ts1`・`cm/robots.txt -> ..data/robots.txt` を作る
fn configmap_tree(dir: &Path) {
    let cm = dir.join("cm");
    std::fs::create_dir_all(cm.join("..ts1")).unwrap();
    std::fs::write(cm.join("..ts1/robots.txt"), "configmap-v1").unwrap();
    std::os::unix::fs::symlink("..ts1", cm.join("..data")).unwrap();
    std::os::unix::fs::symlink("..data/robots.txt", cm.join("robots.txt")).unwrap();
}

/// kubelet の更新と同じ手順で `configmap-v2` にする
fn configmap_update(dir: &Path) {
    let cm = dir.join("cm");
    std::fs::create_dir_all(cm.join("..ts2")).unwrap();
    std::fs::write(cm.join("..ts2/robots.txt"), "configmap-v2").unwrap();
    std::os::unix::fs::symlink("..ts2", cm.join("..data_tmp")).unwrap();
    std::fs::rename(cm.join("..data_tmp"), cm.join("..data")).unwrap();
    std::fs::remove_dir_all(cm.join("..ts1")).unwrap();
}

/// `/robots.txt` を 1 つのファイルのルート（`cm/robots.txt`）、`/cm/*` をディレクトリのルート（`cm`）で配る設定。
/// キャッシュは両方とも有効で、有効期限は `valid_secs`
fn configmap_config(
    ports: Ports,
    cert: &Path,
    key: &Path,
    dir: &Path,
    watch: bool,
    valid_secs: u32,
) -> String {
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
[performance]
open_file_cache_enabled = true
open_file_cache_watch = {watch}
open_file_cache_valid_duration_secs = {valid_secs}
[static_file_cache]
enabled = true
watch = {watch}
valid_duration_secs = {valid_secs}
[[route]]
[route.conditions]
path = "/robots.txt"
[route.action]
type = "File"
path = "{robots}"
[[route]]
[route.conditions]
path = "/cm/*"
[route.action]
type = "File"
path = "{cm}"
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
        robots = tp(&dir.join("cm/robots.txt")),
        cm = tp(&dir.join("cm")),
    )
}

/// 全プロトコルが `path` に 200 `want` を返すまで待つ
fn wait_serves_at(ports: Ports, path: &str, want: &str, what: &str, veil: &VeilProcess) {
    let mut last = Vec::new();
    let ok = wait_until(SINGLE_FILE_WAIT, || {
        last = all_protos()
            .into_iter()
            .map(|p| {
                let r = fetch(p, ports, "GET", path, &[], b"");
                (p, r.status, r.text())
            })
            .collect::<Vec<_>>();
        last.iter().all(|(_, s, body)| *s == 200 && body == want)
    });
    assert!(
        ok,
        "{what}: {path}: not every protocol returned 200 {want:?} within {SINGLE_FILE_WAIT:?}: {last:?}\n{}",
        veil.log()
    );
}

fn run_configmap(watch: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    configmap_tree(&dir);
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    // 監視があれば有効期限は長く（監視だけが追う）、無ければ短く（期限が切れてから追う）
    let valid_secs = if watch { 3600 } else { 2 };
    let veil = spawn_config(
        &dir,
        ports,
        &configmap_config(ports, &cert, &key, &dir, watch, valid_secs),
    );
    for path in ["/robots.txt", "/cm/robots.txt"] {
        wait_serves_at(ports, path, "configmap-v1", "at startup", &veil);
    }
    configmap_update(&dir);
    let what = if watch {
        "after the kubelet's update (watch = true)"
    } else {
        "after the kubelet's update (no watch, once the cached entry expires)"
    };
    for path in ["/robots.txt", "/cm/robots.txt"] {
        wait_serves_at(ports, path, "configmap-v2", what, &veil);
    }
}

#[test]
fn b621_kubernetes_configmap_volume_update_is_followed_by_the_watch() {
    run_configmap(true);
}

#[test]
fn b621_kubernetes_configmap_volume_update_is_served_once_the_cache_expires() {
    run_configmap(false);
}

/// B-621 の 4 回目（R4-1）: 設定の読み込みがファイルを確かめる・読む経路（`mode = "memory"` のファイル・その事前圧縮の
/// 兄弟・ディレクトリのルートの種類）は、起動でもリロードでも同じ結論になる。ルートのディレクトリの外へのリンク
/// （`mode = "memory"` のファイルが別のディレクトリのファイルへの絶対リンク、その兄弟がディレクトリの外への相対リンク、
/// リロードで足すディレクトリのルートの最後の段が別のディレクトリへのリンク）を含む設定は、起動で通るならリロードでも通り、
/// 同じものを配る。
///
/// 3 回目の木の FreeBSD（capability mode の外）は、これらを起動のときに登録したルートの fd から解決したので、起動した設定が
/// 変えていない SIGHUP で断られ（メモリのファイル）、ディレクトリのルートを足すリロードも断られ、兄弟は黙って落ちた。
/// ほかの OS は前から通る（その登録が無い）ので、この試験は FreeBSD のための固定（どの unix でも回す。FreeBSD は VM の
/// 自己完結型 E2E が回す）。capability mode の中ではルートの外を読めないので、この形はリロードの誤り（ここでは使わない）
#[test]
fn b621_a_reload_accepts_links_out_of_a_route_that_startup_accepts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let www = dir.join("www");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::create_dir_all(outside.join("extdir")).unwrap();
    std::fs::write(www.join("index.html"), "www-index").unwrap();
    std::fs::write(outside.join("maint.html"), "maintenance").unwrap();
    // 兄弟は元のファイルより後に書く（古い兄弟は使わない）
    std::fs::write(outside.join("maint.html.br"), "maintenance-br").unwrap();
    std::fs::write(outside.join("extdir").join("index.html"), "ext-index").unwrap();
    // `/var/www/maintenance.html -> /etc/veil/maintenance.html` の形
    std::os::unix::fs::symlink(outside.join("maint.html"), www.join("maint.html")).unwrap();
    std::os::unix::fs::symlink("../outside/maint.html.br", www.join("maint.html.br")).unwrap();
    std::os::unix::fs::symlink(outside.join("extdir"), www.join("ext")).unwrap();
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = |ext: bool| {
        let ext_route = if ext {
            format!(
                r#"
[[route]]
[route.conditions]
path = "/ext/*"
[route.action]
type = "File"
path = "{}"
"#,
                tp(&www.join("ext"))
            )
        } else {
            String::new()
        };
        format!(
            r#"{listeners}
[[route]]
[route.conditions]
path = "/maint.html"
[route.action]
type = "File"
path = "{maint}"
mode = "memory"
precompressed = ["br"]
{ext_route}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
"#,
            listeners = listeners_info(ports, &cert, &key),
            maint = tp(&www.join("maint.html")),
            www = tp(&www),
        )
    };
    let veil = spawn_config(&dir, ports, &config(false));
    let case = Case {
        name: "links out of a route",
        sections: String::new(),
        memory: false,
        added_by_reload: false,
    };
    let check = |what: &str, ext: bool| {
        for p in all_protos() {
            let r = fetch(p, ports, "GET", "/maint.html", &[], b"");
            assert!(
                r.status == 200
                    && r.text() == "maintenance"
                    && r.header("content-encoding").is_none(),
                "{what}: {p:?} /maint.html returned {} {:?} {:?}\n{}",
                r.status,
                r.headers,
                r.text(),
                veil.log()
            );
            let r = fetch(
                p,
                ports,
                "GET",
                "/maint.html",
                &[("accept-encoding", "br")],
                b"",
            );
            assert!(
                r.status == 200
                    && r.text() == "maintenance-br"
                    && r.header("content-encoding") == Some("br"),
                "{what}: {p:?} /maint.html (br) returned {} {:?} {:?}, want the precompressed sibling\n{}",
                r.status,
                r.headers,
                r.text(),
                veil.log()
            );
            let r = fetch(p, ports, "GET", "/index.html", &[], b"");
            assert!(
                r.status == 200 && r.text() == "www-index",
                "{what}: {p:?} /index.html returned {} {:?}\n{}",
                r.status,
                r.text(),
                veil.log()
            );
            if ext {
                let r = fetch(p, ports, "GET", "/ext/index.html", &[], b"");
                assert!(
                    r.status == 200 && r.text() == "ext-index",
                    "{what}: {p:?} /ext/index.html returned {} {:?}\n{}",
                    r.status,
                    r.text(),
                    veil.log()
                );
            }
        }
    };
    check("at startup", false);
    // 変えていない設定のリロード
    reload(&veil, &case);
    check("after a reload of the same configuration", false);
    // 最後の段が別のディレクトリへのリンクのディレクトリのルートを足すリロード
    std::fs::write(dir.join("config.toml"), config(true)).unwrap();
    reload(&veil, &case);
    check("after a reload that added a directory route", true);
}

/// B-621 の 5 回目（S5-1）: capability mode の外のリロードは、ファイルを起動と同じくパスで確かめ・読む。`current` を
/// 付け替えた後に、付け替えた先にだけあるファイルの 1 つのファイルのルートを足すリロードは通り、`current` の下の
/// `mode = "memory"` のファイルとその事前圧縮の兄弟は新しいリリースの中身になる。起動時のリリースを消した後のリロードも通る。
///
/// 4 回目の木の FreeBSD（capability mode の外）は、起動時に開いたディレクトリの表（`current` の fd = 起動時のリリース）から
/// 答えたので、足したルートを `fstatat(古い fd, "humans.txt")` = `ENOENT` で断り続け（再起動まで）、メモリのファイルを
/// 古いリリースから読み直した（B-547 と同じ古い表の問題）。ほかの OS は前から通る（その表が無い）ので、この試験は FreeBSD の
/// ための固定（どの unix でも回す。FreeBSD は VM の自己完結型 E2E が回す）
#[test]
fn b621_a_reload_after_switching_current_reads_the_new_release() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let site = dir.join("site");
    for n in [5, 6] {
        let d = site.join("releases").join(n.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("robots.txt"), format!("robots-{n}")).unwrap();
        std::fs::write(d.join("maint.html"), format!("maint-{n}")).unwrap();
        // 兄弟は元のファイルより後に書く（古い兄弟は使わない）
        std::fs::write(d.join("maint.html.br"), format!("maint-{n}-br")).unwrap();
    }
    std::fs::write(site.join("releases/6/humans.txt"), "humans-6").unwrap();
    point_current(&site, Path::new("releases/5"));
    let current = site.join("current");
    let (cert, key) = write_self_signed(&dir);
    let ports = Ports::alloc();
    let config = |humans: bool| {
        let humans_route = if humans {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/humans.txt\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
                tp(&current.join("humans.txt"))
            )
        } else {
            String::new()
        };
        format!(
            r#"{listeners}
[[route]]
[route.conditions]
path = "/robots.txt"
[route.action]
type = "File"
path = "{robots}"

[[route]]
[route.conditions]
path = "/maint.html"
[route.action]
type = "File"
path = "{maint}"
mode = "memory"
precompressed = ["br"]

{humans_route}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 404
body = "no-route"
"#,
            listeners = listeners_info(ports, &cert, &key),
            robots = tp(&current.join("robots.txt")),
            maint = tp(&current.join("maint.html")),
        )
    };
    let veil = spawn_config(&dir, ports, &config(false));
    let case = Case {
        name: "switching current",
        sections: String::new(),
        memory: false,
        added_by_reload: false,
    };
    let check = |what: &str, n: u32, humans: bool| {
        let expect = |p: Proto,
                      path: &str,
                      headers: &[(&str, &str)],
                      body: &str,
                      encoding: Option<&str>| {
            let r = fetch(p, ports, "GET", path, headers, b"");
            assert!(
                r.status == 200 && r.text() == body && r.header("content-encoding") == encoding,
                "{what}: {p:?} {path} {headers:?} returned {} {:?} {:?}, want 200 {body:?} (encoding {encoding:?})\n{}",
                r.status,
                r.headers,
                r.text(),
                veil.log()
            );
        };
        for p in all_protos() {
            expect(p, "/robots.txt", &[], &format!("robots-{n}"), None);
            expect(p, "/maint.html", &[], &format!("maint-{n}"), None);
            expect(
                p,
                "/maint.html",
                &[("accept-encoding", "br")],
                &format!("maint-{n}-br"),
                Some("br"),
            );
            if humans {
                expect(p, "/humans.txt", &[], "humans-6", None);
            }
        }
    };
    check("at startup", 5, false);
    // 先にだけあるファイルのルートを足し、`current` を付け替えてリロードする
    point_current(&site, Path::new("releases/6"));
    std::fs::write(dir.join("config.toml"), config(true)).unwrap();
    reload(&veil, &case);
    check("after switching current and adding a route", 6, true);
    // 起動時のリリースを消しても、変えていない設定のリロードは通る
    std::fs::remove_dir_all(site.join("releases/5")).unwrap();
    reload(&veil, &case);
    check("after removing the startup release", 6, true);
}
