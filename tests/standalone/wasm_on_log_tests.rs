//! F-336: Proxy-Wasm のログの段（`proxy_on_log`）から見える応答の値の E2E（HTTP/1.1・h2c・HTTP/2・HTTP/3）。
//!
//! モジュールの並び（1 モジュールで `instance_reuse` あり・なし、2 モジュール）と経路（プロキシ、要求ヘッダ・要求本文・
//! 応答ヘッダ〈メモリのファイル〉・応答本文の段と `http_call` の応答でのローカル応答、ログの段がトラップするローカル応答、
//! 閉じたポートへの 502、`Respond` の固定の応答、HTTP/1.1 の chunked の上限超過の 413）の全部で、次を確かめる:
//!
//! - ログの段は 1 要求に 1 回走る
//! - `response.code`・応答ヘッダの表の `:status` は送った応答のステータス
//! - ローカル応答の応答ヘッダが読める。ログの段の表への書き込みは `BadArgument` で、送る応答は変わらない（ログの段が
//!   トラップしても）
//! - `source.address` はクライアントのアドレス（`ip:port`）
//! - プロキシした応答のヘッダは見せない（第 1 段。`/px` の上流は `x-l: u` を付けて返す）
//!
//! モジュールはログの段の値を共有データ（モジュールの名前ごと。インスタンス・ワーカーをまたいで残る）に書き、
//! `/<組>/dump/<キー>` で返す。veil はプロトコルごとに 1 つ起動する（試験の関数ごと）。

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// ログの段で `response.code`・応答ヘッダの `:status` と `x-l`・応答ヘッダの表へ `x-w` を足した結果・`source.address`
/// を共有データの `rec` に書き（`code|status|x-l|書き込みの結果|address`。`response.code` が無ければ `--------`）、
/// `n`（4 バイトの LE）に呼ばれた回数を数えるモジュール。要求のパス（`/<組 1 文字>/<タグ>`）の 4〜5 バイト目で振る舞いを
/// 変える:
///
/// - `du`（`/<組>/dump/<key>`）: 共有データの `<key>` を本文にして 200 を返す（ログの段は記録しない）
/// - `lh`: 要求ヘッダの段で 403（`x-l: h`）。`lt`: 同じく 403（`x-l: t`）で、ログの段は記録した後にトラップする
/// - `lb`: 要求本文の段で 413（`x-l: b`）。`lr`: 応答ヘッダの段で 451（`x-l: r`）。`lp`: 応答本文の段で 502（`x-l: p`）
/// - `lc`: 要求ヘッダの段で `http_call`（設定に無い上流。veil が 502 の応答を渡す）を出し、その応答で 418（`x-l: c`）
/// - それ以外: 続ける
const MODULE: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_property"
    (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_shared_data"
    (func $sget (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_shared_data"
    (func $sset (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "request\00path")
  (data (i32.const 16) "response\00code")
  (data (i32.const 32) ":status")
  (data (i32.const 40) "x-l")
  (data (i32.const 48) "source\00address")
  (data (i32.const 64) "rec")
  (data (i32.const 68) "n")
  (data (i32.const 72) "x-w")
  (data (i32.const 76) "1")
  (data (i32.const 80) "--------")
  (data (i32.const 96) "\01\00\00\00\03\00\00\00\01\00\00\00x-l\00h\00")
  (data (i32.const 136) "nowhere")
  (global $bump (mut i32) (i32.const 4096))
  (global $pos (mut i32) (i32.const 1024))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; 要求のパスの 4〜5 バイト目（`/r/lh` は "lh"）。短ければ 0
  (func $tag (result i32)
    (if (call $prop (i32.const 0) (i32.const 12) (i32.const 200) (i32.const 204))
      (then (return (i32.const 0))))
    (if (i32.lt_u (i32.load (i32.const 204)) (i32.const 5))
      (then (return (i32.const 0))))
    (i32.load16_u (i32.add (i32.load (i32.const 200)) (i32.const 3))))
  ;; `x-l: <v>` を付けたローカル応答
  (func $local (param $status i32) (param $v i32)
    (i32.store8 (i32.const 112) (local.get $v))
    (drop (call $slr (local.get $status) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
      (i32.const 96) (i32.const 18) (i32.const -1))))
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
  (func $append (param $p i32) (param $n i32)
    (memory.copy (global.get $pos) (local.get $p) (local.get $n))
    (global.set $pos (i32.add (global.get $pos) (local.get $n))))
  (func $sep
    (i32.store8 (global.get $pos) (i32.const 124))
    (global.set $pos (i32.add (global.get $pos) (i32.const 1))))
  ;; 名前が $k の応答ヘッダの値を書き足す（無ければ何も書かない）
  (func $append_header (param $k i32) (param $kl i32)
    (if (i32.eqz (call $get (i32.const 2) (local.get $k) (local.get $kl) (i32.const 200) (i32.const 204)))
      (then (call $append (i32.load (i32.const 200)) (i32.load (i32.const 204))))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (local $t i32)
    (local.set $t (call $tag))
    (if (i32.eq (local.get $t) (i32.const 0x7564)) (then (call $dump) (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x686c))
      (then (call $local (i32.const 403) (i32.const 0x68)) (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x746c))
      (then (call $local (i32.const 403) (i32.const 0x74)) (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x636c))
      (then
        (drop (call $http_call (i32.const 136) (i32.const 7) (i32.const 0) (i32.const 0)
          (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 224)))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (call $local (i32.const 418) (i32.const 0x63)))
  (func (export "proxy_on_request_body") (param i32 i32 i32) (result i32)
    (if (i32.eq (call $tag) (i32.const 0x626c))
      (then (call $local (i32.const 413) (i32.const 0x62)) (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (if (i32.eq (call $tag) (i32.const 0x726c))
      (then (call $local (i32.const 451) (i32.const 0x72)) (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_response_body") (param i32 i32 i32) (result i32)
    (if (i32.eq (call $tag) (i32.const 0x706c))
      (then (call $local (i32.const 502) (i32.const 0x70)) (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_log") (param i32)
    (local $t i32)
    (local.set $t (call $tag))
    (if (i32.eq (local.get $t) (i32.const 0x7564)) (then (return)))
    (global.set $pos (i32.const 1024))
    (if (i32.eqz (call $prop (i32.const 16) (i32.const 13) (i32.const 200) (i32.const 204)))
      (then (call $append (i32.load (i32.const 200)) (i32.load (i32.const 204))))
      (else (call $append (i32.const 80) (i32.const 8))))
    (call $sep)
    (call $append_header (i32.const 32) (i32.const 7))
    (call $sep)
    (call $append_header (i32.const 40) (i32.const 3))
    (call $sep)
    (i32.store8 (global.get $pos)
      (i32.add (i32.const 48)
        (call $add (i32.const 2) (i32.const 72) (i32.const 3) (i32.const 76) (i32.const 1))))
    (global.set $pos (i32.add (global.get $pos) (i32.const 1)))
    (call $sep)
    (if (i32.eqz (call $prop (i32.const 48) (i32.const 14) (i32.const 200) (i32.const 204)))
      (then (call $append (i32.load (i32.const 200)) (i32.load (i32.const 204)))))
    (drop (call $sset (i32.const 64) (i32.const 3) (i32.const 1024)
      (i32.sub (global.get $pos) (i32.const 1024)) (i32.const 0)))
    ;; 回数
    (i32.store (i32.const 220) (i32.const 0))
    (if (i32.eqz (call $sget (i32.const 68) (i32.const 1) (i32.const 208) (i32.const 212) (i32.const 216)))
      (then (i32.store (i32.const 220) (i32.load (i32.load (i32.const 208))))))
    (i32.store (i32.const 220) (i32.add (i32.load (i32.const 220)) (i32.const 1)))
    (drop (call $sset (i32.const 68) (i32.const 1) (i32.const 220) (i32.const 4) (i32.const 0)))
    (if (i32.eq (local.get $t) (i32.const 0x746c)) (then unreachable)))
)"#;

/// ルートの組: パスの接頭辞・モジュールの並び（共有データを返すのは先頭のモジュール）・`instance_reuse`
const SETS: [(&str, &[&str], bool); 3] = [
    ("r", &["r1"], true),
    ("n", &["n1"], false),
    ("t", &["t1", "t2"], true),
];

/// Proxy-Wasm の `BadArgument`
const BAD_ARGUMENT: u8 = 2;

/// 上流（プロキシした応答）のステータス
const UPSTREAM_STATUS: u16 = 202;

/// ログの段が書いた記録
#[derive(Debug)]
struct Record {
    /// `response.code`（無ければ `None`）
    code: Option<u64>,
    status: String,
    /// 応答ヘッダの `x-l`
    header: String,
    /// ログの段で応答ヘッダの表へ書いた結果（Proxy-Wasm の状態）
    write: u8,
    source: String,
}

fn parse(v: &[u8]) -> Record {
    assert!(v.len() > 8, "no log record: {v:?}");
    let (code, rest) = v.split_at(8);
    let code = (code != b"--------").then(|| u64::from_le_bytes(code.try_into().unwrap()));
    let mut parts = rest[1..].split(|&b| b == b'|');
    let mut next = || String::from_utf8_lossy(parts.next().unwrap_or_default()).into_owned();
    let (status, header, write, source) = (next(), next(), next(), next());
    Record {
        code,
        status,
        header,
        write: write.as_bytes()[0] - b'0',
        source,
    }
}

/// 組 `set` の先頭のモジュールの共有データの `key`
fn dump(proto: Proto, ports: Ports, veil: &VeilProcess, set: &str, key: &str) -> Vec<u8> {
    let r = fetch(proto, ports, "GET", &format!("/{set}/dump/{key}"), &[], b"");
    assert_eq!(r.status, 200, "{proto:?} dump {set} {key}\n{}", veil.log());
    r.body
}

/// 組 `set` の先頭のモジュールのログの段の回数
fn count(proto: Proto, ports: Ports, veil: &VeilProcess, set: &str) -> u32 {
    let v = dump(proto, ports, veil, set, "n");
    if v.is_empty() {
        return 0;
    }
    u32::from_le_bytes(v[..4].try_into().unwrap())
}

/// ログの段が `n0 + 1` 回目まで走るのを待って（プロキシした応答のログの段は応答の後に走る）、記録を返す。`n0 + 1` を
/// 超えたら（1 要求に 2 回走ったら）失敗
fn logged(
    proto: Proto,
    ports: Ports,
    veil: &VeilProcess,
    set: &str,
    n0: u32,
    what: &str,
) -> Record {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let n = count(proto, ports, veil, set);
        assert!(
            n <= n0 + 1,
            "{proto:?} {what}: on_log ran more than once ({n0} -> {n})\n{}",
            veil.log()
        );
        if n == n0 + 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{proto:?} {what}: on_log did not run ({n0} -> {n})\n{}",
            veil.log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    parse(&dump(proto, ports, veil, set, "rec"))
}

/// HTTP/1.1 の要求をそのまま送って応答を読む（`Connection: close`。ヘッダと本文を 1 回で書く）
fn h1_raw(port: u16, head: &str, body: &[u8]) -> HttpResponse {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut req = head.as_bytes().to_vec();
    req.extend_from_slice(body);
    // 上限を超える本文は応答の後に閉じられて書き切れないことがある
    let _ = s.write_all(&req);
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    parse_http1_response(&raw).unwrap()
}

fn config(ports: Ports, dir: &Path, upstream: u16, tagged: u16, closed: u16) -> String {
    let (cert, key) = write_self_signed(dir);
    let wat = dir.join("on_log.wat");
    std::fs::write(&wat, MODULE).unwrap();
    let file = dir.join("mem.txt");
    std::fs::write(&file, "file").unwrap();
    let mut c = listeners_toml(ports, &cert, &key);
    c.push_str("\n[wasm]\nenabled = true\n");
    for (_, names, reuse) in SETS {
        for name in names {
            c.push_str(&format!(
                r#"
[[wasm.modules]]
name = "{name}"
path = "{wat}"
instance_reuse = {reuse}
[wasm.modules.capabilities]
allow_send_local_response = true
allow_shared_data = true
allow_request_headers_read = true
allow_request_body_read = true
allow_response_headers_read = true
allow_response_headers_write = true
allow_response_body_read = true
allow_http_calls = true
allowed_properties = ["*"]
"#,
                wat = tp(&wat),
            ));
        }
    }
    let respond = "type = \"Respond\"\nstatus = 200\nbody = \"fixed\"";
    let proxy = |port: u16| format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{port}\"");
    for (set, names, _) in SETS {
        let modules = names
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let mut route = |path: &str, action: &str| {
            c.push_str(&format!(
                "\n[[route]]\nmodules = [{modules}]\n[route.conditions]\npath = \"/{set}/{path}\"\n\
                 [route.action]\n{action}\n"
            ));
        };
        route("dump/*", respond);
        route("px", proxy(tagged).as_str());
        route("lp", proxy(upstream).as_str());
        route("bad", proxy(closed).as_str());
        route(
            "lr",
            format!(
                "type = \"File\"\npath = \"{}\"\nmode = \"memory\"",
                tp(&file)
            )
            .as_str(),
        );
        for path in ["lh", "lt", "lb", "lc", "fx"] {
            route(path, respond);
        }
        route(
            "ck",
            format!(
                "{respond}\n[route.security]\nmax_request_body_size = 1024\nmax_chunked_body_size = 1024"
            )
            .as_str(),
        );
    }
    c
}

/// 1 つの経路: 要求（パスのタグ・メソッド・本文）と、クライアントが受ける応答（ステータス・ローカル応答の `x-l`・本文）
struct Case {
    tag: &'static str,
    method: &'static str,
    body: &'static [u8],
    status: u16,
    local: Option<&'static str>,
    resp_body: Option<&'static [u8]>,
}

const CASES: [Case; 9] = [
    // プロキシした応答（ヘッダは見せない）
    Case {
        tag: "px",
        method: "GET",
        body: b"",
        status: UPSTREAM_STATUS,
        local: None,
        resp_body: Some(b"up"),
    },
    Case {
        tag: "lh",
        method: "GET",
        body: b"",
        status: 403,
        local: Some("h"),
        resp_body: None,
    },
    // ログの段がトラップしても、送る応答は元のまま
    Case {
        tag: "lt",
        method: "GET",
        body: b"",
        status: 403,
        local: Some("t"),
        resp_body: None,
    },
    Case {
        tag: "lb",
        method: "POST",
        body: b"xx",
        status: 413,
        local: Some("b"),
        resp_body: None,
    },
    Case {
        tag: "lr",
        method: "GET",
        body: b"",
        status: 451,
        local: Some("r"),
        resp_body: None,
    },
    Case {
        tag: "lp",
        method: "GET",
        body: b"",
        status: 502,
        local: Some("p"),
        resp_body: None,
    },
    Case {
        tag: "lc",
        method: "GET",
        body: b"",
        status: 418,
        local: Some("c"),
        resp_body: None,
    },
    // veil が返す応答（閉じたポートへの 502、`Respond` の固定の応答）
    Case {
        tag: "bad",
        method: "GET",
        body: b"",
        status: 502,
        local: None,
        resp_body: None,
    },
    Case {
        tag: "fx",
        method: "GET",
        body: b"",
        status: 200,
        local: None,
        resp_body: Some(b"fixed"),
    },
];

/// `proto` で全部の組・経路を回す（veil は 1 つ）
fn run(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    // `/px` の上流だけ応答に `x-l` を付ける（`/lp` はローカル応答の `x-l` だけにする。上流へ送るパスはルートの
    // パスと同じとは限らないので、上流を分ける）
    let upstream_with = |extra: &'static str| {
        spawn_recording_upstream(move |_| {
            (
                UPSTREAM_STATUS,
                format!("Content-Type: text/plain\r\n{extra}"),
                b"up".to_vec(),
            )
        })
        .0
    };
    let upstream = upstream_with("");
    let tagged = upstream_with("X-L: u\r\n");
    let closed = free_port();
    let ports = Ports::alloc();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        config(ports, dir.path(), upstream, tagged, closed),
    )
    .unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    // debug ビルドの veil は Wasm のコンパイルに時間がかかる
    assert!(
        wait_for_port(ports.clear, WASM_STARTUP)
            && wait_for_port(ports.tls, Duration::from_secs(30)),
        "{}",
        veil.log()
    );

    for (set, _, _) in SETS {
        // ログの段の回数（`dump` の要求は数えない）
        let mut expected = count(proto, ports, &veil, set);
        assert_eq!(expected, 0, "{proto:?} {set}\n{}", veil.log());
        // `client`: クライアントが受ける `x-l`。`local`: ログの段から見える `x-l`（ローカル応答のもの）
        let mut check = |what: &str,
                         r: &HttpResponse,
                         status: u16,
                         client: Option<&str>,
                         local: Option<&str>| {
            assert_eq!(r.status, status, "{proto:?} {what}\n{}", veil.log());
            assert_eq!(r.header("x-l"), client, "{proto:?} {what}: {r:?}");
            // ログの段の書き込みは送る応答に入らない
            assert_eq!(r.header("x-w"), None, "{proto:?} {what}: {r:?}");
            // ログの段は 1 回だけ（プロキシした応答では応答の後に走るので、回数が 1 つ増えるまで待つ）
            let rec = logged(proto, ports, &veil, set, expected, what);
            expected += 1;
            assert_eq!(
                rec.code,
                Some(u64::from(status)),
                "{proto:?} {what}: {rec:?}"
            );
            assert_eq!(rec.status, status.to_string(), "{proto:?} {what}: {rec:?}");
            // ローカル応答のヘッダは読める（プロキシした応答・veil の応答のヘッダは見せない）
            assert_eq!(rec.header, local.unwrap_or(""), "{proto:?} {what}: {rec:?}");
            assert_eq!(rec.write, BAD_ARGUMENT, "{proto:?} {what}: {rec:?}");
            // B-562: 接続の相手の `ip:port`（ポートはクライアントの一時ポート）
            let port = rec.source.strip_prefix("127.0.0.1:").map(str::parse::<u16>);
            assert!(
                matches!(port, Some(Ok(p)) if p > 0),
                "{proto:?} {what}: {rec:?}"
            );
        };
        for case in &CASES {
            let what = format!("/{set}/{}", case.tag);
            let r = fetch(proto, ports, case.method, &what, &[], case.body);
            if let Some(body) = case.resp_body {
                assert_eq!(r.body, body, "{proto:?} {what}: {r:?}");
            }
            // プロキシした応答の `x-l` はクライアントには届くが、ログの段からは見えない
            let client = if case.tag == "px" {
                Some("u")
            } else {
                case.local
            };
            check(&what, &r, case.status, client, case.local);
        }
        // HTTP/1.1 の chunked の上限超過（ヘッダの段の後に veil が 413 で終える。B-504）
        if proto == Proto::H1 {
            let mut big = Vec::new();
            for _ in 0..2 {
                big.extend_from_slice(b"400\r\n");
                big.extend_from_slice(&[b'x'; 1024]);
                big.extend_from_slice(b"\r\n");
            }
            big.extend_from_slice(b"0\r\n\r\n");
            let head = format!(
                "POST /{set}/ck HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            let r = h1_raw(ports.clear, &head, &big);
            check(
                &format!("/{set}/ck chunked over the limit"),
                &r,
                413,
                None,
                None,
            );
        }
        // 最後の要求の後にもう一度ログの段が走っていない
        assert_eq!(
            count(proto, ports, &veil, set),
            expected,
            "{proto:?} {set}: on_log ran more than once\n{}",
            veil.log()
        );
    }
}

#[test]
fn f336_on_log_sees_the_response_on_http1() {
    run(Proto::H1);
}

#[test]
fn f336_on_log_sees_the_response_on_h2c() {
    run(Proto::H2c);
}

#[test]
fn f336_on_log_sees_the_response_on_http2() {
    run(Proto::H2Tls);
}

#[cfg(feature = "http3")]
#[test]
fn f336_on_log_sees_the_response_on_http3() {
    run(Proto::H3);
}
