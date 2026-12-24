//! probe（F-425 r2）: 段の入口の箱に入るフューチャの大きさと、要求あたりの確保の回数（わざと落として表を出す）

use std::sync::Arc;

use super::{
    FailurePolicy, FilterEngine, Metering, ModuleCapabilities, ModuleConfig, RequestSessions,
    WasmConfig, WasmDefaults,
};
use crate::wasm_plugin_config::ModuleRef;

const MODULE: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_request_body") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_response_body") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_log") (param i32))
  (func (export "proxy_on_delete") (param i32)))"#;

fn size<F: std::future::Future>(f: F) -> usize {
    std::mem::size_of_val(&f)
}

fn engine(reuse: bool) -> FilterEngine {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.wat");
    #[allow(clippy::disallowed_methods)]
    std::fs::write(&path, MODULE).unwrap();
    let config = WasmConfig {
        enabled: true,
        defaults: WasmDefaults::default(),
        modules: vec![ModuleConfig {
            name: "m".to_string(),
            path: path.to_str().unwrap().to_string(),
            capabilities: ModuleCapabilities {
                allow_request_body_read: true,
                allow_response_body_read: true,
                ..Default::default()
            },
            instance_reuse: reuse,
            failure_policy: Some(FailurePolicy::FailClosed),
            ..Default::default()
        }],
        interpreter: false,
        grpc_connect_timeout_ms: super::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
        http_call_max_timeout_ms: super::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
        http_call_max_response_bytes: super::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
        shared_data_max_keys: super::DEFAULT_SHARED_DATA_MAX_KEYS,
        metering: Some(Metering::Fuel),
    };
    FilterEngine::new(&config).expect("engine")
}

#[test]
fn probe_f425_r2_sizes_and_allocs() {
    let mut out = String::new();
    let (path, method, ip): (Arc<str>, Arc<str>, Arc<str>) =
        (Arc::from("/"), Arc::from("GET"), Arc::from("127.0.0.1"));
    let body = || bytes::Bytes::from_static(b"x");
    {
        let e = engine(false);
        let m = [ModuleRef::from_name("m")];
        let s = RequestSessions::default();
        let s = Some(&s);
        out += &format!(
            "PROBE size request_headers={} request_with_body={} request_body={} response_headers={} response_body={} log={}\n",
            size(e.on_request_headers_with_modules(&m, &path, &method, Vec::new(), &ip, true, s)),
            size(e.on_request_with_body(&m, &path, &method, Vec::new(), &ip, body(), s)),
            size(e.on_request_body_with_modules(&m, body(), true, None, s)),
            size(e.on_response_headers_with_modules(&m, 200, Vec::new(), true, s)),
            size(e.on_response_body_with_modules(&m, body(), true, s)),
            size(e.on_log_with_modules(&m, s)),
        );
    }
    for reuse in [false, true] {
        let (path, method, ip) = (path.clone(), method.clone(), ip.clone());
        out += &crate::runtime::block_on(async move {
            let e = engine(reuse);
            let m = [ModuleRef::from_name("m")];
            const N: u64 = 200;
            let mut last = String::new();
            for round in 0..3 {
                let mut per = [0u64; 5];
                for _ in 0..N {
                    let s = RequestSessions::default();
                    let s = Some(&s);
                    let at = || crate::alloc_stats::snapshot().allocs;
                    let mut t = at();
                    let mut lap = |i: usize| {
                        let now = at();
                        per[i] += now - t;
                        t = now;
                    };
                    e.on_request_headers_with_modules(
                        &m,
                        &path,
                        &method,
                        Vec::new(),
                        &ip,
                        false,
                        s,
                    )
                    .await;
                    lap(0);
                    e.on_request_body_with_modules(&m, body(), true, None, s)
                        .await;
                    lap(1);
                    e.on_response_headers_with_modules(&m, 200, Vec::new(), false, s)
                        .await;
                    lap(2);
                    e.on_response_body_with_modules(&m, body(), true, s).await;
                    lap(3);
                    e.on_log_with_modules(&m, s).await;
                    lap(4);
                }
                last = format!(
                    "PROBE allocs reuse={reuse} round={round} total/200 request_headers={} request_body={} response_headers={} response_body={} log={}\n",
                    per[0], per[1], per[2], per[3], per[4]
                );
            }
            last
        });
    }
    panic!("{out}");
}
