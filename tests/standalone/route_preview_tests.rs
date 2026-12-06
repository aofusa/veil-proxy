//! B-550・B-551: 本文を待たずに中継を始める要求（HTTP/2 の本文が HEADERS の後から届く要求・HTTP/3 の要求）は、
//! 下見で選んで検査したルートでそのまま中継する。
//!
//! - B-550: 以前の HTTP/2 の下見は疑似ヘッダ（`:method` 等）も経路の解決に渡し、本番は渡さずに解決し直した。
//!   `[route.conditions.header]` に疑似ヘッダの名前を書いたルートは下見でだけ当たり、本番は別のルートで、そのルートの
//!   `[route.security]` を通さずに上流へ送った。今は下見のルートを本番へ渡して解決し直さず、疑似ヘッダの名前の header
//!   条件は設定の誤り（`veil -t`・起動・リロード）。
//! - 下見の後に設定を読み直しても、要求は下見で検査したルート（読み直す前の設定のもの）で終わる。
//! - B-551: 重み付き分割（`[route.traffic] split`）は下見でも引く。以前の下見は引かずに最初の分割先を選び、下見の結果で
//!   中継する HTTP/3 は全部の要求を最初の分割先へ送っていた（HTTP/2 は本番で引き直していた）。

// 理由付き allow: テストのクライアントは同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::parity::*;
use super::standalone::*;
#[cfg(feature = "http3")]
use bytes::Buf;
use bytes::Bytes;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// HTTP/2 の応答の (ステータス, 本文)
async fn read_h2_response(resp: h2::client::ResponseFuture) -> Result<(u16, Vec<u8>), String> {
    let resp = resp.await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let mut body = resp.into_body();
    let mut out = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let _ = body.flow_control().release_capacity(chunk.len());
        out.extend_from_slice(&chunk);
    }
    Ok((status, out))
}

/// HTTP/2 の POST を `paths` の順に同じ接続で送る。どれも HEADERS を先に届けてから（少し待って）本文を END_STREAM 付きで
/// 送る（同じ読み取りに本文の全量が見えると veil は溜める経路で起動し、下見を通らない。F-298）。`before_body` は最初の
/// 要求の HEADERS の後、本文を送る前に呼ぶ。本文を送る前に断られることもあるので、本文の送信の失敗は無視して応答を読む
fn h2_posts_body_later(
    tls: bool,
    port: u16,
    paths: &[String],
    body: &[u8],
    before_body: impl FnOnce(),
) -> Result<Vec<(u16, Vec<u8>)>, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let body = Bytes::copy_from_slice(body);
    rt.block_on(async move {
        let run = async move {
            let mut client = h2_connect(tls, port).await?;
            let mut before_body = Some(before_body);
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let req = h2_request(tls, port, "POST", path, &[]);
                let (resp, mut send) =
                    client.send_request(req, false).map_err(|e| e.to_string())?;
                // HEADERS を送り出す（接続の駆動のタスクが書く）
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Some(f) = before_body.take() {
                    f();
                }
                let _ = send.send_data(body.clone(), true);
                out.push(read_h2_response(resp).await?);
            }
            Ok::<_, String>(out)
        };
        tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .map_err(|_| "HTTP/2 POST timed out".to_string())?
    })
}

/// HTTP/3 の GET を `paths` の順に同じ接続で送る
#[cfg(feature = "http3")]
fn h3_gets(port: u16, paths: &[String]) -> Result<Vec<(u16, Vec<u8>)>, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let run = async move {
            let (_endpoint, mut send) = h3_connect(port).await?;
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let req = h3_request(port, "GET", path, &[]);
                let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
                stream.finish().await.map_err(|e| e.to_string())?;
                let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
                let mut body = Vec::new();
                while let Some(mut chunk) = stream.recv_data().await.map_err(|e| e.to_string())? {
                    let n = chunk.remaining();
                    body.extend_from_slice(&chunk.copy_to_bytes(n));
                }
                out.push((resp.status().as_u16(), body));
            }
            Ok::<_, String>(out)
        };
        tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .map_err(|_| "HTTP/3 GET timed out".to_string())?
    })
}

/// chunked の本文が終端まで揃っていれば本文（トレーラは無い前提）
#[cfg(unix)]
fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = data.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&data[..line]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        data = &data[line + 2..];
        if size == 0 {
            return data.starts_with(b"\r\n").then_some(out);
        }
        if data.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

/// 上流が受けたものの記録（リロードの試験〈SIGHUP。unix〉だけが使う。使う側と同じ `cfg` を付ける）
#[cfg(unix)]
type Recorded<T> = Arc<Mutex<Vec<T>>>;

/// 上流（HTTP/1.1、要求ごとに接続を閉じる）。要求の見出しを受けた時点で `heads` に記録し（本文を待たない）、本文の
/// 終わりまで読んだら `bodies` に記録して、`name` を本文にして 200 で応える
#[cfg(unix)]
fn spawn_head_recording_upstream(name: &'static str) -> (u16, Recorded<String>, Recorded<Vec<u8>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let heads: Recorded<String> = Arc::default();
    let bodies: Recorded<Vec<u8>> = Arc::default();
    let (h, b) = (heads.clone(), bodies.clone());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let (heads, bodies) = (h.clone(), b.clone());
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 16384];
                let end = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                };
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                heads.lock().unwrap().push(head.clone());
                let mut raw = buf.split_off(end);
                let lower = head.to_ascii_lowercase();
                let chunked = lower.contains("transfer-encoding: chunked");
                let cl: usize = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                let body = loop {
                    if chunked {
                        if let Some(b) = dechunk(&raw) {
                            break b;
                        }
                    } else if raw.len() >= cl {
                        break raw[..cl].to_vec();
                    }
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => raw.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                };
                bodies.lock().unwrap().push(body);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{name}",
                    name.len()
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
    (port, heads, bodies)
}

/// `veil -t -c <cfg>` の (終了コード, 標準出力と標準エラー)
fn veil_test(cfg: &Path) -> (Option<i32>, String) {
    let out = std::process::Command::new(veil_bin())
        .arg("-t")
        .arg("-c")
        .arg(cfg)
        .output()
        .unwrap();
    (
        out.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// 疑似ヘッダの名前の header 条件を断った誤りの文（ルートと名前を挙げる）
fn assert_pseudo_header_error(text: &str, name: &str) {
    assert!(text.contains("route[0]"), "{name}: {text}");
    assert!(text.contains(&format!("\"{name}\"")), "{name}: {text}");
    assert!(text.contains("pseudo-header"), "{name}: {text}");
}

/// B-550: 報告の設定。1 つ目のルートは `[route.conditions.header]` に疑似ヘッダ `:method` を書き、同じパスの 2 つ目の
/// ルートはクライアント（127.0.0.1）を IP 制限で断る。以前の veil はこの設定を受け付け、本文を HEADERS の後から送る
/// HTTP/2 の POST だけ、下見が 1 つ目のルートを選んで検査し、本番が 2 つ目のルートで検査せずに上流へ送った（200）。
///
/// 今は読み込みで断る（`veil -t` の誤り。起動とリロードは [`b550_pseudo_header_conditions_are_rejected`]）。読み込みが
/// 受け付けたとしても（下見が疑似ヘッダを除いて解決し、検査したルートで中継するだけなら）、どのプロトコルの要求も
/// 2 つ目のルートの 403 になり、どちらの上流にも届かない
#[test]
fn b550_pseudo_header_condition_does_not_route_around_security() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up1, seen1) = spawn_recording_upstream(|_| (200, String::new(), b"upstream-1".to_vec()));
    let (up2, seen2) = spawn_recording_upstream(|_| (200, String::new(), b"upstream-2".to_vec()));
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/b550/*"
[route.conditions.header]
":method" = "POST"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up1}/"

[[route]]
[route.conditions]
path = "/b550/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up2}/"
[route.security]
denied_ips = ["127.0.0.0/8", "::1"]
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, &config).unwrap();
    let (code, out) = veil_test(&cfg);
    if code == Some(1) {
        assert_pseudo_header_error(&out, ":method");
        return;
    }
    assert_eq!(code, Some(0), "veil -t:\n{out}");

    let veil = spawn_config(dir.path(), ports, &config);
    let body = vec![b'x'; 3000];
    // HTTP/1.1・HTTP/2 の GET と、本文を HEADERS と一緒に送る POST（溜める経路）
    for proto in all_protos() {
        let get = fetch(proto, ports, "GET", "/b550/get", &[], b"");
        assert_eq!(get.status, 403, "{proto:?} GET: {}", veil.log());
        let post = fetch(proto, ports, "POST", "/b550/post", &[], &body);
        assert_eq!(post.status, 403, "{proto:?} POST: {}", veil.log());
    }
    // 本文を HEADERS の後から送る HTTP/2 の POST（本文を待たずに経路を決める下見を通る）。h2c と TLS の両方の結果を
    // 集めてから見る
    let mut split = Vec::new();
    for tls in [false, true] {
        let port = if tls { ports.tls } else { ports.clear };
        let paths = [format!("/b550/split-{tls}")];
        let r = h2_posts_body_later(tls, port, &paths, &body, || {}).unwrap();
        let (status, resp) = &r[0];
        split.push((tls, *status, String::from_utf8_lossy(resp).into_owned()));
    }
    assert!(
        split.iter().all(|(_, status, _)| *status == 403),
        "split POSTs (tls, status, body): {split:?}\n{}",
        veil.log()
    );
    let heads = |seen: &Arc<Mutex<Vec<UpstreamSeen>>>| -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|s| s.head.clone())
            .collect()
    };
    assert!(
        heads(&seen1).is_empty(),
        "upstream-1 saw {:?}",
        heads(&seen1)
    );
    assert!(
        heads(&seen2).is_empty(),
        "upstream-2 saw {:?}",
        heads(&seen2)
    );
}

/// B-550: `[route.conditions.header]` の疑似ヘッダの名前（どの要求にも当たらない）は設定の誤り。`veil -t` と起動は
/// 理由（ルートと名前）を出して終了コード 1 で止まり、動いている veil のリロードは拒まれて前のルートのまま
#[cfg(unix)]
#[test]
fn b550_pseudo_header_conditions_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let port = free_port();
    let config = |header: &str, body: &str| {
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"

[[route]]
[route.conditions]
path = "/api/*"
{header}
[route.action]
type = "Respond"
status = 200
body = "{body}"
"#
        )
    };
    let pseudo = |name: &str| {
        format!("[route.conditions.header]\n\"x-version\" = \"v2\"\n\"{name}\" = \"x\"")
    };

    for name in [":method", ":path", ":authority", ":scheme"] {
        std::fs::write(&cfg, config(&pseudo(name), "bad")).unwrap();
        let (code, out) = veil_test(&cfg);
        assert_eq!(code, Some(1), "{name}: veil -t:\n{out}");
        assert!(out.contains("test failed"), "{name}: veil -t:\n{out}");
        assert_pseudo_header_error(&out, name);

        let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
        let status = veil.wait_exit(Duration::from_secs(30));
        let log = veil.log();
        let status = status
            .unwrap_or_else(|| panic!("{name}: veil kept running with the configuration:\n{log}"));
        assert_eq!(status.code(), Some(1), "{name}: exit {status:?}:\n{log}");
        let line = log
            .lines()
            .find(|l| l.contains("Config load error"))
            .unwrap_or_else(|| panic!("{name}: no load error line:\n{log}"));
        assert_pseudo_header_error(line, name);
    }

    // 普通のヘッダの名前の条件は通る
    std::fs::write(
        &cfg,
        config("[route.conditions.header]\n\"x-version\" = \"v2\"", "v2"),
    )
    .unwrap();
    let (code, out) = veil_test(&cfg);
    assert_eq!(code, Some(0), "veil -t:\n{out}");

    // 動いている veil のリロードは拒まれ、前のルートのまま
    std::fs::write(&cfg, config("", "api-v1")).unwrap();
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let body = |path: &str| http1_get(port, path).map(|r| (r.status, r.text()));
    assert_eq!(body("/api/x").unwrap(), (200, "api-v1".to_string()));
    std::fs::write(&cfg, config(&pseudo(":method"), "bad")).unwrap();
    veil.sighup();
    let rejected = wait_until(Duration::from_secs(10), || {
        veil.log()
            .lines()
            .any(|l| l.contains("Failed to reload configuration") && l.contains("pseudo-header"))
    });
    assert!(rejected, "reload was not rejected; log:\n{}", veil.log());
    assert_eq!(body("/api/x").unwrap(), (200, "api-v1".to_string()));
}

/// B-550: 本文を HEADERS の後から送る HTTP/2 の POST の、HEADERS と本文の間に設定を読み直す（同じパスのルートを、クライアントを
/// IP 制限で断る別の上流のルートへ替える）。要求は HEADERS で選んで検査したルート（読み直す前の設定のもの）で終わり、
/// 読み直した後のルートの上流には届かない（中継は HEADERS の時点で始まっていて、上流は見出しを受けている）。
/// 読み直した後に始まる要求は新しいルートで断られる
#[cfg(unix)]
#[test]
fn b550_reload_between_headers_and_body_keeps_the_checked_route() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up1, heads1, bodies1) = spawn_head_recording_upstream("upstream-1");
    let (up2, seen2) = spawn_recording_upstream(|_| (200, String::new(), b"upstream-2".to_vec()));
    let listeners = listeners_toml(ports, &cert, &key);
    let v1 = format!(
        "{listeners}\n[[route]]\n[route.conditions]\npath = \"/r/*\"\n[route.action]\ntype = \"Proxy\"\n\
         url = \"http://127.0.0.1:{up1}/\"\n"
    );
    let v2 = format!(
        "{listeners}\n[[route]]\n[route.conditions]\npath = \"/r/*\"\n[route.action]\ntype = \"Proxy\"\n\
         url = \"http://127.0.0.1:{up2}/\"\n[route.security]\ndenied_ips = [\"127.0.0.0/8\", \"::1\"]\n"
    );
    let cfg = dir.path().join("config.toml");
    let veil = spawn_config(dir.path(), ports, &v1);
    let status = |path: &str| http1_get(ports.clear, path).map(|r| r.status).unwrap_or(0);
    let body = vec![b'y'; 3000];

    for (i, tls) in [false, true].into_iter().enumerate() {
        // 読み直す前の設定（1 回目は起動の設定）
        if i > 0 {
            std::fs::write(&cfg, &v1).unwrap();
            veil.sighup();
            assert!(
                wait_until(Duration::from_secs(10), || status(&format!("/r/v1-{i}"))
                    == 200),
                "reload to v1 was not applied; log:\n{}",
                veil.log()
            );
        }
        let port = if tls { ports.tls } else { ports.clear };
        let path = format!("/r/inflight-{tls}");
        let r = h2_posts_body_later(tls, port, std::slice::from_ref(&path), &body, || {
            // 上流が見出しを受けた（veil がルートを決めて中継を始めた）
            let needle = format!("/inflight-{tls} ");
            assert!(
                wait_until(Duration::from_secs(10), || heads1
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|h| h.contains(&needle))),
                "upstream-1 did not see the request head; log:\n{}",
                veil.log()
            );
            std::fs::write(&cfg, &v2).unwrap();
            veil.sighup();
            assert!(
                wait_until(Duration::from_secs(10), || status(&format!("/r/v2-{tls}"))
                    == 403),
                "reload to v2 was not applied; log:\n{}",
                veil.log()
            );
        })
        .unwrap();
        assert_eq!(
            (r[0].0, String::from_utf8_lossy(&r[0].1).into_owned()),
            (200, "upstream-1".to_string()),
            "tls = {tls}; log:\n{}",
            veil.log()
        );
        assert!(
            bodies1.lock().unwrap().contains(&body),
            "upstream-1 did not receive the whole body (tls = {tls})"
        );
        // 読み直した後の要求は新しいルートで断られる
        let paths = [format!("/r/after-{tls}")];
        let r = h2_posts_body_later(tls, port, &paths, &body, || {}).unwrap();
        assert_eq!(r[0].0, 403, "tls = {tls}; log:\n{}", veil.log());
    }
    let heads2: Vec<String> = seen2
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.head.clone())
        .collect();
    assert!(heads2.is_empty(), "upstream-2 saw {heads2:?}");
}

/// B-551: 重み付き分割（50:50）のルートへ、本文を待たずに中継を始める要求（HTTP/2 の本文を後から送る POST・HTTP/3 の
/// GET）を送ると、両方の分割先へ届く（以前の HTTP/3 は全部を最初の分割先へ送った）。HTTP/2 の POST はストリーミングの
/// 経路で中継される（上流は chunked で受ける）
#[test]
fn b551_split_is_drawn_for_requests_relayed_before_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (upa, seena) = spawn_recording_upstream(|_| (200, String::new(), b"A".to_vec()));
    let (upb, seenb) = spawn_recording_upstream(|_| (200, String::new(), b"B".to_vec()));
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/split/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{upa}/"
[route.traffic]
split = [
  {{ url = "http://127.0.0.1:{upa}/", weight = 50 }},
  {{ url = "http://127.0.0.1:{upb}/", weight = 50 }},
]
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // 50:50 で 24 回が全部同じ側へ行く確率は 2^-23
    const N: usize = 24;
    let tally = |what: &str, rs: &[(u16, Vec<u8>)]| {
        let mut a = 0;
        let mut b = 0;
        for (status, body) in rs {
            assert_eq!(*status, 200, "{what}: {}", veil.log());
            match body.as_slice() {
                b"A" => a += 1,
                b"B" => b += 1,
                other => panic!(
                    "{what}: unexpected body {:?}",
                    String::from_utf8_lossy(other)
                ),
            }
        }
        assert!(a > 0 && b > 0, "{what}: A {a}, B {b} (both must be chosen)");
    };
    let body = vec![b'z'; 3000];
    for tls in [false, true] {
        let port = if tls { ports.tls } else { ports.clear };
        let paths: Vec<String> = (0..N).map(|i| format!("/split/h2-{tls}-{i}")).collect();
        let rs = h2_posts_body_later(tls, port, &paths, &body, || {}).unwrap();
        tally(&format!("HTTP/2 POST (tls = {tls})"), &rs);
    }
    // HTTP/2 の POST はストリーミングの経路を通った（溜める経路は Content-Length で送る）
    for seen in [&seena, &seenb] {
        for s in seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.head.contains("/h2-"))
        {
            assert!(
                s.head
                    .to_ascii_lowercase()
                    .contains("transfer-encoding: chunked"),
                "not relayed as a stream: {}",
                s.head
            );
            assert!(s.complete && s.body == body, "body differs: {}", s.head);
        }
    }
    #[cfg(feature = "http3")]
    {
        let paths: Vec<String> = (0..N).map(|i| format!("/split/h3-{i}")).collect();
        let rs = h3_gets(ports.tls, &paths).unwrap();
        tally("HTTP/3 GET", &rs);
    }
}
