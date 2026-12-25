//! B-494・B-570: プロキシのキャッシュのストアと上限。
//!
//! - ルートの `[route.cache] max_memory_size` はそのルートのストアの上限になる（同じ値のルートは 1 つのストアを
//!   分け合う）。以前は全ルートが 100 MB の 1 つのストアを分け合い、ルートの値は効かなかった。
//! - 上限は応答を入れるときに守る（入らない応答は保存しない）。以前は 60 秒ごとの掃除まで際限なく入れた。
//!   満ちたストアは掃除の周回（断ったときは 1 秒以内）の後にまた保存する。
//! - リロードは上限の同じルートのストアを引き継ぎ、管理 API の PURGE は全部のストアに当たる。
//! - `disk_path` はまだ使えない（`veil -t`・起動のログで警告し、応答はメモリに置く。F-355）。
#![cfg(feature = "cache")]
// 理由付き allow: テストのクライアント・上流は同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::parity::*;
use super::standalone::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 大きさを決められる、キャッシュの試験の HTTP/1.1 の上流が受けた要求
#[derive(Default)]
struct SizedUpstream {
    /// パスごとの受けた回数
    seen: Mutex<HashMap<String, usize>>,
}

impl SizedUpstream {
    /// `path`（上流が受けたパス。ルートの前置きは外れている）を受けた回数
    fn count(&self, path: &str) -> usize {
        self.seen.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

/// キャッシュの試験の HTTP/1.1 の上流。パスの最初の区切りが本文のバイト数（`/16384/x` は 16 KiB）。本文は
/// `{パス} v{そのパスを受けた回数}|` の後ろを `.` で埋めたもの。`Cache-Control: max-age=300`、応答ごとに接続を閉じる
fn spawn_sized_upstream() -> (u16, Arc<SizedUpstream>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let state = Arc::new(SizedUpstream::default());
    let st = state.clone();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            let st = st.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let n = {
                    let mut seen = st.seen.lock().unwrap();
                    let n = seen.entry(path.clone()).or_insert(0);
                    *n += 1;
                    *n
                };
                let size: usize = path
                    .split('/')
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(64);
                let mut body = format!("{path} v{n}|").into_bytes();
                body.resize(size.max(body.len()), b'.');
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=300\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            });
        }
    });
    (port, state)
}

/// キャッシュを有効にした Proxy のルート（`extra` は `[route.cache]` に足す行）
fn cache_route(path: &str, upstream: u16, extra: &str) -> String {
    format!(
        r#"
[[route]]
[route.conditions]
path = "{path}"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{upstream}"
[route.cache]
enabled = true
methods = ["GET"]
cacheable_statuses = [200]
{extra}
"#
    )
}

/// `proto` で GET して、200 を確かめてから当たり（`X-Cache: HIT`）かを返す。ホストはどのプロトコルも `localhost`
/// （キャッシュのキーはホストを含むので、プロトコルをまたいで同じキーにする）
fn get_hit(proto: Proto, ports: Ports, path: &str, veil: &VeilProcess) -> bool {
    let r = fetch_as(proto, ports, "localhost", "GET", path, &[], b"");
    assert_eq!(
        r.status,
        200,
        "{proto:?} {path} {:?}\n{}",
        r.headers,
        veil.log()
    );
    r.header("x-cache") == Some("HIT")
}

/// `paths` を順に GET して、当たりの数を返す
fn count_hits(proto: Proto, ports: Ports, paths: &[String], veil: &VeilProcess) -> usize {
    paths
        .iter()
        .filter(|p| get_hit(proto, ports, p, veil))
        .count()
}

/// 1 つのストアに同時に入る応答の数の上限（上限 / 応答の大きさを切り上げ）と、同時に入れるワーカーの分
/// （ワーカーはそれぞれ応答 1 つ分まで上限を超え得る）
fn hit_bound(limit: usize, size: usize, workers: usize) -> usize {
    limit.div_ceil(size) + workers
}

/// 小さい `max_memory_size` のルートの当たりの数は上限で頭打ちになり、既定の上限のルートは同じ時に上限より多くの
/// 応答を返し続ける（全プロトコル）。以前は全ルートが 100 MB の 1 つのストアを使い、小さい上限のルートも全部の
/// 応答を返した。プロトコルごとに別の上限（= 別のストア）のルートを使い、どのプロトコルも空のストアから始める
#[test]
fn b494_route_max_memory_size_bounds_its_store_on_every_protocol() {
    const LIMIT: usize = 256 * 1024;
    const SIZE: usize = 16 * 1024;
    const PUSHED: usize = 48;
    const DEFAULT_ROUTE: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, _) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let protos = all_protos();
    let mut routes = String::new();
    for i in 0..protos.len() {
        routes.push_str(&cache_route(
            &format!("/a{i}/*"),
            up,
            &format!("max_memory_size = {}", LIMIT + i),
        ));
    }
    routes.push_str(&cache_route("/b/*", up, ""));
    let config = format!("{}{routes}", listeners_toml(ports, &cert, &key));
    let veil = spawn_config(dir.path(), ports, &config);

    for (i, &proto) in protos.iter().enumerate() {
        // 既定の上限のルートに 1 つ置く
        let keep = format!("/b/{SIZE}/keep-{proto:?}");
        assert!(!get_hit(proto, ports, &keep, &veil));
        assert!(
            get_hit(proto, ports, &keep, &veil),
            "{proto:?}\n{}",
            veil.log()
        );

        // 小さい上限のルートへ上限の 3 倍の応答を送る。2 回目に当たるのは上限に入る分まで
        let small: Vec<String> = (0..PUSHED).map(|n| format!("/a{i}/{SIZE}/{n}")).collect();
        for p in &small {
            get_hit(proto, ports, p, &veil);
        }
        let hits = count_hits(proto, ports, &small, &veil);
        assert!(
            hits <= hit_bound(LIMIT, SIZE, 1),
            "{proto:?}: {hits} of {PUSHED} responses ({SIZE} bytes each) were served from a store limited to \
             {LIMIT} bytes\n{}",
            veil.log()
        );

        // 既定の上限のルートは、小さい上限より多くの応答を返す（ルートごとの上限。小さい上限に揃えない）
        let large: Vec<String> = (0..DEFAULT_ROUTE)
            .map(|n| format!("/b/{SIZE}/{proto:?}-{n}"))
            .collect();
        for p in &large {
            get_hit(proto, ports, p, &veil);
        }
        assert_eq!(
            count_hits(proto, ports, &large, &veil),
            DEFAULT_ROUTE,
            "{proto:?}\n{}",
            veil.log()
        );
        assert!(
            get_hit(proto, ports, &keep, &veil),
            "{proto:?}\n{}",
            veil.log()
        );
    }
}

/// 上限の何倍もの応答を、2 つのワーカーへ同時に送っても、2 回目に当たるのは上限に入る分（とワーカーごとに応答 1 つ）
/// まで。上限は入れるときに守るので、掃除のスレッドが遅れても超えない（以前は 60 秒ごとの掃除まで全部を入れた）。
/// 断った応答は `veil_proxy_cache_evictions_total{reason="full"}` に数え、ストアの大きさのゲージは上限を超えない
#[test]
fn b570_store_limit_is_enforced_at_insert() {
    const LIMIT: usize = 512 * 1024;
    const SIZE: usize = 32 * 1024;
    const PUSHED: usize = 64;
    const WORKERS: usize = 2;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, upstream) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let config = format!(
        "{}\n[prometheus]\nenabled = true\n{}",
        listeners_toml(ports, &cert, &key).replace("threads = 1", &format!("threads = {WORKERS}")),
        cache_route("/h/*", up, &format!("max_memory_size = {LIMIT}")),
    );
    let veil = spawn_config(dir.path(), ports, &config);

    let paths: Vec<String> = (0..PUSHED).map(|n| format!("/h/{SIZE}/{n}")).collect();
    // 4 本のクライアントで同時に 2 周送る（上限の 4 倍の応答を 2 回）
    std::thread::scope(|s| {
        for t in 0..4 {
            let paths = &paths;
            let veil = &veil;
            s.spawn(move || {
                for _round in 0..2 {
                    for p in paths.iter().skip(t).step_by(4) {
                        get_hit(Proto::H1, ports, p, veil);
                    }
                }
            });
        }
    });
    let hits = count_hits(Proto::H1, ports, &paths, &veil);
    assert!(
        hits <= hit_bound(LIMIT, SIZE, WORKERS),
        "{hits} of {PUSHED} responses ({SIZE} bytes each) were served from a store limited to {LIMIT} bytes\n{}",
        veil.log()
    );
    assert!(upstream.count(&format!("/{SIZE}/0")) >= 1);

    #[cfg(feature = "metrics")]
    {
        let metric = |name: &str| -> Option<f64> {
            let m = http1_get(ports.clear, "/__metrics").ok()?.text();
            m.lines()
                .find(|l| l.starts_with(name))
                .and_then(|l| l.rsplit(' ').next()?.parse().ok())
        };
        // 断ったストアは 1 秒以内に掃除の周回が回り、数とゲージを更新する
        assert!(
            wait_until(Duration::from_secs(10), || metric(
                "veil_proxy_cache_evictions_total{reason=\"full\"}"
            )
            .is_some_and(|v| v > 0.0)),
            "{}",
            http1_get(ports.clear, "/__metrics")
                .map(|r| r.text())
                .unwrap_or_default()
        );
        let size = metric("veil_proxy_cache_size_bytes{storage=\"memory\"}");
        assert!(
            size.is_some_and(|v| v > 0.0 && v <= (LIMIT + WORKERS * (SIZE + 1024)) as f64),
            "{size:?}"
        );
    }
}

/// 満ちたストアも、掃除の周回（保存を断ったら 1 秒以内に回る）の後には新しい応答をまた保存する（以前の掃除は上限を
/// 超えたときだけ減らしたので、入れるときに断るストアは期限切れで空くまで保存しなかった）
#[test]
fn b570_full_store_accepts_new_responses_again() {
    const LIMIT: usize = 128 * 1024;
    const SIZE: usize = 16 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, _) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let config = format!(
        "{}{}",
        listeners_toml(ports, &cert, &key),
        cache_route("/t/*", up, &format!("max_memory_size = {LIMIT}")),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // 上限の 2 倍を入れて満たす
    for n in 0..(2 * LIMIT / SIZE) {
        get_hit(Proto::H1, ports, &format!("/t/{SIZE}/fill-{n}"), &veil);
    }
    let start = Instant::now();
    let mut attempt = 0;
    let cached_again = wait_until(Duration::from_secs(15), || {
        attempt += 1;
        let p = format!("/t/{SIZE}/new-{attempt}");
        get_hit(Proto::H1, ports, &p, &veil);
        std::thread::sleep(Duration::from_millis(100));
        get_hit(Proto::H1, ports, &p, &veil)
    });
    assert!(
        cached_again,
        "a full store did not store a new response again within {:?} ({attempt} attempts)\n{}",
        start.elapsed(),
        veil.log()
    );
}

/// リロードは上限の変わらないルートのストアを引き継ぐ（保存した応答を返し続ける）。上限を変えたルートは新しい
/// ストアになり、前の応答は返さない（古いストアは前の設定と処理中の要求が落ちると消える）
#[cfg(unix)]
#[test]
fn b494_reload_keeps_the_store_of_an_unchanged_route() {
    const SIZE: usize = 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, upstream) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let config = |b_limit: usize, marker: &str| {
        format!(
            "{}{}{}\n[[route]]\n[route.conditions]\npath = \"/marker\"\n[route.action]\ntype = \"Respond\"\n\
             status = 200\nbody = \"{marker}\"\n",
            listeners_toml(ports, &cert, &key),
            cache_route("/a/*", up, "max_memory_size = 1048576"),
            cache_route("/b/*", up, &format!("max_memory_size = {b_limit}")),
        )
    };
    let veil = spawn_config(dir.path(), ports, &config(2 * 1048576, "before"));
    let (a, b) = (format!("/a/{SIZE}/x"), format!("/b/{SIZE}/y"));
    for p in [&a, &b] {
        assert!(!get_hit(Proto::H1, ports, p, &veil));
        assert!(get_hit(Proto::H1, ports, p, &veil), "{p}\n{}", veil.log());
    }

    std::fs::write(dir.path().join("config.toml"), config(3 * 1048576, "after")).unwrap();
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(15), || fetch(
            Proto::H1,
            ports,
            "GET",
            "/marker",
            &[],
            b""
        )
        .text()
            == "after"),
        "{}",
        veil.log()
    );
    // 上限の変わらないルートは同じストア
    for proto in all_protos() {
        assert!(
            get_hit(proto, ports, &a, &veil),
            "{proto:?}\n{}",
            veil.log()
        );
    }
    assert_eq!(upstream.count(&format!("/{SIZE}/x")), 1);
    // 上限を変えたルートは新しいストア（1 回目は上流へ、2 回目から当たる）
    assert!(!get_hit(Proto::H1, ports, &b, &veil), "{}", veil.log());
    assert!(get_hit(Proto::H1, ports, &b, &veil), "{}", veil.log());
    assert_eq!(upstream.count(&format!("/{SIZE}/y")), 2);
}

/// 管理 API の PURGE は、上限の違う（= 別の）ストアのエントリも同じ規則で消し、消した数を足して返す
#[cfg(feature = "admin")]
#[test]
fn b494_admin_purge_reaches_every_store() {
    const SIZE: usize = 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, _) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let config = format!(
        "{}\n[admin]\nenabled = true\nsecret = \"s3cret\"\n{}{}",
        listeners_toml(ports, &cert, &key),
        cache_route("/xa/*", up, "max_memory_size = 1048576"),
        cache_route("/xb/*", up, ""),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let paths = [
        format!("/xa/{SIZE}/1"),
        format!("/xa/{SIZE}/2"),
        format!("/xb/{SIZE}/1"),
    ];
    let fill = || {
        for p in &paths {
            get_hit(Proto::H1, ports, p, &veil);
            assert!(get_hit(Proto::H1, ports, p, &veil), "{p}\n{}", veil.log());
        }
    };
    let purge = |query: &str| {
        let r = fetch(
            Proto::H1,
            ports,
            "POST",
            &format!("/__admin/cache/purge?{query}"),
            &[("authorization", "Bearer s3cret")],
            b"",
        );
        assert_eq!(r.status, 200, "{query}: {}\n{}", r.text(), veil.log());
        r.text()
    };
    for query in ["prefix=/x", "all=true"] {
        fill();
        assert_eq!(purge(query), "{\"purged\":3}", "{query}");
        for p in &paths {
            assert!(!get_hit(Proto::H1, ports, p, &veil), "{query} {p}");
        }
        // 次の周回のために、外れで保存し直した分を消す
        purge("all=true");
    }
}

/// `[route.cache] disk_path` はまだ使えない: `veil -t` と起動のログがルートごとに 1 回警告し、`memory_threshold` より
/// 大きい応答もメモリに置いて返す（ディスクには書かない）。`max_disk_size`・`memory_threshold` だけでは警告しない
#[test]
fn b494_disk_path_is_warned_and_responses_stay_in_memory() {
    const SIZE: usize = 8 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, upstream) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let disk = dir.path().join("cache-dir");
    let config = format!(
        "{}{}{}",
        listeners_toml(ports, &cert, &key),
        cache_route(
            "/d/*",
            up,
            &format!(
                "disk_path = \"{}\"\nmemory_threshold = 1024\nmax_disk_size = 1048576",
                tp(&disk)
            )
        ),
        cache_route(
            "/m/*",
            up,
            "memory_threshold = 1024\nmax_disk_size = 1048576"
        ),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let warning = |text: &str| {
        text.lines()
            .filter(|l| l.contains("disk_path") && l.contains("not available"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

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
    assert_eq!(out.status.code(), Some(0), "veil -t:\n{all}");
    let w = warning(&all);
    assert_eq!(w.len(), 1, "veil -t:\n{all}");
    assert!(
        w[0].contains("route[0]") && w[0].contains(&tp(&disk)),
        "{w:?}"
    );

    let veil = spawn_config(dir.path(), ports, &config);
    let p = format!("/d/{SIZE}/big");
    assert!(!get_hit(Proto::H1, ports, &p, &veil));
    for proto in all_protos() {
        assert!(
            get_hit(proto, ports, &p, &veil),
            "{proto:?}\n{}",
            veil.log()
        );
    }
    assert_eq!(upstream.count(&format!("/{SIZE}/big")), 1);
    let log = veil.log();
    let w = warning(&log);
    assert_eq!(w.len(), 1, "{log}");
    assert!(w[0].contains("route[0]"), "{w:?}");
    // ディスクのキャッシュは作らない（ディレクトリも作らない）
    assert!(!disk.exists(), "{}", disk.display());
}

/// `bypass_patterns` は設定ロードで 1 回だけ組み立てる（B-573）。除外に当たるパスは保存せず（上流へ毎回行く）、
/// 当たらないパスは保存する。組み立てられないパターンは `veil -t` が誤りとして報告し、終了コードが 0 でない
#[test]
fn b573_bypass_patterns_are_compiled_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (up, upstream) = spawn_sized_upstream();
    let ports = Ports::alloc();
    let config = format!(
        "{}{}",
        listeners_toml(ports, &cert, &key),
        cache_route("/x/*", up, "bypass_patterns = [\"/x/skip/*\"]"),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    for proto in all_protos() {
        // 除外に当たるパスは何度でも外れる（クエリを足しても同じ）
        for p in ["/x/skip/a", "/x/skip/a?q=1"] {
            assert!(!get_hit(proto, ports, p, &veil), "{proto:?} {p}");
            assert!(!get_hit(proto, ports, p, &veil), "{proto:?} {p}");
        }
    }
    assert!(upstream.count("/skip/a") >= 2 * all_protos().len());
    // 当たらないパスは 1 回目だけ上流へ行く
    assert!(!get_hit(Proto::H1, ports, "/x/keep", &veil));
    for proto in all_protos() {
        assert!(
            get_hit(proto, ports, "/x/keep", &veil),
            "{proto:?}\n{}",
            veil.log()
        );
    }
    assert_eq!(upstream.count("/keep"), 1);

    // 組み立てられないパターン
    let bad = format!(
        "{}{}",
        listeners_toml(ports, &cert, &key),
        cache_route("/x/*", up, "bypass_patterns = [\"[z\"]"),
    );
    let cfg_path = dir.path().join("bad.toml");
    std::fs::write(&cfg_path, &bad).unwrap();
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
    assert_ne!(out.status.code(), Some(0), "veil -t:\n{all}");
    assert!(
        all.contains("route[0]") && all.contains("bypass_patterns") && all.contains("\"[z\""),
        "veil -t:\n{all}"
    );
}
