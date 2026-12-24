//! Emscripten で組んだモジュールが import する `env` の関数。
//!
//! B-997: Envoy のホスト（proxy-wasm-cpp-host の `registerCallbacks`）は、ABI の版と capability に関係なくこの 2 つを持つ。
//! 欠けると、公式の C++ SDK で組んだフィルタ（`STANDALONE_WASM` + `ALLOW_MEMORY_GROWTH`）を読み込めない。意味は
//! cpp-host と同じ。

use wasmtime::Linker;

use crate::wasm::context::HostState;

pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // 線形メモリを伸ばした後の通知。ホストは毎回メモリの今の大きさを見るので、何もしない
    linker.func_wrap(
        "env",
        "emscripten_notify_memory_growth",
        |_memory_index: i32| {},
    )?;
    // スレッドは 1 つで、引数の 2 つの ID を比べるだけ
    linker.func_wrap("env", "pthread_equal", |left: i32, right: i32| -> i32 {
        i32::from(left == right)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::constants::*;
    use crate::wasm::context::{BodyBuffer, HostState, HttpContext, RequestInfo};
    use wasmtime::{Instance, Module, Store, Val};

    /// C++ SDK のフィルタが import する、前の veil に無かった `env` の関数（名前・引数の数・戻り値の有無）
    const FUNCTIONS: [(&str, usize, bool); 5] = [
        ("emscripten_notify_memory_growth", 1, false),
        ("pthread_equal", 2, true),
        ("proxy_get_log_level", 1, true),
        ("proxy_get_header_map_size", 2, true),
        ("proxy_get_buffer_status", 3, true),
    ];

    const PAGE: i32 = 65536;

    struct Guest {
        store: Store<HostState>,
        instance: Instance,
    }

    impl Guest {
        /// `FUNCTIONS` を全部 import して、同じ名前でそのまま呼ぶだけのモジュール
        fn new(ctx: HttpContext) -> Self {
            let (mut imports, mut funcs) = (String::new(), String::new());
            for (name, count, returns) in FUNCTIONS {
                let params = " i32".repeat(count);
                let args: String = (0..count).map(|i| format!(" (local.get {i})")).collect();
                let result = if returns { "(result i32)" } else { "" };
                imports += &format!(
                    "(import \"env\" \"{name}\" (func ${name} (param{params}) {result}))\n"
                );
                funcs += &format!(
                    "(func (export \"{name}\") (param{params}) {result} (call ${name}{args}))\n"
                );
            }
            let wat = format!("(module {imports} (memory (export \"memory\") 1) {funcs})");
            let engine = crate::wasm::build_conformance_test_engine().unwrap();
            let linker = crate::wasm::build_conformance_test_linker(&engine).unwrap();
            let module = Module::new(&engine, wat).unwrap();
            let mut store = Store::new(&engine, HostState::new(ctx));
            let instance =
                futures::executor::block_on(linker.instantiate_async(&mut store, &module))
                    .expect("every import must resolve");
            Self { store, instance }
        }

        /// 戻り値の無い関数は -1
        fn call(&mut self, name: &str, args: &[i32]) -> i32 {
            let (_, _, returns) = FUNCTIONS.iter().find(|(n, ..)| *n == name).unwrap();
            let args: Vec<Val> = args.iter().map(|&a| Val::I32(a)).collect();
            let f = self.instance.get_func(&mut self.store, name).unwrap();
            let mut out = [Val::I32(-1)];
            let results = usize::from(*returns);
            futures::executor::block_on(f.call_async(&mut self.store, &args, &mut out[..results]))
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            out[0].unwrap_i32()
        }

        fn u32_at(&mut self, at: usize) -> u32 {
            let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
            u32::from_le_bytes(memory.data(&self.store)[at..at + 4].try_into().unwrap())
        }

        fn fill(&mut self, at: usize, len: usize) {
            let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
            memory.data_mut(&mut self.store)[at..at + len].fill(0xAA);
        }

        fn untouched(&mut self, at: usize, len: usize) -> bool {
            let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
            memory.data(&self.store)[at..at + len]
                .iter()
                .all(|&b| b == 0xAA)
        }
    }

    fn context(capabilities: ModuleCapabilities) -> HttpContext {
        HttpContext::new(1, capabilities)
    }

    fn readable() -> ModuleCapabilities {
        ModuleCapabilities {
            allow_request_headers_read: true,
            allow_request_body_read: true,
            allow_http_calls: true,
            ..Default::default()
        }
    }

    /// B-997: Emscripten の 2 つの関数は capability が無くても import でき、cpp-host と同じに振る舞う
    #[test]
    fn b997_emscripten_functions_behave_like_the_envoy_host() {
        let mut guest = Guest::new(context(ModuleCapabilities::default()));
        assert_eq!(guest.call("pthread_equal", &[7, 7]), 1);
        assert_eq!(guest.call("pthread_equal", &[7, 8]), 0);
        assert_eq!(guest.call("pthread_equal", &[-1, -1]), 1);
        // 戻り値が無く、何もせずに戻る
        guest.call("emscripten_notify_memory_growth", &[0]);
    }

    /// B-997: ログのレベルは、Proxy-Wasm の番号（0〜5。出さない設定は 6）。書く先が範囲の外なら書かない
    #[test]
    fn b997_get_log_level_writes_the_configured_level() {
        let mut guest = Guest::new(context(ModuleCapabilities::default()));
        assert_eq!(guest.call("proxy_get_log_level", &[16]), PROXY_RESULT_OK);
        let level = guest.u32_at(16) as i32;
        assert!((LOG_TRACE..=LOG_OFF).contains(&level), "{level}");
        let tail = PAGE as usize - 3;
        guest.fill(tail, 3);
        // 末尾をまたぐ番地と、番地の最大（-1 = u32::MAX）
        for at in [PAGE - 3, -1] {
            assert_eq!(
                guest.call("proxy_get_log_level", &[at]),
                PROXY_RESULT_INVALID_MEMORY_ACCESS,
                "{at}"
            );
        }
        assert!(guest.untouched(tail, 3));
    }

    /// B-997: ヘッダの表の大きさは、ゲストに見せる組（疑似ヘッダを含む）の名前と値のバイト数の合計
    #[test]
    fn b997_get_header_map_size_counts_the_bytes_of_names_and_values() {
        let size = "proxy_get_header_map_size";
        let mut ctx = context(readable());
        ctx.request_headers = vec![(b"a".to_vec(), b"bb".to_vec())];
        let mut guest = Guest::new(ctx);
        assert_eq!(
            guest.call(size, &[HTTP_REQUEST_HEADERS, 16]),
            PROXY_RESULT_OK
        );
        assert_eq!(guest.u32_at(16), 3);

        let ctx = &mut guest.store.data_mut().http_ctx;
        ctx.request_method = "GET".into();
        ctx.request_path = "/p".into();
        ctx.request_info = Some(RequestInfo {
            authority: "h".into(),
            scheme: "https",
            protocol: "HTTP/1.1",
            start: std::time::Instant::now(),
            conn: None,
            attrs: 0,
        });
        assert_eq!(
            guest.call(size, &[HTTP_REQUEST_HEADERS, 16]),
            PROXY_RESULT_OK
        );
        // ":authority"+"h"・":path"+"/p"・":method"+"GET"・":scheme"+"https"・"a"+"bb"
        assert_eq!(guest.u32_at(16), 11 + 7 + 10 + 12 + 3);

        assert_eq!(guest.call(size, &[99, 16]), PROXY_RESULT_BAD_ARGUMENT);
        assert_eq!(
            guest.call(size, &[HTTP_RESPONSE_HEADERS, 16]),
            PROXY_RESULT_NOT_ALLOWED
        );
        // 呼び出しの応答がまだ無い
        assert_eq!(
            guest.call(size, &[HTTP_CALL_RESPONSE_HEADERS, 16]),
            PROXY_RESULT_NOT_FOUND
        );
        let tail = PAGE as usize - 3;
        guest.fill(tail, 3);
        for at in [PAGE - 3, -1] {
            assert_eq!(
                guest.call(size, &[HTTP_REQUEST_HEADERS, at]),
                PROXY_RESULT_INVALID_MEMORY_ACCESS,
                "{at}"
            );
        }
        assert!(guest.untouched(tail, 3));
    }

    /// B-997: バッファの状態は、長さと 0 のフラグ
    #[test]
    fn b997_get_buffer_status_writes_the_length_and_zero_flags() {
        let status = "proxy_get_buffer_status";
        let mut ctx = context(readable());
        ctx.request_body = BodyBuffer::Shared(bytes::Bytes::from_static(b"body!"));
        ctx.plugin_configuration = b"conf".to_vec().into();
        let mut guest = Guest::new(ctx);
        for (buffer, length) in [
            (HTTP_REQUEST_BODY, 5),
            (PLUGIN_CONFIGURATION, 4),
            (CALL_DATA, 0),
        ] {
            assert_eq!(
                guest.call(status, &[buffer, 16, 24]),
                PROXY_RESULT_OK,
                "{buffer}"
            );
            assert_eq!(
                (guest.u32_at(16), guest.u32_at(24)),
                (length, 0),
                "{buffer}"
            );
        }
        assert_eq!(guest.call(status, &[99, 16, 24]), PROXY_RESULT_BAD_ARGUMENT);
        assert_eq!(
            guest.call(status, &[HTTP_RESPONSE_BODY, 16, 24]),
            PROXY_RESULT_NOT_ALLOWED
        );
        assert_eq!(
            guest.call(status, &[HTTP_CALL_RESPONSE_BODY, 16, 24]),
            PROXY_RESULT_NOT_FOUND
        );
        let tail = PAGE as usize - 3;
        guest.fill(tail, 3);
        for at in [PAGE - 3, -1] {
            // フラグの側が範囲の外
            assert_eq!(
                guest.call(status, &[HTTP_REQUEST_BODY, 16, at]),
                PROXY_RESULT_INVALID_MEMORY_ACCESS,
                "{at}"
            );
            // 長さの側が範囲の外なら、フラグも書かない
            guest.fill(24, 4);
            assert_eq!(
                guest.call(status, &[HTTP_REQUEST_BODY, at, 24]),
                PROXY_RESULT_INVALID_MEMORY_ACCESS,
                "{at}"
            );
            assert!(guest.untouched(24, 4));
        }
        assert!(guest.untouched(tail, 3));
    }
}
