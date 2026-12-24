//! B-997: 公式の C++ SDK（proxy-wasm-cpp-sdk。Emscripten）で組んだフィルタを、全部の OS で動かす。以前は、Emscripten の
//! 組み立てが import する `env` の関数が veil に無く、読み込めなかった（veil が起動しない）。
//!
//! モジュールは `tests/fixtures/wasm/cpp_sdk_filter.wasm`（試験は組み直さない）。ソースと組み方は
//! `tests/fixtures/b997-cpp-sdk-filter`。

use super::standalone::parity::*;
use super::standalone::*;
use std::path::Path;

const WASM: &str = "tests/fixtures/wasm/cpp_sdk_filter.wasm";

/// `root_id` の行（`None` なら書かない）でフィルタを 1 つ持つ veil を、全プロトコルで叩く。`factory` が `Some` なら、その登録の
/// フィルタが走り（`Some(印)`）、`None` ならどのコールバックも何もしない。`allowed_properties` は書かない（既定。B-1009）
fn run(root_id: Option<&str>, factory: Option<&str>) {
    let (up, seen) = spawn_recording_upstream(|_| (200, String::new(), b"ok".to_vec()));
    // 設定のログのレベル（`listeners_toml` の既定は warn）の、Proxy-Wasm の番号
    let log_level = match std::env::var("PARITY_LOG").as_deref() {
        Ok("trace") => 0,
        Ok("debug") => 1,
        Ok("info") => 2,
        Ok("error") => 4,
        _ => 3,
    };
    let root_id_line = root_id.map_or_else(String::new, |r| format!("root_id = \"{r}\""));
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
{root_id_line}

[wasm.modules.capabilities]
allow_logging = true
allow_request_headers_read = true
allow_request_headers_write = true
allow_response_headers_write = true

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
            let ran = match factory {
                Some(factory) => {
                    r.header("x-cpp-config") == Some("the config")
                        && report.starts_with("config=the config big=2097152 last=a ")
                        && report.ends_with(&format!(
                            " log-level={log_level} same-thread=1 factory={factory} root-id=[{}]",
                            root_id.unwrap_or("")
                        ))
                        // 送ったヘッダの名前と値より大きい（組の数ではなくバイト数）
                        && header_bytes > "x-pad".len() + "0123456789".len()
                }
                None => r.header("x-cpp-config").is_none() && report.is_empty(),
            };
            assert!(
                r.status == 200 && r.text() == "ok" && ran,
                "{proto:?} root_id={root_id:?} reuse={reuse}: {} {report:?}\nresponse headers: {:?}\nupstream saw:\n{}\n{}",
                r.status,
                r.headers,
                seen.lock().unwrap().last().map_or("", |s| s.head.as_str()),
                veil.log()
            );
        }
    }
}

/// `root_id` も `allowed_properties` も書かない設定で、名前を付けずに登録したフィルタが動く（B-1008・B-1009）。読み込めて、
/// 設定の段（`proxy_get_buffer_status`）と要求の段（メモリの伸長・`proxy_get_header_map_size`・`proxy_get_log_level`）・
/// 応答の段が動く（全プロトコル。インスタンスの使い回しの有無の両方）。`std::this_thread::get_id` の比べも書いてあるが、
/// このモジュールは `pthread_equal` を import しない（`pthread_equal` を通すのは `src/wasm/host/emscripten.rs` の単体だけ）
#[test]
fn b997_a_cpp_sdk_filter_runs() {
    run(None, Some("default"));
}

/// `root_id` を書くと、その名前で登録したフィルタが動く（B-1008）
#[test]
fn b997_a_root_id_picks_the_filter_registered_under_it() {
    run(Some("named"), Some("named"));
}

/// 登録の無い `root_id` では、SDK が何もしない context を作り、要求はそのまま通る（Envoy で同じモジュールを使うときと
/// 同じ。名前の一致は SDK の中で決まり、ホストは確かめない）
#[test]
fn b997_an_unregistered_root_id_runs_nothing() {
    run(Some("missing"), None);
}
