//! B-1014: 空の値をゲストへ渡すときは、確保関数を呼ばずに番地 0・長さ 0 を書いて OK を返す（proxy-wasm-cpp-host の
//! `copyToPointerSize` と同じ）。大きさ 0 の確保で失敗するゲスト（Go の SDK）があるので、ここの試験のゲストの確保関数は
//! 大きさ 0 で `unreachable` する。

use crate::wasm::capabilities::ModuleCapabilities;
use crate::wasm::constants::*;
use crate::wasm::context::{HostState, HttpContext};
use wasmtime::{Instance, Module, Store, Val};

/// 値をゲストへ渡すホスト関数と、値を用意するホスト関数（名前・引数の数）
const FUNCTIONS: [(&str, usize); 10] = [
    ("proxy_get_header_map_value", 5),
    ("proxy_get_header_map_pairs", 3),
    ("proxy_get_property", 4),
    ("proxy_get_shared_data", 5),
    ("proxy_set_shared_data", 5),
    ("proxy_get_buffer_bytes", 5),
    ("proxy_register_shared_queue", 3),
    ("proxy_enqueue_shared_queue", 3),
    ("proxy_dequeue_shared_queue", 3),
    ("proxy_get_status", 3),
];

const PAGE: i32 = 65536;
/// ホストが書く前の、返り値の場所の値（ホストが 0 を書いたことを見分ける）
const UNSET: u32 = 0xdead_beef;
/// 返り値の番地・長さ・CAS の場所
const PTR: i32 = 16;
const SIZE: i32 = 20;
const CAS: i32 = 24;
/// 引数の文字列の場所
const ARG: i32 = 128;

struct Guest {
    store: Store<HostState>,
    instance: Instance,
}

impl Guest {
    /// `allocator` が偽なら、確保関数を持たないゲスト
    fn new(ctx: HttpContext, allocator: bool) -> Self {
        let (mut imports, mut funcs) = (String::new(), String::new());
        for (name, count) in FUNCTIONS {
            let params = " i32".repeat(count);
            let args: String = (0..count).map(|i| format!(" (local.get {i})")).collect();
            imports += &format!(
                "(import \"env\" \"{name}\" (func ${name} (param{params}) (result i32)))\n"
            );
            funcs += &format!(
                "(func (export \"{name}\") (param{params}) (result i32) (call ${name}{args}))\n"
            );
        }
        if allocator {
            funcs += r#"
              (global $next (mut i32) (i32.const 1024))
              (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
                (local $p i32)
                (if (i32.eqz (local.get $n)) (then unreachable))
                (local.set $p (global.get $next))
                (global.set $next (i32.add (global.get $next) (local.get $n)))
                (local.get $p))"#;
        }
        let wat = format!("(module {imports} (memory (export \"memory\") 1) {funcs})");
        let engine = crate::wasm::build_conformance_test_engine().unwrap();
        let linker = crate::wasm::build_conformance_test_linker(&engine).unwrap();
        let module = Module::new(&engine, wat).unwrap();
        let mut store = Store::new(&engine, HostState::new(ctx));
        let instance = futures::executor::block_on(linker.instantiate_async(&mut store, &module))
            .expect("every import must resolve");
        Self { store, instance }
    }

    fn call(&mut self, name: &str, args: &[i32]) -> i32 {
        let args: Vec<Val> = args.iter().map(|&a| Val::I32(a)).collect();
        let f = self.instance.get_func(&mut self.store, name).unwrap();
        let mut out = [Val::I32(-1)];
        futures::executor::block_on(f.call_async(&mut self.store, &args, &mut out))
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        out[0].unwrap_i32()
    }

    fn write(&mut self, at: i32, bytes: &[u8]) {
        let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
        memory.write(&mut self.store, at as usize, bytes).unwrap();
    }

    fn u32_at(&mut self, at: i32) -> u32 {
        let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
        let at = at as usize;
        u32::from_le_bytes(memory.data(&self.store)[at..at + 4].try_into().unwrap())
    }

    /// 返り値の場所を埋め直してから呼び、(状態, 番地, 長さ) を返す
    fn get(&mut self, name: &str, args: &[i32]) -> (i32, u32, u32) {
        self.write(PTR, &UNSET.to_le_bytes());
        self.write(SIZE, &UNSET.to_le_bytes());
        let status = self.call(name, args);
        (status, self.u32_at(PTR), self.u32_at(SIZE))
    }

    /// 要求ヘッダ `name` の値を読む
    fn header(&mut self, name: &str) -> (i32, u32, u32) {
        self.write(ARG, name.as_bytes());
        self.get(
            "proxy_get_header_map_value",
            &[HTTP_REQUEST_HEADERS, ARG, name.len() as i32, PTR, SIZE],
        )
    }

    fn property(&mut self, path: &[u8]) -> (i32, u32, u32) {
        self.write(ARG, path);
        self.get("proxy_get_property", &[ARG, path.len() as i32, PTR, SIZE])
    }

    /// shared data の `key` に `value` を置いてから読む
    fn shared(&mut self, key: &str, value: &str) -> (i32, u32, u32) {
        self.write(ARG, key.as_bytes());
        self.write(ARG + 64, value.as_bytes());
        let key_len = key.len() as i32;
        assert_eq!(
            self.call(
                "proxy_set_shared_data",
                &[ARG, key_len, ARG + 64, value.len() as i32, 0]
            ),
            PROXY_RESULT_OK
        );
        self.write(CAS, &0u32.to_le_bytes());
        let got = self.get("proxy_get_shared_data", &[ARG, key_len, PTR, SIZE, CAS]);
        assert_ne!(self.u32_at(CAS), 0, "the CAS is written for {value:?}");
        got
    }
}

fn context() -> HttpContext {
    let mut ctx = HttpContext::new(
        1,
        ModuleCapabilities {
            allow_request_headers_read: true,
            allow_request_body_read: true,
            allow_shared_data: true,
            allow_http_calls: true,
            allowed_properties: vec!["*".to_string()],
            ..Default::default()
        },
    );
    ctx.plugin_name = "b1014".into();
    ctx.request_headers = vec![
        (b"x-empty".to_vec(), Vec::new()),
        (b"x-full".to_vec(), b"v".to_vec()),
    ];
    ctx
}

/// 空の値の答え（OK・番地 0・長さ 0）
const EMPTY: (i32, u32, u32) = (PROXY_RESULT_OK, 0, 0);

/// 空でない値の答え（OK・確保した番地・長さ）
#[track_caller]
fn assert_full((status, ptr, size): (i32, u32, u32), len: u32) {
    assert_eq!((status, size), (PROXY_RESULT_OK, len));
    assert!(ptr != 0 && ptr != UNSET, "{ptr:#x}");
}

#[test]
fn b1014_an_empty_header_value_does_not_call_the_allocator() {
    // 確保関数の無いゲストでも、空の値は読める（cpp-host と同じ）
    for allocator in [true, false] {
        let mut guest = Guest::new(context(), allocator);
        assert_eq!(guest.header("x-empty"), EMPTY, "allocator={allocator}");
    }
    let mut guest = Guest::new(context(), true);
    assert_full(guest.header("x-full"), 1);
    assert_eq!(guest.header("x-none").0, PROXY_RESULT_NOT_FOUND);
    // 返り値の場所が範囲の外なら、空の値でも前と同じ状態の値
    guest.write(ARG, b"x-empty");
    for (ptr, size) in [(PAGE - 3, SIZE), (-1, SIZE), (PTR, PAGE - 3), (PTR, -1)] {
        assert_eq!(
            guest.call(
                "proxy_get_header_map_value",
                &[HTTP_REQUEST_HEADERS, ARG, 7, ptr, size]
            ),
            PROXY_RESULT_INVALID_MEMORY_ACCESS,
            "{ptr} {size}"
        );
    }
}

/// 表は組の数の 4 バイトがあるので空にならない（組が無くても、確保した番地を返す）
#[test]
fn b1014_a_map_without_pairs_is_still_serialized() {
    let mut guest = Guest::new(context(), true);
    assert_full(
        guest.get(
            "proxy_get_header_map_pairs",
            &[HTTP_REQUEST_TRAILERS, PTR, SIZE],
        ),
        4,
    );
}

#[test]
fn b1014_an_empty_property_does_not_call_the_allocator() {
    let mut guest = Guest::new(context(), true);
    for path in [&b"plugin_root_id"[..], b"request\0query", b"plugin_vm_id"] {
        assert_eq!(guest.property(path), EMPTY, "{path:?}");
    }
    guest.store.data_mut().http_ctx.request_query = "a=1".to_string();
    assert_full(guest.property(b"request\0query"), 3);
    guest.write(ARG, b"plugin_root_id");
    for (ptr, size) in [(PAGE - 3, SIZE), (-1, SIZE), (PTR, PAGE - 3), (PTR, -1)] {
        assert_eq!(
            guest.call("proxy_get_property", &[ARG, 14, ptr, size]),
            PROXY_RESULT_INVALID_MEMORY_ACCESS,
            "{ptr} {size}"
        );
    }
}

#[test]
fn b1014_empty_shared_data_does_not_call_the_allocator() {
    let mut guest = Guest::new(context(), true);
    assert_eq!(guest.shared("b1014-empty", ""), EMPTY);
    assert_full(guest.shared("b1014-full", "v"), 1);
    guest.write(ARG, b"b1014-empty");
    for (ptr, size, cas) in [(PAGE - 3, SIZE, CAS), (PTR, -1, CAS), (PTR, SIZE, PAGE - 3)] {
        assert_eq!(
            guest.call("proxy_get_shared_data", &[ARG, 11, ptr, size, cas]),
            PROXY_RESULT_INVALID_MEMORY_ACCESS,
            "{ptr} {size} {cas}"
        );
    }
}

/// バッファと共有キューは前から空なら確保を呼ばない（同じ形を保つ）
#[test]
fn b1014_empty_buffers_and_queue_items_do_not_call_the_allocator() {
    let mut guest = Guest::new(context(), true);
    for buffer in [HTTP_REQUEST_BODY, PLUGIN_CONFIGURATION] {
        assert_eq!(
            guest.get("proxy_get_buffer_bytes", &[buffer, 0, 16, PTR, SIZE]),
            EMPTY,
            "{buffer}"
        );
    }
    guest.write(ARG, b"b1014-queue");
    assert_eq!(
        guest.call("proxy_register_shared_queue", &[ARG, 11, PTR]),
        PROXY_RESULT_OK
    );
    let queue = guest.u32_at(PTR) as i32;
    assert_eq!(
        guest.call("proxy_enqueue_shared_queue", &[queue, ARG, 0]),
        PROXY_RESULT_OK
    );
    assert_eq!(
        guest.get("proxy_dequeue_shared_queue", &[queue, PTR, SIZE]),
        EMPTY
    );
}

/// 状態の文は常に空で、番地 0・長さ 0 を書く（以前は番地を書かなかった）
#[test]
fn b1014_the_empty_status_message_writes_a_null_pointer() {
    let mut guest = Guest::new(context(), true);
    let code = 32;
    assert_eq!(guest.get("proxy_get_status", &[code, PTR, SIZE]), EMPTY);
    for (ptr, size) in [(PAGE - 3, SIZE), (-1, SIZE), (PTR, PAGE - 3), (PTR, -1)] {
        assert_eq!(
            guest.call("proxy_get_status", &[code, ptr, size]),
            PROXY_RESULT_INVALID_MEMORY_ACCESS,
            "{ptr} {size}"
        );
    }
}
