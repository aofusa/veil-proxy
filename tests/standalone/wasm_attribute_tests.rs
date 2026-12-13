//! B-562・B-563・B-564: Proxy-Wasm のフィルタが読む接続・要求の大きさ・応答の出どころの属性の E2E（HTTP/1.1・h2c・
//! HTTP/2・HTTP/3）。
//!
//! 同じモジュールを 2 つの名前（`w1`・`w2`）で並べたルートへ要求を送り、次を確かめる:
//!
//! - 要求ヘッダの段の `source.address`・`source.port` はクライアントの本物のアドレスとポート（クライアントの側で読んだもの）、
//!   `destination.address`・`destination.port` はリスナーのアドレスとポート
//! - `request.size` は送った本文のバイト数、`request.total_size` はそれと要求ヘッダの大きさ（名前と値の長さの和。擬似ヘッダ
//!   〈HTTP/1.1 は要求の行と `Host` から作るもの〉を含む）の和。ログの段でも同じ値
//! - プロキシした応答のログの段の `response.code_details` は `via_upstream`
//! - 先のフィルタ（`w1`）が `proxy_send_local_response` に渡した details（空白は `_`）を、後のフィルタ（`w2`）のログの段も読める
//!
//! - どの属性の群も読めないモジュール（`request.path` だけを許す `w3`）だけのルートでは、接続・大きさ・出どころの属性は
//!   どれも値が無い。同じルートに `"*"` のモジュール（`w1`）が並べば、`w1` は全部を読める（`w3` は読めないまま）
//! - `allowed_properties` を変えたリロードは、リロードの後の要求から効く
//!
//! モジュールは値を共有データ（モジュールの名前ごと）に書き、`/<a|b|c>/dump/<キー>` で返す（`a` は `w1`、`b` は `w2`、
//! `c` は `w3`）。値の形: 属性ごとに 4 バイトの LE の長さと値（値が無ければ長さが `0xffffffff`）。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// 要求ヘッダの段で `q`、ログの段で `l` に属性を書くモジュール。要求のパス（`/<組>/<タグ>`）の 4〜5 バイト目で振る舞いを
/// 変える: `du`（`/<組>/dump/<キー>`）は共有データの `<キー>` を本文にして 200 を返す（記録しない）。`ld` は要求ヘッダの段で
/// details `denied by<TAB>filter` の 403 を返す。それ以外は続ける
const MODULE: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_property"
    (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_shared_data"
    (func $sget (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_shared_data"
    (func $sset (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "request\00path")
  (data (i32.const 16) "source\00address")
  (data (i32.const 32) "source\00port")
  (data (i32.const 48) "destination\00address")
  (data (i32.const 72) "destination\00port")
  (data (i32.const 96) "request\00total_size")
  (data (i32.const 120) "request\00size")
  (data (i32.const 136) "response\00code_details")
  (data (i32.const 160) "ql")
  (data (i32.const 176) "denied by\09filter")
  (global $bump (mut i32) (i32.const 4096))
  (global $pos (mut i32) (i32.const 1024))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; 要求のパスの 4〜5 バイト目（`/a/px` は "px"）。短ければ 0
  (func $tag (result i32)
    (if (call $prop (i32.const 0) (i32.const 12) (i32.const 200) (i32.const 204))
      (then (return (i32.const 0))))
    (if (i32.lt_u (i32.load (i32.const 204)) (i32.const 5))
      (then (return (i32.const 0))))
    (i32.load16_u (i32.add (i32.load (i32.const 200)) (i32.const 3))))
  ;; `/<組>/dump/<key>`
  (func $dump
    (local $k i32) (local $kl i32)
    (drop (call $prop (i32.const 0) (i32.const 12) (i32.const 200) (i32.const 204)))
    (local.set $k (i32.add (i32.load (i32.const 200)) (i32.const 8)))
    (local.set $kl (i32.sub (i32.load (i32.const 204)) (i32.const 8)))
    (i32.store (i32.const 208) (i32.const 0))
    (i32.store (i32.const 212) (i32.const 0))
    (if (i32.gt_s (local.get $kl) (i32.const 0))
      (then (drop (call $sget (local.get $k) (local.get $kl)
        (i32.const 208) (i32.const 212) (i32.const 216)))))
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0)
      (i32.load (i32.const 208)) (i32.load (i32.const 212)) (i32.const 0) (i32.const 0) (i32.const -1))))
  ;; 属性 `$p`（長さ `$n`）を 4 バイトの LE の長さと値で書き足す（値が無ければ長さ 0xffffffff だけ）
  (func $rec (param $p i32) (param $n i32)
    (if (i32.eqz (call $prop (local.get $p) (local.get $n) (i32.const 200) (i32.const 204)))
      (then
        (i32.store (global.get $pos) (i32.load (i32.const 204)))
        (global.set $pos (i32.add (global.get $pos) (i32.const 4)))
        (memory.copy (global.get $pos) (i32.load (i32.const 200)) (i32.load (i32.const 204)))
        (global.set $pos (i32.add (global.get $pos) (i32.load (i32.const 204)))))
      (else
        (i32.store (global.get $pos) (i32.const -1))
        (global.set $pos (i32.add (global.get $pos) (i32.const 4))))))
  (func $save (param $key i32)
    (drop (call $sset (local.get $key) (i32.const 1) (i32.const 1024)
      (i32.sub (global.get $pos) (i32.const 1024)) (i32.const 0))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $t i32)
    (local.set $t (call $tag))
    (if (i32.eq (local.get $t) (i32.const 0x7564)) (then (call $dump) (return (i32.const 1))))
    (global.set $pos (i32.const 1024))
    (call $rec (i32.const 0) (i32.const 12))
    (call $rec (i32.const 16) (i32.const 14))
    (call $rec (i32.const 32) (i32.const 11))
    (call $rec (i32.const 48) (i32.const 19))
    (call $rec (i32.const 72) (i32.const 16))
    (call $rec (i32.const 96) (i32.const 18))
    (call $rec (i32.const 120) (i32.const 12))
    (call $save (i32.const 160))
    (if (i32.eq (local.get $t) (i32.const 0x646c))
      (then
        (drop (call $slr (i32.const 403) (i32.const 176) (i32.const 16) (i32.const 0) (i32.const 0)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_log") (param i32)
    (if (i32.eq (call $tag) (i32.const 0x7564)) (then (return)))
    (global.set $pos (i32.const 1024))
    (call $rec (i32.const 0) (i32.const 12))
    (call $rec (i32.const 136) (i32.const 21))
    (call $rec (i32.const 96) (i32.const 18))
    (call $rec (i32.const 120) (i32.const 12))
    (call $save (i32.const 161)))
)"#;

/// 送る本文
const BODY: &[u8] = b"hello world";

/// 送る要求ヘッダ（擬似ヘッダ・`Host` のほか。HTTP/1.1 は `Content-Length`・`Connection` も送る）
const EXTRA: (&str, &str) = ("x-t", "1");

/// `w3` の既定の `allowed_properties`（どの属性の群も無い。`request.path` は記録と `dump` に要る）
const W3_NO_GROUP: &str = r#"["request.path"]"#;

/// 設定。`w1`・`w2` は `allowed_properties = ["*"]`、`w3` は `w3`（TOML の配列）
fn config(ports: Ports, dir: &std::path::Path, upstream: u16, w3: &str) -> String {
    let (cert, key) = write_self_signed(dir);
    let wat = dir.join("attrs.wat");
    std::fs::write(&wat, MODULE).unwrap();
    let mut c = listeners_toml(ports, &cert, &key);
    c.push_str("\n[wasm]\nenabled = true\n");
    for (name, allowed) in [("w1", r#"["*"]"#), ("w2", r#"["*"]"#), ("w3", w3)] {
        c.push_str(&format!(
            r#"
[[wasm.modules]]
name = "{name}"
path = "{wat}"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_shared_data = true
allow_request_headers_read = true
allowed_properties = {allowed}
"#,
            wat = tp(&wat),
        ));
    }
    let respond = "type = \"Respond\"\nstatus = 200\nbody = \"fixed\"";
    let proxy = format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{upstream}\"");
    for (path, modules, action) in [
        ("/a/dump/*", "\"w1\"", respond),
        ("/b/dump/*", "\"w2\"", respond),
        ("/c/dump/*", "\"w3\"", respond),
        ("/a/px", "\"w1\", \"w2\"", proxy.as_str()),
        ("/a/ld", "\"w1\", \"w2\"", respond),
        ("/c/px", "\"w3\"", proxy.as_str()),
        ("/c/mx", "\"w3\", \"w1\"", proxy.as_str()),
    ] {
        c.push_str(&format!(
            "\n[[route]]\nmodules = [{modules}]\n[route.conditions]\npath = \"{path}\"\n\
             [route.action]\n{action}\n"
        ));
    }
    c
}

/// モジュールの記録（属性の値。値が無ければ `None`）
fn parse(v: &[u8]) -> Vec<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut rest = v;
    while rest.len() >= 4 {
        let n = u32::from_le_bytes(rest[..4].try_into().unwrap());
        rest = &rest[4..];
        if n == u32::MAX {
            out.push(None);
            continue;
        }
        let n = n as usize;
        assert!(rest.len() >= n, "broken record: {v:?}");
        out.push(Some(rest[..n].to_vec()));
        rest = &rest[n..];
    }
    out
}

fn int(v: &Option<Vec<u8>>) -> Option<u64> {
    v.as_ref()
        .map(|b| u64::from_le_bytes(b.as_slice().try_into().expect("8-byte int")))
}

fn text(v: &Option<Vec<u8>>) -> Option<String> {
    v.as_ref().map(|b| String::from_utf8_lossy(b).into_owned())
}

/// `w1`（組 `a`）・`w2`（組 `b`）・`w3`（組 `c`）の共有データの `key` の記録
fn dump(
    proto: Proto,
    ports: Ports,
    veil: &VeilProcess,
    set: &str,
    key: &str,
) -> Vec<Option<Vec<u8>>> {
    let r = fetch(proto, ports, "GET", &format!("/{set}/dump/{key}"), &[], b"");
    assert_eq!(r.status, 200, "{proto:?} dump {set} {key}\n{}", veil.log());
    parse(&r.body)
}

/// 組 `set` のログの段の記録が `path` の要求のものになるまで待つ（プロキシした応答のログの段は応答の後に走る。NetBSD の
/// Pulley は遅いので長く待つ）
fn logged(
    proto: Proto,
    ports: Ports,
    veil: &VeilProcess,
    set: &str,
    path: &str,
) -> Vec<Option<Vec<u8>>> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let rec = dump(proto, ports, veil, set, "l");
        if text(rec.first().unwrap_or(&None)).as_deref() == Some(path) {
            return rec;
        }
        assert!(
            Instant::now() < deadline,
            "{proto:?} {set} {path}: on_log did not run: {rec:?}\n{}",
            veil.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 1 要求を送り、応答のステータス・クライアントの側のアドレス・veil が数えるはずの要求ヘッダの大きさを返す
fn send(
    proto: Proto,
    ports: Ports,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, SocketAddr, u64) {
    // 名前と値の長さの和（Envoy の `HeaderMap::byteSize`）
    let pair = |n: &str, v: &str| (n.len() + v.len()) as u64;
    match proto {
        Proto::H1 => {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", ports.clear)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let local = s.local_addr().unwrap();
            let cl = body.len().to_string();
            let headers = [
                ("Host", "localhost"),
                ("Content-Length", cl.as_str()),
                ("Connection", "close"),
                EXTRA,
            ];
            let mut req = format!("{method} {path} HTTP/1.1\r\n");
            for (n, v) in headers {
                req.push_str(&format!("{n}: {v}\r\n"));
            }
            req.push_str("\r\n");
            let mut raw = req.into_bytes();
            raw.extend_from_slice(body);
            s.write_all(&raw).unwrap();
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp);
            let r = parse_http1_response(&resp).unwrap();
            // 要求の行と `Host` は擬似ヘッダ（`:method`・`:path`・`:scheme`・`:authority`）として数える
            let size = pair(":method", method)
                + pair(":path", path)
                + pair(":scheme", "http")
                + headers
                    .iter()
                    .map(|&(n, v)| {
                        if n == "Host" {
                            pair(":authority", v)
                        } else {
                            pair(n, v)
                        }
                    })
                    .sum::<u64>();
            (r.status, local, size)
        }
        Proto::H2c | Proto::H2Tls => {
            let tls = proto == Proto::H2Tls;
            let port = if tls { ports.tls } else { ports.clear };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (status, local) = rt.block_on(async {
                let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let local = tcp.local_addr().unwrap();
                let req = h2_request(tls, port, method, path, &[(EXTRA.0.into(), EXTRA.1.into())]);
                let body = Bytes::copy_from_slice(body);
                let status = if tls {
                    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(
                        tls_client_config(b"h2"),
                    ));
                    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
                    let io = connector.connect(name, tcp).await.unwrap();
                    h2_send(io, req, body).await
                } else {
                    h2_send(tcp, req, body).await
                };
                (status, local)
            });
            let scheme = if tls { "https" } else { "http" };
            let size = pair(":method", method)
                + pair(":scheme", scheme)
                + pair(":authority", &format!("localhost:{port}"))
                + pair(":path", path)
                + pair(EXTRA.0, EXTRA.1);
            (status, local, size)
        }
        Proto::H3 => h3_send(ports.tls, method, path, body, pair),
    }
}

async fn h2_send<T>(io: T, req: http::Request<()>, body: Bytes) -> u16
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client, conn) = h2::client::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let (resp, mut send) = client.send_request(req, body.is_empty()).unwrap();
    if !body.is_empty() {
        send.send_data(body, true).unwrap();
    }
    let resp = tokio::time::timeout(Duration::from_secs(60), resp)
        .await
        .expect("HTTP/2 response")
        .unwrap();
    let status = resp.status().as_u16();
    let mut b = resp.into_body();
    while let Some(chunk) = b.data().await {
        let chunk = chunk.unwrap();
        let _ = b.flow_control().release_capacity(chunk.len());
    }
    status
}

#[cfg(feature = "http3")]
fn h3_send(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    pair: impl Fn(&str, &str) -> u64,
) -> (u16, SocketAddr, u64) {
    use bytes::Buf;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let req = h3_request(port, method, path, &[EXTRA]);
    let body = Bytes::copy_from_slice(body);
    let (status, local) = rt.block_on(async move {
        let (endpoint, mut send) = h3_connect(port).await.unwrap();
        let local = endpoint.local_addr().unwrap();
        let mut stream = send.send_request(req).await.unwrap();
        if !body.is_empty() {
            stream.send_data(body).await.unwrap();
        }
        stream.finish().await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(60), stream.recv_response())
            .await
            .expect("HTTP/3 response")
            .unwrap();
        while let Some(mut chunk) = stream.recv_data().await.unwrap() {
            chunk.advance(chunk.remaining());
        }
        drop(endpoint);
        (resp.status().as_u16(), local)
    });
    let size = pair(":method", method)
        + pair(":scheme", "https")
        + pair(":authority", &format!("localhost:{port}"))
        + pair(":path", path)
        + pair(EXTRA.0, EXTRA.1);
    (status, local, size)
}

#[cfg(not(feature = "http3"))]
fn h3_send(
    _port: u16,
    _method: &str,
    _path: &str,
    _body: &[u8],
    _pair: impl Fn(&str, &str) -> u64,
) -> (u16, SocketAddr, u64) {
    unreachable!("http3 feature is disabled")
}

/// 要求ヘッダの段の記録が、`path` の要求のすべての属性の値か（`client` はクライアントの側のアドレス、`listener` は
/// リスナーのポート、`total` は要求ヘッダと本文の大きさの和）
fn assert_all_values(
    q: &[Option<Vec<u8>>],
    path: &str,
    client: SocketAddr,
    listener: u16,
    total: u64,
    what: &str,
) {
    assert_eq!(text(&q[0]).as_deref(), Some(path), "{what}");
    assert_eq!(
        text(&q[1]),
        Some(format!("127.0.0.1:{}", client.port())),
        "{what}"
    );
    assert_eq!(int(&q[2]), Some(u64::from(client.port())), "{what}");
    assert_eq!(text(&q[3]), Some(format!("127.0.0.1:{listener}")), "{what}");
    assert_eq!(int(&q[4]), Some(u64::from(listener)), "{what}");
    assert_eq!(int(&q[5]), Some(total), "{what}");
    assert_eq!(int(&q[6]), Some(BODY.len() as u64), "{what}");
}

/// 記録の最初（`request.path`）の他に値が無いか
fn assert_no_values(rec: &[Option<Vec<u8>>], path: &str, what: &str) {
    assert_eq!(text(&rec[0]).as_deref(), Some(path), "{what}");
    assert!(rec[1..].iter().all(Option::is_none), "{what}");
}

/// veil を起こす（`w3` は `allowed_properties = w3`。`info` はログの水準を info にする〈リロードの終わりの行を待つ〉）
fn start(
    dir: &std::path::Path,
    ports: Ports,
    w3: &str,
    info: bool,
) -> (VeilProcess, std::path::PathBuf) {
    let upstream = spawn_recording_upstream(|_| {
        (
            200,
            "Content-Type: text/plain\r\n".to_string(),
            b"up".to_vec(),
        )
    })
    .0;
    let cfg_path = dir.join("config.toml");
    let mut text = config(ports, dir, upstream, w3);
    if info {
        const LEVEL: &str = "[logging]\nlevel = \"";
        let at = text.find(LEVEL).unwrap() + LEVEL.len();
        let end = at + text[at..].find('"').unwrap();
        text.replace_range(at..end, "info");
    }
    std::fs::write(&cfg_path, text).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    // debug ビルドの veil は Wasm のコンパイルに時間がかかる
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    (veil, cfg_path)
}

fn run(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start(dir.path(), ports, W3_NO_GROUP, false);
    let listener = match proto {
        Proto::H1 | Proto::H2c => ports.clear,
        Proto::H2Tls | Proto::H3 => ports.tls,
    };

    // プロキシした応答
    let (status, client, header_size) = send(proto, ports, "POST", "/a/px", BODY);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let total = header_size + BODY.len() as u64;
    let q = dump(proto, ports, &veil, "a", "q");
    let what = format!("{proto:?} request headers: {q:?}");
    assert_all_values(&q, "/a/px", client, listener, total, &what);
    let l = logged(proto, ports, &veil, "a", "/a/px");
    let what = format!("{proto:?} on_log of the proxied response: {l:?}");
    assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
    assert_eq!(int(&l[2]), Some(total), "{what}");
    assert_eq!(int(&l[3]), Some(BODY.len() as u64), "{what}");

    // 先のフィルタのローカル応答の details を、そのフィルタと後のフィルタのログの段が読む
    let (status, _, _) = send(proto, ports, "POST", "/a/ld", BODY);
    assert_eq!(status, 403, "{proto:?}\n{}", veil.log());
    for set in ["a", "b"] {
        let l = logged(proto, ports, &veil, set, "/a/ld");
        assert_eq!(
            text(&l[1]).as_deref(),
            Some("denied_by_filter"),
            "{proto:?} on_log of {set} after the local response: {l:?}"
        );
    }

    // どの群も読めないモジュール（`w3`）だけのルート: 接続・大きさ・出どころの属性はどれも値が無い
    let (status, _, _) = send(proto, ports, "POST", "/c/px", BODY);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let q = dump(proto, ports, &veil, "c", "q");
    assert_no_values(&q, "/c/px", &format!("{proto:?} w3 request headers: {q:?}"));
    let l = logged(proto, ports, &veil, "c", "/c/px");
    assert_no_values(&l, "/c/px", &format!("{proto:?} w3 on_log: {l:?}"));

    // 同じルートに `"*"` のモジュール（`w1`）が並ぶと、`w1` は全部を読める（ルートの群は並びのどれかのモジュールが読める
    // ものの和）。`w3` は読めないまま
    let (status, client, header_size) = send(proto, ports, "POST", "/c/mx", BODY);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let total = header_size + BODY.len() as u64;
    let q = dump(proto, ports, &veil, "a", "q");
    assert_all_values(
        &q,
        "/c/mx",
        client,
        listener,
        total,
        &format!("{proto:?} w1 next to w3: {q:?}"),
    );
    let l = logged(proto, ports, &veil, "a", "/c/mx");
    let what = format!("{proto:?} w1 on_log next to w3: {l:?}");
    assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
    assert_eq!(int(&l[2]), Some(total), "{what}");
    let q = dump(proto, ports, &veil, "c", "q");
    assert_no_values(&q, "/c/mx", &format!("{proto:?} w3 next to w1: {q:?}"));
}

/// 設定を読み直させ、終わるのを待つ
#[cfg(unix)]
fn reload(veil: &VeilProcess) {
    const DONE: &str = "New requests will use updated routes";
    let before = veil.log().matches(DONE).count();
    veil.sighup();
    let ok = wait_until(WASM_STARTUP, || veil.log().matches(DONE).count() > before);
    let log = veil.log();
    assert!(
        ok && !log.contains("Failed to reload configuration"),
        "the reload did not succeed\n{log}"
    );
}

/// `allowed_properties` を変えたリロードは、リロードの後の要求から効く（読める群が増えれば値を作り、減れば作らない）
#[cfg(unix)]
fn run_reload(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, cfg_path) = start(dir.path(), ports, W3_NO_GROUP, true);
    let first = std::fs::read_to_string(&cfg_path).unwrap();
    // `w3` の `allowed_properties` を書き換える（`w3` の節は最後のモジュールの節）
    let swap = |w3: &str| {
        let at = first.rfind("allowed_properties = ").unwrap();
        let end = at + first[at..].find('\n').unwrap();
        let mut text = first.clone();
        text.replace_range(at..end, &format!("allowed_properties = {w3}"));
        std::fs::write(&cfg_path, text).unwrap();
    };
    let check = |want_some: bool| {
        let (status, client, _) = send(proto, ports, "POST", "/c/px", BODY);
        assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
        let q = dump(proto, ports, &veil, "c", "q");
        let what = format!("{proto:?} w3 after the reload: {q:?}");
        assert_eq!(text(&q[0]).as_deref(), Some("/c/px"), "{what}");
        if want_some {
            // `source.*` と `request.size` だけを許した: 接続の相手と本文の大きさは読め、ほかは値が無い
            assert_eq!(
                text(&q[1]),
                Some(format!("127.0.0.1:{}", client.port())),
                "{what}"
            );
            assert_eq!(int(&q[2]), Some(u64::from(client.port())), "{what}");
            assert_eq!((&q[3], &q[4], &q[5]), (&None, &None, &None), "{what}");
            assert_eq!(int(&q[6]), Some(BODY.len() as u64), "{what}");
        } else {
            assert_no_values(&q, "/c/px", &what);
        }
    };
    check(false);
    swap(r#"["request.path", "source.*", "request.size"]"#);
    reload(&veil);
    check(true);
    swap(W3_NO_GROUP);
    reload(&veil);
    check(false);
}

#[test]
fn b562_wasm_attributes_on_http1() {
    run(Proto::H1);
}

#[test]
fn b562_wasm_attributes_on_h2c() {
    run(Proto::H2c);
}

#[test]
fn b562_wasm_attributes_on_http2() {
    run(Proto::H2Tls);
}

#[cfg(feature = "http3")]
#[test]
fn b562_wasm_attributes_on_http3() {
    run(Proto::H3);
}

#[cfg(unix)]
#[test]
fn b562_allowed_properties_reload_on_http1() {
    run_reload(Proto::H1);
}

#[cfg(all(unix, feature = "http3"))]
#[test]
fn b562_allowed_properties_reload_on_http3() {
    run_reload(Proto::H3);
}
