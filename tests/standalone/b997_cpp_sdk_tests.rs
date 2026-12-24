//! B-997: 公式の C++ SDK（proxy-wasm-cpp-sdk。Emscripten）で組んだフィルタを、全部の OS で動かす。以前は、Emscripten の
//! 組み立てが import する `env` の関数が veil に無く、読み込めなかった（veil が起動しない）。
//!
//! モジュールは `tests/fixtures/wasm/cpp_sdk_filter.wasm`（試験は組み直さない）。ソースと組み方は
//! `tests/fixtures/b997-cpp-sdk-filter`。

use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;

const WASM: &str = "tests/fixtures/wasm/cpp_sdk_filter.wasm";

/// 読み込めて、設定の段（`proxy_get_buffer_status`）と要求の段（メモリの伸長・`proxy_get_header_map_size`・
/// `proxy_get_log_level`・`pthread_equal`）・応答の段が動く（全プロトコル。インスタンスの使い回しの有無の両方）
#[test]
fn b997_a_cpp_sdk_filter_runs() {
    let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    // 設定のログのレベル（`listeners_toml` の既定は warn）の、Proxy-Wasm の番号
    let log_level = match std::env::var("PARITY_LOG").as_deref() {
        Ok("trace") => 0,
        Ok("debug") => 1,
        Ok("info") => 2,
        Ok("error") => 4,
        _ => 3,
    };
    for reuse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let (cert, key) = write_self_signed(dir.path());
        let config = format!(
            r#"{listeners}
[wasm]
enabled = true

[[wasm.modules]]
name = "m"
path = "{wasm}"
instance_reuse = {reuse}
configuration = "the config"

[wasm.modules.capabilities]
allow_logging = true
allow_request_headers_read = true
allow_request_headers_write = true
allow_response_headers_write = true
# C++ SDK は root の context を作る時に必ず読み、読めないと abort する（起動しない）
allowed_properties = ["plugin_root_id"]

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
            wasm = tp(&Path::new(env!("CARGO_MANIFEST_DIR")).join(WASM)),
        );
        let veil = spawn_config(dir.path(), ports, &config);
        // 2 巡目は、使い回すモジュールでは同じインスタンスの 2 つ目からの要求
        for proto in all_protos().into_iter().chain(all_protos()) {
            let r = fetch(proto, ports, "GET", "/p", &[("x-pad", "0123456789")], b"");
            // 上流が受けた最後の要求の `x-cpp-report`
            let report = seen
                .lock()
                .unwrap()
                .last()
                .and_then(|s| {
                    s.head.lines().find_map(|l| {
                        let (name, value) = l.split_once(':')?;
                        name.eq_ignore_ascii_case("x-cpp-report")
                            .then(|| value.trim().to_string())
                    })
                })
                .unwrap_or_default();
            let header_bytes: usize = report
                .split_once(" header-bytes=")
                .and_then(|(_, rest)| rest.split(' ').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            assert!(
                r.status == 200
                    && r.text() == "ok"
                    && r.header("x-cpp-config") == Some("the config")
                    && report.starts_with("config=the config big=2097152 last=a ")
                    && report.ends_with(&format!(" log-level={log_level} same-thread=1"))
                    // 送ったヘッダの名前と値より大きい（組の数ではなくバイト数）
                    && header_bytes > "x-pad".len() + "0123456789".len(),
                "{proto:?} reuse={reuse}: {} {report:?}\nresponse headers: {:?}\nupstream saw:\n{}\n{}",
                r.status,
                r.headers,
                seen.lock().unwrap().last().map_or("", |s| s.head.as_str()),
                veil.log()
            );
        }
    }
}
