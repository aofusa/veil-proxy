//! B-1014: 空の値をゲストへ渡すとき、veil は確保関数を呼ばずに番地 0・長さ 0 を書く（Envoy と同じ）。大きさ 0 の確保で
//! 失敗するゲスト（Go の SDK の確保関数は panic する）は、クライアントが空の値のヘッダを送るだけで失敗していた。
//!
//! モジュールの確保関数は大きさ 0 で `unreachable` する。値が空でない・番地や長さが違えば、要求の段で `unreachable` する
//! （要求は 503 になる）。

use super::standalone::parity::*;
use super::standalone::*;

/// 要求の段で、空の値のヘッダ `x-empty`・`plugin_root_id`・クエリの無い要求の `request.query`・空の shared data を読む。
/// 空でないヘッダ `x-full` は確保した番地で読める。通った印を、上流への要求と応答のヘッダに `x-b1014: ok` として足す
const MODULE: &str = r#"(module
  (import "env" "proxy_get_header_map_value" (func $header (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value" (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_property" (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_shared_data" (func $sget (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_shared_data" (func $sset (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "x-empty")
  (data (i32.const 16) "x-full")
  (data (i32.const 32) "plugin_root_id")
  (data (i32.const 48) "request\00query")
  (data (i32.const 64) "k")
  (data (i32.const 68) "x-b1014")
  (data (i32.const 76) "ok")
  (global $next (mut i32) (i32.const 4096))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.eqz (local.get $n)) (then unreachable))
    (if (i32.gt_u (i32.add (global.get $next) (local.get $n)) (i32.const 65536))
      (then (global.set $next (i32.const 4096))))
    (local.set $p (global.get $next))
    (global.set $next (i32.add (global.get $next) (local.get $n)))
    (local.get $p))
  ;; 返り値の番地（128）・長さ（132）を、ホストが書いたと分かる値で埋める
  (func $reset
    (i32.store (i32.const 128) (i32.const -1))
    (i32.store (i32.const 132) (i32.const -1)))
  ;; 状態が OK で、番地 0・長さ 0 でなければトラップ
  (func $empty (param $status i32)
    (if (local.get $status) (then unreachable))
    (if (i32.load (i32.const 128)) (then unreachable))
    (if (i32.load (i32.const 132)) (then unreachable)))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (call $reset)
    (call $empty (call $header (i32.const 0) (i32.const 0) (i32.const 7) (i32.const 128) (i32.const 132)))
    (call $reset)
    (if (call $header (i32.const 0) (i32.const 16) (i32.const 6) (i32.const 128) (i32.const 132)) (then unreachable))
    (if (i32.eqz (i32.load (i32.const 128))) (then unreachable))
    (if (i32.ne (i32.load (i32.const 132)) (i32.const 1)) (then unreachable))
    (call $reset)
    (call $empty (call $prop (i32.const 32) (i32.const 14) (i32.const 128) (i32.const 132)))
    (call $reset)
    (call $empty (call $prop (i32.const 48) (i32.const 13) (i32.const 128) (i32.const 132)))
    (if (call $sset (i32.const 64) (i32.const 1) (i32.const 0) (i32.const 0) (i32.const 0)) (then unreachable))
    (call $reset)
    (call $empty (call $sget (i32.const 64) (i32.const 1) (i32.const 128) (i32.const 132) (i32.const 136)))
    (drop (call $add (i32.const 0) (i32.const 68) (i32.const 7) (i32.const 76) (i32.const 2)))
    (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (drop (call $add (i32.const 2) (i32.const 68) (i32.const 7) (i32.const 76) (i32.const 2)))
    (i32.const 0))
)"#;

/// `root_id` を書かない設定で、空の値を読むフィルタが全プロトコルで動く（インスタンスの使い回しの有無の両方）
#[test]
fn b1014_empty_values_reach_a_filter_without_calling_its_allocator() {
    let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    for reuse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let (cert, key) = write_self_signed(dir.path());
        let module = dir.path().join("m.wat");
        std::fs::write(&module, MODULE).unwrap();
        let config = format!(
            r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "m"
path = "{wasm}"
instance_reuse = {reuse}

[wasm.modules.capabilities]
allow_request_headers_read = true
allow_request_headers_write = true
allow_response_headers_write = true
allow_shared_data = true
allowed_properties = ["request.query"]

[upstreams."u"]
servers = ["http://127.0.0.1:{up}"]

[[route]]
modules = ["m"]
[route.conditions]
path = "/p"
[route.action]
type = "Proxy"
upstream = "u"
"#,
            listeners = listeners_toml(ports, &cert, &key),
            wasm = tp(&module),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        for proto in all_protos().into_iter().chain(all_protos()) {
            seen.lock().unwrap().clear();
            let r = fetch(
                proto,
                ports,
                "GET",
                "/p",
                &[("x-empty", ""), ("x-full", "v")],
                b"",
            );
            let upstream_head = seen
                .lock()
                .unwrap()
                .last()
                .map_or_else(String::new, |s| s.head.to_ascii_lowercase());
            assert!(
                r.status == 200
                    && r.text() == "ok"
                    && r.header("x-b1014") == Some("ok")
                    && upstream_head.contains("x-b1014: ok"),
                "{proto:?} reuse={reuse}: {} {:?}\nupstream saw:\n{upstream_head}\n{}",
                r.status,
                r.headers,
                veil.log()
            );
        }
    }
}
