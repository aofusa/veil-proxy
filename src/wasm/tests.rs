//! Unit tests for WASM Extension System
//!
//! This module tests the Proxy-Wasm implementation.

// Test constants module
mod constants_tests {
    use crate::wasm::constants::*;

    #[test]
    fn test_proxy_result_constants() {
        assert_eq!(PROXY_RESULT_OK, 0);
        assert_eq!(PROXY_RESULT_NOT_FOUND, 1);
        assert_eq!(PROXY_RESULT_BAD_ARGUMENT, 2);
        assert_eq!(PROXY_RESULT_NOT_ALLOWED, 13);
    }

    #[test]
    fn test_action_constants() {
        assert_eq!(ACTION_CONTINUE, 0);
        assert_eq!(ACTION_PAUSE, 1);
    }

    #[test]
    fn test_map_type_constants() {
        assert_eq!(HTTP_REQUEST_HEADERS, 0);
        assert_eq!(HTTP_RESPONSE_HEADERS, 2);
        assert_eq!(HTTP_CALL_RESPONSE_HEADERS, 6);
    }

    #[test]
    fn test_buffer_type_constants() {
        // B-19: 値は proxy-wasm Rust SDK の `types::BufferType` と一致していること
        // （旧実装の独自番号は SDK の get_plugin_configuration 等を panic させた）
        assert_eq!(HTTP_REQUEST_BODY, 0);
        assert_eq!(HTTP_RESPONSE_BODY, 1);
        assert_eq!(DOWNSTREAM_DATA, 2);
        assert_eq!(UPSTREAM_DATA, 3);
        assert_eq!(HTTP_CALL_RESPONSE_BODY, 4);
        assert_eq!(GRPC_RECEIVE_BUFFER, 5);
        assert_eq!(VM_CONFIGURATION, 6);
        assert_eq!(PLUGIN_CONFIGURATION, 7);
    }

    #[test]
    fn test_log_level_constants() {
        assert_eq!(LOG_TRACE, 0);
        assert_eq!(LOG_DEBUG, 1);
        assert_eq!(LOG_INFO, 2);
        assert_eq!(LOG_WARN, 3);
        assert_eq!(LOG_ERROR, 4);
        assert_eq!(LOG_CRITICAL, 5);
    }

    #[test]
    fn test_metric_type_constants() {
        assert_eq!(METRIC_TYPE_COUNTER, 0);
        assert_eq!(METRIC_TYPE_GAUGE, 1);
        assert_eq!(METRIC_TYPE_HISTOGRAM, 2);
    }
}

// Test capabilities module
mod capabilities_tests {
    use crate::wasm::capabilities::{CapabilityPreset, ModuleCapabilities};

    #[test]
    fn test_default_capabilities_all_false() {
        let caps = ModuleCapabilities::default();

        // All should be false by default
        assert!(!caps.allow_logging);
        assert!(!caps.allow_metrics);
        assert!(!caps.allow_shared_data);
        assert!(!caps.allow_request_headers_read);
        assert!(!caps.allow_request_headers_write);
        assert!(!caps.allow_request_body_read);
        assert!(!caps.allow_request_body_write);
        assert!(!caps.allow_response_headers_read);
        assert!(!caps.allow_response_headers_write);
        assert!(!caps.allow_response_body_read);
        assert!(!caps.allow_response_body_write);
        assert!(!caps.allow_send_local_response);
        assert!(!caps.allow_http_calls);
        assert!(caps.allowed_upstreams.is_empty());
    }

    #[test]
    fn test_property_allowed_empty() {
        let caps = ModuleCapabilities::default();
        assert!(!caps.is_property_allowed("request.path"));
        assert!(!caps.is_property_allowed("anything"));
    }

    #[test]
    fn test_property_allowed_wildcard() {
        let caps = ModuleCapabilities {
            allowed_properties: vec!["*".to_string()],
            ..Default::default()
        };
        assert!(caps.is_property_allowed("request.path"));
        assert!(caps.is_property_allowed("anything.else"));
    }

    #[test]
    fn test_property_allowed_prefix() {
        let caps = ModuleCapabilities {
            allowed_properties: vec!["request.*".to_string(), "source.address".to_string()],
            ..Default::default()
        };
        assert!(caps.is_property_allowed("request.path"));
        assert!(caps.is_property_allowed("request.method"));
        assert!(caps.is_property_allowed("source.address"));
        assert!(!caps.is_property_allowed("response.code"));
        assert!(!caps.is_property_allowed("source.port"));
    }

    #[test]
    fn test_upstream_allowed() {
        let caps = ModuleCapabilities {
            allow_http_calls: true,
            allowed_upstreams: vec!["webdis".to_string(), "auth".to_string()],
            ..Default::default()
        };
        assert!(caps.is_upstream_allowed("webdis"));
        assert!(caps.is_upstream_allowed("auth"));
        assert!(!caps.is_upstream_allowed("other"));
    }

    #[test]
    fn test_upstream_not_allowed_if_http_calls_disabled() {
        let caps = ModuleCapabilities {
            allow_http_calls: false,
            allowed_upstreams: vec!["webdis".to_string()],
            ..Default::default()
        };
        assert!(!caps.is_upstream_allowed("webdis"));
    }

    #[test]
    fn test_upstream_all_allowed_if_empty_list() {
        let caps = ModuleCapabilities {
            allow_http_calls: true,
            allowed_upstreams: vec![], // Empty = all allowed
            ..Default::default()
        };
        assert!(caps.is_upstream_allowed("any_upstream"));
    }

    #[test]
    fn test_preset_minimal() {
        let caps = CapabilityPreset::Minimal.to_capabilities();
        assert!(caps.allow_logging);
        assert!(caps.allow_request_headers_read);
        assert!(!caps.allow_request_headers_write);
        assert!(!caps.allow_http_calls);
    }

    #[test]
    fn test_preset_standard() {
        let caps = CapabilityPreset::Standard.to_capabilities();
        assert!(caps.allow_logging);
        assert!(caps.allow_metrics);
        assert!(caps.allow_request_headers_read);
        assert!(caps.allow_request_headers_write);
        assert!(caps.allow_send_local_response);
        assert!(!caps.allow_request_body_write);
    }

    #[test]
    fn test_preset_extended() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        assert!(caps.allow_logging);
        assert!(caps.allow_metrics);
        assert!(caps.allow_shared_data);
        assert!(caps.allow_request_body_write);
        assert!(caps.allow_response_body_write);
        assert!(caps.allow_http_calls);
    }
}

// Test context module
mod context_tests {
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::HttpContext;
    use crate::wasm::types::LocalResponse;

    #[test]
    fn test_context_new() {
        let caps = ModuleCapabilities::default();
        let ctx = HttpContext::new(42, caps);

        assert_eq!(ctx.context_id, 42);
        assert_eq!(ctx.root_context_id, 0);
        assert!(ctx.request_headers.is_empty());
        assert!(ctx.request_body.is_empty());
        assert!(ctx.response_headers.is_empty());
        assert!(ctx.local_response.is_none());
    }

    #[test]
    fn test_set_request() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        let headers = vec![
            (b"Host".to_vec(), b"example.com".to_vec()),
            (b"Content-Type".to_vec(), b"application/json".to_vec()),
        ];

        ctx.set_request(
            "GET".into(),
            "/api/users?page=1".into(),
            headers,
            "192.168.1.1".into(),
        );

        assert_eq!(&*ctx.request_method, "GET");
        assert_eq!(&*ctx.request_path, "/api/users?page=1");
        assert_eq!(ctx.request_query, "page=1");
        assert_eq!(&*ctx.client_ip, "192.168.1.1");
        assert_eq!(ctx.request_headers.len(), 2);
    }

    #[test]
    fn test_set_request_no_query() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        ctx.set_request(
            "POST".into(),
            "/api/users".into(),
            vec![],
            "10.0.0.1".into(),
        );

        assert_eq!(&*ctx.request_path, "/api/users");
        assert_eq!(ctx.request_query, "");
    }

    #[test]
    fn test_set_response() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        let headers = vec![(b"Content-Type".to_vec(), b"text/html".to_vec())];

        ctx.set_response(200, headers);

        assert_eq!(ctx.response_status, 200);
        assert_eq!(ctx.response_headers.len(), 1);
    }

    #[test]
    fn test_allocate_http_call_token() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        let token1 = ctx.allocate_http_call_token();
        let token2 = ctx.allocate_http_call_token();
        let token3 = ctx.allocate_http_call_token();

        // B-320: トークンはプロセスで一意（並行する試験とも重ならない）
        assert!(token1 > 0 && token2 > 0 && token3 > 0);
        assert!(token1 != token2 && token2 != token3 && token1 != token3);
    }

    #[test]
    fn test_allocate_metric_id() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        let id1 = ctx.allocate_metric_id();
        let id2 = ctx.allocate_metric_id();

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
    }

    #[test]
    fn test_modification_flags() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        assert!(!ctx.has_request_modifications());
        assert!(!ctx.has_response_modifications());

        ctx.request_headers_modified = true;
        assert!(ctx.has_request_modifications());

        ctx.response_body_modified = true;
        assert!(ctx.has_response_modifications());
    }

    #[test]
    fn test_local_response_flag() {
        let caps = ModuleCapabilities::default();
        let mut ctx = HttpContext::new(1, caps);

        assert!(!ctx.should_send_local_response());

        ctx.local_response = Some(LocalResponse {
            status_code: 403,
            headers: vec![],
            body: b"Forbidden".to_vec(),
            close: false,
        });

        assert!(ctx.should_send_local_response());
    }
}

// Test types module
mod types_tests {
    use crate::wasm::types::*;

    #[test]
    fn test_filter_action_from_i32() {
        assert_eq!(FilterAction::from(0), FilterAction::Continue);
        assert_eq!(FilterAction::from(1), FilterAction::Pause);
        assert_eq!(FilterAction::from(99), FilterAction::Pause); // Default to Pause
    }

    #[test]
    fn test_wasm_config_default() {
        let config = WasmConfig::default();
        assert!(!config.enabled);
        assert!(config.modules.is_empty());
        // routesフィールドは削除されました（ルートレベルのmodulesフィールドを使用）
    }

    /// B-175: yield の間隔は既定 1,000µs、`[wasm.defaults] yield_interval_us` で変えられる
    #[test]
    fn yield_interval_us_default_and_override() {
        let d: WasmDefaults = toml::from_str("").unwrap();
        assert_eq!(d.yield_interval_us, 1_000);
        assert_eq!(WasmDefaults::default().yield_interval_us, 1_000);
        let d: WasmDefaults = toml::from_str("yield_interval_us = 10").unwrap();
        assert_eq!(d.yield_interval_us, 10);
    }

    #[test]
    fn test_pooling_config_defaults() {
        let config = PoolingConfig::default();
        assert_eq!(config.total_memories, 128);
        assert_eq!(config.total_tables, 128);
        assert_eq!(config.max_memory_size, 10 * 1024 * 1024); // 10MB
    }

    #[test]
    fn test_wasm_defaults() {
        let defaults = WasmDefaults::default();
        assert_eq!(defaults.max_execution_time_ms, 100);
    }
}

// Integration tests
mod integration_tests {
    use std::path::Path;

    #[test]
    fn test_sample_wasm_filter_exists() {
        let wasm_path = "tests/wasm/header_filter.wasm";
        if !Path::new(wasm_path).exists() {
            eprintln!(
                "WARN: Sample WASM filter not found at {}, skipping test",
                wasm_path
            );
            return;
        }

        assert!(
            Path::new(wasm_path).exists(),
            "Sample WASM filter not found at {}",
            wasm_path
        );
    }
}

// F-135: `[wasm] interpreter` (Pulley) オプションのテスト
mod interpreter_tests {
    use crate::wasm::{FilterEngine, FilterResult, ModuleConfig, ModuleRegistry, WasmConfig};
    use std::sync::Arc;

    const FIXTURE: &str = "tests/fixtures/wasm/header_filter.wasm";

    fn config_with_interpreter(interpreter: bool) -> WasmConfig {
        WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: FIXTURE.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: Default::default(),
                ..Default::default()
            }],
            interpreter,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        }
    }

    /// `interpreter = true` でも `ModuleRegistry::new` が成功し、
    /// 実モジュール（header_filter.wasm）をロードできる（F-135）。
    #[test]
    fn interpreter_true_loads_module() {
        if !std::path::Path::new(FIXTURE).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }
        let config = config_with_interpreter(true);
        let registry = ModuleRegistry::new(&config).expect("Pulley engine should build & load");
        assert!(registry.get_module("header_filter").is_some());
    }

    /// `interpreter = true` / `false` で同じモジュールを実行しても、
    /// 同じヘッダ変更結果になる（Pulley とネイティブ JIT の実行結果等価性）。
    #[test]
    fn interpreter_true_and_false_produce_equivalent_results() {
        if !std::path::Path::new(FIXTURE).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }

        let headers = vec![
            (b":path".to_vec(), b"/".to_vec()),
            (b":method".to_vec(), b"GET".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ];

        let run = |interpreter: bool| -> FilterResult {
            let config = config_with_interpreter(interpreter);
            let engine = FilterEngine::new(&config).expect("engine should build");
            futures::executor::block_on(engine.on_request_headers_with_modules(
                &[crate::wasm_plugin_config::ModuleRef::from_name(
                    "header_filter",
                )],
                &Arc::from("/"),
                &Arc::from("GET"),
                headers.clone(),
                &Arc::from("127.0.0.1"),
                true,
                None,
            ))
        };

        let jit_result = run(false);
        let pulley_result = run(true);

        fn variant_tag(r: &FilterResult) -> &'static str {
            match r {
                FilterResult::Continue { .. } => "continue",
                FilterResult::LocalResponse(_) => "local_response",
            }
        }

        assert_eq!(
            variant_tag(&jit_result),
            variant_tag(&pulley_result),
            "Cranelift JIT and Pulley interpreter should produce the same filter action"
        );

        if let (
            FilterResult::Continue {
                headers: jit_headers,
                ..
            },
            FilterResult::Continue {
                headers: pulley_headers,
                ..
            },
        ) = (&jit_result, &pulley_result)
        {
            assert_eq!(
                jit_headers, pulley_headers,
                "Cranelift JIT and Pulley interpreter should produce the same header mutations"
            );
        }
    }
}

// F-132: HTTP/3 経路が使う on_log / ボディフィルタ共有ヘルパのテスト
// （E2E は独立プロセスの実サーバを叩くため、実サーバ内部の
// `persistent_context::CONTEXT_REGISTRY` は同一プロセス内でしか観測できない。
// 設計メモの指示どおり、コンテキスト解放の検証は本ファイル側で行う）。
mod f132_h3_lifecycle_tests {
    use crate::wasm::http_executor::{
        apply_wasm_request_body, apply_wasm_response_body, set_content_length_header,
        WasmBodyOutcome,
    };
    use crate::wasm::{FilterEngine, ModuleConfig, WasmConfig};
    use std::sync::Arc;

    const FIXTURE: &str = "tests/fixtures/wasm/header_filter.wasm";

    fn engine_with_header_filter() -> Option<FilterEngine> {
        if !std::path::Path::new(FIXTURE).exists() {
            return None;
        }
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: FIXTURE.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: Default::default(),
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        Some(FilterEngine::new(&config).expect("engine should build"))
    }

    /// on_log（`on_request_complete_async`）をリクエストヘッダ処理に続けて繰り返し呼んでも
    /// `persistent_context` のコンテキスト数が単調増加しないこと（F-132 のコンテキストリーク
    /// 対策の回帰テスト）。
    #[test]
    fn on_log_after_repeated_requests_does_not_leak_contexts() {
        let Some(engine) = engine_with_header_filter() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let engine = Arc::new(engine);
        let modules = Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
            crate::wasm_plugin_config::ModuleRef::from_name("header_filter"),
        ]));

        let before = crate::wasm::get_context_stats().total_contexts;

        for _ in 0..10 {
            let headers = vec![
                (b":path".to_vec(), b"/wasm/".to_vec()),
                (b":method".to_vec(), b"GET".to_vec()),
            ];
            let _ = futures::executor::block_on(engine.on_request_headers_with_modules(
                &modules,
                &Arc::from("/wasm/"),
                &Arc::from("GET"),
                headers,
                &Arc::from("127.0.0.1"),
                true,
                None,
            ));
            // 要求に紐づかない並び（エンジンを持たない）なので on_log はエンジンから直接呼ぶ
            futures::executor::block_on(engine.on_log_with_modules_async(
                &crate::wasm_plugin_config::WasmModules::shared(modules.clone()),
            ));
        }

        let after = crate::wasm::get_context_stats().total_contexts;
        assert!(
            after <= before,
            "on_log should not leave contexts registered: before={} after={}",
            before,
            after
        );
    }

    /// リクエスト/レスポンスボディフィルタの共有ヘルパ（HTTP/3 経路が使う）が
    /// モジュール未設定時はゼロコピーでそのまま返し、モジュール設定時は
    /// `BodyFilterResult` を正しく変換すること。
    #[test]
    fn body_filter_helpers_passthrough_without_modules() {
        let Some(engine) = engine_with_header_filter() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let body = bytes::Bytes::from_static(b"hello world");

        let req_result = futures::executor::block_on(apply_wasm_request_body(
            &engine,
            &crate::wasm_plugin_config::WasmModules::default(), // モジュール未指定 -> ゼロコピーでそのまま
            body.clone(),
            true,
            None,
        ));
        match req_result {
            WasmBodyOutcome::Continue(b) => assert_eq!(b, body),
            WasmBodyOutcome::LocalResponse(_) => panic!("unexpected LocalResponse"),
        }

        let resp_result = futures::executor::block_on(apply_wasm_response_body(
            &engine,
            &crate::wasm_plugin_config::WasmModules::default(),
            body.clone(),
            true,
        ));
        match resp_result {
            WasmBodyOutcome::Continue(b) => assert_eq!(b, body),
            WasmBodyOutcome::LocalResponse(_) => panic!("unexpected LocalResponse"),
        }
    }

    /// B-46: `set_content_length_header` は既存の content-length（大小文字問わず）を
    /// 除去してから新しい本文長を1つだけ追加する（重複させない）。
    #[test]
    fn set_content_length_header_replaces_existing() {
        let mut headers = vec![
            (b"Content-Length".to_vec(), b"999".to_vec()),
            (b"x-other".to_vec(), b"keep".to_vec()),
        ];
        set_content_length_header(&mut headers, 42);

        let content_length_count = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(b"content-length"))
            .count();
        assert_eq!(content_length_count, 1, "must not duplicate content-length");
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case(b"content-length") && value == b"42"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == b"x-other" && value == b"keep"));
    }
}

// Host function tests - tests the Proxy-Wasm ABI implementation
mod host_function_tests {
    use crate::wasm::capabilities::{CapabilityPreset, ModuleCapabilities};
    use crate::wasm::constants::{METRIC_TYPE_COUNTER, METRIC_TYPE_GAUGE, METRIC_TYPE_HISTOGRAM};
    use crate::wasm::context::{BodyBuffer, HttpContext};
    use crate::wasm::types::{Metric, MetricValue};

    /// Create a test HttpContext with full capabilities
    fn create_test_context() -> HttpContext {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);
        ctx.plugin_name = "test_plugin".into();
        ctx.request_headers = vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":path".to_vec(), b"/api/test".to_vec()),
            (b"host".to_vec(), b"example.com".to_vec()),
            (b"user-agent".to_vec(), b"test-agent/1.0".to_vec()),
        ];
        ctx.response_headers = vec![
            (b":status".to_vec(), b"200".to_vec()),
            (b"content-type".to_vec(), b"application/json".to_vec()),
        ];
        ctx.request_body = BodyBuffer::Shared(bytes::Bytes::from_static(b"request body content"));
        ctx.response_body = BodyBuffer::Shared(bytes::Bytes::from_static(b"response body content"));
        ctx
    }

    /// Create a minimal capability context for testing denied operations
    fn create_minimal_context() -> HttpContext {
        let caps = ModuleCapabilities::default(); // All false
        HttpContext::new(2, caps)
    }

    // === Header Operations Tests ===

    #[test]
    fn test_get_request_header() {
        let ctx = create_test_context();

        // Find :path header
        let header = ctx
            .request_headers
            .iter()
            .find(|(k, _)| k.as_slice() == b":path")
            .and_then(|(_, v)| std::str::from_utf8(v).ok());

        assert_eq!(header, Some("/api/test"));
    }

    #[test]
    fn test_get_response_header() {
        let ctx = create_test_context();

        // Find content-type header
        let header = ctx
            .response_headers
            .iter()
            .find(|(k, _)| k.as_slice() == b"content-type")
            .and_then(|(_, v)| std::str::from_utf8(v).ok());

        assert_eq!(header, Some("application/json"));
    }

    #[test]
    fn test_modify_request_headers() {
        let mut ctx = create_test_context();

        // Add a new header
        ctx.request_headers
            .push((b"x-custom".to_vec(), b"value".to_vec()));
        ctx.request_headers_modified = true;

        assert!(ctx.has_request_modifications());
        assert_eq!(ctx.request_headers.len(), 5);
    }

    #[test]
    fn test_remove_request_header() {
        let mut ctx = create_test_context();
        let original_len = ctx.request_headers.len();

        // Remove user-agent header
        ctx.request_headers
            .retain(|(k, _)| k.as_slice() != b"user-agent");
        ctx.request_headers_modified = true;

        assert!(ctx.has_request_modifications());
        assert_eq!(ctx.request_headers.len(), original_len - 1);
    }

    // === Buffer Operations Tests ===

    #[test]
    fn test_get_request_body_bytes() {
        let ctx = create_test_context();

        // Get first 10 bytes
        let bytes = &ctx.request_body.as_slice()[0..10];
        assert_eq!(bytes, b"request bo");
    }

    #[test]
    fn test_set_request_body() {
        let mut ctx = create_test_context();

        ctx.set_request_body(bytes::Bytes::from_static(b"new body"), true);
        ctx.request_body_modified = true;

        assert!(ctx.has_request_modifications());
        assert_eq!(ctx.request_body.as_slice(), b"new body");
        assert!(ctx.request_body_complete);
    }

    #[test]
    fn test_get_response_body_bytes() {
        let ctx = create_test_context();

        assert_eq!(&ctx.response_body.as_slice()[..8], b"response");
    }

    #[test]
    fn test_set_response_body() {
        let mut ctx = create_test_context();

        ctx.set_response_body(bytes::Bytes::from_static(b"modified response"), true);
        ctx.response_body_modified = true;

        assert!(ctx.has_response_modifications());
        assert_eq!(ctx.response_body.as_slice(), b"modified response");
    }

    // === Shared Data Operations Tests ===

    #[test]
    fn test_shared_data_set_and_get() {
        let ctx = create_test_context();
        assert_eq!(
            ctx.shared_data.set("test_key", b"test_value", 0),
            crate::wasm::shared_data::SetResult::Ok
        );
        let (value, cas) = ctx.shared_data.get("test_key").unwrap();
        assert_eq!(&value[..], b"test_value");
        assert_ne!(cas, 0);
    }

    #[test]
    fn test_shared_data_cas_increment() {
        use crate::wasm::shared_data::SetResult;
        let ctx = create_test_context();
        ctx.shared_data.set("k", b"1", 0);
        let (_, cas1) = ctx.shared_data.get("k").unwrap();
        // 今の CAS なら書け、書いた後は古い CAS では書けない
        assert_eq!(ctx.shared_data.set("k", b"2", cas1), SetResult::Ok);
        let (_, cas2) = ctx.shared_data.get("k").unwrap();
        assert_ne!(cas2, cas1);
        assert_eq!(ctx.shared_data.set("k", b"3", cas1), SetResult::CasMismatch);
        assert_eq!(&ctx.shared_data.get("k").unwrap().0[..], b"2");
    }

    #[test]
    fn test_shared_data_not_found() {
        let ctx = create_test_context();
        assert!(ctx.shared_data.get("nonexistent_key").is_none());
    }

    /// B-179: shared data はモジュール名ごとの表で、要求（context）をまたいで・リロードで作り直しても共有する。
    /// 名前の違うモジュールとは共有しない。
    #[test]
    fn b179_shared_data_is_shared_per_module_name() {
        use crate::wasm::shared_data::for_module;
        let a1 = for_module("b179-module-a");
        let a2 = for_module("b179-module-a");
        let b = for_module("b179-module-b");
        assert!(std::sync::Arc::ptr_eq(&a1, &a2));
        a1.set("counter", b"7", 0);
        assert_eq!(&a2.get("counter").unwrap().0[..], b"7");
        assert!(b.get("counter").is_none());
        // 別スレッド（別のワーカー）から読んでも同じ値
        let a3 = a1.clone();
        let got = std::thread::spawn(move || a3.get("counter").map(|(v, _)| v.to_vec()))
            .join()
            .unwrap();
        assert_eq!(got.as_deref(), Some(&b"7"[..]));
    }

    // === Metrics Operations Tests ===

    #[test]
    fn test_define_counter_metric() {
        let mut ctx = create_test_context();

        let id = ctx.allocate_metric_id();
        ctx.metrics.insert(
            id,
            Metric {
                metric_type: METRIC_TYPE_COUNTER,
                name: "test_counter".to_string(),
                value: MetricValue::Counter(0),
            },
        );

        assert!(ctx.metrics.contains_key(&id));
        assert_eq!(ctx.metrics[&id].name, "test_counter");
    }

    #[test]
    fn test_increment_counter() {
        let mut ctx = create_test_context();

        let id = ctx.allocate_metric_id();
        ctx.metrics.insert(
            id,
            Metric {
                metric_type: METRIC_TYPE_COUNTER,
                name: "requests".to_string(),
                value: MetricValue::Counter(0),
            },
        );

        // Increment
        if let Some(metric) = ctx.metrics.get_mut(&id) {
            if let MetricValue::Counter(ref mut v) = metric.value {
                *v += 5;
            }
        }

        if let MetricValue::Counter(v) = ctx.metrics[&id].value {
            assert_eq!(v, 5);
        } else {
            panic!("Expected Counter");
        }
    }

    #[test]
    fn test_define_gauge_metric() {
        let mut ctx = create_test_context();

        let id = ctx.allocate_metric_id();
        ctx.metrics.insert(
            id,
            Metric {
                metric_type: METRIC_TYPE_GAUGE,
                name: "connections".to_string(),
                value: MetricValue::Gauge(100),
            },
        );

        assert_eq!(ctx.metrics[&id].metric_type, METRIC_TYPE_GAUGE);
    }

    #[test]
    fn test_get_metric_value() {
        let mut ctx = create_test_context();

        let id = ctx.allocate_metric_id();
        ctx.metrics.insert(
            id,
            Metric {
                metric_type: METRIC_TYPE_HISTOGRAM,
                name: "latency".to_string(),
                value: MetricValue::Histogram(vec![42]),
            },
        );

        if let MetricValue::Histogram(ref buckets) = ctx.metrics[&id].value {
            assert_eq!(buckets[0], 42);
        } else {
            panic!("Expected Histogram");
        }
    }

    // === Stream Control Tests ===

    #[test]
    fn test_send_local_response() {
        let mut ctx = create_test_context();

        ctx.local_response = Some(crate::wasm::types::LocalResponse {
            status_code: 403,
            headers: vec![(b"x-blocked".to_vec(), b"true".to_vec())],
            body: b"Forbidden".to_vec(),
            close: false,
        });

        assert!(ctx.should_send_local_response());
        let resp = ctx.local_response.as_ref().unwrap();
        assert_eq!(resp.status_code, 403);
    }

    #[test]
    fn test_set_effective_context() {
        let mut ctx = create_test_context();

        ctx.context_id = 999;
        assert_eq!(ctx.context_id, 999);
    }

    #[test]
    fn test_set_tick_period() {
        let mut ctx = create_test_context();

        ctx.tick_period_ms = 1000;
        assert_eq!(ctx.tick_period_ms, 1000);
    }

    // === HTTP Call Operations Tests ===

    #[test]
    fn test_allocate_http_call_token() {
        let mut ctx = create_test_context();

        let token1 = ctx.allocate_http_call_token();
        let token2 = ctx.allocate_http_call_token();
        let token3 = ctx.allocate_http_call_token();

        // B-320: トークンはプロセスで一意（並行する試験とも重ならない）
        assert!(token1 > 0 && token2 > 0 && token3 > 0);
        assert!(token1 != token2 && token2 != token3 && token1 != token3);
    }

    #[test]
    fn test_pending_http_call() {
        let mut ctx = create_test_context();

        let token = ctx.allocate_http_call_token();
        ctx.pending_http_calls.insert(
            token,
            crate::wasm::types::PendingHttpCall {
                token,
                upstream: "backend".to_string(),
                timeout_ms: 5000,
                headers: vec![(b"Content-Type".to_vec(), b"application/json".to_vec())],
                body: b"test body".to_vec(),
                trailers: vec![],
            },
        );

        assert!(ctx.pending_http_calls.contains_key(&token));
        assert_eq!(ctx.pending_http_calls[&token].upstream, "backend");
    }

    #[test]
    fn test_http_call_response() {
        let mut ctx = create_test_context();

        let token = ctx.allocate_http_call_token();
        ctx.http_call_responses.insert(
            token,
            crate::wasm::types::HttpCallResponse {
                status_code: 200,
                headers: vec![(b"content-type".to_vec(), b"text/plain".to_vec())],
                body: b"OK".to_vec(),
                trailers: vec![],
            },
        );
        ctx.current_http_call_token = Some(token);

        let resp = ctx.http_call_responses.get(&token).unwrap();
        assert_eq!(resp.status_code, 200);
    }

    // === Capability Enforcement Tests ===

    #[test]
    fn test_capability_deny_logging() {
        let ctx = create_minimal_context();
        assert!(!ctx.capabilities.allow_logging);
    }

    #[test]
    fn test_capability_deny_http_calls() {
        let ctx = create_minimal_context();
        assert!(!ctx.capabilities.allow_http_calls);
    }

    #[test]
    fn test_capability_deny_send_local_response() {
        let ctx = create_minimal_context();
        assert!(!ctx.capabilities.allow_send_local_response);
    }

    #[test]
    fn test_capability_property_check() {
        let caps = ModuleCapabilities {
            allowed_properties: vec!["request.*".to_string()],
            ..Default::default()
        };

        assert!(caps.is_property_allowed("request.path"));
        assert!(caps.is_property_allowed("request.method"));
        assert!(!caps.is_property_allowed("response.status"));
    }

    #[test]
    fn test_capability_upstream_check() {
        let caps = ModuleCapabilities {
            allow_http_calls: true,
            allowed_upstreams: vec!["webdis".to_string(), "auth".to_string()],
            ..Default::default()
        };

        assert!(caps.is_upstream_allowed("webdis"));
        assert!(caps.is_upstream_allowed("auth"));
        assert!(!caps.is_upstream_allowed("other_backend"));
    }

    /// Test custom properties storage and retrieval
    #[test]
    fn test_custom_properties() {
        let caps = ModuleCapabilities {
            allow_property_write: true,
            ..Default::default()
        };
        let mut ctx = HttpContext::new(1, caps);

        // Initially empty
        assert!(ctx.custom_properties.is_empty());

        // Add a custom property
        ctx.custom_properties
            .insert("my.custom.property".to_string(), b"test_value".to_vec());

        // Verify it's stored
        assert_eq!(ctx.custom_properties.len(), 1);
        assert_eq!(
            ctx.custom_properties.get("my.custom.property"),
            Some(&b"test_value".to_vec())
        );
    }

    /// Test multiple custom properties
    #[test]
    fn test_multiple_custom_properties() {
        let caps = ModuleCapabilities {
            allow_property_write: true,
            ..Default::default()
        };
        let mut ctx = HttpContext::new(1, caps);

        ctx.custom_properties
            .insert("filter.state.key1".to_string(), b"value1".to_vec());
        ctx.custom_properties
            .insert("filter.state.key2".to_string(), b"value2".to_vec());
        ctx.custom_properties
            .insert("metadata.key3".to_string(), b"value3".to_vec());

        assert_eq!(ctx.custom_properties.len(), 3);
    }
}

// P1: Lifecycle callback tests
mod lifecycle_callback_tests {
    use crate::wasm::capabilities::CapabilityPreset;
    use crate::wasm::context::HttpContext;

    /// Test that log_processed flag can be set on context
    #[test]
    fn test_context_log_phase_tracking() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let ctx = HttpContext::new(1, caps);

        // Context should be in initial state
        assert!(!ctx.should_send_local_response());
        assert!(!ctx.has_request_modifications());
        assert!(!ctx.has_response_modifications());
    }

    /// Test context creation for log callback
    #[test]
    fn test_context_for_log_callback() {
        let caps = CapabilityPreset::Standard.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Set up request/response data that would be available during log phase
        ctx.set_request(
            "GET".into(),
            "/api/test".into(),
            vec![
                (b":method".to_vec(), b"GET".to_vec()),
                (b":path".to_vec(), b"/api/test".to_vec()),
            ],
            "192.168.1.1".into(),
        );
        ctx.set_response(
            200,
            vec![
                (b":status".to_vec(), b"200".to_vec()),
                (b"content-type".to_vec(), b"application/json".to_vec()),
            ],
        );

        // Verify data is accessible (would be used by proxy_on_log)
        assert_eq!(&*ctx.request_method, "GET");
        assert_eq!(&*ctx.request_path, "/api/test");
        assert_eq!(ctx.response_status, 200);
        assert_eq!(&*ctx.client_ip, "192.168.1.1");
    }

    /// Test context cleanup state for done callback
    #[test]
    fn test_context_for_done_callback() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(42, caps);

        // Simulate some state that would exist when done is called
        ctx.request_headers_modified = true;
        ctx.response_headers_modified = true;

        // Create some pending state
        let token = ctx.allocate_http_call_token();
        assert!(token > 0);

        // Verify modifications tracked
        assert!(ctx.has_request_modifications());
        assert!(ctx.has_response_modifications());
    }

    /// Test on_done return value simulation
    #[test]
    fn test_done_return_value() {
        // Test that we properly interpret the return value
        // 0 = delete context, 1 = keep alive
        let delete_context: i32 = 0;
        let keep_alive: i32 = 1;

        assert!(delete_context == 0);
        assert!(keep_alive != 0);
    }

    /// Test multiple context IDs for lifecycle
    #[test]
    fn test_lifecycle_context_ids() {
        let caps = CapabilityPreset::Standard.to_capabilities();

        // Root context ID (typically 1)
        let root_ctx = HttpContext::new(1, caps.clone());
        assert_eq!(root_ctx.context_id, 1);

        // HTTP context ID (typically 2, 3, etc.)
        let http_ctx = HttpContext::new(2, caps);
        assert_eq!(http_ctx.context_id, 2);
    }

    /// Test that empty module list doesn't cause issues
    #[test]
    fn test_empty_module_list_handling() {
        // This tests the edge case of calling callbacks with no modules
        let module_names: Vec<String> = vec![];
        assert!(module_names.is_empty());
    }
}

// P2: Timer, queue, and trailer callback tests
mod p2_callback_tests {
    use crate::wasm::capabilities::CapabilityPreset;
    use crate::wasm::context::HttpContext;

    /// Test tick period setting
    #[test]
    fn test_tick_period_configuration() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Default tick period should be 0 (disabled)
        assert_eq!(ctx.tick_period_ms, 0);

        // Set tick period
        ctx.tick_period_ms = 1000;
        assert_eq!(ctx.tick_period_ms, 1000);

        // Set to different value
        ctx.tick_period_ms = 500;
        assert_eq!(ctx.tick_period_ms, 500);
    }

    /// Test context for tick callback
    #[test]
    fn test_context_for_tick_callback() {
        let caps = CapabilityPreset::Standard.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Root context ID for tick (typically 1)
        assert_eq!(ctx.context_id, 1);

        // Enable tick
        ctx.tick_period_ms = 100;
        assert!(ctx.tick_period_ms > 0);
    }

    /// Test request trailers context
    #[test]
    fn test_request_trailers_context() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Initially empty
        assert!(ctx.request_trailers.is_empty());

        // Set trailers
        ctx.request_trailers = vec![
            (b"grpc-status".to_vec(), b"0".to_vec()),
            (b"grpc-message".to_vec(), b"ok".to_vec()),
        ];

        assert_eq!(ctx.request_trailers.len(), 2);
        assert_eq!(ctx.request_trailers[0].0, b"grpc-status");
    }

    /// Test response trailers context
    #[test]
    fn test_response_trailers_context() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Initially empty
        assert!(ctx.response_trailers.is_empty());

        // Set trailers
        ctx.response_trailers = vec![
            (b"grpc-status".to_vec(), b"0".to_vec()),
            (b"grpc-message".to_vec(), b"success".to_vec()),
            (b"custom-trailer".to_vec(), b"value".to_vec()),
        ];

        assert_eq!(ctx.response_trailers.len(), 3);
        assert_eq!(ctx.response_trailers[2].0, b"custom-trailer");
    }

    /// Test queue operations context
    #[test]
    fn test_shared_queue_context() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let ctx = HttpContext::new(1, caps);

        // Shared data should be initialized
        assert!(ctx.shared_data.is_empty());

        // Verify capability for queue operations
        assert!(ctx.capabilities.allow_shared_data);
    }

    /// Test queue ID handling
    #[test]
    fn test_queue_id_operations() {
        // Queue IDs are u32 values
        let queue_id_1: u32 = 1;
        let queue_id_2: u32 = 2;
        let queue_id_max: u32 = u32::MAX;

        assert_ne!(queue_id_1, queue_id_2);
        assert!(queue_id_max > queue_id_2);
    }

    /// Test tick callback frequency calculation
    #[test]
    fn test_tick_frequency() {
        // 1000ms period = 1 tick per second
        let period_ms: u32 = 1000;
        let ticks_per_second = 1000.0 / period_ms as f64;
        assert!((ticks_per_second - 1.0).abs() < f64::EPSILON);

        // 100ms period = 10 ticks per second
        let period_ms_fast: u32 = 100;
        let ticks_per_second_fast = 1000.0 / period_ms_fast as f64;
        assert!((ticks_per_second_fast - 10.0).abs() < f64::EPSILON);
    }

    /// Test trailers empty handling
    #[test]
    fn test_empty_trailers_handling() {
        let trailers: Vec<(String, String)> = vec![];
        assert!(trailers.is_empty());
        assert_eq!(trailers.len(), 0);
    }
}

// P3: gRPC callback tests
#[cfg(feature = "grpc")]
mod p3_grpc_callback_tests {
    use crate::wasm::capabilities::CapabilityPreset;
    use crate::wasm::context::HttpContext;

    /// Test gRPC call ID tracking
    #[test]
    fn test_grpc_call_id_allocation() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Test gRPC call ID allocation
        let call_id_1 = ctx.next_grpc_call_id();
        let call_id_2 = ctx.next_grpc_call_id();
        let call_id_3 = ctx.next_grpc_call_id();

        // B-320: ID はプロセスで一意（別のコンテキストとも重ならない）
        let other =
            HttpContext::new(1, CapabilityPreset::Extended.to_capabilities()).next_grpc_call_id();
        let ids = [call_id_1, call_id_2, call_id_3, other];
        for (i, a) in ids.iter().enumerate() {
            assert!(*a > 0 && *a <= i32::MAX as u32);
            assert!(ids[i + 1..].iter().all(|b| b != a), "{ids:?}");
        }
    }

    /// Test gRPC stream state
    #[test]
    fn test_grpc_stream_states() {
        use crate::wasm::context::{GrpcStream, GrpcStreamState};

        // Test all stream states
        assert_eq!(GrpcStreamState::Open, GrpcStreamState::Open);
        assert_ne!(GrpcStreamState::Open, GrpcStreamState::HalfClosed);
        assert_ne!(GrpcStreamState::HalfClosed, GrpcStreamState::Closed);

        // Create a stream
        let stream = GrpcStream {
            stream_id: 1,
            upstream: "backend".to_string(),
            service: "grpc.health.v1.Health".to_string(),
            method: "Check".to_string(),
            state: GrpcStreamState::Open,
            initial_metadata: crate::wasm::host::grpc::GrpcMetadataBlob::empty(),
        };

        assert_eq!(stream.stream_id, 1);
        assert_eq!(stream.state, GrpcStreamState::Open);
    }

    /// Test gRPC call registration
    #[test]
    fn test_grpc_call_registration() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        let call_id = ctx.next_grpc_call_id();
        ctx.register_grpc_call(
            call_id,
            "/grpc.health.v1.Health/Check".to_string(),
            bytes::Bytes::from_static(&[0x0a, 0x00]),
            5000,
        );

        assert!(ctx.pending_grpc_calls.contains_key(&call_id));
        let (path, message, timeout) = ctx.pending_grpc_calls.get(&call_id).unwrap();
        assert_eq!(path, "/grpc.health.v1.Health/Check");
        assert_eq!(message.as_ref(), &[0x0a, 0x00]);
        assert_eq!(*timeout, 5000);
    }

    /// Test gRPC call cancellation
    #[test]
    fn test_grpc_call_cancellation() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        let call_id = ctx.next_grpc_call_id();
        ctx.register_grpc_call(
            call_id,
            "/test.Service/Method".to_string(),
            bytes::Bytes::new(),
            1000,
        );

        // Cancel the call
        let cancelled = ctx.cancel_grpc_call(call_id);
        assert!(cancelled);

        // Verify it's removed from pending
        assert!(!ctx.pending_grpc_calls.contains_key(&call_id));

        // Verify it's in cancelled set
        assert!(ctx.cancelled_grpc_calls.contains(&call_id));

        // Cancelling again should return false
        let cancelled_again = ctx.cancel_grpc_call(call_id);
        assert!(!cancelled_again);
    }

    /// Test gRPC status codes
    #[test]
    fn test_grpc_status_codes() {
        // Common gRPC status codes
        let ok: i32 = 0;
        let cancelled: i32 = 1;
        let unknown: i32 = 2;
        let invalid_argument: i32 = 3;
        let deadline_exceeded: i32 = 4;
        let not_found: i32 = 5;
        let unavailable: i32 = 14;

        assert_eq!(ok, 0);
        assert_eq!(cancelled, 1);
        assert_eq!(unknown, 2);
        assert_eq!(invalid_argument, 3);
        assert_eq!(deadline_exceeded, 4);
        assert_eq!(not_found, 5);
        assert_eq!(unavailable, 14);
    }

    /// Test gRPC metadata handling
    #[test]
    fn test_grpc_metadata() {
        let initial_metadata: Vec<(String, String)> = vec![
            ("content-type".to_string(), "application/grpc".to_string()),
            ("grpc-accept-encoding".to_string(), "gzip".to_string()),
        ];

        let trailing_metadata: Vec<(String, String)> = vec![
            ("grpc-status".to_string(), "0".to_string()),
            ("grpc-message".to_string(), "OK".to_string()),
        ];

        assert_eq!(initial_metadata.len(), 2);
        assert_eq!(trailing_metadata.len(), 2);
        assert_eq!(initial_metadata[0].0, "content-type");
        assert_eq!(trailing_metadata[0].0, "grpc-status");
    }

    /// Test take pending gRPC calls
    #[test]
    fn test_take_pending_grpc_calls() {
        let caps = CapabilityPreset::Extended.to_capabilities();
        let mut ctx = HttpContext::new(1, caps);

        // Register multiple calls
        ctx.register_grpc_call(
            1,
            "/path1".to_string(),
            bytes::Bytes::from_static(&[1]),
            100,
        );
        ctx.register_grpc_call(
            2,
            "/path2".to_string(),
            bytes::Bytes::from_static(&[2]),
            200,
        );

        assert_eq!(ctx.pending_grpc_calls.len(), 2);

        // Take all pending calls
        let taken = ctx.take_pending_grpc_calls();

        assert_eq!(taken.len(), 2);
        assert!(ctx.pending_grpc_calls.is_empty());
    }
}

// === F-61: BodyBuffer (CoW) Tests ===

#[cfg(test)]
mod body_buffer_tests {
    use crate::wasm::context::BodyBuffer;
    use bytes::Bytes;

    /// Shared のまま読む限りコピーが発生しない（share() が同一メモリを指す）
    #[test]
    fn test_shared_read_is_zero_copy() {
        let original = Bytes::from_static(b"zero copy body");
        let ptr = original.as_ptr();
        let buf = BodyBuffer::Shared(original);

        assert_eq!(buf.as_slice(), b"zero copy body");
        let shared = buf.share();
        // 参照カウント共有: 同一メモリを指す（deep copy なし）
        assert_eq!(shared.as_ptr(), ptr);

        // into_bytes も同一メモリ（ムーブのみ）
        let back = buf.into_bytes();
        assert_eq!(back.as_ptr(), ptr);
    }

    /// to_mut は初回書き込み時のみ Owned へ昇格し、元の Bytes に影響しない（CoW）
    #[test]
    fn test_to_mut_copy_on_write() {
        let original = Bytes::from_static(b"immutable");
        let mut buf = BodyBuffer::Shared(original.clone());

        buf.to_mut().extend_from_slice(b" + modified");
        assert_eq!(buf.as_slice(), b"immutable + modified");
        // 元の共有 Bytes は不変
        assert_eq!(&original[..], b"immutable");
        assert!(matches!(buf, BodyBuffer::Owned(_)));
    }

    /// Owned の into_bytes はアロケーションをムーブする（コピーなし）
    #[test]
    fn test_owned_into_bytes_moves_allocation() {
        let vec = b"owned body".to_vec();
        let ptr = vec.as_ptr();
        let buf = BodyBuffer::Owned(vec);
        let bytes = buf.into_bytes();
        // Vec のアロケーションがそのまま Bytes に引き継がれる
        assert_eq!(bytes.as_ptr(), ptr);
        assert_eq!(&bytes[..], b"owned body");
    }

    /// 空バッファのふるまい
    #[test]
    fn test_empty_buffer() {
        let buf = BodyBuffer::empty();
        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);
    }
}

/// F-133: L4 network filter（Proxy-Wasm `StreamContext` ABI）のディスパッチ・
/// データ書き換え・`Pause`/`Close` アクションの単体テスト。
mod f133_network_filter_tests {
    use crate::wasm::{FilterEngine, ModuleConfig, NetworkAction, NetworkFilterResult, WasmConfig};
    use bytes::Bytes;

    const FIXTURE: &str = "tests/fixtures/wasm/network_filter.wasm";

    fn network_filter_engine() -> Option<FilterEngine> {
        if !std::path::Path::new(FIXTURE).exists() {
            return None;
        }
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "network_filter".to_string(),
                path: FIXTURE.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: crate::wasm::ModuleCapabilities {
                    allow_downstream_data_read: true,
                    allow_downstream_data_write: true,
                    allow_upstream_data_read: true,
                    allow_upstream_data_write: true,
                    ..Default::default()
                },
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        Some(FilterEngine::new(&config).expect("engine should build"))
    }

    /// モジュール未指定（空リスト）はゼロコピーでそのまま Continue（ホットパス絶対規則:
    /// WASM 無効時のディスパッチは早期 return の 1 分岐のみ）。
    #[test]
    fn empty_modules_passthrough_without_instantiation() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let data = Bytes::from_static(b"foo bar baz");
        let result = futures::executor::block_on(engine.on_downstream_data_with_modules(
            &[],
            data.clone(),
            false,
            None,
        ));
        match result {
            NetworkFilterResult::Continue { data: out } => assert_eq!(out, data),
            _ => panic!("expected Continue passthrough"),
        }
    }

    #[test]
    fn on_new_connection_continues_without_marker() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        let action =
            futures::executor::block_on(engine.on_new_connection_with_modules(&modules, None));
        assert_eq!(action, NetworkAction::Continue);
    }

    /// downstream data 中の `foo` が `bar` に書き換わること（proxy_get/set_buffer_bytes
    /// 経由の DownstreamData バッファ操作）。
    #[test]
    fn downstream_data_rewrite_foo_to_bar() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        let data = Bytes::from_static(b"foofoo hello");
        let result = futures::executor::block_on(
            engine.on_downstream_data_with_modules(&modules, data, false, None),
        );
        match result {
            NetworkFilterResult::Continue { data } => {
                assert_eq!(&data[..], b"barbar hello");
            }
            _ => panic!("expected Continue with rewritten data"),
        }
    }

    /// upstream data 中の `bar` が `baz` に書き換わること。
    #[test]
    fn upstream_data_rewrite_bar_to_baz() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        let data = Bytes::from_static(b"bar response");
        let result = futures::executor::block_on(
            engine.on_upstream_data_with_modules(&modules, data, false, None),
        );
        match result {
            NetworkFilterResult::Continue { data } => {
                assert_eq!(&data[..], b"baz response");
            }
            _ => panic!("expected Continue with rewritten data"),
        }
    }

    /// downstream data に `CLOSE_ME` マーカーが含まれる場合、モジュールが
    /// `proxy_close_stream` を呼び、エンジンは `NetworkFilterResult::Close` を返す。
    #[test]
    fn downstream_data_close_marker_triggers_close() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        let data = Bytes::from_static(b"please CLOSE_ME now");
        let result = futures::executor::block_on(
            engine.on_downstream_data_with_modules(&modules, data, false, None),
        );
        assert!(
            matches!(result, NetworkFilterResult::Close),
            "expected Close action on CLOSE_ME marker"
        );
    }

    /// データに変更が無い場合は元のバッファがそのまま返る（コピーの有無は問わないが
    /// 中身が完全一致すること）。
    #[test]
    fn downstream_data_unchanged_when_no_match() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        let data = Bytes::from_static(b"nothing to see here");
        let result = futures::executor::block_on(engine.on_downstream_data_with_modules(
            &modules,
            data.clone(),
            false,
            None,
        ));
        match result {
            NetworkFilterResult::Continue { data: out } => assert_eq!(out, data),
            _ => panic!("expected Continue with unchanged data"),
        }
    }

    /// on_downstream_close / on_upstream_close はパニックせず完走する。
    #[test]
    fn close_callbacks_run_without_panic() {
        let Some(engine) = network_filter_engine() else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let modules = vec![crate::wasm_plugin_config::ModuleRef::from_name(
            "network_filter",
        )];
        futures::executor::block_on(engine.on_downstream_close_with_modules(&modules, None));
        futures::executor::block_on(engine.on_upstream_close_with_modules(&modules, None));
    }
}

// F-271: VM の文脈の使い回し・data_files・要求本文のフェーズ（baseline_filter.wasm）
mod instance_reuse_tests {
    use crate::wasm::{
        BodyFilterResult, FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig,
        RequestMeta, WasmConfig,
    };
    use std::sync::Arc;

    const FIXTURE: &str = "tests/fixtures/wasm/baseline_filter.wasm";

    fn engine(reuse: bool, data: Option<&std::path::Path>) -> Option<FilterEngine> {
        if !std::path::Path::new(FIXTURE).exists() {
            return None;
        }
        let mut data_files = std::collections::BTreeMap::new();
        if let Some(d) = data {
            data_files.insert("dataset".to_string(), d.to_string_lossy().into_owned());
        }
        let capabilities = ModuleCapabilities {
            allow_send_local_response: true,
            allow_request_headers_read: true,
            allow_request_body_read: true,
            allow_request_body_write: true,
            allowed_properties: vec!["request.*".into(), "plugin_data.*".into()],
            ..Default::default()
        };
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "baseline".to_string(),
                path: FIXTURE.to_string(),
                capabilities,
                instance_reuse: reuse,
                data_files,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        Some(FilterEngine::new(&config).expect("engine should build"))
    }

    fn modules() -> Vec<crate::wasm_plugin_config::ModuleRef> {
        vec![crate::wasm_plugin_config::ModuleRef::from_name("baseline")]
    }

    /// 要求ヘッダのフェーズの応答 → (状態, 本文, x-configure-count, x-instance-seq)
    fn get(engine: &FilterEngine, path: &str) -> (u16, String, u32, u32) {
        let r = futures::executor::block_on(engine.on_request_headers_with_modules(
            &modules(),
            &Arc::from(path),
            &Arc::from("GET"),
            vec![],
            &Arc::from("127.0.0.1"),
            true,
            None,
        ));
        let FilterResult::LocalResponse(resp) = r else {
            panic!("expected a local response for {path}");
        };
        let h = |n: &[u8]| -> u32 {
            let v = &resp.headers.iter().find(|(k, _)| k == n).unwrap().1;
            std::str::from_utf8(v).unwrap().parse().unwrap()
        };
        (
            resp.status_code,
            String::from_utf8(resp.body.clone()).unwrap(),
            h(b"x-configure-count"),
            h(b"x-instance-seq"),
        )
    }

    #[test]
    fn reused_instance_is_configured_once_and_trap_discards_it() {
        let Some(engine) = engine(true, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let (st, body, c1, s1) = get(&engine, "/baseline11?a=1&b=2");
        assert_eq!((st, body.as_str()), (200, "3"));
        let (_, _, c2, s2) = get(&engine, "/baseline11");
        let (_, _, c3, s3) = get(&engine, "/baseline11");
        // on_configure は 1 回、http context は要求ごとに増える
        assert_eq!((c1, c2, c3), (1, 1, 1));
        assert!(s1 < s2 && s2 < s3, "{s1} {s2} {s3}");
        assert_eq!(engine.pooled_instances("baseline"), 1);

        // トラップしたインスタンスは捨てる（既定の fail_closed で 503。F-293）
        let r = futures::executor::block_on(engine.on_request_headers_with_modules(
            &modules(),
            &Arc::from("/trap"),
            &Arc::from("GET"),
            vec![],
            &Arc::from("127.0.0.1"),
            true,
            None,
        ));
        assert!(
            matches!(&r, FilterResult::LocalResponse(resp) if resp.status_code == 503),
            "a trap is rejected with 503 under the default fail_closed"
        );
        assert_eq!(engine.pooled_instances("baseline"), 0);
        let (_, _, c4, s4) = get(&engine, "/baseline11");
        assert_eq!((c4, s4), (1, 1));
    }

    #[test]
    fn without_reuse_every_callback_gets_a_new_instance() {
        let Some(engine) = engine(false, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        for _ in 0..3 {
            let (_, _, c, s) = get(&engine, "/baseline11");
            assert_eq!((c, s), (1, 1));
        }
        assert_eq!(engine.pooled_instances("baseline"), 0);
    }

    #[test]
    // 理由付き allow: テストの一時ファイルの用意（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn data_files_are_readable_as_plugin_data_property() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("dataset.json");
        std::fs::write(&data, b"[1,2,3]").unwrap();
        let Some(engine) = engine(true, Some(&data)) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let (st, body, _, _) = get(&engine, "/dataset");
        assert_eq!((st, body.as_str()), (200, "[1,2,3]"));
    }

    #[test]
    // 理由付き allow: テストの一時ファイルの用意（データプレーンではない）
    #[allow(clippy::disallowed_methods)]
    fn missing_data_file_is_a_load_error() {
        if !std::path::Path::new(FIXTURE).exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.json");
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "baseline".to_string(),
                path: FIXTURE.to_string(),
                data_files: [(
                    "dataset".to_string(),
                    missing.to_string_lossy().into_owned(),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        assert!(FilterEngine::new(&config).is_err());
    }

    /// B-177: 要求の本文のフェーズ → ローカル応答のヘッダ x-instance-seq
    fn post_body(
        engine: &FilterEngine,
        sessions: Option<&crate::wasm::RequestSessions>,
        path: &str,
        body: &'static [u8],
    ) -> u32 {
        let method: Arc<str> = Arc::from("POST");
        let ip: Arc<str> = Arc::from("127.0.0.1");
        let path: Arc<str> = Arc::from(path);
        let meta = RequestMeta {
            method: &method,
            path: &path,
            headers: &[],
            client_ip: &ip,
        };
        match futures::executor::block_on(engine.on_request_body_with_modules(
            &modules(),
            bytes::Bytes::from_static(body),
            true,
            Some(&meta),
            sessions,
        )) {
            BodyFilterResult::LocalResponse(r) => {
                let v = &r
                    .headers
                    .iter()
                    .find(|(k, _)| k == b"x-instance-seq")
                    .unwrap()
                    .1;
                std::str::from_utf8(v).unwrap().parse().unwrap()
            }
            _ => panic!("expected a local response"),
        }
    }

    /// B-177: 要求ヘッダのフェーズ（本文が続く）
    fn post_headers(
        engine: &FilterEngine,
        sessions: Option<&crate::wasm::RequestSessions>,
        path: &str,
    ) {
        let r = futures::executor::block_on(engine.on_request_headers_with_modules(
            &modules(),
            &Arc::from(path),
            &Arc::from("POST"),
            vec![],
            &Arc::from("127.0.0.1"),
            false,
            sessions,
        ));
        assert!(matches!(r, FilterResult::Continue { .. }));
    }

    #[test]
    fn reused_instance_keeps_one_http_context_per_request() {
        let Some(engine) = engine(true, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        // 要求ヘッダ・本文・on_log は同じ http context（context は 1 つだけ作られる）
        let a = crate::wasm::RequestSessions::default();
        post_headers(&engine, Some(&a), "/baseline11?a=1");
        assert_eq!(a.len(), 1);
        assert_eq!(post_body(&engine, Some(&a), "/baseline11?a=1", b"2"), 1);
        futures::executor::block_on(engine.on_log_with_modules(&modules(), Some(&a)));
        // on_log の後は context を消した（proxy_on_delete 済み）
        assert_eq!(a.len(), 0);
        assert_eq!(engine.pending_deletes("baseline"), 0);

        // 2 つの要求が同じインスタンスに別々の context を持つ
        let b = crate::wasm::RequestSessions::default();
        let c = crate::wasm::RequestSessions::default();
        post_headers(&engine, Some(&b), "/baseline11");
        post_headers(&engine, Some(&c), "/baseline11");
        assert_eq!(engine.pooled_instances("baseline"), 1);
        // 本文のフェーズは新しい context を作らない（作った数は b・c の 2 つを足した 3 のまま）
        assert_eq!(post_body(&engine, Some(&b), "/baseline11", b"1"), 3);
        assert_eq!(post_body(&engine, Some(&c), "/baseline11", b"1"), 3);
        futures::executor::block_on(engine.on_log_with_modules(&modules(), Some(&b)));
        futures::executor::block_on(engine.on_log_with_modules(&modules(), Some(&c)));

        // 要求ごとの状態が無い呼び出しは従来どおりコールバックごとに context を作る
        post_headers(&engine, None, "/baseline11");
        assert_eq!(post_body(&engine, None, "/baseline11", b"1"), 5);
    }

    #[test]
    fn dropped_request_context_is_deleted_on_next_use() {
        let Some(engine) = engine(true, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let a = crate::wasm::RequestSessions::default();
        post_headers(&engine, Some(&a), "/baseline11");
        // on_log まで行かずに要求が終わった（接続の切断等）
        drop(a);
        assert_eq!(engine.pending_deletes("baseline"), 1);
        // 次にインスタンスを使うときに proxy_on_delete する
        let (_, _, _, seq) = get(&engine, "/baseline11");
        assert_eq!(seq, 2);
        assert_eq!(engine.pending_deletes("baseline"), 0);
        assert_eq!(engine.pooled_instances("baseline"), 1);
    }

    /// 別の要求のトラップでインスタンスを失った要求の以後の段は、新しい context で続けず `failure_policy` に従う（F-425。
    /// 前の段を見ていない context で後の段を呼ばない）
    #[test]
    fn trap_of_another_request_fails_later_phases_by_policy() {
        let Some(engine) = engine(true, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let a = crate::wasm::RequestSessions::default();
        post_headers(&engine, Some(&a), "/baseline11");
        // 別の要求のトラップでインスタンスを捨てる
        let r = futures::executor::block_on(engine.on_request_headers_with_modules(
            &modules(),
            &Arc::from("/trap"),
            &Arc::from("GET"),
            vec![],
            &Arc::from("127.0.0.1"),
            true,
            None,
        ));
        assert!(
            matches!(&r, FilterResult::LocalResponse(resp) if resp.status_code == 503),
            "a trap is rejected with 503 under the default fail_closed"
        );
        assert_eq!(engine.pooled_instances("baseline"), 0);
        // a の本文の段は 503（既定の fail_closed）。モジュールは呼ばない（インスタンスも作らない）
        let r = futures::executor::block_on(engine.on_request_body_with_modules(
            &modules(),
            bytes::Bytes::from_static(b"1"),
            true,
            None,
            Some(&a),
        ));
        assert!(matches!(&r, BodyFilterResult::LocalResponse(resp) if resp.status_code == 503));
        assert!(a.logged());
        assert_eq!(engine.pooled_instances("baseline"), 0);
        // 後から来た要求は、新しいインスタンスで進む
        let (_, _, _, seq) = get(&engine, "/baseline11");
        assert_eq!(seq, 1);
        assert_eq!(engine.pooled_instances("baseline"), 1);
    }

    #[test]
    fn request_body_phase_sees_path_and_can_answer_or_rewrite() {
        // B-808: 1 回のコールバックの実時間の上限（1 秒。設定で延ばせない）を機械の止まりが越えると、トラップして
        // 本文の無い 503 になる。上限の半分以上の止まりを見た試行だけやり直す
        crate::test_timing::retry_on_stall(
            std::time::Duration::from_millis(500),
            request_body_phase_case,
        );
    }

    /// [`request_body_phase_sees_path_and_can_answer_or_rewrite`] の 1 回分（エンジンを毎回作る）
    fn request_body_phase_case() {
        let Some(engine) = engine(true, None) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        assert!(engine.wants_request_body(&modules()));
        let method: Arc<str> = Arc::from("POST");
        let ip: Arc<str> = Arc::from("127.0.0.1");
        let run = |path: &str, body: &'static [u8]| {
            let path: Arc<str> = Arc::from(path);
            let meta = RequestMeta {
                method: &method,
                path: &path,
                headers: &[],
                client_ip: &ip,
            };
            futures::executor::block_on(engine.on_request_body_with_modules(
                &modules(),
                bytes::Bytes::from_static(body),
                true,
                Some(&meta),
                None,
            ))
        };
        match run("/baseline11?a=1&b=2", b"10") {
            BodyFilterResult::LocalResponse(r) => assert_eq!(r.body, b"13"),
            _ => panic!("expected a local response"),
        }
        match run("/rewrite", b"hi") {
            BodyFilterResult::Continue { body } => assert_eq!(&body[..], b"rewritten:hi"),
            _ => panic!("expected the rewritten body"),
        }
    }
}

// F-293・B-299・B-300・B-301: 失敗の扱い（failure_policy）。インラインの WAT でモジュールを作る
// （tests/ のフィクスチャに依存しない）
mod failure_policy_tests {
    use crate::wasm::{
        BodyFilterResult, FailurePolicy, FilterEngine, FilterResult, Metering, ModuleCapabilities,
        ModuleConfig, WasmConfig, WasmDefaults,
    };
    use std::sync::Arc;

    /// `on_request_headers`（と任意で他のコールバック）の本体を差し替えた最小の Proxy-Wasm モジュール
    fn wat(configure: &str, request_headers: &str, extra: &str) -> String {
        format!(
            r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "denied")
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) {configure})
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) {request_headers})
  {extra}
)"#
        )
    }

    const LOCAL_403: &str = "(drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) \
                             (i32.const 0) (i32.const 6) (i32.const 0) (i32.const 0) \
                             (i32.const 0)))";

    struct Fixture {
        engine: FilterEngine,
        _dir: std::path::PathBuf,
    }

    impl Drop for Fixture {
        // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self._dir);
        }
    }

    fn build(
        module_wat: &str,
        policy: Option<FailurePolicy>,
        reuse: bool,
        tweak: impl FnOnce(&mut WasmDefaults),
    ) -> anyhow::Result<Fixture> {
        build_metered(module_wat, policy, reuse, (None, 0), tweak)
    }

    /// `threads`: 要求の段を走らせるワーカーの数（0 は分からない）
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn build_metered(
        module_wat: &str,
        policy: Option<FailurePolicy>,
        reuse: bool,
        (metering, threads): (Option<Metering>, usize),
        tweak: impl FnOnce(&mut WasmDefaults),
    ) -> anyhow::Result<Fixture> {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "veil-f293-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, module_wat)?;
        let mut defaults = WasmDefaults::default();
        tweak(&mut defaults);
        let config = WasmConfig {
            enabled: true,
            defaults,
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_string_lossy().into_owned(),
                capabilities: ModuleCapabilities {
                    allow_send_local_response: true,
                    allow_request_body_read: true,
                    allow_response_body_read: true,
                    ..Default::default()
                },
                instance_reuse: reuse,
                failure_policy: policy,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering,
        };
        let engine = FilterEngine::with_residents(&config, None, threads)?;
        // 設定ファイルの起動・リロードと同じ検査
        engine.validate_by_failure_policy()?;
        Ok(Fixture { engine, _dir: dir })
    }

    fn modules() -> Vec<crate::wasm_plugin_config::ModuleRef> {
        vec![crate::wasm_plugin_config::ModuleRef::from_name("m")]
    }

    fn request(engine: &FilterEngine, end_of_stream: bool) -> FilterResult {
        futures::executor::block_on(engine.on_request_headers_with_modules(
            &modules(),
            &Arc::from("/"),
            &Arc::from("GET"),
            vec![(b"x-a".to_vec(), b"1".to_vec())],
            &Arc::from("127.0.0.1"),
            end_of_stream,
            None,
        ))
    }

    fn status(r: &FilterResult) -> Option<u16> {
        match r {
            FilterResult::LocalResponse(resp) => Some(resp.status_code),
            FilterResult::Continue { .. } => None,
        }
    }

    #[test]
    fn policy_serde_and_envoy_mapping() {
        #[derive(serde::Deserialize)]
        struct T {
            p: FailurePolicy,
        }
        for (s, p) in [
            ("fail_closed", FailurePolicy::FailClosed),
            ("fail_open", FailurePolicy::FailOpen),
            ("fail_reload", FailurePolicy::FailReload),
        ] {
            let t: T = toml::from_str(&format!("p = \"{s}\"")).unwrap();
            assert_eq!(t.p, p);
            assert_eq!(p.as_str(), s);
        }
        assert!(toml::from_str::<T>("p = \"open\"").is_err());
        assert_eq!(FailurePolicy::default(), FailurePolicy::FailClosed);
        // Envoy: UNSPECIFIED=0（fail_open に従う）・FAIL_RELOAD=1・FAIL_CLOSED=2・FAIL_OPEN=3（B-298）
        for (fail_open, policy, want) in [
            (false, 0, FailurePolicy::FailClosed),
            (true, 0, FailurePolicy::FailOpen),
            (false, 1, FailurePolicy::FailReload),
            (true, 1, FailurePolicy::FailReload),
            (false, 2, FailurePolicy::FailClosed),
            (true, 2, FailurePolicy::FailClosed),
            (false, 3, FailurePolicy::FailOpen),
            (true, 3, FailurePolicy::FailOpen),
        ] {
            assert_eq!(
                FailurePolicy::from_envoy(fail_open, policy),
                want,
                "fail_open={fail_open} failure_policy={policy}"
            );
        }
    }

    #[test]
    fn trap_is_rejected_by_default_and_continues_when_fail_open() {
        let m = wat("(i32.const 1)", "unreachable", "");
        let closed = build(&m, None, false, |_| {}).unwrap();
        assert_eq!(status(&request(&closed.engine, true)), Some(503));
        let reload = build(&m, Some(FailurePolicy::FailReload), true, |_| {}).unwrap();
        assert_eq!(status(&request(&reload.engine, true)), Some(503));
        let open = build(&m, Some(FailurePolicy::FailOpen), false, |_| {}).unwrap();
        match request(&open.engine, true) {
            // 失敗したモジュールを飛ばし、ヘッダはそのまま続く
            FilterResult::Continue { headers, .. } => {
                assert_eq!(headers, vec![(b"x-a".to_vec(), b"1".to_vec())])
            }
            FilterResult::LocalResponse(_) => panic!("fail_open must continue"),
        }
    }

    #[test]
    fn defaults_policy_applies_when_the_module_has_none() {
        let m = wat("(i32.const 1)", "unreachable", "");
        let open = build(&m, None, false, |d| {
            d.failure_policy = FailurePolicy::FailOpen
        })
        .unwrap();
        assert_eq!(status(&request(&open.engine, true)), None);
        // モジュールの設定が `[wasm.defaults]` より優先
        let closed = build(&m, Some(FailurePolicy::FailClosed), false, |d| {
            d.failure_policy = FailurePolicy::FailOpen
        })
        .unwrap();
        assert_eq!(status(&request(&closed.engine, true)), Some(503));
    }

    #[test]
    fn fuel_exhaustion_is_a_failure() {
        let m = wat("(i32.const 1)", "(loop $l (br $l)) (i32.const 0)", "");
        // 起動時のコールバックは収まり、終わらない要求のコールバックだけが上限を超える大きさ（`clock` は CPU 時間で
        // 数えるので、デバッグビルドの起動時のコールバックにも少し余裕を持たせる）
        let f = build(&m, None, false, |d| d.max_execution_time_ms = 20).unwrap();
        assert_eq!(status(&request(&f.engine, true)), Some(503));
    }

    #[test]
    fn local_response_before_a_trap_is_still_sent() {
        // B-299: 拒否を決めた後でトラップしても、ポリシーに関係なく 403 を返す
        let m = wat("(i32.const 1)", &format!("{LOCAL_403} unreachable"), "");
        for policy in [FailurePolicy::FailOpen, FailurePolicy::FailClosed] {
            let f = build(&m, Some(policy), false, |_| {}).unwrap();
            assert_eq!(status(&request(&f.engine, true)), Some(403), "{policy:?}");
        }
    }

    /// B-725: ローカル応答は最後の応答なので、1xx は範囲外（100 未満・599 を超える値）と同じく 500 にする（以前は 1xx を
    /// そのまま送り、HTTP/2 は END_STREAM の付いた 1xx の HEADERS、HTTP/1.1 のクライアントは最後の応答を待ち続けた）
    #[test]
    fn local_response_status_outside_200_to_599_is_500() {
        for (code, sent) in [
            (100, 500),
            (101, 500),
            (103, 500),
            (199, 500),
            (99, 500),
            (600, 500),
            (-1, 500),
            (200, 200),
            (204, 204),
            (304, 304),
            (599, 599),
        ] {
            let call = format!(
                "(drop (call $slr (i32.const {code}) (i32.const 0) (i32.const 0) (i32.const 0) \
                 (i32.const 6) (i32.const 0) (i32.const 0) (i32.const -1))) (i32.const 1)"
            );
            let f = build(&wat("(i32.const 1)", &call, ""), None, false, |_| {}).unwrap();
            assert_eq!(status(&request(&f.engine, true)), Some(sent), "{code}");
        }
    }

    #[test]
    fn configure_returning_false_rejects_the_configuration() {
        // B-301: Envoy と同じく、on_configure が false なら設定を拒否する（拒否する方針のモジュール）
        let m = wat("(i32.const 0)", "(i32.const 0)", "");
        for policy in [
            None,
            Some(FailurePolicy::FailClosed),
            Some(FailurePolicy::FailReload),
        ] {
            let err = build(&m, policy, false, |_| {})
                .err()
                .expect("must be rejected");
            assert!(format!("{err:#}").contains("proxy_on_configure"), "{err:#}");
        }
    }

    /// B-974: プラグインが設定を見る前の失敗（`_start`・`_initialize`・ルートの `proxy_on_context_create` のトラップ。
    /// CPU の上限を超えた場合も）は、モジュールが壊れているので、`fail_open` でも設定を拒否する
    #[test]
    fn b974_a_module_broken_before_its_configuration_is_rejected_by_every_policy() {
        let ok = wat("(i32.const 1)", "(i32.const 0)", "");
        let context_create = r#"(func (export "proxy_on_context_create") (param i32 i32))"#;
        assert!(ok.contains(context_create));
        let broken = |extra: &str| wat("(i32.const 1)", "(i32.const 0)", extra);
        for (stage, m) in [
            (
                "_start failed",
                broken(r#"(func (export "_start") unreachable)"#),
            ),
            (
                "_start failed",
                broken(r#"(func (export "_start") (loop $l (br $l)))"#),
            ),
            (
                "_initialize failed",
                broken(r#"(func (export "_initialize") unreachable)"#),
            ),
            (
                "proxy_on_context_create failed",
                ok.replace(
                    context_create,
                    r#"(func (export "proxy_on_context_create") (param i32 i32) unreachable)"#,
                ),
            ),
        ] {
            for policy in [
                FailurePolicy::FailOpen,
                FailurePolicy::FailClosed,
                FailurePolicy::FailReload,
            ] {
                let tweak = |d: &mut WasmDefaults| d.max_execution_time_ms = 20;
                let by_module = build(&m, Some(policy), false, tweak);
                let by_default = build(&m, None, false, |d| {
                    tweak(d);
                    d.failure_policy = policy;
                });
                for result in [by_module, by_default] {
                    let err = result.err().expect("must be rejected");
                    assert!(format!("{err:#}").contains(stage), "{policy:?}: {err:#}");
                }
            }
        }
    }

    /// B-974: `fail_open` のモジュール（モジュールの指定でも既定の方針でも）は、設定を見た後の起動時のコールバック
    /// （`proxy_on_vm_start`・`proxy_on_configure`）が false を返す・トラップしても設定を拒否しない。要求はそのモジュールを
    /// 飛ばして通る。ECDS の検査（`validate`）は方針に関係なく失敗する
    #[test]
    fn b974_a_fail_open_module_does_not_reject_the_configuration() {
        // 起動に失敗するので、要求の段の 403 は返らない
        let request_cb = format!("{LOCAL_403} (i32.const 1)");
        let vm_start =
            r#"(func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))"#;
        let ok = wat("(i32.const 1)", &request_cb, "");
        assert!(ok.contains(vm_start));
        let with_vm_start = |body: &str| {
            ok.replace(
                vm_start,
                &format!(
                    r#"(func (export "proxy_on_vm_start") (param i32 i32) (result i32) {body})"#
                ),
            )
        };
        for m in [
            wat("(i32.const 0)", &request_cb, ""),
            wat("unreachable", &request_cb, ""),
            with_vm_start("(i32.const 0)"),
            with_vm_start("unreachable"),
        ] {
            for reuse in [false, true] {
                let by_module = build(&m, Some(FailurePolicy::FailOpen), reuse, |_| {}).unwrap();
                let by_default = build(&m, None, reuse, |d| {
                    d.failure_policy = FailurePolicy::FailOpen
                })
                .unwrap();
                for f in [by_module, by_default] {
                    assert_eq!(status(&request(&f.engine, true)), None);
                    assert!(f.engine.validate().is_err());
                }
            }
            // モジュールの指定が既定の方針より優先
            assert!(build(&m, Some(FailurePolicy::FailClosed), false, |d| {
                d.failure_policy = FailurePolicy::FailOpen
            })
            .is_err());
        }
    }

    #[test]
    fn pause_without_anything_to_wait_for_is_a_failure() {
        // B-300: 待つ呼び出しも本文も無い Pause は守れない
        let m = wat("(i32.const 1)", "(i32.const 1)", "");
        let closed = build(&m, None, false, |_| {}).unwrap();
        assert_eq!(status(&request(&closed.engine, true)), Some(503));
        let open = build(&m, Some(FailurePolicy::FailOpen), false, |_| {}).unwrap();
        assert_eq!(status(&request(&open.engine, true)), None);
        // 本文を待つ Pause（end_of_stream=false・本文の段を読むモジュール）は本文の段で続きを決める
        assert_eq!(status(&request(&closed.engine, false)), None);
    }

    #[test]
    fn body_and_response_header_phase_failures_follow_the_policy() {
        let extra = r#"(func (export "proxy_on_request_body") (param i32 i32 i32) (result i32) unreachable)
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32) unreachable)"#;
        let m = wat("(i32.const 1)", "(i32.const 0)", extra);
        let closed = build(&m, None, false, |_| {}).unwrap();
        let body = futures::executor::block_on(closed.engine.on_request_body_with_modules(
            &modules(),
            bytes::Bytes::from_static(b"x"),
            true,
            None,
            None,
        ));
        assert!(matches!(body, BodyFilterResult::LocalResponse(r) if r.status_code == 503));
        let resp = futures::executor::block_on(closed.engine.on_response_headers_with_modules(
            &modules(),
            200,
            vec![],
            true,
            None,
        ));
        assert_eq!(status(&resp), Some(503));

        let open = build(&m, Some(FailurePolicy::FailOpen), false, |_| {}).unwrap();
        let body = futures::executor::block_on(open.engine.on_request_body_with_modules(
            &modules(),
            bytes::Bytes::from_static(b"x"),
            true,
            None,
            None,
        ));
        assert!(matches!(body, BodyFilterResult::Continue { body } if &body[..] == b"x"));
    }

    #[test]
    // OpenBSD は OnDemand アロケータで pooling の枠が無い（B-52）。枠が埋まる状況が起きない
    #[cfg(not(target_os = "openbsd"))]
    fn exhausted_instance_slots_wait_briefly_then_follow_the_policy() {
        // 待ちはランタイムのタイマーを使う（ワーカーのランタイムの中で動かす）
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        // B-299: 枠（total_memories = 1）が埋まっている間に来た要求は少し待ち、それでも空かなければ失敗
        let m = wat("(i32.const 1)", "(i32.const 0)", "");
        let f = build(&m, None, false, |d| d.pooling.total_memories = 1).unwrap();
        crate::runtime::block_on(async move {
            let engine = &f.engine;
            let module = engine.get_module("m").unwrap();
            let mods = modules();
            let (path, method, ip) = (Arc::from("/"), Arc::from("GET"), Arc::from("127.0.0.1"));
            // 枠を 1 つ握ったままにする
            let mut store = wasmtime::Store::new(
                engine.registry_engine(),
                crate::wasm::context::HostState::new(
                    crate::wasm::context::HttpContext::for_module(1, &module),
                ),
            );
            assert!(module
                .instance_pre
                .instantiate_async(&mut store)
                .await
                .is_ok());
            let started = std::time::Instant::now();
            let r = engine
                .on_request_headers_with_modules(&mods, &path, &method, vec![], &ip, true, None)
                .await;
            assert_eq!(status(&r), Some(503));
            assert!(started.elapsed() >= std::time::Duration::from_millis(50));
            drop(store);
            // 空いたら通る
            let r = engine
                .on_request_headers_with_modules(&mods, &path, &method, vec![], &ip, true, None)
                .await;
            assert_eq!(status(&r), None);
        });
    }

    /// B-1299: tick・キューのスレッド（ランタイムが無い）のコールバックは、枠が尽きていても戻る
    #[test]
    #[cfg(not(target_os = "openbsd"))]
    fn b1299_callbacks_without_the_runtime_return_when_the_slots_are_full() {
        let m = wat("(i32.const 1)", "(i32.const 0)", "");
        let f = build(&m, None, false, |d| d.pooling.total_memories = 1).unwrap();
        let f = Arc::new(f);
        let module = f.engine.get_module("m").unwrap();
        // 枠を 1 つ握ったままにする
        let mut store = wasmtime::Store::new(
            f.engine.registry_engine(),
            crate::wasm::context::HostState::new(crate::wasm::context::HttpContext::for_module(
                1, &module,
            )),
        );
        let held = futures::executor::block_on(module.instance_pre.instantiate_async(&mut store));
        assert!(held.is_ok());
        let g = Arc::clone(&f);
        let took = crate::wasm::resident_tests::off_the_runtime(move || {
            let since = std::time::Instant::now();
            futures::executor::block_on(g.engine.on_tick("m"));
            futures::executor::block_on(g.engine.on_queue_ready("m", 1));
            since.elapsed()
        });
        // どちらも約 127 ms 待ってから戻る
        assert!(took >= std::time::Duration::from_millis(200), "{took:?}");
        drop(store);
    }

    /// `tasks` 個の要求を、このワーカーで同時に始め、(断られた（503 の）数, このワーカーが走れなかった時間の最長) を返す
    #[cfg(not(target_os = "openbsd"))]
    async fn rejected_of(f: &Arc<Fixture>, tasks: usize) -> (usize, std::time::Duration) {
        use std::cell::Cell;
        use std::rc::Rc;
        let (done, rejected) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (mut ran_at, mut longest) = (std::time::Instant::now(), std::time::Duration::ZERO);
        for _ in 0..tasks {
            let (f, done, rejected) = (f.clone(), done.clone(), rejected.clone());
            crate::runtime::spawn(async move {
                let (path, method, ip) = (Arc::from("/"), Arc::from("GET"), Arc::from("127.0.0.1"));
                let r = f
                    .engine
                    .on_request_headers_with_modules(
                        &modules(),
                        &path,
                        &method,
                        vec![],
                        &ip,
                        true,
                        None,
                    )
                    .await;
                rejected.set(rejected.get() + usize::from(status(&r).is_some()));
                done.set(done.get() + 1);
            });
        }
        while done.get() < tasks {
            crate::runtime::sleep(std::time::Duration::from_millis(1)).await;
            let now = std::time::Instant::now();
            longest = longest.max(now - ran_at);
            ran_at = now;
        }
        (rejected.get(), longest)
    }

    /// `turns` 周する起動時のコールバック（800 万周で数 ms〜十数 ms。何度も譲る）
    #[cfg(not(target_os = "openbsd"))]
    fn busy_start(turns: u32) -> String {
        format!(
            "(local $i i32) (local.set $i (i32.const {turns})) \
             (loop $l (br_if $l (local.tee $i (i32.sub (local.get $i) (i32.const 1))))) \
             (i32.const 1)"
        )
    }

    /// B-1067: 1 つのワーカーに、インスタンスの枠より多い要求が同時に在り、枠を持つゲストが譲り合っているだけなら、枠を待つ
    /// 要求を断らない（ゲストの仕事の合計は、枠の空きをやり直す約 127 ms より長い）
    #[test]
    #[cfg(not(target_os = "openbsd"))]
    fn b1067_requests_wait_for_the_slots_of_yielding_guests() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        // 遅い機械でも、列で待つ時間の上限には掛からない
        let _wait =
            crate::wasm::resident_tests::ShortQueueWait::new(std::time::Duration::from_secs(300));
        let m = wat(&busy_start(8_000_000), "(i32.const 0)", "");
        for metering in [Metering::Fuel, Metering::Clock] {
            let f = build_metered(&m, None, false, (Some(metering), 1), |d| {
                d.pooling.total_memories = 4;
                d.max_execution_time_ms = 10_000;
            })
            .unwrap();
            let f = Arc::new(f);
            crate::runtime::block_on(async move {
                let (rejected, _) = rejected_of(&f, 64).await;
                let exhausted = crate::wasm::resident_tests::pool_exhausted();
                assert_eq!(
                    rejected, 0,
                    "{metering:?}: rejected; {exhausted} of them for want of a slot"
                );
            });
        }
    }

    /// B-1067: 2 つのワーカーが枠を取り合っても同じ（1 つのワーカーが枠を占めて、もう 1 つの要求が断られる事が無い）。
    ///
    /// 枠を占めたワーカーが 1 つ目を空けるまでは、もう 1 つのワーカーは約 127 ms しか待たない。ゲストの遅い OS（Pulley）では
    /// それに収まらないので、Linux だけで回す
    #[test]
    #[cfg(target_os = "linux")]
    fn b1067_workers_share_the_slots() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let m = wat(&busy_start(2_000_000), "(i32.const 0)", "");
        let f = build_metered(&m, None, false, (Some(Metering::Fuel), 2), |d| {
            d.pooling.total_memories = 4;
            d.max_execution_time_ms = 10_000;
        })
        .unwrap();
        let f = Arc::new(f);
        // 枠を持つワーカーのスレッドが止まると（混んだ機械では数秒も起きる）、もう 1 つのワーカーは約 127 ms であきらめる。
        // 断りは、どちらかのワーカーが `STALL` 以上走れなかった回だけ許して回し直す。止まりの無い回に断れば落ちる
        const STALL: std::time::Duration = std::time::Duration::from_millis(40);
        let mut stalled_rounds = Vec::new();
        for _ in 0..10 {
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let f = f.clone();
                    std::thread::spawn(move || {
                        let _wait = crate::wasm::resident_tests::ShortQueueWait::new(
                            std::time::Duration::from_secs(300),
                        );
                        crate::runtime::block_on(async move { rejected_of(&f, 128).await })
                    })
                })
                .collect();
            let ran: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            let rejected = [ran[0].0, ran[1].0];
            if rejected == [0, 0] {
                return;
            }
            let longest = ran[0].1.max(ran[1].1);
            assert!(
                longest >= STALL,
                "rejected {rejected:?} while the workers kept running (longest gap {longest:?})"
            );
            stalled_rounds.push((rejected, longest));
        }
        panic!("requests were rejected in every round: {stalled_rounds:?}");
    }
}

// B-408: 応答の段の context にも要求の疑似ヘッダ（`:path` 等）と応答の `:status` が見える。インラインの WAT で確かめる
mod b408_pseudo_header_phase_tests {
    use crate::wasm::{
        FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig, RequestInfo, WasmConfig,
    };
    use crate::wasm_plugin_config::{ModuleRef, WasmModules};
    use std::sync::Arc;

    /// 応答ヘッダの段で要求の `:path` を `x-path`、応答の `:status` を `x-status` として応答ヘッダへ足すモジュール
    const MODULE: &str = r#"(module
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (data (i32.const 0) ":path")
  (data (i32.const 16) "x-path")
  (data (i32.const 32) ":status")
  (data (i32.const 48) "x-status")
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (if (i32.eqz (call $get (i32.const 0) (i32.const 0) (i32.const 5) (i32.const 64) (i32.const 68)))
      (then (drop (call $add (i32.const 2) (i32.const 16) (i32.const 6)
        (i32.load (i32.const 64)) (i32.load (i32.const 68))))))
    (if (i32.eqz (call $get (i32.const 2) (i32.const 32) (i32.const 7) (i32.const 64) (i32.const 68)))
      (then (drop (call $add (i32.const 2) (i32.const 48) (i32.const 8)
        (i32.load (i32.const 64)) (i32.load (i32.const 68))))))
    (i32.const 0))
)"#;

    fn engine(dir: &std::path::Path, instance_reuse: bool) -> Arc<FilterEngine> {
        let path = dir.join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, MODULE).unwrap();
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_string_lossy().into_owned(),
                capabilities: ModuleCapabilities {
                    allow_request_headers_read: true,
                    allow_response_headers_read: true,
                    allow_response_headers_write: true,
                    ..Default::default()
                },
                instance_reuse,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).unwrap();
        engine.validate().unwrap();
        Arc::new(engine)
    }

    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn response_phase_sees_request_path_and_status() {
        let dir = std::env::temp_dir().join(format!("veil-b408-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for reuse in [false, true] {
            let engine = engine(&dir, reuse);
            let modules = WasmModules::for_request(
                Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
                    ModuleRef::from_name("m"),
                ])),
                crate::wasm::worker_engine(&engine),
            );
            modules.set_request_info(RequestInfo {
                authority: Arc::from("a.example"),
                scheme: "https",
                protocol: "HTTP/2",
                start: std::time::Instant::now(),
                conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                    "192.0.2.7:40000".parse().unwrap(),
                    None,
                    true,
                ))),
                attrs: crate::wasm::attr_group::ALL,
            });
            let r = futures::executor::block_on(engine.on_request_headers_with_modules_async(
                &modules,
                Arc::from("/p?q=1"),
                Arc::from("GET"),
                vec![],
                Arc::from("127.0.0.1"),
                true,
            ));
            assert!(matches!(r, FilterResult::Continue { .. }));
            let r = futures::executor::block_on(engine.on_response_headers_with_modules_async(
                &modules,
                200,
                vec![(b"x-u".to_vec(), b"1".to_vec())],
                true,
            ));
            let FilterResult::Continue { headers, .. } = r else {
                panic!("expected Continue (reuse={reuse})");
            };
            assert_eq!(
                headers,
                vec![
                    (b"x-u".to_vec(), b"1".to_vec()),
                    (b"x-path".to_vec(), b"/p?q=1".to_vec()),
                    (b"x-status".to_vec(), b"200".to_vec()),
                ],
                "reuse={reuse}"
            );
            futures::executor::block_on(crate::wasm::on_request_complete_async(&modules, 200));
        }
        // ワーカーのエンジンの写しはスレッドローカルの破棄の前に手放す
        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // B-501: 要求の並びのエンジンはワーカーの写し。同じエンジンなら同じ写しを返し（要求ごとに共有の `Arc` を
    // 複製しない）、設定のエンジンが変わったらアイドル点で古い写しを手放す（要求が持っている写しは生きたまま）
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn worker_engine_follows_the_configured_engine() {
        use std::rc::Rc;
        let dir = std::env::temp_dir().join(format!("veil-b501-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = engine(&dir, true);
        let b = engine(&dir, true);

        let a1 = crate::wasm::worker_engine(&a);
        let a2 = crate::wasm::worker_engine(&a);
        assert!(Rc::ptr_eq(&a1, &a2));
        assert!(Arc::ptr_eq(a1.engine(), &a));
        assert_eq!(
            Arc::strong_count(&a),
            2,
            "the worker copy holds the Arc once"
        );

        // 今のエンジンのままなら手放さない
        crate::wasm::release_stale_worker_engine(Some(&a));
        assert!(Rc::ptr_eq(&crate::wasm::worker_engine(&a), &a1));

        // 要求の並び: モジュールがあるときだけエンジンを持つ
        let modules = WasmModules::for_request(
            Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
                ModuleRef::from_name("m"),
            ])),
            Rc::clone(&a1),
        );
        assert!(modules.engine().is_some_and(|e| Arc::ptr_eq(e, &a)));
        let empty = WasmModules::for_request(
            Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![])),
            Rc::clone(&a1),
        );
        assert!(empty.engine().is_none());
        drop(empty);

        // 設定のエンジンが変わった: 写しを手放す。要求の並びと a1 はまだ持つ
        drop(a2);
        crate::wasm::release_stale_worker_engine(Some(&b));
        assert_eq!(Arc::strong_count(&a), 2);
        drop(modules);
        drop(a1);
        assert_eq!(Arc::strong_count(&a), 1, "the stale engine is released");

        // 新しいエンジンの写しを作る。エンジンの無い設定になったら手放す
        let b1 = crate::wasm::worker_engine(&b);
        assert!(Arc::ptr_eq(b1.engine(), &b));
        drop(b1);
        crate::wasm::release_stale_worker_engine(None);
        assert_eq!(Arc::strong_count(&b), 1);

        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// F-331: 要求ごとの状態の使い回しと、プールの新しい context の `proxy_on_context_create` から見える要求の行
mod f331_request_reuse_tests {
    use crate::wasm::{FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig, WasmConfig};
    use crate::wasm_plugin_config::{ModuleRef, WasmModules};
    use std::rc::Rc;
    use std::sync::Arc;

    /// `proxy_on_context_create`（http context）で `request.path`・`request.method` を読み、要求ヘッダの段でそれを
    /// 要求ヘッダ `x-path`・`x-method` として足すモジュール（読めなければ足さない）
    const MODULE: &str = r#"(module
  (import "env" "proxy_get_property" (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (global $path (mut i32) (i32.const 0))
  (global $path_len (mut i32) (i32.const -1))
  (global $method (mut i32) (i32.const 0))
  (global $method_len (mut i32) (i32.const -1))
  (data (i32.const 0) "request\00path")
  (data (i32.const 16) "request\00method")
  (data (i32.const 32) "x-path")
  (data (i32.const 48) "x-method")
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param $id i32) (param $parent i32)
    (if (i32.eqz (local.get $parent)) (then (return)))
    (global.set $path_len (i32.const -1))
    (global.set $method_len (i32.const -1))
    (if (i32.eqz (call $prop (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68)))
      (then
        (global.set $path (i32.load (i32.const 64)))
        (global.set $path_len (i32.load (i32.const 68)))))
    (if (i32.eqz (call $prop (i32.const 16) (i32.const 14) (i32.const 64) (i32.const 68)))
      (then
        (global.set $method (i32.load (i32.const 64)))
        (global.set $method_len (i32.load (i32.const 68))))))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (if (i32.ge_s (global.get $path_len) (i32.const 0))
      (then (drop (call $add (i32.const 0) (i32.const 32) (i32.const 6)
        (global.get $path) (global.get $path_len)))))
    (if (i32.ge_s (global.get $method_len) (i32.const 0))
      (then (drop (call $add (i32.const 0) (i32.const 48) (i32.const 8)
        (global.get $method) (global.get $method_len)))))
    (global.set $path_len (i32.const -1))
    (global.set $method_len (i32.const -1))
    (i32.const 0))
)"#;

    /// `proxy_get_property` を表のパス・最後の NUL・`.` で繋いだ形・長さ付きの形・許可の無いプロパティ・メモリの外の場所・
    /// アロケータの失敗で呼び、ケースごとに戻り値を要求ヘッダ `r<ケース>`（`A` + 戻り値の 1 バイト）に、成功なら値を
    /// `v<ケース>` に足すモジュール。アロケータは `$mode` が 1 ならメモリの終わりの 1 バイト前、2 なら 0、3 なら値
    /// （6 バイト）がメモリの終わりちょうどで終わる場所、4 ならその 1 バイト先、5 なら -1 を返す
    const PROPERTY_MODULE: &str = r#"(module
  (import "env" "proxy_get_property" (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (global $mode (mut i32) (i32.const 0))
  (data (i32.const 0) "request\00path")
  (data (i32.const 16) "request\00path\00")
  (data (i32.const 32) "request.path")
  (data (i32.const 48) "source\00address")
  (data (i32.const 80) "\02\00\00\00\07\00\00\00request\04\00\00\00path")
  (data (i32.const 128) "\00\00")
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.eq (global.get $mode) (i32.const 1)) (then (return (i32.const 65535))))
    (if (i32.eq (global.get $mode) (i32.const 2)) (then (return (i32.const 0))))
    (if (i32.eq (global.get $mode) (i32.const 3)) (then (return (i32.const 65530))))
    (if (i32.eq (global.get $mode) (i32.const 4)) (then (return (i32.const 65531))))
    (if (i32.eq (global.get $mode) (i32.const 5)) (then (return (i32.const -1))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func $report (param $c i32) (param $rc i32)
    (i32.store8 (i32.const 200) (i32.const 114))
    (i32.store8 (i32.const 201) (local.get $c))
    (i32.store8 (i32.const 202) (i32.add (i32.const 65) (local.get $rc)))
    (drop (call $add (i32.const 0) (i32.const 200) (i32.const 2) (i32.const 202) (i32.const 1))))
  (func $case (param $c i32) (param $path i32) (param $len i32) (param $ret i32) (param $size i32)
    (local $rc i32)
    (local.set $rc (call $prop (local.get $path) (local.get $len) (local.get $ret) (local.get $size)))
    (call $report (local.get $c) (local.get $rc))
    (if (i32.eqz (local.get $rc))
      (then
        (i32.store8 (i32.const 200) (i32.const 118))
        (drop (call $add (i32.const 0) (i32.const 200) (i32.const 2)
          (i32.load (local.get $ret)) (i32.load (local.get $size)))))))
  ;; 失敗する呼び出しがゲストのメモリを変えないこと: 値の行き先（アロケータの次の場所）と戻り値の場所（64..72）に
  ;; 印を置いて呼び、残っていれば `i<c>: 1`
  (func $intact (param $c i32) (param $path i32) (param $len i32) (param $ret i32) (param $size i32)
    (local $b i32)
    (local.set $b (global.get $bump))
    (i64.store (local.get $b) (i64.const 0x5a5a5a5a5a5a5a5a))
    (i64.store (i32.const 64) (i64.const 0x5a5a5a5a5a5a5a5a))
    (call $case (local.get $c) (local.get $path) (local.get $len) (local.get $ret) (local.get $size))
    (i32.store8 (i32.const 200) (i32.const 105))
    (i32.store8 (i32.const 201) (local.get $c))
    (i32.store8 (i32.const 202)
      (i32.add (i32.const 48)
        (i32.and (i64.eq (i64.load (local.get $b)) (i64.const 0x5a5a5a5a5a5a5a5a))
                 (i64.eq (i64.load (i32.const 64)) (i64.const 0x5a5a5a5a5a5a5a5a)))))
    (drop (call $add (i32.const 0) (i32.const 200) (i32.const 2) (i32.const 202) (i32.const 1))))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    ;; メモリの終わりちょうどで終わるパス（65524..65536 の "request\00path"）。戻り値の場所がメモリの終わりの場合（q）と
    ;; アロケータが終わりを返す場合（v）が上書きするので、要求ごとに書き直す
    (i64.store (i32.const 65524) (i64.const 0x0074736575716572))
    (i32.store (i32.const 65532) (i32.const 0x68746170))
    (call $case (i32.const 97) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    (call $case (i32.const 98) (i32.const 16) (i32.const 13) (i32.const 64) (i32.const 68))
    (call $case (i32.const 99) (i32.const 32) (i32.const 12) (i32.const 64) (i32.const 68))
    (call $case (i32.const 100) (i32.const 80) (i32.const 23) (i32.const 64) (i32.const 68))
    (call $case (i32.const 101) (i32.const 48) (i32.const 14) (i32.const 64) (i32.const 68))
    (call $intact (i32.const 102) (i32.const 0) (i32.const 12) (i32.const 65534) (i32.const 68))
    (call $intact (i32.const 103) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const -1))
    (call $case (i32.const 104) (i32.const 65530) (i32.const 12) (i32.const 64) (i32.const 68))
    (call $case (i32.const 105) (i32.const 128) (i32.const 2) (i32.const 64) (i32.const 68))
    ;; 長さ 0 のパス（先頭・メモリの終わりちょうど・その先）
    (call $case (i32.const 108) (i32.const 0) (i32.const 0) (i32.const 64) (i32.const 68))
    (call $case (i32.const 109) (i32.const 65536) (i32.const 0) (i32.const 64) (i32.const 68))
    (call $case (i32.const 110) (i32.const 65537) (i32.const 0) (i32.const 64) (i32.const 68))
    ;; メモリの終わりちょうど・1 バイト先: パス（o・p）と戻り値の場所（q・r）
    (call $case (i32.const 111) (i32.const 65524) (i32.const 12) (i32.const 64) (i32.const 68))
    (call $case (i32.const 112) (i32.const 65525) (i32.const 12) (i32.const 64) (i32.const 68))
    (call $case (i32.const 113) (i32.const 0) (i32.const 12) (i32.const 65532) (i32.const 68))
    (call $intact (i32.const 114) (i32.const 0) (i32.const 12) (i32.const 65533) (i32.const 68))
    ;; f・g と逆の側
    (call $intact (i32.const 115) (i32.const 0) (i32.const 12) (i32.const -1) (i32.const 68))
    (call $intact (i32.const 116) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 65534))
    ;; 戻り値の場所と長さの場所が同じ（どちらも書けるので OK。値は見ない）
    (call $report (i32.const 117)
      (call $prop (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 64)))
    ;; アロケータがメモリの外を返す場合（j・w・x）も、値の行き先と戻り値の場所に書かない
    (global.set $mode (i32.const 1))
    (call $intact (i32.const 106) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    (global.set $mode (i32.const 2))
    (call $case (i32.const 107) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    ;; アロケータの返す場所: 値がメモリの終わりちょうどで終わる・1 バイト先・-1
    (global.set $mode (i32.const 3))
    (call $case (i32.const 118) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    (global.set $mode (i32.const 4))
    (call $intact (i32.const 119) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    (global.set $mode (i32.const 5))
    (call $intact (i32.const 120) (i32.const 0) (i32.const 12) (i32.const 64) (i32.const 68))
    (global.set $mode (i32.const 0))
    (i32.const 0))
)"#;

    fn engine(dir: &std::path::Path, module: &str, instance_reuse: bool) -> Arc<FilterEngine> {
        let path = dir.join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, module).unwrap();
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_string_lossy().into_owned(),
                capabilities: ModuleCapabilities {
                    allow_request_headers_read: true,
                    allow_request_headers_write: true,
                    allowed_properties: vec!["request.*".to_string()],
                    ..Default::default()
                },
                instance_reuse,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).unwrap();
        engine.validate().unwrap();
        Arc::new(engine)
    }

    /// 1 つの要求を要求ヘッダの段まで通し、モジュールが足したヘッダを返す
    fn request(engine: &Arc<FilterEngine>, path: &str, method: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let modules = WasmModules::for_request(
            Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
                ModuleRef::from_name("m"),
            ])),
            crate::wasm::worker_engine(engine),
        );
        let r = futures::executor::block_on(engine.on_request_headers_with_modules_async(
            &modules,
            Arc::from(path),
            Arc::from(method),
            vec![],
            Arc::from("127.0.0.1"),
            true,
        ));
        futures::executor::block_on(crate::wasm::on_request_complete_async(&modules, 200));
        match r {
            FilterResult::Continue { headers, .. } => headers,
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
    }

    /// プールの新しい context（`proxy_on_context_create` を要求ヘッダの段と続けて呼ぶ）にも、使い回さないモジュールにも、
    /// その要求のメソッドとパスが見える（前の要求の値は見えない）
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn context_create_sees_the_request_line() {
        let dir = std::env::temp_dir().join(format!("veil-f331-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for reuse in [false, true] {
            let engine = engine(&dir, MODULE, reuse);
            for (path, method) in [("/p?q=1", "POST"), ("/second", "PUT"), ("/p?q=1", "GET")] {
                assert_eq!(
                    request(&engine, path, method),
                    vec![
                        (b"x-path".to_vec(), path.as_bytes().to_vec()),
                        (b"x-method".to_vec(), method.as_bytes().to_vec()),
                    ],
                    "reuse={reuse} {method} {path}"
                );
            }
            if reuse {
                assert_eq!(engine.pooled_instances("m"), 1);
            }
        }
        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 要求の並びの複製が残っているうちは要求ごとの状態を使い回さず、最後の複製を手放したときに空にして次の要求に使う
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn request_sessions_are_reused_after_the_last_clone() {
        let dir = std::env::temp_dir().join(format!("veil-f331r-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = engine(&dir, MODULE, true);
        let w = crate::wasm::worker_engine(&engine);
        crate::wasm::RequestSessions::release_free();
        let new = || {
            WasmModules::for_request(
                Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
                    ModuleRef::from_name("m"),
                ])),
                Rc::clone(&w),
            )
        };
        let modules = new();
        let first: *const crate::wasm::RequestSessions = modules.sessions().unwrap();
        modules.sessions().unwrap().set_logged();
        modules.sessions().unwrap().set_close_requested(true);
        modules
            .sessions()
            .unwrap()
            .set_request_line(&Arc::from("GET"), &Arc::from("/a"));
        let clone = modules.clone();
        drop(modules);
        // 複製がある: 状態はそのまま、次の要求は別の状態
        assert!(clone.sessions().unwrap().logged());
        let other = new();
        assert!(!std::ptr::eq(other.sessions().unwrap(), first));
        drop(other);
        drop(clone);
        // 最後の複製を手放した: 空にして使い回す（後に返したものから）
        let next = new();
        let s = next.sessions().unwrap();
        assert!(std::ptr::eq(s, first));
        // B-746: 前の要求の「応答の後に閉じる」求めが残らない
        assert!(!s.close_requested());
        assert!(!s.logged() && s.request_line().is_none() && s.request_info().is_none());
        assert_eq!(s.len(), 0);
        drop(next);
        // モジュールの無い並びは状態を持たない
        assert!(WasmModules::for_request(
            Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![])),
            Rc::clone(&w)
        )
        .sessions()
        .is_none());
        drop(w);
        crate::wasm::RequestSessions::release_free();
        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ログの段まで行かずに手放した要求（接続の切断等）の状態を使い回すときも、context を消す表へ積み、インスタンスの
    /// 次の利用で `proxy_on_delete` する（`RequestSessions` の `Drop` と同じ）
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn a_request_dropped_before_the_log_phase_is_deleted_on_the_next_use() {
        let dir = std::env::temp_dir().join(format!("veil-f331d-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = engine(&dir, MODULE, true);
        let w = crate::wasm::worker_engine(&engine);
        crate::wasm::RequestSessions::release_free();
        let new = || {
            WasmModules::for_request(
                Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
                    ModuleRef::from_name("m"),
                ])),
                Rc::clone(&w),
            )
        };
        let headers = |modules: &WasmModules, path: &str| match futures::executor::block_on(
            engine.on_request_headers_with_modules_async(
                modules,
                Arc::from(path),
                Arc::from("GET"),
                vec![],
                Arc::from("127.0.0.1"),
                true,
            ),
        ) {
            FilterResult::Continue { headers, .. } => headers,
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        };
        let modules = new();
        let first: *const crate::wasm::RequestSessions = modules.sessions().unwrap();
        headers(&modules, "/a");
        assert_eq!(modules.sessions().unwrap().len(), 1);
        assert_eq!(engine.pending_deletes("m"), 0);
        drop(modules);
        assert_eq!(engine.pending_deletes("m"), 1);
        // 次の要求は空にした同じ状態を使い、インスタンスを使うときに前の要求の context を消す
        let next = new();
        assert!(std::ptr::eq(next.sessions().unwrap(), first));
        assert_eq!(
            headers(&next, "/b"),
            vec![
                (b"x-path".to_vec(), b"/b".to_vec()),
                (b"x-method".to_vec(), b"GET".to_vec()),
            ]
        );
        assert_eq!(engine.pending_deletes("m"), 0);
        futures::executor::block_on(crate::wasm::on_request_complete_async(&next, 200));
        drop(next);
        assert_eq!(engine.pending_deletes("m"), 0);
        assert_eq!(engine.pooled_instances("m"), 1);
        drop(w);
        crate::wasm::RequestSessions::release_free();
        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `proxy_get_property` をホスト関数として呼ぶ: 表のパス（最後の NUL の有無）・`.` で繋いだ形・長さ付きの形は同じ値、
    /// 許可の無いプロパティは NOT_FOUND、パス・戻り値の場所・アロケータの返す場所がメモリの外なら INVALID_MEMORY_ACCESS
    /// （メモリの終わりちょうどまでは OK。失敗した呼び出しは値も場所も書かない）、読めないパス（長さ 0 を含む）は
    /// PARSE_FAILURE、アロケータが 0 を返したら INTERNAL_FAILURE（使い回すモジュールとそうでないもので同じ）
    #[test]
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn get_property_paths_permissions_and_bad_pointers() {
        use crate::wasm::constants::{
            PROXY_RESULT_INTERNAL_FAILURE as INTERNAL,
            PROXY_RESULT_INVALID_MEMORY_ACCESS as MEMORY, PROXY_RESULT_NOT_FOUND as NOT_FOUND,
            PROXY_RESULT_OK as OK, PROXY_RESULT_PARSE_FAILURE as PARSE,
        };
        let dir = std::env::temp_dir().join(format!("veil-f331p-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rc = |c: u8, code: i32| (vec![b'r', c], vec![b'A' + code as u8]);
        let value = |c: u8| (vec![b'v', c], b"/p?q=1".to_vec());
        // 失敗した呼び出しの後もゲストのメモリ（値の行き先・戻り値の場所）が変わっていない
        let intact = |c: u8| (vec![b'i', c], b"1".to_vec());
        let want = vec![
            rc(b'a', OK),
            value(b'a'),
            rc(b'b', OK),
            value(b'b'),
            rc(b'c', OK),
            value(b'c'),
            rc(b'd', OK),
            value(b'd'),
            rc(b'e', NOT_FOUND),
            rc(b'f', MEMORY),
            intact(b'f'),
            rc(b'g', MEMORY),
            intact(b'g'),
            rc(b'h', MEMORY),
            rc(b'i', PARSE),
            rc(b'l', PARSE),
            rc(b'm', PARSE),
            rc(b'n', MEMORY),
            rc(b'o', OK),
            value(b'o'),
            rc(b'p', MEMORY),
            rc(b'q', OK),
            value(b'q'),
            rc(b'r', MEMORY),
            intact(b'r'),
            rc(b's', MEMORY),
            intact(b's'),
            rc(b't', MEMORY),
            intact(b't'),
            rc(b'u', OK),
            rc(b'j', MEMORY),
            intact(b'j'),
            rc(b'k', INTERNAL),
            rc(b'v', OK),
            value(b'v'),
            rc(b'w', MEMORY),
            intact(b'w'),
            rc(b'x', MEMORY),
            intact(b'x'),
        ];
        for reuse in [false, true] {
            let engine = engine(&dir, PROPERTY_MODULE, reuse);
            for _ in 0..2 {
                assert_eq!(request(&engine, "/p?q=1", "GET"), want, "reuse={reuse}");
            }
        }
        crate::wasm::release_worker_engine();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// F-318: プールのインスタンスの context を空へ戻すと、要求の中身は作り直したときと同じ空になり、モジュールのもの
// （同じ `Arc`）は残る
mod f318_recycle_tests {
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::{HttpContext, RequestInfo};
    use crate::wasm::types::{
        HttpCallResponse, LocalResponse, Metric, MetricValue, PendingHttpCall,
    };
    use bytes::Bytes;
    use std::sync::Arc;

    #[test]
    fn recycle_clears_the_request_and_keeps_the_module() {
        let mut ctx = HttpContext::new(1, ModuleCapabilities::default());
        let name: Arc<str> = Arc::from("m");
        let root: Arc<str> = Arc::from("r");
        let conf: Arc<[u8]> = Arc::from(&b"{\"a\":1}"[..]);
        ctx.plugin_name = name.clone();
        ctx.plugin_root_id = Some(root.clone());
        ctx.plugin_configuration = conf.clone();
        let caps = ctx.capabilities.clone();
        let shared = ctx.shared_data.clone();
        let data = ctx.plugin_data.clone();
        let vm_conf = ctx.vm_configuration.clone();

        ctx.context_id = 7;
        ctx.root_context_id = 1;
        ctx.set_request(
            Arc::from("POST"),
            Arc::from("/p?q=1"),
            vec![(b"a".to_vec(), b"1".to_vec())],
            Arc::from("10.0.0.1"),
        );
        ctx.request_info = Some(RequestInfo {
            authority: Arc::from("h.example"),
            scheme: "https",
            protocol: "HTTP/2",
            start: std::time::Instant::now(),
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                "192.0.2.7:40000".parse().unwrap(),
                None,
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        });
        ctx.set_request_body(Bytes::from_static(b"body"), true);
        ctx.request_trailers = vec![(b"t".to_vec(), b"1".to_vec())];
        ctx.set_response(503, vec![(b"b".to_vec(), b"2".to_vec())]);
        ctx.set_response_body(Bytes::from_static(b"resp"), true);
        ctx.response_trailers = vec![(b"u".to_vec(), b"2".to_vec())];
        ctx.request_headers_modified = true;
        ctx.request_body_modified = true;
        ctx.response_headers_modified = true;
        ctx.response_body_modified = true;
        ctx.local_response = Some(LocalResponse {
            status_code: 403,
            headers: vec![],
            body: b"no".to_vec(),
            close: false,
        });
        ctx.downstream_data = crate::wasm::context::BodyBuffer::Owned(b"d".to_vec());
        ctx.downstream_data_modified = true;
        ctx.upstream_data = crate::wasm::context::BodyBuffer::Owned(b"u".to_vec());
        ctx.upstream_data_modified = true;
        ctx.close_requested = true;
        ctx.stream_resumed = true;
        ctx.current_http_call_token = Some(3);
        ctx.next_metric_id = 9;
        ctx.custom_properties.insert("k".into(), b"v".to_vec());
        ctx.tick_period_ms = 100;

        ctx.recycle();

        let fresh = HttpContext::new(1, ModuleCapabilities::default());
        assert_eq!(ctx.context_id, fresh.context_id);
        assert_eq!(ctx.root_context_id, fresh.root_context_id);
        assert!(ctx.request_headers.is_empty());
        assert!(ctx.request_body.is_empty());
        assert!(ctx.request_trailers.is_empty());
        assert_eq!(&*ctx.request_path, "");
        assert_eq!(&*ctx.request_method, "");
        assert_eq!(ctx.request_query, "");
        assert!(ctx.request_info.is_none());
        assert!(!ctx.request_body_complete);
        assert_eq!(ctx.response_status, 0);
        assert!(ctx.response_headers.is_empty());
        assert!(ctx.response_body.is_empty());
        assert!(ctx.response_trailers.is_empty());
        assert!(!ctx.response_body_complete);
        assert_eq!(&*ctx.client_ip, "");
        assert!(!ctx.request_headers_modified && !ctx.request_body_modified);
        assert!(!ctx.response_headers_modified && !ctx.response_body_modified);
        assert!(ctx.local_response.is_none());
        assert!(ctx.downstream_data.is_empty() && !ctx.downstream_data_modified);
        assert!(ctx.upstream_data.is_empty() && !ctx.upstream_data_modified);
        assert!(!ctx.close_requested && !ctx.stream_resumed);
        assert!(ctx.pending_http_calls.is_empty() && ctx.http_call_responses.is_empty());
        assert!(ctx.current_http_call_token.is_none());
        assert!(ctx.metrics.is_empty());
        assert_eq!(ctx.next_metric_id, fresh.next_metric_id);
        assert!(ctx.custom_properties.is_empty());
        assert_eq!(ctx.tick_period_ms, fresh.tick_period_ms);

        assert!(Arc::ptr_eq(&ctx.plugin_name, &name));
        assert!(ctx
            .plugin_root_id
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, &root)));
        assert!(Arc::ptr_eq(&ctx.plugin_configuration, &conf));
        assert!(Arc::ptr_eq(&ctx.vm_configuration, &vm_conf));
        assert!(Arc::ptr_eq(&ctx.plugin_data, &data));
        assert!(Arc::ptr_eq(&ctx.capabilities, &caps));
        assert!(Arc::ptr_eq(&ctx.shared_data, &shared));
    }

    /// F-330: 本文の段は上流へ送る要求ヘッダの表を写さずに見せ、ゲストが最初に書き換える前の表を上流へ送る
    #[test]
    fn body_phase_headers_are_copied_only_when_written() {
        let original = vec![
            (b"a".to_vec(), b"1".to_vec()),
            (b"b".to_vec(), b"2".to_vec()),
        ];
        let fresh = || HttpContext::new(1, ModuleCapabilities::default());
        // 書き換えなければ同じ表（写さない）
        let mut ctx = fresh();
        let h = original.clone();
        let ptr = h.as_ptr();
        ctx.enter_request_body(h, Bytes::from_static(b"x"));
        let up = ctx.take_upstream_request_headers().unwrap();
        assert_eq!((up.as_ptr(), &up), (ptr, &original));
        assert!(ctx.take_upstream_request_headers().is_none());
        // 足す・消す: 最初の書き換えの前の表（2 回目の書き換えでは取り直さない）
        let mut ctx = fresh();
        ctx.enter_request_body(original.clone(), Bytes::new());
        ctx.request_headers_mut()
            .push((b"c".to_vec(), b"3".to_vec()));
        ctx.request_headers_mut().retain(|(k, _)| k != b"a");
        assert_eq!(
            ctx.request_headers,
            vec![
                (b"b".to_vec(), b"2".to_vec()),
                (b"c".to_vec(), b"3".to_vec())
            ]
        );
        assert_eq!(ctx.take_upstream_request_headers(), Some(original.clone()));
        // 置き換える: 写さずに前の表
        let mut ctx = fresh();
        let h = original.clone();
        let ptr = h.as_ptr();
        ctx.enter_request_body(h, Bytes::new());
        ctx.replace_request_headers(vec![(b"z".to_vec(), b"9".to_vec())]);
        ctx.replace_request_headers(Vec::new());
        let up = ctx.take_upstream_request_headers().unwrap();
        assert_eq!((up.as_ptr(), &up), (ptr, &original));
        // 本文の段の外の書き換えは取っておかない（ヘッダの段の書き換えは上流へ届く）
        let mut ctx = fresh();
        ctx.request_headers = original.clone();
        ctx.request_headers_mut()
            .push((b"c".to_vec(), b"3".to_vec()));
        ctx.replace_request_headers(Vec::new());
        assert!(ctx.take_upstream_request_headers().is_none());
        // 段の片付けで消す
        for end in [HttpContext::enter_log, HttpContext::recycle] {
            let mut ctx = fresh();
            ctx.enter_request_body(original.clone(), Bytes::new());
            ctx.request_headers_mut().clear();
            end(&mut ctx);
            assert!(ctx.take_upstream_request_headers().is_none());
        }
    }

    /// 要求の段の値を持つ context（[`enter_log_and_enter_request_body_keep_only_the_request_line`]）
    fn with_request_values() -> HttpContext {
        let mut ctx = HttpContext::new(1, ModuleCapabilities::default());
        ctx.context_id = 7;
        ctx.root_context_id = 1;
        ctx.set_request(
            Arc::from("POST"),
            Arc::from("/p?q=1"),
            vec![(b"a".to_vec(), b"1".to_vec())],
            Arc::from("10.0.0.1"),
        );
        ctx.request_info = Some(RequestInfo {
            authority: Arc::from("h.example"),
            scheme: "https",
            protocol: "HTTP/2",
            start: std::time::Instant::now(),
            conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                "192.0.2.7:40000".parse().unwrap(),
                None,
                true,
            ))),
            attrs: crate::wasm::attr_group::ALL,
        });
        ctx.set_request_body(Bytes::from_static(b"body"), true);
        ctx.request_trailers = vec![(b"t".to_vec(), b"1".to_vec())];
        ctx.set_response(503, vec![(b"b".to_vec(), b"2".to_vec())]);
        ctx.request_headers_modified = true;
        ctx.local_response = Some(LocalResponse {
            status_code: 403,
            headers: vec![],
            body: b"no".to_vec(),
            close: false,
        });
        ctx.custom_properties.insert("k".into(), b"v".to_vec());
        ctx.next_metric_id = 9;
        ctx.set_response_body(Bytes::from_static(b"resp"), true);
        ctx.request_line_overridden = true;
        ctx.pending_http_calls.insert(
            3,
            PendingHttpCall {
                token: 3,
                upstream: "u".to_string(),
                timeout_ms: 10,
                headers: vec![],
                body: b"call".to_vec(),
                trailers: vec![],
            },
        );
        ctx.http_call_responses.insert(
            3,
            HttpCallResponse {
                status_code: 200,
                headers: vec![],
                body: b"answer".to_vec(),
                trailers: vec![],
            },
        );
        ctx.metrics.insert(
            8,
            Metric {
                name: "m".to_string(),
                metric_type: 0,
                value: MetricValue::Counter(1),
            },
        );
        ctx
    }

    /// F-331: ログの段・本文の段の context は、要求の段の値を消して要求の行（と本文の段はクライアントの IP）だけを残す
    /// （残すものは入れ替えずにそのまま）
    #[test]
    fn enter_log_and_enter_request_body_keep_only_the_request_line() {
        for body_phase in [false, true] {
            let mut ctx = with_request_values();
            let (path, method, ip) = (
                ctx.request_path.clone(),
                ctx.request_method.clone(),
                ctx.client_ip.clone(),
            );
            if body_phase {
                ctx.enter_request_body(
                    vec![(b"h".to_vec(), b"v".to_vec())],
                    Bytes::from_static(b"xy"),
                );
            } else {
                ctx.enter_log();
            }
            assert_eq!((ctx.context_id, ctx.root_context_id), (7, 1));
            assert!(Arc::ptr_eq(&ctx.request_path, &path));
            assert!(Arc::ptr_eq(&ctx.request_method, &method));
            assert_eq!(ctx.request_query, "q=1");
            assert_eq!(&*ctx.request_info.as_ref().unwrap().authority, "h.example");
            assert!(ctx.request_trailers.is_empty());
            assert_eq!(ctx.response_status, 0);
            assert!(ctx.response_headers.is_empty());
            assert!(!ctx.request_headers_modified);
            assert!(ctx.local_response.is_none());
            assert!(ctx.custom_properties.is_empty());
            assert_eq!(ctx.next_metric_id, 1);
            assert!(ctx.response_body.is_empty() && !ctx.response_body_complete);
            assert!(!ctx.request_line_overridden);
            assert!(ctx.pending_http_calls.is_empty() && ctx.http_call_responses.is_empty());
            assert!(ctx.metrics.is_empty());
            if body_phase {
                assert!(Arc::ptr_eq(&ctx.client_ip, &ip));
                assert_eq!(ctx.request_headers, vec![(b"h".to_vec(), b"v".to_vec())]);
                assert_eq!(ctx.request_body.as_slice(), b"xy");
                assert!(ctx.request_body_complete);
            } else {
                assert_eq!(&*ctx.client_ip, "");
                assert!(ctx.request_headers.is_empty());
                assert!(ctx.request_body.is_empty());
                assert!(!ctx.request_body_complete);
            }
            // 要求の終わりには要求の行も消す
            ctx.recycle();
            assert_eq!((ctx.context_id, ctx.root_context_id), (1, 0));
            assert_eq!(
                (&*ctx.request_path, &*ctx.request_method, &*ctx.client_ip),
                ("", "", "")
            );
            assert_eq!(ctx.request_query, "");
            assert!(ctx.request_info.is_none() && ctx.request_headers.is_empty());
        }
    }
}

// F-329: 1 モジュールの `instance_reuse` のルートは、要求ヘッダ・本文（全量が手元にあるとき）・ローカル応答のログと
// 削除の段を 1 回のファイバーの出入りで続けて呼ぶ。別に呼んでいたときと同じ結果になることをインラインの WAT で確かめる
mod f329_chained_request_tests {
    use crate::wasm::{
        BodyFilterResult, FailurePolicy, FilterEngine, FilterResult, ModuleCapabilities,
        ModuleConfig, RequestMeta, RequestSessions, WasmConfig,
    };
    use crate::wasm_plugin_config::ModuleRef;
    use std::sync::Arc;

    /// 段ごとの呼ばれた回数を数え、ローカル応答の本文に回数（context の作成・要求ヘッダ・要求本文・ログ・削除の各 1 桁）を
    /// 書くモジュール。要求ヘッダの段はヘッダの数で、要求本文の段は本文の長さで振る舞いを変える:
    ///
    /// - ヘッダ 1 つ: 403 を返す。3 つ: トラップ。4 つ: 403 を返し、続くログの段でトラップする。5 つ: 403 を返して
    ///   からトラップする（B-299）。6 つ: 403 を返し、続くログの段で 500 を返そうとする。7 つ: 403 を返し、続く削除の段で
    ///   トラップする。8 つ: Pause（本文を待つ）。9 つ: `request.path` を `/x` に書き換えて続ける。10 個: 403 を返し、
    ///   続くログの段が終わらない。11 個: `x-0` を `h` に置き換えて続ける。それ以外: 続ける
    /// - 本文 1 バイト: 413 を返す。2 バイト: Pause。3 バイト: トラップ。6 バイト: 要求ヘッダ `x-b` を足し、本文を `new`
    ///   にする。7 バイト: 413 を返してからトラップする（B-299）。8 バイト: 要求ヘッダ `x-0` を `r` に置き換える。
    ///   9 バイト: `x-0` を消す。10 バイト: 表を `x-s: 1` だけにする（`proxy_get_header_map_pairs` の大きさも見る）。
    ///   11 バイト: 何も変えずに、ヘッダの段で置き換えた `x-0: h` が見えるか（8〜11 バイトは、変えた表が本文の段の中で
    ///   見えれば本文を `seen`、見えなければ `miss` にする）。12 バイト: 終わらない。それ以外: 続ける
    const MODULE: &str = r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_buffer_bytes"
    (func $setbuf (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_set_property"
    (func $setprop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_replace_header_map_value"
    (func $replace (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_remove_header_map_value"
    (func $remove (param i32 i32 i32) (result i32)))
  (import "env" "proxy_set_header_map_pairs"
    (func $set_pairs (param i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_get_header_map_pairs"
    (func $pairs (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 64) "x-b")
  (data (i32.const 72) "1")
  (data (i32.const 80) "new")
  (data (i32.const 96) "request\00path")
  (data (i32.const 112) "/x")
  (data (i32.const 128) "\01\00\00\00\03\00\00\00\01\00\00\00x-s\001\00")
  (data (i32.const 160) "x-0")
  (data (i32.const 168) "r")
  (data (i32.const 176) "x-s")
  (data (i32.const 184) "seen")
  (data (i32.const 192) "miss")
  (data (i32.const 216) "h")
  (global $bump (mut i32) (i32.const 4096))
  (global $create (mut i32) (i32.const 0))
  (global $hdrs (mut i32) (i32.const 0))
  (global $body (mut i32) (i32.const 0))
  (global $log (mut i32) (i32.const 0))
  (global $del (mut i32) (i32.const 0))
  (global $trap_log (mut i32) (i32.const 0))
  (global $slr_log (mut i32) (i32.const 0))
  (global $trap_del (mut i32) (i32.const 0))
  (global $spin_log (mut i32) (i32.const 0))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; 要求ヘッダ（名前は $k から $kl バイト）の値が $want の 1 バイトか
  (func $value_is (param $k i32) (param $kl i32) (param $want i32) (result i32)
    (i32.store (i32.const 204) (i32.const 0))
    (if (call $get (i32.const 0) (local.get $k) (local.get $kl) (i32.const 200) (i32.const 204))
      (then (return (i32.const 0))))
    (i32.and (i32.eq (i32.load (i32.const 204)) (i32.const 1))
      (i32.eq (i32.load8_u (i32.load (i32.const 200))) (i32.load8_u (local.get $want)))))
  ;; 要求ヘッダが無いか
  (func $absent (param $k i32) (param $kl i32) (result i32)
    (i32.store (i32.const 204) (i32.const 0))
    (if (call $get (i32.const 0) (local.get $k) (local.get $kl) (i32.const 200) (i32.const 204))
      (then (return (i32.const 1))))
    (i32.eqz (i32.load (i32.const 204))))
  ;; 要求ヘッダの表を `proxy_get_header_map_pairs` で読んだ大きさ（読めなければ -1）
  (func $pairs_size (result i32)
    (i32.store (i32.const 212) (i32.const 0))
    (if (call $pairs (i32.const 0) (i32.const 208) (i32.const 212))
      (then (return (i32.const -1))))
    (i32.load (i32.const 212)))
  ;; 本文を `seen`（変えた表が見えた）か `miss` にする
  (func $mark (param $seen i32) (param $size i32)
    (drop (call $setbuf (i32.const 0) (i32.const 0) (local.get $size)
      (select (i32.const 184) (i32.const 192) (local.get $seen)) (i32.const 4))))
  (func $report (param $status i32)
    (i32.store8 (i32.const 0) (i32.add (i32.const 48) (global.get $create)))
    (i32.store8 (i32.const 1) (i32.add (i32.const 48) (global.get $hdrs)))
    (i32.store8 (i32.const 2) (i32.add (i32.const 48) (global.get $body)))
    (i32.store8 (i32.const 3) (i32.add (i32.const 48) (global.get $log)))
    (i32.store8 (i32.const 4) (i32.add (i32.const 48) (global.get $del)))
    (drop (call $slr (local.get $status) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 5)
      (i32.const 0) (i32.const 0) (i32.const 0))))
  (func (export "proxy_on_context_create") (param i32 i32)
    (global.set $create (i32.add (global.get $create) (i32.const 1))))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param $c i32) (param $n i32) (param $eos i32) (result i32)
    (global.set $hdrs (i32.add (global.get $hdrs) (i32.const 1)))
    (if (i32.eq (local.get $n) (i32.const 3)) (then unreachable))
    (if (i32.eq (local.get $n) (i32.const 4)) (then (global.set $trap_log (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 6)) (then (global.set $slr_log (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 7)) (then (global.set $trap_del (i32.const 1))))
    (if (i32.eq (local.get $n) (i32.const 10)) (then (global.set $spin_log (i32.const 1))))
    (if (i32.or (i32.or (i32.eq (local.get $n) (i32.const 1)) (i32.eq (local.get $n) (i32.const 4)))
          (i32.or (i32.eq (local.get $n) (i32.const 5))
            (i32.or (i32.eq (local.get $n) (i32.const 6))
              (i32.or (i32.eq (local.get $n) (i32.const 7)) (i32.eq (local.get $n) (i32.const 10))))))
      (then (call $report (i32.const 403))))
    (if (i32.eq (local.get $n) (i32.const 5)) (then unreachable))
    (if (i32.eq (local.get $n) (i32.const 9))
      (then (drop (call $setprop (i32.const 96) (i32.const 12) (i32.const 112) (i32.const 2)))))
    (if (i32.eq (local.get $n) (i32.const 11))
      (then (drop (call $replace (i32.const 0) (i32.const 160) (i32.const 3) (i32.const 216) (i32.const 1)))))
    (i32.eq (local.get $n) (i32.const 8)))
  (func (export "proxy_on_request_body") (param $c i32) (param $size i32) (param $eos i32) (result i32)
    (global.set $body (i32.add (global.get $body) (i32.const 1)))
    (if (i32.eq (local.get $size) (i32.const 3)) (then unreachable))
    (if (i32.eq (local.get $size) (i32.const 12)) (then (loop $spin (br $spin))))
    (if (i32.or (i32.eq (local.get $size) (i32.const 1)) (i32.eq (local.get $size) (i32.const 7)))
      (then (call $report (i32.const 413))))
    (if (i32.eq (local.get $size) (i32.const 7)) (then unreachable))
    (if (i32.eq (local.get $size) (i32.const 6))
      (then
        (drop (call $add (i32.const 0) (i32.const 64) (i32.const 3) (i32.const 72) (i32.const 1)))
        (drop (call $setbuf (i32.const 0) (i32.const 0) (local.get $size) (i32.const 80) (i32.const 3)))))
    (if (i32.eq (local.get $size) (i32.const 8))
      (then
        (drop (call $replace (i32.const 0) (i32.const 160) (i32.const 3) (i32.const 168) (i32.const 1)))
        (call $mark (call $value_is (i32.const 160) (i32.const 3) (i32.const 168)) (local.get $size))))
    (if (i32.eq (local.get $size) (i32.const 9))
      (then
        (drop (call $remove (i32.const 0) (i32.const 160) (i32.const 3)))
        (call $mark (call $absent (i32.const 160) (i32.const 3)) (local.get $size))))
    (if (i32.eq (local.get $size) (i32.const 10))
      (then
        (drop (call $set_pairs (i32.const 0) (i32.const 128) (i32.const 18)))
        (call $mark
          (i32.and
            (i32.and (call $value_is (i32.const 176) (i32.const 3) (i32.const 72))
              (call $absent (i32.const 160) (i32.const 3)))
            (i32.eq (call $pairs_size) (i32.const 18)))
          (local.get $size))))
    (if (i32.eq (local.get $size) (i32.const 11))
      (then (call $mark (call $value_is (i32.const 160) (i32.const 3) (i32.const 216)) (local.get $size))))
    (i32.eq (local.get $size) (i32.const 2)))
  (func (export "proxy_on_log") (param i32)
    (global.set $log (i32.add (global.get $log) (i32.const 1)))
    (if (global.get $slr_log) (then (global.set $slr_log (i32.const 0)) (call $report (i32.const 500))))
    (if (global.get $trap_log) (then (global.set $trap_log (i32.const 0)) unreachable))
    (if (global.get $spin_log) (then (loop $spin (br $spin)))))
  (func (export "proxy_on_delete") (param i32)
    (global.set $del (i32.add (global.get $del) (i32.const 1)))
    (if (global.get $trap_del) (then (global.set $trap_del (i32.const 0)) unreachable)))
)"#;

    struct Fixture {
        engine: FilterEngine,
        dir: std::path::PathBuf,
    }

    impl Drop for Fixture {
        // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `names` の数だけ同じモジュールを並べたエンジン
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn build(names: &[&str], reuse: bool, policy: Option<FailurePolicy>) -> Fixture {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "veil-f329-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, MODULE).unwrap();
        let modules = names
            .iter()
            .map(|n| ModuleConfig {
                name: n.to_string(),
                path: path.to_string_lossy().into_owned(),
                capabilities: ModuleCapabilities {
                    allow_send_local_response: true,
                    allow_request_headers_read: true,
                    allow_request_headers_write: true,
                    allow_request_body_read: true,
                    allow_request_body_write: true,
                    allow_property_write: true,
                    ..Default::default()
                },
                instance_reuse: reuse,
                failure_policy: policy,
                ..Default::default()
            })
            .collect();
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules,
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).unwrap();
        engine.validate().unwrap();
        Fixture { engine, dir }
    }

    fn refs(names: &[&str]) -> Vec<ModuleRef> {
        names.iter().map(|n| ModuleRef::from_name(n)).collect()
    }

    fn headers(n: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        (0..n)
            .map(|i| (format!("x-{i}").into_bytes(), b"v".to_vec()))
            .collect()
    }

    /// 本文の全量を持つ要求（ヘッダ `n_headers` 個）
    fn with_body(
        f: &Fixture,
        names: &[&str],
        n_headers: usize,
        body: &'static [u8],
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        futures::executor::block_on(f.engine.on_request_with_body(
            &refs(names),
            &Arc::from("/p"),
            &Arc::from("POST"),
            headers(n_headers),
            &Arc::from("127.0.0.1"),
            bytes::Bytes::from_static(body),
            sessions,
        ))
    }

    /// 応答の後の `on_log`（要求の並びが「ログ済み」なら何もしない）
    fn log(f: &Fixture, names: &[&str], sessions: &RequestSessions) {
        futures::executor::block_on(f.engine.on_log_with_modules(&refs(names), Some(sessions)));
    }

    /// 403 を返す要求で、その時点の回数（作成・ヘッダ・本文・ログ・削除）を読む。この要求のログと削除も済ませる
    fn counts(f: &Fixture) -> [u8; 5] {
        let s = RequestSessions::default();
        let r = with_body(f, &["m"], 1, b"xxxx", Some(&s));
        assert!(s.logged());
        log(f, &["m"], &s);
        match r {
            FilterResult::LocalResponse(resp) => {
                assert_eq!(resp.status_code, 403);
                let b: [u8; 5] = resp.body[..].try_into().unwrap();
                b.map(|c| c - b'0')
            }
            FilterResult::Continue { .. } => panic!("expected the 403 with the counts"),
        }
    }

    fn status(r: &FilterResult) -> Option<u16> {
        match r {
            FilterResult::LocalResponse(resp) => Some(resp.status_code),
            FilterResult::Continue { .. } => None,
        }
    }

    // 続く要求: ヘッダと本文の段を 1 回ずつ呼び、ヘッダと本文を返す。ログと削除は応答の後（今までと同じ）
    #[test]
    fn continued_request_runs_headers_and_body_once() {
        let f = build(&["m"], true, None);
        let base = counts(&f);
        let s = RequestSessions::default();
        match with_body(&f, &["m"], 2, b"hello", Some(&s)) {
            FilterResult::Continue { headers: h, body } => {
                assert_eq!(h, headers(2));
                assert_eq!(body.as_deref(), Some(&b"hello"[..]));
            }
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
        assert!(!s.logged());
        log(&f, &["m"], &s);
        let now = counts(&f);
        // 作成 +1（この要求）+1（`counts` の要求）、ヘッダ +2、本文 +1、ログ・削除 +1（この要求。`counts` の要求の分は
        // 次の `counts` で数える）
        assert_eq!(now[1] - base[1], 2);
        assert_eq!(now[2] - base[2], 1);
        assert_eq!(now[3] - base[3], 2, "{base:?} {now:?}");
        assert_eq!(now[4] - base[4], 2, "{base:?} {now:?}");
        assert_eq!(f.engine.pooled_instances("m"), 1);
    }

    // ローカル応答: ログと削除の段も続けて 1 回だけ呼ぶ（応答の後の `on_log` は何もしない）。本文の段は飛ばす
    #[test]
    fn local_response_is_logged_once_in_the_same_entry() {
        let f = build(&["m"], true, None);
        let base = counts(&f);
        let s = RequestSessions::default();
        let r = with_body(&f, &["m"], 1, b"hello", Some(&s));
        assert_eq!(status(&r), Some(403));
        assert!(s.logged());
        log(&f, &["m"], &s);
        log(&f, &["m"], &s);
        let now = counts(&f);
        assert_eq!(now[2], base[2], "the body phase is skipped");
        // この要求と前の `counts` の要求の 2 回（どちらも 1 回ずつ）
        assert_eq!(now[3] - base[3], 2, "{base:?} {now:?}");
        assert_eq!(now[4] - base[4], 2, "{base:?} {now:?}");

        // 本文の段のローカル応答も同じ
        let s = RequestSessions::default();
        let r = with_body(&f, &["m"], 2, b"x", Some(&s));
        assert_eq!(status(&r), Some(413));
        assert!(s.logged());
        log(&f, &["m"], &s);
        let after = counts(&f);
        assert_eq!(after[2] - now[2], 1);
        assert_eq!(after[3] - now[3], 2);
        assert_eq!(after[4] - now[4], 2);
    }

    // 本文の段の Pause（待つものが無い）とトラップは今までどおり `failure_policy` に従う。拒否の応答もローカル応答なので、
    // ログの段は返す前に済ませる（F-336。トラップしたインスタンスは捨てたので、その要求のログの段は呼ばない。F-425）
    #[test]
    fn body_phase_failures_follow_the_policy() {
        // Pause・トラップする本文
        const BODIES: [&[u8]; 2] = [b"xx", b"xxx"];
        let closed = build(&["m"], true, None);
        for body in BODIES {
            let s = RequestSessions::default();
            let r = with_body(&closed, &["m"], 2, body, Some(&s));
            assert_eq!(status(&r), Some(503), "{body:?}");
            assert!(s.logged());
            log(&closed, &["m"], &s);
        }
        let open = build(&["m"], true, Some(FailurePolicy::FailOpen));
        for body in BODIES {
            let s = RequestSessions::default();
            match with_body(&open, &["m"], 2, body, Some(&s)) {
                // 失敗したモジュールを飛ばし、元の本文で続く
                FilterResult::Continue { body: b, .. } => assert_eq!(b.as_deref(), Some(body)),
                FilterResult::LocalResponse(r) => panic!("fail_open: {}", r.status_code),
            }
            assert!(!s.logged());
            log(&open, &["m"], &s);
        }
        // ヘッダの段のトラップ
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&closed, &["m"], 3, b"xxxx", Some(&s))),
            Some(503)
        );
        assert!(s.logged());
    }

    // 本文の段で変えた本文は上流へ届き、本文の段で足したヘッダは今までどおり届かない（本文の段に見せるヘッダは写し）。
    // 段を別に呼ぶ経路（要求の並びが無い）と同じ
    #[test]
    fn body_phase_rewrites_the_body_but_not_the_upstream_headers() {
        let f = build(&["m"], true, None);
        let s = RequestSessions::default();
        for sessions in [Some(&s), None] {
            match with_body(&f, &["m"], 2, b"modify", sessions) {
                FilterResult::Continue { headers: h, body } => {
                    assert_eq!(h, headers(2));
                    assert_eq!(body.as_deref(), Some(&b"new"[..]));
                }
                FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
            }
        }
        assert!(!s.logged());
        log(&f, &["m"], &s);
    }

    // F-330: 本文の段でヘッダを置き換える・消す・表ごと置き換えると、本文の段の中では変えた表が見え（`get_header_map_value`・
    // `get_header_map_pairs`）、上流へはヘッダの段の後の表が届く（ヘッダの段の変更は届き、本文の段の変更は届かない）。続けて呼ぶ
    // 経路・段を別に呼ぶ経路（要求の並びあり・なし）で同じ
    #[test]
    fn body_phase_header_changes_are_seen_in_the_phase_but_not_upstream() {
        let f = build(&["m"], true, None);
        // ヘッダ 11 個: ヘッダの段が `x-0` を `h` に置き換える（置き換えたヘッダは表の終わりへ移る。今までと同じ）
        let mut upstream = headers(11);
        let mut replaced = upstream.remove(0);
        replaced.1 = b"h".to_vec();
        upstream.push(replaced);
        for body in [
            &b"replace!"[..],
            b"remove!!!",
            b"set pairs!",
            b"hdr visible",
        ] {
            let s = RequestSessions::default();
            for sessions in [Some(&s), None] {
                let what = format!(
                    "{:?} chained={}",
                    String::from_utf8_lossy(body),
                    sessions.is_some()
                );
                match with_body(&f, &["m"], 11, body, sessions) {
                    FilterResult::Continue {
                        headers: h,
                        body: b,
                    } => {
                        assert_eq!(h, upstream, "{what}");
                        assert_eq!(b.as_deref(), Some(&b"seen"[..]), "{what}");
                    }
                    FilterResult::LocalResponse(r) => {
                        panic!("{what}: unexpected {}", r.status_code)
                    }
                }
            }
            assert!(!s.logged());
            log(&f, &["m"], &s);

            // 段を別に呼ぶ（本文が後から届いた要求の経路）。本文の段にはヘッダの段の後の表を渡す（呼び出し元と同じ）
            let what = format!("{:?} separate", String::from_utf8_lossy(body));
            let s = RequestSessions::default();
            let (path, method, ip): (Arc<str>, Arc<str>, Arc<str>) =
                (Arc::from("/p"), Arc::from("POST"), Arc::from("127.0.0.1"));
            let h = match futures::executor::block_on(f.engine.on_request_headers_with_modules(
                &refs(&["m"]),
                &path,
                &method,
                headers(11),
                &ip,
                false,
                Some(&s),
            )) {
                FilterResult::Continue { headers, .. } => headers,
                FilterResult::LocalResponse(r) => panic!("{what}: unexpected {}", r.status_code),
            };
            assert_eq!(h, upstream, "{what}");
            let meta = RequestMeta {
                method: &method,
                path: &path,
                headers: &h,
                client_ip: &ip,
            };
            match futures::executor::block_on(f.engine.on_request_body_with_modules(
                &refs(&["m"]),
                bytes::Bytes::from_static(body),
                true,
                Some(&meta),
                Some(&s),
            )) {
                BodyFilterResult::Continue { body: b } => assert_eq!(&b[..], b"seen", "{what}"),
                BodyFilterResult::LocalResponse(r) => {
                    panic!("{what}: unexpected {}", r.status_code)
                }
            }
            assert!(!s.logged());
            log(&f, &["m"], &s);
        }
    }

    // B-299: ヘッダの段がローカル応答を決めてからトラップしたら、応答は返すがログの段は呼ばない（インスタンスは捨てた。
    // 要求を見ていない context で記録しない。F-425）
    #[test]
    fn local_response_before_a_trap_is_sent_without_the_log_phase() {
        let f = build(&["m"], true, None);
        let _ = counts(&f);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 5, b"xxxx", Some(&s))),
            Some(403)
        );
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 0);
        let now = counts(&f);
        assert_eq!((now[1], now[3], now[4]), (1, 0, 0), "{now:?}");
    }

    // ログの段のトラップ: 決まった応答は返し、インスタンスは捨てる（`on_failure` は呼ばない）
    #[test]
    fn log_trap_still_sends_the_local_response_and_discards_the_instance() {
        let f = build(&["m"], true, None);
        let _ = counts(&f);
        assert_eq!(f.engine.pooled_instances("m"), 1);
        let s = RequestSessions::default();
        let r = with_body(&f, &["m"], 4, b"xxxx", Some(&s));
        assert_eq!(status(&r), Some(403));
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 0);
        // 次の要求は新しいインスタンス（回数は 0 から）
        let now = counts(&f);
        assert_eq!((now[1], now[2], now[3]), (1, 0, 0), "{now:?}");
    }

    // 終わらない段は、続けて呼ぶ段の中でも `max_execution_time_ms`（既定 100 ms）で打ち切り、トラップと同じく扱う。
    // 打ち切るまでの間もゲストはワーカーへ譲るので、同じスレッドに並べた他の要求が先に終わる。上限は CPU 時間なので、
    // 実時間は見ない（並列の試験の負荷の下では数秒かかる）
    #[test]
    fn an_endless_phase_in_the_chain_is_cut_without_stalling_other_requests() {
        const SPIN: &[u8] = b"spin forever";
        // ログの段: 決まった応答は返し、インスタンスは捨てる
        let f = build(&["m"], true, None);
        let _ = counts(&f);
        let s = RequestSessions::default();
        let r = with_body(&f, &["m"], 10, b"xxxx", Some(&s));
        assert_eq!(status(&r), Some(403));
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 0);
        // 本文の段: `failure_policy` に従う
        let s = RequestSessions::default();
        assert_eq!(status(&with_body(&f, &["m"], 2, SPIN, Some(&s))), Some(503));
        assert!(s.logged());
        log(&f, &["m"], &s);
        let open = build(&["m"], true, Some(FailurePolicy::FailOpen));
        let s = RequestSessions::default();
        match with_body(&open, &["m"], 2, SPIN, Some(&s)) {
            FilterResult::Continue { body, .. } => assert_eq!(body.as_deref(), Some(SPIN)),
            FilterResult::LocalResponse(r) => panic!("fail_open: {}", r.status_code),
        }
        log(&open, &["m"], &s);

        // 同じスレッドで終わらない要求と並べた要求は、終わらない要求より先に終わる（同じモジュールの要求は、同じインスタンスを待つ。
        // `resident_tests`）
        let f = build(&["m", "n"], true, None);
        let (names, others) = (refs(&["m"]), refs(&["n"]));
        let (path, method, ip): (Arc<str>, Arc<str>, Arc<str>) =
            (Arc::from("/p"), Arc::from("POST"), Arc::from("127.0.0.1"));
        let (s1, s2) = (RequestSessions::default(), RequestSessions::default());
        let spin = f.engine.on_request_with_body(
            &names,
            &path,
            &method,
            headers(2),
            &ip,
            bytes::Bytes::from_static(SPIN),
            Some(&s1),
        );
        let other = f.engine.on_request_with_body(
            &others,
            &path,
            &method,
            headers(2),
            &ip,
            bytes::Bytes::from_static(b"hello"),
            Some(&s2),
        );
        futures::executor::block_on(async {
            let spin = std::pin::pin!(spin);
            let other = std::pin::pin!(other);
            match futures::future::select(spin, other).await {
                futures::future::Either::Right((r, spin)) => {
                    assert_eq!(status(&r), None, "the other request continues");
                    assert_eq!(status(&spin.await), Some(503));
                }
                futures::future::Either::Left((r, _)) => {
                    panic!("the endless request finished first: {:?}", status(&r))
                }
            }
        });
        log(&f, &["m"], &s1);
        log(&f, &["n"], &s2);
    }

    // 続けて呼ばない経路（2 つ以上のモジュール・使い回さないモジュール・要求の並びが無い）は今までどおり段ごとに呼ぶ。
    // ローカル応答のログの段も、要求の並びがあれば返す前に済ませる（F-336。要求の並びが無ければ呼ばない）
    #[test]
    fn other_routes_keep_separate_calls() {
        let two = build(&["m", "n"], true, None);
        let s = RequestSessions::default();
        match with_body(&two, &["m", "n"], 2, b"hello", Some(&s)) {
            FilterResult::Continue { body, .. } => assert_eq!(body.as_deref(), Some(&b"hello"[..])),
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&two, &["m", "n"], 1, b"hello", Some(&s))),
            Some(403)
        );
        assert!(s.logged());
        log(&two, &["m", "n"], &s);

        let fresh = build(&["m"], false, None);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&fresh, &["m"], 2, b"x", Some(&s))),
            Some(413)
        );
        assert!(s.logged());

        let reuse = build(&["m"], true, None);
        assert_eq!(status(&with_body(&reuse, &["m"], 2, b"x", None)), Some(413));
        match with_body(&reuse, &["m"], 2, b"hello", None) {
            FilterResult::Continue { body, .. } => assert_eq!(body.as_deref(), Some(&b"hello"[..])),
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
    }

    // B-504: ログの段は 1 要求に 1 回。同じ要求でまた `on_log` を呼んでも `proxy_on_log` を 2 回呼ばない（呼ぶ箇所が
    // 増えたので、2 回呼ぶ経路を作っても context を作り直して呼ばない）
    #[test]
    fn the_log_phase_runs_once_per_request() {
        let f = build(&["m"], true, None);
        let before = counts(&f);
        let s = RequestSessions::default();
        let r = futures::executor::block_on(f.engine.on_request_headers_with_modules(
            &refs(&["m"]),
            &Arc::from("/p"),
            &Arc::from("GET"),
            headers(2),
            &Arc::from("127.0.0.1"),
            true,
            Some(&s),
        ));
        assert_eq!(status(&r), None);
        assert!(!s.logged());
        log(&f, &["m"], &s);
        assert!(s.logged());
        log(&f, &["m"], &s);
        let after = counts(&f);
        // この要求（作成・ヘッダ・ログ・削除が 1 回ずつ）と、回数を読む要求の分（`before` の要求のログ・削除、`after` の
        // 要求の作成・ヘッダ）
        let d: Vec<u8> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
        assert_eq!(d, [2, 2, 0, 2, 2]);
    }

    fn continued_body(r: FilterResult) -> Option<bytes::Bytes> {
        match r {
            FilterResult::Continue { body, .. } => body,
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
    }

    // ログの段の `proxy_send_local_response` は送る応答を変えない（別に呼んでいたときは応答を書いた後で、捨てられていた）
    #[test]
    fn log_phase_cannot_change_the_local_response() {
        let f = build(&["m"], true, None);
        let s = RequestSessions::default();
        let r = with_body(&f, &["m"], 6, b"xxxx", Some(&s));
        assert_eq!(status(&r), Some(403));
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 1);
    }

    // 削除の段のトラップ: 決まった応答は返し、インスタンスは捨てる。`on_failure` は呼ばない（`fail_reload` でも作り直さない）
    #[test]
    fn delete_trap_still_sends_the_local_response_and_discards_the_instance() {
        let f = build(&["m"], true, Some(FailurePolicy::FailReload));
        let _ = counts(&f);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 7, b"xxxx", Some(&s))),
            Some(403)
        );
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 0);
        assert_eq!(f.engine.pool_generation("m"), 0);
    }

    // B-299 の本文の段: 本文の段がローカル応答を決めてからトラップしたら、応答は返し、ログの段は呼ばない（ヘッダの段と
    // 同じ。F-425）
    #[test]
    fn body_phase_local_response_before_a_trap_is_sent_without_the_log_phase() {
        let f = build(&["m"], true, None);
        let _ = counts(&f);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 2, b"xxxxxxx", Some(&s))),
            Some(413)
        );
        assert!(s.logged());
        assert_eq!(f.engine.pooled_instances("m"), 0);
        log(&f, &["m"], &s);
        let now = counts(&f);
        assert_eq!(now[3], 0, "{now:?}");
    }

    // `fail_reload`: 要求の段（ヘッダ・本文）の失敗はインスタンスを作り直す。ログ・削除の段の失敗は作り直さない（`on_failure`
    // を呼ばない。今までと同じ）
    #[test]
    fn fail_reload_reloads_on_request_phase_failures_only() {
        let f = build(&["m"], true, Some(FailurePolicy::FailReload));
        let generation = |f: &Fixture| f.engine.pool_generation("m");
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 3, b"xxxx", Some(&s))),
            Some(503)
        );
        assert_eq!(generation(&f), 1);
        log(&f, &["m"], &s);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 2, b"xxx", Some(&s))),
            Some(503)
        );
        assert_eq!(generation(&f), 2);
        log(&f, &["m"], &s);
        let s = RequestSessions::default();
        assert_eq!(
            status(&with_body(&f, &["m"], 4, b"xxxx", Some(&s))),
            Some(403)
        );
        assert!(s.logged());
        assert_eq!(generation(&f), 2);
    }

    // `fail_open` でヘッダの段がトラップしたら、そのモジュールの残りの段（本文・ログ）を飛ばして要求は続く（F-425。ヘッダの段を
    // 終えていない context で本文の段を呼ばない）
    #[test]
    fn fail_open_header_trap_skips_the_remaining_phases() {
        let f = build(&["m"], true, Some(FailurePolicy::FailOpen));
        let s = RequestSessions::default();
        let body = continued_body(with_body(&f, &["m"], 3, b"hello", Some(&s)));
        assert_eq!(body.as_deref(), Some(&b"hello"[..]));
        assert!(!s.logged());
        log(&f, &["m"], &s);
        assert_eq!(f.engine.pooled_instances("m"), 0);
        let now = counts(&f);
        assert_eq!((now[1], now[2], now[3], now[4]), (1, 0, 0, 0), "{now:?}");
    }

    // ヘッダの段が本文を待つ Pause を返したら、本文の段を続けて呼ぶ（別に呼んでいたときも本文の段へ進んだ）
    #[test]
    fn header_pause_waiting_for_the_body_continues_to_the_body_phase() {
        let f = build(&["m"], true, None);
        let base = counts(&f);
        let s = RequestSessions::default();
        let body = continued_body(with_body(&f, &["m"], 8, b"hello", Some(&s)));
        assert_eq!(body.as_deref(), Some(&b"hello"[..]));
        log(&f, &["m"], &s);
        let now = counts(&f);
        assert_eq!(now[2] - base[2], 1, "{base:?} {now:?}");
        assert_eq!(f.engine.pooled_instances("m"), 1);
    }

    // ゲストが `request.path` を書き換えたら続けて呼ばず、本文の段は別に呼ぶ（その段の要求の行は元に戻る。今までと同じ）
    #[test]
    fn request_line_override_falls_back_to_separate_calls() {
        let f = build(&["m"], true, None);
        let base = counts(&f);
        let s = RequestSessions::default();
        let body = continued_body(with_body(&f, &["m"], 9, b"hello", Some(&s)));
        assert_eq!(body.as_deref(), Some(&b"hello"[..]));
        assert!(!s.logged());
        log(&f, &["m"], &s);
        let now = counts(&f);
        assert_eq!(now[2] - base[2], 1, "{base:?} {now:?}");
        assert_eq!(now[3] - base[3], 2, "{base:?} {now:?}");
        assert_eq!(f.engine.pooled_instances("m"), 1);
    }
}

// F-336: ログの段（`proxy_on_log`）から見える応答の値
mod f336_on_log_tests {
    use crate::wasm::{
        FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig, RequestInfo, WasmConfig,
    };
    use crate::wasm_plugin_config::{ModuleRef, WasmModules};
    use std::sync::Arc;

    /// ログの段で `response.code`・応答ヘッダの `:status` と `x-l`・応答ヘッダの表へ `x-w` を足した結果・`source.address`
    /// を共有データの `rec` に書き（`code|status|x-l|書き込みの結果|address`。`response.code` が無ければ `--------`）、
    /// `n`（4 バイトの LE）に呼ばれた回数を数えるモジュール。要求のパス（`/<ルート 1 文字>/<タグ>`。自己完結型 E2E でも
    /// 使う）の 4〜5 バイト目で振る舞いを変える:
    ///
    /// - `du`（`/<r>/dump/<key>`）: 共有データの `<key>` を本文にして 200 を返す（ログの段は記録しない）
    /// - `lh`: 要求ヘッダの段で 403（`x-l: h`）を返す。`lt`: 同じく 403（`x-l: t`）を返し、ログの段は記録した後に
    ///   トラップする。`ls`: 同じく 403（`x-l: s`）を返し、ログの段は記録した後に終わらない
    /// - `lb`: 要求本文の段で 413（`x-l: b`）を返す。`lr`: 応答ヘッダの段で 451（`x-l: r`）を返す。`lp`: 応答本文の段で
    ///   502（`x-l: p`）を返す（その段から見える `response.code`・`source.address` を共有データの `bod` に書く）
    /// - 要求のトレーラの段（パスは見えない）は 431（`x-l: q`）を返す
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
  (data (i32.const 128) "bod")
  (global $bump (mut i32) (i32.const 4096))
  (global $pos (mut i32) (i32.const 1024))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (if (i32.gt_u (i32.add (global.get $bump) (local.get $n)) (i32.const 65536))
      (then (global.set $bump (i32.const 4096))))
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; 要求のパスの 4〜5 バイト目（`/u/lh` は "lh"）。短ければ 0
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
  ;; `/<r>/dump/<key>`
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
  ;; `response.code`（8 バイト。無ければ `--------`）と区切りを書き足す
  (func $append_code
    (if (i32.eqz (call $prop (i32.const 16) (i32.const 13) (i32.const 200) (i32.const 204)))
      (then (call $append (i32.load (i32.const 200)) (i32.load (i32.const 204))))
      (else (call $append (i32.const 80) (i32.const 8))))
    (call $sep))
  ;; `source.address` を書き足す（無ければ何も書かない）
  (func $append_source
    (if (i32.eqz (call $prop (i32.const 48) (i32.const 14) (i32.const 200) (i32.const 204)))
      (then (call $append (i32.load (i32.const 200)) (i32.load (i32.const 204))))))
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
    (if (i32.eq (local.get $t) (i32.const 0x736c))
      (then (call $local (i32.const 403) (i32.const 0x73)) (return (i32.const 1))))
    (i32.const 0))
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
      (then
        ;; 応答本文の段から見える `response.code`・`source.address` を `bod` に書く
        (global.set $pos (i32.const 1024))
        (call $append_code)
        (call $append_source)
        (drop (call $sset (i32.const 128) (i32.const 3) (i32.const 1024)
          (i32.sub (global.get $pos) (i32.const 1024)) (i32.const 0)))
        (call $local (i32.const 502) (i32.const 0x70))
        (return (i32.const 1))))
    (i32.const 0))
  (func (export "proxy_on_request_trailers") (param i32 i32) (result i32)
    (call $local (i32.const 431) (i32.const 0x71))
    (i32.const 1))
  (func (export "proxy_on_log") (param i32)
    (local $t i32)
    (local.set $t (call $tag))
    (if (i32.eq (local.get $t) (i32.const 0x7564)) (then (return)))
    (global.set $pos (i32.const 1024))
    (call $append_code)
    (call $append_header (i32.const 32) (i32.const 7))
    (call $sep)
    (call $append_header (i32.const 40) (i32.const 3))
    (call $sep)
    (i32.store8 (global.get $pos)
      (i32.add (i32.const 48)
        (call $add (i32.const 2) (i32.const 72) (i32.const 3) (i32.const 76) (i32.const 1))))
    (global.set $pos (i32.add (global.get $pos) (i32.const 1)))
    (call $sep)
    (call $append_source)
    (drop (call $sset (i32.const 64) (i32.const 3) (i32.const 1024)
      (i32.sub (global.get $pos) (i32.const 1024)) (i32.const 0)))
    ;; 回数
    (i32.store (i32.const 220) (i32.const 0))
    (if (i32.eqz (call $sget (i32.const 68) (i32.const 1) (i32.const 208) (i32.const 212) (i32.const 216)))
      (then (i32.store (i32.const 220) (i32.load (i32.load (i32.const 208))))))
    (i32.store (i32.const 220) (i32.add (i32.load (i32.const 220)) (i32.const 1)))
    (drop (call $sset (i32.const 68) (i32.const 1) (i32.const 220) (i32.const 4) (i32.const 0)))
    (if (i32.eq (local.get $t) (i32.const 0x746c)) (then unreachable))
    (if (i32.eq (local.get $t) (i32.const 0x736c)) (then (loop $spin (br $spin)))))
)"#;

    /// ログの段が書いた記録
    struct Record {
        /// `response.code`（無ければ `None`）
        code: Option<u64>,
        status: Vec<u8>,
        /// 応答ヘッダの `x-l`
        header: Vec<u8>,
        /// ログの段で応答ヘッダの表へ書いた結果（Proxy-Wasm の状態）
        write: u8,
        /// `source.address`
        source: Vec<u8>,
    }

    /// `response.code`（8 バイト。無ければ `--------`）と、`|` で区切った残り
    fn split_code(v: &[u8]) -> (Option<u64>, &[u8]) {
        let (code, rest) = v.split_at(8);
        let code = (code != b"--------").then(|| u64::from_le_bytes(code.try_into().unwrap()));
        (code, &rest[1..])
    }

    fn parse(v: &[u8]) -> Record {
        let (code, rest) = split_code(v);
        let mut parts = rest.split(|&b| b == b'|');
        let mut next = || parts.next().unwrap_or_default().to_vec();
        let (status, header, write, source) = (next(), next(), next(), next());
        Record {
            code,
            status,
            header,
            write: write[0] - b'0',
            source,
        }
    }

    /// 要求の属性の接続の相手（[`Fixture::request`]・要求の属性。B-562: `source.address` は `ip:port`）
    const CLIENT: &[u8] = b"192.0.2.7:40000";

    /// ローカル応答のステータスとヘッダ
    fn local(r: &FilterResult) -> Option<(u16, &[(Vec<u8>, Vec<u8>)])> {
        match r {
            FilterResult::LocalResponse(resp) => Some((resp.status_code, &resp.headers[..])),
            FilterResult::Continue { .. } => None,
        }
    }

    fn x_l(v: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![(b"x-l".to_vec(), vec![v])]
    }

    struct Fixture {
        engine: Arc<FilterEngine>,
        names: Vec<String>,
        dir: std::path::PathBuf,
    }

    impl Drop for Fixture {
        // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            // ワーカーのエンジンの写しはスレッドローカルの破棄の前に手放す
            crate::wasm::release_worker_engine();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `count` 個のモジュール（共有データはモジュールの名前ごとなので、試験ごとに名前を変える）
    // 理由付き allow: 試験の準備・後片付け（同期の FS。データプレーン外）
    #[allow(clippy::disallowed_methods)]
    fn build(test: &str, count: usize, reuse: bool) -> Fixture {
        let dir = std::env::temp_dir().join(format!("veil-f336-{}-{test}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, MODULE).unwrap();
        let names: Vec<String> = (0..count).map(|i| format!("f336-{test}-{i}")).collect();
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: names
                .iter()
                .map(|n| ModuleConfig {
                    name: n.clone(),
                    path: path.to_string_lossy().into_owned(),
                    capabilities: ModuleCapabilities {
                        allow_send_local_response: true,
                        allow_shared_data: true,
                        allow_request_headers_read: true,
                        allow_request_body_read: true,
                        allow_response_headers_read: true,
                        allow_response_headers_write: true,
                        allow_response_body_read: true,
                        allowed_properties: vec!["*".to_string()],
                        ..Default::default()
                    },
                    instance_reuse: reuse,
                    ..Default::default()
                })
                .collect(),
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).unwrap();
        engine.validate().unwrap();
        Fixture {
            engine: Arc::new(engine),
            names,
            dir,
        }
    }

    impl Fixture {
        /// 1 つの要求の並び（プロトコルの経路と同じく要求の属性を置く）
        fn modules(&self) -> WasmModules {
            let refs = self.names.iter().map(|n| ModuleRef::from_name(n)).collect();
            let m = WasmModules::for_request(
                Arc::new(crate::wasm_plugin_config::ModuleList::new(refs)),
                crate::wasm::worker_engine(&self.engine),
            );
            m.set_request_info(RequestInfo {
                authority: Arc::from("a.example"),
                scheme: "https",
                protocol: "HTTP/2",
                start: std::time::Instant::now(),
                conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                    "192.0.2.7:40000".parse().unwrap(),
                    None,
                    true,
                ))),
                attrs: crate::wasm::attr_group::ALL,
            });
            m
        }

        /// 要求ヘッダの段（本文があれば続けて本文の段）
        fn request(
            &self,
            m: &WasmModules,
            path: &str,
            body: Option<&'static [u8]>,
        ) -> FilterResult {
            let (path, method, ip) = (Arc::from(path), Arc::from("POST"), Arc::from("192.0.2.7"));
            let headers = vec![(b"x-a".to_vec(), b"1".to_vec())];
            futures::executor::block_on(async {
                match body {
                    Some(b) => {
                        self.engine
                            .on_request_with_body_async(
                                m,
                                path,
                                method,
                                headers,
                                ip,
                                bytes::Bytes::from_static(b),
                            )
                            .await
                    }
                    None => {
                        self.engine
                            .on_request_headers_with_modules_async(
                                m, path, method, headers, ip, true,
                            )
                            .await
                    }
                }
            })
        }

        fn response(&self, m: &WasmModules, status: u16) -> FilterResult {
            futures::executor::block_on(self.engine.on_response_headers_with_modules_async(
                m,
                status,
                vec![(b"x-u".to_vec(), b"1".to_vec())],
                true,
            ))
        }

        /// 要求の終わり（プロトコルが送ったステータス。0 は分からない）
        fn complete(&self, m: &WasmModules, status: u16) {
            futures::executor::block_on(crate::wasm::on_request_complete_async(m, status));
        }

        /// モジュール `i` のログの段の記録と回数
        fn record(&self, i: usize) -> (Option<Record>, u32) {
            let data = crate::wasm::shared_data::for_module(&self.names[i]);
            let rec = data.get("rec").map(|(v, _)| parse(&v));
            let n = data
                .get("n")
                .map_or(0, |(v, _)| u32::from_le_bytes(v[..4].try_into().unwrap()));
            (rec, n)
        }
    }

    fn status(r: &FilterResult) -> Option<u16> {
        match r {
            FilterResult::LocalResponse(resp) => Some(resp.status_code),
            FilterResult::Continue { .. } => None,
        }
    }

    // 応答のステータスはプロトコルが送った値（0 なら応答ヘッダの段の値）。応答の無い要求は `response.code` が無く、
    // `:status` も見えない
    #[test]
    fn on_log_sees_the_status_that_was_sent() {
        for (i, reuse) in [false, true].into_iter().enumerate() {
            let f = build(&format!("sent{i}"), 1, reuse);
            let cases: [(Option<u16>, u16, Option<u64>); 4] = [
                (Some(201), 0, Some(201)),
                (Some(200), 503, Some(503)),
                (None, 404, Some(404)),
                (None, 0, None),
            ];
            for (n, (upstream, sent, want)) in cases.into_iter().enumerate() {
                let m = f.modules();
                assert_eq!(status(&f.request(&m, "/u/p", None)), None);
                if let Some(s) = upstream {
                    assert_eq!(status(&f.response(&m, s)), None);
                }
                f.complete(&m, sent);
                let (rec, count) = f.record(0);
                let rec = rec.unwrap();
                assert_eq!(rec.code, want, "reuse={reuse} {upstream:?} {sent}");
                let shown = want.map(|c| c.to_string().into_bytes()).unwrap_or_default();
                assert_eq!(rec.status, shown, "reuse={reuse} {upstream:?} {sent}");
                // プロキシした応答のヘッダは見せない。ログの段の表は書けない。クライアントのアドレスは見える
                assert_eq!(rec.header, b"");
                assert_eq!(rec.write, crate::wasm::PROXY_RESULT_BAD_ARGUMENT as u8);
                assert_eq!(rec.source, CLIENT);
                assert_eq!(count as usize, n + 1, "on_log runs once per request");
            }
        }
    }

    // ローカル応答の要求は、どの経路（1 回の出入り・段ごと・2 つのモジュール）・どの段でも、返す前にログの段を済ませる。
    // ログの段からはその応答のステータスとヘッダが読め（書けない）、返す応答は元のまま
    #[test]
    fn on_log_sees_the_local_response_before_it_is_returned() {
        for (i, (count, reuse)) in [(1, true), (1, false), (2, true)].into_iter().enumerate() {
            let f = build(&format!("local{i}"), count, reuse);
            for (n, (path, body, want, v)) in [
                ("/u/lh", None, 403, b'h'),
                ("/u/lb", Some(&b"xx"[..]), 413, b'b'),
                ("/u/lr", None, 451, b'r'),
            ]
            .into_iter()
            .enumerate()
            {
                let m = f.modules();
                let mut r = f.request(&m, path, body);
                if path == "/u/lr" {
                    assert_eq!(status(&r), None);
                    r = f.response(&m, 200);
                }
                let what = format!("{path} count={count} reuse={reuse}");
                assert_eq!(local(&r), Some((want, &x_l(v)[..])), "{what}");
                assert!(m.sessions().unwrap().logged(), "{what}");
                let (rec, logged) = f.record(0);
                let rec = rec.unwrap();
                assert_eq!(rec.code, Some(u64::from(want)), "{what}");
                assert_eq!(rec.status, want.to_string().into_bytes(), "{what}");
                assert_eq!(rec.header, [v], "{what}");
                assert_eq!(
                    rec.write,
                    crate::wasm::PROXY_RESULT_BAD_ARGUMENT as u8,
                    "{what}"
                );
                assert_eq!(rec.source, CLIENT, "{what}");
                // プロトコルの後の呼び出しは何もしない（B-504）
                f.complete(&m, want);
                assert_eq!(f.record(0).1 as usize, n + 1, "{what}");
                assert_eq!(logged as usize, n + 1, "{what}");
            }
        }
    }

    // 段を別に呼ぶ経路（プロトコルの本文の段・トレーラの段）のローカル応答も、返す前にログの段を済ませる
    #[test]
    fn separate_body_and_trailer_phases_log_the_local_response() {
        for (i, (count, reuse)) in [(1, true), (1, false), (2, true)].into_iter().enumerate() {
            let f = build(&format!("phases{i}"), count, reuse);
            let what = format!("count={count} reuse={reuse}");
            let body = || bytes::Bytes::from_static(b"xx");
            // 要求本文の段
            let m = f.modules();
            assert_eq!(status(&f.request(&m, "/u/lb", None)), None);
            let r = futures::executor::block_on(f.engine.on_request_body_with_modules_async(
                &m,
                body(),
                true,
            ));
            assert!(
                matches!(&r, crate::wasm::BodyFilterResult::LocalResponse(l) if l.status_code == 413 && l.headers == x_l(b'b')),
                "{what}"
            );
            assert!(m.sessions().unwrap().logged(), "{what}");
            assert_eq!(f.record(0).0.unwrap().header, b"b", "{what}");
            // 応答本文の段
            let m = f.modules();
            assert_eq!(status(&f.request(&m, "/u/lp", None)), None);
            assert_eq!(status(&f.response(&m, 200)), None);
            let r = futures::executor::block_on(f.engine.on_response_body_with_modules_async(
                &m,
                body(),
                true,
            ));
            assert!(
                matches!(&r, crate::wasm::BodyFilterResult::LocalResponse(l) if l.status_code == 502 && l.headers == x_l(b'p')),
                "{what}"
            );
            assert!(m.sessions().unwrap().logged(), "{what}");
            let rec = f.record(0).0.unwrap();
            assert_eq!(
                (rec.code, &rec.header[..]),
                (Some(502), &b"p"[..]),
                "{what}"
            );
            // 応答本文の段からも応答のステータス（応答ヘッダの段の値）とクライアントのアドレスが見える。2 つのモジュールの
            // 並びは後ろのモジュールが先に呼ばれてローカル応答を返す
            let data = crate::wasm::shared_data::for_module(&f.names[count - 1]);
            let bod = data.get("bod").unwrap().0;
            assert_eq!(split_code(&bod), (Some(200), CLIENT), "{what}");
            // 要求のトレーラの段
            let m = f.modules();
            assert_eq!(status(&f.request(&m, "/u/p", None)), None);
            let r = futures::executor::block_on(f.engine.on_request_trailers_with_modules(
                &m,
                vec![(b"t".to_vec(), b"1".to_vec())],
                m.sessions(),
            ));
            assert_eq!(local(&r), Some((431, &x_l(b'q')[..])), "{what}");
            assert!(m.sessions().unwrap().logged(), "{what}");
            let rec = f.record(0).0.unwrap();
            assert_eq!(
                (rec.code, &rec.header[..]),
                (Some(431), &b"q"[..]),
                "{what}"
            );
            assert_eq!(f.record(0).1, 3, "{what}");
        }
    }

    // ログの段がトラップしても、終わらずに打ち切られても、貸したヘッダは戻る（返す応答は元のまま）
    #[test]
    fn local_response_headers_come_back_after_a_failed_log_phase() {
        for (i, (count, reuse)) in [(1, true), (1, false), (2, true)].into_iter().enumerate() {
            let f = build(&format!("fail{i}"), count, reuse);
            for (path, v) in [("/u/lt", b't'), ("/u/ls", b's')] {
                let what = format!("{path} count={count} reuse={reuse}");
                let m = f.modules();
                let r = f.request(&m, path, None);
                assert_eq!(local(&r), Some((403, &x_l(v)[..])), "{what}");
                assert!(m.sessions().unwrap().logged(), "{what}");
                // ログの段はトラップする前に記録した
                assert_eq!(f.record(0).0.unwrap().header, [v], "{what}");
            }
            // 次の要求も今までどおり（トラップしたインスタンスは捨てた）
            let m = f.modules();
            assert_eq!(status(&f.request(&m, "/u/p", None)), None);
            f.complete(&m, 200);
            assert_eq!(f.record(0).0.unwrap().code, Some(200));
        }
    }

    // 要求の並びの無い呼び出し（メッシュ）は今までどおり: ローカル応答を返す前にログの段を呼ばない
    #[test]
    fn calls_without_request_sessions_do_not_log_the_local_response() {
        let f = build("shared", 1, true);
        let m = WasmModules::shared(Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
            ModuleRef::from_name(&f.names[0]),
        ])));
        let r = futures::executor::block_on(f.engine.on_request_headers_with_modules_async(
            &m,
            Arc::from("/u/lh"),
            Arc::from("GET"),
            vec![],
            Arc::from("192.0.2.7"),
            true,
        ));
        assert_eq!(local(&r), Some((403, &x_l(b'h')[..])));
        let (rec, n) = f.record(0);
        assert!(rec.is_none() && n == 0);
    }
}

// B-746: フィルタが転送する要求・応答のヘッダの表に書いた枠付け・接続のヘッダは、段の出口で元の行に戻す
mod b746_framing_tests {
    use crate::wasm::context::{is_framing_name, FramingWrite, HttpContext};
    use crate::wasm::{
        FailurePolicy, FilterEngine, FilterResult, ModuleCapabilities, ModuleConfig,
        RequestSessions, WasmConfig,
    };
    use crate::wasm_plugin_config::ModuleRef;
    use std::sync::Arc;

    type Rows = Vec<(Vec<u8>, Vec<u8>)>;

    fn rows(r: &[(&str, &str)]) -> Rows {
        r.iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect()
    }

    fn with_request(r: &[(&str, &str)]) -> HttpContext {
        let mut ctx = HttpContext::new(1, ModuleCapabilities::default());
        ctx.set_request(
            Arc::from("POST"),
            Arc::from("/"),
            rows(r),
            Arc::from("127.0.0.1"),
        );
        ctx
    }

    /// 対象の名前は 8 つだけ（大文字小文字を区別しない）
    #[test]
    fn framing_names() {
        for n in [
            "content-length",
            "Transfer-Encoding",
            "CONNECTION",
            "keep-alive",
            "Proxy-Connection",
            "upgrade",
            "Trailer",
            "TE",
        ] {
            assert!(is_framing_name(n.as_bytes()), "{n}");
        }
        for n in [
            "",
            "x-",
            "x-trace",
            "user-agent",
            "content-type",
            "x-content-len0",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-forwarded-proto1",
            "content-lengths",
        ] {
            assert!(!is_framing_name(n.as_bytes()), "{n}");
        }
    }

    /// 要求: 触れなければ表をそのまま（写さずに）返す。触れたら段の中の書き込みは表に見え、取り出すと元の行だけに戻る
    /// （何度書いても控えは最初の 1 回。ほかのヘッダの書き込みは残る）
    #[test]
    fn request_rows_are_put_back() {
        let mut ctx = with_request(&[("a", "1"), ("content-length", "5")]);
        let ptr = ctx.request_headers.as_ptr();
        let out = ctx.take_request_headers();
        assert_eq!(out.as_ptr(), ptr);

        let mut ctx = with_request(&[("Content-Length", "5"), ("a", "1"), ("te", "trailers")]);
        ctx.note_request_framing();
        ctx.request_headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case(b"content-length"));
        ctx.request_headers.extend(rows(&[
            ("content-length", "999"),
            ("transfer-encoding", "chunked"),
            ("connection", "x-ok"),
            ("x-ok", "1"),
        ]));
        // Pause の後の再開・トラップの前後など、同じ段の続く書き込みは控えを取り直さない
        ctx.note_request_framing();
        ctx.request_headers
            .push((b"trailer".to_vec(), b"x".to_vec()));
        assert!(ctx
            .request_headers
            .contains(&(b"content-length".to_vec(), b"999".to_vec())));
        let mut out = ctx.take_request_headers();
        out.sort();
        assert_eq!(
            out,
            rows(&[
                ("Content-Length", "5"),
                ("a", "1"),
                ("te", "trailers"),
                ("x-ok", "1")
            ])
        );
        // 取り出したら控えは残らない
        ctx.request_headers = rows(&[("b", "2")]);
        assert_eq!(ctx.take_request_headers(), rows(&[("b", "2")]));
    }

    /// 要求の `upgrade`: 消したら消したまま、替えた・足した値は元の行（無ければ無し）に戻る
    #[test]
    fn a_removed_upgrade_stays_removed() {
        let ws = [("connection", "Upgrade"), ("upgrade", "websocket")];
        let after = |change: &dyn Fn(&mut Rows), from: &[(&str, &str)]| {
            let mut ctx = with_request(from);
            ctx.note_request_framing();
            change(&mut ctx.request_headers);
            ctx.take_request_headers()
        };
        let del = |t: &mut Rows| t.retain(|(k, _)| k != b"upgrade");
        assert_eq!(after(&del, &ws), rows(&[("connection", "Upgrade")]));
        let set = |t: &mut Rows| {
            t.retain(|(k, _)| k != b"upgrade");
            t.push((b"Upgrade".to_vec(), b"h2c".to_vec()));
        };
        assert_eq!(after(&set, &ws), rows(&ws));
        assert_eq!(after(&set, &[("a", "1")]), rows(&[("a", "1")]));
        // `upgrade` のほかの行を触っただけなら、`te` も元のまま
        let te = [("te", "gzip"), ("upgrade", "websocket")];
        assert_eq!(after(&del, &te), rows(&te[..1]));
        // `connection` だけを消しても元に戻る（アップグレードは止まらない）
        let conn = |t: &mut Rows| t.retain(|(k, _)| k != b"connection");
        let mut out = after(&conn, &ws);
        out.sort();
        assert_eq!(out, rows(&ws));
    }

    /// 要求の `te`: 値が `trailers` ちょうどなら 1 行だけ届き（gRPC の要求に直すフィルタ）、消したら消したまま。ほかの値は
    /// 元の行（無ければ無し）に戻る
    #[test]
    fn only_te_trailers_is_delivered() {
        let te = |from: &[(&str, &str)], new: &[&str]| {
            let mut ctx = with_request(from);
            ctx.note_request_framing();
            ctx.request_headers
                .retain(|(k, _)| !k.eq_ignore_ascii_case(b"te"));
            for v in new {
                ctx.request_headers
                    .push((b"TE".to_vec(), v.as_bytes().to_vec()));
            }
            ctx.take_request_headers()
        };
        let trailers = rows(&[("te", "trailers")]);
        assert_eq!(te(&[], &["trailers"]), trailers);
        assert_eq!(te(&[], &["Trailers", "trailers"]), trailers);
        assert_eq!(te(&[("te", "gzip")], &["trailers"]), trailers);
        for v in [
            &["gzip"][..],
            &["trailers, deflate"],
            &["trailers;q=1"],
            &["trailers", "gzip"],
            &[""],
        ] {
            assert_eq!(te(&[], v), rows(&[]), "{v:?}");
            assert_eq!(te(&[("te", "trailers")], v), trailers, "{v:?}");
        }
        assert_eq!(
            te(&[("te", "trailers"), ("a", "1")], &[]),
            rows(&[("a", "1")])
        );
    }

    /// ホスト関数（`proxy_*_header_map_*`）を要求・応答の表に直に呼ぶ
    struct Host {
        store: wasmtime::Store<crate::wasm::HostState>,
        instance: wasmtime::Instance,
    }

    impl Host {
        /// 治具は実行時に読む（コンテナのビルドの文脈には `tests/` が無い）。無ければ `None`
        // 理由付き allow: テストのフィクスチャ読み込み（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        fn new(request: Rows, response: Rows) -> Option<Self> {
            const FIXTURE: &str = "tests/fixtures/wasm/abi_harness.wat";
            let wat = std::fs::read_to_string(FIXTURE).ok()?;
            let engine = crate::wasm::build_conformance_test_engine().unwrap();
            let linker = crate::wasm::build_conformance_test_linker(&engine).unwrap();
            let module = wasmtime::Module::new(&engine, &wat).unwrap();
            let caps = ModuleCapabilities {
                allow_request_headers_read: true,
                allow_request_headers_write: true,
                allow_response_headers_read: true,
                allow_response_headers_write: true,
                ..Default::default()
            };
            let mut ctx = HttpContext::new(1, caps);
            ctx.set_request(Arc::from("GET"), Arc::from("/"), request, Arc::from(""));
            ctx.set_response(200, response);
            let mut store = wasmtime::Store::new(&engine, crate::wasm::HostState::new(ctx));
            let instance =
                futures::executor::block_on(linker.instantiate_async(&mut store, &module)).unwrap();
            Some(Host { store, instance })
        }

        fn ctx(&mut self) -> &mut HttpContext {
            &mut self.store.data_mut().http_ctx
        }

        /// `func` を呼ぶ。`args` は表の種類の後の引数で、バイト列はメモリに置いてポインタと長さにする
        fn call(&mut self, func: &str, map: i32, args: &[&[u8]]) -> i32 {
            let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
            let mut params = vec![wasmtime::Val::I32(map)];
            let mut at = 0x2000usize;
            for a in args {
                memory.write(&mut self.store, at, a).unwrap();
                params.push(wasmtime::Val::I32(at as i32));
                params.push(wasmtime::Val::I32(a.len() as i32));
                at += 0x1000;
            }
            let f = self.instance.get_func(&mut self.store, func).unwrap();
            let mut out = [wasmtime::Val::I32(-1)];
            futures::executor::block_on(f.call_async(&mut self.store, &params, &mut out)).unwrap();
            out[0].unwrap_i32()
        }

        fn set_pairs(&mut self, map: i32, r: &Rows) -> i32 {
            let raw = crate::wasm::host::abi::serialize_headers(r);
            self.call("test_proxy_set_header_map_pairs", map, &[&raw])
        }
    }

    /// 表の全部を読んで 1 つだけ変えて戻す往復（SDK の `set_http_request_headers`・`set_http_response_headers`）は、枠付けの
    /// 行を変えていなければ控えを取らない（要求ごとの確保を足さない）。変えた往復は控えを取り、元の行に戻る
    #[test]
    fn a_round_trip_saves_nothing_unless_framing_rows_change() {
        use crate::wasm::{HTTP_REQUEST_HEADERS, HTTP_RESPONSE_HEADERS};
        let from = rows(&[("content-length", "5"), ("a", "1"), ("connection", "close")]);
        for map in [HTTP_REQUEST_HEADERS, HTTP_RESPONSE_HEADERS] {
            let Some(mut h) = Host::new(from.clone(), from.clone()) else {
                eprintln!("wasm fixture missing; skipping");
                return;
            };
            let take = |h: &mut Host| {
                let s = RequestSessions::default();
                let t = if map == HTTP_REQUEST_HEADERS {
                    h.ctx().take_request_headers()
                } else {
                    h.ctx().take_response_headers(Some(&s))
                };
                (t, s.close_requested())
            };
            let mut same = from.clone();
            same.insert(1, (b"x-ok".to_vec(), b"1".to_vec()));
            assert_eq!(h.set_pairs(map, &same), 0);
            assert!(!h.ctx().has_saved_framing(), "map {map}");
            assert_eq!(take(&mut h), (same.clone(), false), "map {map}");

            let Some(mut h) = Host::new(from.clone(), from.clone()) else {
                eprintln!("wasm fixture missing; skipping");
                return;
            };
            same[0].1 = b"9".to_vec();
            assert_eq!(h.set_pairs(map, &same), 0);
            assert!(h.ctx().has_saved_framing(), "map {map}");
            let (mut got, close) = take(&mut h);
            got.sort();
            let mut want = from.clone();
            want.push((b"x-ok".to_vec(), b"1".to_vec()));
            want.sort();
            assert_eq!((got, close), (want, false), "map {map}");
        }
    }

    /// 消す操作は、その名前の行が表にあるときだけ控える（`te`・`connection` をいつも消すフィルタで、要求ごとの確保を足さない）。
    /// 表にある行を消せば今までどおり控えて元の行に戻り、フィルタが足した `connection: close` を消せば閉じる求めも消える
    #[test]
    fn removing_an_absent_framing_header_saves_nothing() {
        use crate::wasm::{HTTP_REQUEST_HEADERS, HTTP_RESPONSE_HEADERS};
        const REMOVE: &str = "test_proxy_remove_header_map_value";
        const ADD: &str = "test_proxy_add_header_map_value";
        let from = rows(&[("Content-Length", "5"), ("a", "1")]);
        for map in [HTTP_REQUEST_HEADERS, HTTP_RESPONSE_HEADERS] {
            let Some(mut h) = Host::new(from.clone(), from.clone()) else {
                eprintln!("wasm fixture missing; skipping");
                return;
            };
            for name in [&b"te"[..], b"connection", b"upgrade", b"transfer-encoding"] {
                assert_eq!(h.call(REMOVE, map, &[name]), 0);
                assert!(!h.ctx().has_saved_framing(), "map {map}: {name:?}");
            }
            assert_eq!(h.call(REMOVE, map, &[b"content-length"]), 0);
            assert!(h.ctx().has_saved_framing(), "map {map}");
            let s = RequestSessions::default();
            let mut got = if map == HTTP_REQUEST_HEADERS {
                assert_eq!(h.ctx().request_headers, from[1..]);
                h.ctx().take_request_headers()
            } else {
                assert_eq!(h.ctx().response_headers, from[1..]);
                h.ctx().take_response_headers(Some(&s))
            };
            got.sort();
            assert_eq!(got, from, "map {map}");
        }
        let Some(mut h) = Host::new(vec![], from.clone()) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let map = HTTP_RESPONSE_HEADERS;
        assert_eq!(h.call(ADD, map, &[b"connection", b"close"]), 0);
        assert_eq!(h.call(REMOVE, map, &[b"connection"]), 0);
        let s = RequestSessions::default();
        h.ctx().take_response_headers(Some(&s));
        assert!(!s.close_requested());
    }

    /// 受けた値に制御文字があっても（HTTP/2 の上流の応答の値は CR・LF・NUL だけを断つ）、読んだとおりに戻す往復は通る。
    /// 新しく持ち込む値・ほかの名前へ写した値・足す行は断り、表は変わらない
    #[test]
    fn a_received_value_with_a_control_character_can_be_written_back() {
        use crate::wasm::{HTTP_RESPONSE_HEADERS, PROXY_RESULT_BAD_ARGUMENT};
        const REPLACE: &str = "test_proxy_replace_header_map_value";
        const ADD: &str = "test_proxy_add_header_map_value";
        let from = rows(&[("x-up", "a\x01b"), ("a", "1"), ("x-nl", "a\nb")]);
        let map = HTTP_RESPONSE_HEADERS;
        let Some(mut h) = Host::new(vec![], from.clone()) else {
            eprintln!("wasm fixture missing; skipping");
            return;
        };
        let mut back = from[..2].to_vec();
        back.push((b"x-ok".to_vec(), b"1".to_vec()));
        for bad in [
            rows(&[("x-up", "a\x02b")]),
            rows(&[("x-new", "a\x01b")]),
            // 改行はもう表にあっても断る
            from.clone(),
        ] {
            assert_eq!(h.set_pairs(map, &bad), PROXY_RESULT_BAD_ARGUMENT, "{bad:?}");
            assert_eq!(h.ctx().response_headers, from);
        }
        assert_eq!(h.call(REPLACE, map, &[b"x-up", b"a\x01b"]), 0);
        assert_eq!(
            h.call(REPLACE, map, &[b"a", b"a\x01b"]),
            PROXY_RESULT_BAD_ARGUMENT
        );
        assert_eq!(
            h.call(ADD, map, &[b"x-up", b"a\x01b"]),
            PROXY_RESULT_BAD_ARGUMENT
        );
        assert_eq!(h.set_pairs(map, &back), 0);
        assert_eq!(h.ctx().response_headers, back);
    }

    /// 応答: 元の行に戻し、フィルタが書いた `connection: close` だけを閉じる求めとして要求の並びに置く
    #[test]
    fn response_rows_are_put_back_and_close_is_noted() {
        let run = |from: &[(&str, &str)], f: &dyn Fn(&mut HttpContext)| {
            let mut ctx = HttpContext::new(1, ModuleCapabilities::default());
            ctx.set_response(200, rows(from));
            f(&mut ctx);
            let s = RequestSessions::default();
            let out = ctx.take_response_headers(Some(&s));
            (out, s.close_requested())
        };
        let from = [("content-length", "5"), ("connection", "close")];
        let write = |ctx: &mut HttpContext, k: &str, w: FramingWrite<'_>| {
            ctx.note_response_framing(k.as_bytes(), w);
            if !matches!(w, FramingWrite::Add(_)) {
                ctx.response_headers.retain(|(n, _)| n != k.as_bytes());
            }
            if let FramingWrite::Add(v) | FramingWrite::Replace(v) = w {
                ctx.response_headers
                    .push((k.as_bytes().to_vec(), v.to_vec()));
            }
        };
        // 上流の `connection: close` は求めではない
        assert_eq!(run(&from, &|_| {}), (rows(&from), false));
        assert_eq!(
            run(&from, &|c| write(
                c,
                "content-length",
                FramingWrite::Replace(b"9")
            )),
            (rows(&from), false)
        );
        let close = |ops: &[FramingWrite<'static>]| {
            let ops = ops.to_vec();
            run(&[("content-length", "5")], &move |c| {
                for &w in &ops {
                    write(c, "connection", w);
                }
            })
        };
        for (ops, want) in [
            (&[FramingWrite::Add(b"x-a, Close")][..], true),
            (&[FramingWrite::Add(b"keep-alive")], false),
            (&[FramingWrite::Replace(b"close")], true),
            (
                &[FramingWrite::Add(b"close"), FramingWrite::Add(b"x-a")],
                true,
            ),
            (
                &[FramingWrite::Add(b"close"), FramingWrite::Replace(b"x-a")],
                false,
            ),
            (&[FramingWrite::Add(b"close"), FramingWrite::Remove], false),
        ] {
            assert_eq!(close(ops), (rows(&[("content-length", "5")]), want));
        }
        // 表の置き換え: 読んだ組の往復（上流の `close` がそのまま並ぶ）は求めにせず、足した `close` は求め
        let pairs = |from: &[(&str, &str)], new: &[(&str, &str)]| {
            let new = rows(new);
            run(from, &move |c| {
                c.note_response_framing_table(&new);
                c.response_headers = new.clone();
            })
        };
        assert_eq!(pairs(&from, &from), (rows(&from), false));
        assert_eq!(
            pairs(
                &from[..1],
                &[("connection", "close"), ("content-length", "1")]
            ),
            (rows(&from[..1]), true)
        );
        assert_eq!(pairs(&from, &[]), (rows(&from), false));
    }

    /// 使い回す context に、前の要求の行の控えが残らない（context を空へ戻す・要求か応答の表を置き直す・段を移る、の
    /// どれでも捨てる）
    #[test]
    fn saved_rows_do_not_outlive_the_request() {
        let touched = || {
            let mut ctx = with_request(&[("content-length", "111")]);
            ctx.note_request_framing();
            ctx.note_response_framing(b"connection", FramingWrite::Add(b"close"));
            ctx
        };
        let resets: [(&str, fn(&mut HttpContext)); 4] = [
            ("recycle", HttpContext::recycle),
            ("log", HttpContext::enter_log),
            ("set_request", |c| {
                c.set_request(Arc::from("GET"), Arc::from("/"), vec![], Arc::from(""))
            }),
            ("set_response", |c| c.set_response(200, vec![])),
        ];
        for (name, reset) in resets {
            let mut ctx = touched();
            reset(&mut ctx);
            ctx.request_headers = rows(&[("content-length", "7")]);
            ctx.note_request_framing();
            assert_eq!(
                ctx.take_request_headers(),
                rows(&[("content-length", "7")]),
                "{name}"
            );
            let mut ctx = touched();
            reset(&mut ctx);
            ctx.response_headers = rows(&[("x", "1")]);
            let s = RequestSessions::default();
            assert_eq!(
                ctx.take_response_headers(Some(&s)),
                rows(&[("x", "1")]),
                "{name}"
            );
            assert!(!s.close_requested(), "{name}");
        }
    }

    struct Fixture {
        engine: FilterEngine,
        dir: std::path::PathBuf,
    }

    impl Drop for Fixture {
        // 理由付き allow: テストのフィクスチャの片付け（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 要求ヘッダ・要求本文の段の本体（WAT）が `headers`・`body` のモジュール 1 つのエンジン。`(call $len)` は要求ヘッダの
    /// `content-length` を `9` に替える
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn build(headers: &str, body: &str, reuse: bool, policy: FailurePolicy) -> Fixture {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "veil-b746-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.wat");
        let wat = format!(
            r#"(module
  (import "env" "proxy_replace_header_map_value"
    (func $rep (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "content-length")
  (data (i32.const 16) "9")
  (func $len (drop (call $rep (i32.const 0) (i32.const 0) (i32.const 14) (i32.const 16) (i32.const 1))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) {headers})
  (func (export "proxy_on_request_body") (param i32 i32 i32) (result i32) {body})
)"#
        );
        std::fs::write(&path, wat).unwrap();
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_string_lossy().into_owned(),
                capabilities: ModuleCapabilities {
                    allow_request_headers_read: true,
                    allow_request_headers_write: true,
                    allow_request_body_read: true,
                    ..Default::default()
                },
                instance_reuse: reuse,
                failure_policy: Some(policy),
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).unwrap();
        engine.validate().unwrap();
        Fixture { engine, dir }
    }

    /// `content-length: <len>` の要求を通し、上流へ送る `content-length` の値を返す
    fn run(f: &Fixture, len: &str, chained: bool) -> Vec<String> {
        let modules = [ModuleRef::from_name("m")];
        let s = RequestSessions::default();
        let (path, method, ip) = (Arc::from("/"), Arc::from("POST"), Arc::from("127.0.0.1"));
        let headers = rows(&[("content-length", len), ("a", "1")]);
        let r = if chained {
            let body = bytes::Bytes::from(vec![b'x'; len.parse().unwrap()]);
            futures::executor::block_on(f.engine.on_request_with_body(
                &modules,
                &path,
                &method,
                headers,
                &ip,
                body,
                Some(&s),
            ))
        } else {
            futures::executor::block_on(f.engine.on_request_headers_with_modules(
                &modules,
                &path,
                &method,
                headers,
                &ip,
                false,
                Some(&s),
            ))
        };
        futures::executor::block_on(f.engine.on_log_with_modules(&modules, Some(&s)));
        match r {
            FilterResult::Continue { headers, .. } => headers
                .into_iter()
                .filter(|(k, _)| k == b"content-length")
                .map(|(_, v)| String::from_utf8(v).unwrap())
                .collect(),
            FilterResult::LocalResponse(r) => panic!("unexpected {}", r.status_code),
        }
    }

    /// 続ける・Pause（本文の段で再開する）・トラップ（`fail_open`）のどれで段を出ても、上流へ送るのは元の `content-length`
    #[test]
    fn every_exit_of_the_header_phase_puts_the_rows_back() {
        for (name, headers) in [
            ("continue", "(call $len) (i32.const 0)"),
            ("pause", "(call $len) (i32.const 1)"),
            ("trap", "(call $len) unreachable"),
        ] {
            for reuse in [false, true] {
                let f = build(
                    headers,
                    "(call $len) (i32.const 0)",
                    reuse,
                    FailurePolicy::FailOpen,
                );
                for chained in [false, true] {
                    let what = format!("{name} reuse={reuse} chained={chained}");
                    for len in ["5", "6"] {
                        assert_eq!(run(&f, len, chained), [len], "{what}");
                    }
                }
            }
        }
    }

    /// 本文の段で書いた控えが、同じインスタンスを使い回す次の要求の `content-length` にならない（別の要求のヘッダが見える）
    #[test]
    fn a_reused_instance_does_not_restore_another_requests_rows() {
        let f = build(
            "(call $len) (i32.const 0)",
            "(call $len) (i32.const 0)",
            true,
            FailurePolicy::FailClosed,
        );
        for len in ["11", "22", "33"] {
            assert_eq!(run(&f, len, true), [len]);
        }
        assert_eq!(run(&f, "44", false), ["44"]);
        assert_eq!(f.engine.pooled_instances("m"), 1);
    }
}
