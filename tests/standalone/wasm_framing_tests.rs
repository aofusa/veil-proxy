//! B-746: Proxy-Wasm のフィルタが、転送する要求・応答のヘッダの表に書いた枠付け・接続のヘッダと値の E2E（HTTP/1.1・h2c・
//! HTTP/2・HTTP/3）。
//!
//! - 要求・応答の `content-length`（短く・長く・2 つ目を足す・消す）、`transfer-encoding`（足す・消す）、`connection`・
//!   `keep-alive`・`proxy-connection`・`te`・`trailer`・`upgrade`（足す）は届かず、上流・クライアントが受けるのは元の行と本文。
//!   要求の本文は「次の要求」の形にしてあり、枠付けがずれれば上流が 1 つ多く要求を受ける（要求の密輸）。同じ接続で 2 つ続けて送り、
//!   続く応答がずれないことも見る
//! - 書いた値はその段の中で読める（読んだ値を `x-seen` として届ける）。後のフィルタが見るのは元の行
//! - 本文を替えるために `content-length` を消すフィルタは今までどおり働く（要求・応答）
//! - 応答の `connection: close` は閉じる求め: HTTP/1.1 は `Connection: close` を 1 つ書いて veil が閉じ、HTTP/2・HTTP/3 は
//!   ヘッダを出さない
//! - 要求の `upgrade` を消したら、WebSocket のアップグレードの要求も普通の要求として上流へ渡す。後ろに届いていた次の要求は、
//!   上流へそのまま渡さず veil が経路を決める
//! - 値の前後の空白は除き、HTAB 以外の制御文字のある値は断る（ヘッダは変わらない）

use super::standalone::parity::*;
use super::standalone::*;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 要求ヘッダの表・応答ヘッダの表（Proxy-Wasm ABI の MapType）
const REQ: u8 = 0;
const RESP: u8 = 2;

/// フィルタが段の中で順にすること
#[derive(Clone, Copy)]
enum Op {
    Add(&'static str, &'static [u8]),
    Rep(&'static str, &'static [u8]),
    Del(&'static str),
    /// ヘッダの値を読んで `x-seen` として足す（無ければ `-none-`）
    See(&'static str),
}
use Op::*;

/// 要求ヘッダの段で `req`、応答ヘッダの段で `resp` をするモジュール。`new_body` なら要求本文と応答本文を `replaced!` に替える
fn module(req: &[Op], resp: &[Op], new_body: bool) -> String {
    let mut data = String::from("(data (i32.const 16) \"x-seen\") (data (i32.const 32) \"-none-\") (data (i32.const 48) \"replaced!\")\n");
    let mut at = 1024usize;
    let mut put = |b: &[u8]| {
        let hex: String = b.iter().map(|x| format!("\\{x:02x}")).collect();
        data.push_str(&format!("(data (i32.const {at}) \"{hex}\")\n"));
        let r = format!("(i32.const {at}) (i32.const {})", b.len());
        at += b.len().max(1);
        r
    };
    let mut phase = |map: u8, ops: &[Op]| {
        let mut s = String::new();
        for op in ops {
            s.push_str(&match op {
                Add(k, v) => {
                    let (k, v) = (put(k.as_bytes()), put(v));
                    format!("(drop (call $add (i32.const {map}) {k} {v}))\n")
                }
                Rep(k, v) => {
                    let (k, v) = (put(k.as_bytes()), put(v));
                    format!("(drop (call $rep (i32.const {map}) {k} {v}))\n")
                }
                Del(k) => format!(
                    "(drop (call $del (i32.const {map}) {}))\n",
                    put(k.as_bytes())
                ),
                See(k) => format!("(call $see (i32.const {map}) {})\n", put(k.as_bytes())),
            });
        }
        s
    };
    let (req, resp) = (phase(REQ, req), phase(RESP, resp));
    let body = if new_body {
        "(func (export \"proxy_on_request_body\") (param i32 i32 i32) (result i32)
    (drop (call $setbuf (i32.const 0) (i32.const 0) (local.get 1) (i32.const 48) (i32.const 9)))
    (i32.const 0))
  (func (export \"proxy_on_response_body\") (param i32 i32 i32) (result i32)
    (drop (call $setbuf (i32.const 1) (i32.const 0) (local.get 1) (i32.const 48) (i32.const 9)))
    (i32.const 0))"
    } else {
        ""
    };
    format!(
        r#"(module
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_replace_header_map_value"
    (func $rep (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_remove_header_map_value"
    (func $del (param i32 i32 i32) (result i32)))
  (import "env" "proxy_set_buffer_bytes"
    (func $setbuf (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  {data}
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func $see (param $m i32) (param $k i32) (param $n i32)
    (if (i32.eqz (call $get (local.get $m) (local.get $k) (local.get $n) (i32.const 0) (i32.const 4)))
      (then (drop (call $add (local.get $m) (i32.const 16) (i32.const 6)
        (i32.load (i32.const 0)) (i32.load (i32.const 4)))))
      (else (drop (call $add (local.get $m) (i32.const 16) (i32.const 6)
        (i32.const 32) (i32.const 6))))))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    {req} (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    {resp} (i32.const 0))
  {body}
)"#
    )
}

/// 要求の本文（枠付けがずれると、上流には次の要求に見える）
const SMUGGLED: &str = "GET /smuggled HTTP/1.1\r\nHost: evil\r\n\r\n";

/// 要求の枠付けを変えようとするフィルタ: 経路・すること・段の中で読めた値
const REQUESTS: &[(&str, &[Op], &str)] = &[
    (
        "/q/short",
        &[Rep("content-length", b"0"), See("content-length")],
        "0",
    ),
    (
        "/q/long",
        &[Rep("Content-Length", b"4000"), See("content-length")],
        "4000",
    ),
    (
        "/q/second",
        &[
            Add("content-length", b"0"),
            Del("x-none"),
            See("content-length"),
        ],
        "",
    ),
    (
        "/q/del",
        &[Del("content-length"), See("content-length")],
        "-none-",
    ),
    (
        "/q/te",
        &[
            Rep("transfer-encoding", b"chunked"),
            See("transfer-encoding"),
        ],
        "chunked",
    ),
    (
        "/q/te-del",
        &[Del("transfer-encoding"), See("transfer-encoding")],
        "-none-",
    ),
    (
        "/q/swap",
        &[
            Del("content-length"),
            Rep("transfer-encoding", b"chunked"),
            See("transfer-encoding"),
        ],
        "chunked",
    ),
    (
        "/q/conn",
        &[
            Rep("connection", b"close, x-ok"),
            Rep("keep-alive", b"timeout=1"),
            Rep("proxy-connection", b"close"),
            Rep("te", b"x-foo"),
            Rep("trailer", b"x-ok"),
            Rep("upgrade", b"h2c"),
            See("upgrade"),
        ],
        "h2c",
    ),
];

/// 応答の枠付けを変えようとするフィルタ（上流の応答は `Content-Length: 5`・本文 `hello`）
const RESPONSES: &[(&str, &[Op], &str)] = &[
    (
        "/r/short",
        &[Rep("content-length", b"2"), See("content-length")],
        "2",
    ),
    (
        "/r/long",
        &[Rep("Content-Length", b"4000"), See("content-length")],
        "4000",
    ),
    (
        "/r/second",
        &[Add("content-length", b"2"), See("x-up")],
        "1",
    ),
    (
        "/r/del",
        &[Del("content-length"), See("content-length")],
        "-none-",
    ),
    (
        "/r/te",
        &[
            Rep("transfer-encoding", b"chunked"),
            See("transfer-encoding"),
        ],
        "chunked",
    ),
    (
        "/r/conn",
        &[
            Rep("connection", b"x-foo"),
            Rep("keep-alive", b"timeout=1"),
            Rep("proxy-connection", b"close"),
            Rep("te", b"trailers"),
            Rep("trailer", b"x-ok"),
            Rep("upgrade", b"h2c"),
            See("connection"),
        ],
        "x-foo",
    ),
];

/// `connection: close` を書くフィルタ（`/c/*`）
const CLOSE: &[Op] = &[Add("connection", b"x-foo, Close"), See("connection")];

struct Env {
    _dir: tempfile::TempDir,
    ports: Ports,
    veil: VeilProcess,
    seen: Arc<Mutex<Vec<UpstreamSeen>>>,
}

fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (up, seen) =
        spawn_recording_upstream(|_| (200, "X-Up: 1\r\n".to_string(), b"hello".to_vec()));
    let (h2c, _) = spawn_recording_h2c_upstream();
    std::fs::write(dir.path().join("f.txt"), "hello").unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let mut c = listeners_toml(ports, &cert, &key);
    c.push_str("\n[wasm]\nenabled = true\n");
    let mut routes = String::new();
    let mut n = 0;
    let mut add = |path: &str, modules: &[String], action: &str| {
        let mut names = Vec::new();
        for m in modules {
            n += 1;
            let wat = dir.path().join(format!("m{n}.wat"));
            std::fs::write(&wat, m).unwrap();
            c.push_str(&format!(
                "\n[[wasm.modules]]\nname = \"m{n}\"\npath = \"{}\"\ninstance_reuse = {}\n\
                 [wasm.modules.capabilities]\nallow_request_headers_read = true\n\
                 allow_request_headers_write = true\nallow_response_headers_read = true\n\
                 allow_response_headers_write = true\nallow_request_body_read = {body}\n\
                 allow_request_body_write = {body}\n\
                 allow_response_body_read = {body}\nallow_response_body_write = {body}\n",
                tp(&wat),
                // 使い回すインスタンスと要求ごとに作るインスタンスの両方
                n % 2 == 0,
                body = m.contains("proxy_on_request_body"),
            ));
            names.push(format!("\"m{n}\""));
        }
        routes.push_str(&format!(
            "\n[[route]]\nmodules = [{}]\n[route.conditions]\npath = \"{path}\"\n[route.action]\n{action}\n",
            names.join(", ")
        ));
    };
    let proxy = format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{up}\"");
    let to_h2c = format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{h2c}\"\nuse_h2c = true");
    let file = |mode: &str| {
        format!(
            "type = \"File\"\npath = \"{}\"\nmode = \"{mode}\"",
            tp(&dir.path().join("f.txt"))
        )
    };
    for (path, ops, _) in REQUESTS {
        add(path, &[module(ops, &[], false)], &proxy);
    }
    for (path, ops, _) in RESPONSES {
        add(path, &[module(&[], ops, false)], &proxy);
    }
    for (path, action) in [
        ("/c/h1", proxy.clone()),
        ("/c/h2", to_h2c),
        ("/c/mem", file("memory")),
        ("/c/send", file("sendfile")),
    ] {
        add(path, &[module(&[], CLOSE, false)], &action);
    }
    add(
        "/chain",
        &[
            module(&[Rep("content-length", b"0")], &[], false),
            module(&[See("content-length")], &[], false),
        ],
        &proxy,
    );
    add(
        "/body",
        &[module(
            &[Del("content-length")],
            &[Del("content-length")],
            true,
        )],
        &proxy,
    );
    add(
        "/value",
        &[module(
            &[
                Rep("x-pad", b" \t v \t"),
                Rep("x-in", b"a\tb"),
                Rep("x-ctl", b"a\x01b"),
                Rep("x-del", b"a\x7fb"),
            ],
            &[
                Add("x-pad", b" \t v \t"),
                Add("x-in", b"a\tb"),
                Add("x-ctl", b"a\x01b"),
                Rep("x-up", b"a\r\nx-inj: 1"),
            ],
            false,
        )],
        &proxy,
    );
    add("/up/del", &[module(&[Del("upgrade")], &[], false)], &proxy);
    add(
        "/up/conn",
        &[module(&[Del("connection")], &[], false)],
        &proxy,
    );
    add("/up/none", &[module(&[], &[], false)], &proxy);
    add("/plain", &[module(&[], &[], false)], &proxy);
    c.push_str(&routes);
    let veil = spawn_config(dir.path(), ports, &c);
    Env {
        _dir: dir,
        ports,
        veil,
        seen,
    }
}

impl Env {
    /// 上流が受けた要求を取り出す
    fn take(&self) -> Vec<UpstreamSeen> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }

    /// `path` へ 2 回 POST（`body`）を送る。HTTP/1.1 は 1 本のキープアライブの接続で、`chunked` なら chunked で送る
    fn post(&self, proto: Proto, path: &str, body: &str, chunked: bool) -> Vec<HttpResponse> {
        if proto != Proto::H1 {
            return (0..2)
                .map(|_| fetch(proto, self.ports, "POST", path, &[], body.as_bytes()))
                .collect();
        }
        let framed = if chunked {
            format!(
                "Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                body.len()
            )
        } else {
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        };
        let req = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\n{framed}");
        h1_exchange(self.ports.clear, &[&req, &req], 2, &self.veil).0
    }
}

/// 要求の見出しのヘッダ `name` の値を全部
fn head_values<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect()
}

fn values<'a>(r: &'a HttpResponse, name: &str) -> Vec<&'a str> {
    r.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// HTTP/1.1 の 1 本の接続へ `reqs` を（それぞれ 1 回の書き込みで）送って応答を `n` 個読む。最初の書き込みに 2 つの要求を
/// 入れられるので、書き込みと応答の数は別。最後の応答の後に veil が閉じたか（1 秒待つ）も返す
fn h1_exchange(
    port: u16,
    reqs: &[&str],
    n: usize,
    veil: &VeilProcess,
) -> (Vec<HttpResponse>, bool) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut buf = Vec::new();
    let mut out: Vec<HttpResponse> = Vec::new();
    let mut tmp = [0u8; 4096];
    for i in 0..n {
        if let Some(r) = reqs.get(i) {
            s.write_all(r.as_bytes()).unwrap();
        }
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let r = parse_http1_response(&buf[..end + 4]).unwrap();
                let len: usize = values(&r, "content-length")
                    .first()
                    .map_or(0, |v| v.parse().unwrap());
                if buf.len() >= end + 4 + len {
                    let body = buf[end + 4..end + 4 + len].to_vec();
                    buf.drain(..end + 4 + len);
                    out.push(HttpResponse { body, ..r });
                    break;
                }
            }
            let got = s.read(&mut tmp).unwrap_or(0);
            assert!(
                got > 0,
                "no response {i}: {:?}\n{}",
                String::from_utf8_lossy(&buf),
                veil.log()
            );
            buf.extend_from_slice(&tmp[..got]);
        }
    }
    assert!(
        buf.is_empty(),
        "stray bytes: {:?}",
        String::from_utf8_lossy(&buf)
    );
    s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let closed = match s.read(&mut tmp) {
        Ok(0) => true,
        Ok(_) => panic!("unexpected bytes after the last response"),
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
    };
    (out, closed)
}

/// 上流が受けた要求 `u` の枠付けが、本文 `body` の長さと合う 1 つだけか（接続のヘッダのうちフィルタが置いた値も無い）
fn assert_framed(u: &UpstreamSeen, body: &str, what: &str) {
    assert!(u.complete, "{what}: {u:?}");
    assert_eq!(String::from_utf8_lossy(&u.body), body, "{what}: {u:?}");
    let len = head_values(&u.head, "content-length");
    let te = head_values(&u.head, "transfer-encoding");
    let n = body.len().to_string();
    assert!(
        (len == [n.as_str()] && te.is_empty())
            || (len.is_empty() && te.len() == 1 && te[0].eq_ignore_ascii_case("chunked")),
        "{what}: {u:?}"
    );
    for name in ["keep-alive", "proxy-connection", "trailer", "te", "upgrade"] {
        assert!(head_values(&u.head, name).is_empty(), "{what}: {u:?}");
    }
    for v in head_values(&u.head, "connection") {
        assert!(!v.to_ascii_lowercase().contains("x-ok"), "{what}: {u:?}");
    }
}

fn run_requests(proto: Proto) {
    let e = start();
    for (path, _, read) in REQUESTS {
        for chunked in [false, true] {
            if chunked && proto != Proto::H1 {
                continue;
            }
            let what = format!("{proto:?} {path} chunked={chunked}");
            let rs = e.post(proto, path, SMUGGLED, chunked);
            for r in &rs {
                assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]), "{what}");
            }
            let seen = e.take();
            assert_eq!(seen.len(), 2, "{what}: {seen:?}");
            for u in &seen {
                assert!(u.head.starts_with("POST "), "{what}: {u:?}");
                assert_framed(u, SMUGGLED, &what);
                let got = head_values(&u.head, "x-seen");
                assert_eq!(got.len(), 1, "{what}: {u:?}");
                assert!(read.is_empty() || got == [*read], "{what}: {u:?}");
            }
        }
    }
    // 後のフィルタが見るのは元の行（前のフィルタの値ではない）
    e.post(Proto::H1, "/chain", SMUGGLED, false);
    for u in e.take() {
        assert_framed(&u, SMUGGLED, "chain");
        assert_eq!(
            head_values(&u.head, "x-seen"),
            [SMUGGLED.len().to_string()],
            "{u:?}"
        );
    }
    // 本文を替えるために `content-length` を消すフィルタ
    for r in e.post(proto, "/body", SMUGGLED, false) {
        assert_eq!((r.status, &r.body[..]), (200, &b"replaced!"[..]));
        let len = values(&r, "content-length");
        assert!(
            len == ["9"] || (len.is_empty() && proto != Proto::H1),
            "{len:?}"
        );
    }
    let seen = e.take();
    assert_eq!(seen.len(), 2, "{proto:?}: {seen:?}");
    for u in &seen {
        assert_framed(u, "replaced!", "body");
    }
}

fn run_responses(proto: Proto) {
    let e = start();
    let get = |path: &str| -> Vec<HttpResponse> {
        if proto == Proto::H1 {
            let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let (rs, closed) = h1_exchange(e.ports.clear, &[&req, &req], 2, &e.veil);
            assert!(!closed, "{path}: closed\n{}", e.veil.log());
            rs
        } else {
            (0..2)
                .map(|_| fetch(proto, e.ports, "GET", path, &[], b""))
                .collect()
        }
    };
    let hop = |r: &HttpResponse, what: &str| {
        for name in [
            "transfer-encoding",
            "keep-alive",
            "proxy-connection",
            "te",
            "trailer",
            "upgrade",
        ] {
            assert!(
                values(r, name).is_empty(),
                "{what}: {name}: {:?}",
                r.headers
            );
        }
    };
    for (path, _, read) in RESPONSES {
        let what = format!("{proto:?} {path}");
        for r in get(path) {
            assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]), "{what}");
            let len = values(&r, "content-length");
            assert!(
                len == ["5"] || (len.is_empty() && proto != Proto::H1),
                "{what}: {:?}",
                r.headers
            );
            hop(&r, &what);
            assert!(
                values(&r, "connection")
                    .iter()
                    .all(|v| proto == Proto::H1 && v.eq_ignore_ascii_case("keep-alive")),
                "{what}: {:?}",
                r.headers
            );
            assert_eq!(values(&r, "x-seen"), [*read], "{what}");
        }
    }
    // 閉じる求め（転送する応答の書き手ごと）
    for path in ["/c/h1", "/c/h2", "/c/mem", "/c/send"] {
        let what = format!("{proto:?} {path}");
        let r = if proto == Proto::H1 {
            let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let (mut rs, closed) = h1_exchange(e.ports.clear, &[&req], 1, &e.veil);
            assert!(closed, "{what}: kept\n{}", e.veil.log());
            let r = rs.pop().unwrap();
            let c = values(&r, "connection");
            assert!(
                c.len() == 1 && c[0].eq_ignore_ascii_case("close"),
                "{what}: {:?}",
                r.headers
            );
            r
        } else {
            let r = fetch(proto, e.ports, "GET", path, &[], b"");
            assert!(values(&r, "connection").is_empty(), "{what}");
            r
        };
        assert_eq!(r.status, 200, "{what}");
        assert_eq!(values(&r, "x-seen"), ["x-foo, Close"], "{what}");
        hop(&r, &what);
    }
    // 値
    e.take();
    let r = &get("/value")[0];
    assert_eq!(r.status, 200, "{proto:?}");
    assert_eq!(values(r, "x-pad"), ["v"], "{proto:?}: {:?}", r.headers);
    assert_eq!(values(r, "x-in"), ["a\tb"], "{proto:?}");
    assert_eq!(values(r, "x-up"), ["1"], "{proto:?}");
    assert!(
        values(r, "x-ctl").is_empty() && values(r, "x-inj").is_empty(),
        "{proto:?}: {:?}",
        r.headers
    );
    for u in e.take() {
        assert!(u.head.contains(": v\r\n"), "{proto:?}: {u:?}");
        assert_eq!(head_values(&u.head, "x-pad"), ["v"], "{proto:?}: {u:?}");
        assert_eq!(head_values(&u.head, "x-in"), ["a\tb"], "{proto:?}");
        assert!(
            head_values(&u.head, "x-ctl").is_empty() && head_values(&u.head, "x-del").is_empty(),
            "{proto:?}: {u:?}"
        );
    }
}

/// 要求の `upgrade` を消したら普通の要求として渡し、後ろに届いていた次の要求は veil が経路を決める
#[test]
fn b746_removing_upgrade_makes_an_ordinary_request_on_http1() {
    let e = start();
    let ws = |path: &str, framing: &str, body: &str| {
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             X-Req: ws\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{framing}\r\n{body}"
        )
    };
    let next = "GET /plain HTTP/1.1\r\nHost: localhost\r\nX-Req: next\r\n\r\n";
    let cl = format!("Content-Length: {}\r\n", SMUGGLED.len());
    let chunks = format!("{:x}\r\n{SMUGGLED}\r\n0\r\n\r\n", SMUGGLED.len());
    for (framing, wire, body) in [
        ("", "", ""),
        (cl.as_str(), SMUGGLED, SMUGGLED),
        ("Transfer-Encoding: chunked\r\n", chunks.as_str(), SMUGGLED),
    ] {
        let req = ws("/up/del", framing, wire) + next;
        let (rs, _) = h1_exchange(e.ports.clear, &[&req], 2, &e.veil);
        for r in &rs {
            assert_eq!((r.status, &r.body[..]), (200, &b"hello"[..]), "{framing}");
        }
        let seen = e.take();
        assert_eq!(seen.len(), 2, "{framing}: {seen:?}");
        // 1 つ目が WebSocket の要求、2 つ目は veil が経路を決めた次の要求（上流へ渡すパスはどちらも `/` になる）
        assert_eq!(head_values(&seen[0].head, "x-req"), ["ws"], "{seen:?}");
        assert_eq!(head_values(&seen[1].head, "x-req"), ["next"], "{seen:?}");
        assert_eq!(String::from_utf8_lossy(&seen[0].body), body, "{seen:?}");
        assert!(seen[0].complete, "{seen:?}");
        for u in &seen {
            assert!(head_values(&u.head, "upgrade").is_empty(), "{u:?}");
            assert!(
                !head_values(&u.head, "connection")
                    .iter()
                    .any(|v| v.to_ascii_lowercase().contains("upgrade")),
                "{u:?}"
            );
        }
    }
    // 壊れた chunked は 400
    let bad = ws("/up/del", "Transfer-Encoding: chunked\r\n", "zz\r\n");
    let (rs, closed) = h1_exchange(e.ports.clear, &[&bad], 1, &e.veil);
    assert_eq!((rs[0].status, closed), (400, true));
    assert!(e.take().is_empty());
    // 消さなければ（`connection` だけを消しても）アップグレードの要求のまま上流へ届く
    for path in ["/up/none", "/up/conn"] {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", e.ports.clear)).unwrap();
        s.write_all(ws(path, "", "").as_bytes()).unwrap();
        assert!(
            wait_until(Duration::from_secs(20), || !e
                .seen
                .lock()
                .unwrap()
                .is_empty()),
            "{path}\n{}",
            e.veil.log()
        );
        let seen = e.take();
        assert_eq!(
            head_values(&seen[0].head, "upgrade"),
            ["websocket"],
            "{path}"
        );
    }
}

macro_rules! per_protocol {
    ($run:ident: $h1:ident $h2c:ident $h2:ident $h3:ident) => {
        #[test]
        fn $h1() {
            $run(Proto::H1);
        }
        #[test]
        fn $h2c() {
            $run(Proto::H2c);
        }
        #[test]
        fn $h2() {
            $run(Proto::H2Tls);
        }
        #[cfg(feature = "http3")]
        #[test]
        fn $h3() {
            $run(Proto::H3);
        }
    };
}
per_protocol!(run_requests: b746_request_framing_on_http1 b746_request_framing_on_h2c
    b746_request_framing_on_http2 b746_request_framing_on_http3);
per_protocol!(run_responses: b746_response_framing_on_http1 b746_response_framing_on_h2c
    b746_response_framing_on_http2 b746_response_framing_on_http3);
