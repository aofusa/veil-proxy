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
//! - B-552: 要求の `[route.security]` は 1 回だけ検査する（レート制限を 1 回だけ数える）。下見が検査した要求を溜める
//!   経路へ回すと、溜める経路がもう一度検査していた。HTTP/2 の下見が断った要求は、本文を待たずに断りの応答を返す。
//! - B-553: HTTP/3 の `classify` の検査の印は、検査したルートと一緒にだけタスクへ渡す（以前はキャッシュの結果だけを
//!   渡し、設定のリロードの後にタスクが引き直した別のルートを検査せずに使った）。
//! - B-554: HTTP/2 の本文が HEADERS の後から届く要求は、`content-length` が `max_request_body_size` を超えていれば
//!   本文を待たずに 413 で断る（以前は上流へ中継を始め、上限を超えたところで RST_STREAM で切った）。宣言の無い本文が
//!   上限を超えたときも、応答を始める前なら 413 を返してから RST_STREAM(NO_ERROR) にする（以前は応答の無いリセット）。
//! - B-555: HTTP/1.1 の chunked の要求本文が `max_chunked_body_size` を超えたら 413 を返す（以前は 502）。本文の終端は
//!   上流へ届かない（見出しと一緒に届いた本文も、上限を見てから送る）。
//! - B-557: HTTP/1.1 の `[route.security]` の断りと veil 全体の上限の断り（431・414・413）は、アクセスログ・メトリクスに
//!   1 回ずつ載る（以前は既製の応答を書いて記録せずに閉じていた）。
//! - B-580: HTTP/1.1 の veil 全体の本文の上限・gRPC の本文の上限（h2c の上流）の 413 は、送信中の本文を読み捨ててから
//!   閉じる（以前は未読の本文を残して閉じ、RST で応答がクライアントに届かなかった）。
//! - B-579: HTTP/1.1 の 400（要求行・パス・`Content-Length`・フレーミング・Host・チャンクの誤り）、ルートの無い 404、
//!   WebSocket の上流に健全なサーバが無い 502 は、アクセスログ・メトリクスに 1 回ずつ載る。
//! - B-586: HTTP/2 の本文が中継の途中で `max_request_body_size` を超えてメインループが返す 413 は、要求のタスクが
//!   アクセスログ・メトリクスに 1 回記録する。
//! - B-588: HTTP/3 の本文を待たずに中継する Proxy の要求は、メインループがストリームを表から外すときにアクセスログ・
//!   メトリクスに 1 回記録する（以前は成功の応答も、メインループが返す 413・502 も記録しなかった）。
//! - B-617・B-618: HTTP/3 の接続のクレジットが尽きている間の応答（メインループが返す 502、ルートが `Server` を消す応答の
//!   見出し）は、送り直しの状態で待ってからそのままの形で届く（以前の 502 は届かず、送り直しの見出しは veil の `server` を
//!   付けた）。
//! - B-619: 接続ごと閉じた HTTP/3 の要求も 1 回記録し、応答の見出しの前にリセットされた要求は記録しない。
//! - B-736: Proxy-Wasm のローカル応答の閉じる求め（`connection: close`）で閉じる接続は、クライアントがまだ読まれていない次の
//!   要求を書いていても、応答が最後まで届く（読み捨ててから閉じる。RST にしない）。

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

/// HTTP/2 の POST を `paths` の順に同じ接続で送る。どれも veil が HEADERS を処理したと確かめてから（[`h2_processed_so_far`]）
/// 本文を END_STREAM 付きで送る（同じ読み取りに本文の全量が見えると veil は溜める経路で起動し、下見を通らない。F-298）。
/// `before_body` は最初の要求の確かめの後、本文を送る前に呼ぶ。本文を送る前に断られることもあるので、本文の送信の失敗は
/// 無視して応答を読む
fn h2_posts_body_later(
    tls: bool,
    port: u16,
    paths: &[String],
    body: &[u8],
    before_body: impl FnOnce(),
) -> Result<Vec<(u16, Vec<u8>)>, String> {
    h2_posts_body_later_with(tls, port, paths, &[], body, before_body)
}

/// [`h2_posts_body_later`] の要求に `headers` を足すもの
fn h2_posts_body_later_with(
    tls: bool,
    port: u16,
    paths: &[String],
    headers: &[(String, String)],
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
            let (mut client, mut ping) = h2_connect_with_ping(tls, port).await?;
            let mut before_body = Some(before_body);
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let req = h2_request(tls, port, "POST", path, headers);
                let (resp, mut send) =
                    client.send_request(req, false).map_err(|e| e.to_string())?;
                // veil が HEADERS を本文なしで処理した（以前は 50ms 待つだけで、veil がその間に読めないと HEADERS と
                // 本文の全量を 1 回で読み、溜める経路で起動した。B-626 の見直し 5）
                h2_processed_so_far(&mut ping)
                    .await
                    .map_err(|e| format!("{path}: {e}"))?;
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

/// HTTP/2 のクライアントの確かめ: この接続にここまでに積んだフレーム（直前の要求の HEADERS・本文の断片の DATA）を、veil が
/// 処理し終えた。PING の往復を 2 回待つ（B-626 の見直し 5。[`h2_posts_body_later_with`]・[`b554_h2_send`] が、次を書く
/// 前に呼ぶ。以前は 50ms 待つだけで、veil がその間に読めないと続けて書いたものを 1 回で読んだ）。
///
/// 順序の理由: veil は読み込んだフレームを順に、その場で処理する（次のフレームを読む前に）。HEADERS ならその要求の経路を
/// 決め（`h2_spawn_for_request`。次のフレームが本文の全量の DATA なら溜める経路）、本文を待たずに中継するストリームの DATA
/// なら受けた量に足して上限と比べ、上限の内なら要求のタスクへ渡す列に積む（溜める経路の DATA は `process_frame` が溜めて
/// 比べる）。PING の応答は PING を処理したその場で書く（`handle_ping` の `write_all`。後の書き出しを待たない）。だから、先に
/// 積んだフレームより後ろに並んだ PING の応答が届いたなら、そのフレームは後から書くものを見ずに処理されている（後から書く
/// ものを veil が読むのは後の読み取り）。1 回では足りない: h2 のクライアントは接続の駆動の 1 回の中で、PING をストリームの
/// フレームより先に書き出し用の buffer へ積む（`poll_ready` が PING、その後の `poll_complete` が HEADERS・DATA）ので、
/// 同時に積んだ 1 回目の PING は先に積んだフレームより前に届き得る。フレームと 1 回目の PING は駆動が回る前に積む（間に
/// `await` が無い）ので、1 回目の応答が届いた時点でそのフレームは同じ駆動の中で buffer に積まれている（buffer は先入れ
/// 先出し）。その後に積む 2 回目の PING はその後ろに並ぶ。DATA は送信のウィンドウ（既定 65,535 バイト）に収まる大きさで
/// あること（足りないと h2 は DATA を積まずに待たせる。ここで使う断片は 1,000 バイト以下）。
///
/// 本文を待たずに中継するストリームの DATA は、処理したその場ではメインループの列（`req_pending`）に積むだけで、要求の
/// タスクとのチャネルへ移すのはメインループの周回の始めの `drive_h2_streams`。メインループは読み込みバッファの残りを処理し
/// 終えてから次を読み、次に読んだフレームを処理する前に必ず周回の始めを通る。PING の応答の後に書いたものは後の読み取りで
/// 届くので、それを処理する時点で先の DATA はチャネルに移っている（チャネルが満ちていなければ。満ちるのは要求のタスクが
/// 4 つ以上の断片を受け取らずにいるときだけ）。要求のタスクがそれを受け取って上流へ渡したか（タスクは別に動く）までは
/// 分からない。
///
/// PING は接続のフレームなので、veil がそのストリームを断った・リセットした場合も応答する。接続ごと閉じられた（PING が
/// 誤りを返した）ときは確かめを打ち切り、呼び出し側の送信（失敗は無視）と応答の読み取りが理由を返す
async fn h2_processed_so_far(ping: &mut h2::PingPong) -> Result<(), String> {
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(10), ping.ping(h2::Ping::opaque())).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Ok(()),
            Err(_) => return Err("veil did not answer a PING within 10 s".to_string()),
        }
    }
    Ok(())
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
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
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

/// B-552: レート制限は 1 要求を 1 回だけ数える。gRPC の content-type の要求を HTTP/1.1 の上流のルートへ送ると、本文を
/// 待たずに中継できない（トレーラを HTTP/1.1 で受けられない）ので溜める経路になる。以前は下見（HTTP/2 の本文が HEADERS の
/// 後から届く要求の下見・HTTP/3 の `classify`）が検査してから溜める経路へ回し、溜める経路がもう一度検査して 1 要求で
/// 2 回数えた（上限 3 のルートが 2 件目から 429 を返した）。今は N 件を受けて N + 1 件目だけが 429。
///
/// 上限の窓が揺れない理由: レート制限は（ルート, IP）ごとに、今の分の数と、前の分の数に分の残りの割合を掛けたもの
/// （切り上げ）の和で推定する。前の分に p 件あると、推定が p より小さくなるのは分の境目から 60 / p 秒たった後
/// （p ≤ N = 3 なら 20 秒）なので、数秒で送るこの N + 1 件は分の境目をまたいでも推定が送った数と等しい。プロトコルごとに
/// veil を起動し直す（表のキーは 1 つだけになり、ほかのキーとスロットを分け合って早く 429 になることも無い）
#[test]
fn b552_rate_limit_counts_each_buffered_request_once() {
    const N: usize = 3;
    let protos: Vec<Proto> = all_protos()
        .into_iter()
        .filter(|p| *p != Proto::H1)
        .collect();
    let mut results = Vec::new();
    for proto in protos {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let ports = Ports::alloc();
        let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let config = format!(
            r#"{listeners}
[[route]]
[route.conditions]
path = "/rl/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
[route.security]
rate_limit_requests_per_min = {N}
"#,
            listeners = listeners_toml(ports, &cert, &key),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        let paths: Vec<String> = (1..=N + 1).map(|i| format!("/rl/{proto:?}-{i}")).collect();
        let statuses: Vec<u16> = if proto == Proto::H3 {
            paths
                .iter()
                .map(|p| {
                    fetch(
                        proto,
                        ports,
                        "POST",
                        p,
                        &[("content-type", "application/grpc")],
                        b"grpc-body",
                    )
                    .status
                })
                .collect()
        } else {
            let tls = proto == Proto::H2Tls;
            let port = if tls { ports.tls } else { ports.clear };
            let headers = [("content-type".to_string(), "application/grpc".to_string())];
            h2_posts_body_later_with(tls, port, &paths, &headers, b"grpc-body", || {})
                .unwrap()
                .into_iter()
                .map(|(status, _)| status)
                .collect()
        };
        let reached = seen.lock().unwrap().len();
        results.push((proto, statuses, reached, veil.log()));
    }
    let mut want = vec![200u16; N];
    want.push(429);
    for (proto, statuses, reached, log) in &results {
        assert_eq!(
            (statuses, *reached),
            (&want, N),
            "{proto:?} (statuses, requests the upstream received); all: {:?}\nlog:\n{log}",
            results
                .iter()
                .map(|(p, s, r, _)| (p, s, r))
                .collect::<Vec<_>>()
        );
    }
}

/// 本文を待たずに断られる HTTP/2 の要求の手順の結果（パス, ステータス, 本文）
type H2Outcome = (String, u16, Vec<u8>);

/// B-552 の HTTP/2 の手順を 1 つの接続で順に送る。`Err` は応答が `wait` 以内に来なかった等（そこで止める）
async fn b552_h2_steps(
    tls: bool,
    port: u16,
    window: Bytes,
    big: Bytes,
) -> Result<Vec<H2Outcome>, String> {
    let wait = Duration::from_secs(10);
    let mut client = h2_connect(tls, port).await?;
    let mut out: Vec<H2Outcome> = Vec::new();
    let mut push = |path: &str, r: (u16, Vec<u8>)| out.push((path.to_string(), r.0, r.1));
    // 要求ヘッダだけ送り、本文を送る前に応答を待つ。応答の後に本文を送ってみる（断った要求の本文は捨てられる）
    let headers_only = |client: &mut h2::client::SendRequest<Bytes>, method: &str, path: &str| {
        client
            .send_request(h2_request(tls, port, method, path, &[]), false)
            .map_err(|e| format!("{path}: {e}"))
    };
    // 1. IP 制限で断るルート: 本文を 1 バイトも送らずに 403
    let path = "/deny-ip/step1";
    let (resp, mut send) = headers_only(&mut client, "POST", path)?;
    let r = tokio::time::timeout(wait, read_h2_response(resp))
        .await
        .map_err(|_| format!("{path}: no response before the body was sent"))??;
    push(path, r);
    let _ = send.send_data(window.clone(), true);
    // 2. メソッドで断るルート: HEADERS の直後に受信のウィンドウいっぱいの本文（END_STREAM 無し）。本文の終わりを
    // 待たずに 405。届いた本文は捨てて、接続のウィンドウを返す（返さないと 3 の本文が届かない）
    let path = "/deny-method/step2";
    let (resp, mut send) = headers_only(&mut client, "PUT", path)?;
    send.send_data(window.clone(), false)
        .map_err(|e| format!("{path}: {e}"))?;
    let r = tokio::time::timeout(wait, read_h2_response(resp))
        .await
        .map_err(|_| format!("{path}: no response before the end of the body"))??;
    push(path, r);
    let _ = send.send_data(Bytes::new(), true);
    // 3. 同じ接続の、通るルートへの大きな本文（受信のウィンドウの 3 倍）
    let path = "/ok/step3";
    let (resp, mut send) = headers_only(&mut client, "POST", path)?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    send.send_data(big, true)
        .map_err(|e| format!("{path}: {e}"))?;
    let r = tokio::time::timeout(Duration::from_secs(30), read_h2_response(resp))
        .await
        .map_err(|_| format!("{path}: no response (connection window not returned?)"))??;
    push(path, r);
    // 4. 上限 2 のルートへ 2 件（本文は HEADERS の後から）
    for path in ["/rl/step4", "/rl/step5"] {
        let (resp, mut send) = headers_only(&mut client, "POST", path)?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = send.send_data(Bytes::from_static(b"payload"), true);
        let r = tokio::time::timeout(wait, read_h2_response(resp))
            .await
            .map_err(|_| format!("{path}: no response"))??;
        push(path, r);
    }
    // 5. 3 件目は本文を送る前に 429
    let path = "/rl/step6";
    let (resp, mut send) = headers_only(&mut client, "POST", path)?;
    let r = tokio::time::timeout(wait, read_h2_response(resp))
        .await
        .map_err(|_| format!("{path}: no response before the body was sent"))??;
    push(path, r);
    let _ = send.send_data(window, true);
    // 6. 断った後も同じ接続で次の要求が通る
    let path = "/ok/step7";
    let (resp, mut send) = headers_only(&mut client, "POST", path)?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = send.send_data(Bytes::from_static(b"payload"), true);
    let r = tokio::time::timeout(wait, read_h2_response(resp))
        .await
        .map_err(|_| format!("{path}: no response"))??;
    push(path, r);
    Ok(out)
}

/// `veil_proxy_http_requests_total` の `status` ごとの合計
fn requests_with_status(metrics: &str, status: u16) -> u64 {
    let label = format!("status=\"{status}\"");
    metrics
        .lines()
        .filter(|l| l.starts_with("veil_proxy_http_requests_total{") && l.contains(&label))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as u64
}

/// B-552: 本文が HEADERS の後から届く HTTP/2 の要求（本文を待たずに中継できる要求）を下見の検査が断ったら、本文を
/// 待たずに断りの応答（溜める経路と同じ 403・405・429 と本文）を返す。以前は溜める経路へ回して本文の終わりを待ち、
/// もう一度検査していた（大きなアップロードを全部受けてから断り、レート制限を 2 回数えた）。
///
/// 断った要求の本文は捨て、接続の受信のウィンドウを返す（ウィンドウを 65,535 バイトにして、断った要求に 1 窓ぶん
/// 送らせる。返さなければ、同じ接続の次の要求の本文が届かない）。断った要求は上流に届かず、メトリクスは 1 回だけ
/// 数える。レート制限は 1 要求を 1 回だけ数える（上限 2 なら 2 件を受けて 3 件目が 429）。h2c と TLS で veil を起動し直す
/// （レート制限の表のキーを 1 つにする。[`b552_rate_limit_counts_each_buffered_request_once`]）
#[test]
fn b552_h2_denied_request_is_answered_before_the_body() {
    const WINDOW: usize = 65_535;
    let window = Bytes::from(vec![b'w'; WINDOW]);
    let big = Bytes::from(vec![b'b'; WINDOW * 3]);
    for tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let ports = Ports::alloc();
        let (up_denied, seen_denied) =
            spawn_recording_upstream(|_| (200, String::new(), b"denied".to_vec()));
        let (up_ok, seen_ok) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let config = format!(
            r#"{listeners}
[http2]
initial_window_size = {WINDOW}
connection_window_size = {WINDOW}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/deny-ip/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up_denied}/"
[route.security]
denied_ips = ["127.0.0.0/8", "::1"]

[[route]]
[route.conditions]
path = "/deny-method/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up_denied}/"
[route.security]
allowed_methods = ["GET"]

[[route]]
[route.conditions]
path = "/rl/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up_ok}/"
[route.security]
rate_limit_requests_per_min = 2

[[route]]
[route.conditions]
path = "/ok/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up_ok}/"
"#,
            listeners = listeners_toml(ports, &cert, &key),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        let port = if tls { ports.tls } else { ports.clear };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let steps = rt.block_on(b552_h2_steps(tls, port, window.clone(), big.clone()));
        let steps = steps.unwrap_or_else(|e| panic!("tls = {tls}: {e}\nlog:\n{}", veil.log()));
        let got: Vec<(&str, u16, String)> = steps
            .iter()
            .map(|(p, s, b)| (p.as_str(), *s, String::from_utf8_lossy(b).into_owned()))
            .collect();
        let want = vec![
            ("/deny-ip/step1", 403, "Forbidden".to_string()),
            ("/deny-method/step2", 405, "Method Not Allowed".to_string()),
            ("/ok/step3", 200, "ok".to_string()),
            ("/rl/step4", 200, "ok".to_string()),
            ("/rl/step5", 200, "ok".to_string()),
            ("/rl/step6", 429, "Too Many Requests".to_string()),
            ("/ok/step7", 200, "ok".to_string()),
        ];
        assert_eq!(got, want, "tls = {tls}; log:\n{}", veil.log());
        // 断った要求は上流に届かない。通った要求の本文は全部届く
        let heads = |seen: &Arc<Mutex<Vec<UpstreamSeen>>>| -> Vec<String> {
            seen.lock()
                .unwrap()
                .iter()
                .map(|s| s.head.clone())
                .collect()
        };
        let denied = heads(&seen_denied);
        assert!(
            denied.is_empty(),
            "tls = {tls}: denied upstream saw {denied:?}"
        );
        let reached = heads(&seen_ok);
        for (step, want) in [
            ("/step3 ", true),
            ("/step4 ", true),
            ("/step5 ", true),
            ("/step6 ", false),
            ("/step7 ", true),
        ] {
            assert_eq!(
                reached.iter().any(|h| h.contains(step)),
                want,
                "tls = {tls}: {step} in {reached:?}"
            );
        }
        assert!(
            seen_ok
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.complete && s.body == big),
            "tls = {tls}: the large body did not reach the upstream"
        );
        // 断った要求はそれぞれ 1 回だけ数える
        let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        for status in [403, 405, 429] {
            assert_eq!(
                requests_with_status(&metrics, status),
                1,
                "tls = {tls}: status {status}\n{metrics}"
            );
        }
    }
}

/// `veil_proxy_cache_misses_total` の合計（使うのはリロードの試験〈SIGHUP。unix〉だけ）
#[cfg(all(unix, feature = "http3"))]
fn cache_misses(port: u16) -> u64 {
    http1_get(port, "/__metrics")
        .map(|r| r.text())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("veil_proxy_cache_misses_total"))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as u64
}

/// B-553: HTTP/3 の要求の HEADERS と本文の終わり（FIN）の間に設定を読み直しても、要求は `classify` が HEADERS で選んで
/// 検査したルートで終わる。
///
/// 読み直す前のルートはトラフィック制御（`split`）の付いたキャッシュのルートで、上流はヘルスチェックで不健全にして
/// 選べなくしておく。`classify` は検査を通し、キャッシュを引いて（外れ）、上流を選べずにバッファ経路へ回す。以前は
/// トラフィック制御の選んだルートをタスクへ渡さず、キャッシュの結果（検査済みの印を兼ねていた）だけを渡していたので、
/// 読み直した後にタスクが引き直したルート（クライアントを IP 制限で断るルート）を検査せずに、その上流へ中継した（200）。
/// 今は `classify` が検査したルートで終わる（上流を選べないので 502）。読み直した後のルートの上流には届かない。
///
/// `classify` が走ったことはキャッシュの外れの数（メトリクス）で確かめてから読み直す
#[cfg(all(unix, feature = "http3"))]
#[test]
fn b553_h3_reload_after_classify_keeps_the_checked_route() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // 読み直す前の上流: ヘルスチェック（/health）にだけ 503 を返す
    let (up1, seen1) = spawn_recording_upstream(|head| {
        if head.contains("/health") {
            (503, String::new(), b"down".to_vec())
        } else {
            (200, String::new(), b"upstream-1".to_vec())
        }
    });
    let (up2, seen2) = spawn_recording_upstream(|_| (200, String::new(), b"upstream-2".to_vec()));
    let listeners = listeners_toml(ports, &cert, &key);
    let v1 = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."old"]
algorithm = "round_robin"
servers = ["http://127.0.0.1:{up1}"]
[upstreams."old".health_check]
path = "/health"
interval_secs = 1
timeout_secs = 1
healthy_statuses = [200]
unhealthy_threshold = 1
healthy_threshold = 1

[[route]]
[route.conditions]
path = "/b553/*"
[route.action]
type = "Proxy"
upstream = "old"
[route.traffic]
split = [{{ upstream = "old", weight = 100 }}]
[route.cache]
enabled = true
methods = ["GET"]
"#
    );
    let v2 = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/b553/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up2}/"
[route.security]
denied_ips = ["127.0.0.0/8", "::1"]
"#
    );
    let cfg = dir.path().join("config.toml");
    let veil = spawn_config(dir.path(), ports, &v1);
    // 上流が不健全になる（選べる上流が無いので 502）まで待つ
    let mut probe = 0;
    let down = wait_until(Duration::from_secs(20), || {
        probe += 1;
        http1_get(ports.clear, &format!("/b553/probe-{probe}"))
            .map(|r| r.status == 502)
            .unwrap_or(false)
    });
    assert!(
        down,
        "the upstream did not become unhealthy; log:\n{}",
        veil.log()
    );
    let misses_before = cache_misses(ports.clear);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let r: Result<(u16, Vec<u8>), String> = rt.block_on(async {
        let run = async {
            let (_endpoint, mut send) = h3_connect(ports.tls).await?;
            let req = h3_request(ports.tls, "GET", "/b553/inflight", &[]);
            // HEADERS だけ（FIN 無し）
            let mut stream = send.send_request(req).await.map_err(|e| e.to_string())?;
            tokio::task::block_in_place(|| {
                // `classify` がキャッシュを引いた（HEADERS を受けて、ルートを選んで検査した）
                assert!(
                    wait_until(Duration::from_secs(10), || cache_misses(ports.clear)
                        > misses_before),
                    "classify did not run; log:\n{}",
                    veil.log()
                );
                std::fs::write(&cfg, &v2).unwrap();
                veil.sighup();
                assert!(
                    wait_until(Duration::from_secs(10), || {
                        http1_get(ports.clear, "/b553/v2-probe")
                            .map(|r| r.status == 403)
                            .unwrap_or(false)
                    }),
                    "reload to v2 was not applied; log:\n{}",
                    veil.log()
                );
            });
            stream.finish().await.map_err(|e| e.to_string())?;
            let resp = stream.recv_response().await.map_err(|e| e.to_string())?;
            let mut body = Vec::new();
            while let Some(mut chunk) = stream.recv_data().await.map_err(|e| e.to_string())? {
                let n = chunk.remaining();
                body.extend_from_slice(&chunk.copy_to_bytes(n));
            }
            Ok::<_, String>((resp.status().as_u16(), body))
        };
        tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .map_err(|_| "HTTP/3 GET timed out".to_string())?
    });
    let (status, body) = r.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
    let reached2: Vec<String> = seen2
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.head.clone())
        .collect();
    assert_eq!(
        (
            status,
            String::from_utf8_lossy(&body).into_owned(),
            reached2
        ),
        (502, "Bad Gateway".to_string(), Vec::new()),
        "log:\n{}",
        veil.log()
    );
    // 読み直す前の上流はヘルスチェックしか受けていない（不健全になる前のプローブを除く）
    let inflight = seen1
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.head.contains("/inflight"));
    assert!(!inflight, "the old upstream received the request");
}

/// B-554 の試験の本文の上限（`max_request_body_size`）
const B554_LIMIT: usize = 1000;

/// B-554 の試験の設定: `/lim/*` は本文の上限 [`B554_LIMIT`] とレート制限 2 の、`upstream` への Proxy のルート
fn b554_config(ports: Ports, cert: &Path, key: &Path, upstream: u16) -> String {
    format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/lim/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{upstream}/"
[route.security]
max_request_body_size = {B554_LIMIT}
rate_limit_requests_per_min = 2
"#,
        listeners = listeners_toml(ports, cert, key),
    )
}

/// HTTP/2 の要求の HEADERS（END_STREAM 無し）を送り、`pieces` を 1 つずつ END_STREAM 無しで送ってから、応答を待つ。
/// `finish` なら最後の断片に END_STREAM を付ける。HEADERS と各断片の後、次を書く前に veil がそこまでを処理したと確かめる
/// （[`h2_processed_so_far`]。以前は 50ms 待つだけで、混んだ機械では veil が 2 つの断片を 1 回で読んだ。B-626 の見直し 5）。
/// 応答の後の本文の送信の失敗は気にしない
async fn b554_h2_send(
    client: &mut h2::client::SendRequest<Bytes>,
    ping: &mut h2::PingPong,
    req: http::Request<()>,
    pieces: &[Bytes],
    finish: bool,
    what: &str,
) -> Result<(u16, Vec<u8>), String> {
    let (resp, mut send) = client
        .send_request(req, false)
        .map_err(|e| format!("{what}: {e}"))?;
    for (i, p) in pieces.iter().enumerate() {
        h2_processed_so_far(ping)
            .await
            .map_err(|e| format!("{what}: {e}"))?;
        let end = finish && i + 1 == pieces.len();
        send.send_data(p.clone(), end)
            .map_err(|e| format!("{what}: {e}"))?;
    }
    let r = tokio::time::timeout(Duration::from_secs(10), read_h2_response(resp))
        .await
        .map_err(|_| format!("{what}: no response"))?
        .map_err(|e| format!("{what}: {e}"))?;
    if !finish {
        let _ = send.send_data(Bytes::new(), true);
    }
    Ok(r)
}

/// `seen` に `path`（上流の要求のパス。ルートの接頭辞 `/lim` は落ちている）の要求があれば、その (本文の終わりまで
/// 届いたか, 本文の長さ)
fn b554_seen(seen: &Arc<Mutex<Vec<UpstreamSeen>>>, path: &str) -> Option<(bool, usize)> {
    let needle = format!("{path} ");
    seen.lock()
        .unwrap()
        .iter()
        .find(|s| s.head.contains(&needle))
        .map(|s| (s.complete, s.body.len()))
}

/// B-554: HTTP/2 の本文が HEADERS の後から届く要求は、`content-length` が `max_request_body_size` を超えていれば、
/// 本文を待たずに 413 で断り（上流へつながない）、同じ接続の次の要求はそのまま通る。`content-length` が上限と
/// 同じ要求は本文を待たずに中継して通る。以前は長さを見ずに上流へ中継を始め、上限を超えたところで RST_STREAM で
/// 切っていた（HTTP/1.1・HTTP/3 は 413）。
///
/// 本文の大きさで断る要求はレート制限で数えない（検査の順。B-132）: 上限 2 のルートで、断った要求の後に 2 件が通る。
/// 断った要求は 1 回だけ数える（メトリクス）
#[test]
fn b554_h2_declared_length_over_the_limit_is_answered_before_the_body() {
    for tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let ports = Ports::alloc();
        let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let veil = spawn_config(dir.path(), ports, &b554_config(ports, &cert, &key, up));
        let port = if tls { ports.tls } else { ports.clear };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cl = |n: usize| vec![("content-length".to_string(), n.to_string())];
        let steps = rt.block_on(async {
            let (mut client, mut ping) = h2_connect_with_ping(tls, port).await?;
            let mut out: Vec<H2Outcome> = Vec::new();
            // 1. 上限 + 1 を宣言: HEADERS だけで（本文を送る前に）413
            let path = "/lim/declared-over";
            let req = h2_request(tls, port, "POST", path, &cl(B554_LIMIT + 1));
            let r = b554_h2_send(&mut client, &mut ping, req, &[], false, path).await?;
            out.push((path.to_string(), r.0, r.1));
            // 2. 上限ちょうどを宣言: 本文を待たずに中継して通る
            let path = "/lim/declared-equal";
            let req = h2_request(tls, port, "POST", path, &cl(B554_LIMIT));
            let body = Bytes::from(vec![b'e'; B554_LIMIT]);
            let r = b554_h2_send(&mut client, &mut ping, req, &[body], true, path).await?;
            out.push((path.to_string(), r.0, r.1));
            // 3. 同じ接続の次の要求も通る（断った要求をレート制限で数えていれば 429）
            let path = "/lim/after";
            let req = h2_request(tls, port, "POST", path, &[]);
            let body = Bytes::from_static(b"payload");
            let r = b554_h2_send(&mut client, &mut ping, req, &[body], true, path).await?;
            out.push((path.to_string(), r.0, r.1));
            Ok::<_, String>(out)
        });
        let steps = steps.unwrap_or_else(|e| panic!("tls = {tls}: {e}\nlog:\n{}", veil.log()));
        let got: Vec<(&str, u16, String)> = steps
            .iter()
            .map(|(p, s, b)| (p.as_str(), *s, String::from_utf8_lossy(b).into_owned()))
            .collect();
        let want = vec![
            (
                "/lim/declared-over",
                413,
                "Request Entity Too Large".to_string(),
            ),
            ("/lim/declared-equal", 200, "ok".to_string()),
            ("/lim/after", 200, "ok".to_string()),
        ];
        assert_eq!(got, want, "tls = {tls}; log:\n{}", veil.log());
        // 断った要求は上流に届かない。上限ちょうどの本文は全部届く
        assert_eq!(b554_seen(&seen, "/declared-over"), None, "tls = {tls}");
        assert_eq!(
            b554_seen(&seen, "/declared-equal"),
            Some((true, B554_LIMIT)),
            "tls = {tls}"
        );
        let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        assert_eq!(
            requests_with_status(&metrics, 413),
            1,
            "tls = {tls}\n{metrics}"
        );
    }
}

/// B-554: HTTP/2 の本文が HEADERS の後から届く要求で、`content-length` の無い本文が `max_request_body_size` を
/// 超えたら、応答を始める前なので 413 を返してから RST_STREAM(NO_ERROR) で残りの送信を止める（HTTP/3 と同じ）。
/// 上流には本文の終わりを送らない（途中で切れた本文を完結に見せない。B-277）。同じ接続の次の要求はそのまま通る。
/// 以前は応答を返さずに RST_STREAM(ENHANCE_YOUR_CALM) で切っていた
#[test]
fn b554_h2_undeclared_body_over_the_limit_gets_413() {
    for tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let ports = Ports::alloc();
        let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let veil = spawn_config(dir.path(), ports, &b554_config(ports, &cert, &key, up));
        let port = if tls { ports.tls } else { ports.clear };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let steps = rt.block_on(async {
            let (mut client, mut ping) = h2_connect_with_ping(tls, port).await?;
            let mut out: Vec<H2Outcome> = Vec::new();
            // 1. 長さを宣言せず、上限の 6 割ずつ 2 回（2 回目で上限を超える。本文の終わりは送らない）
            let path = "/lim/undeclared-over";
            let req = h2_request(tls, port, "POST", path, &[]);
            let piece = Bytes::from(vec![b'u'; B554_LIMIT * 6 / 10]);
            let r = b554_h2_send(
                &mut client,
                &mut ping,
                req,
                &[piece.clone(), piece],
                false,
                path,
            )
            .await?;
            out.push((path.to_string(), r.0, r.1));
            // 2. 同じ接続の次の要求は通る
            let path = "/lim/after";
            let req = h2_request(tls, port, "POST", path, &[]);
            let body = Bytes::from_static(b"payload");
            let r = b554_h2_send(&mut client, &mut ping, req, &[body], true, path).await?;
            out.push((path.to_string(), r.0, r.1));
            Ok::<_, String>(out)
        });
        let steps = steps.unwrap_or_else(|e| panic!("tls = {tls}: {e}\nlog:\n{}", veil.log()));
        let got: Vec<(&str, u16, String)> = steps
            .iter()
            .map(|(p, s, b)| (p.as_str(), *s, String::from_utf8_lossy(b).into_owned()))
            .collect();
        let want = vec![
            (
                "/lim/undeclared-over",
                413,
                "Request Entity Too Large".to_string(),
            ),
            ("/lim/after", 200, "ok".to_string()),
        ];
        assert_eq!(got, want, "tls = {tls}; log:\n{}", veil.log());
        // 上流は本文の途中までを受けて接続を切られ、本文の終わりは届かない（上流へつなぐ前に上限を超えれば、何も
        // 届かないこともある。切れた接続の記録を少し待つ）
        wait_until(Duration::from_secs(5), || {
            b554_seen(&seen, "/undeclared-over").is_some()
        });
        assert_ne!(
            b554_seen(&seen, "/undeclared-over").map(|s| s.0),
            Some(true),
            "tls = {tls}: the upstream received the whole body"
        );
        assert_eq!(b554_seen(&seen, "/after"), Some((true, 7)), "tls = {tls}");
    }
}

/// B-555 の試験の chunked の本文の上限（`max_chunked_body_size`）
const B555_LIMIT: usize = 1000;

/// B-555 の試験の設定: chunked の本文の上限が [`B555_LIMIT`] の Proxy のルート 4 つ（`/plain/*` は平文の上流、`/gz/*` は
/// 応答の圧縮、`/buf/*` は `buffering = "full"`、`/tls/*` は TLS の上流）。アクセスログは `access_log` へ JSON で書く
fn b555_config(
    ports: Ports,
    (cert, key): (&Path, &Path),
    up: u16,
    (tls_up, ca): (u16, &Path),
    access_log: &Path,
) -> String {
    let security = format!("[route.security]\nmax_chunked_body_size = {B555_LIMIT}\n");
    format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/plain/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/plain/"
{security}
[[route]]
[route.conditions]
path = "/gz/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/gz/"
[route.compression]
enabled = true
preferred_encodings = ["gzip"]
min_size = 100
{security}
[[route]]
[route.conditions]
path = "/buf/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/buf/"
[route.buffering]
mode = "full"
{security}
[[route]]
[route.conditions]
path = "/tls/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}/tls/"
tls_ca = "{ca}"
{security}
"#,
        listeners = listeners_toml(ports, cert, key),
        access_log = tp(access_log),
        ca = tp(ca),
    )
}

/// chunked の本文の 1 チャンク（`n` バイトの `b`）
fn b555_chunk(n: usize, b: u8) -> Vec<u8> {
    let mut c = format!("{n:x}\r\n").into_bytes();
    c.extend_from_slice(&vec![b; n]);
    c.extend_from_slice(b"\r\n");
    c
}

/// HTTP/1.1 の chunked の POST（`Connection: close`。`gzip` なら `Accept-Encoding: gzip`）。`pieces` を順に書き（`later`
/// なら見出しの後と各断片の前に 50ms 空ける。`later` でなければ見出しと全部を 1 回で書く。書けなくなったらやめる）、
/// 応答を接続の終わりまで読む。戻り値は (読み取りの結果, 読んだバイト列)
fn b555_chunked_post(
    port: u16,
    path: &str,
    pieces: &[Vec<u8>],
    later: bool,
    gzip: bool,
) -> (std::io::Result<usize>, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = connect(port).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let ae = if gzip {
        "Accept-Encoding: gzip\r\n"
    } else {
        ""
    };
    let mut first = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{ae}\
         Transfer-Encoding: chunked\r\n\r\n"
    )
    .into_bytes();
    if !later {
        for p in pieces {
            first.extend_from_slice(p);
        }
    }
    let mut ok = s.write_all(&first).is_ok();
    if later {
        for p in pieces {
            std::thread::sleep(Duration::from_millis(50));
            ok = ok && s.write_all(p).is_ok();
        }
    }
    let _ = ok;
    let mut raw = Vec::new();
    let r = s.read_to_end(&mut raw);
    (r, raw)
}

/// B-555: HTTP/1.1 の chunked の要求本文が `max_chunked_body_size` を超えたら、どの中継の経路（平文の上流・応答の圧縮・
/// `buffering = "full"`・TLS の上流）でも 413（`Connection: close`）を返し、クライアントは応答を最後まで読める（リセット
/// されない）。上流には本文の終端が届かない（本文が見出しと一緒に届いた場合も。以前は上限を見る前に上流へ送って
/// いた）。アクセスログ・メトリクスには 413 で 1 回ずつ載る。上限ちょうどの本文は通る。以前は 502 を返していた
#[test]
fn b555_h1_chunked_body_over_the_limit_gets_413() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let ok = |_: &str| {
        (
            200,
            "Content-Type: text/plain\r\n".to_string(),
            b"ok".to_vec(),
        )
    };
    let (up, seen) = spawn_recording_upstream(ok);
    let (tls_up, tls_seen, ca) = spawn_recording_tls_upstream(dir.path(), ok);
    let config = b555_config(ports, (&cert, &key), up, (tls_up, &ca), &access_log);
    let veil = spawn_config(dir.path(), ports, &config);
    let over = [
        b555_chunk(B555_LIMIT * 6 / 10, b'o'),
        b555_chunk(B555_LIMIT * 6 / 10, b'o'),
        b"0\r\n\r\n".to_vec(),
    ];
    let equal = [
        b555_chunk(B555_LIMIT / 2, b'e'),
        b555_chunk(B555_LIMIT / 2, b'e'),
        b"0\r\n\r\n".to_vec(),
    ];
    let mut over_paths = Vec::new();
    for route in ["plain", "gz", "buf", "tls"] {
        let seen = if route == "tls" { &tls_seen } else { &seen };
        let gzip = route == "gz";
        // 上限を超える本文: 見出しと一緒に届く（`now`）・後から届く（`later`）
        for (tag, later) in [("over-now", false), ("over-later", true)] {
            let path = format!("/{route}/{tag}");
            let (read, raw) = b555_chunked_post(ports.clear, &path, &over, later, gzip);
            assert!(
                read.is_ok(),
                "{path}: the response could not be read to the end: {read:?}\n{}",
                veil.log()
            );
            let r = parse_http1_response(&raw)
                .unwrap_or_else(|e| panic!("{path}: {e}: {raw:?}\n{}", veil.log()));
            assert_eq!(r.status, 413, "{path}: {r:?}\n{}", veil.log());
            assert_eq!(
                r.header("connection").map(|v| v.to_ascii_lowercase()),
                Some("close".to_string()),
                "{path}: {r:?}"
            );
            assert!(r.body.is_empty(), "{path}: {r:?}");
            assert_eq!(
                raw.windows(9).filter(|w| w == b"HTTP/1.1 ").count(),
                1,
                "{path}: more than one response: {raw:?}"
            );
            // 上流は見出し（と途中までの本文）を受けて切られる。本文の終わりは届かない
            wait_until(Duration::from_secs(5), || b554_seen(seen, &path).is_some());
            assert_ne!(
                b554_seen(seen, &path).map(|s| s.0),
                Some(true),
                "{path}: the upstream received the whole body"
            );
            over_paths.push(path);
        }
        // 上限ちょうどの本文は通る
        let path = format!("/{route}/equal");
        let (read, raw) = b555_chunked_post(ports.clear, &path, &equal, true, gzip);
        assert!(read.is_ok(), "{path}: {read:?}");
        let r = parse_http1_response(&raw).unwrap();
        assert_eq!(
            (r.status, r.text()),
            (200, "ok".to_string()),
            "{path}\n{}",
            veil.log()
        );
        assert_eq!(b554_seen(seen, &path), Some((true, B555_LIMIT)), "{path}");
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 413), 8, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
    // アクセスログ: 断った要求ごとに 413 の行が 1 つ
    let lines_for = |path: &str| -> Vec<String> {
        let needle = format!("\"path\":\"{path}\"");
        std::fs::read_to_string(&access_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(str::to_string)
            .collect()
    };
    for path in &over_paths {
        assert!(
            wait_until(Duration::from_secs(5), || lines_for(path).len() == 1),
            "{path}: {:?}\n{}",
            lines_for(path),
            std::fs::read_to_string(&access_log).unwrap_or_default()
        );
        assert!(
            lines_for(path)[0].contains("\"status\":413"),
            "{path}: {:?}",
            lines_for(path)
        );
    }
}

/// B-580 の試験のクライアント: HTTP/1.1 の POST の見出し（`Content-Length: {declared}` と `extra` のヘッダ）と本文の
/// [`B580_SENT`] バイトを書き（書けなくなったらやめる）、応答を読まずに 300ms 待ってから接続の終わりまで読む。
/// 戻り値は (読み取りの結果, 読んだバイト列)
fn b580_post_unread(
    port: u16,
    path: &str,
    declared: usize,
    extra: &str,
) -> (std::io::Result<usize>, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = connect(port).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(15))).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\
         Content-Length: {declared}\r\n\r\n"
    );
    if s.write_all(head.as_bytes()).is_ok() {
        let _ = s.write_all(&vec![b'p'; B580_SENT]);
    }
    std::thread::sleep(Duration::from_millis(300));
    let mut raw = Vec::new();
    let r = s.read_to_end(&mut raw);
    (r, raw)
}

/// B-580 の試験で送る本文の量（veil の読み取りのバッファ 64 KiB と同じ。見出しと合わせて 1 回では読み切れない）
const B580_SENT: usize = 64 * 1024;

/// B-580 の試験の判定: 413 の応答が 1 つだけ最後まで読め、接続は FIN で終わる（リセットされない）
fn b580_assert_413(what: &str, read: std::io::Result<usize>, raw: &[u8], log: &str) {
    assert!(
        read.is_ok(),
        "{what}: the response could not be read to the end: {read:?}; got {} bytes\n{log}",
        raw.len()
    );
    let r = parse_http1_response(raw).unwrap_or_else(|e| panic!("{what}: {e}: {raw:?}\n{log}"));
    assert_eq!(r.status, 413, "{what}: {r:?}\n{log}");
    assert_eq!(
        r.header("connection").map(|v| v.to_ascii_lowercase()),
        Some("close".to_string()),
        "{what}: {r:?}"
    );
    assert_eq!(
        raw.windows(9).filter(|w| w == b"HTTP/1.1 ").count(),
        1,
        "{what}: more than one response: {raw:?}"
    );
}

/// B-580: HTTP/1.1 の要求の `Content-Length` が veil 全体の本文の上限（10 MiB）を超えると、本文を読まずに 413 を返す。
/// クライアントが本文を送り続けていても、送った本文を読み捨ててから閉じるので、応答を読まずに待っていたクライアントも
/// 413 を最後まで読め、接続は FIN で終わる（以前は未読の本文を残して閉じ、RST で応答が消えた）。1 回だけ数える
#[test]
fn b580_h1_global_body_limit_413_is_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let (read, raw) = b580_post_unread(ports.clear, "/huge", 10 * 1024 * 1024 + 1, "");
    b580_assert_413("/huge", read, &raw, &veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 413), 1, "{metrics}");
}

/// B-580: HTTP/1.1 の gRPC の要求（`content-type: application/grpc`）を h2c の上流へ中継するルートで、`Content-Length`
/// が gRPC の本文の上限（1 MiB）を超えると、本文を読まずに 413 を返す。送った本文を読み捨ててから閉じるので、応答を
/// 読まずに待っていたクライアントも 413 を最後まで読める（以前は未読の本文を残して閉じ、RST で応答が消えた）。
/// 上流には何も届かず、1 回だけ数える
#[test]
fn b580_h1_grpc_body_limit_413_is_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, seen) = spawn_recording_h2c_upstream();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/grpc/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
use_h2c = true
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // gRPC の上限（1 MiB）を超え、veil 全体の上限とルートの既定の上限（どちらも 10 MiB）より小さい
    let (read, raw) = b580_post_unread(
        ports.clear,
        "/grpc/big",
        2 * 1024 * 1024,
        "Content-Type: application/grpc\r\n",
    );
    b580_assert_413("/grpc/big", read, &raw, &veil.log());
    let upstream_seen = seen.lock().unwrap().clone();
    assert!(upstream_seen.is_empty(), "{upstream_seen:?}");
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 413), 1, "{metrics}");
}

/// B-557: HTTP/1.1 の `[route.security]` の断り（403・405・413・429・431）と、veil 全体の上限の断り（本文の 413・ヘッダの
/// 431・要求先の 414）は、アクセスログと `veil_proxy_http_requests_total` に 1 回ずつ載る（以前は既製の応答を書いて記録せずに
/// 閉じていた。HTTP/2・HTTP/3 は記録する）。受け付けた要求も 1 回ずつ
#[test]
fn b557_h1_refusals_are_logged_once() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let route = |path: &str, security: &str| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"{path}\"\n[route.action]\ntype = \"Respond\"\n\
             body = \"ok\"\n[route.security]\n{security}\n"
        )
    };
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
flush_interval_ms = 100

{deny}{ro}{small}{rl}{hdr}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        access_log = tp(&access_log),
        deny = route("/deny/*", "denied_ips = [\"127.0.0.1\"]"),
        ro = route("/ro/*", "allowed_methods = [\"GET\"]"),
        small = route("/small/*", "max_request_body_size = 10"),
        rl = route("/rl/*", "rate_limit_requests_per_min = 1"),
        hdr = route("/hdr/*", "max_request_header_size = 1024"),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let port = ports.clear;
    let status = |method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]| {
        http1_request(port, method, path, headers, body)
            .unwrap_or_else(|e| panic!("{method} {path}: {e}\n{}", veil.log()))
            .status
    };
    let big = "b".repeat(10 * 1024);
    let mid = "m".repeat(2 * 1024);
    let long_path = format!("/long-p{}", "p".repeat(9 * 1024));
    // (パス, 期待するステータス)
    let mut expect: Vec<(String, u16)> = Vec::new();
    let mut run = |method: &str, path: &str, headers: &[(&str, &str)], body: &[u8], want: u16| {
        assert_eq!(status(method, path, headers, body), want, "{method} {path}");
        expect.push((path.to_string(), want));
    };
    run("GET", "/ok", &[], b"", 200);
    run("GET", "/deny/x", &[], b"", 403);
    run("POST", "/ro/x", &[], b"x", 405);
    run("POST", "/small/x", &[], &[b'x'; 100], 413);
    run("GET", "/rl/first", &[], b"", 200);
    run("GET", "/rl/second", &[], b"", 429);
    run("GET", "/hdr/x", &[("x-mid", mid.as_str())], b"", 431);
    // veil 全体の上限（経路を決める前）: ヘッダの 8 KB・要求先の 8 KB
    run("GET", "/big-header", &[("x-big", big.as_str())], b"", 431);
    run("GET", &long_path, &[], b"", 414);
    // veil 全体の本文の上限（`Content-Length` だけで断る。本文は送らない）
    {
        use std::io::{Read, Write};
        let mut s = connect(port).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(
            b"POST /huge HTTP/1.1\r\nHost: localhost\r\nContent-Length: 999999999999\r\n\r\n",
        )
        .unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        assert_eq!(parse_http1_response(&raw).unwrap().status, 413, "/huge");
        expect.push(("/huge".to_string(), 413));
    }
    let metrics = http1_get(port, "/__metrics").unwrap().text();
    for (status, n) in [
        (200, 2),
        (403, 1),
        (405, 1),
        (413, 2),
        (429, 1),
        (431, 2),
        (414, 1),
    ] {
        assert_eq!(
            requests_with_status(&metrics, status),
            n,
            "status {status}: {metrics}\n{}",
            veil.log()
        );
    }
    // アクセスログ: 要求ごとに 1 行、ステータスは応答と同じ
    let lines_for = |path: &str| -> Vec<String> {
        // 長い要求先（414）は先頭だけで探す
        let needle = if path.len() > 40 {
            format!("\"path\":\"{}", &path[..40])
        } else {
            format!("\"path\":\"{path}\"")
        };
        std::fs::read_to_string(&access_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(str::to_string)
            .collect()
    };
    for (path, want) in &expect {
        let short = &path[..path.len().min(40)];
        assert!(
            wait_until(Duration::from_secs(5), || lines_for(path).len() == 1),
            "{short}: {:?}",
            lines_for(path)
        );
        assert!(
            lines_for(path)[0].contains(&format!("\"status\":{want}")),
            "{short}: {:?}",
            lines_for(path)
        );
    }
}

/// B-579 の試験のクライアント: TLS（ALPN `http/1.1`）で生のバイト列を 1 回で書き、応答を接続の終わりまで読んで
/// ステータスを返す（平文のリスナーは、要求行の形に見えない先頭〈空行等〉を h2c の誤りとして断るので TLS を使う）
fn b579_raw(port: u16, raw: &[u8]) -> Result<u16, String> {
    use std::io::{Read, Write};
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name)
        .map_err(|e| e.to_string())?;
    let sock = connect(port).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    tls.write_all(raw).map_err(|e| e.to_string())?;
    tls.flush().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    tls.read_to_end(&mut out)
        .map_err(|e| format!("{e}: {out:?}"))?;
    parse_http1_response(&out)
        .map(|r| r.status)
        .map_err(|e| format!("{e}: {out:?}"))
}

/// B-579: HTTP/1.1 の 400（要求行の前の空行が多すぎる・パスの形・`Content-Length` の重複と不正な値・CL と TE の併用・Host が
/// 無い・チャンクの形・見出しの解析の誤り）、ルートの無い 404、WebSocket の上流に健全なサーバが無い 502 は、アクセスログと
/// `veil_proxy_http_requests_total` に 1 回ずつ載る（以前は既製の応答を書いて記録せずに閉じていた。WebSocket の 502 は
/// Proxy-Wasm のログの段だけを呼んでいた）。要求は TLS の HTTP/1.1 で送る
#[test]
fn b579_h1_errors_are_logged_once() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    // WebSocket の上流: ヘルスチェック（/health）に 503 を返して不健全になる
    let (up, _seen) = spawn_recording_upstream(|head| {
        if head.contains("/health") {
            (503, String::new(), b"down".to_vec())
        } else {
            (200, String::new(), b"up".to_vec())
        }
    });
    // 全部を受けるルートは置かない（ルートの無い 404 を返すため）
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
flush_interval_ms = 100

[upstreams."down"]
algorithm = "round_robin"
servers = ["http://127.0.0.1:{up}"]
[upstreams."down".health_check]
path = "/health"
interval_secs = 1
timeout_secs = 1
healthy_statuses = [200]
unhealthy_threshold = 1
healthy_threshold = 1

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"

[[route]]
[route.conditions]
path = "/ws/*"
[route.action]
type = "Proxy"
upstream = "down"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        access_log = tp(&access_log),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let port = ports.tls;
    let metrics = || http1_get(ports.clear, "/__metrics").unwrap().text();
    // WebSocket の上流が不健全になるまで待つ（メトリクスを読むだけで、断る要求は送らない）
    assert!(
        wait_until(Duration::from_secs(20), || metrics().lines().any(|l| {
            l.starts_with("veil_proxy_http_upstream_health{") && l.ends_with(" 0")
        })),
        "the upstream did not become unhealthy; log:\n{}",
        veil.log()
    );
    let host = "Host: localhost\r\n";
    // 要求行の前の空行: 上限（8 KB）を 2 バイト超える。全部を読み終えてから断るので、未読のデータは残らない
    let lead = "\r\n".repeat(8192 / 2 + 1);
    // (アクセスログの path, 要求, 期待するステータス)
    let cases: Vec<(&str, String, u16)> = vec![
        ("", lead, 400),
        (
            "/esc/..%2Fadmin",
            format!("GET /esc/..%2Fadmin HTTP/1.1\r\n{host}User-Agent: b579-agent\r\n\r\n"),
            400,
        ),
        ("foo", format!("GET foo HTTP/1.1\r\n{host}\r\n"), 400),
        (
            "/multi-cl",
            format!(
                "POST /multi-cl HTTP/1.1\r\n{host}Content-Length: 0\r\nContent-Length: 0\r\n\r\n"
            ),
            400,
        ),
        (
            "/bad-cl",
            format!("POST /bad-cl HTTP/1.1\r\n{host}Content-Length: abc\r\n\r\n"),
            400,
        ),
        (
            "/cl-te",
            format!(
                "POST /cl-te HTTP/1.1\r\n{host}Content-Length: 0\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            ),
            400,
        ),
        ("/no-host", "GET /no-host HTTP/1.1\r\n\r\n".to_string(), 400),
        (
            "/r/bad-chunk",
            format!(
                "POST /r/bad-chunk HTTP/1.1\r\n{host}Transfer-Encoding: chunked\r\n\r\n\
                 zz\r\nhello\r\n0\r\n\r\n"
            ),
            400,
        ),
        (
            "/invalid",
            format!("GET /invalid HTTP/1.1\r\n{host}Bad Header Line\r\n\r\n"),
            400,
        ),
        (
            "/nothing",
            format!("GET /nothing HTTP/1.1\r\n{host}\r\n"),
            404,
        ),
        (
            "/ws/x",
            format!(
                "GET /ws/x HTTP/1.1\r\n{host}Connection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
            502,
        ),
    ];
    for (path, raw, want) in &cases {
        let got = b579_raw(port, raw.as_bytes())
            .unwrap_or_else(|e| panic!("{path:?}: {e}\n{}", veil.log()));
        assert_eq!(got, *want, "{path:?}\n{}", veil.log());
    }
    let m = metrics();
    for (status, n) in [(400, 9), (404, 1), (502, 1)] {
        assert_eq!(
            requests_with_status(&m, status),
            n,
            "status {status}: {m}\n{}",
            veil.log()
        );
    }
    // アクセスログ: 要求ごとに 1 行、ステータスは応答と同じ
    let lines_for = |path: &str| -> Vec<String> {
        let needle = format!("\"path\":\"{path}\"");
        std::fs::read_to_string(&access_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(str::to_string)
            .collect()
    };
    for (path, _, want) in &cases {
        assert!(
            wait_until(Duration::from_secs(5), || lines_for(path).len() == 1),
            "{path:?}: {:?}",
            lines_for(path)
        );
        let line = &lines_for(path)[0];
        assert!(
            line.contains(&format!("\"status\":{want}")),
            "{path:?}: {line}"
        );
    }
    // 解析の後の枝は method と User-Agent も載る
    let esc = &lines_for("/esc/..%2Fadmin")[0];
    assert!(
        esc.contains("\"method\":\"GET\"") && esc.contains("\"user_agent\":\"b579-agent\""),
        "{esc}"
    );
    assert!(
        lines_for("/invalid")[0].contains("\"method\":\"GET\""),
        "{:?}",
        lines_for("/invalid")
    );
}

/// B-590 の試験のクライアント: 平文の接続に `raw` を書き、応答を 1 つ（見出しと `Content-Length` の本文）だけ読んで返す。
/// 接続は閉じずに返す（続けて書ける・EOF を読める）
fn b590_send_read_one(s: &mut std::net::TcpStream, raw: &[u8]) -> std::io::Result<HttpResponse> {
    use std::io::{Read, Write};
    s.write_all(raw)?;
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
            let want = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if got.len() >= end + 4 + want {
                break;
            }
        }
        let n = s.read(&mut buf)?;
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    parse_http1_response(&got)
}

/// B-590: Host が必須なのは HTTP/1.1 だけ（RFC 9112 §3.2）。`Host` の無い HTTP/1.0 の要求（ヘルスチェッカー）は 400 にせず、
/// 空のホストで経路を選ぶ（`host` 条件のあるルートには当たらず、無いルートに当たる）。HTTP/1.0 の接続は
/// `Connection: keep-alive` を付けた要求だけ続ける（付けなければ応答の後に閉じる。以前は閉じず、応答の終わりを接続の終わりで
/// 待つクライアントが待ち続けた）。`Host` の無い HTTP/1.1 は今までどおり 400
#[test]
fn b590_h1_http10_without_host_is_routed_with_an_empty_host() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
host = "example.com"
path = "/hc"
[route.action]
type = "Respond"
body = "host-route"

[[route]]
[route.conditions]
path = "/hc"
[route.action]
type = "Respond"
body = "any-host"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let connect = || {
        let s = connect(ports.clear).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s
    };
    // HTTP/1.0・Host 無し: host 条件の無いルートの応答。応答の後は接続の終わり（EOF）まで読める
    let mut s = connect();
    let r = b590_send_read_one(&mut s, b"GET /hc HTTP/1.0\r\n\r\n").unwrap();
    assert_eq!(r.status, 200, "{r:?}\n{}", veil.log());
    assert_eq!(r.text(), "any-host", "{r:?}");
    assert_eq!(
        r.header("connection").map(str::to_ascii_lowercase),
        Some("close".to_string()),
        "{r:?}"
    );
    let mut rest = Vec::new();
    let eof = s.read_to_end(&mut rest);
    assert!(eof.is_ok() && rest.is_empty(), "{eof:?} {rest:?}");
    // HTTP/1.0・Host あり: 今までどおり host 条件のルートに当たる。`Connection: keep-alive` が無ければ閉じる
    let mut s = connect();
    let r = b590_send_read_one(&mut s, b"GET /hc HTTP/1.0\r\nHost: example.com\r\n\r\n").unwrap();
    assert_eq!(
        (r.status, r.text()),
        (200, "host-route".to_string()),
        "{r:?}"
    );
    let mut rest = Vec::new();
    let eof = s.read_to_end(&mut rest);
    assert!(eof.is_ok() && rest.is_empty(), "{eof:?} {rest:?}");
    // HTTP/1.0・`Connection: keep-alive`: 接続を続け、同じ接続の 2 つめの要求にも答える
    let mut s = connect();
    for _ in 0..2 {
        let r = b590_send_read_one(
            &mut s,
            b"GET /hc HTTP/1.0\r\nConnection: keep-alive\r\n\r\n",
        )
        .unwrap();
        assert_eq!((r.status, r.text()), (200, "any-host".to_string()), "{r:?}");
        assert_eq!(
            r.header("connection").map(str::to_ascii_lowercase),
            Some("keep-alive".to_string()),
            "{r:?}"
        );
    }
    // HTTP/1.1・Host 無し: 400（HTTP/1.1 は Host が必須）
    let mut s = connect();
    s.write_all(b"GET /hc HTTP/1.1\r\n\r\n").unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let r = parse_http1_response(&raw).unwrap_or_else(|e| panic!("{e}: {raw:?}"));
    assert_eq!(r.status, 400, "{r:?}\n{}", veil.log());
}

/// B-591 の試験: 平文のリスナーが HTTP/1.1 に返す 301（`enable_secure_redirect = true`）・426（`allow_http = false`）を
/// 1 つ送り、`status` で返ること、アクセスログに 1 行（method・path・User-Agent つき）・`veil_proxy_http_requests_total` に
/// 1 回載ることを確かめる。メトリクスは TLS の HTTP/1.1 で読む（平文は断られる）
fn b591_cleartext_refusal_is_logged_once(redirect: bool, server_extra: &str, status: u16) {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let listeners = listeners_toml(ports, &cert, &key).replace(
        "enable_secure_redirect = false",
        &format!("enable_secure_redirect = {redirect}\n{server_extra}"),
    );
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        access_log = tp(&access_log),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let resp = http1_request(
        ports.clear,
        "GET",
        "/b591-refused",
        &[("User-Agent", "b591-agent")],
        b"",
    )
    .unwrap();
    assert_eq!(resp.status, status, "{resp:?}\n{}", veil.log());
    let lines = || -> Vec<String> {
        std::fs::read_to_string(&access_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("\"path\":\"/b591-refused\""))
            .map(str::to_string)
            .collect()
    };
    assert!(
        wait_until(Duration::from_secs(5), || !lines().is_empty()),
        "no access log line\n{}",
        veil.log()
    );
    // 少し待っても 2 行目が出ない（1 回だけ記録する）
    std::thread::sleep(Duration::from_millis(400));
    let lines = lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    assert!(
        line.contains(&format!("\"status\":{status}"))
            && line.contains("\"method\":\"GET\"")
            && line.contains("\"user_agent\":\"b591-agent\""),
        "{line}"
    );
    let (_, metrics) = tls_alpn_get(ports.tls, &[b"http/1.1"], "/__metrics").unwrap();
    let metrics = metrics.unwrap().text();
    assert_eq!(requests_with_status(&metrics, status), 1, "{metrics}");
}

/// B-591: 平文のリスナーの `enable_secure_redirect = true` が HTTP/1.1 に返す 301 は、アクセスログと
/// `veil_proxy_http_requests_total` に 1 回ずつ載る（HTTP/2 の平文の 301 は以前から載る。以前は書いて閉じるだけで記録しなかった）
#[test]
fn b591_h1_cleartext_secure_redirect_301_is_logged_once() {
    b591_cleartext_refusal_is_logged_once(true, "", 301);
}

/// B-591: 平文のリスナーの `allow_http = false` が HTTP/1.1 に返す 426 も、アクセスログと
/// `veil_proxy_http_requests_total` に 1 回ずつ載る
#[test]
fn b591_h1_cleartext_allow_http_false_426_is_logged_once() {
    b591_cleartext_refusal_is_logged_once(false, "allow_http = false", 426);
}

/// B-592 の試験が使う接続（平文か TLS）
trait B592Stream: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> B592Stream for T {}

/// B-592 の試験のクライアント: `head` と `body` を 1 回で書き（書けなくなったらやめる）、応答を読まずに 300ms 待ってから
/// 接続の終わりまで読む。`tls` は TLS（ALPN `http/1.1`）で、そうでなければ平文。戻り値は (読み取りの結果, 読んだバイト列)
fn b592_send_unread(
    ports: Ports,
    tls: bool,
    head: &[u8],
    body: &[u8],
) -> (std::io::Result<usize>, Vec<u8>) {
    let port = if tls { ports.tls } else { ports.clear };
    let sock = connect(port).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut stream: Box<dyn B592Stream> = if tls {
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn =
            rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
        Box::new(rustls::StreamOwned::new(conn, sock))
    } else {
        Box::new(sock)
    };
    let mut all = head.to_vec();
    all.extend_from_slice(body);
    if stream.write_all(&all).is_ok() {
        let _ = stream.flush();
    }
    std::thread::sleep(Duration::from_millis(300));
    let mut raw = Vec::new();
    let r = stream.read_to_end(&mut raw);
    (r, raw)
}

/// B-592: veil が本文を読まずに断って閉じる要求（400・404）は、本文が送られている途中でも、送られてくる本文を読み捨ててから閉じる。
/// 応答を読まずに待っていたクライアントも、応答を最後まで読め、接続は終わりで閉じる（以前は未読の本文を残して閉じ、RST で応答が消えた）。
/// 要求行の前の空行・見出しの解析の誤り・要求先の形・`Content-Length` の重複と不正な値・CL と TE の併用・チャンクの形・Host が無い・
/// ルートの無い 404。各 1 回だけ数える。
///
/// 要求行の前の空行は、平文で、普通の要求の後ろに続けて送る（平文のリスナーは要求行の形に見えない先頭を h2c の誤りとして断るので、
/// 接続の最初には置けない）。B-599: 以前は TLS で送っていたが、TLS の接続は veil が空行を読み切ってしまい、読み捨てが無くても
/// 通っていた（試験になっていなかった）
#[test]
fn b592_h1_closing_errors_deliver_the_answer_while_the_body_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // `/r/*` だけ（ルートの無い 404 を返すため、全部を受けるルートは置かない）
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let body = vec![b'p'; B580_SENT];
    // 要求行の前の空行は、veil の読み取りのバッファ（64 KiB）より多く送る
    let newlines = "\r\n".repeat(B580_SENT);
    let cases: Vec<(&str, Vec<u8>, &[u8], &[u16])> = vec![
        (
            "leading newlines after a request",
            b"GET /r/x HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            newlines.as_bytes(),
            &[200, 400],
        ),
        (
            "unparsable head",
            b"GET /r/x HTTP/1.1\r\nBad Header Line\r\n\r\n".to_vec(),
            &body,
            &[400],
        ),
        (
            "request target",
            b"POST foo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[400],
        ),
        (
            "duplicate content-length",
            b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\nContent-Length: 65536\r\n\r\n"
                .to_vec(),
            &body,
            &[400],
        ),
        (
            "bad content-length",
            b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: abc\r\n\r\n".to_vec(),
            &body,
            &[400],
        ),
        (
            "content-length and transfer-encoding",
            b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec(),
            &body,
            &[400],
        ),
        (
            "no host",
            b"POST /r/x HTTP/1.1\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[400],
        ),
        (
            "malformed chunk",
            b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(),
            &body,
            &[400],
        ),
        (
            "no route",
            b"POST /nothing HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[404],
        ),
    ];
    // 全部の場合を試して、失敗は最後にまとめて出す（どの場合が RST になったかが分かる）
    let failures = b599_run(ports, &cases);
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 400), 8, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 404), 1, "{metrics}");
}

/// B-593: 本文を読まずに答えるルート（Respond・File 等）で、見出しの後から届いた chunked の本文が壊れていて読み捨てに失敗した要求は、
/// 400 を書いてから閉じる（以前は何も書かずに閉じ、クライアントが受け取っていない 400 をアクセスログとメトリクスに記録した）。
/// 壊れたチャンクは、veil が見出しと一緒に読む最初の読み取り（64 KiB まで）より後ろに置く（見出しの段のチャンクの検査は届かず、
/// 本文を読まないルートの読み捨てだけが見つける。B-599: 以前は見出しを先に送って待つだけで、時間がずれると見出しの段の検査が
/// 同じ 400 を返しても通っていた）。B-599: 400 は、送られてくる本文を読み捨てている間にもう記録されている（以前は読み捨ての
/// 最大 2 秒の後に記録した）。1 回だけ数える
#[test]
fn b593_h1_failed_body_drain_answers_400() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let mut s = connect(ports.clear).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    // 64 KiB のチャンクの後ろに壊れたチャンク
    let mut req =
        b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n10000\r\n"
            .to_vec();
    req.resize(req.len() + 0x10000, b'p');
    req.extend_from_slice(b"\r\nzz\r\n");
    s.write_all(&req).unwrap();
    // 読み捨ての最中に送り続ける（記録を見終えたら止める。回数で止めると、書き手が遅れたときに veil の読み捨ての上限
    // 〈間隔 200ms・全体 2 秒〉と行き違い、閉じた接続へ書いて RST になり得た）
    let mut out = s.try_clone().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let writer = std::thread::spawn(move || {
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            if out.write_all(&[b'p'; 4096]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    let during = http1_get(ports.clear, "/__metrics").unwrap().text();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
    let mut raw = Vec::new();
    let read = s.read_to_end(&mut raw);
    assert!(read.is_ok(), "{read:?}; got {raw:?}\n{}", veil.log());
    let r = parse_http1_response(&raw)
        .unwrap_or_else(|e| panic!("no 400 was written: {e}: {raw:?}\n{}", veil.log()));
    assert_eq!(r.status, 400, "{r:?}");
    assert_eq!(
        r.header("connection").map(str::to_ascii_lowercase),
        Some("close".to_string()),
        "{r:?}"
    );
    assert_eq!(
        requests_with_status(&during, 400),
        1,
        "not recorded while the body was being drained\n{during}"
    );
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 400), 1, "{metrics}");
}

/// 受けたバイト列の最終の（1xx でない）応答の (先頭の位置, ステータス)。`HTTP/1.1 ` を応答の始まりとして数える（前の応答の
/// 本文の直後に続く応答も数える。試験の本文に `HTTP/1.1 ` は無い）
#[cfg(feature = "cache")]
fn b600_final_responses(raw: &[u8]) -> Vec<(usize, u16)> {
    (0..raw.len().saturating_sub(12))
        .filter(|&i| raw[i..].starts_with(b"HTTP/1.1 "))
        .filter_map(|i| {
            let status: u16 = std::str::from_utf8(&raw[i + 9..i + 12])
                .ok()?
                .parse()
                .ok()?;
            (status >= 200).then_some((i, status))
        })
        .collect()
}

/// `raw` の先頭から並ぶ応答のうち、`n` 個目の最終（1xx でない）応答の終わりの位置（まだ揃っていなければ `None`）。本文の
/// 長さは `Content-Length`（304 は本文無し）
fn b600_final_end(raw: &[u8], n: usize) -> Option<usize> {
    let mut pos = 0;
    let mut finals = 0;
    loop {
        let rest = &raw[pos..];
        let head_end = rest.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        let text = std::str::from_utf8(&rest[..head_end]).ok()?;
        let status: u16 = text.get(9..12)?.parse().ok()?;
        if status < 200 {
            pos += head_end;
            continue;
        }
        let len = if status == 304 {
            0
        } else {
            text.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0)
        };
        if rest.len() < head_end + len {
            return None;
        }
        pos += head_end + len;
        finals += 1;
        if finals == n {
            return Some(pos);
        }
    }
}

/// 応答の見出しの (ステータス, `X-Cache`, `Connection`（小文字）)。本文は見ない（304 の応答にも使う）
#[cfg(feature = "cache")]
fn b600_head_fields(raw: &[u8]) -> (u16, Option<String>, Option<String>) {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let text = String::from_utf8_lossy(&raw[..end]);
    let status = text.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0);
    let field = |name: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_ascii_lowercase())
        })
    };
    let x_cache = field("x-cache").map(|v| v.to_ascii_uppercase());
    (status, x_cache, field("connection"))
}

/// 平文か TLS（ALPN `http/1.1`）の接続（読み書きの期限 5 秒）
fn b600_connect(port: u16, tls: bool) -> Box<dyn B592Stream> {
    let sock = connect(port).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    if tls {
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn =
            rustls::ClientConnection::new(Arc::new(tls_client_config(b"http/1.1")), name).unwrap();
        Box::new(rustls::StreamOwned::new(conn, sock))
    } else {
        Box::new(sock)
    }
}

/// `pred(読んだ分)` が成り立つまで読む。成り立たないまま接続が終わった・期限が切れた・読めなかったら、その理由
fn b600_read_until(
    stream: &mut dyn B592Stream,
    raw: &mut Vec<u8>,
    pred: impl Fn(&[u8]) -> bool,
) -> Result<(), String> {
    let mut tmp = [0u8; 16384];
    while !pred(raw) {
        match stream.read(&mut tmp) {
            Ok(0) => return Err("the connection ended".to_string()),
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// 接続の終わり（EOF）まで読む。期限切れ（閉じられていない）・RST はその理由
fn b600_read_to_eof(stream: &mut dyn B592Stream, raw: &mut Vec<u8>) -> Result<(), String> {
    let mut tmp = [0u8; 16384];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(()),
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// B-600・B-632 の試験で、応答を読んでから（B-632 は前の書き込みから）次を書き終えるまでがこれ以上なら、veil の読み捨ての
/// 無通信の上限（200ms）の後に届いたかもしれないので、閉じ方を判定しない（読み捨てを試していない）
const B600_LATE_GAP: Duration = Duration::from_millis(150);

/// B-600 の試験の場合
#[cfg(feature = "cache")]
struct B600Case {
    what: &'static str,
    tls: bool,
    /// 最初に 1 回で書く（見出しと、あれば本文の一部）
    first: Vec<u8>,
    /// veil の応答を最後まで読んでから書く本文の残り（本文に別の要求を隠す）
    late: Vec<u8>,
    status: u16,
    x_cache: &'static str,
}

/// B-600: HTTP/1.1 でキャッシュの当たりを返す要求の本文がまだ届いていなければ、`Connection: close` で返して、後から届いた
/// 本文を次の要求として解析しない（以前は keep-alive で返し、本文に書かれた要求にも応答した。1 つの要求に 2 つの応答）。
/// 送られてくる本文は、記録の後に読み捨ててから閉じる（`defer_body_drain`）。
///
/// クライアントは出来事で進める（時間で待たない）: 見出し（と本文の一部）を書き、veil の当たりの応答を最後まで読んでから、
/// 本文の残りとして別の要求を書き、接続の終わりまで読む（以前は 300ms 待ってから本文を書いていて、veil が閉じた後に書くことに
/// なり、読み捨てが通らなかった。ワーカーが 300ms 動かないと見出しと本文を一緒に読んで、正しい keep-alive の応答を誤りと
/// 報告した）。新しい当たり（平文・TLS）・`If-None-Match` と `If-Modified-Since` の 304・期限切れ（stale-while-revalidate）・
/// `Expect: 100-continue`・chunked・本文の一部が見出しと一緒に届いた要求。HEAD の当たりは起きない（本文の無い応答は
/// 保存しない〈`CacheSaveContext::save_to_cache`〉。HEAD は GET と別のキー）ので場合に無い。
///
/// 「本文が送られている最中の当たり」: 見出しと 256 KiB の本文を 1 回で書く（veil が最初に読む 64 KiB より後ろが、当たりを
/// 返す間ソケットに残る）。読み捨ての印（`defer_body_drain`）を外すと、未読のまま閉じて RST になり、ここが失敗する。
///
/// 対照: 本文を見出しと一緒に読み切った当たりは keep-alive のまま返し、同じ書き込みで続けた次の要求にちょうど 1 回答える
#[cfg(feature = "cache")]
#[test]
fn b600_h1_cache_hit_does_not_answer_the_unread_body_as_a_request() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    const LAST_MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
    let (up, seen) = spawn_recording_upstream(|head| {
        // 期限切れの当たりの場合は 1 秒で期限が切れる（上流が受けるパスはルートの接頭辞を外したもの）
        let max_age = if head.contains("/stale HTTP/1.1") {
            1
        } else {
            300
        };
        (
            200,
            format!(
                "Cache-Control: max-age={max_age}\r\nETag: \"b600\"\r\nLast-Modified: {LAST_MODIFIED}\r\n"
            ),
            b"cached".to_vec(),
        )
    });
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/c/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.cache]
enabled = true
stale_while_revalidate = true

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "smuggled-answer"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // 当たりになるまで取る（1 回目の外れが保存する）
    assert!(
        wait_until(Duration::from_secs(10), || {
            http1_get(ports.clear, "/c/a").is_ok_and(|r| r.header("x-cache") == Some("HIT"))
                && http1_get(ports.clear, "/c/stale")
                    .is_ok_and(|r| r.header("x-cache") == Some("HIT"))
        }),
        "{}",
        veil.log()
    );
    // /c/stale の期限（1 秒）を切らす。以後この試験は /c/stale を期限切れの当たりの場合でだけ取る
    std::thread::sleep(Duration::from_millis(2100));
    let upstream_a_before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.head.contains("/a HTTP/1.1"))
        .count();
    let hidden: &[u8] = b"GET /r/hidden HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let req = |method: &str, path: &str, extra: &str, len: usize| {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Content-Length: {len}\r\n\r\n"
        )
        .into_bytes()
    };
    let mut chunked_body = format!("{:x}\r\n", hidden.len()).into_bytes();
    chunked_body.extend_from_slice(hidden);
    chunked_body.extend_from_slice(b"\r\n0\r\n\r\n");
    let case = |what: &'static str,
                tls: bool,
                first: Vec<u8>,
                late: &[u8],
                status: u16,
                x_cache: &'static str| B600Case {
        what,
        tls,
        first,
        late: late.to_vec(),
        status,
        x_cache,
    };
    let partial = {
        let mut v = req("GET", "/c/a", "", 10 + hidden.len());
        v.extend_from_slice(b"0123456789");
        v
    };
    let in_flight = {
        let mut v = req("GET", "/c/a", "", 256 * 1024 + hidden.len());
        v.resize(v.len() + 256 * 1024, b'p');
        v
    };
    let cases = vec![
        // 期限切れの当たりは最初に取る（ほかの場合の間に期限が切れていればよい）
        case(
            "stale hit",
            false,
            req("GET", "/c/stale", "", hidden.len()),
            hidden,
            200,
            "STALE",
        ),
        case(
            "fresh hit",
            false,
            req("GET", "/c/a", "", hidden.len()),
            hidden,
            200,
            "HIT",
        ),
        case(
            "fresh hit (TLS)",
            true,
            req("GET", "/c/a", "", hidden.len()),
            hidden,
            200,
            "HIT",
        ),
        case(
            "If-None-Match 304",
            false,
            req("GET", "/c/a", "If-None-Match: \"b600\"\r\n", hidden.len()),
            hidden,
            304,
            "HIT",
        ),
        case(
            "If-Modified-Since 304",
            false,
            req(
                "GET",
                "/c/a",
                &format!("If-Modified-Since: {LAST_MODIFIED}\r\n"),
                hidden.len(),
            ),
            hidden,
            304,
            "HIT",
        ),
        case(
            "expect 100-continue",
            false,
            req("GET", "/c/a", "Expect: 100-continue\r\n", hidden.len()),
            hidden,
            200,
            "HIT",
        ),
        case(
            "chunked",
            false,
            b"GET /c/a HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            &chunked_body[..],
            200,
            "HIT",
        ),
        case(
            "body partly in the first read",
            false,
            partial,
            hidden,
            200,
            "HIT",
        ),
        case(
            "body in flight at close",
            false,
            in_flight.clone(),
            hidden,
            200,
            "HIT",
        ),
        case(
            "body in flight at close (TLS)",
            true,
            in_flight,
            hidden,
            200,
            "HIT",
        ),
    ];
    // 全部の場合を試して、失敗は最後にまとめて出す
    let mut failures: Vec<String> = Vec::new();
    for c in &cases {
        let port = if c.tls { ports.tls } else { ports.clear };
        let mut s = b600_connect(port, c.tls);
        let mut raw = Vec::new();
        if let Err(e) = s.write_all(&c.first).and_then(|()| s.flush()) {
            failures.push(format!("{}: writing the head failed: {e}", c.what));
            continue;
        }
        // 当たりの応答を最後まで読んでから本文の残りを書く
        if let Err(e) = b600_read_until(&mut *s, &mut raw, |r| b600_final_end(r, 1).is_some()) {
            failures.push(format!(
                "{}: no complete answer: {e}: {}",
                c.what,
                String::from_utf8_lossy(&raw)
            ));
            continue;
        }
        // veil は読み捨てている（書けなくても読む）
        let answered = std::time::Instant::now();
        if s.write_all(&c.late).is_ok() {
            let _ = s.flush();
        }
        let gap = answered.elapsed();
        let closed = b600_read_to_eof(&mut *s, &mut raw);
        let text = String::from_utf8_lossy(&raw);
        let finals = b600_final_responses(&raw);
        if finals.len() != 1 || text.contains("smuggled-answer") {
            failures.push(format!(
                "{}: {} final responses: {text}",
                c.what,
                finals.len()
            ));
            continue;
        }
        // 応答を読んでから残りを書き終えるまでが読み捨ての無通信の上限（200ms）に近いと、veil は読み捨てを終えて閉じた後に
        // 残りを受けたかもしれない（読み捨てを試していない。そのとき Linux は EOF を返して通り、BSD・macOS は ECONNRESET を
        // 返す）。その場合は閉じ方を判定しない（B-626 の見直し）
        if gap >= B600_LATE_GAP {
            eprintln!(
                "{}: the rest was written {gap:?} after the answer; the drain was not exercised ({closed:?})",
                c.what
            );
        } else if let Err(e) = closed {
            failures.push(format!(
                "{}: the connection was not closed cleanly: {e}: {text}",
                c.what
            ));
        }
        let (status, x_cache, connection) = b600_head_fields(&raw[finals[0].0..]);
        if status != c.status
            || x_cache.as_deref() != Some(c.x_cache)
            || connection.as_deref() != Some("close")
        {
            failures.push(format!(
                "{}: expected a {} {} with Connection: close: {text}",
                c.what, c.status, c.x_cache
            ));
        }
    }
    // 対照: 本文を見出しと一緒に読み切った当たりは keep-alive。同じ書き込みの次の要求にちょうど 1 回答える（2 つの応答を
    // 読んだら送信側を閉じ、veil が閉じるまでに 3 つ目が来ないこと）
    {
        let mut sock = connect(ports.clear).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut first = req("GET", "/c/a", "", 5);
        first.extend_from_slice(b"hello");
        first.extend_from_slice(b"GET /c/a HTTP/1.1\r\nHost: localhost\r\n\r\n");
        sock.write_all(&first).unwrap();
        let mut raw = Vec::new();
        let got = b600_read_until(&mut sock, &mut raw, |r| b600_final_end(r, 2).is_some());
        let two = raw.len();
        let _ = sock.shutdown(std::net::Shutdown::Write);
        let closed = b600_read_to_eof(&mut sock, &mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let finals = b600_final_responses(&raw);
        let first_answer = b600_head_fields(&raw);
        if got.is_err()
            || closed.is_err()
            || raw.len() != two
            || finals.len() != 2
            || text.contains("smuggled-answer")
            || first_answer.0 != 200
            || first_answer.1.as_deref() != Some("HIT")
            || first_answer.2.as_deref() == Some("close")
        {
            failures.push(format!(
                "control: expected exactly two keep-alive hits ({got:?}, {closed:?}): {text}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    // 当たりは上流へ行かない（本文に隠した要求も届かない。期限切れの当たりは裏で /c/stale だけを取り直す）
    let upstream = seen.lock().unwrap();
    assert_eq!(
        upstream
            .iter()
            .filter(|r| r.head.contains("/a HTTP/1.1"))
            .count(),
        upstream_a_before
    );
    assert!(!upstream.iter().any(|r| r.head.contains("/hidden")));
}

/// B-601: 断った要求の送られてくる本文を読み捨てている間（閉じる前の読み捨て）も、同じワーカーのほかの接続の要求に答える。
/// 以前の読み捨てはユーザー空間の TLS の `read`（受信の列にデータがある間は待たずに返す）で復号し、veil の復号より速く
/// 送り続ける相手 1 つで、ワーカーを読み捨ての上限（2 秒）まで止めた。今の読み捨ては、生のソケットを実行器越しに読む
/// （B-626 の見直し 4）。`threads = 1` で、接続 A は veil 全体の本文の上限を超える `Content-Length` で 413 を受け、小さな
/// TLS のレコード（平文 27 バイト）で用意しておいた本文の暗号文を、veil が A を閉じるまで書き続ける（送り手は書くだけ）。
///
/// 時間の絶対値ではなく順序で見る（以前は B の応答が 700ms 以内かを見ていて、速い機械では修正が無くても通り、詰まった機械では
/// 修正があっても落ち得た）: 送り手はまず 64 KiB ずつ書き、veil が A を読んでいると分かったら（待たされた書き込みが 3 つ
/// 終わった〈veil が送り手より遅く読む。復号する読み捨て〉か、ループバックのソケットの buffer に収まらない量
/// 〈[`B601_BEYOND_BUFFERS`]〉を書いた〈veil が送り手と同じ速さで読む。生のソケットの読み捨て〉）、残りを 1 回の
/// `write_all` で書き、その後も同じ暗号文を書き続ける（受信の列を空けない）。送り手が止まるのは veil が A を閉じたとき
/// （送り続けるので、読み捨ては EOF・無通信では終わらず、上限の 2 秒で終わる）。そこで B（TLS・keep-alive）が要求を 1 つずつ
/// 50 回送り、そのうち [`B601_DURING`] の応答が、送り手が止まる前に届くこと（読み捨ての最中に答えた。読み捨てが譲らなければ、
/// veil が A を閉じるまで B は進めない）。
///
/// 修正の無い読み捨ても、受信の列がたまたま空いた周回では待ち、そこで B が 1 歩進む。以前の版はそれで修正が無くても通った:
/// 最後まで 64 KiB ずつ書いた版は、ほかの試験と並べて回すと通った（書き込みの合間に列が空く）。残りを 1 回で書く版でも、B の
/// 要求が 1 つだと、epoll で 3 回に 1 回通った。B の 1 回の要求には実行器の数周が要り、往復を何度も送り手が止まる前に
/// 終えるには、読み捨てが周回ごとに譲っていなければならない。
///
/// 時間に残る依存（B-626 の見直し）: 「送り手が止まる前」は読み捨ての上限（全体 2 秒。固定で設定できない）までなので、
/// B はその間に [`B601_DURING`] 回の往復を終えなければならない。譲らない読み捨てでは B は 1 つも答えられなかった（16 回とも
/// 0）ので、それだけ答えれば足りるとし、残りは止まった後でもよい（50 回すべてに答えることは見る）。修正の木の B は 50 回を
/// 27〜30ms で終えたので、10 回が 2 秒に収まらない機械はまず無いが、その場合は修正があっても落ちる。
///
/// B-626 の見直し 4 で書き換えた: 生のソケットの読み捨ては用意した暗号文（約 45MB）を送り手と同じ速さで読むので、以前の版
/// （暗号文を 1 回書き終えたら止まり、始めは待たされた書き込みだけで見る）は、B を送る前に送り手が書き終えて落ちた（io_uring・
/// epoll で 20 回とも）。用意した暗号文を先に書くのは、読み捨てを rustls の復号に戻した木（見直し 4 を外す確認）でも、veil が正しい
/// レコードを復号し続けるように（debug ビルドの veil は約 45MB を約 1 秒で復号した。繰り返した分に届くと復号に失敗して
/// 読み捨てが終わる〈debug ビルドでは見直し 4 の rustls の panic〉。それまでの約 1 秒、B は 1 つも答えられなかった）
#[test]
fn b601_h1_lingering_drain_lets_the_worker_serve_other_connections() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);

    // A: ハンドシェイクを済ませ、見出しと本文の暗号文を送る前に作っておく
    let mut cfg = tls_client_config(b"http/1.1");
    cfg.max_fragment_size = Some(32);
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
    let sock = connect(ports.tls).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut a = rustls::StreamOwned::new(conn, sock);
    while a.conn.is_handshaking() {
        a.conn.complete_io(&mut a.sock).unwrap();
    }
    a.conn.set_buffer_limit(None);
    let mut head_tls = Vec::new();
    a.conn
        .writer()
        .write_all(b"POST /r/a HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1073741824\r\n\r\n")
        .unwrap();
    while a.conn.wants_write() {
        a.conn.write_tls(&mut head_tls).unwrap();
    }
    let chunk = vec![b'p'; 1 << 20];
    let mut body_tls = Vec::new();
    for _ in 0..24 {
        a.conn.writer().write_all(&chunk).unwrap();
        while a.conn.wants_write() {
            a.conn.write_tls(&mut body_tls).unwrap();
        }
    }
    assert!(body_tls.len() > B601_BEYOND_BUFFERS + 64 * 1024);
    // 見出しを送り、413 を読む（veil は読み捨てを始めた）
    a.sock.write_all(&head_tls).unwrap();
    let mut got = Vec::new();
    let mut tmp = [0u8; 4096];
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = a.read(&mut tmp).unwrap();
        assert!(n > 0, "{got:?}\n{}", veil.log());
        got.extend_from_slice(&tmp[..n]);
    }
    assert!(got.starts_with(b"HTTP/1.1 413"), "{got:?}");
    let draining = Instant::now();
    // 送り手: 用意した暗号文を、まず 64 KiB ずつ書き、待たされた書き込みが 3 つ終わるか、`B601_BEYOND_BUFFERS` を
    // 書き終えたら（veil が A を読んでいる）、残りを 1 回の `write_all` で書き、その後も同じ暗号文を書けなくなる（veil が
    // A を閉じた）まで書き続ける。1 回で書く間は、送り手の書き込みが受信の列を空けずに埋め続けるので、修正の無い読み捨ては
    // 一度も待たずに回り続ける（64 KiB ずつ書き続けると、書き込みの合間に列が空になって読み捨てが待ち、その間に B が
    // 進み得た。ほかの試験と並べると修正が無くても通った）。返す値は、veil が A を閉じて止まったか（`false` は書き続けて
    // 諦めたか、書き込みが期限〈10 秒〉まで待たされた）と、止まり方。閉じたと見るのは書き込みの失敗のうち EPIPE・ECONNRESET
    // 等だけ（[`b601_closed_by_peer`]。B-626 の見直し 5: 以前は失敗なら何でも閉じたと見て、veil が A を読まなくなったまま
    // 閉じなくても、書き込みの期限切れで通っていた）
    let mut out = a.sock.try_clone().unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let bulk = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (sent2, bulk2, finished2) = (sent.clone(), bulk.clone(), finished.clone());
    let sender = std::thread::spawn(move || {
        let mut waited = 0;
        let mut at = 0;
        while waited < 3 && at < B601_BEYOND_BUFFERS {
            let piece = &body_tls[at..at + 64 * 1024];
            let t = Instant::now();
            if let Err(e) = out.write_all(piece) {
                finished2.store(true, Ordering::Relaxed);
                return (
                    b601_closed_by_peer(&e),
                    format!("{:?} while writing in pieces", e.kind()),
                );
            }
            if t.elapsed() >= Duration::from_millis(2) {
                waited += 1;
            }
            at += piece.len();
        }
        sent2.store(at, Ordering::Relaxed);
        bulk2.store(true, Ordering::Relaxed);
        let give_up = Instant::now() + Duration::from_secs(15);
        let mut rest = &body_tls[at..];
        let stopped = loop {
            if let Err(e) = out.write_all(rest) {
                break (b601_closed_by_peer(&e), format!("{:?}", e.kind()));
            }
            if Instant::now() >= give_up {
                break (false, "still writing after 15 s".to_string());
            }
            rest = &body_tls[..];
        };
        finished2.store(true, Ordering::Relaxed);
        stopped
    });
    // veil が A を読み捨てている（送り手が残りを 1 回で書き始めた）のを見てから B を送る
    let running = wait_until(Duration::from_secs(10), || {
        bulk.load(Ordering::Relaxed) || finished.load(Ordering::Relaxed)
    });
    let sent_before_b = sent.load(Ordering::Relaxed);
    assert!(
        running && !finished.load(Ordering::Relaxed),
        "the drain was not running before B (sent {sent_before_b} bytes)\n{}",
        veil.log()
    );
    // B: 同じワーカー（threads = 1）へ別の接続（TLS・keep-alive）で、要求を 1 つずつ B601_ROUNDS 回送る。そのうち
    // B601_DURING 回の応答は、送り手が止まる前（読み捨ての最中）に届くこと。1 回で済ませないのは、修正の無い読み捨ても、
    // 受信の列がたまたま空いた周回では待つ（そこで B が 1 歩進む）ため。B の 1 回の要求には実行器の数周が要り、B601_DURING 回の
    // 往復を、送り手が止まる前に終えるには、読み捨てが周回ごとに譲っていなければならない
    const B601_ROUNDS: usize = 50;
    let t0 = Instant::now();
    let mut answered = 0;
    // 送り手が止まる前に届いた応答の数
    let mut answered_during = 0;
    let mut b_failure = None;
    {
        let conn = rustls::ClientConnection::new(
            Arc::new(tls_client_config(b"http/1.1")),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let sock = connect(ports.tls).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut b = rustls::StreamOwned::new(conn, sock);
        while answered < B601_ROUNDS {
            if let Err(e) = b.write_all(b"GET /r/b HTTP/1.1\r\nHost: localhost\r\n\r\n") {
                b_failure = Some(format!("write: {e}"));
                break;
            }
            match b601_read_answer(&mut b) {
                Ok(head) if head.starts_with("HTTP/1.1 200") => {}
                Ok(head) => {
                    b_failure = Some(format!("answer: {head}"));
                    break;
                }
                Err(e) => {
                    b_failure = Some(format!("read: {e}"));
                    break;
                }
            }
            answered += 1;
            if !finished.load(Ordering::Relaxed) {
                answered_during = answered;
            }
        }
    }
    let busy = t0.elapsed();
    // A は読み捨ての前に送信側を閉じられ（B-626 の見直し 3。EOF は読み捨ての始めに届く）、読み捨ての上限（全体 2 秒）の
    // 後に閉じられる。ここで見るのは A が受けた最初の終わり（EOF か RST。読み取りの期限切れは閉じられていない）
    let closed = loop {
        match a.sock.read(&mut tmp) {
            Ok(0) => break true,
            Ok(_) => {}
            Err(e) => {
                break !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            }
        }
    };
    let closed_after = draining.elapsed();
    // 送り手が veil の閉じた A に書けなくなって止まったか、書き続けて諦めた（書き込みが期限まで待たされた）か
    let (stopped, how) = sender.join().unwrap();
    let stopped_after = draining.elapsed();
    eprintln!(
        "B answered {answered} requests ({answered_during} while A was drained) in {busy:?} ({sent_before_b} bytes sent in pieces, the sender {} after {stopped_after:?}: {how}), A saw the end after {closed_after:?}",
        if stopped { "stopped on a closed connection" } else { "gave up" }
    );
    assert!(
        b_failure.is_none(),
        "B failed after {answered} answers: {b_failure:?}\n{}",
        veil.log()
    );
    assert_eq!(answered, B601_ROUNDS, "{}", veil.log());
    assert!(
        answered_during >= B601_DURING,
        "only {answered_during} of B's {B601_ROUNDS} requests were answered before the drain of A ended (B took {busy:?})\n{}",
        veil.log()
    );
    // 緩い上限: 読み捨ての上限は 2 秒
    assert!(
        closed && closed_after < Duration::from_secs(10),
        "A did not see the end of the connection within the drain bound: {closed_after:?}"
    );
    assert!(
        stopped,
        "veil did not close A within 15 s of the drain ({how})\n{}",
        veil.log()
    );
}

/// B-601 の試験の送り手の書き込みの失敗が、veil が A を閉じたことによるか（EPIPE・ECONNRESET・ECONNABORTED）。
/// 書き込みの期限切れ（`WouldBlock`・`TimedOut`。veil が読まなくなったまま閉じない）は閉じたと見ない
fn b601_closed_by_peer(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
    )
}

/// B-601 の試験で、送り手が止まる前（A の読み捨ての最中）に B が受けなければならない応答の数（修正の無い読み捨てでは 0）。
/// 10 にしていたが、遅い環境（NetBSD のゲストで、ほかの試験と並べて回したとき）では読み捨ての上限の 2 秒の間に 10 往復が
/// 終わらないことがあった。3 往復でも B は実行器を十数周ぶん進む必要があり、譲らない読み捨てとは区別が付く
const B601_DURING: usize = 3;

/// B-601 の試験で、veil が A を読んでいると見なす送り手の書いた量。ループバックの送信と受信のソケットの buffer の和
/// （Linux の既定の上限で 4 MiB + 6 MiB。BSD・macOS はもっと小さい）より大きいので、ここまで書けたなら veil は読んでいる
const B601_BEYOND_BUFFERS: usize = 24 << 20;

/// B-601 の試験の B の応答を 1 つ読む（見出しの終わりまでと、`Content-Length` の分の本文）。見出しを返す
fn b601_read_answer(s: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut got = Vec::new();
    let mut tmp = [0u8; 512];
    let head_end = loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&got[..head_end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while got.len() < head_end + len {
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&tmp[..n]);
    }
    Ok(head)
}

/// 受けたバイト列の応答のステータスを順に並べる（`HTTP/1.x NNN ` を応答の始まりとして数える。前の応答の本文の直後に
/// 続く応答も数える。試験の本文に `HTTP/1.x NNN ` の形は無い）
fn b599_statuses(raw: &[u8]) -> Vec<u16> {
    (0..raw.len().saturating_sub(12))
        .filter(|&i| raw[i..].starts_with(b"HTTP/1.") && raw[i + 8] == b' ' && raw[i + 12] == b' ')
        .filter_map(|i| std::str::from_utf8(&raw[i + 9..i + 12]).ok()?.parse().ok())
        .collect()
}

/// B-599 の試験の、断られる要求の後ろに続ける次の要求（パイプライン。`total` バイトを超えるまで並べる）
fn b599_pipelined(total: usize) -> Vec<u8> {
    let one: &[u8] = b"GET /r/next HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let mut v = Vec::with_capacity(total + one.len());
    while v.len() <= total {
        v.extend_from_slice(one);
    }
    v
}

/// B-599 の試験の場合（名前・見出し・続けて送るバイト列・受ける応答のステータスの並び）を、平文で 1 つずつ
/// `b592_send_unread` で送る。応答を最後まで読めない（RST）・ステータスの並びが違う場合を返す
fn b599_run(ports: Ports, cases: &[(&str, Vec<u8>, &[u8], &[u16])]) -> Vec<String> {
    b599_run_over(ports, false, cases)
}

/// [`b599_run`] を平文（`tls = false`）か TLS（ALPN `http/1.1`）の接続で
fn b599_run_over(ports: Ports, tls: bool, cases: &[(&str, Vec<u8>, &[u8], &[u16])]) -> Vec<String> {
    let mut failures = Vec::new();
    for (what, head, rest, want) in cases {
        let (read, raw) = b592_send_unread(ports, tls, head, rest);
        if let Err(e) = &read {
            failures.push(format!(
                "{what}: the answer could not be read to the end: {e}; got {} bytes",
                raw.len()
            ));
            continue;
        }
        let got = b599_statuses(&raw);
        if got != *want {
            failures.push(format!(
                "{what}: expected {want:?}, got {got:?}: {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(512)])
            ));
        }
    }
    failures
}

/// B-599: 応答を書いて閉じる経路のうち、以前は読み捨てずに閉じていたもの（メトリクスの応答・上流へつながらない 502〈平文と
/// TLS の上流。本文の無い要求の後ろに次の要求が届いている場合も。B-626 の見直し〉・
/// パイプラインの次の要求が届いている断り〈ルートの無い 404・`[route.security]` の 405〉）は、送られてくる本文・次の要求を
/// 読み捨ててから閉じる（未読のまま閉じると RST で応答が消えた）。本文を読まないルートへ veil 全体の上限を超える chunked の
/// 本文を送った要求は 413（以前は 400）。応答を読まずに待っていたクライアントが、応答を 1 つだけ最後まで読める。各 1 回だけ数える
#[test]
fn b599_h1_closing_answers_are_delivered_while_the_rest_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // 接続を受けない上流（502）。bind だけして listen しないソケットでポートを持っておく（番号を空けておくだけだと、
    // 同じ機械の別の試験のプロセスの veil がそのポートで待ち受け得た）。試験の終わり（この関数のスコープの終わり）まで
    // 持ち続ける。明示の `drop` は書かない（`RefusingPort` が `Drop` を持つのは unix だけで、Windows の clippy の
    // `drop_non_drop` に当たる。B-626 の見直し 3）
    let dead = RefusingPort::reserve();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"

[[route]]
[route.conditions]
path = "/m/*"
[route.action]
type = "Respond"
body = "ok"
[route.security]
allowed_methods = ["GET"]

[[route]]
[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{dead}"

[[route]]
[route.conditions]
path = "/pt/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{dead}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        dead = dead.port,
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let body = vec![b'p'; B580_SENT];
    let next = b599_pipelined(B580_SENT);
    // 1 つ目のチャンクの大きさが veil 全体の本文の上限（10 MiB）を超える
    let mut over_limit = format!("{:x}\r\n", 10 * 1024 * 1024 + 1).into_bytes();
    over_limit.extend_from_slice(&body);
    let cases: Vec<(&str, Vec<u8>, &[u8], &[u16])> = vec![
        (
            "metrics with a body",
            b"GET /__metrics HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[200],
        ),
        (
            "unreachable upstream",
            b"POST /p/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[502],
        ),
        (
            "unreachable TLS upstream",
            b"POST /pt/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[502],
        ),
        // B-626 の見直し: 本文の無い要求の 502 の後ろに次の要求が届いている（以前は自分の本文が無いので読み捨てずに閉じた）
        (
            "unreachable upstream with pipelined requests",
            b"GET /p/x HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            &next,
            &[502],
        ),
        (
            "no route with pipelined requests",
            b"GET /nothing HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            &next,
            &[404],
        ),
        (
            "refused method with pipelined requests",
            b"POST /m/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n".to_vec(),
            &next,
            &[405],
        ),
        (
            "chunked body over the limit",
            b"POST /r/x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            &over_limit,
            &[413],
        ),
    ];
    let failures = b599_run(ports, &cases);
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    for (status, times) in [(502, 3), (404, 1), (405, 1), (413, 1)] {
        assert_eq!(
            requests_with_status(&metrics, status),
            times,
            "{status}\n{metrics}"
        );
    }
    assert_eq!(requests_with_status(&metrics, 400), 0, "{metrics}");
}

/// B-599: 平文のリスナーの `enable_secure_redirect = true` が返す 301 は、本文・4 KiB を超えた見出しの残り・次の要求が
/// 送られてくる間も、送信側を閉じてから読み捨てて閉じる（以前は 4 KiB まで読んで 301 を書いて閉じ、RST で 301 が消えた）
#[test]
fn b599_h1_cleartext_301_is_delivered_while_the_rest_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let listeners = listeners_toml(ports, &cert, &key).replace(
        "enable_secure_redirect = false",
        "enable_secure_redirect = true",
    );
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
body = "ok"
"#
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let body = vec![b'p'; B580_SENT];
    let long_head = format!(
        "GET /x HTTP/1.1\r\nHost: localhost\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(6000)
    )
    .into_bytes();
    let next = b599_pipelined(8 * 1024);
    let cases: Vec<(&str, Vec<u8>, &[u8], &[u16])> = vec![
        (
            "body",
            b"POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[301],
        ),
        ("head over 4 KiB", long_head, b"", &[301]),
        (
            "pipelined requests",
            b"GET /x HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            &next,
            &[301],
        ),
    ];
    let failures = b599_run(ports, &cases);
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}

/// B-599 の試験の Proxy-Wasm のモジュール: 要求ヘッダの段で 403 のローカル応答を返す（本文は読まない）
#[cfg(feature = "wasm")]
const B599_DENY: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "denied")
  (global $bump (mut i32) (i32.const 4096))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 16) (i32.const 6)
      (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1))
)
"#;

/// B-599: Proxy-Wasm の要求ヘッダの段のローカル応答で閉じる要求は、送られてくる本文を読み捨ててから閉じる。応答の後の本文の
/// 読み捨てに失敗した要求（見出しと一緒に読む分より後ろの壊れたチャンク・上限を超えるチャンク）と、`Connection: close`・
/// `keep-alive` の無い HTTP/1.0 の要求（以前はどれも読み捨てずに閉じ、RST で応答が消えた）
#[cfg(feature = "wasm")]
#[test]
fn b599_h1_wasm_local_response_is_delivered_while_the_body_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let wat = dir.path().join("deny.wat");
    std::fs::write(&wat, B599_DENY).unwrap();
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "deny"
path = "{wat}"
[wasm.modules.capabilities]
allow_send_local_response = true

[[route]]
modules = ["deny"]
[route.conditions]
path = "/w/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        wat = tp(&wat),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    // debug ビルドの veil は Wasm のコンパイルに時間がかかる
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let body = vec![b'p'; B580_SENT];
    // 64 KiB のチャンクの後ろに壊れたチャンク（veil が見出しと一緒に読む分より後ろ）
    let mut broken = b"10000\r\n".to_vec();
    broken.extend_from_slice(&body);
    broken.extend_from_slice(b"\r\nzz\r\n");
    broken.extend_from_slice(&body);
    let mut over_limit = format!("{:x}\r\n", 10 * 1024 * 1024 + 1).into_bytes();
    over_limit.extend_from_slice(&body);
    let chunked: &[u8] =
        b"POST /w/x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
    let cases: Vec<(&str, Vec<u8>, &[u8], &[u16])> = vec![
        ("broken chunk after the first read", chunked.to_vec(), &broken, &[403]),
        ("chunk over the limit", chunked.to_vec(), &over_limit, &[403]),
        (
            "connection: close",
            b"POST /w/x HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 65536\r\n\r\n"
                .to_vec(),
            &body,
            &[403],
        ),
        (
            "HTTP/1.0",
            b"POST /w/x HTTP/1.0\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n".to_vec(),
            &body,
            &[403],
        ),
    ];
    let failures = b599_run(ports, &cases);
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}

/// B-602: `buffering = "full"` のルートで、上流の応答の本文が `max_memory_buffer` を超えた（`disk_buffer_path` 無し）
/// 要求には 507 だけを返す（以前は 507 を書いた後、中継の結果の「大きさ 0・ステータス 500 以上」をまだ何も書いていない印と
/// 見て 502 も書いた。同じ接続に応答が 2 つ）。平文の上流と TLS の上流、平文と HTTPS のクライアント。上限より小さい上流の
/// 503 はそのまま 1 つ返る
#[test]
fn b602_h1_buffering_limit_answers_507_once() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let respond = |head: &str| {
        if head.contains("/busy") {
            (503, String::new(), b"busy".to_vec())
        } else {
            (
                200,
                "Content-Type: text/plain\r\n".to_string(),
                vec![b'u'; 4096],
            )
        }
    };
    let (up, _) = spawn_recording_upstream(respond);
    let (tls_up, _, ca) = spawn_recording_tls_upstream(dir.path(), respond);
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/b/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.buffering]
mode = "full"
max_memory_buffer = 1024

[[route]]
[route.conditions]
path = "/bt/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"
[route.buffering]
mode = "full"
max_memory_buffer = 1024
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let cases: Vec<(&str, Vec<u8>, &[u8], &[u16])> = vec![
        (
            "plain upstream over the limit",
            b"GET /b/x HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            b"",
            &[507],
        ),
        (
            "TLS upstream over the limit",
            b"GET /bt/x HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            b"",
            &[507],
        ),
        (
            "upstream 503 under the limit",
            b"GET /b/busy HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec(),
            b"",
            &[503],
        ),
    ];
    // 平文と HTTPS のクライアント（中継の経路が違う。HTTPS はユーザー空間の TLS の読み書き）
    let mut failures = b599_run_over(ports, false, &cases);
    failures.extend(
        b599_run_over(ports, true, &cases)
            .into_iter()
            .map(|f| format!("HTTPS client: {f}")),
    );
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 507), 4, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 503), 2, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
}

/// B-599・B-602: 接続を受けて応答しない上流への要求は、応答の見出しを待つ上限（10 秒。設定は無い）の後に 504 を 1 つだけ
/// 返して閉じ、504 で 1 回ずつ数える（以前の試験は「502 か 504」を受け入れていた）。平文の上流・TLS の上流・HTTPS の
/// クライアント。3 つを並べて送るので、この試験は約 10 秒掛かる
#[test]
fn b599_h1_silent_upstream_answers_exactly_one_504() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    // 見出しを受けたら、veil の上限より長く黙る
    let hold = |_: &str| std::thread::sleep(Duration::from_secs(20));
    let respond = |_: &str| (200, String::new(), b"late".to_vec());
    let (up, _) = spawn_recording_upstream_observed(respond, hold);
    let (tls_up, _, ca) = spawn_recording_tls_upstream_observed(dir.path(), respond, hold);
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"

[[route]]
[route.conditions]
path = "/t/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rows = [
        ("plain upstream", false, "/s/x"),
        ("TLS upstream", false, "/t/x"),
        ("HTTPS client", true, "/s/y"),
    ];
    let results: Vec<_> = rows
        .iter()
        .map(|&(what, tls, path)| {
            std::thread::spawn(move || {
                use std::io::Write;
                let port = if tls { ports.tls } else { ports.clear };
                let mut s = b600_connect(port, tls);
                let mut raw = Vec::new();
                let sent = s
                    .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                    .and_then(|()| s.flush());
                // 上限（10 秒）を待つ間に読み取りの期限（5 秒）が切れたら読み直す
                let started = std::time::Instant::now();
                let closed = loop {
                    match b600_read_to_eof(&mut *s, &mut raw) {
                        Err(_) if started.elapsed() < Duration::from_secs(30) && raw.is_empty() => {
                            continue
                        }
                        other => break other,
                    }
                };
                (what, sent.is_ok(), closed, raw)
            })
        })
        .collect();
    let mut failures = Vec::new();
    for r in results {
        let (what, sent, closed, raw) = r.join().unwrap();
        let statuses = b599_statuses(&raw);
        if !sent || closed.is_err() || statuses != [504u16] {
            failures.push(format!(
                "{what}: expected exactly one 504 and a clean close ({closed:?}): {:?}",
                String::from_utf8_lossy(&raw)
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 504), 3, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
}

/// B-626: HTTP/1.1 で本文を上流へ送る間に、同じ読み取りに入った本文の終わりより後ろのバイト（パイプラインの次の要求の
/// 見出し）は次の要求として扱う（以前は捨てて接続を続け、次の要求の本文を要求として解析した。本文に書いた要求が上流へ
/// 届いた＝要求の密輸）。
///
/// 見出し A だけを書き、上流が A の見出しを受けた（veil が本文の転送に入った）のを見てから、A の本文と次の要求 B の見出しを
/// 1 回で書く。上流が A を受け終えたら、B の本文として別の要求（隠した要求）を書く。上流が受けるのは A と B（B の本文は
/// 隠した要求のバイト列）だけで、隠した要求は届かない。`Content-Length` と chunked、平文と TLS の上流、`buffering = "full"`。
/// 平文のクライアントの `Content-Length` の本文も、TLS の上流へは中継の経路を通る（`proxy_https_pooled` に splice が無い）。
/// 平文のクライアントの `Content-Length` の本文を平文の上流へ送る場合は、Linux では splice の経路で、本文の長さより先を読まない
/// （以前から正しい。対照。Linux 以外のビルドは splice が無く、ほかの場合と同じ中継の経路）
#[test]
fn b626_h1_bytes_after_the_request_body_are_the_next_request() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let heads = Arc::new(Mutex::new(Vec::<String>::new()));
    let respond = |_: &str| (200, String::new(), b"ok".to_vec());
    let plain_heads = heads.clone();
    let (up, seen) = spawn_recording_upstream_observed(respond, move |head: &str| {
        plain_heads.lock().unwrap().push(head.to_string())
    });
    let tls_heads = heads.clone();
    let (tls_up, tls_seen, ca) =
        spawn_recording_tls_upstream_observed(dir.path(), respond, move |head: &str| {
            tls_heads.lock().unwrap().push(head.to_string())
        });
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"

[[route]]
[route.conditions]
path = "/t/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"

[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.buffering]
mode = "full"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rows = [
        (
            "Content-Length, HTTPS client, plain upstream",
            true,
            "/s",
            false,
        ),
        (
            "Content-Length, HTTPS client, TLS upstream",
            true,
            "/t",
            false,
        ),
        ("Content-Length, HTTPS client, buffered", true, "/f", false),
        ("chunked, plain client, plain upstream", false, "/s", true),
        ("chunked, plain client, TLS upstream", false, "/t", true),
        ("chunked, HTTPS client, plain upstream", true, "/s", true),
        (
            "Content-Length, plain client, TLS upstream",
            false,
            "/t",
            false,
        ),
        (
            "Content-Length, plain client, plain upstream (splice on Linux)",
            false,
            "/s",
            false,
        ),
    ];
    let body_a: &[u8] = b"0123456789abcdef";
    let mut failures = Vec::new();
    for (i, &(what, tls, prefix, chunked)) in rows.iter().enumerate() {
        let path_a = format!("{prefix}/a{i}");
        let path_b = format!("{prefix}/b{i}");
        let hidden = format!("GET {prefix}/hidden{i} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let head_a = if chunked {
            format!(
                "POST {path_a} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
            )
        } else {
            format!(
                "POST {path_a} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                body_a.len()
            )
        };
        let mut second = if chunked {
            let mut v = format!("{:x}\r\n", body_a.len()).into_bytes();
            v.extend_from_slice(body_a);
            v.extend_from_slice(b"\r\n0\r\n\r\n");
            v
        } else {
            body_a.to_vec()
        };
        second.extend_from_slice(
            format!(
                "POST {path_b} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                hidden.len()
            )
            .as_bytes(),
        );
        let records = if prefix == "/t" { &tls_seen } else { &seen };
        let port = if tls { ports.tls } else { ports.clear };
        let mut s = b600_connect(port, tls);
        // 1. 見出し A だけ。上流が A の見出しを受けるまで待つ
        // 上流が受けるパスはルートの接頭辞を外したもの
        let line_a = format!("POST /a{i} HTTP/1.1");
        s.write_all(head_a.as_bytes()).unwrap();
        s.flush().unwrap();
        if !wait_until(Duration::from_secs(10), || {
            heads.lock().unwrap().iter().any(|h| h.starts_with(&line_a))
        }) {
            failures.push(format!(
                "{what}: the upstream did not receive the head of A"
            ));
            continue;
        }
        // 2. A の本文と B の見出しを 1 回で。上流が A を受け終えるまで待つ
        s.write_all(&second).unwrap();
        s.flush().unwrap();
        if !wait_until(Duration::from_secs(10), || {
            records
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.head.starts_with(&line_a) && r.complete)
        }) {
            failures.push(format!(
                "{what}: the upstream did not receive the body of A"
            ));
            continue;
        }
        // 3. B の本文（別の要求の形）
        s.write_all(hidden.as_bytes()).unwrap();
        s.flush().unwrap();
        // 4. 応答を 2 つ読む
        let mut raw = Vec::new();
        let got = b600_read_until(&mut *s, &mut raw, |r| b600_final_end(r, 2).is_some());
        // 5. 上流が受けた要求
        let line_b = format!("POST /b{i} HTTP/1.1");
        let hidden_line = format!("/hidden{i} HTTP/1.1");
        let (a, b, smuggled) = {
            let all = records.lock().unwrap();
            let a: Vec<_> = all.iter().filter(|r| r.head.starts_with(&line_a)).collect();
            let b: Vec<_> = all.iter().filter(|r| r.head.starts_with(&line_b)).collect();
            let a_ok = a.len() == 1 && a[0].body == body_a;
            let b_ok = b.len() == 1 && b[0].body == hidden.as_bytes();
            (
                a_ok,
                b_ok,
                all.iter().any(|r| r.head.contains(&hidden_line)),
            )
        };
        if got.is_err() || !a || !b || smuggled {
            failures.push(format!(
                "{what}: answers {got:?}, A once {a}, B once with its body {b}, smuggled request reached the upstream {smuggled}: {:?}",
                String::from_utf8_lossy(&raw)
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}

/// B-626 の見直し: h2c の上流へ中継する要求の本文の後ろに続けて送った次の要求（パイプライン）にも答え、接続を続ける
/// （以前は本文を読む `read_h2c_request_body` が本文の後ろまで読んだ分を捨て、応答に `Connection: close` を付けて閉じた。
/// 次の要求には答えなかった）。本文（300,001 バイト）は veil の 1 回の読み取り（64 KiB）に収まらないので、見出しと一緒に
/// 読めなかった残りを h2c の経路が読み、その最後の読み取りに次の要求が入る。3 つ目の要求を同じ接続で送り、接続が
/// 続いていることも見る
#[test]
fn b626_h1_h2c_upstream_answers_the_request_after_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, seen) = spawn_recording_h2c_upstream();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/g/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
use_h2c = true
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    const LEN: usize = 300_001;
    let mut first =
        format!("POST /g/a HTTP/1.1\r\nHost: localhost\r\nContent-Length: {LEN}\r\n\r\n")
            .into_bytes();
    first.resize(first.len() + LEN, b'p');
    first.extend_from_slice(b"GET /g/b HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut s = b600_connect(ports.clear, false);
    s.write_all(&first).unwrap();
    s.flush().unwrap();
    let mut raw = Vec::new();
    let two = b600_read_until(&mut *s, &mut raw, |r| b600_final_end(r, 2).is_some());
    assert!(
        two.is_ok(),
        "the pipelined request after the body was not answered: {two:?}: {:?}\n{}",
        String::from_utf8_lossy(&raw),
        veil.log()
    );
    s.write_all(b"GET /g/c HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    s.flush().unwrap();
    let three = b600_read_until(&mut *s, &mut raw, |r| b600_final_end(r, 3).is_some());
    assert!(
        three.is_ok(),
        "the connection did not stay open: {three:?}: {:?}\n{}",
        String::from_utf8_lossy(&raw),
        veil.log()
    );
    assert_eq!(b599_statuses(&raw), [200, 200, 200], "{}", veil.log());
    let seen: Vec<(String, usize, bool)> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.path.clone(), r.body_len, r.complete))
        .collect();
    assert!(
        seen.iter()
            .any(|(p, len, done)| p.ends_with("/a") && *len == LEN && *done),
        "{seen:?}"
    );
    for path in ["/b", "/c"] {
        assert!(
            seen.iter().any(|(p, _, _)| p.ends_with(path)),
            "{path}: {seen:?}"
        );
    }
}

/// B-626 の見直し: 本文を中継した要求の後ろから戻した次の要求の見出しが、行の終わりを LF だけで書いたもの（要求の解析は
/// 受ける）でも、読みにいかずに解析して答える（以前は戻した蓄積に `\r\n\r\n` があるかだけを見て、無ければ読みにいき、
/// クライアントがもう送らないのでアイドルの期限〈60 秒〉まで答えなかった）。HTTPS のクライアント（ユーザー空間の中継。
/// 平文のクライアントの `Content-Length` の本文は Linux では splice の経路で、次の要求を読まない）。読み取りの期限は 5 秒
#[test]
fn b626_h1_bare_lf_request_after_a_relayed_body_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let heads = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = heads.clone();
    let (up, seen) = spawn_recording_upstream_observed(
        |_: &str| (200, String::new(), b"ok".to_vec()),
        move |head: &str| observed.lock().unwrap().push(head.to_string()),
    );
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let mut s = b600_connect(ports.tls, true);
    // 見出し A だけ。上流が A の見出しを受けた（veil が本文の中継に入った）のを見てから、A の本文と LF だけの次の要求を 1 回で
    s.write_all(b"POST /s/lf-a HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n")
        .unwrap();
    s.flush().unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || {
            heads
                .lock()
                .unwrap()
                .iter()
                .any(|h| h.starts_with("POST /lf-a HTTP/1.1"))
        }),
        "{}",
        veil.log()
    );
    s.write_all(b"0123456789abcdefGET /s/lf-b HTTP/1.1\nHost: localhost\n\n")
        .unwrap();
    s.flush().unwrap();
    let mut raw = Vec::new();
    let got = b600_read_until(&mut *s, &mut raw, |r| b600_final_end(r, 2).is_some());
    assert!(
        got.is_ok(),
        "the bare-LF request handed back after the body was not answered: {got:?}: {:?}\n{}",
        String::from_utf8_lossy(&raw),
        veil.log()
    );
    assert_eq!(b599_statuses(&raw), [200, 200], "{}", veil.log());
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|r| r.head.starts_with("GET /lf-b HTTP/1.1")),
        "{}",
        veil.log()
    );
}

/// B-626 の見直し 3 の試験の上流（HTTP/1.1。要求の行のパスで振る舞いを選ぶ。veil のルート `/r/*` は接頭辞を外して送る）。
/// `/cd/*` は長さも chunked も無い応答（閉じるまでが本文）を返して閉じ、`/tr/*` は `Content-Length: 100` の本文を 10 バイトで
/// 切って閉じる。`/gw/*` はパスを `heads` へ送り、試験がそのパスを `released` に入れるまで黙ってから、応答せずに閉じる
/// （veil は 502）
#[cfg(unix)]
fn b626r3_spawn_upstream(
    heads: std::sync::mpsc::Sender<String>,
    released: Arc<Mutex<Vec<String>>>,
) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(heads));
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            let heads = heads.clone();
            let released = released.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                if path.starts_with("/cd/") {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nclose-delimited body",
                    );
                } else if path.starts_with("/tr/") {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\n0123456789",
                    );
                } else if path.starts_with("/gw/") {
                    let _ = heads.lock().unwrap().send(path.clone());
                    let deadline = std::time::Instant::now() + Duration::from_secs(20);
                    while !released.lock().unwrap().contains(&path)
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                // ここで閉じる（`/cd` は本文の終わり、`/tr` は本文の途中、`/gw` は応答せずに）
            });
        }
    });
    port
}

/// 受け取った生のバイト列（TLS ならレコード）を記録する接続（B-626 の見直し 3: 送信側を閉じた後に close_notify を
/// もう一度送らないことを、受け取ったアラートのレコードの数で見る）
#[cfg(unix)]
struct B626Recorder {
    sock: std::net::TcpStream,
    got: Arc<Mutex<Vec<u8>>>,
}

#[cfg(unix)]
impl std::io::Read for B626Recorder {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.sock.read(buf)?;
        self.got.lock().unwrap().extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

#[cfg(unix)]
impl std::io::Write for B626Recorder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.sock.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

/// 平文か TLS 1.2（ALPN `http/1.1`。TLS 1.2 はアラートのレコードの種類が暗号化されずに見える）の接続（読み書きの期限
/// 5 秒）と、受け取った生のバイト列と、TCP の終わりを読むための同じソケット（[`b626r3_tcp_end`]）
#[cfg(unix)]
fn b626r3_connect(
    port: u16,
    tls: bool,
) -> (
    Box<dyn B592Stream>,
    Arc<Mutex<Vec<u8>>>,
    std::net::TcpStream,
) {
    b626r3_connect_alpn(port, tls, b"http/1.1")
}

/// [`b626r3_connect`] の、TLS の ALPN を選べる形（B-687 は `h2`）
#[cfg(unix)]
fn b626r3_connect_alpn(
    port: u16,
    tls: bool,
    alpn: &[u8],
) -> (
    Box<dyn B592Stream>,
    Arc<Mutex<Vec<u8>>>,
    std::net::TcpStream,
) {
    let sock = connect(port).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let tcp = sock.try_clone().unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let rec = B626Recorder {
        sock,
        got: got.clone(),
    };
    if !tls {
        return (Box::new(rec), got, tcp);
    }
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let mut c = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    c.alpn_protocols = vec![alpn.to_vec()];
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(c), name).unwrap();
    (Box::new(rustls::StreamOwned::new(conn, rec)), got, tcp)
}

/// 応答の終わり（平文は EOF、TLS は close_notify か、切れた応答の close_notify の無い EOF）の後に TCP の終わりを読む。
/// それ以上何も届かずに FIN（EOF）で終わること（B-626 の見直し 3: 送信側を閉じた後に届いたバイト〈`Drop` が送る 2 つ目の
/// close_notify など〉は誤り）。veil は送信側を先に閉じるので、その後に届いた RST は読み取りには現れない（Linux は FIN の
/// 後の読み取りが 0 を返し続け、RST はソケットのエラーになるだけ）。RST は [`b626r3_not_reset`] で見る
#[cfg(unix)]
fn b626r3_tcp_end(tcp: &mut std::net::TcpStream) -> Result<(), String> {
    let mut tmp = [0u8; 4096];
    let mut extra = 0;
    loop {
        match tcp.read(&mut tmp) {
            Ok(0) if extra == 0 => return Ok(()),
            Ok(0) => {
                return Err(format!(
                    "{extra} more bytes arrived after the end of the answer"
                ))
            }
            Ok(n) => extra += n,
            Err(e) => return Err(format!("the TCP connection did not end with FIN: {e}")),
        }
    }
}

/// [`b626r3_tcp_end`] の後、クライアントが閉じずに [`B626R3_HOLD`] 待った（呼び出し側が待つ）ソケットに、エラーが無いこと
/// （B-626 の見直し 4: veil が受信の列に読んでいないバイトを残したまま閉じると RST が届く。FIN の後なので読み取りには
/// 現れず、ソケットのエラー〈Linux は EPIPE〉にだけ現れる。以前の試験は EOF で終わりにしたので、読み捨てが無くても通った）
#[cfg(unix)]
fn b626r3_not_reset(tcp: &std::net::TcpStream) -> Result<(), String> {
    match tcp.take_error() {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(format!(
            "the connection was reset after its end (veil closed it with unread bytes): {e}"
        )),
        Err(e) => Err(format!("could not read the socket error: {e}")),
    }
}

/// 接続の終わり（EOF）を読んでから、クライアントが閉じずに待つ長さ。veil の読み捨ての無通信の上限（200ms）より長く
/// （その間に veil が閉じる。読み捨てずに閉じれば、その時点で RST が届いている）
#[cfg(unix)]
const B626R3_HOLD: Duration = Duration::from_millis(300);

/// TLS のレコード（見出し 5 バイト: 種類・版・長さ）のうち、アラート（種類 21）の数
#[cfg(unix)]
fn b626r3_alert_records(raw: &[u8]) -> usize {
    let (mut n, mut at) = (0, 0);
    while at + 5 <= raw.len() {
        if raw[at] == 21 {
            n += 1;
        }
        at += 5 + usize::from(u16::from_be_bytes([raw[at + 3], raw[at + 4]]));
    }
    n
}

/// kTLS の待ち受けの場合も回すか（B-626 の見直し 4）。Linux の `ktls` の feature のビルドだけ（ほかのビルドでは kTLS の
/// 設定は黙って rustls になる）で、カーネルに tls の ULP があるとき（b520 と同じ）。回すときは kTLS に移れなければ接続を
/// 断らせる（[`b626r3_spawn_veil`]）ので、黙って rustls で通らない（以前は `/proc/net/tls_stat` の数が増えたかを見たが、
/// その数は名前空間全体の累計で、同じ試験のバイナリのほかの試験〈b520〉も動かすので、kTLS に移らなくても通り得た）
#[cfg(unix)]
fn b626r3_ktls_listener() -> bool {
    // 飛ばす判定は 1 つの補助関数へ集めてある（B-694。`VEIL_E2E_REQUIRE_KTLS=1` なら飛ばさずに失敗させる）
    ktls_case_runs()
}

/// B-626 の見直し 3 の試験の veil（`/r/*` を `up` へ中継する）。`ktls` は TLS の待ち受けで kTLS を使う
/// （`ktls_fallback_enabled = false`: kTLS に移れなければ接続を断る。B-626 の見直し 4）
#[cfg(unix)]
fn b626r3_spawn_veil(
    dir: &Path,
    cert: &Path,
    key: &Path,
    up: u16,
    ktls: bool,
) -> (VeilProcess, Ports) {
    let ports = Ports::alloc();
    let mut listeners = listeners_toml(ports, cert, key);
    if ktls {
        listeners = listeners.replace(
            "ktls_enabled = false",
            "ktls_enabled = true\nktls_fallback_enabled = false",
        );
    }
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
"#
    );
    (spawn_config(dir, ports, &config), ports)
}

/// B-626 の見直し 3 の試験のクライアント（名前・TLS か・kTLS を使う veil か。kTLS を使う veil へは TLS だけ）
#[cfg(unix)]
const B626R3_CLIENTS: [(&str, bool, bool); 3] = [
    ("plain client", false, false),
    ("TLS client, rustls", true, false),
    ("TLS client, kTLS", true, true),
];

/// 接続の終わりで区切る応答（上流の応答に長さも chunked も無い）と、上流が途中で切った応答は、後ろに次の要求（パイプライン）が
/// 届いていても、応答の終わり（FIN・close_notify）がすぐ届く（B-626 の見直し 3: 2 回目の見直しで、後ろに次の要求があると
/// 閉じる前に読み捨てるようにしたが、送信側を閉じずに読んだので、クライアントは応答の終わりを知れず何も送らず、読み捨ての
/// 無通信の上限〈200ms〉まで応答の終わりが遅れた。今は送信側を先に閉じてから読み捨てる）。
///
/// 同じ応答を、次の要求を続けない接続（対照）と続ける接続で 3 回ずつ受け、要求を書いてから接続の終わりまでの時間の最小を
/// 比べる（時間の絶対値でなく対照との差で見る。差が [`B626R3_SLACK`] を超えたら落とす。修正の無い木では 200ms 以上）。
/// TLS は 1.2 で、受け取ったアラートのレコードを数える: 区切りの無い応答は close_notify がちょうど 1 つ（送信側を閉じた後の
/// `Drop` が 2 つ目を送らない）、切れた応答は 0（close_notify の無い EOF で、クライアントは不完全と分かる）。接続の終わりの
/// 後、クライアントは閉じずに待ち、RST が届かないこと（[`b626r3_not_reset`]。待つのは veil ごとにまとめて 1 回）。平文・
/// rustls・kTLS（[`b626r3_ktls_listener`]）
#[cfg(unix)]
#[test]
fn b626_h1_closing_answer_ends_promptly_with_a_pipelined_request() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (tx, _rx) = std::sync::mpsc::channel();
    let up = b626r3_spawn_upstream(tx, Arc::new(Mutex::new(Vec::new())));
    let with_ktls = b626r3_ktls_listener();
    let mut failures = Vec::new();
    let mut notes = Vec::new();
    // 平文と rustls の veil で落ちても kTLS の veil も回す（どの経路で落ちたかを全部見る）
    for ktls in [false, true] {
        if ktls && !with_ktls {
            notes.push("the kTLS listener was not tested".to_string());
            continue;
        }
        let (veil, ports) = b626r3_spawn_veil(dir.path(), &cert, &key, up, ktls);
        let failed_before = failures.len();
        // 終わりを読んだ接続（閉じずに持ち、最後にまとめて RST が届いていないかを見る）
        let mut ended = Vec::new();
        for (who, tls, _) in B626R3_CLIENTS.iter().filter(|c| c.2 == ktls) {
            let port = if *tls { ports.tls } else { ports.clear };
            for (kind, path, body, alerts) in [
                ("close-delimited", "cd", "close-delimited body", 1usize),
                ("truncated", "tr", "0123456789", 0),
            ] {
                let one = format!("GET /r/{path}/a HTTP/1.1\r\nHost: localhost\r\n\r\n");
                let two = format!("{one}GET /r/{path}/b HTTP/1.1\r\nHost: localhost\r\n\r\n");
                let mut best = [Duration::MAX; 2];
                for round in 0..3 {
                    for (i, req) in [&one, &two].into_iter().enumerate() {
                        let what = format!(
                            "{who}, {kind} answer {} (round {round})",
                            ["alone", "with a pipelined request"][i]
                        );
                        let (mut s, got, mut tcp) = b626r3_connect(port, *tls);
                        // TLS のハンドシェイクは最初の書き込みで済む。測るのは書き終えてから接続の終わりまで
                        if let Err(e) = s.write_all(req.as_bytes()).and_then(|()| s.flush()) {
                            failures.push(format!("{what}: write failed: {e}"));
                            continue;
                        }
                        let started = std::time::Instant::now();
                        let mut raw = Vec::new();
                        let end = b600_read_to_eof(&mut *s, &mut raw);
                        best[i] = best[i].min(started.elapsed());
                        match b626r3_tcp_end(&mut tcp) {
                            Ok(()) => ended.push((what.clone(), tcp)),
                            Err(e) => failures.push(format!("{what}: {e}")),
                        }
                        // 閉じない（`tcp` が同じソケットを持つ。rustls のクライアントは落としても何も送らない）
                        drop(s);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        if b599_statuses(&raw) != [200] || !text.ends_with(body) {
                            failures.push(format!("{what}: unexpected answer {text:?} ({end:?})"));
                        }
                        let n_alerts = b626r3_alert_records(&got.lock().unwrap());
                        match (*tls, alerts) {
                            (false, _) if end.is_err() => {
                                failures.push(format!("{what}: not closed cleanly: {end:?}"))
                            }
                            (true, 1) if end.is_err() || n_alerts != 1 => failures.push(format!(
                                "{what}: expected one close_notify and a clean end, got {n_alerts} alert records ({end:?})"
                            )),
                            // close_notify の無い EOF（RST ではない）
                            (true, 0)
                                if !end.as_ref().is_err_and(|e| e.contains("close_notify"))
                                    || n_alerts != 0 =>
                            {
                                failures.push(format!(
                                "{what}: a truncated answer must end without close_notify, got {n_alerts} alert records ({end:?})"
                            ))
                            }
                            _ => {}
                        }
                    }
                }
                let [alone, pipelined] = best;
                notes.push(format!(
                    "{who}, {kind}: ended {alone:?} after the request alone, {pipelined:?} with a pipelined request"
                ));
                if pipelined > alone.saturating_add(B626R3_SLACK) {
                    failures.push(format!(
                        "{who}, {kind}: with a pipelined request the end came {pipelined:?} after the request, alone {alone:?} (the end waited for the drain)"
                    ));
                }
            }
        }
        std::thread::sleep(B626R3_HOLD);
        for (what, tcp) in &ended {
            if let Err(e) = b626r3_not_reset(tcp) {
                failures.push(format!("{what}: {e}"));
            }
        }
        if failures.len() > failed_before {
            failures.push(veil.log());
        }
    }
    eprintln!("{}", notes.join("\n"));
    assert!(failures.is_empty(), "{failures:#?}");
}

/// [`b626_h1_closing_answer_ends_promptly_with_a_pipelined_request`] で、次の要求を続けた接続の応答の終わりが、続けない
/// 接続より遅れてよい上限（修正の無い木では、読み捨ての無通信の上限〈200ms〉だけ遅れる。詰まった機械の揺れの分だけ下げる）
#[cfg(unix)]
const B626R3_SLACK: Duration = Duration::from_millis(150);

/// [`b626_h1_gateway_error_is_not_reset_by_a_request_written_while_waiting`] の 1 つの場合。本文の無い GET を書き、上流が
/// その見出しを受けた（veil は上流を待ち、クライアントを読まない）のを見てから、次の要求（`Content-Length: 1048576` の POST の
/// 見出しと本文の 2 KiB。B-626 の見直し 4: 以前は 64 KiB を書き、NetBSD〈32K+32K〉・OpenBSD〈16K+16K〉の既定のソケットの
/// buffer に収まらず、veil が読まない間に書けなかった。Linux は読んでいないバイトが 1 つあれば閉じるときに RST を送る）を
/// 書き、上流に応答せずに閉じさせる。502 が最後まで届き、接続が終わり（EOF）で閉じ、閉じずに待っても RST が届かないこと
#[cfg(unix)]
fn b626r3_gateway_error_case(
    port: u16,
    tls: bool,
    id: &str,
    heads: &std::sync::mpsc::Receiver<String>,
    released: &Mutex<Vec<String>>,
) -> Result<(), String> {
    let (mut s, _, mut tcp) = b626r3_connect(port, tls);
    s.write_all(format!("GET /r/gw/{id} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .and_then(|()| s.flush())
        .map_err(|e| format!("write failed: {e}"))?;
    // 上流が見出しを受けた（F-177 の再送の見出しなど、ほかの場合の残りは飛ばす）
    let want = format!("/gw/{id}");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match heads.recv_timeout(left) {
            Ok(p) if p == want => break,
            Ok(_) => continue,
            Err(e) => return Err(format!("the upstream did not receive the request: {e}")),
        }
    }
    let mut next = format!(
        "POST /r/gw/{id}-next HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1048576\r\n\r\n"
    )
    .into_bytes();
    next.resize(next.len() + 2048, b'n');
    s.write_all(&next)
        .and_then(|()| s.flush())
        .map_err(|e| format!("writing the next request failed: {e}"))?;
    // 次の要求が veil の受信の列に届くのを待ってから、上流に応答せずに閉じさせる
    std::thread::sleep(Duration::from_millis(100));
    released.lock().unwrap().push(want);
    let mut raw = Vec::new();
    let end = b600_read_to_eof(&mut *s, &mut raw);
    let statuses = b599_statuses(&raw);
    if statuses != [502] || end.is_err() {
        return Err(format!(
            "expected the complete 502 and a clean end, got {statuses:?} ({end:?}): {:?}",
            String::from_utf8_lossy(&raw)
        ));
    }
    // TLS は close_notify で読むのをやめるので、その後の終わりは TCP で見る
    b626r3_tcp_end(&mut tcp)?;
    // 閉じずに待つ（veil が読み捨てずに閉じていれば、ここで RST が届いている）
    std::thread::sleep(B626R3_HOLD);
    b626r3_not_reset(&tcp)
}

/// veil が上流の応答を待つ間にクライアントが書いた次の要求（veil はまだ読んでいない）があっても、veil から閉じる 502 は
/// 最後まで届き、接続は終わり（EOF）で閉じ、RST が届かない（B-626 の見直し 3: 閉じる前に読み捨てるかを読んだ分〈印・後ろの
/// 要求〉だけで決めていたので、受信の列に次の要求が残ったまま閉じ、RST で応答が消えた。B-102 と同じ形。今は veil から閉じる
/// ときはいつも、送信側を閉じてから読み捨てる）。平文・rustls・kTLS（[`b626r3_ktls_listener`]）
#[cfg(unix)]
#[test]
fn b626_h1_gateway_error_is_not_reset_by_a_request_written_while_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (tx, rx) = std::sync::mpsc::channel();
    let released = Arc::new(Mutex::new(Vec::new()));
    let up = b626r3_spawn_upstream(tx, released.clone());
    let with_ktls = b626r3_ktls_listener();
    let mut failures = Vec::new();
    // 平文と rustls の veil で落ちても kTLS の veil も回す
    for ktls in [false, true] {
        if ktls && !with_ktls {
            eprintln!("the kTLS listener was not tested");
            continue;
        }
        let (veil, ports) = b626r3_spawn_veil(dir.path(), &cert, &key, up, ktls);
        let failed_before = failures.len();
        for (n, (who, tls, _)) in B626R3_CLIENTS
            .iter()
            .enumerate()
            .filter(|(_, c)| c.2 == ktls)
        {
            let port = if *tls { ports.tls } else { ports.clear };
            if let Err(e) = b626r3_gateway_error_case(port, *tls, &format!("c{n}"), &rx, &released)
            {
                failures.push(format!("{who}: {e}"));
            }
        }
        if failures.len() > failed_before {
            failures.push(veil.log());
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// 要求ヘッダの段と要求本文の段で上流 `hold` へ `http_call` を出して待つモジュール（B-736 の見直し）。本文の無い要求の
/// ヘッダの段と本文の段は、その応答で `connection: close` を付けた 200（本文 `answered`）のローカル応答を返す。本文のある
/// 要求のヘッダの段（`end_of_stream` が 0）は、応答を受けたら続ける（本文が届く前にヘッダの段が走ったことを試験が `hold` で
/// 見る）
#[cfg(all(unix, feature = "wasm"))]
const B736_CLOSE_AFTER_CALL: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_continue_stream" (func $continue (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "answered")
  (data (i32.const 32) "hold")
  (data (i32.const 64) "\01\00\00\00\0a\00\00\00\05\00\00\00connection\00close\00")
  (global $bump (mut i32) (i32.const 4096))
  ;; 待っている `http_call` の応答でローカル応答を返すか（0 なら続ける）
  (global $answer (mut i32) (i32.const 0))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func $call (param $a i32)
    (global.set $answer (local.get $a))
    (drop (call $http_call (i32.const 32) (i32.const 4) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 20000) (i32.const 128))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (call $call (local.get $eos))
    (i32.const 1))
  (func (export "proxy_on_request_body") (param i32 i32 i32) (result i32)
    (call $call (i32.const 1))
    (i32.const 1))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (if (i32.eqz (global.get $answer))
      (then (drop (call $continue (i32.const 0))) (return)))
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 16) (i32.const 8)
      (i32.const 64) (i32.const 29) (i32.const -1))))
)
"#;

/// モジュールの `http_call` が `hold` に届くのを待ち、要求の見出しを読む（モジュールは答えるまで待つ）
#[cfg(all(unix, feature = "wasm"))]
fn b736_accept_call(hold: &TcpListener) -> Result<std::net::TcpStream, String> {
    let mut call = None;
    wait_until(Duration::from_secs(10), || {
        call = hold.accept().ok();
        call.is_some()
    });
    let Some((mut call, _)) = call else {
        return Err("the module's call did not reach its upstream".to_string());
    };
    call.set_nonblocking(false).map_err(|e| e.to_string())?;
    call.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    b600_read_until(&mut call, &mut Vec::new(), |r| {
        r.windows(4).any(|w| w == b"\r\n\r\n")
    })
    .map_err(|e| format!("reading the module's call failed: {e}"))?;
    Ok(call)
}

/// [`b736_accept_call`] の呼び出しに答える（モジュールが動き出す）
#[cfg(all(unix, feature = "wasm"))]
fn b736_answer_call(mut call: std::net::TcpStream) -> Result<(), String> {
    call.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("answering the module's call failed: {e}"))
}

/// [`b736_h1_plugin_close_request_is_not_reset_by_a_request_written_while_waiting`] の 1 つの場合。要求を書き、モジュールの
/// `http_call` が `hold` に届いた（veil はクライアントを読まない）のを見てから次の要求を書き、`hold` に答えさせる。
/// `body` は本文のある要求。ヘッダの段の `http_call` が届いたのを見てから本文を書く: 見出しと本文を一緒に読むと 2 つの段を
/// 一度に呼び、要求ヘッダの段の閉じ方を通る（F-329）ので、本文の無いままヘッダの段が走ったことを確かめる
#[cfg(all(unix, feature = "wasm"))]
fn b736_close_request_case(
    port: u16,
    tls: bool,
    body: bool,
    hold: &TcpListener,
) -> Result<(), String> {
    let (mut s, _, mut tcp) = b626r3_connect(port, tls);
    let failed = |e: std::io::Error| format!("writing the request failed: {e}");
    if body {
        s.write_all(b"POST /w/x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\n")
            .and_then(|()| s.flush())
            .map_err(failed)?;
        let headers_phase = b736_accept_call(hold).map_err(|e| format!("request headers: {e}"))?;
        s.write_all(b"body")
            .and_then(|()| s.flush())
            .map_err(failed)?;
        b736_answer_call(headers_phase)?;
    } else {
        s.write_all(b"GET /w/x HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .and_then(|()| s.flush())
            .map_err(failed)?;
    }
    let call = b736_accept_call(hold)?;
    s.write_all(b"GET /w/next HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .and_then(|()| s.flush())
        .map_err(|e| format!("writing the next request failed: {e}"))?;
    // 次の要求が veil の受信の列に届くのを待ってから答える
    std::thread::sleep(Duration::from_millis(100));
    b736_answer_call(call)?;
    let mut raw = Vec::new();
    let end = b600_read_to_eof(&mut *s, &mut raw);
    let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    if b599_statuses(&raw) != [200]
        || end.is_err()
        || text.matches("\r\nconnection: close\r\n").count() != 1
        || !text.ends_with("\r\n\r\nanswered")
    {
        return Err(format!(
            "expected one complete answer that says close and a clean end, got {end:?}: {text:?}"
        ));
    }
    // TLS は close_notify で読むのをやめるので、その後の終わりは TCP で見る
    b626r3_tcp_end(&mut tcp)?;
    // 閉じずに待つ（veil が読み捨てずに閉じていれば、ここで RST が届いている）
    std::thread::sleep(B626R3_HOLD);
    b626r3_not_reset(&tcp)
}

/// Proxy-Wasm のモジュールがローカル応答で閉じるよう求めた（`connection: close`）とき、閉じるのは veil なので（クライアントは
/// 閉じると言っていない）、モジュールを待つ間にクライアントが書いた次の要求（veil はまだ読んでいない）があっても、応答は最後まで
/// 届き、接続は終わり（EOF）で閉じ、RST が届かない（B-736 の見直し: 閉じる求めをクライアントが閉じると言ったことに畳んで
/// いたので、送信側を閉じて読み捨てる〈B-626 の見直し 3〉ことなく閉じ、受信の列に次の要求が残って RST になった）。
/// 要求ヘッダの段と要求本文の段、平文と TLS で
#[cfg(all(unix, feature = "wasm"))]
#[test]
fn b736_h1_plugin_close_request_is_not_reset_by_a_request_written_while_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let wat = dir.path().join("close.wat");
    std::fs::write(&wat, B736_CLOSE_AFTER_CALL).unwrap();
    let hold = TcpListener::bind("127.0.0.1:0").unwrap();
    hold.set_nonblocking(true).unwrap();
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "close"
path = "{wat}"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_request_headers_read = true
allow_request_body_read = true
allow_http_calls = true

[upstreams."hold"]
servers = ["http://127.0.0.1:{hold}"]

[[route]]
modules = ["close"]
[route.conditions]
path = "/w/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        wat = tp(&wat),
        hold = hold.local_addr().unwrap().port(),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let mut failures = Vec::new();
    for (who, port, tls) in [
        ("plain client", ports.clear, false),
        ("TLS client", ports.tls, true),
    ] {
        for (phase, body) in [("request headers", false), ("request body", true)] {
            if let Err(e) = b736_close_request_case(port, tls, body, &hold) {
                failures.push(format!("{who}, {phase}: {e}"));
            }
        }
    }
    if !failures.is_empty() {
        failures.push(veil.log());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// rustls が致命的なアラートを送る理由にする、壊れた TLS のレコード（B-626 の見直し 4・B-687 の試験が、veil の close_notify の
/// 後に送る）。1 つ目: アプリケーションデータ（23）・TLS 1.2・長さ 64 の、鍵の合わないレコード（rustls は復号に失敗し
/// bad_record_mac）。2 つ目: 種類の不正なレコード（255。rustls は decode_error）
#[cfg(unix)]
fn b626_broken_records() -> [(&'static str, Vec<u8>); 2] {
    let mut undecryptable = vec![23u8, 3, 3, 0, 64];
    undecryptable.resize(5 + 64, 0x5a);
    let bad_type = vec![255u8, 3, 3, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    [
        ("an undecryptable record", undecryptable),
        ("a record of no known type", bad_type),
    ]
}

/// TLS の接続で veil から閉じた（送信側を閉じ、close_notify を送った）後にクライアントが閉じずに壊れたバイトを送っても、
/// ワーカーは落ちず、次の接続に答える（B-626 の見直し 4: 閉じる前の読み捨てが受信を rustls へ渡していた。rustls は
/// close_notify を送った後に致命的なアラートを送る理由〈復号できないレコード・壊れたレコードの見出し〉に出会うと、debug
/// ビルドでは `debug_assert!` で panic した。今はユーザー空間の TLS の接続を、復号せずに生のソケットで読み捨てる）。
/// `threads = 1`（同じワーカーが次の接続を受ける）。送るのは、復号できないアプリケーションデータのレコードと、種類の
/// 不正なレコードの 2 通り（それぞれ別の接続）。veil のログに panic が無いことも見る（タスクの panic は接続ごとに捕まえる
/// ので、ワーカーが残ることもある）。release ビルドでは修正の無い木でも panic しない（`debug_assert!`）。壊れたバイトが
/// 読み捨てに届いた（veil が閉じた後に届いたのではない）ことは、閉じずに待った後に RST が届いていないことで見る（B-626 の
/// 見直し 5）
#[cfg(unix)]
#[test]
fn b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let (tx, _rx) = std::sync::mpsc::channel();
    let up = b626r3_spawn_upstream(tx, Arc::new(Mutex::new(Vec::new())));
    let (veil, ports) = b626r3_spawn_veil(dir.path(), &cert, &key, up, false);
    let mut failures = Vec::new();
    for (kind, garbage) in b626_broken_records() {
        let (mut s, _, mut tcp) = b626r3_connect(ports.tls, true);
        // 接続の終わりで区切る応答（veil から閉じる）
        if let Err(e) = s
            .write_all(b"GET /r/cd/g HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .and_then(|()| s.flush())
        {
            failures.push(format!("{kind}: write failed: {e}"));
            continue;
        }
        let mut raw = Vec::new();
        let end = b600_read_to_eof(&mut *s, &mut raw);
        if b599_statuses(&raw) != [200] || end.is_err() {
            failures.push(format!(
                "{kind}: expected the close-delimited answer and close_notify, got {:?} ({end:?})",
                String::from_utf8_lossy(&raw)
            ));
            continue;
        }
        // veil は送信側を閉じて読み捨てている（無通信の上限 200ms の内に送る）。閉じずに壊れたバイトを送る
        if let Err(e) = tcp.write_all(&garbage) {
            failures.push(format!("{kind}: writing the garbage failed: {e}"));
        }
        // 閉じずに待つ（その間に veil は壊れたバイトを読み、読み捨ての無通信の上限で閉じる）。壊れたバイトが読み捨てに
        // 届いたこと: 読み捨てが読み切って閉じれば読んでいないバイトは残らず、RST は届かない（B-626 の見直し 5。書くのが
        // 遅れて veil が閉じた後に届くと、RST が届いて落ちる。以前はそのときも黙って通った）。その後で閉じる
        std::thread::sleep(B626R3_HOLD);
        if let Err(e) = b626r3_not_reset(&tcp) {
            failures.push(format!("{kind}: {e}"));
        }
        drop(s);
        drop(tcp);
        // 同じワーカーが次の接続に答える
        let (mut s, _, _tcp) = b626r3_connect(ports.tls, true);
        let mut raw = Vec::new();
        let end = s
            .write_all(b"GET /r/cd/next HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .and_then(|()| s.flush())
            .map_err(|e| e.to_string())
            .and_then(|()| b600_read_to_eof(&mut *s, &mut raw));
        if b599_statuses(&raw) != [200] || end.is_err() {
            failures.push(format!(
                "{kind}: the next connection was not answered: {:?} ({end:?})",
                String::from_utf8_lossy(&raw)
            ));
        }
    }
    let log = veil.log();
    if log.contains("panicked") {
        failures.push("a task panicked".to_string());
    }
    if !failures.is_empty() {
        failures.push(log);
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// B-687 の試験で、壊れたバイトを書いた後、クライアントが閉じずに待つ長さ。HTTP/2 の GOAWAY の後の読み捨ての上限
/// （500ms）より長く（その間に veil が閉じる）
#[cfg(all(unix, feature = "http2"))]
const B687_HOLD: Duration = Duration::from_millis(800);

/// B-687 の試験の veil（TLS は rustls、`threads = 1`、どのパスにも 200）
#[cfg(all(unix, feature = "http2"))]
fn b687_spawn_veil(dir: &Path) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    (spawn_config(dir, ports, &config), ports)
}

/// 受け取った HTTP/2 のバイト列の最後のフレームが GOAWAY なら、その誤りの番号
#[cfg(all(unix, feature = "http2"))]
fn b687_last_goaway(raw: &[u8]) -> Option<u32> {
    let mut at = 0;
    let mut last = None;
    while at + 9 <= raw.len() {
        let len = u32::from_be_bytes([0, raw[at], raw[at + 1], raw[at + 2]]) as usize;
        let payload = raw.get(at + 9..at + 9 + len)?;
        last = (raw[at + 3] == 7 && len >= 8)
            .then(|| u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]));
        at += 9 + len;
    }
    last
}

/// TLS（ALPN `h2`）の接続で veil が GOAWAY と close_notify を送った後に、クライアントが閉じずに壊れたレコードを送っても、
/// 接続のタスクは panic せず、同じワーカー（`threads = 1`）が次の接続に答える（B-687: GOAWAY の後の読み捨てが受信を rustls へ
/// 渡していた。HTTP/1.1 の [`b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down`] と同じ形）。GOAWAY は不正な
/// プリフェースで出させる。release ビルドでは修正の無い木でも panic しない（`debug_assert!`）。
///
/// 壊れたバイトが読み捨てに届いたことは、閉じずに待った後に RST が届いていないことで見る。読み捨ては GOAWAY から 500ms で
/// 終わるので、プリフェースを書く前から壊れたバイトを書き終えるまでがそれに近ければ（混んだ機械）、その接続では判定せずに
/// やり直す
#[cfg(all(unix, feature = "http2"))]
#[test]
fn b687_h2_garbage_after_an_invalid_preface_goaway_does_not_panic() {
    const TOO_LATE: Duration = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let (veil, ports) = b687_spawn_veil(dir.path());
    let mut failures = Vec::new();
    for (kind, garbage) in b626_broken_records() {
        let mut judged = false;
        for _ in 0..10 {
            let (mut s, _, mut tcp) = b626r3_connect_alpn(ports.tls, true, b"h2");
            // ハンドシェイクを済ませてから時間を測る（空の書き込みがハンドシェイクを進める）
            s.flush().unwrap();
            let start = std::time::Instant::now();
            s.write_all(b"INVALID CONNECTION PREFACE\r\n\r\n")
                .and_then(|()| s.flush())
                .unwrap();
            let mut raw = Vec::new();
            let end = b600_read_to_eof(&mut *s, &mut raw);
            // PROTOCOL_ERROR の GOAWAY と close_notify（close_notify の無い EOF は誤りになる）
            if b687_last_goaway(&raw) != Some(1) || end.is_err() {
                failures.push(format!(
                    "{kind}: expected GOAWAY(PROTOCOL_ERROR) and close_notify, got {raw:?} ({end:?})"
                ));
                break;
            }
            let wrote = tcp.write_all(&garbage);
            if start.elapsed() >= TOO_LATE {
                continue;
            }
            judged = true;
            if let Err(e) = wrote {
                failures.push(format!("{kind}: writing the garbage failed: {e}"));
            }
            std::thread::sleep(B687_HOLD);
            if let Err(e) = b626r3_not_reset(&tcp) {
                failures.push(format!("{kind}: {e}"));
            }
            break;
        }
        if !judged && failures.is_empty() {
            failures.push(format!("{kind}: this machine was too slow to judge"));
        }
        // 同じワーカーが次の接続に答える
        let r = fetch(Proto::H2Tls, ports, "GET", "/next", &[], b"");
        if r.status != 200 {
            failures.push(format!("{kind}: the next connection got {}", r.status));
        }
    }
    let log = veil.log();
    if log.contains("panicked") {
        failures.push("a task panicked".to_string());
    }
    if !failures.is_empty() {
        failures.push(log);
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// [`b687_h2_garbage_after_an_idle_goaway_does_not_panic`] の 1 回: 2 本の接続（次の要求を待つ）を張った veil に SIGTERM を送り、
/// それぞれの GOAWAY の後に別々の壊れたレコードを送る。panic・終了コード・GOAWAY の誤りは `Err`。戻り値は、壊れたレコードが
/// 2 本とも読み捨てに届いたか（書き込みが断られた・待つ間に RST が届いたなら、veil が閉じた後に届いた）
#[cfg(all(unix, feature = "http2"))]
fn b687_idle_goaway_round() -> Result<bool, Vec<String>> {
    let dir = tempfile::tempdir().unwrap();
    let (mut veil, ports) = b687_spawn_veil(dir.path());
    let mut failures = Vec::new();
    let mut conns = Vec::new();
    for (kind, garbage) in b626_broken_records() {
        let (mut s, _, tcp) = b626r3_connect_alpn(ports.tls, true, b"h2");
        // プリフェースと空の SETTINGS。veil の SETTINGS の ACK（veil がこちらの SETTINGS を処理した）まで読む
        s.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
            .and_then(|()| s.flush())
            .unwrap();
        const SETTINGS_ACK: [u8; 9] = [0, 0, 0, 4, 1, 0, 0, 0, 0];
        let mut raw = Vec::new();
        let mut tmp = [0u8; 4096];
        while !raw.ends_with(&SETTINGS_ACK) {
            let n = s.read(&mut tmp).unwrap();
            assert!(
                n > 0,
                "closed before the SETTINGS ACK: {raw:?}\n{}",
                veil.log()
            );
            raw.extend_from_slice(&tmp[..n]);
        }
        // 受理の待ちの区切り（1 秒）の後で満了するので、読み取りの期限を延ばす
        tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        conns.push((kind, garbage, s, tcp));
    }
    unsafe {
        libc::kill(veil.pid(), libc::SIGTERM);
    }
    let mut delivered = true;
    for (kind, garbage, s, tcp) in &mut conns {
        let mut raw = Vec::new();
        let end = b600_read_to_eof(&mut **s, &mut raw);
        if b687_last_goaway(&raw) != Some(0) || end.is_err() {
            failures.push(format!(
                "{kind}: expected GOAWAY(NO_ERROR) and close_notify, got {raw:?} ({end:?})"
            ));
        }
        delivered &= tcp.write_all(garbage).is_ok();
    }
    std::thread::sleep(B687_HOLD);
    delivered &= conns.iter().all(|c| b626r3_not_reset(&c.3).is_ok());
    let status = veil.wait_exit(Duration::from_secs(15));
    if !status.is_some_and(|s| s.success()) {
        failures.push(format!(
            "veil did not exit cleanly after SIGTERM: {status:?}"
        ));
    }
    let log = veil.log();
    if log.contains("panicked") {
        failures.push("a task panicked".to_string());
    }
    if failures.is_empty() {
        return Ok(delivered);
    }
    failures.push(log);
    Err(failures)
}

/// [`b687_h2_garbage_after_an_invalid_preface_goaway_does_not_panic`] の、次の要求を待つ接続を閉じる GOAWAY（NO_ERROR）の経路。
/// アイドルタイムアウト（60 秒の定数）の満了と graceful shutdown は同じ待ち（`timeout_idle`）の満了で同じ GOAWAY を送るので、
/// SIGTERM で満了させる（B-687）。veil のログに panic が無く、猶予の期限を待たずに終了コード 0 で終わること。
///
/// RST は合否にしない: GOAWAY の時刻は SIGTERM から最大 1 秒ほど揺れて試験から分からず、混んだ機械では壊れたレコードを書く前に
/// 500ms の読み捨てが終わり得る。そのときは何も確かめていないので、veil を起動し直してやり直す
#[cfg(all(unix, feature = "http2"))]
#[test]
fn b687_h2_garbage_after_an_idle_goaway_does_not_panic() {
    const ROUNDS: usize = 5;
    for round in 1..=ROUNDS {
        match b687_idle_goaway_round() {
            Ok(true) => return,
            Ok(false) => eprintln!("round {round}: the garbage arrived after veil had closed"),
            Err(failures) => panic!("round {round}: {failures:#?}"),
        }
    }
    panic!("the garbage never arrived while veil was draining ({ROUNDS} rounds)");
}

/// 本文を溜めるルートのディスクへ溢れた上流の応答（`disk_buffer_path`）のファイルは、本文を送らずに捨てる経路でも消える
/// （B-628 の見直し: 以前は送る・書けなかった経路だけが消し、Proxy-Wasm が応答ヘッダの段でローカル応答に置き換えた場合と、
/// stale-if-error で保存した応答を返した場合〈上流の 502〉はファイルが残った。今はファイルの持ち主を 1 つにして、落とすと
/// 消す）。`max_memory_buffer = 1024` で 4096 バイトの本文を溢れさせ、両方の経路を通してから、退避先に `.buf` が残らないこと
/// （消すのは FS のプールで待たないので、5 秒まで待つ）。退避先に作られたディレクトリで、溢れたことも見る
#[cfg(all(feature = "wasm", feature = "cache"))]
#[test]
fn b628_h1_spilled_response_file_is_removed_when_the_body_is_not_sent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let wat = dir.path().join("deny.wat");
    std::fs::write(&wat, B628_DENY_ON_RESPONSE).unwrap();
    let spill = dir.path().join("spill");
    std::fs::create_dir_all(&spill).unwrap();
    let ports = Ports::alloc();
    let failing = Arc::new(AtomicBool::new(false));
    let failing_up = failing.clone();
    // 上流が受けるパスはルートの接頭辞を外したもの
    let (up, _seen) = spawn_recording_upstream(move |head| {
        if head.contains("/big HTTP/1.1") {
            (200, "X-Deny: 1\r\n".to_string(), vec![b'u'; 4096])
        } else if failing_up.load(Ordering::SeqCst) {
            (502, String::new(), vec![b'e'; 4096])
        } else {
            (
                200,
                "Cache-Control: max-age=1\r\n".to_string(),
                b"fresh".to_vec(),
            )
        }
    });
    let buffering = format!(
        "[route.buffering]\nmode = \"full\"\nmax_memory_buffer = 1024\ndisk_buffer_path = \"{}\"\n",
        tp(&spill)
    );
    let config = format!(
        r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "deny"
path = "{wat}"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_response_headers_read = true

[[route]]
modules = ["deny"]
[route.conditions]
path = "/w/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
{buffering}
[[route]]
[route.conditions]
path = "/e/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.cache]
enabled = true
methods = ["GET"]
cacheable_statuses = [200]
stale_if_error = true
{buffering}"#,
        listeners = listeners_toml(ports, &cert, &key),
        wat = tp(&wat),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    // 1. Proxy-Wasm のローカル応答（溢れた本文は送らない）
    let denied = http1_get(ports.clear, "/w/big").unwrap();
    assert_eq!(denied.status, 403, "{}", veil.log());
    // 2. stale-if-error: 保存して期限を切らし、上流の 502（溢れる本文）の代わりに保存した応答を返す
    let fresh = http1_get(ports.clear, "/e/sie").unwrap();
    assert_eq!(
        (fresh.status, fresh.text()),
        (200, "fresh".to_string()),
        "{}",
        veil.log()
    );
    std::thread::sleep(Duration::from_millis(1300));
    failing.store(true, Ordering::SeqCst);
    let stale = http1_get(ports.clear, "/e/sie").unwrap();
    assert_eq!(
        (stale.status, stale.header("x-cache"), stale.text()),
        (200, Some("STALE"), "fresh".to_string()),
        "{}",
        veil.log()
    );
    // 退避先のファイル（`<spill>/xx/yy/*.buf`）とディレクトリ
    let walk = || {
        let (mut dirs, mut files) = (0, Vec::new());
        let mut stack = vec![spill.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs += 1;
                    stack.push(p);
                } else {
                    files.push(p);
                }
            }
        }
        (dirs, files)
    };
    let removed = wait_until(Duration::from_secs(5), || walk().1.is_empty());
    let (dirs, files) = walk();
    assert!(dirs > 0, "nothing was spilled to disk\n{}", veil.log());
    assert!(
        removed,
        "spill files were left behind: {files:?}\n{}",
        veil.log()
    );
}

/// B-632: HTTP/1.1 の本文が `client_body_timeout_secs` の間届かなかった要求に返す 408 は、送られてくる本文を
/// 読み捨ててから閉じる（以前は未読のまま閉じ、クライアントが送り続けていると RST になって 408 が届かなかった）。
/// 平文の上流（圧縮の経路）・TLS の上流・`buffering = "full"` の 3 つの経路（HTTPS のクライアント。どのルートでもこの経路を
/// 通る。平文のクライアントの `Content-Length` の本文は、Linux で平文の上流〈`/s`〉へ送ると splice の経路で、ここを通らない）。
/// クライアントは本文の一部を送って止まり（期限は届かなくなってからの 1 秒。B-707: 以前は本文の全体の期限で、送り続けて
/// いても 1 秒で 408 だった）、408 を読んだらすぐに送るのを再開して少しずつ送り続け、送り終えてから接続の終わりまで読む。
///
/// クライアントが止まってから 408 が書かれるので、そのとき veil の受信の列は空で、読み捨てずに閉じても FIN で終わる
/// （RST は再開した書き込みにだけ返る）。そこで（W17a の 6 段目）408 の後の書き込みが失敗したら落とし（読み捨てがあれば
/// veil は書き込みを全部読むので失敗しない）、Unix では EOF の後に閉じずに待ってソケットのエラー（RST）が無いことも見る
/// （B-686 と同じ。FIN の後の RST は読み取りに現れない）。
///
/// 時間への依存（B-626 の見直し）: 408 の後の読み捨ては、無通信が 200ms 続くと終わる。クライアントの書き込みの間が
/// それに近く空くと（詰まった機械）、veil は読み捨てを終えて閉じた後に次の書き込みを受けたかもしれず、読み捨てを試して
/// いない。その場合は閉じ方を判定せず、間を印字する
#[test]
fn b632_h1_body_timeout_408_is_delivered_while_the_body_is_sent() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let respond = |_: &str| (200, String::new(), b"ok".to_vec());
    let (up, seen) = spawn_recording_upstream(respond);
    let (tls_up, tls_seen, ca) = spawn_recording_tls_upstream(dir.path(), respond);
    let timeout = "[route.security]\nclient_body_timeout_secs = 1\n";
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
{timeout}
[[route]]
[route.conditions]
path = "/t/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"
{timeout}
[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.buffering]
mode = "full"
{timeout}"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let mut failures = Vec::new();
    for (what, path) in [
        ("plain upstream", "/s/x"),
        ("TLS upstream", "/t/x"),
        ("buffered", "/f/x"),
    ] {
        #[cfg(unix)]
        let (mut s, _, tcp) = b626r3_connect(ports.tls, true);
        #[cfg(not(unix))]
        let mut s = b600_connect(ports.tls, true);
        s.write_all(
            format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1048576\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
        s.write_all(&[b'p'; 512]).unwrap();
        s.flush().unwrap();
        // 止まった本文に 408（1 秒）が返るまで読む
        let mut raw = Vec::new();
        let answered = b600_read_until(&mut *s, &mut raw, |r| {
            r.windows(4).any(|w| w == b"\r\n\r\n")
        });
        // 408 の後、veil の読み捨ての上限（全体 2 秒）より前まで送り続ける。書き込みの間隔の最大を測る: 読み捨ての
        // 無通信の上限（200ms）に近い間が空くと、veil は読み捨てを終えて閉じた後に次を受けたかもしれない（読み捨てを試して
        // いない。そのときは書き込みの失敗・RST を誤りにしない）
        let started = std::time::Instant::now();
        let mut last = started;
        let mut widest = Duration::ZERO;
        let mut write_failed = None;
        while answered.is_ok() && started.elapsed() < Duration::from_millis(800) {
            widest = widest.max(last.elapsed());
            if let Err(e) = s.write_all(&[b'p'; 512]).and_then(|()| s.flush()) {
                write_failed = Some(e.to_string());
                break;
            }
            last = std::time::Instant::now();
            std::thread::sleep(Duration::from_millis(50));
        }
        let exercised = widest < B600_LATE_GAP;
        if !exercised {
            eprintln!("{what}: the client paused {widest:?} between writes; the drain may not have been exercised");
        }
        let closed = answered.and_then(|()| b600_read_to_eof(&mut *s, &mut raw));
        let statuses = b599_statuses(&raw);
        if closed.is_err() || statuses != [408u16] {
            failures.push(format!(
                "{what}: expected one 408 and a clean close ({closed:?}): {:?}",
                String::from_utf8_lossy(&raw)
            ));
            continue;
        }
        // 読み捨てがあれば veil は 408 の後の書き込みを全部読む（読み捨てずに閉じると、再開した書き込みに RST が返る）
        if let (Some(e), true) = (&write_failed, exercised) {
            failures.push(format!(
                "{what}: a write after the 408 failed (veil closed without draining the body): {e}"
            ));
            continue;
        }
        // 閉じずに待つ（veil が読み捨てずに閉じていれば、ここまでに RST が届いている）
        #[cfg(unix)]
        if exercised && write_failed.is_none() {
            std::thread::sleep(B626R3_HOLD);
            if let Err(e) = b626r3_not_reset(&tcp) {
                failures.push(format!("{what}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 408), 3, "{metrics}");
    // 上流は本文の終わりまで受けていない
    assert!(!seen.lock().unwrap().iter().any(|r| r.complete));
    assert!(!tls_seen.lock().unwrap().iter().any(|r| r.complete));
}

/// B-628 の試験の Proxy-Wasm モジュール: 上流の応答ヘッダに `x-deny` があれば、応答ヘッダの段で 403 のローカル応答に
/// 置き換える
#[cfg(feature = "wasm")]
const B628_DENY_ON_RESPONSE: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "denied")
  (data (i32.const 32) "x-deny")
  (global $bump (mut i32) (i32.const 4096))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (if (i32.eqz (call $get (i32.const 2) (i32.const 32) (i32.const 6) (i32.const 64) (i32.const 68)))
      (then
        (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 16) (i32.const 6)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))
    (i32.const 0))
)
"#;

/// B-628: `buffering = "adaptive"` で溜めない（閾値を超える）上流の応答を、Proxy-Wasm が応答ヘッダの段でローカル応答に
/// 置き換えたら、上流の接続をプールへ戻さない（本文を読んでいない。以前は戻していて、次の要求がその接続で本文の残りを
/// 応答として読み、502 になって新しい接続で送り直していた〈F-177〉。冪等でない要求は 502 のまま）。
///
/// TLS の上流で見る（平文の上流は、プールから取り出すときに 1ms 以上アイドルなら未読のデータのある接続を捨てる〈B-93〉
/// ので、すぐ次の要求が来たときにしか表に出ない。TLS は NewSessionTicket が残り得るので未読のデータで捨てない）。
/// 送り直しは `veil_retry_total` に載る。修正の後は載らない
#[cfg(feature = "wasm")]
#[test]
fn b628_h1_wasm_local_response_on_a_streamed_answer_does_not_pool_the_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let wat = dir.path().join("deny.wat");
    std::fs::write(&wat, B628_DENY_ON_RESPONSE).unwrap();
    let ports = Ports::alloc();
    // /w/big: 32 MiB（ソケットの buffer に収まらない）の本文と `x-deny`。/w/small: 溜める小さな応答
    let (tls_up, seen, ca) = spawn_recording_tls_upstream(dir.path(), |head| {
        // 上流が受けるパスはルートの接頭辞を外したもの
        if head.contains("/big HTTP/1.1") {
            (200, "X-Deny: 1\r\n".to_string(), vec![b'u'; 32 << 20])
        } else {
            (200, String::new(), b"small".to_vec())
        }
    });
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[wasm]
enabled = true

[[wasm.modules]]
name = "deny"
path = "{wat}"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_response_headers_read = true

[[route]]
modules = ["deny"]
[route.conditions]
path = "/w/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"
[route.buffering]
mode = "adaptive"
adaptive_threshold = 1024
"#,
        listeners = listeners_toml(ports, &cert, &key),
        wat = tp(&wat),
        ca = tp(&ca),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    // debug ビルドの veil は Wasm のコンパイルに時間がかかる
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let denied = http1_get(ports.clear, "/w/big").unwrap();
    assert_eq!(denied.status, 403, "{}", veil.log());
    // 同じワーカー（threads = 1）の次の要求は、上流の新しい接続で答える
    let next = http1_get(ports.clear, "/w/small").unwrap();
    assert_eq!(
        (next.status, next.text()),
        (200, "small".to_string()),
        "{}",
        veil.log()
    );
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    let retried: Vec<_> = metrics
        .lines()
        .filter(|l| l.starts_with("veil_retry_total{") && !l.ends_with(" 0"))
        .collect();
    assert!(
        retried.is_empty(),
        "the next request was sent on the connection with the unread body first: {retried:?}"
    );
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.head.contains("/small HTTP/1.1"))
            .count(),
        1
    );
}

/// B-586: HTTP/2 の本文が HEADERS の後から届く要求で、`content-length` の無い本文が中継の途中で
/// `max_request_body_size` を超えてメインループが 413 を返した要求は、アクセスログと `veil_proxy_http_requests_total`
/// に 413 で 1 回ずつ載る（method・path も。以前は要求のタスクが状態 0 で終わり、記録しなかった）。平文（h2c）と TLS。
///
/// 要求の本文の大きさ（`req_body_size`）は、上限の内の始めの断片（600 バイト）。要求のタスクが数えるのはチャネルから
/// 受け取った分で、メインループが上限を超えた断片で 413 を返してストリームを除いた（チャネルの送信端を落とした）後も、
/// チャネルに積まれていた分は受け取る（`stream_channel` は送信端が閉じても列の残りを渡す）。始めの断片がチャネルに
/// 積まれるのは、メインループがそれを処理した後の周回の始めの `drive_h2_streams`（読み込みバッファの残りを処理し終えて
/// から次を読むまでの間に必ず通る）。[`b554_h2_send`] は始めの断片の後に PING の往復を待ってから次の断片を書く
/// （[`h2_processed_so_far`]）ので、次の断片は始めの断片より後の読み取りで届き、その処理の前に始めの断片はチャネルに
/// 積まれている。だから 600 に決まる（B-626 の見直し 5 の 7）。以前の補助は 50ms 待つだけで、混んだ機械（NetBSD の
/// ゲスト）では 2 つの断片が 1 回の読み取りで届き、始めの断片を列に積んだまま次の断片で上限を超えてストリームを除いた
/// ので、タスクは何も受け取らず 0 を記録した（この試験はその値を見ていなかった）
#[test]
fn b586_h2_midstream_413_is_logged_once() {
    for tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let access_log = dir.path().join("access.log");
        let ports = Ports::alloc();
        let (up, _seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let config = format!(
            "{}\n[access_log]\nenabled = true\nformat = \"json\"\nfile_path = \"{}\"\n\
             flush_interval_ms = 100\n",
            b554_config(ports, &cert, &key, up),
            tp(&access_log),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        let port = if tls { ports.tls } else { ports.clear };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let path = "/lim/b586-over";
        let r = rt.block_on(async {
            let (mut client, mut ping) = h2_connect_with_ping(tls, port).await?;
            // 長さを宣言せず、上限の 6 割ずつ 2 回（2 回目で上限を超える。本文の終わりは送らない）
            let ua = [("user-agent".to_string(), "b586-agent".to_string())];
            let req = h2_request(tls, port, "POST", path, &ua);
            let piece = Bytes::from(vec![b'u'; B554_LIMIT * 6 / 10]);
            b554_h2_send(
                &mut client,
                &mut ping,
                req,
                &[piece.clone(), piece],
                false,
                path,
            )
            .await
        });
        let (status, body) = r.unwrap_or_else(|e| panic!("tls = {tls}: {e}\nlog:\n{}", veil.log()));
        assert_eq!(
            (status, String::from_utf8_lossy(&body).into_owned()),
            (413, "Request Entity Too Large".to_string()),
            "tls = {tls}; log:\n{}",
            veil.log()
        );
        let lines_for = || -> Vec<String> {
            let needle = format!("\"path\":\"{path}\"");
            std::fs::read_to_string(&access_log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains(&needle))
                .map(str::to_string)
                .collect()
        };
        assert!(
            wait_until(Duration::from_secs(5), || lines_for().len() == 1),
            "tls = {tls}: {:?}\nlog:\n{}",
            lines_for(),
            veil.log()
        );
        let line = &lines_for()[0];
        // 状態・大きさは値で見る（`"resp_body_size":24` を含むかでは 240 等も通る。B-643）。要求の本文は上限を超える前に
        // 受けた 1 つ目の断片（上限の 6 割）
        // （2 つの断片が別々の読み取りで届くことは `b554_h2_send` の関門が決める。同じ読み取りに入ると 0 になる。B-626 の見直し 5）
        assert_access_log_sizes(
            line,
            413,
            (B554_LIMIT * 6 / 10) as u64,
            24,
            &format!("tls = {tls}"),
        );
        assert!(
            line.contains("\"method\":\"POST\"") && line.contains("\"user_agent\":\"b586-agent\""),
            "tls = {tls}: {line}"
        );
        let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        assert_eq!(
            requests_with_status(&metrics, 413),
            1,
            "tls = {tls}\n{metrics}"
        );
        // 1 回だけ: 少し待っても 2 行目は出ない
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(lines_for().len(), 1, "tls = {tls}: {:?}", lines_for());
    }
}

/// B-588 の試験の設定: `/s/*` は本文の上限 [`B554_LIMIT`] の `upstream` への Proxy のルート、`/down/*` は誰も待ち受けて
/// いない `down` への Proxy のルート（つなげずに 502）。`access_log` が `Some` ならアクセスログを JSON で書く
#[cfg(feature = "http3")]
fn b588_config(
    ports: Ports,
    (cert, key): (&Path, &Path),
    (upstream, down): (u16, u16),
    access_log: Option<&Path>,
) -> String {
    let access_log = access_log.map_or(String::new(), |p| {
        format!(
            "[access_log]\nenabled = true\nformat = \"json\"\nfile_path = \"{}\"\nflush_interval_ms = 100\n",
            tp(p)
        )
    });
    format!(
        r#"{listeners}
[prometheus]
enabled = true

{access_log}
[[route]]
[route.conditions]
path = "/s/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{upstream}/"
[route.security]
max_request_body_size = {B554_LIMIT}

[[route]]
[route.conditions]
path = "/down/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{down}/"
"#,
        listeners = listeners_toml(ports, cert, key),
    )
}

/// B-588 の試験の HTTP/3 の要求 1 つ: HEADERS の後に `pieces` を 50ms ずつ空けて送り、`finish` なら本文の終わりも送ってから、
/// 応答の (ステータス, 本文) を読む（本文の上限を超えた後の本文は送れないことがあるので、送れなくても応答を読む）
#[cfg(feature = "http3")]
async fn b588_h3_send(
    send: &mut h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    req: http::Request<()>,
    pieces: &[Bytes],
    finish: bool,
) -> Result<(u16, Vec<u8>), String> {
    let mut s = send.send_request(req).await.map_err(|e| e.to_string())?;
    for (i, p) in pieces.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = s.send_data(p.clone()).await;
    }
    if finish {
        s.finish().await.map_err(|e| e.to_string())?;
    }
    let resp = tokio::time::timeout(Duration::from_secs(10), s.recv_response())
        .await
        .map_err(|_| "no response".to_string())?
        .map_err(|e| e.to_string())?;
    let mut body = Vec::new();
    while let Some(mut chunk) = s.recv_data().await.map_err(|e| e.to_string())? {
        let n = chunk.remaining();
        body.extend_from_slice(&chunk.copy_to_bytes(n));
    }
    Ok((resp.status().as_u16(), body))
}

/// B-588: HTTP/3 の本文を待たずに中継する Proxy の要求（Proxy-Wasm の無いルートの既定の経路）は、アクセスログと
/// `veil_proxy_http_requests_total` に 1 回ずつ載る。上流の応答（GET・POST の 200）、上流へつなげない 502、宣言の無い本文が
/// 中継の途中で `max_request_body_size` を超えてメインループが返す 413 のどれも、ステータスはクライアントが受けたもの。
/// 以前はこの経路の要求を、成功の応答も含めて記録しなかった。アクセスログを無効にしてもメトリクスは数える
#[cfg(feature = "http3")]
#[test]
fn b588_h3_streamed_requests_are_logged_once() {
    for with_access_log in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let access_log = dir.path().join("access.log");
        let ports = Ports::alloc();
        let (up, _seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
        let down = free_port();
        let config = b588_config(
            ports,
            (&cert, &key),
            (up, down),
            with_access_log.then_some(access_log.as_path()),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let port = ports.tls;
        let ua = [("user-agent", "b588-agent")];
        let got = rt.block_on(async {
            let (_endpoint, mut send) = h3_connect(port).await?;
            let mut out: Vec<(&str, u16, String)> = Vec::new();
            let mut push = |path, r: (u16, Vec<u8>)| {
                out.push((path, r.0, String::from_utf8_lossy(&r.1).into_owned()));
            };
            // 1. GET
            let req = h3_request(port, "GET", "/s/get", &ua);
            push("/s/get", b588_h3_send(&mut send, req, &[], true).await?);
            // 2. POST（本文 7 バイト）
            let req = h3_request(port, "POST", "/s/post", &ua);
            let body = Bytes::from_static(b"payload");
            push(
                "/s/post",
                b588_h3_send(&mut send, req, &[body], true).await?,
            );
            // 3. 上流へつなげない
            let req = h3_request(port, "GET", "/down/x", &ua);
            push("/down/x", b588_h3_send(&mut send, req, &[], true).await?);
            // 4. 長さを宣言せず、上限の 6 割ずつ 2 回（2 回目で上限を超える。本文の終わりは送らない）
            let req = h3_request(port, "POST", "/s/over", &ua);
            let piece = Bytes::from(vec![b'u'; B554_LIMIT * 6 / 10]);
            push(
                "/s/over",
                b588_h3_send(&mut send, req, &[piece.clone(), piece], false).await?,
            );
            Ok::<_, String>(out)
        });
        let got = got.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
        let want = vec![
            ("/s/get", 200, "ok".to_string()),
            ("/s/post", 200, "ok".to_string()),
            ("/down/x", 502, "Bad Gateway".to_string()),
            ("/s/over", 413, "Payload Too Large".to_string()),
        ];
        assert_eq!(
            got,
            want,
            "access log = {with_access_log}; log:\n{}",
            veil.log()
        );
        if with_access_log {
            let lines_for = |path: &str| -> Vec<String> {
                let needle = format!("\"path\":\"{path}\"");
                std::fs::read_to_string(&access_log)
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| l.contains(&needle))
                    .map(str::to_string)
                    .collect()
            };
            // (パス, method, ステータス, 要求の本文の大きさ, 応答の本文の大きさ)。上限を超えた要求の本文の大きさは、
            // 受け取った分（上限を超えた断片を読んだところまで。届き方で変わるので下で範囲を見る）
            let expect = [
                ("/s/get", "GET", 200, Some(0), 2),
                ("/s/post", "POST", 200, Some(7), 2),
                ("/down/x", "GET", 502, Some(0), 11),
                ("/s/over", "POST", 413, None, 17),
            ];
            for (path, method, status, req_size, resp_size) in expect {
                assert!(
                    wait_until(Duration::from_secs(5), || lines_for(path).len() == 1),
                    "{path}: {:?}\nlog:\n{}",
                    lines_for(path),
                    veil.log()
                );
                let line = &lines_for(path)[0];
                for field in [
                    format!("\"method\":\"{method}\""),
                    "\"user_agent\":\"b588-agent\"".to_string(),
                ] {
                    assert!(line.contains(&field), "{path}: {field} not in {line}");
                }
                // 数は読んで比べる（前方一致では `:2` が `:20` にも合う。B-619）
                assert_eq!(
                    (
                        access_log_u64(line, "status"),
                        access_log_u64(line, "resp_body_size")
                    ),
                    (Some(status), Some(resp_size)),
                    "{path}: {line}"
                );
                let got_req = access_log_u64(line, "req_body_size")
                    .unwrap_or_else(|| panic!("{path}: no req_body_size in {line}"));
                match req_size {
                    Some(n) => assert_eq!(got_req, n, "{path}: {line}"),
                    None => assert!(
                        got_req > B554_LIMIT as u64 && got_req <= (B554_LIMIT / 10 * 12) as u64,
                        "{path}: {line}"
                    ),
                }
            }
            // 1 回だけ: 少し待っても 2 行目は出ない
            std::thread::sleep(Duration::from_millis(300));
            for (path, ..) in expect {
                assert_eq!(lines_for(path).len(), 1, "{path}: {:?}", lines_for(path));
            }
        } else {
            // 記録は応答の終わりを送るときに済んでいる（クライアントが終わりを受ける前）。間を空けて確かめる
            std::thread::sleep(Duration::from_millis(300));
        }
        let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        for (status, n) in [(200, 2), (502, 1), (413, 1)] {
            assert_eq!(
                requests_with_status(&metrics, status),
                n,
                "access log = {with_access_log}, status {status}\n{metrics}\nlog:\n{}",
                veil.log()
            );
        }
    }
}

/// B-589 の試験の上流（h2c）: 要求を受けたらすぐに 200 の見出しと本文 `hello` を送り、要求の本文の終わり（またはリセット）まで
/// 応答を閉じずに待つ（長くても 10 秒）
fn b589_spawn_head_first_h2c_upstream() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut incoming = tokio_incoming_until_test_end(l);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(tcp) = incoming.recv().await {
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        tokio::spawn(async move {
                            let resp = http::Response::builder().status(200).body(()).unwrap();
                            let Ok(mut send) = respond.send_response(resp, false) else {
                                return;
                            };
                            let _ = send.send_data(Bytes::from_static(b"hello"), false);
                            let mut body = req.into_body();
                            let _ = tokio::time::timeout(Duration::from_secs(10), async {
                                while let Some(Ok(c)) = body.data().await {
                                    let _ = body.flow_control().release_capacity(c.len());
                                }
                            })
                            .await;
                            let _ = send.send_data(Bytes::new(), true);
                        });
                    }
                });
            }
        });
    });
    port
}

/// B-589: 応答の見出しを受けた後でクライアントがストリームをリセットした要求は、送ったステータスとそこまでの本文の大きさで
/// アクセスログと `veil_proxy_http_requests_total` に 1 回ずつ載る（HTTP/1.1 と同じ）。HTTP/2（h2c・TLS）と HTTP/3 で、
/// h2c の上流が見出しと `hello` をすぐに返し、クライアントは要求の本文を送っている途中で応答の見出しと `hello` を読んでから
/// リセットする。以前の HTTP/2 は、本文が切れたのを見た要求のタスクが状態 0 で終わって記録しなかった（HTTP/3 は B-588 の
/// 前は、この経路の要求を何も記録しなかった）
#[test]
fn b589_reset_after_head_is_logged_once() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let up = b589_spawn_head_first_h2c_upstream();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{al}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
use_h2c = true
"#,
        listeners = listeners_toml(ports, &cert, &key),
        al = tp(&access_log),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut paths: Vec<String> = Vec::new();
    for tls in [false, true] {
        let path = format!("/r/b589-h2-tls-{tls}");
        let port = if tls { ports.tls } else { ports.clear };
        let r: Result<(u16, Vec<u8>), String> = rt.block_on(async {
            let mut client = h2_connect(tls, port).await?;
            let ua = [("user-agent".to_string(), "b589-agent".to_string())];
            let req = h2_request(tls, port, "POST", &path, &ua);
            let (resp, mut send) = client.send_request(req, false).map_err(|e| e.to_string())?;
            send.send_data(Bytes::from_static(b"part"), false)
                .map_err(|e| e.to_string())?;
            let resp = tokio::time::timeout(Duration::from_secs(10), resp)
                .await
                .map_err(|_| "no response".to_string())?
                .map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let mut body = resp.into_body();
            let first = tokio::time::timeout(Duration::from_secs(10), body.data())
                .await
                .map_err(|_| "no body".to_string())?
                .ok_or("no body")?
                .map_err(|e| e.to_string())?;
            send.send_reset(h2::Reason::CANCEL);
            // 接続は閉じずに待つ（接続ごと閉じた場合と区別する）
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok((status, first.to_vec()))
        });
        let got = r.unwrap_or_else(|e| panic!("tls = {tls}: {e}\nlog:\n{}", veil.log()));
        assert_eq!(got, (200, b"hello".to_vec()), "tls = {tls}");
        paths.push(path);
    }
    #[cfg(feature = "http3")]
    {
        let path = "/r/b589-h3".to_string();
        let r: Result<(u16, Vec<u8>), String> = rt.block_on(async {
            let (_endpoint, mut send) = h3_connect(ports.tls).await?;
            let req = h3_request(ports.tls, "POST", &path, &[("user-agent", "b589-agent")]);
            let mut s = send.send_request(req).await.map_err(|e| e.to_string())?;
            s.send_data(Bytes::from_static(b"part"))
                .await
                .map_err(|e| e.to_string())?;
            let resp = tokio::time::timeout(Duration::from_secs(10), s.recv_response())
                .await
                .map_err(|_| "no response".to_string())?
                .map_err(|e| e.to_string())?;
            let mut chunk = tokio::time::timeout(Duration::from_secs(10), s.recv_data())
                .await
                .map_err(|_| "no body".to_string())?
                .map_err(|e| e.to_string())?
                .ok_or("no body")?;
            let n = chunk.remaining();
            let first = chunk.copy_to_bytes(n).to_vec();
            // 要求の側を RESET_STREAM で切る（h3-quinn の `stop_sending` は受信の途中で呼ぶと panic する）
            s.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok((resp.status().as_u16(), first))
        });
        let got = r.unwrap_or_else(|e| panic!("h3: {e}\nlog:\n{}", veil.log()));
        assert_eq!(got, (200, b"hello".to_vec()), "h3");
        paths.push(path);
    }
    let lines_for = |path: &str| -> Vec<String> {
        let needle = format!("\"path\":\"{path}\"");
        std::fs::read_to_string(&access_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(str::to_string)
            .collect()
    };
    for path in &paths {
        assert!(
            wait_until(Duration::from_secs(5), || lines_for(path).len() == 1),
            "{path}: {:?}\nlog:\n{}",
            lines_for(path),
            veil.log()
        );
        let line = &lines_for(path)[0];
        assert!(
            line.contains("\"method\":\"POST\"") && line.contains("\"user_agent\":\"b589-agent\""),
            "{path}: {line}"
        );
        // 数は読んで比べる（B-619）
        assert_access_log_sizes(line, 200, 4, 5, path);
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(
        requests_with_status(&metrics, 200),
        paths.len() as u64,
        "{metrics}"
    );
    // 1 回だけ: 少し待っても 2 行目は出ない
    std::thread::sleep(Duration::from_millis(300));
    for path in &paths {
        assert_eq!(lines_for(path).len(), 1, "{path}: {:?}", lines_for(path));
    }
}

/// アクセスログの 1 行が (ステータス, 要求の本文の大きさ, 応答の本文の大きさ) を数として持つか（B-619）
fn assert_access_log_sizes(line: &str, status: u64, req: u64, resp: u64, ctx: &str) {
    assert_eq!(
        (
            access_log_u64(line, "status"),
            access_log_u64(line, "req_body_size"),
            access_log_u64(line, "resp_body_size"),
        ),
        (Some(status), Some(req), Some(resp)),
        "{ctx}: {line}"
    );
}

/// B-619 の試験の設定: `/r/*` は [`b589_spawn_head_first_h2c_upstream`] の `head_first`（h2c）、`/q/*` は本文の終わりまで
/// 応えない `recording`（HTTP/1.1）への Proxy のルート。アクセスログを JSON で `access_log` に書く
fn b619_config(
    ports: Ports,
    (cert, key): (&Path, &Path),
    (head_first, recording): (u16, u16),
    access_log: &Path,
) -> String {
    format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{al}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{head_first}/"
use_h2c = true

[[route]]
[route.conditions]
path = "/q/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{recording}/"
"#,
        listeners = listeners_toml(ports, cert, key),
        al = tp(access_log),
    )
}

/// B-619: HTTP/3 の本文を待たずに中継する要求で、応答の見出しを受けた後にクライアントが接続ごと閉じた（CONNECTION_CLOSE）
/// ものも、送ったステータスとそこまでの本文の大きさでアクセスログと `veil_proxy_http_requests_total` に 1 回ずつ載る
/// （接続の後始末の `Drop` が記録する。B-588）
///
/// 行が出るのは、veil が CONNECTION_CLOSE を受けたなら draining（3×PTO。PTO は測った RTT で伸びるので、混んだ機械では
/// 数秒になり得る）の後、受けなかったなら（クライアントは 1 回しか送らない）アイドルの期限の後。既定の期限（30 秒）では
/// 後者が待ちを越えるので、この試験だけ `[http3] max_idle_timeout` を短くして、どちらでも期限の内に 1 行だけ出ることを
/// 確かめる（FreeBSD の 4 vCPU のゲストで 167 本を並べた実行で、5 秒の待ちの内に行が出なかった。B-678）。要求の間は
/// クライアントの PING で接続を保つ（短い期限で要求の途中に閉じない）
#[cfg(feature = "http3")]
#[test]
fn b619_h3_connection_close_after_head_is_logged_once() {
    const IDLE: Duration = Duration::from_secs(5);
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let up = b589_spawn_head_first_h2c_upstream();
    let (rec, _seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    let config = b619_config(ports, (&cert, &key), (up, rec), &access_log);
    let http3 = "[http3]\nenabled = true\n";
    assert_eq!(config.matches(http3).count(), 1, "{config}");
    let config = config.replace(
        http3,
        &format!("{http3}max_idle_timeout = {}\n", IDLE.as_millis()),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let path = "/r/b619-close";
    type Closed = (u16, Vec<u8>, Duration, std::time::Instant);
    let r: Result<Closed, String> = rt.block_on(async {
        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(IDLE / 5));
        let (endpoint, conn, mut send) = h3_connect_raw(ports.tls, transport).await?;
        let req = h3_request(ports.tls, "POST", path, &[("user-agent", "b619-agent")]);
        let mut s = send.send_request(req).await.map_err(|e| e.to_string())?;
        s.send_data(Bytes::from_static(b"part"))
            .await
            .map_err(|e| e.to_string())?;
        let resp = tokio::time::timeout(Duration::from_secs(10), s.recv_response())
            .await
            .map_err(|_| "no response".to_string())?
            .map_err(|e| e.to_string())?;
        let mut chunk = tokio::time::timeout(Duration::from_secs(10), s.recv_data())
            .await
            .map_err(|_| "no body".to_string())?
            .map_err(|e| e.to_string())?
            .ok_or("no body")?;
        let n = chunk.remaining();
        let first = chunk.copy_to_bytes(n).to_vec();
        let rtt = conn.rtt();
        // ストリームは開いたまま、接続ごと閉じる
        endpoint.close(quinn::VarInt::from_u32(0), b"");
        let closed = std::time::Instant::now();
        endpoint.wait_idle().await;
        Ok((resp.status().as_u16(), first, rtt, closed))
    });
    let (status, first, rtt, closed) = r.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
    assert_eq!((status, first), (200, b"hello".to_vec()));
    // 上限: アイドルの期限・draining の遅い方にアクセスログの書き出しの間隔を足しても十分に余る長さ（出た所で待ちは終わる）
    assert!(
        wait_until(Duration::from_secs(30), || !access_log_lines(
            &access_log,
            path
        )
        .is_empty()),
        "{:?} (client rtt {rtt:?})\nlog:\n{}",
        access_log_lines(&access_log, path),
        veil.log()
    );
    // 閉じてから行が出るまで（アイドルの期限に近ければ veil は CONNECTION_CLOSE を受けていない。`--nocapture` で見る）
    eprintln!(
        "b619 close: line after {:?} (idle timeout {IDLE:?}, client rtt {rtt:?})",
        closed.elapsed()
    );
    let line = &access_log_lines(&access_log, path)[0];
    assert!(
        line.contains("\"method\":\"POST\"") && line.contains("\"user_agent\":\"b619-agent\""),
        "{line}"
    );
    assert_access_log_sizes(line, 200, 4, 5, path);
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 200), 1, "{metrics}");
    // 1 回だけ: 書き出しの間隔（100 ms）の何倍か待っても 2 行目は出ない
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(access_log_lines(&access_log, path).len(), 1);
}

/// B-619: 応答の見出しを送る前にクライアントがストリームをリセットした要求（上流は本文の終わりまで応えない）は、
/// アクセスログにもメトリクスにも載らない（HTTP/1.1 の切れた接続と同じ。B-588・B-589 の記録はステータス 0 を記録しない）。
/// h2c は本文の一部を送ってから、HTTP/3 は本文の一部を送ってからと、本文を何も送らずに（B-616 の経路）。後から送る
/// 要求（記録される）がアクセスログに出るまで待ってから確かめる
#[test]
fn b619_reset_before_head_is_not_logged() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let up = b589_spawn_head_first_h2c_upstream();
    let (rec, _seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    let config = b619_config(ports, (&cert, &key), (up, rec), &access_log);
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let settle = Duration::from_millis(700);
    #[allow(unused_mut)]
    let mut paths = vec!["/q/b619-h2c-part"];
    let r: Result<(), String> = rt.block_on(async {
        let mut client = h2_connect(false, ports.clear).await?;
        let req = h2_request(false, ports.clear, "POST", "/q/b619-h2c-part", &[]);
        let (_resp, mut send) = client.send_request(req, false).map_err(|e| e.to_string())?;
        send.send_data(Bytes::from_static(b"part"), false)
            .map_err(|e| e.to_string())?;
        tokio::time::sleep(settle).await;
        send.send_reset(h2::Reason::CANCEL);
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(())
    });
    r.unwrap_or_else(|e| panic!("h2c: {e}\nlog:\n{}", veil.log()));
    #[cfg(feature = "http3")]
    {
        let r: Result<(), String> = rt.block_on(async {
            let (_endpoint, mut send) = h3_connect(ports.tls).await?;
            for (path, part) in [("/q/b619-h3-part", true), ("/q/b619-h3-nobody", false)] {
                let req = h3_request(ports.tls, "POST", path, &[]);
                let mut s = send.send_request(req).await.map_err(|e| e.to_string())?;
                if part {
                    s.send_data(Bytes::from_static(b"part"))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                tokio::time::sleep(settle).await;
                s.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Ok(())
        });
        r.unwrap_or_else(|e| panic!("h3: {e}\nlog:\n{}", veil.log()));
        paths.extend(["/q/b619-h3-part", "/q/b619-h3-nobody"]);
    }
    // 後から送る要求（記録される）
    let barrier = http1_get(ports.clear, "/q/b619-barrier").unwrap();
    assert_eq!(barrier.status, 200);
    assert!(
        wait_until(Duration::from_secs(5), || {
            access_log_lines(&access_log, "/q/b619-barrier").len() == 1
        }),
        "log:\n{}",
        veil.log()
    );
    for path in &paths {
        assert_eq!(
            access_log_lines(&access_log, path),
            Vec::<String>::new(),
            "{path}"
        );
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    let counted: u64 = [200, 400, 408, 413, 499, 500, 502, 503, 504]
        .iter()
        .map(|&s| requests_with_status(&metrics, s))
        .sum();
    assert_eq!(counted, 1, "only the barrier request is counted\n{metrics}");
}

/// B-617・B-618 の試験の上流（HTTP/1.1）: 要求を読んだら `Server: upstream` と `body` を返す（接続は使い回す）
#[cfg(feature = "http3")]
fn b617_spawn_upstream(body: Vec<u8>) -> u16 {
    let (port, _seen) =
        spawn_recording_upstream(move |_| (200, "Server: upstream\r\n".to_string(), body.clone()));
    port
}

/// B-617 の試験の上流: 受け付けた接続から要求の見出しを読んだら、応えずに閉じる（veil はタスクの 502 を返す）。閉じた
/// ポートと違い、どの OS でもすぐに 502 になる（Windows の閉じたポートへの connect は SYN の再送を待って数秒かかる）
#[cfg(feature = "http3")]
fn b617_spawn_closing_upstream() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match std::io::Read::read(&mut s, &mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => break,
                    }
                }
            });
        }
    });
    port
}

/// B-617・B-618: 接続のクレジット（クライアントの MAX_DATA）を大きな応答（ストリーム A）が使い切っている HTTP/3 の接続で、
/// 同じ接続の別の要求への応答は、クライアントが A を読んでクレジットが空くまで待ってから届く。
/// - B-617: 上流が応えずに閉じる要求（タスクの 502）は 502 を受け、アクセスログ・メトリクスに 1 回載る。以前は
///   StreamBlocked の 502 を撃ちっ放しにして送り終えた印を立て、クライアントは何も受けなかった（記録もしなかった）
/// - B-618: `remove_response_headers = ["Server"]` のルートの応答の見出しは、送り直しでも veil の `server` を付けない
///   （以前の送り直しは付けた）
#[cfg(feature = "http3")]
#[test]
fn b617_blocked_responses_reach_the_client_after_credit_returns() {
    const BIG: usize = 1 << 20;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let access_log = dir.path().join("access.log");
    let ports = Ports::alloc();
    let big = b617_spawn_upstream(vec![b'x'; BIG]);
    let small = b617_spawn_upstream(b"ok".to_vec());
    let down = b617_spawn_closing_upstream();
    // veil の `server` を付ける設定（付けない経路を見分ける）
    let listeners = listeners_toml(ports, &cert, &key).replace(
        "threads = 1\n",
        "threads = 1\nserver_header_enabled = true\nserver_header_value = \"veil-test\"\n",
    );
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[access_log]
enabled = true
format = "json"
file_path = "{al}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/big/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{big}/"

[[route]]
[route.conditions]
path = "/down/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{down}/"

[[route]]
[route.conditions]
path = "/hide/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{small}/"
[route.security]
remove_response_headers = ["Server"]
"#,
        al = tp(&access_log),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = ports.tls;
    // (ステータス, server, 本文, 見出しを受けた時刻)
    type Got = (u16, Option<String>, Vec<u8>, std::time::Instant);
    let r: Result<(Got, Got, Got, std::time::Instant), String> = rt.block_on(async move {
        let mut transport = quinn::TransportConfig::default();
        transport.receive_window(quinn::VarInt::from_u32(64 * 1024));
        transport.stream_receive_window(quinn::VarInt::from_u32(4 << 20));
        let (_endpoint, send) = h3_connect_with(port, transport).await?;
        let server_of = |r: &http::Response<()>| {
            r.headers()
                .get("server")
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        };
        // A: 見出しだけ受けて本文を読まない（接続のクレジットを使い切らせる）
        let mut a = send
            .clone()
            .send_request(h3_request(port, "GET", "/big/a", &[]))
            .await
            .map_err(|e| e.to_string())?;
        a.finish().await.map_err(|e| e.to_string())?;
        let ra = tokio::time::timeout(Duration::from_secs(10), a.recv_response())
            .await
            .map_err(|_| "A: no response".to_string())?
            .map_err(|e| e.to_string())?;
        let a_head = (
            ra.status().as_u16(),
            server_of(&ra),
            std::time::Instant::now(),
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        // B（上流が応えずに閉じる）と C（`Server` を消すルート）
        let mut tasks = Vec::new();
        for path in ["/down/b", "/hide/c"] {
            let mut send = send.clone();
            tasks.push(tokio::spawn(async move {
                let mut s = send
                    .send_request(h3_request(port, "GET", path, &[]))
                    .await
                    .map_err(|e| e.to_string())?;
                s.finish().await.map_err(|e| e.to_string())?;
                let r = s.recv_response().await.map_err(|e| e.to_string())?;
                let at = std::time::Instant::now();
                let mut body = Vec::new();
                while let Some(mut c) = s.recv_data().await.map_err(|e| e.to_string())? {
                    let n = c.remaining();
                    body.extend_from_slice(&c.copy_to_bytes(n));
                }
                Ok::<Got, String>((r.status().as_u16(), server_of(&r), body, at))
            }));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        // A を読む（クレジットが空く）
        let drain_start = std::time::Instant::now();
        let mut a_body = Vec::new();
        while let Some(mut c) = tokio::time::timeout(Duration::from_secs(10), a.recv_data())
            .await
            .map_err(|_| "A: body stalled".to_string())?
            .map_err(|e| e.to_string())?
        {
            let n = c.remaining();
            a_body.extend_from_slice(&c.copy_to_bytes(n));
        }
        let mut got = Vec::new();
        for t in tasks {
            let g = tokio::time::timeout(Duration::from_secs(10), t)
                .await
                .map_err(|_| "B or C: no response after the credit came back".to_string())?
                .map_err(|e| e.to_string())??;
            got.push(g);
        }
        let c = got.pop().unwrap();
        let b = got.pop().unwrap();
        Ok(((a_head.0, a_head.1, a_body, a_head.2), b, c, drain_start))
    });
    let (a, b, c, drain_start) = r.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
    let ctx = format!(
        "A: {:?} {:?} {} bytes; B: {:?}; C: {:?}\nlog:\n{}",
        a.0,
        a.1,
        a.2.len(),
        (b.0, &b.1, String::from_utf8_lossy(&b.2)),
        (c.0, &c.1, String::from_utf8_lossy(&c.2)),
        veil.log()
    );
    assert_eq!(
        (a.0, a.1.as_deref(), a.2.len()),
        (200, Some("veil-test"), BIG),
        "{ctx}"
    );
    assert_eq!(
        (b.0, b.1.as_deref(), b.2.as_slice()),
        (502, Some("veil-test"), &b"Bad Gateway"[..]),
        "{ctx}"
    );
    assert_eq!(
        (c.0, c.1.as_deref(), c.2.as_slice()),
        (200, None, &b"ok"[..]),
        "{ctx}"
    );
    // B・C の見出しは、A を読んでクレジットが空いてから届いた（StreamBlocked を通った）
    assert!(b.3 >= drain_start && c.3 >= drain_start, "{ctx}");
    for (path, status, resp) in [
        ("/big/a", 200, BIG as u64),
        ("/down/b", 502, 11),
        ("/hide/c", 200, 2),
    ] {
        assert!(
            wait_until(Duration::from_secs(5), || access_log_lines(
                &access_log,
                path
            )
            .len()
                == 1),
            "{path}: {:?}\n{ctx}",
            access_log_lines(&access_log, path)
        );
        let line = &access_log_lines(&access_log, path)[0];
        assert_access_log_sizes(line, status, 0, resp, path);
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 502), 1, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 200), 2, "{metrics}");
    std::thread::sleep(Duration::from_millis(300));
    for path in ["/big/a", "/down/b", "/hide/c"] {
        assert_eq!(access_log_lines(&access_log, path).len(), 1, "{path}");
    }
}

/// veil の CPU 時間（ユーザー + システム、クロックの刻み。Linux だけ。ほかは 0）
#[cfg(all(feature = "http3", unix))]
fn b649_cpu_ticks(pid: i32) -> u64 {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // comm の後ろ（`) ` の後）の 12・13 番目（utime・stime）
        let rest = stat.rsplit_once(") ").map(|(_, r)| r).unwrap_or("");
        let f: Vec<&str> = rest.split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        n(11) + n(12)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        0
    }
}

/// B-649: 接続の送信の枠（クライアントの MAX_DATA）を使い切った応答をクライアントが読まずに止めている間、veil はパケットを
/// 出し続けない（DATA_BLOCKED は送り直しのたびでなく、送れない状態の見回り〈1 秒ごと〉に 1 つ。RFC 9000 §4.1）。以前は送り直しの
/// たびに quiche が DATA_BLOCKED を積み、送ったことで接続がダーティに戻ってメインループが眠らずに回り、パケットを出し続けた。
/// 本文を待たずに中継する応答・溜める経路の応答・静的配信（メインループの直接の応答）の 3 つで、止めている 2 秒の間にクライアントが
/// 受けた datagram と DATA_BLOCKED・PING のフレームを数える（見回りの DATA_BLOCKED が 1〜3、datagram は 20 まで。ほかはその ACK が
/// 遅れたときの quiche の PTO の PING だけ）。veil の CPU 時間も出す（`--nocapture`。`third_party/quiche/README.veil.md` の 12 の計測）。読み始めれば
/// 応答は最後まで届く
#[cfg(all(feature = "http3", unix))]
#[test]
fn b649_h3_flow_blocked_response_does_not_spin() {
    const BIG: usize = 1 << 20;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("big.bin"), vec![b'f'; BIG]).unwrap();
    let ports = Ports::alloc();
    let big = b617_spawn_upstream(vec![b'x'; BIG]);
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{big}/"

[[route]]
[route.conditions]
path = "/buf/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{big}/"
[route.buffering]
mode = "full"

[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "File"
path = "{www}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        www = tp(&www),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let pid = veil.pid();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = ports.tls;
    let hold = Duration::from_secs(2);
    // (経路, 止めている間に受けた datagram, そのうちの DATA_BLOCKED・PING のフレーム, veil の CPU の刻み, 読み始めてから受けた
    // 本文の長さ)
    type Held = (&'static str, u64, (u64, u64), u64, usize);
    let r: Result<Vec<Held>, String> = rt.block_on(async move {
        let mut out = Vec::new();
        for path in ["/p/big.bin", "/buf/big.bin", "/f/big.bin"] {
            // 経路ごとに新しい接続（接続の枠を使い切らせる）
            let mut transport = quinn::TransportConfig::default();
            transport.receive_window(quinn::VarInt::from_u32(64 * 1024));
            transport.stream_receive_window(quinn::VarInt::from_u32(4 << 20));
            let (endpoint, conn, mut send) = h3_connect_raw(port, transport).await?;
            let mut s = send
                .send_request(h3_request(port, "GET", path, &[]))
                .await
                .map_err(|e| e.to_string())?;
            s.finish().await.map_err(|e| e.to_string())?;
            let resp = tokio::time::timeout(Duration::from_secs(10), s.recv_response())
                .await
                .map_err(|_| format!("{path}: no response"))?
                .map_err(|e| e.to_string())?;
            if resp.status() != 200 {
                return Err(format!("{path}: {}", resp.status()));
            }
            // veil が枠を使い切って止まるのを待ってから数える
            tokio::time::sleep(Duration::from_millis(500)).await;
            let st0 = conn.stats();
            let cpu0 = b649_cpu_ticks(pid);
            tokio::time::sleep(hold).await;
            let st = conn.stats();
            let held = st.udp_rx.datagrams - st0.udp_rx.datagrams;
            let frames = (
                st.frame_rx.data_blocked - st0.frame_rx.data_blocked,
                st.frame_rx.ping - st0.frame_rx.ping,
            );
            let cpu = b649_cpu_ticks(pid) - cpu0;
            // 読み始めれば最後まで届く
            let mut got = 0usize;
            loop {
                match tokio::time::timeout(Duration::from_secs(10), s.recv_data()).await {
                    Err(_) => return Err(format!("{path}: stalled after {got} bytes")),
                    Ok(Ok(Some(mut c))) => {
                        let n = c.remaining();
                        c.advance(n);
                        got += n;
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => return Err(format!("{path}: {e} after {got} bytes")),
                }
            }
            out.push((path, held, frames, cpu, got));
            endpoint.close(0u32.into(), b"done");
        }
        Ok(out)
    });
    let held = r.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
    println!(
        "b649 (path, datagrams while held {hold:?}, (DATA_BLOCKED, PING) frames, veil cpu ticks, body): {held:?}"
    );
    for (path, datagrams, (data_blocked, _ping), _cpu, got) in &held {
        assert_eq!(*got, BIG, "{path}: {held:?}");
        // 見回りの DATA_BLOCKED は 1 秒に 1 つ（2 秒で 2 つ。区切りの位置で 1〜3）
        assert!(
            (1..=3).contains(data_blocked),
            "{path}: {data_blocked} DATA_BLOCKED in {hold:?} (one per 1 s sweep, RFC 9000 §4.1): {held:?}"
        );
        // ほかに届くのは DATA_BLOCKED の ACK が遅れたときの quiche の PTO の PING（quinn は ACK を 25ms 遅らせる。試験の
        // クライアントが数十ミリ秒止まると 2 回目の PTO が PING をさらに 2 つ送る）だけ。PING の数は環境で揺れるので数に
        // 上限だけを置く（欠陥は 2 秒で約 25,000。PING の数は出力だけ）
        assert!(
            *datagrams <= 20,
            "{path}: veil kept sending while the client held the connection credit ({datagrams} datagrams in {hold:?}): {held:?}"
        );
    }
}

/// B-612: ユーザー空間の TLS で本文を読み続ける間（本文を読まないルートの、本文の読み捨て `drain_request_body`）も、同じ
/// ワーカーのほかの接続の要求に答える。ユーザー空間の TLS の読み取りは受信の列にデータがある間は待たずに返すので、veil の
/// 復号より速く送り続ける相手 1 つで、ワーカーを本文の終わり（上限 `MAX_BODY_SIZE` まで）まで止め得る。
///
/// B-601 の試験と同じ形（`threads = 1`、平文 27 バイトのレコード、順序で見る）: 接続 A は `Respond` のルートへ本文の上限より
/// 小さい `Content-Length`（10,000,000 バイト）で要求を送る。送り手はまず 64 KiB ずつ書き、待たされた書き込みが 3 つ終わったら
/// （veil が A の本文を読んでいる）残りを 1 回で書く。そこで B（TLS・keep-alive）が要求を 1 つずつ 50 回送り、そのうち
/// [`B612_DURING`] の応答が、送り手が書き終える前に届くこと。時間は表示だけ（読み取りが譲らなければ、B は送り手が書き終える
/// まで進めない）。veil の復号が送り手に追いつく（B より先に書き終える。release のビルド）ときは、確かめる形にならないので
/// A の 200 だけ見て終える（debug のビルドでは復号が送り手より遅い）
#[test]
fn b612_userspace_tls_body_read_lets_the_worker_serve_other_connections() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    const BODY: usize = 10_000_000;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
body = "ok"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);

    // A: ハンドシェイクを済ませ、見出しと本文の暗号文を送る前に作っておく
    let mut cfg = tls_client_config(b"http/1.1");
    cfg.max_fragment_size = Some(32);
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
    let sock = connect(ports.tls).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut a = rustls::StreamOwned::new(conn, sock);
    while a.conn.is_handshaking() {
        a.conn.complete_io(&mut a.sock).unwrap();
    }
    a.conn.set_buffer_limit(None);
    let mut tls = Vec::new();
    a.conn
        .writer()
        .write_all(
            format!("POST /r/a HTTP/1.1\r\nHost: localhost\r\nContent-Length: {BODY}\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let chunk = vec![b'p'; 1 << 20];
    let mut left = BODY;
    while left > 0 {
        let n = left.min(chunk.len());
        a.conn.writer().write_all(&chunk[..n]).unwrap();
        while a.conn.wants_write() {
            a.conn.write_tls(&mut tls).unwrap();
        }
        left -= n;
    }
    // 送り手: 見出しと本文の暗号文を、まず 64 KiB ずつ書いて待たされた書き込みの数を数え、3 つ終わったら（veil が本文を
    // 読んでいる）残りを 1 回の `write_all` で書く（1 回で書く間は、受信の列を空けずに埋め続ける）
    let mut out = a.sock.try_clone().unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let bulk = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (sent2, bulk2, finished2) = (sent.clone(), bulk.clone(), finished.clone());
    let started = Instant::now();
    let sender = std::thread::spawn(move || {
        let mut waited = 0;
        let mut at = 0;
        while waited < 3 && at < tls.len() {
            let piece = &tls[at..tls.len().min(at + 64 * 1024)];
            let t = Instant::now();
            if out.write_all(piece).is_err() {
                finished2.store(true, Ordering::Relaxed);
                return None;
            }
            if t.elapsed() >= Duration::from_millis(2) {
                waited += 1;
            }
            at += piece.len();
        }
        sent2.store(at, Ordering::Relaxed);
        bulk2.store(true, Ordering::Relaxed);
        let wrote_all = out.write_all(&tls[at..]).is_ok();
        finished2.store(true, Ordering::Relaxed);
        Some((wrote_all, tls.len()))
    });
    let running = wait_until(Duration::from_secs(30), || {
        bulk.load(Ordering::Relaxed) || finished.load(Ordering::Relaxed)
    });
    let sent_before_b = sent.load(Ordering::Relaxed);
    assert!(
        running,
        "the sender of A made no progress (sent {sent_before_b} bytes)\n{}",
        veil.log()
    );
    if finished.load(Ordering::Relaxed) {
        // 送り手が B より先に書き終えた: veil が A の本文を送られる速さで読んだ（最適化したビルド・速い機械）。ワーカーが復号で
        // 埋まる形にならないので、B で確かめることが無い（譲らない読み取りは、復号が送り手より遅いとき〈debug のビルド〉に
        // 見える）。A が最後まで送れて 200 を受けたことだけ確かめ、時間を表示する
        let sender_result = sender.join().unwrap();
        let sent_for = started.elapsed();
        let head = b612_read_answer(&mut a);
        eprintln!(
            "B612: skipped (veil read A's body as fast as it was sent: {sent_before_b} bytes in pieces); \
             sender {sender_result:?} after {sent_for:?}; A's answer after {:?}: {head:?}",
            started.elapsed()
        );
        assert!(
            matches!(sender_result, Some((true, _))),
            "{sender_result:?}\n{}",
            veil.log()
        );
        assert!(
            head.as_deref().is_ok_and(|h| h.starts_with("HTTP/1.1 200")),
            "{head:?}\n{}",
            veil.log()
        );
        return;
    }
    // B: 同じワーカー（threads = 1）へ別の接続で、要求を 1 つずつ B612_ROUNDS 回送る
    const B612_ROUNDS: usize = 50;
    let t0 = Instant::now();
    let mut answered = 0;
    let mut answered_during = 0;
    let mut first_answer = None;
    let mut b_failure = None;
    {
        let conn = rustls::ClientConnection::new(
            Arc::new(tls_client_config(b"http/1.1")),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let sock = connect(ports.tls).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut b = rustls::StreamOwned::new(conn, sock);
        while answered < B612_ROUNDS {
            if let Err(e) = b.write_all(b"GET /r/b HTTP/1.1\r\nHost: localhost\r\n\r\n") {
                b_failure = Some(format!("write: {e}"));
                break;
            }
            match b612_read_answer(&mut b) {
                Ok(head) if head.starts_with("HTTP/1.1 200") => {}
                Ok(head) => {
                    b_failure = Some(format!("answer: {head}"));
                    break;
                }
                Err(e) => {
                    b_failure = Some(format!("read: {e}"));
                    break;
                }
            }
            answered += 1;
            first_answer.get_or_insert_with(|| t0.elapsed());
            if !finished.load(Ordering::Relaxed) {
                answered_during = answered;
            }
        }
    }
    let busy = t0.elapsed();
    let sender_result = sender.join().unwrap();
    let sent_for = started.elapsed();
    // A の応答（本文を読み終えてから返る 200）
    let mut got = Vec::new();
    let mut tmp = [0u8; 4096];
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        match a.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&tmp[..n]),
        }
    }
    let a_answered = started.elapsed();
    eprintln!(
        "B612: B answered {answered} requests ({answered_during} while A was sending; first after {first_answer:?}) in {busy:?}; \
         A: {sent_before_b} bytes in pieces, then the rest; sender {sender_result:?} after {sent_for:?}; A's answer after {a_answered:?}: {:?}",
        String::from_utf8_lossy(&got[..got.len().min(16)])
    );
    assert!(
        b_failure.is_none(),
        "B failed after {answered} answers: {b_failure:?}\n{}",
        veil.log()
    );
    assert_eq!(answered, B612_ROUNDS, "{}", veil.log());
    assert!(got.starts_with(b"HTTP/1.1 200"), "{got:?}\n{}", veil.log());
    assert!(
        answered_during >= B612_DURING,
        "only {answered_during} of B's {B612_ROUNDS} requests were answered while A was sending its body (B took {busy:?})\n{}",
        veil.log()
    );
}

/// B-612 の試験で、送り手が書き終える前（A の本文を読んでいる最中）に B が受けなければならない応答の数。修正の前は 0（送り手が
/// 1 回の `write_all` で受信の列を埋め続ける間、veil は B の接続を見ない。B はハンドシェイクだけでも veil が何度か B を見る
/// 必要がある）。修正の後は debug で 9〜33（送り手が 64 KiB ずつ書く段で本文の多くを書き終えると、残りが短く数が減る）
const B612_DURING: usize = 3;

/// B-612 の試験の B の応答を 1 つ読む（見出しの終わりまでと、`Content-Length` の分の本文）。見出しを返す
fn b612_read_answer(s: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut got = Vec::new();
    let mut tmp = [0u8; 512];
    let head_end = loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&got[..head_end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while got.len() < head_end + len {
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got.extend_from_slice(&tmp[..n]);
    }
    Ok(head)
}

/// F-360: HTTP/3 の応答の優先度（RFC 9218）。クライアントの接続の受信の窓（64 KiB）を大きな応答 A（読まない）が使い切った
/// 接続で、`priority: u=0` の要求 B（小さい応答）は、クライアントが A を読んで窓が空いた次の枠を先に使って届く（A が
/// 進むのは、クライアントが B の前から持っていた 1 窓の後に高々 1 窓）。上流の中継（本文を待たずに中継する経路）と静的配信
/// （溜める経路）の両方。以前は表の順に駆動して A が空いた枠を毎回使い切り、B は A を全部（1 MiB）送るまで待った
#[cfg(feature = "http3")]
#[test]
fn f360_h3_urgent_response_goes_ahead_of_a_big_one() {
    const BIG: usize = 1 << 20;
    const WINDOW: usize = 64 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("big.bin"), vec![b'f'; BIG]).unwrap();
    std::fs::write(www.join("small.txt"), b"small").unwrap();
    let ports = Ports::alloc();
    let big = b617_spawn_upstream(vec![b'x'; BIG]);
    let small = b617_spawn_upstream(b"small".to_vec());
    let config = format!(
        r#"{listeners}
[[route]]
[route.conditions]
path = "/big/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{big}/"

[[route]]
[route.conditions]
path = "/small/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{small}/"

[[route]]
[route.conditions]
path = "/f/*"
[route.action]
type = "File"
path = "{www}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        www = tp(&www),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = ports.tls;
    // (A のパス, B の前に B が終わっていたか, B が終わるまでに A から読んだバイト数, B のステータスと本文)
    type Case = (&'static str, bool, usize, Option<(u16, Vec<u8>)>);
    let r: Result<Vec<Case>, String> = rt.block_on(async move {
        let mut out = Vec::new();
        for (big_path, small_path) in [("/big/a", "/small/b"), ("/f/big.bin", "/f/small.txt")] {
            let mut transport = quinn::TransportConfig::default();
            transport.receive_window(quinn::VarInt::from_u32(WINDOW as u32));
            transport.stream_receive_window(quinn::VarInt::from_u32(4 << 20));
            let (endpoint, send) = h3_connect_with(port, transport).await?;
            // A: 見出しだけ受けて本文を読まない（接続の窓を使い切らせる）
            let mut a = send
                .clone()
                .send_request(h3_request(port, "GET", big_path, &[]))
                .await
                .map_err(|e| format!("{big_path}: {e}"))?;
            a.finish().await.map_err(|e| format!("{big_path}: {e}"))?;
            let ra = tokio::time::timeout(Duration::from_secs(10), a.recv_response())
                .await
                .map_err(|_| format!("{big_path}: no response"))?
                .map_err(|e| format!("{big_path}: {e}"))?;
            if ra.status() != 200 {
                return Err(format!("{big_path}: status {}", ra.status()));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            // B: urgency 0
            let mut send_b = send.clone();
            let b = tokio::spawn(async move {
                let mut s = send_b
                    .send_request(h3_request(port, "GET", small_path, &[("priority", "u=0")]))
                    .await
                    .map_err(|e| e.to_string())?;
                s.finish().await.map_err(|e| e.to_string())?;
                let r = s.recv_response().await.map_err(|e| e.to_string())?;
                let mut body = Vec::new();
                while let Some(mut c) = s.recv_data().await.map_err(|e| e.to_string())? {
                    let n = c.remaining();
                    body.extend_from_slice(&c.copy_to_bytes(n));
                }
                Ok::<(u16, Vec<u8>), String>((r.status().as_u16(), body))
            });
            tokio::time::sleep(Duration::from_millis(500)).await;
            let b_early = b.is_finished();
            // A を少しずつ読み（窓が少しずつ空く）、B が終わるまでに読んだ量を数える。以前の振る舞いでは B は A を
            // 全部読むまで終わらないので、4 窓で打ち切る
            let mut read = 0usize;
            while !b.is_finished() && read <= 4 * WINDOW {
                match tokio::time::timeout(Duration::from_secs(10), a.recv_data()).await {
                    Err(_) => return Err(format!("{big_path}: A stalled after {read} bytes")),
                    Ok(Ok(Some(mut c))) => {
                        let n = c.remaining();
                        c.advance(n);
                        read += n;
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => return Err(format!("{big_path}: {e} after {read} bytes")),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let got = if b.is_finished() {
                Some(b.await.map_err(|e| e.to_string())??)
            } else {
                b.abort();
                None
            };
            out.push((big_path, b_early, read, got));
            endpoint.close(0u32.into(), b"done");
        }
        Ok(out)
    });
    let cases = r.unwrap_or_else(|e| panic!("{e}\nlog:\n{}", veil.log()));
    println!("f360 (A, B done before reading A, bytes of A read until B was done, B): {cases:?}");
    for (path, b_early, read, got) in &cases {
        assert!(
            !b_early,
            "{path}: precondition: B finished before the client read A (A did not use up the window): {cases:?}"
        );
        assert_eq!(
            got.as_ref(),
            Some(&(200, b"small".to_vec())),
            "{path}: B (u=0) did not finish while the client read {read} bytes of A: {cases:?}"
        );
        assert!(
            *read <= 2 * WINDOW,
            "{path}: A advanced {read} bytes before B finished (at most one window after the one the client held): {cases:?}"
        );
    }
}

/// B-627 の試験の本文の終わり方
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum B627Case {
    /// chunked の見出しを送り、上流が受けてから形の壊れたチャンク（`zz`）を送る: 400
    BrokenChunk,
    /// `Content-Length: 10` の見出しと 3 バイトを送って止まる: 本文の期限（1 秒。届かなくなってから）で 408
    StalledLength,
    /// `Content-Length: 10` の見出しと 3 バイトを送り、上流が受けてから送信側を閉じる: 応答なし
    ClosedLength,
    /// chunked の見出しを送り、上流が受けてからチャンクの途中（`5\r\nhe`）で送信側を閉じる: 応答なし
    ClosedChunk,
}

/// B-627 の試験の要求を 1 つ送る。見出し（と本文の一部）を書き、上流がその見出しを受けた（veil が本文の中継に入った）のを
/// `heads`（上流が受けたパス）で待ってから、本文を壊す・止める・閉じる。戻り値は (読めたバイト列, 接続の終わり方: `Ok` は EOF)
#[cfg(unix)]
fn b627_send(
    ports: Ports,
    tls: bool,
    path: &str,
    case: B627Case,
    heads: &Mutex<Vec<String>>,
) -> (Vec<u8>, Result<(), String>) {
    let (mut s, _, tcp) = b626r3_connect(if tls { ports.tls } else { ports.clear }, tls);
    let head = match case {
        B627Case::BrokenChunk | B627Case::ClosedChunk => {
            format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
        }
        B627Case::StalledLength | B627Case::ClosedLength => {
            format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nabc")
        }
    };
    if let Err(e) = s.write_all(head.as_bytes()).and_then(|()| s.flush()) {
        return (Vec::new(), Err(format!("could not send the head: {e}")));
    }
    // 上流が受けるパスはルートの接頭辞を外したもの
    let token = path.rsplit('/').next().unwrap_or(path).to_string();
    if !wait_until(Duration::from_secs(10), || {
        heads.lock().unwrap().iter().any(|p| p.ends_with(&token))
    }) {
        return (
            Vec::new(),
            Err("the upstream never received the head".into()),
        );
    }
    let sent = match case {
        B627Case::BrokenChunk => s.write_all(b"zz\r\n").and_then(|()| s.flush()),
        B627Case::StalledLength => Ok(()),
        B627Case::ClosedLength => tcp.shutdown(std::net::Shutdown::Write),
        B627Case::ClosedChunk => s
            .write_all(b"5\r\nhe")
            .and_then(|()| s.flush())
            .and_then(|()| tcp.shutdown(std::net::Shutdown::Write)),
    };
    if let Err(e) = sent {
        return (Vec::new(), Err(format!("could not end the body: {e}")));
    }
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let end = loop {
        match s.read(&mut tmp) {
            Ok(0) => break Ok(()),
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
            // 閉じたクライアントへ veil が何も書かずに閉じた TLS は、close_notify の無い EOF になり得る
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(e) => break Err(e.to_string()),
        }
    };
    (raw, end)
}

/// B-627: HTTP/1.1 の中継で、要求の本文がクライアントの側で終わった要求（チャンクの形の誤り・止まった本文・途中で閉じた
/// クライアント）は、クライアントの誤りとして答え（400・408、閉じたクライアントには何も書かない）、上流の失敗に数えない
/// （サーキットブレーカーが開かず、外れ値の排除で健全なサーバを外さない）。以前は 502 を返して上流の失敗に数え、
/// `failure_threshold = 2` のブレーカーが 2 回で開いた。
///
/// サーキットブレーカー（`failure_threshold = 2`）と外れ値の排除（5 要求でエラー率 0.5）のある 3 つのグループ: 平文の上流
/// （平文のクライアントの `Content-Length` の本文は Linux では splice の経路、ほかはユーザー空間の中継）・`buffering = "full"`
/// のルート・TLS の上流。それぞれへ 4 つの終わり方 × 平文・HTTPS のクライアント（グループごとに 8 要求）を並べて送り、
/// その後の普通の要求が 200 で、ブレーカーが開かず（状態 0・開いた回数なし）、排除が無く、502 が無いこと。上流は見出しを
/// 受けた（veil が本文の中継に入ってから壊す）
#[cfg(unix)]
#[test]
fn b627_client_body_failures_are_not_upstream_failures() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let heads = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = |heads: Arc<Mutex<Vec<String>>>| {
        move |head: &str| {
            let path = head.split(' ').nth(1).unwrap_or("").to_string();
            heads.lock().unwrap().push(path);
        }
    };
    let respond = |_: &str| (200, String::new(), b"ok".to_vec());
    let (up, _) = spawn_recording_upstream_observed(respond, record(heads.clone()));
    let (tls_up, _, ca) =
        spawn_recording_tls_upstream_observed(dir.path(), respond, record(heads.clone()));
    let guard = r#"
circuit_breaker = { enabled = true, failure_threshold = 2, failure_window_secs = 60, open_duration_secs = 120 }
outlier_detection = { enabled = true, error_rate_threshold = 0.5, interval_secs = 10, base_ejection_time_secs = 120, max_ejection_percent = 100 }
"#;
    // 止まった本文の要求（`StalledLength`）だけを本文の期限 1 秒のルート（`/<名前>s/`）へ送る。ほかの終わり方は 30 秒の
    // ルートへ送る（遅いホストで、上流が見出しを受けたのを待つ間に期限が切れて別の理由で落ちないように）
    let route = |name: &str, suffix: &str, timeout: u32, extra: &str| {
        format!(
            r#"
[[route]]
[route.conditions]
path = "/{name}{suffix}/*"
[route.action]
type = "Proxy"
upstream = "b627{name}"
[route.security]
client_body_timeout_secs = {timeout}
{extra}
"#
        )
    };
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b627p"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b627b"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b627t"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"
{guard}
{p}{b}{t}{ps}{bs}{ts}"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
        p = route("p", "", 30, ""),
        b = route("b", "", 30, "[route.buffering]\nmode = \"full\""),
        t = route("t", "", 30, ""),
        ps = route("p", "s", 1, ""),
        bs = route("b", "s", 1, "[route.buffering]\nmode = \"full\""),
        ts = route("t", "s", 1, ""),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let cases = [
        B627Case::BrokenChunk,
        B627Case::StalledLength,
        B627Case::ClosedLength,
        B627Case::ClosedChunk,
    ];
    let mut runs = Vec::new();
    for group in ["p", "b", "t"] {
        for (i, case) in cases.iter().enumerate() {
            for tls in [false, true] {
                let heads = heads.clone();
                let case = *case;
                let suffix = if matches!(case, B627Case::StalledLength) {
                    "s"
                } else {
                    ""
                };
                let path = format!("/{group}{suffix}/b627-{group}-{i}-{tls}");
                runs.push(std::thread::spawn(move || {
                    let (raw, end) = b627_send(ports, tls, &path, case, &heads);
                    (path, case, raw, end)
                }));
            }
        }
    }
    let mut failures = Vec::new();
    let (mut want_400, mut want_408) = (0, 0);
    for run in runs {
        let (path, case, raw, end) = run.join().unwrap();
        let statuses = b599_statuses(&raw);
        let ok = match case {
            B627Case::BrokenChunk => {
                want_400 += 1;
                statuses == [400]
            }
            B627Case::StalledLength => {
                want_408 += 1;
                statuses == [408]
            }
            B627Case::ClosedLength | B627Case::ClosedChunk => raw.is_empty(),
        };
        if !ok || end.is_err() {
            failures.push(format!(
                "{path} ({case:?}): {:?} ({end:?})",
                String::from_utf8_lossy(&raw)
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    for group in ["p", "b", "t"] {
        let r = http1_get(ports.clear, &format!("/{group}/b627-ok")).unwrap();
        assert_eq!(r.status, 200, "/{group}: {}", veil.log());
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    for group in ["b627p", "b627b", "b627t"] {
        let state = format!("veil_circuit_breaker_state{{upstream=\"{group}\"}} 0");
        assert!(metrics.contains(&state), "{state} missing\n{metrics}");
        let opened = format!("veil_circuit_breaker_open_total{{upstream=\"{group}\"}}");
        assert!(!metrics.contains(&opened), "{group} opened\n{metrics}");
        let label = format!("upstream=\"{group}\"");
        assert!(
            !metrics
                .lines()
                .any(|l| l.starts_with("veil_outlier_ejected{")
                    && l.contains(&label)
                    && l.ends_with(" 1")),
            "{group} ejected\n{metrics}"
        );
    }
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 400), want_400, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 408), want_408, "{metrics}");
}

/// B-629 の試験の上流（平文か、`tls` の証明書の TLS）。接続ごとに要求を数え、パスで振る舞いを選ぶ: 接続の 2 つ目以降の
/// 要求の `/dead-` は見出しを読んだら応答せずに閉じる（プールの接続が応答の前に切れていた）、`/hold-` は見出しを読んだら
/// 25 秒黙ってから閉じる（応答の見出しを返さない遅い上流）。ほかは keep-alive の 200。`hits` に（接続の番号, 接続の中の
/// 何番目か, パス）を残す
#[cfg(unix)]
fn b629_spawn_upstream(
    tls: Option<&Path>,
    hits: Arc<Mutex<Vec<(usize, usize, String)>>>,
) -> (u16, Option<std::path::PathBuf>) {
    let (config, ca) = match tls {
        Some(dir) => {
            let (config, ca) = upstream_tls_server_config(dir);
            (Some(config), Some(ca))
        }
        None => (None, None),
    };
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for (conn, s) in incoming.enumerate() {
            let Ok(s) = s else { continue };
            let hits = hits.clone();
            let config = config.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let mut stream: Box<dyn B592Stream> = match config {
                    Some(config) => {
                        let Ok(c) = rustls::ServerConnection::new(config) else {
                            return;
                        };
                        Box::new(rustls::StreamOwned::new(c, s))
                    }
                    None => Box::new(s),
                };
                let (mut buf, mut tmp, mut nth) = (Vec::new(), [0u8; 4096], 0);
                loop {
                    let end = loop {
                        if let Some(e) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break e + 4;
                        }
                        match stream.read(&mut tmp) {
                            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                            _ => return,
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    buf.drain(..end);
                    nth += 1;
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    hits.lock().unwrap().push((conn, nth, path.clone()));
                    if nth >= 2 && path.contains("/dead-") {
                        return;
                    }
                    if nth >= 2 && path.contains("/hold-") {
                        std::thread::sleep(Duration::from_secs(25));
                        return;
                    }
                    let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                    if stream.write_all(ok).and_then(|()| stream.flush()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, ca)
}

/// B-629 の試験の veil（`/p/*` は平文の上流、`/b/*` は同じ上流で `buffering = "full"`、`/t/*` は TLS の上流）
#[cfg(unix)]
fn b629_spawn_veil(dir: &Path, up: u16, tls_up: u16, ca: &Path) -> (VeilProcess, Ports) {
    let (cert, key) = write_self_signed(dir);
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/p/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"

[[route]]
[route.conditions]
path = "/b/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}"
[route.buffering]
mode = "full"

[[route]]
[route.conditions]
path = "/t/*"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{tls_up}"
tls_ca = "{ca}"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(ca),
    );
    (spawn_config(dir, ports, &config), ports)
}

/// 応答を 1 つ読み（`Content-Length` の本文まで）、ステータスを返す。読み取りの期限（5 秒）が切れても `deadline` まで読み直す
#[cfg(unix)]
fn b629_read_one(s: &mut dyn B592Stream, deadline: std::time::Instant) -> Result<u16, String> {
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + len {
                let statuses = b599_statuses(&raw);
                return statuses.first().copied().ok_or(head);
            }
        }
        match s.read(&mut tmp) {
            Ok(0) => return Err(format!("EOF after {:?}", String::from_utf8_lossy(&raw))),
            Ok(n) => raw.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline => {}
            Err(e) => return Err(format!("{e} after {:?}", String::from_utf8_lossy(&raw))),
        }
    }
}

/// B-629: プールの接続が本当に切れていた（応答の最初のバイトの前に上流が閉じた）冪等な要求は、今までどおり新しい接続で
/// 1 回だけ送り直して 200 になる（F-177）。平文の上流（平文のクライアントは Linux では splice の経路）・`buffering = "full"`・
/// TLS の上流 × 平文・HTTPS のクライアント。同じクライアントの接続で 1 つ目の要求に答えた上流の接続（プールへ戻る）を
/// 2 つ目の要求が引き、上流はその見出しを読んで閉じる。上流はその要求を 2 回（切れた接続の 2 つ目と、新しい接続の 1 つ目）受ける。
/// 再送を外す（見出しの前の EOF をいつも再送しない 502 にする）と 502 になる
#[cfg(unix)]
#[test]
fn b629_dead_pooled_connection_is_still_replayed_once() {
    let dir = tempfile::tempdir().unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let (up, _) = b629_spawn_upstream(None, hits.clone());
    let (tls_up, ca) = b629_spawn_upstream(Some(dir.path()), hits.clone());
    let (veil, ports) = b629_spawn_veil(dir.path(), up, tls_up, &ca.unwrap());
    let mut failures = Vec::new();
    for group in ["p", "b", "t"] {
        for tls in [false, true] {
            let token = format!("{group}-{tls}");
            let (mut s, _, _) = b626r3_connect(if tls { ports.tls } else { ports.clear }, tls);
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let mut statuses = Vec::new();
            for what in ["warm", "dead"] {
                let req =
                    format!("GET /{group}/{what}-{token} HTTP/1.1\r\nHost: localhost\r\n\r\n");
                let got = s
                    .write_all(req.as_bytes())
                    .and_then(|()| s.flush())
                    .map_err(|e| e.to_string())
                    .and_then(|()| b629_read_one(&mut *s, deadline));
                statuses.push(got);
            }
            let seen: Vec<_> = hits
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, p)| p.ends_with(&format!("/dead-{token}")))
                .map(|(conn, nth, _)| (*conn, *nth))
                .collect();
            // 切れた接続では 2 つ目以降（前の組の再送の接続をプールから引いたなら 3 つ目以降）、再送は新しい接続の 1 つ目
            let replayed = seen.len() == 2 && seen[0].1 >= 2 && seen[1].1 == 1;
            if statuses != [Ok(200), Ok(200)] || !replayed {
                failures.push(format!(
                    "/{group} tls={tls}: {statuses:?}, upstream saw {seen:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}

/// B-629: 溜める経路（`buffering = "full"`）で、プールの接続の上流が応答の見出しを返さないとき、流す経路と同じ見出しの期限
/// （10 秒）で 504 を返し、要求を送り直さない（上流は 1 回だけ受ける）。以前は 30 秒（`READ_TIMEOUT`）で再送する 502 にして、
/// 同じ GET を新しい接続でもう一度送り、さらに 30 秒後に 502 を返した。この試験は約 10 秒掛かる
#[cfg(unix)]
#[test]
fn b629_buffered_head_timeout_is_504_without_replay() {
    let dir = tempfile::tempdir().unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let (up, _) = b629_spawn_upstream(None, hits.clone());
    let (tls_up, ca) = b629_spawn_upstream(Some(dir.path()), hits.clone());
    let (veil, ports) = b629_spawn_veil(dir.path(), up, tls_up, &ca.unwrap());
    let (mut s, _, _) = b626r3_connect(ports.clear, false);
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_secs(40);
    let mut statuses = Vec::new();
    for what in ["warm", "hold"] {
        let req = format!("GET /b/{what}-b629 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let got = s
            .write_all(req.as_bytes())
            .and_then(|()| s.flush())
            .map_err(|e| e.to_string())
            .and_then(|()| b629_read_one(&mut *s, deadline));
        statuses.push(got);
    }
    let waited = started.elapsed();
    let seen = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, _, p)| p.ends_with("/hold-b629"))
        .count();
    assert_eq!(statuses, [Ok(200), Ok(504)], "{}", veil.log());
    assert_eq!(seen, 1, "the upstream received the GET {seen} times");
    assert!(waited < Duration::from_secs(25), "the 504 took {waited:?}");
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert_eq!(requests_with_status(&metrics, 504), 1, "{metrics}");
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
}

/// B-651 の試験の上流（平文の HTTP/1.1・キープアライブ）。`down` の間は `503`、ほかは `200` で本文に `name` を返す。
/// `/b651-cancel-` の要求には答えず、veil が接続を閉じるまで読み、`(name, path)` に続けて `(name, "closed <path>")` を記録する
/// （veil が要求を終えた印）。Unix だけ（このファイルの `std::net::TcpListener`・`Read`・`Write` の取り込みが Unix だけ。
/// ブレーカーの規則そのものは `src/resilience.rs` の単体の試験が全部の OS で確かめる）
#[cfg(unix)]
fn b651_spawn_upstream(
    name: &'static str,
    down: Arc<std::sync::atomic::AtomicBool>,
    hits: Arc<Mutex<Vec<(&'static str, String)>>>,
) -> u16 {
    use std::sync::atomic::Ordering;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            let (down, hits) = (down.clone(), hits.clone());
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
                loop {
                    let end = loop {
                        if let Some(e) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break e + 4;
                        }
                        match s.read(&mut tmp) {
                            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                            _ => return,
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    buf.drain(..end);
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    hits.lock().unwrap().push((name, path.clone()));
                    if path.contains("/b651-cancel-") {
                        while matches!(s.read(&mut tmp), Ok(n) if n > 0) {}
                        hits.lock().unwrap().push((name, format!("closed {path}")));
                        return;
                    }
                    let resp = if down.load(Ordering::SeqCst) {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_string()
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{name}",
                            name.len()
                        )
                    };
                    if s.write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// B-651: 上流の障害でサーキットブレーカーが開き、上流が戻った後の最初の要求をクライアントが取り消しても（本文の途中で
/// 閉じる。結果を記録しない終わり）、そのサーバの HalfOpen のプローブは返り、次の要求がそのサーバへ届いてブレーカーが閉じる。
/// 以前はプローブが返らず（候補の絞り込みも、選ばれなかった選択でプローブを使った）、そのサーバは HalfOpen のまま二度と
/// 選ばれず、要求は全部もう 1 台へ行った。取り消しは 2 回送る（ラウンドロビンで、どちらか 1 回が戻ったサーバへ行く）
#[cfg(unix)]
#[test]
fn b651_probe_of_a_cancelled_request_is_given_back() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let hits = Arc::new(Mutex::new(Vec::<(&'static str, String)>::new()));
    let a_down = Arc::new(AtomicBool::new(true));
    let a = b651_spawn_upstream("A", a_down.clone(), hits.clone());
    let b = b651_spawn_upstream("B", Arc::new(AtomicBool::new(false)), hits.clone());
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b651"]
servers = ["http://127.0.0.1:{a}", "http://127.0.0.1:{b}"]
circuit_breaker = {{ enabled = true, failure_threshold = 2, failure_window_secs = 60, open_duration_secs = 3, half_open_probes = 1, success_threshold = 1 }}

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Proxy"
upstream = "b651"
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let state = |code: u8| {
        let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
        metrics.contains(&format!(
            "veil_circuit_breaker_state{{upstream=\"b651\"}} {code}"
        ))
    };
    // 1. A が 503 を返す間に、A のブレーカーを開かせる（failure_threshold = 2。ラウンドロビンで半分が A へ行く）
    for i in 0..8 {
        let _ = http1_get(ports.clear, &format!("/b651-fail-{i}")).unwrap();
        if state(1) {
            break;
        }
    }
    assert!(state(1), "the breaker did not open\n{}", veil.log());
    // 2. A を戻し、Open の待ち（3 秒）を過ぎるまで待つ（開いたのを見た後に待つので、待ちは必ず過ぎている）
    a_down.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(3500));
    // 3. 取り消し: 本文の途中で閉じる。上流が見出しを受け取った後に閉じ、veil が上流の接続を閉じた（要求を終えた）のを待つ
    for i in 0..2 {
        let path = format!("/b651-cancel-{i}");
        let mut c = connect(ports.clear).unwrap();
        c.write_all(
            format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 1000\r\n\r\n0123456789")
                .as_bytes(),
        )
        .unwrap();
        let seen = |p: &str| hits.lock().unwrap().iter().any(|(_, h)| h == p);
        assert!(
            wait_until(Duration::from_secs(10), || seen(&path)),
            "{path} did not reach an upstream\n{}",
            veil.log()
        );
        drop(c);
        let closed = format!("closed {path}");
        assert!(
            wait_until(Duration::from_secs(10), || seen(&closed)),
            "{path}: veil did not close the upstream connection\n{}",
            veil.log()
        );
    }
    // 4. 次の要求が A へ届く（ラウンドロビンで 4 回のうちに）。届いたプローブの成功でブレーカーが閉じる
    let mut served = Vec::new();
    for i in 0..4 {
        let r = http1_get(ports.clear, &format!("/b651-after-{i}")).unwrap();
        served.push((r.status, r.text()));
    }
    let hits = hits.lock().unwrap().clone();
    assert!(
        served.iter().any(|(st, who)| *st == 200 && who == "A"),
        "no request reached the recovered upstream: {served:?}\n{hits:?}\n{}",
        veil.log()
    );
    // 取り消しの片方は A へ行った（A のプローブを使って返す経路を通った）
    assert_eq!(
        hits.iter()
            .filter(|(n, p)| *n == "A" && p.starts_with("/b651-cancel-"))
            .count(),
        1,
        "{hits:?}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || state(0)),
        "the breaker did not close\n{}",
        veil.log()
    );
}

/// B-686: 要求の見出しの段で断って閉じる応答（400・404・413・メトリクスの応答）の後、クライアントが次の要求を書いても
/// （応答を受け取ったが、接続の終わりはまだ読んでいない。`Connection: close` を待たずに次を送るパイプラインのクライアント）、
/// 接続は FIN で終わり、RST が届かない。以前は後ろに何も届いていなければ読み捨てずに閉じたので、閉じた後に届いた次の要求に
/// カーネルが RST を返した（読む前に届けば応答も消える。B-102 と同じ形）。今は veil から閉じるときはいつも、送信側を閉じて
/// から読み捨てる（B-626 の見直し 3 の要求の後の閉じと同じ規則）。平文と rustls の待ち受け
#[cfg(unix)]
#[test]
fn b686_refusal_close_is_not_reset_by_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
[route.security]
max_request_body_size = 10
"#,
        listeners = listeners_toml(ports, &cert, &key),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    // 413 は本文を全部送る（後ろに読んでいないバイトが無い。続く本文があれば以前から読み捨てていた）
    let too_large = format!(
        "POST /r/b HTTP/1.1\r\nHost: localhost\r\nContent-Length: 20\r\n\r\n{}",
        "b".repeat(20)
    );
    let cases: [(&str, &str, u16); 4] = [
        ("400 (no Host)", "GET /r/a HTTP/1.1\r\n\r\n", 400),
        ("404", "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n", 404),
        ("413", too_large.as_str(), 413),
        (
            "metrics",
            "GET /__metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
            200,
        ),
    ];
    let mut failures = Vec::new();
    for tls in [false, true] {
        for (name, req, want) in cases {
            let port = if tls { ports.tls } else { ports.clear };
            let (mut s, _, mut tcp) = b626r3_connect(port, tls);
            let mut raw = Vec::new();
            let end = s
                .write_all(req.as_bytes())
                .and_then(|()| s.flush())
                .map_err(|e| format!("write failed: {e}"))
                .and_then(|()| b600_read_to_eof(&mut *s, &mut raw));
            if b599_statuses(&raw) != [want] || end.is_err() {
                failures.push(format!(
                    "{name} tls={tls}: expected {want} and the end, got {:?} ({end:?})",
                    String::from_utf8_lossy(&raw[..raw.len().min(200)])
                ));
                continue;
            }
            // 応答の後に次の要求を書く（TLS の接続には暗号化していないバイト。veil の読み捨ては復号せずに読む）
            if let Err(e) = tcp.write_all(b"GET /r/next HTTP/1.1\r\nHost: localhost\r\n\r\n") {
                failures.push(format!(
                    "{name} tls={tls}: writing the next request failed: {e}"
                ));
                continue;
            }
            let result = b626r3_tcp_end(&mut tcp).and_then(|()| {
                // 閉じずに待つ（veil が読み捨てずに閉じていれば、ここで RST が届いている）
                std::thread::sleep(B626R3_HOLD);
                b626r3_not_reset(&tcp)
            });
            if let Err(e) = result {
                failures.push(format!("{name} tls={tls}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}

/// B-698 の試験の設定（平文のリスナー・メトリクス・`/x` の Respond のルートが `body` を返す・サーキットブレーカーの値の
/// upstream）
#[cfg(unix)]
fn b698_config(port: u16, breaker: &str, body: &str) -> String {
    format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[upstreams."b698"]
servers = ["http://127.0.0.1:1"]
circuit_breaker = {{ {breaker} }}
[[route]]
[route.conditions]
path = "/x"
[route.action]
type = "Respond"
status = 200
body = "{body}"
"#
    )
}

/// B-698: サーキットブレーカーの `success_threshold` が `half_open_probes` より多い（または `half_open_probes = 0`）設定は、
/// `veil -t`・起動・リロードの誤りになる（1 回分のプローブで開いたブレーカーを閉じられないため）。v0.11.0 までは受け付け、一度
/// 開いたサーバは戻らなかった。
/// 無効なブレーカーの値は見ない。同じ値（成功の閾値 = プローブの数）は受け付ける
#[cfg(unix)]
#[test]
fn b698_breaker_that_can_never_close_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let reason = "must be at most circuit_breaker.half_open_probes";
    let bad = [
        "enabled = true, half_open_probes = 1, success_threshold = 2",
        "enabled = true, half_open_probes = 0, success_threshold = 0",
    ];
    let good = [
        "enabled = true, half_open_probes = 2, success_threshold = 2",
        "enabled = false, half_open_probes = 1, success_threshold = 5",
    ];
    let check = |breaker: &str| {
        std::fs::write(&cfg, b698_config(free_port(), breaker, "v")).unwrap();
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
        (out.status.code(), all)
    };
    for breaker in bad {
        let (code, all) = check(breaker);
        assert_eq!(code, Some(1), "{breaker}: veil -t:\n{all}");
        assert!(all.contains(reason), "{breaker}: veil -t:\n{all}");
        assert!(all.contains("'b698'"), "{breaker}: veil -t:\n{all}");
        // 起動も同じ理由で止まる
        let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
        let status = veil.wait_exit(Duration::from_secs(30));
        let log = veil.log();
        let status = status.unwrap_or_else(|| panic!("{breaker}: veil kept running:\n{log}"));
        assert_eq!(status.code(), Some(1), "{breaker}: exit {status:?}:\n{log}");
        assert!(
            log.lines()
                .any(|l| l.contains("Config load error") && l.contains(reason)),
            "{breaker}: no load error line:\n{log}"
        );
    }
    for breaker in good {
        let (code, all) = check(breaker);
        assert_eq!(code, Some(0), "{breaker}: veil -t:\n{all}");
    }

    // リロード: 誤りの設定は拒まれ、前の設定で応え続ける。その後の正しい設定は通る
    let port = free_port();
    std::fs::write(&cfg, b698_config(port, good[0], "v1")).unwrap();
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let body = || http1_get(port, "/x").map(|r| (r.status, r.text()));
    assert_eq!(body().unwrap(), (200, "v1".to_string()));
    std::fs::write(&cfg, b698_config(port, bad[0], "v2")).unwrap();
    veil.sighup();
    let rejected = wait_until(Duration::from_secs(10), || {
        veil.log()
            .lines()
            .any(|l| l.contains("Failed to reload configuration") && l.contains(reason))
    });
    assert!(rejected, "reload was not rejected:\n{}", veil.log());
    assert_eq!(body().unwrap(), (200, "v1".to_string()), "{}", veil.log());
    std::fs::write(&cfg, b698_config(port, good[0], "v3")).unwrap();
    veil.sighup();
    let applied = wait_until(Duration::from_secs(10), || {
        body().is_ok_and(|b| b == (200, "v3".to_string()))
    });
    assert!(applied, "valid reload was not applied:\n{}", veil.log());
}

/// B-699 の試験の HTTP/2 の上流（`tls` があれば TLS〈ALPN h2〉、無ければ h2c）。`/big` を含むパスには 32 MiB の本文、ほかには
/// `ok` を返す
#[cfg(unix)]
fn b699_spawn_h2_upstream(tls: Option<Arc<rustls::ServerConfig>>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let big = Bytes::from(vec![b'b'; 32 * 1024 * 1024]);
    let mut incoming = tokio_incoming_until_test_end(l);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(tcp) = incoming.recv().await {
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                let (tls, big) = (tls.clone(), big.clone());
                tokio::spawn(async move {
                    async fn serve<T>(io: T, big: Bytes)
                    where
                        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
                    {
                        let Ok(mut conn) = h2::server::handshake(io).await else {
                            return;
                        };
                        while let Some(Ok((req, mut respond))) = conn.accept().await {
                            let body = if req.uri().path().contains("/big") {
                                big.clone()
                            } else {
                                Bytes::from_static(b"ok")
                            };
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-length", body.len())
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let _ = send.send_data(body, true);
                            }
                        }
                    }
                    match tls {
                        Some(config) => {
                            let acceptor = tokio_rustls::TlsAcceptor::from(config);
                            if let Ok(io) = acceptor.accept(tcp).await {
                                serve(io, big).await;
                            }
                        }
                        None => serve(tcp, big).await,
                    }
                });
            }
        });
    });
    port
}

/// B-699: HTTP/2 の上流（h2c・`http2 = "on"` の TLS）への HTTP/1.1 の中継で、応答の見出しを受けた後にクライアントが去っても
/// （書けなかった）、上流の失敗に数えない（上流のステータスで記録する。HTTP/1.1 の上流の中継と同じ）。以前は `None` を返して
/// 上流の失敗に数え、クライアントが健全な上流のサーキットブレーカーを開かせ得た。
///
/// サーキットブレーカー（`failure_threshold = 2`）と外れ値の排除のある 2 つのグループへ、32 MiB の応答の見出しだけを読んで
/// 閉じる（未読のバイトを残して閉じるので RST になる）要求を 3 回ずつ送る。上流のステータス（200）で 6 回記録され、その後の
/// 要求が 200、ブレーカーが開かず、排除されないこと
#[cfg(unix)]
#[test]
fn b699_client_leaving_after_the_head_is_not_an_upstream_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let h2c = b699_spawn_h2_upstream(None);
    let (config, ca) = upstream_tls_server_config(dir.path());
    let mut config = (*config).clone();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tls_up = b699_spawn_h2_upstream(Some(Arc::new(config)));
    let guard = r#"
circuit_breaker = { enabled = true, failure_threshold = 2, failure_window_secs = 60, open_duration_secs = 120 }
outlier_detection = { enabled = true, error_rate_threshold = 0.5, interval_secs = 10, base_ejection_time_secs = 120, max_ejection_percent = 100 }
"#;
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b699c"]
servers = [{{ url = "http://127.0.0.1:{h2c}", use_h2c = true }}]
{guard}
[upstreams."b699t"]
servers = [{{ url = "https://127.0.0.1:{tls_up}", http2 = "on" }}]
tls_ca = "{ca}"
{guard}
[[route]]
[route.conditions]
path = "/c/*"
[route.action]
type = "Proxy"
upstream = "b699c"

[[route]]
[route.conditions]
path = "/t/*"
[route.action]
type = "Proxy"
upstream = "b699t"
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    for group in ["c", "t"] {
        for i in 0..3 {
            let mut s = connect(ports.clear).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let req = format!("GET /{group}/big-{i} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let (mut raw, mut tmp) = (Vec::new(), [0u8; 4096]);
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut tmp) {
                    Ok(n) if n > 0 => raw.extend_from_slice(&tmp[..n]),
                    other => panic!("/{group}/big-{i}: no head ({other:?})\n{}", veil.log()),
                }
            }
            assert!(
                raw.starts_with(b"HTTP/1.1 200"),
                "/{group}/big-{i}: {:?}\n{}",
                String::from_utf8_lossy(&raw[..raw.len().min(200)]),
                veil.log()
            );
            // 未読のバイトを残して閉じる（RST）
            drop(s);
        }
    }
    // 6 要求が上流のステータスで記録される（以前は記録せずに上流の失敗に数えた）
    let recorded = wait_until(Duration::from_secs(20), || {
        http1_get(ports.clear, "/__metrics")
            .is_ok_and(|r| requests_with_status(&r.text(), 200) >= 6)
    });
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    assert!(recorded, "{metrics}\n{}", veil.log());
    for group in ["c", "t"] {
        let r = http1_get(ports.clear, &format!("/{group}/ok")).unwrap();
        assert_eq!(r.status, 200, "/{group}: {}", veil.log());
    }
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    for group in ["b699c", "b699t"] {
        let state = format!("veil_circuit_breaker_state{{upstream=\"{group}\"}} 0");
        assert!(metrics.contains(&state), "{state} missing\n{metrics}");
        let opened = format!("veil_circuit_breaker_open_total{{upstream=\"{group}\"}}");
        assert!(!metrics.contains(&opened), "{group} opened\n{metrics}");
        let label = format!("upstream=\"{group}\"");
        assert!(
            !metrics
                .lines()
                .any(|l| l.starts_with("veil_outlier_ejected{")
                    && l.contains(&label)
                    && l.ends_with(" 1")),
            "{group} ejected\n{metrics}"
        );
    }
}

/// B-697・B-707 の試験の上流（平文か、`tls` の証明書の TLS）。要求の本文（`Content-Length`・chunked）を終わりまで読んでから
/// 200 を返す（keep-alive。本文は受け取った本文のバイト数）。`/hold-` を含むパスは、見出しを読んだら本文を読まずに 60 秒黙る
/// （本文を読まなくなった上流）
#[cfg(unix)]
fn b707_spawn_upstream(tls: Option<&Path>) -> (u16, Option<std::path::PathBuf>) {
    let (config, ca) = match tls {
        Some(dir) => {
            let (config, ca) = upstream_tls_server_config(dir);
            (Some(config), Some(ca))
        }
        None => (None, None),
    };
    /// `buf` が `done` を満たすまで読む（満たした位置を返す。読めなくなったら `None`）
    fn fill(
        stream: &mut dyn B592Stream,
        buf: &mut Vec<u8>,
        tmp: &mut [u8],
        done: &dyn Fn(&[u8]) -> Option<usize>,
    ) -> Option<usize> {
        loop {
            if let Some(n) = done(buf) {
                return Some(n);
            }
            match stream.read(tmp) {
                Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                _ => return None,
            }
        }
    }
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(s) = s else { continue };
            let config = config.clone();
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let mut stream: Box<dyn B592Stream> = match config {
                    Some(config) => {
                        let Ok(c) = rustls::ServerConnection::new(config) else {
                            return;
                        };
                        Box::new(rustls::StreamOwned::new(c, s))
                    }
                    None => Box::new(s),
                };
                let (mut buf, mut tmp) = (Vec::new(), vec![0u8; 64 * 1024]);
                loop {
                    let Some(end) = fill(&mut *stream, &mut buf, &mut tmp, &|b| {
                        b.windows(4).position(|w| w == b"\r\n\r\n").map(|e| e + 4)
                    }) else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    buf.drain(..end);
                    if head.contains("/hold-") {
                        std::thread::sleep(Duration::from_secs(60));
                        return;
                    }
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok());
                    let body = if let Some(n) = length {
                        let Some(n) = fill(&mut *stream, &mut buf, &mut tmp, &|b| {
                            (b.len() >= n).then_some(n)
                        }) else {
                            return;
                        };
                        n
                    } else if head.contains("transfer-encoding: chunked") {
                        // 本文は `a` だけなので、終端は先頭の `0\r\n\r\n` か `\r\n0\r\n\r\n` だけ
                        let Some(n) = fill(&mut *stream, &mut buf, &mut tmp, &|b| {
                            if b.starts_with(b"0\r\n\r\n") {
                                return Some(5);
                            }
                            b.windows(7)
                                .position(|w| w == b"\r\n0\r\n\r\n")
                                .map(|e| e + 7)
                        }) else {
                            return;
                        };
                        n
                    } else {
                        0
                    };
                    buf.drain(..body);
                    let text = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    if stream
                        .write_all(reply.as_bytes())
                        .and_then(|()| stream.flush())
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (port, ca)
}

/// B-697・B-707 の試験の h2c の上流。要求の本文を終わりまで読んでから 200（本文は受け取ったバイト数）を返す
#[cfg(unix)]
fn b707_spawn_h2c_upstream() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut incoming = tokio_incoming_until_test_end(l);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(tcp) = incoming.recv().await {
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            let mut got = 0usize;
                            while let Some(chunk) = body.data().await {
                                let Ok(chunk) = chunk else { return };
                                got += chunk.len();
                                let _ = body.flow_control().release_capacity(chunk.len());
                            }
                            let text = Bytes::from(got.to_string());
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-length", text.len())
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let _ = send.send_data(text, true);
                            }
                        });
                    }
                });
            }
        });
    });
    port
}

/// B-697・B-707 の試験のルートの本文の期限。本文は送り終えるまでこの 2 倍かかり、片と片の間隔はこの 1/5 以下（重い
/// ゲストでクライアントが遅れても届き続ける形を保つ。B-972。5 秒未満なので veil は正確な時刻から数える。B-982）
#[cfg(unix)]
const B707_LIMIT: Duration = Duration::from_secs(2);

/// B-697・B-707 の試験の本文の送り方
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum B707Body {
    /// 16 KiB を 65ms ごとに 64 回（約 4 秒。本文の期限 2 秒の 2 倍）: 200
    Steady,
    /// 1 バイトを 400ms ごとに 11 回（約 4 秒。期限より短い間隔で届き続ける）: 200
    Trickle,
    /// 1 回目だけ送って止まる: 期限（2 秒）の後に 408
    Stall,
    /// 1 回目を送り、1.5 秒止まってから残りを送る（期限 0 のルート。0 はルートの値なし〈30 秒〉で、すぐの 408 にしない）: 200
    Pause,
}

/// B-697・B-707 の試験の要求を 1 つ送る（平文のクライアント。`chunked` なら chunked、そうでなければ `Content-Length`）。
/// 戻り値は (読めたバイト列, 最後に書いてから応答の最初のバイトまでの時間, 書き込みの間隔の最大)。間隔は前の書き込みの
/// 始まりから次の書き込みの終わりまで（眠りと write の時間を含む）で、veil の側で本文が届かなかった時間はこれを超えない
/// と見る。期限の近くまで空いた回は、クライアントの側が遅れたので判定に使わない（B-972）
#[cfg(unix)]
fn b707_upload(
    port: u16,
    path: &str,
    chunked: bool,
    body: B707Body,
    extra: &str,
) -> (Vec<u8>, Option<Duration>, Duration) {
    let (pieces, size, gap) = match body {
        B707Body::Steady => (64, 16 * 1024, Duration::from_millis(65)),
        B707Body::Trickle => (11, 1, Duration::from_millis(400)),
        B707Body::Stall => (8, 1, Duration::ZERO),
        B707Body::Pause => (2, 1024, Duration::from_millis(1500)),
    };
    let mut s = connect(port).unwrap();
    // ソケットの設定は書く前に行う。サーバは本文の期限で先に閉じることがあり、BSD は相手にリセットされた接続への
    // `setsockopt` に溜まったエラー（ECONNRESET）を返す（B-935）
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let framing = if chunked {
        "Transfer-Encoding: chunked".to_string()
    } else {
        format!("Content-Length: {}", pieces * size)
    };
    let head = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\n{extra}{framing}\r\n\r\n");
    let piece = |last: bool| {
        let data = vec![b'a'; size];
        let mut out = Vec::new();
        if chunked {
            out.extend_from_slice(format!("{size:x}\r\n").as_bytes());
            out.extend_from_slice(&data);
            out.extend_from_slice(b"\r\n");
            if last {
                out.extend_from_slice(b"0\r\n\r\n");
            }
        } else {
            out.extend_from_slice(&data);
        }
        out
    };
    let mut previous = std::time::Instant::now();
    let mut max_gap = Duration::ZERO;
    let mut wrote = s.write_all(head.as_bytes()).is_ok();
    let sends = if body == B707Body::Stall { 1 } else { pieces };
    for i in 0..sends {
        if i > 0 {
            std::thread::sleep(gap);
        }
        if wrote {
            let started = std::time::Instant::now();
            wrote = s.write_all(&piece(i + 1 == pieces)).is_ok();
            max_gap = max_gap.max(previous.elapsed());
            previous = started;
        }
    }
    let last_write = std::time::Instant::now();
    let (mut raw, mut tmp, mut first) = (Vec::new(), [0u8; 4096], None);
    loop {
        match s.read(&mut tmp) {
            Ok(n) if n > 0 => {
                first.get_or_insert_with(|| last_write.elapsed());
                raw.extend_from_slice(&tmp[..n]);
                // 1 つの応答を読み終えたら終える（keep-alive の 200 は閉じない）
                if b707_response_complete(&raw) {
                    break;
                }
            }
            _ => break,
        }
    }
    (raw, first, max_gap)
}

/// `raw` が `Content-Length` のある応答 1 つを読み終えたか
#[cfg(unix)]
fn b707_response_complete(raw: &[u8]) -> bool {
    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    head.lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .is_some_and(|n| raw.len() >= end + 4 + n)
}

/// B-697・B-707: HTTP/1.1 の要求の本文の期限（ルートの `client_body_timeout_secs`）は、全部の経路で「本文が届かなくなって
/// から」の期限（利用者の文書・HTTP/2・HTTP/3・nginx の `client_body_timeout` と同じ）。期限の 2 倍かかる本文も、期限より短い
/// 間隔で少しずつ届く本文も終わりまで中継し、止まった本文は期限の後に 408 で、上流の失敗に数えない。期限 0 はルートの値なし
/// （30 秒）で、すぐの 408 にしない。
///
/// 以前: `Content-Length` の本文はユーザー空間の中継（TLS のクライアント・圧縮・溜める・TLS の上流）が中継の全体に期限を
/// 掛け（B-632 から）、W17a の 3〜4 段目で splice の経路と chunked の本文も全体の期限にした（期限より長いアップロードが 408、
/// 期限 0 は届くのを待たない 408）。h2c の上流の経路は固定の 30 秒で、止まった本文は 400 だった。
///
/// ルート（期限 2 秒 = `B707_LIMIT`）: `/p/`（平文の上流。`Content-Length` は Linux では splice の経路、chunked はユーザー空間）・`/u/`（圧縮
/// のあるルート〈`Accept-Encoding: gzip`〉: ユーザー空間の `Content-Length`）・`/b/`（`buffering = "full"`）・`/t/`（TLS の
/// 上流）・`/c/`（h2c の上流: 本文を全部読んでから送る経路）。それぞれへ `Content-Length`・chunked × 届き続ける・少しずつ
/// 届く・止まる。`/z/`（期限 0）へ 1.5 秒止まる本文。グループのサーキットブレーカーは `failure_threshold = 1`（1 回でも上流の
/// 失敗に数えれば開く）。
///
/// `/r/`（`Respond` のルート。本文を使わないルートは応える前に本文を読み捨てる）も同じ: 届き続ける本文は 200、止まった本文は
/// 期限の後に 408（W17a の 6 段目。以前は固定の 30 秒を待って 400）
///
/// 408 が来てはいけない場合に 408（か応答なし = 閉じられて読めない）になり、クライアントの書き込みの間隔が期限の 7 割以上
/// 空いていた回は、判定できないのでその場合だけやり直す（3 回まで。B-972: 重い NetBSD のゲストで間隔が 1.228 秒になり、
/// 期限 1 秒の veil が正しく 408 にした）
#[cfg(unix)]
#[test]
fn b697_b707_request_body_timeout_is_idle_on_every_h1_path() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, _) = b707_spawn_upstream(None);
    let (tls_up, ca) = b707_spawn_upstream(Some(dir.path()));
    let ca = ca.unwrap();
    let h2c = b707_spawn_h2c_upstream();
    let guard = "circuit_breaker = { enabled = true, failure_threshold = 1, failure_window_secs = 60, open_duration_secs = 120 }";
    let limit = B707_LIMIT.as_secs();
    let route = |name: &str, timeout: u64, extra: &str| {
        format!(
            r#"
[[route]]
[route.conditions]
path = "/{name}/*"
[route.action]
type = "Proxy"
upstream = "b707{name}"
[route.security]
client_body_timeout_secs = {timeout}
{extra}
"#
        )
    };
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b707p"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707u"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707b"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707t"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"
{guard}
[upstreams."b707c"]
servers = [{{ url = "http://127.0.0.1:{h2c}", use_h2c = true }}]
{guard}
[upstreams."b707z"]
servers = ["http://127.0.0.1:{up}"]
{guard}
{p}{u}{b}{t}{c}{z}
[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
[route.security]
client_body_timeout_secs = {limit}
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
        p = route("p", limit, ""),
        u = route(
            "u",
            limit,
            "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 100"
        ),
        b = route("b", limit, "[route.buffering]\nmode = \"full\""),
        t = route("t", limit, ""),
        c = route("c", limit, ""),
        z = route("z", 0, ""),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let mut runs = Vec::new();
    let mut want_408 = 0;
    for group in ["p", "u", "b", "t", "c", "z", "r"] {
        let bodies: &[B707Body] = if group == "z" {
            &[B707Body::Pause]
        } else {
            &[B707Body::Steady, B707Body::Trickle, B707Body::Stall]
        };
        for &body in bodies {
            for chunked in [false, true] {
                if body == B707Body::Stall {
                    want_408 += 1;
                }
                let path = format!("/{group}/b707-{body:?}-{chunked}");
                let extra = if group == "u" {
                    "Accept-Encoding: gzip\r\n"
                } else {
                    ""
                };
                // これ以上の間隔が空いた回は判定に使わない（期限 0 の `/z/` は 30 秒の 7 割）
                let late = if group == "z" {
                    Duration::from_secs(21)
                } else {
                    B707_LIMIT * 7 / 10
                };
                runs.push(std::thread::spawn(move || {
                    // 判定できなかった回の (ステータス, 書き込みの間隔の最大)
                    let mut undetermined = Vec::new();
                    loop {
                        let (raw, first, max_gap) =
                            b707_upload(ports.clear, &path, chunked, body, extra);
                        let statuses = b599_statuses(&raw);
                        if body != B707Body::Stall
                            && matches!(statuses.as_slice(), [] | [408])
                            && max_gap >= late
                            && undetermined.len() < 2
                        {
                            eprintln!("{path}: undetermined {statuses:?} max_gap={max_gap:?}");
                            undetermined.push((statuses, max_gap));
                            continue;
                        }
                        return (path, body, raw, first, max_gap, undetermined);
                    }
                }));
            }
        }
    }
    let mut failures = Vec::new();
    // 判定できなかった回のうち、408 が見えた数と、応答を読めなかった数（veil が 408 に数えたかは分からない）
    let (mut late_408, mut late_lost) = (0, 0);
    for run in runs {
        let (path, body, raw, first, max_gap, undetermined) = run.join().unwrap();
        for (statuses, _) in &undetermined {
            if statuses.is_empty() {
                late_lost += 1;
            } else {
                late_408 += 1;
            }
        }
        let statuses = b599_statuses(&raw);
        let ok = match body {
            B707Body::Stall => {
                // 期限（1 秒）の後・固定の 30 秒よりずっと前
                statuses == [408]
                    && first.is_some_and(|t| {
                        t >= Duration::from_millis(500) && t < Duration::from_secs(8)
                    })
            }
            _ => statuses == [200],
        };
        if !ok {
            failures.push(format!(
                "{path} ({body:?}): {statuses:?} after {first:?}, max_gap={max_gap:?}, \
                 undetermined={undetermined:?}: {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(300)])
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    for group in ["b707p", "b707u", "b707b", "b707t", "b707c", "b707z"] {
        let state = format!("veil_circuit_breaker_state{{upstream=\"{group}\"}} 0");
        assert!(metrics.contains(&state), "{state} missing\n{metrics}");
        let opened = format!("veil_circuit_breaker_open_total{{upstream=\"{group}\"}}");
        assert!(!metrics.contains(&opened), "{group} opened\n{metrics}");
    }
    let got_408 = requests_with_status(&metrics, 408);
    let want = want_408 + late_408;
    assert!(
        (want..=want + late_lost).contains(&got_408),
        "408: {got_408}, want {want} (+{late_lost})\n{metrics}"
    );
    assert_eq!(requests_with_status(&metrics, 502), 0, "{metrics}");
}

/// B-983: 本文の途中で veil が止まり（`SIGSTOP`。ホストの長い横取りの代わり）、止まっている間に残りが届いて、期限（1 秒）を
/// 過ぎてから動き出しても、届いている本文は 408 にならない。直す前の io_uring は、刈り取っていない完了より期限が勝つことが
/// あった（14 回中 2 回）
///
/// 前半を送ってから `SIGSTOP` までが期限を超えた回は、止める前の 408 が正しいので判定できない。その時だけやり直す（3 回まで。
/// B-972）。期限（1 秒）と停止（1.5 秒）は前の値のまま: 直しを外した veil がこの試験で赤になるのは確率的で、値を変えると
/// 捕まえる力が変わり得る（決定的に縛るのは単体の `b983_a_completion_not_reaped_yet_beats_the_expired_timer`）
#[cfg(unix)]
#[test]
fn b983_body_that_arrived_while_veil_was_stopped_is_not_408() {
    const LIMIT: Duration = Duration::from_secs(1);
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, _) = b707_spawn_upstream(None);
    let (tls_up, ca) = b707_spawn_upstream(Some(dir.path()));
    let ca = ca.unwrap();
    let h2c = b707_spawn_h2c_upstream();
    let route = |name: &str, extra: &str| {
        format!(
            r#"
[[route]]
[route.conditions]
path = "/{name}/*"
[route.action]
type = "Proxy"
upstream = "b983{name}"
[route.security]
client_body_timeout_secs = {limit}
{extra}
"#,
            limit = LIMIT.as_secs()
        )
    };
    let config = format!(
        r#"{listeners}
[upstreams."b983p"]
servers = ["http://127.0.0.1:{up}"]
[upstreams."b983u"]
servers = ["http://127.0.0.1:{up}"]
[upstreams."b983b"]
servers = ["http://127.0.0.1:{up}"]
[upstreams."b983t"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"
[upstreams."b983c"]
servers = [{{ url = "http://127.0.0.1:{h2c}", use_h2c = true }}]
{p}{u}{b}{t}{c}
[[route]]
[route.conditions]
path = "/r/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
[route.security]
client_body_timeout_secs = {limit}
"#,
        listeners = listeners_toml(ports, &cert, &key),
        ca = tp(&ca),
        p = route("p", ""),
        u = route(
            "u",
            "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 100"
        ),
        b = route("b", "[route.buffering]\nmode = \"full\""),
        t = route("t", ""),
        c = route("c", ""),
        limit = LIMIT.as_secs(),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    let data = vec![b'a'; 1024];
    let chunk = [b"400\r\n".as_slice(), &data, b"\r\n"].concat();
    for attempt in 1.. {
        let mut conns = Vec::new();
        let first_sent = std::time::Instant::now();
        for group in ["p", "u", "b", "t", "c", "r"] {
            for chunked in [false, true] {
                let mut s = connect(ports.clear).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let path = format!("/{group}/b983-{chunked}");
                let extra = if group == "u" {
                    "Accept-Encoding: gzip\r\n"
                } else {
                    ""
                };
                let framing = if chunked {
                    "Transfer-Encoding: chunked"
                } else {
                    "Content-Length: 2048"
                };
                let head =
                    format!("POST {path} HTTP/1.1\r\nHost: localhost\r\n{extra}{framing}\r\n\r\n");
                s.write_all(head.as_bytes()).unwrap();
                s.write_all(if chunked { &chunk } else { &data }).unwrap();
                conns.push((path, chunked, s));
            }
        }
        // veil が前半を読んで、次の片を待つ所まで進むのを待つ
        std::thread::sleep(Duration::from_millis(400));
        // SAFETY: 自分で起こした veil の子プロセスへ信号を送る
        assert_eq!(unsafe { libc::kill(veil.pid(), libc::SIGSTOP) }, 0);
        let before_stop = first_sent.elapsed();
        let mut wrote = Vec::new();
        for (_, chunked, s) in &mut conns {
            let rest = if *chunked {
                [chunk.as_slice(), b"0\r\n\r\n"].concat()
            } else {
                data.clone()
            };
            wrote.push(s.write_all(&rest).is_ok());
        }
        std::thread::sleep(Duration::from_millis(1500));
        // SAFETY: 同上
        assert_eq!(unsafe { libc::kill(veil.pid(), libc::SIGCONT) }, 0);
        let mut failures = Vec::new();
        // 失敗が 408 か応答なしだけか（クライアントの遅れで説明できる形）
        let mut only_timeouts = true;
        for ((path, _, mut s), wrote) in conns.into_iter().zip(wrote) {
            let (mut raw, mut tmp) = (Vec::new(), [0u8; 4096]);
            while !b707_response_complete(&raw) {
                match s.read(&mut tmp) {
                    Ok(n) if n > 0 => raw.extend_from_slice(&tmp[..n]),
                    _ => break,
                }
            }
            let statuses = b599_statuses(&raw);
            if statuses != [200] || !wrote {
                only_timeouts &= matches!(statuses.as_slice(), [] | [408]);
                failures.push(format!("{path}: {statuses:?} wrote={wrote}"));
            }
        }
        if failures.is_empty() {
            break;
        }
        assert!(
            only_timeouts && before_stop >= LIMIT && attempt < 3,
            "{failures:#?}\nfirst half to SIGSTOP: {before_stop:?}, attempt {attempt}\n{}",
            veil.log()
        );
        eprintln!("undetermined: first half to SIGSTOP took {before_stop:?}: {failures:?}");
    }
}

/// B-707: 要求の本文（`Content-Length`）を上流が読まなくなったら、上流への書き込みの待ち（`WRITE_TIMEOUT`、30 秒）の後に
/// 502 を返し、上流の失敗として記録する。クライアントは送り続けているので、本文の期限（1 秒。クライアントの読み取りの待ち
/// だけに掛かる）の 408 にしない。以前（W17a の 3〜4 段目）は中継の全体を本文の期限で包み、1 秒で 408 を返して記録しなかった
/// （splice の経路は v0.11.0 では記録した 502。ユーザー空間の中継は B-632 から 408 を成功に数えていた）。
///
/// ルート（期限 1 秒。上流は `/hold-` で見出しの後に本文を読まない）: `/sp/`（splice の経路）・`/su/`（圧縮のあるルート:
/// ユーザー空間）・`/sb/`（`buffering = "full"`）・`/st/`（TLS の上流）。グループのブレーカーは `failure_threshold = 1`。
///
/// 本文の大きさ（宣言 256 MiB。ルートの上限も 256 MiB に上げる。B-709 の前は HTTP/1.1 が 10 MiB を超える本文を経路を
/// 見る前に 413 にしたので、この試験は上流へ届かなかった）: クライアントが本文を送り終える前に、上流の側（上流の受信の
/// バッファ・veil の送信のバッファ・splice のパイプ）とクライアントの側（veil の受信のバッファ・クライアントの送信の
/// バッファ）を全部埋める必要がある。ループバックのバッファは自動で数 MiB まで育ち、合わせて 10 MiB を超え得るので、
/// 10 MiB 以下の本文では送り終えてしまい（上流への書き込みが止まらずに本文の終わりを待つだけになり）、試したいことを試せない
#[cfg(unix)]
#[test]
fn b707_upstream_that_stops_reading_the_body_is_an_upstream_failure() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let (up, _) = b707_spawn_upstream(None);
    let (tls_up, ca) = b707_spawn_upstream(Some(dir.path()));
    let ca = ca.unwrap();
    let guard = "circuit_breaker = { enabled = true, failure_threshold = 1, failure_window_secs = 60, open_duration_secs = 120 }";
    let route = |name: &str, extra: &str| {
        format!(
            r#"
[[route]]
[route.conditions]
path = "/{name}/*"
[route.action]
type = "Proxy"
upstream = "b707{name}"
[route.security]
client_body_timeout_secs = 1
max_request_body_size = 268435456
{extra}
"#
        )
    };
    let config = format!(
        r#"{listeners}
[prometheus]
enabled = true

[upstreams."b707sp"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707su"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707sb"]
servers = ["http://127.0.0.1:{up}"]
{guard}
[upstreams."b707st"]
servers = ["https://127.0.0.1:{tls_up}"]
tls_ca = "{ca}"
{guard}
{sp}{su}{sb}{st}"#,
        // B-909 の probe: この試験の veil だけログを debug にする
        listeners = listeners_toml(ports, &cert, &key).replace(
            &format!(
                "level = \"{}\"",
                std::env::var("PARITY_LOG").unwrap_or_else(|_| "warn".to_string())
            ),
            "level = \"debug\"",
        ),
        ca = tp(&ca),
        sp = route("sp", ""),
        su = route(
            "su",
            "[route.compression]\nenabled = true\npreferred_encodings = [\"gzip\"]\nmin_size = 100"
        ),
        sb = route("sb", "[route.buffering]\nmode = \"full\""),
        st = route("st", ""),
    );
    let veil = spawn_config(dir.path(), ports, &config);
    eprintln!(
        "b909-probe: start unix={}",
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
    );
    let runs: Vec<_> = ["sp", "su", "sb", "st"]
        .into_iter()
        .map(|group| {
            std::thread::spawn(move || {
                let s = connect(ports.clear).unwrap();
                // 書き始める前に設定する（B-935）
                s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
                let extra = if group == "su" {
                    "Accept-Encoding: gzip\r\n"
                } else {
                    ""
                };
                let head = format!(
                    "POST /{group}/hold-b707 HTTP/1.1\r\nHost: localhost\r\n{extra}Content-Length: {}\r\n\r\n",
                    256u64 * 1024 * 1024
                );
                // 書き手: 書けなくなるまで全速で送り続ける（veil が上流を待つ間は書き込みが止まる）
                let mut w = s.try_clone().unwrap();
                let started = std::time::Instant::now();
                // B-909 の probe: 書けたバイトの合計と、最後に書けた時刻（始まりからのミリ秒）
                let wrote = Arc::new(AtomicU64::new(0));
                let last_write_ms = Arc::new(AtomicU64::new(0));
                let (count, last) = (wrote.clone(), last_write_ms.clone());
                let writer = std::thread::spawn(move || {
                    let record = |n: usize| {
                        count.fetch_add(n as u64, Ordering::Relaxed);
                        last.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                    };
                    if w.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    record(head.len());
                    // 中身は全部同じなので、部分的な書き込みの後も先頭から書けばよい
                    let block = vec![b'a'; 64 * 1024];
                    loop {
                        match w.write(&block) {
                            Ok(n) if n > 0 => record(n),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            _ => break,
                        }
                    }
                });
                // B-909 の probe: 5 秒ごとに（経過秒, 書けたバイト）を控える（読み手が終わったら止まる）
                let (stop, stopped) = std::sync::mpsc::channel::<()>();
                let count = wrote.clone();
                let watcher = std::thread::spawn(move || {
                    let mut progress = Vec::new();
                    while stopped.recv_timeout(Duration::from_secs(5))
                        == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    {
                        progress.push((started.elapsed().as_secs(), count.load(Ordering::Relaxed)));
                    }
                    progress
                });
                let mut s = s;
                let (mut raw, mut tmp) = (Vec::new(), [0u8; 4096]);
                loop {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => {
                            raw.extend_from_slice(&tmp[..n]);
                            if b707_response_complete(&raw) {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                let took = started.elapsed();
                drop(stop);
                let progress = watcher.join().unwrap();
                // 読み終えた時点の値（`shutdown` の後の書き込みを含めない）
                let bytes = wrote.load(Ordering::Relaxed);
                let last_write_at = Duration::from_millis(last_write_ms.load(Ordering::Relaxed));
                let _ = s.shutdown(std::net::Shutdown::Both);
                let _ = writer.join();
                (group, raw, took, (bytes, last_write_at, progress))
            })
        })
        .collect();
    let mut failures = Vec::new();
    let mut slow = false;
    for run in runs {
        let (group, raw, took, (bytes, last_write_at, progress)) = run.join().unwrap();
        let statuses = b599_statuses(&raw);
        eprintln!(
            "b909-probe: /{group}: statuses={statuses:?} took={took:?} wrote={bytes} last_write_at={last_write_at:?} progress={progress:?}"
        );
        slow |= took > Duration::from_secs(45);
        if statuses != [502] {
            failures.push(format!(
                "/{group}: {statuses:?} after {took:?}: {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(300)])
            ));
        }
    }
    if slow {
        for line in veil.log().lines() {
            eprintln!("b909-probe-log: {line}");
        }
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
    let metrics = http1_get(ports.clear, "/__metrics").unwrap().text();
    for group in ["b707sp", "b707su", "b707sb", "b707st"] {
        // 上流の失敗として記録された（`failure_threshold = 1` で開いた）
        let state = format!("veil_circuit_breaker_state{{upstream=\"{group}\"}} 1");
        assert!(metrics.contains(&state), "{state} missing\n{metrics}");
    }
    assert_eq!(requests_with_status(&metrics, 408), 0, "{metrics}");
}

/// B-709 の試験の上流（平文の HTTP/1.1）。要求の本文（`Content-Length`・chunked。HTTP/2・HTTP/3 の要求は veil が chunked で
/// 送る）を溜めずに終わりまで読み、受け取った本文のバイト数（chunked は枠を除いた数）を本文にして 200 を返す（keep-alive）
#[cfg(unix)]
fn b709_spawn_upstream() -> u16 {
    use std::io::{BufRead, BufReader};
    /// `r` から `n` バイト読み捨てる（読み切れなければ `false`）
    fn skip(r: &mut BufReader<std::net::TcpStream>, n: u64) -> bool {
        std::io::copy(&mut r.take(n), &mut std::io::sink()).is_ok_and(|m| m == n)
    }
    /// 1 行（CRLF まで）。読めなければ `None`
    fn line(r: &mut BufReader<std::net::TcpStream>) -> Option<String> {
        let mut l = String::new();
        match r.read_line(&mut l) {
            Ok(n) if n > 0 => Some(l),
            _ => None,
        }
    }
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(s) = s else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                let Ok(mut w) = s.try_clone() else { return };
                let mut r = BufReader::with_capacity(256 * 1024, s);
                loop {
                    let mut head = String::new();
                    loop {
                        let Some(l) = line(&mut r) else { return };
                        if l == "\r\n" {
                            break;
                        }
                        head.push_str(&l.to_ascii_lowercase());
                    }
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let body = if let Some(n) = length {
                        if !skip(&mut r, n) {
                            return;
                        }
                        n
                    } else if head.contains("transfer-encoding: chunked") {
                        let mut total = 0u64;
                        loop {
                            let Some(l) = line(&mut r) else { return };
                            let size = l.trim().split(';').next().unwrap_or("");
                            let Ok(size) = u64::from_str_radix(size, 16) else {
                                return;
                            };
                            if size == 0 {
                                // トレーラ（あれば）と空行
                                loop {
                                    let Some(t) = line(&mut r) else { return };
                                    if t == "\r\n" {
                                        break;
                                    }
                                }
                                break;
                            }
                            if !skip(&mut r, size + 2) {
                                return;
                            }
                            total += size;
                        }
                        total
                    } else {
                        0
                    };
                    let text = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    if w.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// B-709 の試験の要求を 1 つ送る。`proto` は `h1`（平文）・`h1s`（TLS）・`h2`（TLS の HTTP/2）・`h3`。`Content-Length: len`
/// を付け、`send_body` なら本文（`a` を `len` バイト）を送る（断られるはずの要求は見出しだけ送って応答を待つ）。戻り値は
/// (ステータス, 応答の本文)。上流（[`b709_spawn_upstream`]）は本文を終わりまで受け取り、受け取ったバイト数を本文にして返す
#[cfg(unix)]
fn b709_upload(
    proto: &str,
    ports: Ports,
    path: &str,
    len: usize,
    send_body: bool,
) -> Result<(u16, String), String> {
    const BLOCK: usize = 1024 * 1024;
    if proto == "h1" || proto == "h1s" {
        let tls = proto == "h1s";
        let mut s = b600_connect(if tls { ports.tls } else { ports.clear }, tls);
        let head =
            format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len}\r\n\r\n");
        s.write_all(head.as_bytes())
            .and_then(|()| s.flush())
            .map_err(|e| format!("writing the head failed: {e}"))?;
        // 書けなくなっても（断られて閉じられた）応答は読む
        let mut write_failed = None;
        if send_body {
            let block = vec![b'a'; BLOCK];
            let mut left = len;
            while left > 0 {
                let n = left.min(BLOCK);
                if let Err(e) = s.write_all(&block[..n]).and_then(|()| s.flush()) {
                    write_failed = Some(e.to_string());
                    break;
                }
                left -= n;
            }
        }
        let mut raw = Vec::new();
        let read = b600_read_until(&mut *s, &mut raw, b707_response_complete);
        let Some(&status) = b599_statuses(&raw).first() else {
            return Err(format!(
                "no response ({read:?}; write: {write_failed:?}): {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(300)])
            ));
        };
        let body = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|e| String::from_utf8_lossy(&raw[e + 4..]).into_owned())
            .unwrap_or_default();
        return Ok((status, body));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    if proto == "h2" {
        let run = async {
            let mut client = h2_connect(true, ports.tls).await?;
            let headers = [("content-length".to_string(), len.to_string())];
            let req = h2_request(true, ports.tls, "POST", path, &headers);
            let (resp, mut send) = client.send_request(req, false).map_err(|e| e.to_string())?;
            if send_body {
                send.send_data(Bytes::from(vec![b'a'; len]), true)
                    .map_err(|e| e.to_string())?;
            }
            let resp = resp.await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let mut out = Vec::new();
            if send_body {
                let mut body = resp.into_body();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.map_err(|e| e.to_string())?;
                    let _ = body.flow_control().release_capacity(chunk.len());
                    out.extend_from_slice(&chunk);
                }
            } else {
                send.send_reset(h2::Reason::CANCEL);
            }
            Ok::<_, String>((status, String::from_utf8_lossy(&out).into_owned()))
        };
        return rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), run)
                .await
                .map_err(|_| "timed out".to_string())?
        });
    }
    #[cfg(feature = "http3")]
    {
        let run = async {
            let (_endpoint, mut send) = h3_connect(ports.tls).await?;
            let cl = len.to_string();
            let req = h3_request(ports.tls, "POST", path, &[("content-length", cl.as_str())]);
            let mut s = send.send_request(req).await.map_err(|e| e.to_string())?;
            if send_body {
                let block = Bytes::from(vec![b'a'; BLOCK]);
                let mut left = len;
                while left > 0 {
                    let n = left.min(BLOCK);
                    s.send_data(block.slice(..n))
                        .await
                        .map_err(|e| e.to_string())?;
                    left -= n;
                }
                s.finish().await.map_err(|e| e.to_string())?;
            }
            let resp = s.recv_response().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let mut out = Vec::new();
            if send_body {
                while let Some(mut chunk) = s.recv_data().await.map_err(|e| e.to_string())? {
                    let n = chunk.remaining();
                    out.extend_from_slice(&chunk.copy_to_bytes(n));
                }
            } else {
                s.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
            }
            Ok::<_, String>((status, String::from_utf8_lossy(&out).into_owned()))
        };
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), run)
                .await
                .map_err(|_| "timed out".to_string())?
        })
    }
    #[cfg(not(feature = "http3"))]
    {
        Err(format!("{proto}: the http3 feature is disabled"))
    }
}

/// B-709: ルートの `max_request_body_size` を 10 MiB より上げれば、HTTP/1.1 でもそのルートは 10 MiB を超える
/// `Content-Length` の本文を受け取る（以前の HTTP/1.1 は経路を見る前に veil 全体の 10 MiB で 413 にした。HTTP/2・HTTP/3 は
/// 以前からルートの上限）。経路を見る前の断りは全ルートの上限の最大と比べ、リロードで決め直す。
///
/// ルート: `/big/`（32 MiB）・`/def/`（既定の 10 MiB）・`/later/`（はじめ既定、リロードで 48 MiB。全ルートの最大〈32 MiB〉を
/// 超える）。上流はどれも平文の HTTP/1.1（平文のクライアントの `Content-Length` の本文は Linux で splice の経路）。
/// HTTP/1.1 の平文・TLS、HTTP/2、HTTP/3 で: `/big/` は 20 MiB を受け取って上流へ全部届け、40 MiB は 413。`/def/` は 11 MiB
/// を 413。リロードの前の `/later/` は 40 MiB を 413、後は 40 MiB を受け取る
#[cfg(unix)]
#[test]
fn b709_a_route_can_raise_the_request_body_limit_above_10_mib() {
    const MIB: usize = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let ports = Ports::alloc();
    let up = b709_spawn_upstream();
    let listeners = listeners_toml(ports, &cert, &key);
    let config = |later: usize, ver: &str| {
        let proxy = |name: &str, limit: Option<usize>| {
            let security = limit
                .map(|n| format!("[route.security]\nmax_request_body_size = {n}\n"))
                .unwrap_or_default();
            format!(
                "\n[[route]]\n[route.conditions]\npath = \"/{name}/*\"\n[route.action]\ntype = \"Proxy\"\n\
                 url = \"http://127.0.0.1:{up}\"\n{security}"
            )
        };
        format!(
            "{listeners}{}{}{}\n[[route]]\n[route.conditions]\npath = \"/ver/*\"\n[route.action]\n\
             type = \"Respond\"\nstatus = 200\nbody = \"{ver}\"\n",
            proxy("big", Some(32 * MIB)),
            proxy("def", None),
            proxy("later", Some(later)),
        )
    };
    let cfg = dir.path().join("config.toml");
    let veil = spawn_config(dir.path(), ports, &config(10 * MIB, "v1"));
    let protos: &[&str] = if cfg!(feature = "http3") {
        &["h1", "h1s", "h2", "h3"]
    } else {
        &["h1", "h1s", "h2"]
    };
    let mut failures = Vec::new();
    let mut expect = |proto: &str, route: &str, len: usize, want: u16| {
        let path = format!("/{route}/b709-{proto}-{}", len / MIB);
        let send_body = want == 200;
        let got = b709_upload(proto, ports, &path, len, send_body);
        let ok = match &got {
            // 上流は本文を終わりまで受け取った（受け取ったバイト数を返す）
            Ok((200, body)) => want == 200 && *body == len.to_string(),
            Ok((status, _)) => *status == want,
            Err(_) => false,
        };
        if !ok {
            failures.push(format!(
                "{proto} {path} ({} MiB): expected {want}, got {got:?}",
                len / MIB
            ));
        }
    };
    for &proto in protos {
        expect(proto, "big", 20 * MIB, 200);
        expect(proto, "big", 40 * MIB, 413);
        expect(proto, "def", 11 * MIB, 413);
        expect(proto, "later", 40 * MIB, 413);
    }
    // リロードで `/later/` を全ルートの最大より上げる（経路を見る前の断りも新しい最大に従う）
    std::fs::write(&cfg, config(48 * MIB, "v2")).unwrap();
    veil.sighup();
    let reloaded = wait_until(Duration::from_secs(10), || {
        http1_get(ports.clear, "/ver/x").is_ok_and(|r| r.text() == "v2")
    });
    assert!(reloaded, "the reload was not applied\n{}", veil.log());
    for &proto in protos {
        expect(proto, "later", 40 * MIB, 200);
        expect(proto, "later", 49 * MIB, 413);
        expect(proto, "big", 33 * MIB, 413);
    }
    assert!(failures.is_empty(), "{failures:#?}\n{}", veil.log());
}
