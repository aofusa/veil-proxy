//! B-562・B-563・B-564: Proxy-Wasm のフィルタが読む接続・要求の大きさ・応答の出どころの属性の E2E（HTTP/1.1・h2c・
//! HTTP/2・HTTP/3）。
//!
//! 同じモジュールを 2 つの名前（`w1`・`w2`）で並べたルートへ要求を送り、次を確かめる:
//!
//! - 要求ヘッダの段の `source.address`・`source.port` はクライアントの本物のアドレスとポート（クライアントの側で読んだもの）、
//!   `destination.address`・`destination.port` はリスナーのアドレスとポート
//! - `request.total_size` は要求ヘッダの大きさ（名前と値の長さの和。擬似ヘッダ〈HTTP/1.1 は要求の行と `Host` から作るもの〉を
//!   含む）と、その段までに受けた本文のバイト数の和（Envoy の `bytesReceived`）: 要求ヘッダの段はヘッダだけ、要求本文の段
//!   （`w4`）・ログの段は本文も。`request.size` は `Content-Length` があればその値、無ければ受けた本文のバイト数
//! - プロキシした応答のログの段の `response.code_details` は `via_upstream`
//! - 先のフィルタ（`w1`）が `proxy_send_local_response` に渡した details（空白は `_`）を、後のフィルタ（`w2`）のログの段も読める
//!
//! - どの属性の群も読めないモジュール（`request.path` だけを許す `w3`）だけのルートでは、接続・大きさ・出どころの属性は
//!   どれも値が無い。同じルートに `"*"` のモジュール（`w1`）が並べば、`w1` は全部を読める（`w3` は読めないまま）
//! - `allowed_properties` を変えたリロードは、リロードの後の要求から効く
//! - 要求トレーラ・応答トレーラの段も、ほかの段と同じ要求の値（接続の両端・大きさ・応答の出どころ・ステータス）を読む
//! - 1 つの接続の続く要求が、読める群の違うルート（`w5` は `source.*`、`w6` は `destination.*`、`w3` は無し）へ行っても、
//!   それぞれのモジュールは許した値だけを読む
//! - 1 つの接続（HTTP/1.1・h2c・HTTP/3）の続く要求の `request.size`・`request.total_size`・`response.code_details` は、どの段
//!   （ログの段も）でもその要求のもの: 本文の長さの違う POST を続けても、フィルタのローカル応答の次にプロキシした要求を
//!   送っても、前の要求の値を読まない（要求の状態は使い回す。B-563・B-564）
//! - `[::]` で待ち受けるリスナーに IPv4 のクライアントが繋ぐと、`source.address`・`destination.address` は IPv4 の形
//! - L4 のネットワークフィルタ（`w7`）も接続の両端を読む（TLS を終端する L4 のリスナーも）
//! - B-724・B-725: プラグインのローカル応答のヘッダのうちフィールドとして書けない名前（後ろに空白のある `content-length `・
//!   疑似ヘッダの `:status`・`x:y`）は捨て、書けるもの（`content-type`・`x-ok`）は残る。1xx のローカル応答は 500 で届く
//! - B-736: プラグインのローカル応答の枠付けと接続のヘッダ（`content-length`・`transfer-encoding`・`keep-alive`・
//!   `proxy-connection`・`upgrade`・`te`・`trailer`・`connection`）は届かず、長さは書き手が本文から決める。`connection` に
//!   `close` を入れた応答は、HTTP/1.1 では `Connection: close` を 1 つ書いて veil が閉じる（ほかの token だけなら保つ）
//! - B-737: 本文を付けた 204・304 のローカル応答は本文も `content-length` も送らない（HTTP/2・HTTP/3 も）
//! - B-745: ローカル応答のヘッダの値の前後の SP・HTAB は除き、HTAB 以外の制御文字のある組は捨てる
//!
//! モジュールは値を共有データ（モジュールの名前ごと）に書き、`/<組>/dump/<キー>` で返す（`a` は `w1`、`b` は `w2`、`c` は
//! `w3`、`d` は `w4`、`e` は `w5`、`f` は `w6`、`g` は `w7`）。値の形: 属性ごとに 4 バイトの LE の長さと値（値が無ければ長さが
//! `0xffffffff`）。

use super::standalone::parity::*;
use super::standalone::*;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// 要求ヘッダの段で `q`、要求本文の段で `b`、要求トレーラの段で `r`、応答トレーラの段で `s`、ログの段で `l` に属性を書く
/// モジュール。要求のパス（`/<組>/<タグ>`）の 4〜5 バイト目で振る舞いを
/// 変える: `du`（`/<組>/dump/<キー>`）は共有データの `<キー>` を本文にして 200 を返す（記録しない）。`ld` は要求ヘッダの段で
/// details `denied by<TAB>filter` の 403 を返す。`lh` は本文 `denied by<TAB>filter` の 403 を、512 に置いたヘッダの表
/// （`content-length : 3`・`:status: 200`・`x:y: 1`・`content-type: application/json`・`x-ok: 1`）を付けて返す（記録しない。
/// B-724）。`eh` は 103 のローカル応答を返す（記録しない。B-725）。`lf` は本文 `abc` の 200 を、2048 に置いた枠付けと接続の
/// ヘッダ（`content-length: 99`・`transfer-encoding: chunked`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`・
/// `connection: x-foo, close`）と `x-ok: 1` を付けて返す（B-736）。`lk` は同じで `connection: keep-alive, x-foo`（2560）。
/// `lv` は本文 `abc` の 200 を、3072 に置いた値の組（`x-pad: " \t v \t"`・`x-in: "a\tb"`・`x-ctl: "a\x01b"`・
/// `x-del: "a\x7fb"`・`x-ok: 1`）を付けて返す（B-745）。`n4`・`n3` は本文 `abc` の 204・304 を返す（B-737）。どれも記録
/// しない。それ以外は続ける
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
  (data (i32.const 160) "qlbrs")
  (data (i32.const 176) "denied by\09filter")
  (data (i32.const 224) "response\00code")
  (data (i32.const 240) "n")
  (data (i32.const 2048) "\09\00\00\00\0e\00\00\00\02\00\00\00\11\00\00\00\07\00\00\00\0a\00\00\00\09\00\00\00\10\00\00\00\0a\00\00\00\07\00\00\00\03\00\00\00\02\00\00\00\08\00\00\00\07\00\00\00\03\00\00\00\0a\00\00\00\0c\00\00\00\04\00\00\00\01\00\00\00content-length\0099\00transfer-encoding\00chunked\00keep-alive\00timeout=5\00proxy-connection\00keep-alive\00upgrade\00h2c\00te\00trailers\00trailer\00x-t\00connection\00x-foo, close\00x-ok\001\00")
  (data (i32.const 2560) "\09\00\00\00\0e\00\00\00\02\00\00\00\11\00\00\00\07\00\00\00\0a\00\00\00\09\00\00\00\10\00\00\00\0a\00\00\00\07\00\00\00\03\00\00\00\02\00\00\00\08\00\00\00\07\00\00\00\03\00\00\00\0a\00\00\00\11\00\00\00\04\00\00\00\01\00\00\00content-length\0099\00transfer-encoding\00chunked\00keep-alive\00timeout=5\00proxy-connection\00keep-alive\00upgrade\00h2c\00te\00trailers\00trailer\00x-t\00connection\00keep-alive, x-foo\00x-ok\001\00")
  (data (i32.const 3072) "\05\00\00\00\05\00\00\00\06\00\00\00\04\00\00\00\03\00\00\00\05\00\00\00\03\00\00\00\05\00\00\00\03\00\00\00\04\00\00\00\01\00\00\00x-pad\00 \09 v \09\00x-in\00a\09b\00x-ctl\00a\01b\00x-del\00a\7fb\00x-ok\001\00")
  (data (i32.const 3584) "abc")
  (data (i32.const 512) "\05\00\00\00\0f\00\00\00\01\00\00\00\07\00\00\00\03\00\00\00\03\00\00\00\01\00\00\00\0c\00\00\00\10\00\00\00\04\00\00\00\01\00\00\00content-length \003\00:status\00200\00x:y\001\00content-type\00application/json\00x-ok\001\00")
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
    (if (i32.eq (local.get $t) (i32.const 0x686c))
      (then
        (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 176) (i32.const 16)
          (i32.const 512) (i32.const 117) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x6865))
      (then
        (drop (call $slr (i32.const 103) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x666c))
      (then
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 3584) (i32.const 3)
          (i32.const 2048) (i32.const 236) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x6b6c))
      (then
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 3584) (i32.const 3)
          (i32.const 2560) (i32.const 241) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x766c))
      (then
        (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 3584) (i32.const 3)
          (i32.const 3072) (i32.const 93) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x346e))
      (then
        (drop (call $slr (i32.const 204) (i32.const 0) (i32.const 0) (i32.const 3584) (i32.const 3)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))
    (if (i32.eq (local.get $t) (i32.const 0x336e))
      (then
        (drop (call $slr (i32.const 304) (i32.const 0) (i32.const 0) (i32.const 3584) (i32.const 3)
          (i32.const 0) (i32.const 0) (i32.const -1)))
        (return (i32.const 1))))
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
  (func (export "proxy_on_request_body") (param i32 i32 i32) (result i32)
    (if (i32.eq (call $tag) (i32.const 0x7564)) (then (return (i32.const 0))))
    (global.set $pos (i32.const 1024))
    (call $rec (i32.const 0) (i32.const 12))
    (call $rec (i32.const 96) (i32.const 18))
    (call $rec (i32.const 120) (i32.const 12))
    (call $save (i32.const 162))
    (i32.const 0))
  ;; トレーラの段: 要求のパス・接続の両端・大きさ・応答の出どころ・ステータス
  (func $trailers (param $key i32)
    (global.set $pos (i32.const 1024))
    (call $rec (i32.const 0) (i32.const 12))
    (call $rec (i32.const 16) (i32.const 14))
    (call $rec (i32.const 48) (i32.const 19))
    (call $rec (i32.const 96) (i32.const 18))
    (call $rec (i32.const 120) (i32.const 12))
    (call $rec (i32.const 136) (i32.const 21))
    (call $rec (i32.const 224) (i32.const 13))
    (call $save (local.get $key)))
  (func (export "proxy_on_request_trailers") (param i32 i32) (result i32)
    (call $trailers (i32.const 163))
    (i32.const 0))
  (func (export "proxy_on_response_trailers") (param i32 i32) (result i32)
    (call $trailers (i32.const 164))
    (i32.const 0))
  ;; L4 のネットワークフィルタ: 下流のデータが届くたびに接続の両端を `n` に書く（データは変えない）
  (func (export "proxy_on_new_connection") (param i32) (result i32) (i32.const 0))
  (func (export "proxy_on_downstream_data") (param i32 i32 i32) (result i32)
    (global.set $pos (i32.const 1024))
    (call $rec (i32.const 16) (i32.const 14))
    (call $rec (i32.const 32) (i32.const 11))
    (call $rec (i32.const 48) (i32.const 19))
    (call $rec (i32.const 72) (i32.const 16))
    (call $save (i32.const 240))
    (i32.const 0))
  (func (export "proxy_on_upstream_data") (param i32 i32 i32) (result i32) (i32.const 0))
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

/// 設定。`w1`・`w2`・`w4` は `allowed_properties = ["*"]`（`w4` は要求の本文も受け、`instance_reuse`）、`w5` は `source.*`、`w6` は
/// `destination.*`、`w7` は両方（L4 のリスナーの試験が使う）、`w3` は `w3`（TOML の配列。`w3` の節を最後に置く: リロードの
/// 試験が書き換える）。`grpc` はトレーラを返す
/// h2c の上流
fn config(ports: Ports, dir: &std::path::Path, upstream: u16, grpc: u16, w3: &str) -> String {
    let (cert, key) = write_self_signed(dir);
    let wat = dir.join("attrs.wat");
    std::fs::write(&wat, MODULE).unwrap();
    let mut c = listeners_toml(ports, &cert, &key);
    c.push_str("\n[wasm]\nenabled = true\n");
    // `w4` は `instance_reuse`（`w4` だけのルートは要求の段を続けて呼ぶ経路、`w2` と並ぶルートはモジュールごとに呼ぶ経路）
    for (name, allowed, body) in [
        ("w1", r#"["*"]"#, false),
        ("w2", r#"["*"]"#, false),
        ("w4", r#"["*"]"#, true),
        ("w5", r#"["request.path", "source.*"]"#, false),
        ("w6", r#"["request.path", "destination.*"]"#, false),
        (
            "w7",
            r#"["request.path", "source.*", "destination.*"]"#,
            false,
        ),
        ("w3", w3, false),
    ] {
        c.push_str(&format!(
            r#"
[[wasm.modules]]
name = "{name}"
path = "{wat}"
instance_reuse = {body}
[wasm.modules.capabilities]
allow_send_local_response = true
allow_shared_data = true
allow_request_headers_read = true
allow_request_body_read = {body}
allowed_properties = {allowed}
"#,
            wat = tp(&wat),
        ));
    }
    let respond = "type = \"Respond\"\nstatus = 200\nbody = \"fixed\"";
    // B-737: 本文を付けた 204・304 の固定応答（読み込みで本文を捨てる）
    let respond204 = "type = \"Respond\"\nstatus = 204\nbody = \"abc\"";
    let respond304 = "type = \"Respond\"\nstatus = 304\nbody = \"abc\"";
    let proxy = format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{upstream}\"");
    let h2c = format!("type = \"Proxy\"\nurl = \"http://127.0.0.1:{grpc}\"\nuse_h2c = true");
    for (path, modules, action) in [
        ("/a/dump/*", "\"w1\"", respond),
        ("/b/dump/*", "\"w2\"", respond),
        ("/c/dump/*", "\"w3\"", respond),
        ("/d/dump/*", "\"w4\"", respond),
        ("/e/dump/*", "\"w5\"", respond),
        ("/f/dump/*", "\"w6\"", respond),
        ("/g/dump/*", "\"w7\"", respond),
        ("/a/px", "\"w1\", \"w2\"", proxy.as_str()),
        ("/a/ld", "\"w1\", \"w2\"", respond),
        ("/a/lh", "\"w1\"", respond),
        ("/a/eh", "\"w1\"", respond),
        ("/a/lf", "\"w1\"", respond),
        ("/a/lk", "\"w1\"", respond),
        ("/a/lv", "\"w1\"", respond),
        ("/a/n4", "\"w1\"", respond),
        ("/a/n3", "\"w1\"", respond),
        ("/a/r4", "\"w1\"", respond204),
        ("/a/r3", "\"w1\"", respond304),
        ("/a/gr", "\"w1\"", h2c.as_str()),
        ("/c/px", "\"w3\"", proxy.as_str()),
        ("/c/mx", "\"w3\", \"w1\"", proxy.as_str()),
        ("/d/bd", "\"w4\"", proxy.as_str()),
        ("/d/b2", "\"w4\"", proxy.as_str()),
        ("/d/bm", "\"w4\", \"w2\"", proxy.as_str()),
        ("/e/px", "\"w5\"", proxy.as_str()),
        ("/f/px", "\"w6\"", proxy.as_str()),
    ] {
        c.push_str(&format!(
            "\n[[route]]\nmodules = [{modules}]\n[route.conditions]\npath = \"{path}\"\n\
             [route.action]\n{action}\n"
        ));
    }
    c
}

/// gRPC の形の応答を返す h2c の上流: HEADERS（200）→ DATA → トレーラ（`grpc-status: 0`）。要求の本文は読み捨てる
fn spawn_trailers_upstream() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            loop {
                let Ok((tcp, _)) = l.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(tcp).await else {
                        return;
                    };
                    while let Some(Ok((req, mut respond))) = conn.accept().await {
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            while let Some(Ok(c)) = body.data().await {
                                let _ = body.flow_control().release_capacity(c.len());
                            }
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-type", "application/grpc")
                                .body(())
                                .unwrap();
                            let Ok(mut send) = respond.send_response(resp, false) else {
                                return;
                            };
                            let _ = send.send_data(Bytes::from_static(&[0, 0, 0, 0, 0]), false);
                            let mut trailers = http::HeaderMap::new();
                            trailers.insert("grpc-status", "0".parse().unwrap());
                            let _ = send.send_trailers(trailers);
                        });
                    }
                });
            }
        });
    });
    port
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
/// リスナーのポート、`header` は要求ヘッダの大きさ、`size` は `request.size`〈`Content-Length` を送ったらその値、無ければ
/// 受けた本文のバイト数で、要求ヘッダの段はまだ 0〉）。`request.total_size` は要求ヘッダの段では要求ヘッダの大きさだけ
fn assert_all_values(
    q: &[Option<Vec<u8>>],
    path: &str,
    client: SocketAddr,
    listener: u16,
    header: u64,
    size: u64,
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
    assert_eq!(int(&q[5]), Some(header), "{what}");
    assert_eq!(int(&q[6]), Some(size), "{what}");
}

/// 要求ヘッダの段の `request.size`（HTTP/1.1 は `Content-Length` を送る。HTTP/2・HTTP/3 は送らないので、本文を受ける前は 0）
fn header_phase_size(proto: Proto, body: &[u8]) -> u64 {
    match proto {
        Proto::H1 => body.len() as u64,
        _ => 0,
    }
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
    start_with(dir, ports, w3, info, false, "")
}

/// [`start`] の、リスナーを `[::]` で待ち受けられる版（`any`）。`extra` は設定の最後に足す TOML
fn start_with(
    dir: &std::path::Path,
    ports: Ports,
    w3: &str,
    info: bool,
    any: bool,
    extra: &str,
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
    let mut text = config(ports, dir, upstream, spawn_trailers_upstream(), w3);
    if any {
        for port in [ports.tls, ports.clear] {
            let from = format!("\"127.0.0.1:{port}\"");
            assert!(text.contains(&from), "{text}");
            text = text.replace(&from, &format!("\"[::]:{port}\""));
        }
    }
    if info {
        const LEVEL: &str = "[logging]\nlevel = \"";
        let at = text.find(LEVEL).unwrap() + LEVEL.len();
        let end = at + text[at..].find('"').unwrap();
        text.replace_range(at..end, "info");
    }
    text.push_str(extra);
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
    let body = BODY.len() as u64;
    let q_size = header_phase_size(proto, BODY);

    // プロキシした応答
    let (status, client, header_size) = send(proto, ports, "POST", "/a/px", BODY);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let q = dump(proto, ports, &veil, "a", "q");
    let what = format!("{proto:?} request headers: {q:?}");
    assert_all_values(&q, "/a/px", client, listener, header_size, q_size, &what);
    let l = logged(proto, ports, &veil, "a", "/a/px");
    let what = format!("{proto:?} on_log of the proxied response: {l:?}");
    assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
    assert_eq!(int(&l[2]), Some(header_size + body), "{what}");
    assert_eq!(int(&l[3]), Some(body), "{what}");

    // 要求本文の段は受けた本文を数える（`w4` だけ: 続けて呼ぶ経路〈`instance_reuse` のモジュール 1 つ〉と、モジュールごとに
    // 呼ぶ経路〈`w4` と `w2`〉）。ログの段も本文の全体
    for path in ["/d/bd", "/d/bm"] {
        let (status, client, header_size) = send(proto, ports, "POST", path, BODY);
        assert_eq!(status, 200, "{proto:?} {path}\n{}", veil.log());
        let q = dump(proto, ports, &veil, "d", "q");
        let what = format!("{proto:?} {path} request headers: {q:?}");
        assert_all_values(&q, path, client, listener, header_size, q_size, &what);
        let b = dump(proto, ports, &veil, "d", "b");
        let what = format!("{proto:?} {path} request body: {b:?}");
        assert_eq!(text(&b[0]).as_deref(), Some(path), "{what}");
        assert_eq!(int(&b[1]), Some(header_size + body), "{what}");
        assert_eq!(int(&b[2]), Some(body), "{what}");
        let l = logged(proto, ports, &veil, "d", path);
        let what = format!("{proto:?} {path} on_log: {l:?}");
        assert_eq!(int(&l[2]), Some(header_size + body), "{what}");
        assert_eq!(int(&l[3]), Some(body), "{what}");
    }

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
    let q = dump(proto, ports, &veil, "a", "q");
    assert_all_values(
        &q,
        "/c/mx",
        client,
        listener,
        header_size,
        q_size,
        &format!("{proto:?} w1 next to w3: {q:?}"),
    );
    let l = logged(proto, ports, &veil, "a", "/c/mx");
    let what = format!("{proto:?} w1 on_log next to w3: {l:?}");
    assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
    assert_eq!(int(&l[2]), Some(header_size + body), "{what}");
    let q = dump(proto, ports, &veil, "c", "q");
    assert_no_values(&q, "/c/mx", &format!("{proto:?} w3 next to w1: {q:?}"));
}

/// 本文（5 バイト）と要求トレーラ（`x-tr: 1`）の付いた要求を `path` へ送り、ステータスとクライアントの側のアドレスを返す
/// （応答のトレーラまで読む）
#[cfg(feature = "grpc")]
fn send_with_trailers(proto: Proto, ports: Ports, path: &str) -> (u16, SocketAddr) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut trailers = http::HeaderMap::new();
    trailers.insert("x-tr", "1".parse().unwrap());
    let body = Bytes::from_static(&[0, 0, 0, 0, 0]);
    let headers = [("content-type", "application/grpc"), ("te", "trailers")];
    rt.block_on(async move {
        match proto {
            Proto::H2c | Proto::H2Tls => {
                let tls = proto == Proto::H2Tls;
                let port = if tls { ports.tls } else { ports.clear };
                let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let local = tcp.local_addr().unwrap();
                let owned: Vec<(String, String)> = headers
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect();
                let req = h2_request(tls, port, "POST", path, &owned);
                let status = if tls {
                    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(
                        tls_client_config(b"h2"),
                    ));
                    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
                    let io = connector.connect(name, tcp).await.unwrap();
                    h2_send_with_trailers(io, req, body, trailers).await
                } else {
                    h2_send_with_trailers(tcp, req, body, trailers).await
                };
                (status, local)
            }
            #[cfg(feature = "http3")]
            Proto::H3 => {
                use bytes::Buf;
                let (endpoint, mut send) = h3_connect(ports.tls).await.unwrap();
                let local = endpoint.local_addr().unwrap();
                let req = h3_request(ports.tls, "POST", path, &headers);
                let mut stream = send.send_request(req).await.unwrap();
                stream.send_data(body).await.unwrap();
                stream.send_trailers(trailers).await.unwrap();
                stream.finish().await.unwrap();
                let resp = tokio::time::timeout(Duration::from_secs(60), stream.recv_response())
                    .await
                    .expect("HTTP/3 response")
                    .unwrap();
                while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                    chunk.advance(chunk.remaining());
                }
                let _ = stream.recv_trailers().await;
                drop(endpoint);
                (resp.status().as_u16(), local)
            }
            other => unreachable!("{other:?} has no request trailers"),
        }
    })
}

#[cfg(feature = "grpc")]
async fn h2_send_with_trailers<T>(
    io: T,
    req: http::Request<()>,
    body: Bytes,
    trailers: http::HeaderMap,
) -> u16
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client, conn) = h2::client::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let (resp, mut send) = client.send_request(req, false).unwrap();
    send.send_data(body, false).unwrap();
    send.send_trailers(trailers).unwrap();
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
    let _ = b.trailers().await;
    status
}

/// 要求トレーラ・応答トレーラの段も、ほかの段と同じ要求の値を読む: 接続の両端、本文を受け終えた大きさ（要求ヘッダの段の
/// `request.total_size` + 本文）、応答トレーラの段の `response.code_details`（`via_upstream`）と `response.code`。要求トレーラの
/// 段は応答の前なので、応答の出どころとステータスは値が無い（Envoy と同じ）
#[cfg(feature = "grpc")]
fn run_trailers(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start(dir.path(), ports, W3_NO_GROUP, false);
    let listener = match proto {
        Proto::H1 | Proto::H2c => ports.clear,
        Proto::H2Tls | Proto::H3 => ports.tls,
    };
    let (status, client) = send_with_trailers(proto, ports, "/a/gr");
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let q = dump(proto, ports, &veil, "a", "q");
    assert_eq!(text(&q[0]).as_deref(), Some("/a/gr"), "{proto:?} {q:?}");
    // 要求ヘッダの段の `request.total_size` は要求ヘッダの大きさだけ
    let header = int(&q[5]).unwrap_or_else(|| panic!("{proto:?} request headers: {q:?}"));
    for (key, phase, details, code) in [
        ("r", "request trailers", None, None),
        ("s", "response trailers", Some("via_upstream"), Some(200)),
    ] {
        let t = dump(proto, ports, &veil, "a", key);
        let what = format!("{proto:?} {phase}: {t:?}\n{}", veil.log());
        assert_eq!(text(&t[0]).as_deref(), Some("/a/gr"), "{what}");
        assert_eq!(
            text(&t[1]),
            Some(format!("127.0.0.1:{}", client.port())),
            "{what}"
        );
        assert_eq!(text(&t[2]), Some(format!("127.0.0.1:{listener}")), "{what}");
        assert_eq!(int(&t[3]), Some(header + 5), "{what}");
        assert_eq!(int(&t[4]), Some(5), "{what}");
        assert_eq!(text(&t[5]).as_deref(), details, "{what}");
        assert_eq!(int(&t[6]), code, "{what}");
    }
}

/// HTTP/1.1 の応答を 1 つ読む（`Content-Length` か chunked。続く要求のために接続は閉じない）
fn read_http1_response(s: &mut std::net::TcpStream) -> u16 {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = s.read(&mut byte).unwrap();
        assert_eq!(n, 1, "connection closed in the response head: {buf:?}");
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_ascii_lowercase())
        })
    };
    if let Some(n) = header("content-length") {
        let mut body = vec![0u8; n.parse().unwrap()];
        s.read_exact(&mut body).unwrap();
    } else if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        loop {
            let mut line = Vec::new();
            while !line.ends_with(b"\r\n") {
                s.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            let size = usize::from_str_radix(
                std::str::from_utf8(&line)
                    .unwrap()
                    .trim()
                    .split(';')
                    .next()
                    .unwrap(),
                16,
            )
            .unwrap();
            let mut chunk = vec![0u8; size + 2];
            s.read_exact(&mut chunk).unwrap();
            if size == 0 {
                break;
            }
        }
    }
    status
}

/// 1 つの接続の続く要求が、読める群の違うルートへ行く: `/e/px`（`w5`: `source.*`）→ `/f/px`（`w6`: `destination.*`）→
/// `/c/px`（`w3`: どの群も無い）。それぞれのモジュールは許した値だけを読む（接続の両端は接続ごとに 1 つ作り、自分の側は
/// `destination.*` を読めるルートの要求が来たときに読む）
fn run_keepalive(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start(dir.path(), ports, W3_NO_GROUP, false);
    let paths = ["/e/px", "/f/px", "/c/px"];
    let (client, listener) = match proto {
        Proto::H1 => {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", ports.clear)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let local = s.local_addr().unwrap();
            for path in paths {
                s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                    .unwrap();
                assert_eq!(read_http1_response(&mut s), 200, "{path}\n{}", veil.log());
            }
            (local, ports.clear)
        }
        Proto::H2c => {
            let port = ports.clear;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let local = rt.block_on(async {
                let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let local = tcp.local_addr().unwrap();
                let (mut client, conn) = h2::client::handshake(tcp).await.unwrap();
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                for path in paths {
                    client = client.ready().await.unwrap();
                    let req = h2_request(false, port, "GET", path, &[]);
                    let (resp, _) = client.send_request(req, true).unwrap();
                    let resp = tokio::time::timeout(Duration::from_secs(60), resp)
                        .await
                        .expect("HTTP/2 response")
                        .unwrap();
                    assert_eq!(resp.status().as_u16(), 200, "{path}");
                    let mut b = resp.into_body();
                    while let Some(chunk) = b.data().await {
                        let chunk = chunk.unwrap();
                        let _ = b.flow_control().release_capacity(chunk.len());
                    }
                }
                local
            });
            (local, port)
        }
        other => unreachable!("{other:?}"),
    };
    let e = dump(proto, ports, &veil, "e", "q");
    let what = format!("{proto:?} request 1 (source.*): {e:?}");
    assert_eq!(text(&e[0]).as_deref(), Some("/e/px"), "{what}");
    assert_eq!(
        text(&e[1]),
        Some(format!("127.0.0.1:{}", client.port())),
        "{what}"
    );
    assert_eq!(int(&e[2]), Some(u64::from(client.port())), "{what}");
    assert!(e[3..].iter().all(Option::is_none), "{what}");
    let f = dump(proto, ports, &veil, "f", "q");
    let what = format!("{proto:?} request 2 (destination.*): {f:?}");
    assert_eq!(text(&f[0]).as_deref(), Some("/f/px"), "{what}");
    assert_eq!((&f[1], &f[2]), (&None, &None), "{what}");
    assert_eq!(text(&f[3]), Some(format!("127.0.0.1:{listener}")), "{what}");
    assert_eq!(int(&f[4]), Some(u64::from(listener)), "{what}");
    assert_eq!((&f[5], &f[6]), (&None, &None), "{what}");
    let c = dump(proto, ports, &veil, "c", "q");
    assert_no_values(
        &c,
        "/c/px",
        &format!("{proto:?} request 3 (no groups): {c:?}"),
    );
}

/// 1 つの接続で要求を続けて送るクライアント（HTTP/1.1・h2c・HTTP/3）
enum KeepAlive {
    H1(std::net::TcpStream),
    H2c(tokio::runtime::Runtime, h2::client::SendRequest<Bytes>, u16),
    #[cfg(feature = "http3")]
    H3 {
        rt: tokio::runtime::Runtime,
        // 接続を使う間は endpoint も持っておく（読まない）
        _endpoint: quinn::Endpoint,
        send: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
        port: u16,
    },
}

impl KeepAlive {
    fn open(proto: Proto, ports: Ports) -> Self {
        let rt = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        match proto {
            Proto::H1 => {
                let s = std::net::TcpStream::connect(("127.0.0.1", ports.clear)).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
                KeepAlive::H1(s)
            }
            Proto::H2c => {
                let rt = rt();
                let client = rt.block_on(async {
                    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", ports.clear))
                        .await
                        .unwrap();
                    let (client, conn) = h2::client::handshake(tcp).await.unwrap();
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    client
                });
                KeepAlive::H2c(rt, client, ports.clear)
            }
            #[cfg(feature = "http3")]
            Proto::H3 => {
                let rt = rt();
                // 要求の間に接続が無通信で切れないよう PING を送る（protocol_parity_tests の長く保つ接続と同じ）
                let mut transport = quinn::TransportConfig::default();
                transport.keep_alive_interval(Some(Duration::from_secs(5)));
                let (endpoint, send) = rt.block_on(h3_connect_with(ports.tls, transport)).unwrap();
                KeepAlive::H3 {
                    rt,
                    _endpoint: endpoint,
                    send,
                    port: ports.tls,
                }
            }
            other => unreachable!("{other:?}"),
        }
    }

    /// 1 要求を送って応答を読み終え、ステータスと veil が数えるはずの要求ヘッダの大きさを返す（[`send`] と同じ数え方）
    fn send(&mut self, method: &str, path: &str, body: &[u8]) -> (u16, u64) {
        let pair = |n: &str, v: &str| (n.len() + v.len()) as u64;
        match self {
            KeepAlive::H1(s) => {
                let cl = body.len().to_string();
                let headers = [
                    ("Host", "localhost"),
                    ("Content-Length", cl.as_str()),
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
                let status = read_http1_response(s);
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
                (status, size)
            }
            KeepAlive::H2c(rt, client, port) => {
                let port = *port;
                let status = rt.block_on(async {
                    let mut client = client.clone().ready().await.unwrap();
                    let req = h2_request(
                        false,
                        port,
                        method,
                        path,
                        &[(EXTRA.0.into(), EXTRA.1.into())],
                    );
                    let (resp, mut stream) = client.send_request(req, body.is_empty()).unwrap();
                    if !body.is_empty() {
                        stream
                            .send_data(Bytes::copy_from_slice(body), true)
                            .unwrap();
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
                });
                let size = pair(":method", method)
                    + pair(":scheme", "http")
                    + pair(":authority", &format!("localhost:{port}"))
                    + pair(":path", path)
                    + pair(EXTRA.0, EXTRA.1);
                (status, size)
            }
            #[cfg(feature = "http3")]
            KeepAlive::H3 { rt, send, port, .. } => {
                use bytes::Buf;
                let port = *port;
                let status = rt.block_on(async {
                    let req = h3_request(port, method, path, &[EXTRA]);
                    let mut stream = send.send_request(req).await.unwrap();
                    if !body.is_empty() {
                        stream
                            .send_data(Bytes::copy_from_slice(body))
                            .await
                            .unwrap();
                    }
                    stream.finish().await.unwrap();
                    let resp =
                        tokio::time::timeout(Duration::from_secs(60), stream.recv_response())
                            .await
                            .expect("HTTP/3 response")
                            .unwrap();
                    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                        chunk.advance(chunk.remaining());
                    }
                    resp.status().as_u16()
                });
                let size = pair(":method", method)
                    + pair(":scheme", "https")
                    + pair(":authority", &format!("localhost:{port}"))
                    + pair(":path", path)
                    + pair(EXTRA.0, EXTRA.1);
                (status, size)
            }
        }
    }

    /// 記録を読む `f` を、接続を生かしたまま（HTTP/2・HTTP/3 は接続を動かす実行器を回しながら）別のスレッドで呼ぶ。
    /// 記録は HTTP/1.1 の別の接続で読む
    fn idle<R: Send>(&mut self, f: impl FnOnce() -> R + Send) -> R {
        let rt = match self {
            KeepAlive::H1(_) => return f(),
            KeepAlive::H2c(rt, ..) => rt,
            #[cfg(feature = "http3")]
            KeepAlive::H3 { rt, .. } => rt,
        };
        std::thread::scope(|scope| {
            let h = scope.spawn(f);
            rt.block_on(async {
                while !h.is_finished() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            h.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

/// 1 つの接続の続く要求の `request.size`・`request.total_size`・`response.code_details` は、どの段（ログの段も）でもその要求の
/// もの（要求の状態は使い回すが、前の要求の値を残さない。B-563・B-564）:
///
/// 1. `w4` のルートへ本文の長さの違う POST を 2 つ（11 バイト → 3 バイト）。要求ヘッダ・要求本文・ログの段の大きさ
/// 2. フィルタのローカル応答（`/a/ld`。details `denied_by_filter`）の次にプロキシする要求（`/a/px`）。`w1`・`w2` の要求ヘッダの
///    段の大きさとログの段の `via_upstream`・大きさ
fn run_keepalive_values(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start(dir.path(), ports, W3_NO_GROUP, false);
    let veil = &veil;
    let mut conn = KeepAlive::open(proto, ports);
    // 要求ヘッダの段の `request.size`（HTTP/1.1 は `Content-Length` を送る。HTTP/2・HTTP/3 は送らないので 0）
    let q_size = |body: u64| if proto == Proto::H1 { body } else { 0 };

    for (path, body) in [("/d/bd", BODY), ("/d/b2", &b"abc"[..])] {
        let (status, header) = conn.send("POST", path, body);
        assert_eq!(status, 200, "{proto:?} {path}\n{}", veil.log());
        let body = body.len() as u64;
        let (q, b, l) = conn.idle(|| {
            (
                dump(Proto::H1, ports, veil, "d", "q"),
                dump(Proto::H1, ports, veil, "d", "b"),
                logged(Proto::H1, ports, veil, "d", path),
            )
        });
        let what = format!("{proto:?} {path} request headers: {q:?}");
        assert_eq!(text(&q[0]).as_deref(), Some(path), "{what}");
        assert_eq!(int(&q[5]), Some(header), "{what}");
        assert_eq!(int(&q[6]), Some(q_size(body)), "{what}");
        let what = format!("{proto:?} {path} request body: {b:?}");
        assert_eq!(text(&b[0]).as_deref(), Some(path), "{what}");
        assert_eq!(int(&b[1]), Some(header + body), "{what}");
        assert_eq!(int(&b[2]), Some(body), "{what}");
        let what = format!("{proto:?} {path} on_log: {l:?}");
        assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
        assert_eq!(int(&l[2]), Some(header + body), "{what}");
        assert_eq!(int(&l[3]), Some(body), "{what}");
    }

    let (status, _) = conn.send("GET", "/a/ld", b"");
    assert_eq!(status, 403, "{proto:?}\n{}", veil.log());
    for set in ["a", "b"] {
        let l = conn.idle(|| logged(Proto::H1, ports, veil, set, "/a/ld"));
        assert_eq!(
            text(&l[1]).as_deref(),
            Some("denied_by_filter"),
            "{proto:?} on_log of {set} after the local response: {l:?}"
        );
    }
    let short: &[u8] = b"abc";
    let body = short.len() as u64;
    let (status, header) = conn.send("POST", "/a/px", short);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    for set in ["a", "b"] {
        let (q, l) = conn.idle(|| {
            (
                dump(Proto::H1, ports, veil, set, "q"),
                logged(Proto::H1, ports, veil, set, "/a/px"),
            )
        });
        let what = format!("{proto:?} {set} request headers after the local response: {q:?}");
        assert_eq!(text(&q[0]).as_deref(), Some("/a/px"), "{what}");
        assert_eq!(int(&q[5]), Some(header), "{what}");
        assert_eq!(int(&q[6]), Some(q_size(body)), "{what}");
        let what = format!("{proto:?} {set} on_log after the local response: {l:?}");
        assert_eq!(text(&l[1]).as_deref(), Some("via_upstream"), "{what}");
        assert_eq!(int(&l[2]), Some(header + body), "{what}");
        assert_eq!(int(&l[3]), Some(body), "{what}");
    }
}

/// `[::]` のソケットへ IPv4 で繋げるか（IPv6 が使えて、IPv4 射影で受けられる）
fn dual_stack() -> bool {
    let Ok(l) = std::net::TcpListener::bind("[::]:0") else {
        return false;
    };
    let port = l.local_addr().unwrap().port();
    std::net::TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(5),
    )
    .is_ok()
}

/// `[::]` で待ち受けるリスナーに IPv4 のクライアントが繋ぐと、両端は IPv4 射影（`::ffff:127.0.0.1`）で届くが、
/// `source.address`・`destination.address` は Envoy と同じく IPv4 の形。HTTP/3 の `destination.address` はワーカーが受けている
/// ソケットのアドレス（`[::]:<ポート>`）
fn run_any(proto: Proto) {
    if !dual_stack() {
        eprintln!("SKIP {proto:?}: this host cannot reach a [::] socket over IPv4");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start_with(dir.path(), ports, W3_NO_GROUP, false, true, "");
    let listener = match proto {
        Proto::H1 | Proto::H2c => ports.clear,
        Proto::H2Tls | Proto::H3 => ports.tls,
    };
    let (status, client, header_size) = send(proto, ports, "POST", "/a/px", BODY);
    assert_eq!(status, 200, "{proto:?}\n{}", veil.log());
    let q = dump(proto, ports, &veil, "a", "q");
    let what = format!("{proto:?} on [::]: {q:?}");
    if proto == Proto::H3 {
        assert_eq!(text(&q[0]).as_deref(), Some("/a/px"), "{what}");
        assert_eq!(
            text(&q[1]),
            Some(format!("127.0.0.1:{}", client.port())),
            "{what}"
        );
        assert_eq!(text(&q[3]), Some(format!("[::]:{listener}")), "{what}");
        assert_eq!(int(&q[4]), Some(u64::from(listener)), "{what}");
    } else {
        let size = header_phase_size(proto, BODY);
        assert_all_values(&q, "/a/px", client, listener, header_size, size, &what);
    }
}

/// L4 のネットワークフィルタ（`w7`: `source.*`・`destination.*`）も、HTTP と同じく接続の両端を読む（接続ごとに 1 回作る）。
/// 上流は届いたデータを返す TCP のエコー。TLS を終端する L4（`tls = "terminate"`）も同じモジュールで回す（B-562: 接続の両端は
/// ハンドシェイクの後の TLS のストリームの fd から作り、Wasm の転送は別の関数を箱に入れて待つ）
#[cfg(feature = "l4-proxy")]
fn run_l4() {
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut c in echo.incoming().flatten() {
            std::thread::spawn(move || {
                let mut buf = [0u8; 256];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 || c.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (l4, l4t) = (free_port(), free_port());
    let mut extra = String::new();
    for (name, port, tls) in [("attrs", l4, "none"), ("attrs-tls", l4t, "terminate")] {
        extra.push_str(&format!(
            "\n[[l4]]\nname = \"{name}\"\nlisten = \"127.0.0.1:{port}\"\ntls = \"{tls}\"\n\
             wasm_modules = [\"w7\"]\n[[l4.upstreams]]\naddr = \"127.0.0.1:{echo_port}\"\n"
        ));
    }
    let (veil, _) = start_with(dir.path(), ports, W3_NO_GROUP, false, false, &extra);
    for port in [l4, l4t] {
        assert!(
            wait_for_port(port, Duration::from_secs(30)),
            "{}",
            veil.log()
        );
    }
    // 接続ごとに送って返りを確かめ、フィルタが書いた接続の両端（`n`。後の接続が上書きする）を読む
    let check = |what: &str, client: SocketAddr, port: u16| {
        let n = dump(Proto::H1, ports, &veil, "g", "n");
        let what = format!("{what}: {n:?}\n{}", veil.log());
        assert_eq!(n.len(), 4, "{what}");
        assert_eq!(
            text(&n[0]),
            Some(format!("127.0.0.1:{}", client.port())),
            "{what}"
        );
        assert_eq!(int(&n[1]), Some(u64::from(client.port())), "{what}");
        assert_eq!(text(&n[2]), Some(format!("127.0.0.1:{port}")), "{what}");
        assert_eq!(int(&n[3]), Some(u64::from(port)), "{what}");
    };
    let mut c = std::net::TcpStream::connect(("127.0.0.1", l4)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let client = c.local_addr().unwrap();
    c.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    c.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping", "{}", veil.log());
    check("L4", client, l4);

    let tcp = std::net::TcpStream::connect(("127.0.0.1", l4t)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let client = tcp.local_addr().unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn =
        rustls::ClientConnection::new(std::sync::Arc::new(tls_client_config(b"http/1.1")), name)
            .unwrap();
    let mut c = rustls::StreamOwned::new(conn, tcp);
    c.write_all(b"pong").unwrap();
    let mut got = [0u8; 4];
    c.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"pong", "{}", veil.log());
    check("L4 TLS terminate", client, l4t);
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
            // `source.*` と `request.size` だけを許した: 接続の相手と本文の大きさ（要求ヘッダの段は `Content-Length`）は読め、
            // ほかは値が無い
            assert_eq!(
                text(&q[1]),
                Some(format!("127.0.0.1:{}", client.port())),
                "{what}"
            );
            assert_eq!(int(&q[2]), Some(u64::from(client.port())), "{what}");
            assert_eq!((&q[3], &q[4], &q[5]), (&None, &None, &None), "{what}");
            assert_eq!(int(&q[6]), Some(header_phase_size(proto, BODY)), "{what}");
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

/// B-724・B-725: メッシュでない経路のプラグインのローカル応答。フィールドとして書けない名前の組は捨て（HTTP/1.1 は 2 つ目の
/// 長さに見える `content-length : 3`・`x:y: 1`・`:status: 200` の行を、HTTP/2・HTTP/3 は malformed な HEADERS を送って
/// いた）、書ける組と本文はそのまま。1xx のローカル応答は 500（以前は 103 を最後の応答として送った）
fn run_local_reply_fields(proto: Proto) {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::alloc();
    let (veil, _) = start(dir.path(), ports, W3_NO_GROUP, false);
    let r = fetch(proto, ports, "GET", "/a/lh", &[], b"");
    let what = format!("{proto:?}: {:?}\n{}", r.headers, veil.log());
    let named = |n: &str| {
        r.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(r.status, 403, "{what}");
    assert_eq!(r.body, b"denied by\tfilter", "{what}");
    let len = named("content-length");
    assert!(len.len() <= 1 && len.iter().all(|v| *v == "16"), "{what}");
    assert_eq!(named("content-type"), ["application/json"], "{what}");
    assert_eq!(named("x-ok"), ["1"], "{what}");
    assert!(
        r.headers
            .iter()
            .all(|(k, _)| !k.is_empty() && k != "x" && !k.contains(':') && !k.contains(' ')),
        "{what}"
    );
    let r = fetch(proto, ports, "GET", "/a/eh", &[], b"");
    assert_eq!(r.status, 500, "{proto:?}: {:?}\n{}", r.headers, veil.log());

    // B-736: 枠付けと接続のヘッダは届かず、長さは書き手が本文から決める（HTTP/2・HTTP/3 では接続ごとのヘッダは malformed）
    let framing = |r: &HttpResponse, what: &str| {
        let what = format!("{proto:?} {what}: {:?}\n{}", r.headers, veil.log());
        assert_eq!((r.status, &r.body[..]), (200, &b"abc"[..]), "{what}");
        let len = values(r, "content-length");
        assert!(len.len() <= 1 && len.iter().all(|v| *v == "3"), "{what}");
        for n in [
            "transfer-encoding",
            "keep-alive",
            "proxy-connection",
            "upgrade",
            "te",
            "trailer",
        ] {
            assert!(values(r, n).is_empty(), "{n}: {what}");
        }
        assert_eq!(values(r, "x-ok"), ["1"], "{what}");
    };
    if proto == Proto::H1 {
        // `connection` に `close` を求めた応答は `Connection: close` を 1 つ書き、veil が閉じる（クライアントは閉じない）
        let (rs, closed) = h1_keepalive(ports.clear, &["/a/lf"]);
        framing(&rs[0], "close");
        assert_eq!(values(&rs[0], "connection"), ["close"], "{}", veil.log());
        assert!(
            closed,
            "veil keeps the connection after a close request\n{}",
            veil.log()
        );
        // ほかの token だけ（`keep-alive, x-foo`）なら `connection` を書かずに保つ（続く要求にも答える）
        let (rs, _) = h1_keepalive(ports.clear, &["/a/lk", "/a/lk"]);
        for r in &rs {
            framing(r, "keep");
            assert!(values(r, "connection").is_empty(), "{:?}", r.headers);
        }
    } else {
        for path in ["/a/lf", "/a/lk"] {
            let r = fetch(proto, ports, "GET", path, &[], b"");
            framing(&r, path);
            assert!(
                values(&r, "connection").is_empty(),
                "{proto:?}: {:?}",
                r.headers
            );
        }
    }

    // B-745: 値の前後の SP・HTAB は除き（中の HTAB は残す）、HTAB 以外の制御文字のある組は捨てる
    let r = fetch(proto, ports, "GET", "/a/lv", &[], b"");
    let what = format!("{proto:?}: {:?}\n{}", r.headers, veil.log());
    assert_eq!((r.status, &r.body[..]), (200, &b"abc"[..]), "{what}");
    assert_eq!(values(&r, "x-pad"), ["v"], "{what}");
    assert_eq!(values(&r, "x-in"), ["a\tb"], "{what}");
    assert!(
        values(&r, "x-ctl").is_empty() && values(&r, "x-del").is_empty(),
        "{what}"
    );
    assert_eq!(values(&r, "x-ok"), ["1"], "{what}");
    if proto == Proto::H1 {
        // 読み手（`parse_http1_response`）は値の前後の空白を除くので、書いたバイト列で見る
        let mut c = std::net::TcpStream::connect(("127.0.0.1", ports.clear)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        c.write_all(b"GET /a/lv HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut raw = Vec::new();
        let _ = c.read_to_end(&mut raw);
        let raw = String::from_utf8_lossy(&raw);
        assert!(
            raw.contains("\r\nx-pad: v\r\n") && raw.contains("\r\nx-in: a\tb\r\n"),
            "{raw:?}"
        );
    }

    // B-737: 本文を付けた 204・304 のローカル応答・`Respond` の固定応答も本文と `content-length` を送らない
    for (path, status) in [
        ("/a/n4", 204),
        ("/a/n3", 304),
        ("/a/r4", 204),
        ("/a/r3", 304),
    ] {
        let r = fetch(proto, ports, "GET", path, &[], b"");
        let what = format!("{proto:?} {path}: {:?}\n{}", r.headers, veil.log());
        assert_eq!(r.status, status, "{what}");
        assert!(r.body.is_empty(), "{what}");
        assert!(values(&r, "content-length").is_empty(), "{what}");
    }
    if proto == Proto::H1 {
        // キープアライブの接続で続く応答がずれない（以前の `Respond` の 204・304 は `Content-Length: 3` と本文を書き、
        // クライアントは本文を次の応答の先頭として読んだ）
        let (rs, _) = h1_keepalive(ports.clear, &["/a/r4", "/a/r3", "/a/n4", "/a/lk"]);
        let got: Vec<u16> = rs.iter().map(|r| r.status).collect();
        assert_eq!(got, [204, 304, 204, 200], "{}", veil.log());
        assert_eq!(rs[3].body, b"abc");
    }
}

/// 応答ヘッダの名前 `name`（大文字小文字を区別しない）の値を全部
fn values<'a>(r: &'a HttpResponse, name: &str) -> Vec<&'a str> {
    r.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// HTTP/1.1 の接続を 1 本張って `paths` へ GET を順に送り（`Connection` を付けない。キープアライブ）、応答を 1 つずつ読む
/// （本文は `content-length` の分。204・304 は無し）。最後の応答の後に veil が接続を閉じたか（10 秒以内に閉じれば真）も返す
fn h1_keepalive(port: u16, paths: &[&str]) -> (Vec<HttpResponse>, bool) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    fn more(s: &mut std::net::TcpStream, buf: &mut Vec<u8>) {
        let mut b = [0u8; 4096];
        let n = s.read(&mut b).unwrap_or(0);
        assert!(
            n > 0,
            "closed before a response: {:?}",
            String::from_utf8_lossy(buf)
        );
        buf.extend_from_slice(&b[..n]);
    }
    let mut buf = Vec::new();
    let mut out = Vec::new();
    for p in paths {
        s.write_all(format!("GET {p} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            more(&mut s, &mut buf);
        };
        let mut r = parse_http1_response(&buf[..end]).unwrap();
        let len = if matches!(r.status, 204 | 304) {
            0
        } else {
            values(&r, "content-length")[0].parse().unwrap()
        };
        while buf.len() < end + len {
            more(&mut s, &mut buf);
        }
        r.body = buf[end..end + len].to_vec();
        buf.drain(..end + len);
        out.push(r);
    }
    let closed = buf.is_empty()
        && match s.read(&mut [0u8; 1]) {
            Ok(0) => true,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            Ok(_) => false,
        };
    (out, closed)
}

#[test]
fn b724_b725_plugin_reply_fields_and_status_on_http1() {
    run_local_reply_fields(Proto::H1);
}

#[test]
fn b724_b725_plugin_reply_fields_and_status_on_h2c() {
    run_local_reply_fields(Proto::H2c);
}

#[test]
fn b724_b725_plugin_reply_fields_and_status_on_http2() {
    run_local_reply_fields(Proto::H2Tls);
}

#[cfg(feature = "http3")]
#[test]
fn b724_b725_plugin_reply_fields_and_status_on_http3() {
    run_local_reply_fields(Proto::H3);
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

#[cfg(feature = "grpc")]
#[test]
fn b564_wasm_trailer_phases_read_the_request_values_on_h2c() {
    run_trailers(Proto::H2c);
}

#[cfg(all(feature = "grpc", feature = "http3"))]
#[test]
fn b564_wasm_trailer_phases_read_the_request_values_on_http3() {
    run_trailers(Proto::H3);
}

#[test]
fn b562_wasm_attributes_follow_each_route_on_one_http1_connection() {
    run_keepalive(Proto::H1);
}

#[test]
fn b562_wasm_attributes_follow_each_route_on_one_h2c_connection() {
    run_keepalive(Proto::H2c);
}

#[test]
fn b563_b564_wasm_values_are_per_request_on_one_http1_connection() {
    run_keepalive_values(Proto::H1);
}

#[test]
fn b563_b564_wasm_values_are_per_request_on_one_h2c_connection() {
    run_keepalive_values(Proto::H2c);
}

#[cfg(feature = "http3")]
#[test]
fn b563_b564_wasm_values_are_per_request_on_one_http3_connection() {
    run_keepalive_values(Proto::H3);
}

#[test]
fn b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_http1() {
    run_any(Proto::H1);
}

#[test]
fn b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_h2c() {
    run_any(Proto::H2c);
}

#[cfg(feature = "http3")]
#[test]
fn b562_wasm_ipv4_clients_on_a_dual_stack_listener_on_http3() {
    run_any(Proto::H3);
}

#[cfg(feature = "l4-proxy")]
#[test]
fn b562_wasm_l4_network_filters_read_the_connection_ends() {
    run_l4();
}
