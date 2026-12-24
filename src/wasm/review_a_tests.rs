//! probe（見直し A）: 同じ `configuration` を使うルートごとにインスタンスが常駐し、枠を使い切るか

use std::sync::Arc;

use super::{
    FailurePolicy, FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig, RequestSessions,
    WasmConfig, WasmDefaults,
};
use crate::wasm_plugin_config::{ModuleRef, PluginConfiguration};

/// 全部の要求を 403 で断る
const DENY: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)))"#;

#[test]
fn review_a_routes_sharing_a_configuration_do_not_exhaust_the_slots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deny.wat");
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    std::fs::write(&path, DENY).unwrap();
    let conf = PluginConfiguration::Raw("same".to_string());
    let module = |name: &str, reuse, policy| ModuleConfig {
        name: name.to_string(),
        path: path.to_str().unwrap().to_string(),
        configuration: conf.clone(),
        capabilities: ModuleCapabilities {
            allow_send_local_response: true,
            ..Default::default()
        },
        instance_reuse: reuse,
        failure_policy: Some(policy),
        ..Default::default()
    };
    let mut defaults = WasmDefaults::default();
    defaults.pooling.total_memories = 8;
    let config = WasmConfig {
        enabled: true,
        defaults,
        modules: vec![
            module("deny", true, FailurePolicy::FailOpen),
            module("other", false, FailurePolicy::FailClosed),
        ],
        interpreter: false,
        grpc_connect_timeout_ms: super::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
        http_call_max_timeout_ms: super::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
        http_call_max_response_bytes: super::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
        shared_data_max_keys: super::DEFAULT_SHARED_DATA_MAX_KEYS,
        metering: None,
    };
    let engine = Arc::new(FilterEngine::new(&config).expect("engine"));
    // `config::validate::resolve_route_modules` と同じ: ルートに上書きが無くても、ルートごとに別の `Arc`
    let route = move |name: &str| {
        let c = PluginConfiguration::merge_over(Some(&conf), None).unwrap();
        [ModuleRef::new(name.to_string(), Some(c.to_bytes()))]
    };
    let routes: Vec<_> = (0..12).map(|_| route("deny")).collect();
    let request = move |modules: &[ModuleRef]| {
        let modules = modules.to_vec();
        let engine = Arc::clone(&engine);
        async move {
            let s = RequestSessions::default();
            let r = engine
                .on_request_headers_with_modules(
                    &modules,
                    &Arc::from("/"),
                    &Arc::from("GET"),
                    Vec::new(),
                    &Arc::from("127.0.0.1"),
                    true,
                    Some(&s),
                )
                .await;
            match r {
                FilterResult::Continue { .. } => 0,
                FilterResult::LocalResponse(r) => r.status_code,
            }
        }
    };
    let (seen, other) = crate::runtime::block_on(async move {
        let mut seen = Vec::new();
        for _ in 0..2 {
            for r in &routes {
                seen.push(request(r).await);
            }
        }
        (seen, request(&route("other")).await)
    });
    eprintln!("REVIEW_A deny={seen:?} other={other}");
    assert!(
        seen.iter().all(|&s| s == 403) && other == 403,
        "0 = the deny filter was skipped: deny={seen:?} other={other}"
    );
}
