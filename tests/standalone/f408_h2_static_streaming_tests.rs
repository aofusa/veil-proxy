//! F-408 の第 1 段: HTTP/2 の静的配信は、本体のキャッシュに入らない大きいファイルを塊で読んで送る（256 KiB までは、ワーカーの枠が
//! 空いていれば丸ごと読む。B-932）。
//!
//! 中身・範囲・条件付き・HEAD・事前圧縮・その場の圧縮が丸ごと読む経路と同じ応答になること、途中で縮んだファイル・読まない
//! クライアントの扱い、持つメモリがストリームの数に比例しないこと、同じ接続のほかの応答が進むことを確かめる（メモリと枠は `b893_static_large_file_tests`）。
//!
//! 全 unix で回す。veil の `/proc` を読む試験と確かめだけは Linux に限る。

#[cfg(target_os = "linux")]
use super::b893_static_large_file_tests::rss;
use super::h2_raw_client::*;
use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const KIB: usize = 1024;
/// 小さい応答を求めてから届くまでに、同じ接続の大きい静的配信が進んでよい量。ふつうは 5 MiB までだが、両側のソケットのバッファに
/// 在る分（10 MiB ほどになり得る）も入る。譲る間隔そのものは `b816_download_h2_file_…` の別の接続の待ちで見る
pub(super) const LAG_LIMIT: usize = 16 * MIB;
/// `/cached/` のルートの本体のキャッシュの上限
pub(super) const CACHE_LIMIT: usize = 200_000;

/// 位置が 1 つずれても一致しない中身（xorshift64）
pub(super) fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

pub(super) fn put(www: &Path, name: &str, data: &[u8]) {
    let path = www.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// `/plain/`（キャッシュ無し）・`/cached/`（上限 `CACHE_LIMIT`）・`/pre/`（事前圧縮の兄弟）・`/preofc/`（それと `open_file_cache`）・`/gz/`（その場の圧縮）・
/// `/one`（1 つのファイル）
pub(super) fn spawn(dir: &Path, files: &[(&str, &[u8])]) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    for (name, data) in files {
        put(&www, name, data);
    }
    let ports = Ports::alloc();
    let mut config = listeners_toml(ports, &cert, &key);
    let one = www.join(files[0].0);
    for (path, file, action, extra) in [
        ("/plain/*", &www, "", String::new()),
        (
            "/cached/*",
            &www,
            "",
            format!(
                "[route.static_file_cache]\nenabled = true\nmax_file_size_bytes = {CACHE_LIMIT}\n\
                 [route.open_file_cache]\nenabled = true\n"
            ),
        ),
        ("/pre/*", &www, "precompressed = [\"br\"]\n", String::new()),
        (
            "/preofc/*",
            &www,
            "precompressed = [\"br\"]\n",
            "[route.open_file_cache]\nenabled = true\n".to_string(),
        ),
        (
            "/gz/*",
            &www,
            "",
            "[route.compression]\nenabled = true\n".to_string(),
        ),
        ("/one", &one, "", String::new()),
    ] {
        config.push_str(&format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n{action}{extra}",
            tp(file)
        ));
    }
    (spawn_config(dir, ports, &config), ports)
}

/// 窓を広く取った素のクライアントで 1 つ求め、ステータスと本文を返す
fn raw_get(ports: Ports, tls: bool, path: &str) -> (u16, Vec<u8>) {
    let window = i32::MAX as u32;
    let mut c = h2_open(ports, tls, window, window);
    c.get(1, path);
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut status, mut body) = (0, Vec::new());
    loop {
        assert!(Instant::now() < deadline, "{path}: {} bytes", body.len());
        let Some(f) = c.next().unwrap().filter(|f| f.stream == 1) else {
            continue;
        };
        match f.kind {
            0 => body.extend_from_slice(&f.payload),
            1 => status = c.status(&f.payload),
            3 => panic!("{path}: reset after {} bytes: {:?}", body.len(), f.payload),
            _ => continue,
        }
        if f.flags & 1 != 0 {
            return (status, body);
        }
    }
}

const PROTOS: [Proto; 2] = [Proto::H2c, Proto::H2Tls];

#[test]
fn f408_whole_files_of_every_size_match() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let sizes = [
        0,
        1,
        64 * KIB,
        64 * KIB + 1,
        CACHE_LIMIT,
        CACHE_LIMIT + 1,
        256 * KIB,
        256 * KIB + 1,
        5 * MIB,
        64 * MIB,
    ];
    let files: Vec<(String, Vec<u8>)> = sizes
        .iter()
        .map(|&n| (format!("f{n}.bin"), noise(n, n as u64 + 1)))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let (veil, ports) = spawn(dir.path(), &refs);
    for tls in [false, true] {
        for (name, data) in &files {
            // 2 回目は（キャッシュのルートでは）キャッシュの当たり・同じ版の fd の使い回し
            for path in ["plain", "cached", "cached"] {
                let (status, body) = raw_get(ports, tls, &format!("/{path}/{name}"));
                assert_eq!(status, 200, "{path}/{name}\n{}", veil.log());
                assert_eq!(body.len(), data.len(), "{path}/{name} tls={tls}");
                assert!(body == *data, "{path}/{name} tls={tls}: content differs");
            }
        }
    }
}

#[test]
fn f408_ranges_conditions_and_head_match() {
    check_ranges_conditions_and_head(&PROTOS);
}

pub(super) fn check_ranges_conditions_and_head(protos: &[Proto]) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let big = noise(3 * MIB + 17, 7);
    let index = noise(MIB, 8);
    let (veil, ports) = spawn(dir.path(), &[("big.bin", &big), ("sub/index.html", &index)]);
    let size = big.len();
    for &proto in protos {
        for path in ["/plain/big.bin", "/cached/big.bin", "/one"] {
            let get = |method: &str, headers: &[(&str, &str)]| {
                fetch(proto, ports, method, path, headers, b"")
            };
            let full = get("GET", &[]);
            assert_eq!(full.status, 200, "{path}\n{}", veil.log());
            assert!(full.body == big, "{path}");
            assert_eq!(full.header("content-length"), Some(&*size.to_string()));
            let etag = full.header("etag").unwrap().to_string();

            // 先頭・塊の境をまたぐ・途中の長い範囲・末尾
            for (range, start, end) in [
                ("bytes=0-99".to_string(), 0, 99),
                ("bytes=65530-65545".to_string(), 65530, 65545),
                ("bytes=1000001-2500000".to_string(), 1_000_001, 2_500_000),
                ("bytes=-100".to_string(), size - 100, size - 1),
                (format!("bytes={}-", size - 1), size - 1, size - 1),
            ] {
                let r = get("GET", &[("range", &range)]);
                assert_eq!(r.status, 206, "{path} {range}");
                assert!(r.body == big[start..=end], "{path} {range}");
                assert_eq!(
                    r.header("content-range"),
                    Some(&*format!("bytes {start}-{end}/{size}"))
                );
                assert_eq!(
                    r.header("content-length"),
                    Some(&*(end - start + 1).to_string())
                );
            }
            let r = get("GET", &[("range", &format!("bytes={size}-"))]);
            assert_eq!(r.status, 416, "{path}");
            assert_eq!(r.header("content-range"), Some(&*format!("bytes */{size}")));

            let r = get("GET", &[("range", "bytes=0-9"), ("if-range", &etag)]);
            assert_eq!((r.status, r.body.len()), (206, 10), "{path}");
            let r = get("GET", &[("range", "bytes=0-9"), ("if-range", "\"x\"")]);
            assert_eq!((r.status, r.body.len()), (200, size), "{path}");
            let r = get("GET", &[("if-none-match", &etag)]);
            assert_eq!((r.status, r.body.len()), (304, 0), "{path}");
            let r = get("HEAD", &[]);
            assert_eq!((r.status, r.body.len()), (200, 0), "{path}");
            assert_eq!(r.header("content-length"), Some(&*size.to_string()));
        }
        // ディレクトリの index
        let r = fetch(proto, ports, "GET", "/plain/sub/", &[], b"");
        assert_eq!(r.status, 200);
        assert!(r.body == index);
        assert!(r.header("content-type").unwrap().starts_with("text/html"));
    }
}

/// B-932: 1 単位（256 KiB）の前後の大きさの応答が、丸ごと読む道でも塊の道でも同じになる
#[test]
fn b932_midsize_files_and_ranges_match() {
    check_midsize_files_and_ranges(&PROTOS);
}

pub(super) fn check_midsize_files_and_ranges(protos: &[Proto]) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<(String, Vec<u8>)> = [100 * KIB, 200 * KIB, 256 * KIB, 256 * KIB + 1]
        .iter()
        .map(|&n| (format!("m{n}.js"), noise(n, n as u64)))
        .collect();
    let br = noise(150 * KIB, 5);
    let mut refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let sibling = format!("{}.br", files[1].0);
    refs.push((&sibling, &br));
    let (veil, ports) = spawn(dir.path(), &refs);
    for &proto in protos {
        for (name, data) in &files {
            let size = data.len();
            for route in ["plain", "cached"] {
                let path = format!("/{route}/{name}");
                let get = |method: &str, headers: &[(&str, &str)]| {
                    fetch(proto, ports, method, &path, headers, b"")
                };
                let full = get("GET", &[]);
                assert_eq!(full.status, 200, "{path}\n{}", veil.log());
                assert_eq!(full.header("content-length"), Some(&*size.to_string()));
                assert!(full.body == *data, "{path}: content differs");
                let etag = full.header("etag").unwrap().to_string();
                for (start, end) in [(0, 99), (65_530, 65_545), (1000, size - 1)] {
                    let r = get("GET", &[("range", &format!("bytes={start}-{end}"))]);
                    assert_eq!(r.status, 206, "{path}");
                    assert!(r.body == data[start..=end], "{path} {start}-{end}");
                    assert_eq!(
                        r.header("content-range"),
                        Some(&*format!("bytes {start}-{end}/{size}"))
                    );
                    assert_eq!(
                        r.header("content-length"),
                        Some(&*(end - start + 1).to_string())
                    );
                }
                let r = get("GET", &[("if-none-match", &etag)]);
                assert_eq!((r.status, r.body.len()), (304, 0), "{path}");
                let r = get("HEAD", &[]);
                assert_eq!((r.status, r.body.len()), (200, 0), "{path}");
                assert_eq!(r.header("content-length"), Some(&*size.to_string()));
            }
        }
        let path = format!("/pre/{}", files[1].0);
        let ae = [("accept-encoding", "br")];
        let r = fetch(proto, ports, "GET", &path, &ae, b"");
        assert_eq!(r.header("content-encoding"), Some("br"));
        assert!(r.body == br, "{path}: the sibling differs");
    }
}

#[test]
fn f408_precompressed_sibling_is_streamed() {
    check_precompressed_siblings(&PROTOS);
}

pub(super) fn check_precompressed_siblings(protos: &[Proto]) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let js = noise(2 * MIB, 11);
    let br = noise(MIB + 3, 12);
    let small = noise(1000, 13);
    let (_veil, ports) = spawn(
        dir.path(),
        &[
            ("app.js", &js),
            ("app.js.br", &br),
            // 元のファイルは塊 1 つに収まり、兄弟は収まらない
            ("odd.js", &small),
            ("odd.js.br", &br),
            // 兄弟は塊 1 つに収まる
            ("lib.js", &js),
            ("lib.js.br", &small),
        ],
    );
    for &proto in protos {
        for (name, sibling) in [("app.js", &br), ("odd.js", &br), ("lib.js", &small)] {
            let path = format!("/pre/{name}");
            let r = fetch(
                proto,
                ports,
                "GET",
                &path,
                &[("accept-encoding", "br")],
                b"",
            );
            assert_eq!(r.status, 200, "{path}");
            assert_eq!(r.header("content-encoding"), Some("br"), "{path}");
            assert_eq!(r.header("vary"), Some("Accept-Encoding"), "{path}");
            assert!(r.body == *sibling, "{path}");
        }
        let r = fetch(proto, ports, "GET", "/pre/app.js", &[], b"");
        assert_eq!(r.header("content-encoding"), None);
        assert_eq!(r.header("vary"), Some("Accept-Encoding"));
        assert!(r.body == js);
    }
}

/// その場の圧縮（8 MiB まで）は残っている。上限を超えるファイルは圧縮せずに送る
#[cfg(feature = "compression")]
#[test]
fn f408_on_the_fly_compression_is_kept() {
    check_on_the_fly_compression(&PROTOS);
}

#[cfg(feature = "compression")]
pub(super) fn check_on_the_fly_compression(protos: &[Proto]) {
    use std::io::Read;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let text: Vec<u8> = (0..60_000u32)
        .flat_map(|i| format!("line {i} of the text\n").into_bytes())
        .collect();
    let huge = noise(8 * MIB + 1, 21);
    let (veil, ports) = spawn(dir.path(), &[("big.txt", &text), ("huge.txt", &huge)]);
    for &proto in protos {
        let ae = [("accept-encoding", "gzip")];
        let r = fetch(proto, ports, "GET", "/gz/big.txt", &ae, b"");
        assert_eq!(r.status, 200, "{}", veil.log());
        assert_eq!(r.header("content-encoding"), Some("gzip"));
        assert_eq!(r.header("content-length"), Some(&*r.body.len().to_string()));
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&r.body[..])
            .read_to_end(&mut plain)
            .unwrap();
        assert!(plain == text);
        let r = fetch(proto, ports, "GET", "/gz/huge.txt", &ae, b"");
        assert_eq!(r.header("content-encoding"), None);
        assert!(r.body == huge);
    }
}

/// 送っている途中でファイルが縮んだら RST_STREAM(INTERNAL_ERROR)（切り詰めた本文を完結した応答に見せない）。接続は使える
#[test]
fn f408_truncated_file_resets_the_stream() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let data = noise(8 * MIB, 31);
    let (veil, ports) = spawn(dir.path(), &[("cut.bin", &data), ("ok.bin", b"ok")]);
    let mut c = h2_open(ports, true, MIB as u32, i32::MAX as u32);
    c.get(1, "/plain/cut.bin");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut got = Vec::new();
    // ストリームの窓（1 MiB）の分だけ届いて止まる
    while got.len() < MIB {
        assert!(Instant::now() < deadline, "{}", veil.log());
        match c.next().unwrap() {
            Some(f) if f.kind == 1 => assert_eq!(c.status(&f.payload), 200),
            Some(f) if f.kind == 0 => got.extend_from_slice(&f.payload),
            _ => {}
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("www/cut.bin"))
        .unwrap()
        .set_len(MIB as u64)
        .unwrap();
    let mut out = Vec::new();
    frame(&mut out, 8, 0, 1, &(64 * MIB as u32).to_be_bytes());
    c.send(&out);
    let code = loop {
        assert!(Instant::now() < deadline, "no reset\n{}", veil.log());
        let Some(f) = c.next().unwrap() else { continue };
        match f.kind {
            0 => {
                got.extend_from_slice(&f.payload);
                assert_eq!(f.flags & 1, 0, "the truncated body looked complete");
            }
            3 => break u32::from_be_bytes(f.payload[..4].try_into().unwrap()),
            _ => {}
        }
    };
    assert_eq!(code, 2);
    // 届いた分は正しい中身
    assert!(got.len() < 2 * MIB && got == data[..got.len()]);
    c.get(3, "/plain/ok.bin");
    loop {
        assert!(Instant::now() < deadline, "{}", veil.log());
        if let Some(f) = c.next().unwrap().filter(|f| f.stream == 3 && f.kind == 0) {
            assert_eq!(f.payload, b"ok");
            break;
        }
    }
}

#[cfg(target_os = "linux")]
/// veil が `name` を開いている fd の数
pub(super) fn open_fds(veil: &VeilProcess, name: &str) -> usize {
    std::fs::read_dir(format!("/proc/{}/fd", veil.pid()))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter(|p| p.ends_with(name))
        .count()
}

#[cfg(target_os = "linux")]
pub(super) fn wait_fds(veil: &VeilProcess, want: usize, limit: Duration) {
    let since = Instant::now();
    loop {
        let n = open_fds(veil, "held.bin");
        if n == want {
            return;
        }
        assert!(
            since.elapsed() < limit,
            "{n} fds are open (want {want})\n{}",
            veil.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "linux")]
/// 読まないクライアント: 切断すればすぐ、つないだままでも送れない状態の期限（30 秒）で、ストリームと fd が片付く
#[test]
fn f408_non_reading_client_releases_streams_and_fds() {
    const STREAMS: usize = 16;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(dir.path(), &[("held.bin", &noise(2 * MIB, 41))]);
    let hold = || {
        let mut c = h2_open(ports, true, MIB as u32, 65535);
        for i in 0..STREAMS as u32 {
            c.get(1 + 2 * i, "/plain/held.bin");
        }
        c
    };
    let c = hold();
    wait_fds(&veil, STREAMS, Duration::from_secs(20));
    drop(c);
    wait_fds(&veil, 0, Duration::from_secs(20));

    let mut c = hold();
    wait_fds(&veil, STREAMS, Duration::from_secs(20));
    let since = Instant::now();
    let mut resets = 0;
    while resets < STREAMS {
        assert!(
            since.elapsed() < Duration::from_secs(60),
            "{resets} resets\n{}",
            veil.log()
        );
        if c.next().unwrap().is_some_and(|f| f.kind == 3) {
            resets += 1;
        }
    }
    wait_fds(&veil, 0, Duration::from_secs(20));
}

/// 大きいファイルを送っている間も、同じ接続の小さい応答と、別の大きいファイルが進む。ウィンドウは最大（2 GiB）で、クライアントは
/// 返さない: 接続のループが 1 つのストリームを送り続けると、ほかは大きいファイルの後になる
#[test]
fn f408_other_responses_progress_during_a_large_download() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let big = noise(64 * MIB, 51);
    let (veil, ports) = spawn(dir.path(), &[("big.bin", &big), ("s.txt", b"small")]);
    let window = i32::MAX as u32;
    for tls in [false, true] {
        let mut c = h2_open(ports, tls, window, window);
        let deadline = Instant::now() + Duration::from_secs(60);
        c.get(1, "/plain/big.bin");
        let (mut got, mut small, mut stream) = (0usize, 0usize, 3u32);
        let (mut asked, mut asked_at, mut lag) = (false, 0, 0);
        loop {
            assert!(Instant::now() < deadline, "{got} bytes\n{}", veil.log());
            // 前の応答が届いたら次を求める
            if !asked && got > 0 {
                c.get(stream, "/plain/s.txt");
                asked = true;
                asked_at = got;
            }
            let Some(f) = c.next().unwrap() else { continue };
            match (f.kind, f.stream) {
                (0, 1) => {
                    got += f.payload.len();
                    if f.flags & 1 != 0 {
                        break;
                    }
                }
                (1, _) => assert_eq!(c.status(&f.payload), 200),
                (0, s) if s == stream && f.flags & 1 != 0 => {
                    asked = false;
                    lag = lag.max(got - asked_at);
                    small += 1;
                    stream += 2;
                }
                (3, _) => panic!("reset\n{}", veil.log()),
                _ => {}
            }
        }
        assert_eq!(got, big.len());
        note(format!(
            "F-408 small responses during a 64 MiB download: tls={tls} {small} finished, at most {lag} bytes behind"
        ));
        assert!(
            small > 0,
            "tls={tls}: no small response finished before the large one"
        );
        // io_uring の TLS で譲らないと、1024 poll（最悪 128 MiB）まで遅れ得る
        assert!(
            lag <= LAG_LIMIT,
            "tls={tls}: a small response was {lag} bytes behind"
        );

        // 同時の 2 本は交互に進む
        let mut got = [0usize; 2];
        let ids = [stream + 2, stream + 4];
        for id in ids {
            c.get(id, "/plain/big.bin");
        }
        while got.iter().all(|&n| n < big.len()) {
            assert!(Instant::now() < deadline, "{got:?}\n{}", veil.log());
            let Some(f) = c.next().unwrap() else { continue };
            match (f.kind, ids.iter().position(|&id| id == f.stream)) {
                (0, Some(i)) => got[i] += f.payload.len(),
                (1, _) => assert_eq!(c.status(&f.payload), 200),
                (3, _) => panic!("reset\n{}", veil.log()),
                _ => {}
            }
        }
        assert!(got.iter().all(|&n| n > big.len() / 2), "tls={tls}: {got:?}");
    }
}

#[cfg(target_os = "linux")]
/// 1 接続で `streams` 本が `held.bin` を求め、接続のウィンドウを少しずつ返す間の RSS の増え（最大）
fn growth_with_held_streams(streams: u32) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(dir.path(), &[("held.bin", &noise(2 * MIB, 61))]);
    // 起動の後の最初の接続の分を先に払う
    assert_eq!(raw_get(ports, true, "/plain/held.bin").0, 200);
    let before = rss(veil.pid()).0;
    let mut c = h2_open(ports, true, MIB as u32, 65535);
    for i in 0..streams {
        c.get(1 + 2 * i, "/plain/held.bin");
    }
    wait_fds(&veil, streams as usize, Duration::from_secs(20));
    let since = Instant::now();
    let (mut peak, mut got) = (0, 0usize);
    while since.elapsed() < Duration::from_secs(6) {
        if let Some(f) = c.next().unwrap() {
            assert_ne!(f.kind, 3, "reset\n{}", veil.log());
            if f.kind == 0 {
                got += f.payload.len();
            }
        }
        let mut out = Vec::new();
        frame(&mut out, 8, 0, 0, &4096u32.to_be_bytes());
        c.send(&out);
        peak = peak.max(rss(veil.pid()).0);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got > 65535, "nothing moved after the first window: {got}");
    assert_eq!(open_fds(&veil, "held.bin"), streams as usize);
    peak.saturating_sub(before)
}

#[cfg(target_os = "linux")]
/// 1 接続が持つメモリは、止まっている静的配信の数に比例しない
#[test]
fn f408_held_streams_do_not_hold_file_contents() {
    let _serial = serial();
    let few = growth_with_held_streams(64);
    let many = growth_with_held_streams(256);
    note(format!(
        "F-408 held streams: VmRSS growth 64 streams {few}, 256 streams {many} bytes"
    ));
    assert!(
        few < 16 * MIB as u64 && many < 16 * MIB as u64,
        "64 streams: {few}, 256 streams: {many}"
    );
    assert!(
        many < few + 6 * MIB as u64,
        "64 streams: {few}, 256 streams: {many}"
    );
}

#[cfg(target_os = "linux")]
/// 許しを待っているストリームをクライアントがリセットすると、すぐ片付く（接続とほかのストリームはそのまま）
#[test]
fn f408_reset_of_waiting_streams_releases_fds() {
    const STREAMS: u32 = 16;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = spawn(
        dir.path(),
        &[("held.bin", &noise(2 * MIB, 71)), ("ok.bin", b"ok")],
    );
    let mut c = h2_open(ports, false, MIB as u32, 65535);
    for i in 0..STREAMS {
        c.get(1 + 2 * i, "/plain/held.bin");
    }
    wait_fds(&veil, STREAMS as usize, Duration::from_secs(20));
    let mut out = Vec::new();
    for i in 0..STREAMS {
        frame(&mut out, 3, 0, 1 + 2 * i, &8u32.to_be_bytes());
    }
    c.send(&out);
    // 送れない状態の期限（30 秒）を待たずに片付く
    wait_fds(&veil, 0, Duration::from_secs(10));
    let mut out = Vec::new();
    frame(&mut out, 8, 0, 0, &(MIB as u32).to_be_bytes());
    c.send(&out);
    c.get(101, "/plain/ok.bin");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "{}", veil.log());
        if let Some(f) = c.next().unwrap().filter(|f| f.stream == 101 && f.kind == 0) {
            assert_eq!(f.payload, b"ok");
            break;
        }
    }
}

#[cfg(target_os = "linux")]
/// veil が使った CPU 時間（クロックの刻みの数。`/proc/<pid>/stat` の utime + stime）
pub(super) fn cpu_ticks(pid: i32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    let field = |i: usize| {
        rest.split_whitespace()
            .nth(i)
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    field(11) + field(12)
}

/// 1 バイトずつウィンドウを開けるクライアント: 開けた分だけ正しい中身が届き、待つ間 veil は回り続けない
#[test]
fn f408_one_byte_windows_deliver_the_right_bytes() {
    const STEPS: usize = 500;
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let data = noise(300 * KIB, 81);
    let (veil, ports) = spawn(dir.path(), &[("t.bin", &data)]);
    let mut c = h2_open(ports, false, 0, i32::MAX as u32);
    c.get(1, "/plain/t.bin");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut got: Vec<u8> = Vec::new();
    let mut allowed = 0;
    let mut ended = false;
    let open = |c: &mut H2<_>, n: usize| {
        let mut out = Vec::new();
        frame(&mut out, 8, 0, 1, &(n as u32).to_be_bytes());
        c.send(&out);
        n
    };
    while !ended {
        assert!(
            Instant::now() < deadline,
            "{} bytes\n{}",
            got.len(),
            veil.log()
        );
        if got.len() == allowed {
            // CPU 時間は `/proc` から読む
            #[cfg(target_os = "linux")]
            if allowed == STEPS {
                let before = cpu_ticks(veil.pid());
                std::thread::sleep(Duration::from_secs(2));
                let used = cpu_ticks(veil.pid()) - before;
                // 1 刻みは 10 ms: 2 秒のうち 0.5 秒まで
                assert!(
                    used < 50,
                    "veil used {used} ticks while the window was closed"
                );
            }
            let n = if allowed < STEPS { 1 } else { data.len() };
            allowed += open(&mut c, n);
        }
        let Some(f) = c.next().unwrap() else { continue };
        match f.kind {
            0 => {
                got.extend_from_slice(&f.payload);
                assert!(got.len() <= allowed, "sent past the window");
                ended = f.flags & 1 != 0;
            }
            1 => assert_eq!(c.status(&f.payload), 200),
            3 => panic!("reset\n{}", veil.log()),
            _ => {}
        }
    }
    assert_eq!(got.len(), data.len());
    assert!(got == data);
}

/// 要求ごとに、終わらない本文（chunked）を書けるだけ書き続ける上流
pub(super) fn endless_upstream() -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
                let mut chunk = b"10000\r\n".to_vec();
                chunk.resize(chunk.len() + 64 * KIB, b'x');
                chunk.extend_from_slice(b"\r\n");
                while s.write_all(&chunk).is_ok() {}
            });
        }
    });
    port
}

/// 接続のウィンドウが律速（両方 64 KiB）の時、同じ接続で途切れない中継と大きい静的配信がどちらも進む。中継が開いた分を先に
/// 使い切ると、静的配信は中継が終わるまで始まらない
#[test]
fn f408_static_file_progresses_next_to_an_endless_relay() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let file = noise(2 * MIB, 91);
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    put(&www, "f.bin", &file);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[http2]
max_control_frames_per_second = 1000000000
[[route]]
[route.conditions]
path = "/relay"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
[[route]]
[route.conditions]
path = "/plain/*"
[route.action]
type = "File"
path = "{www}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        up = endless_upstream(),
        www = tp(&www),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    for tls in [false, true] {
        let mut c = h2_open(ports, tls, 65535, 65535);
        c.get(1, "/relay");
        let deadline = Instant::now() + Duration::from_secs(60);
        let (mut relay, mut asked_at, mut body) = (0usize, None, Vec::new());
        let mut unreturned = [0usize; 2];
        loop {
            assert!(
                Instant::now() < deadline,
                "tls={tls}: relay {relay} bytes, file {} bytes\n{}",
                body.len(),
                veil.log()
            );
            if asked_at.is_none() && relay >= MIB {
                c.get(3, "/plain/f.bin");
                asked_at = Some(relay);
            }
            let Some(f) = c.next().unwrap() else { continue };
            match f.kind {
                0 => {
                    let which = usize::from(f.stream == 3);
                    if which == 1 {
                        body.extend_from_slice(&f.payload);
                        if f.flags & 1 != 0 {
                            break;
                        }
                    } else {
                        relay += f.payload.len();
                    }
                    unreturned[which] += f.payload.len();
                }
                1 => assert_eq!(c.status(&f.payload), 200),
                3 => panic!("reset\n{}", veil.log()),
                _ => {}
            }
            // 受けた分を、ウィンドウの半分ごとに返す（普通のクライアントと同じ）
            if unreturned.iter().sum::<usize>() >= 32 * KIB {
                let mut out = Vec::new();
                let total = unreturned.iter().sum::<usize>() as u32;
                frame(&mut out, 8, 0, 0, &total.to_be_bytes());
                for (n, id) in unreturned.iter_mut().zip([1u32, 3]) {
                    if *n > 0 {
                        frame(&mut out, 8, 0, id, &(*n as u32).to_be_bytes());
                        *n = 0;
                    }
                }
                c.send(&out);
            }
        }
        let during = relay - asked_at.unwrap();
        note(format!(
            "F-408 relay next to a 2 MiB file: tls={tls} relay moved {during} bytes"
        ));
        assert!(body == file, "tls={tls}: content differs");
        // 交互に進む: どちらも相手を待たせきらない。実測は Linux が 1:1、macOS が 4.3〜8.8 倍（B-927）
        let max = file.len() * if cfg!(target_os = "linux") { 8 } else { 64 };
        assert!(
            (file.len() / 8..max).contains(&during),
            "tls={tls}: the relay moved {during} bytes (upper bound {max})"
        );
    }
}
