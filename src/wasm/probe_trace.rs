//! probe（入れない）: 1 要求の間、x86-64 のトラップフラグで 1 命令ずつ止め、関数ごとの命令数と memcpy の大きさを出す
use super::*;
use crate::wasm::{ModuleCapabilities, ModuleConfig};
use crate::wasm_plugin_config::{ModuleList, WasmModules};
use std::collections::BTreeMap;
use std::io::Write;

#[derive(Clone, Copy)]
struct Hit {
    rip: u64,
    rdx: u64,
    ret: u64,
}

const CAP: usize = 6_000_000;
static mut BUF: *mut Hit = std::ptr::null_mut();
static mut LEN: usize = 0;

extern "C" fn on_trap(_: libc::c_int, _: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    unsafe {
        let g = &(*(uc as *const libc::ucontext_t)).uc_mcontext.gregs;
        let rip = g[libc::REG_RIP as usize] as u64;
        // `rep` は繰り返しごとに止まる: 1 命令に数える
        if LEN > 0 && (*BUF.add(LEN - 1)).rip == rip {
            return;
        }
        if LEN < CAP {
            *BUF.add(LEN) = Hit {
                rip,
                rdx: g[libc::REG_RDX as usize] as u64,
                ret: *(g[libc::REG_RSP as usize] as *const u64),
            };
            LEN += 1;
        }
    }
}

#[inline(never)]
fn traced<R>(f: impl FnOnce() -> R) -> (R, Vec<Hit>) {
    unsafe {
        LEN = 0;
        std::arch::asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq");
        let r = f();
        std::arch::asm!("pushfq", "and qword ptr [rsp], -257", "popfq");
        (r, std::slice::from_raw_parts(BUF, LEN).to_vec())
    }
}

struct Symbols {
    syms: Vec<(u64, String)>,
    exe: (u64, u64),
    mem: Vec<(u64, &'static str)>,
    libs: Vec<(u64, u64, String)>,
}

impl Symbols {
    fn load() -> Self {
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_string_lossy().into_owned();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let (mut lo, mut hi) = (u64::MAX, 0);
        let mut libs = Vec::new();
        for l in maps.lines() {
            let range = l.split(' ').next().unwrap();
            let (a, b) = range.split_once('-').unwrap();
            let a = u64::from_str_radix(a, 16).unwrap();
            let b = u64::from_str_radix(b, 16).unwrap();
            if l.ends_with(&exe) {
                lo = lo.min(a);
                hi = hi.max(b);
            } else if l.contains(".so") || l.contains("[vdso]") {
                let name = l.rsplit(['/', ' ']).next().unwrap().to_string();
                libs.push((a, b, name));
            }
        }
        let out = std::process::Command::new("nm")
            .args(["-C", "-n", "--defined-only", &exe])
            .output()
            .unwrap();
        let mut syms = Vec::new();
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            let mut p = l.splitn(3, ' ');
            let (Some(a), Some(t), Some(n)) = (p.next(), p.next(), p.next()) else {
                continue;
            };
            if !"tTwWiu".contains(t) {
                continue;
            }
            if let Ok(a) = u64::from_str_radix(a, 16) {
                syms.push((lo + a, n.to_string()));
            }
        }
        let mut mem = Vec::new();
        for n in ["memcpy", "memmove", "memset", "memcmp", "bcmp", "malloc", "free", "realloc"] {
            let c = std::ffi::CString::new(n).unwrap();
            let a = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) } as u64;
            if a != 0 {
                mem.push((a, n));
            }
        }
        Symbols {
            syms,
            exe: (lo, hi),
            mem,
            libs,
        }
    }

    fn in_exe(&self, a: u64) -> bool {
        a >= self.exe.0 && a < self.exe.1
    }

    /// 名前と、関数の先頭か
    fn name(&self, a: u64) -> (String, bool) {
        if let Some((_, n)) = self.mem.iter().find(|(m, _)| *m == a) {
            return ((*n).to_string(), true);
        }
        if self.in_exe(a) {
            let i = self.syms.partition_point(|(s, _)| *s <= a);
            if i == 0 {
                return ("exe?".into(), false);
            }
            let (s, n) = &self.syms[i - 1];
            return (n.clone(), *s == a);
        }
        match self.libs.iter().find(|(lo, hi, _)| a >= *lo && a < *hi) {
            Some((_, _, n)) => (format!("[{n}]"), false),
            None => ("[guest]".into(), false),
        }
    }
}

fn report(what: &str, s: &Symbols, hits: &[Hit]) {
    let mut err = std::io::stderr().lock();
    let mut own: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut inclusive: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut copies: BTreeMap<(String, String, u64), u64> = BTreeMap::new();
    let mut stack: Vec<(String, u64, usize)> = Vec::new();
    let mut cache: std::collections::HashMap<u64, (String, bool)> = Default::default();
    let mut lib = String::new();
    let mut prev = 0u64;
    let mut lines: std::collections::HashSet<u64> = Default::default();
    for (i, h) in hits.iter().enumerate() {
        lines.insert(h.rip >> 6);
        if let Some(at) = stack.iter().rposition(|(_, ret, _)| *ret == h.rip) {
            for (n, _, from) in stack.drain(at..) {
                let e = inclusive.entry(n).or_default();
                e.0 += (i - from) as u64;
                e.1 += 1;
            }
        }
        let (name, start) = cache.entry(h.rip).or_insert_with(|| s.name(h.rip)).clone();
        let outside = !s.in_exe(h.rip);
        let entered = start || (outside && s.in_exe(prev));
        // libc の中は、入った名前（memcpy 等）で数える
        let name = if outside && !start && !lib.is_empty() && !s.in_exe(prev) {
            lib.clone()
        } else {
            name
        };
        if outside {
            lib = name.clone();
        } else {
            lib.clear();
        }
        let e = own.entry(name.clone()).or_default();
        e.0 += 1;
        if entered {
            e.1 += 1;
            if h.ret > prev && h.ret <= prev + 8 {
                stack.push((name.clone(), h.ret, i));
            }
            if ["memcpy", "memmove", "memset"].contains(&name.as_str()) && h.rdx >= 64 {
                let caller = s.name(h.ret).0;
                *copies.entry((name.clone(), caller, h.rdx)).or_default() += 1;
            }
        }
        prev = h.rip;
    }
    writeln!(err, "TRACE {what} TOTAL {} code-lines {}", hits.len(), lines.len()).unwrap();
    let mut v: Vec<_> = own.into_iter().collect();
    v.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for (n, (c, calls)) in v.iter().take(110) {
        writeln!(err, "TRACE {what} SELF {c} {calls} {n}").unwrap();
    }
    let mut v: Vec<_> = inclusive.into_iter().collect();
    v.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for (n, (c, calls)) in v.iter().take(110) {
        writeln!(err, "TRACE {what} INCL {c} {calls} {n}").unwrap();
    }
    let mut v: Vec<_> = copies.into_iter().collect();
    v.sort_by_key(|((_, _, size), n)| std::cmp::Reverse(size * n));
    let total: u64 = v.iter().map(|((_, _, s), n)| s * n).sum();
    writeln!(err, "TRACE {what} COPYTOTAL {total}").unwrap();
    for ((f, caller, size), n) in v.iter().take(80) {
        writeln!(err, "TRACE {what} COPY {f} {size} x{n} {caller}").unwrap();
    }
}

fn type_sizes() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/target/type-sizes.txt");
    let Ok(text) = std::fs::read_to_string(path) else {
        eprintln!("no type sizes");
        return;
    };
    let mut err = std::io::stderr().lock();
    for l in text.lines() {
        writeln!(err, "SIZE {l}").unwrap();
    }
}

#[test]
fn b1153_trace() {
    type_sizes();
    unsafe {
        BUF = std::alloc::alloc_zeroed(std::alloc::Layout::array::<Hit>(CAP).unwrap()) as *mut Hit;
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_trap as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        assert_eq!(libc::sigaction(libc::SIGTRAP, &sa, std::ptr::null_mut()), 0);
    }
    let symbols = Symbols::load();
    for reuse in [true, false] {
        let config = WasmConfig {
            enabled: true,
            defaults: Default::default(),
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: "tests/fixtures/wasm/baseline_filter.wasm".to_string(),
                capabilities: ModuleCapabilities {
                    allow_send_local_response: true,
                    allow_request_headers_read: true,
                    allow_response_headers_read: true,
                    allowed_properties: vec!["request.*".into(), "plugin_data.*".into()],
                    ..Default::default()
                },
                instance_reuse: reuse,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = Arc::new(FilterEngine::new(&config).unwrap());
        engine.ticker.hold();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let list = Arc::new(ModuleList::new(vec![ModuleRef::from_name("m")]));
        let method: Arc<str> = Arc::from("GET");
        let ip: Arc<str> = Arc::from("127.0.0.1");
        let respond: Arc<str> = Arc::from("/baseline11?a=1&b=2");
        let proxy: Arc<str> = Arc::from("/p/3b.html");
        let h = |n: &str, v: &str| (n.as_bytes().to_vec(), v.as_bytes().to_vec());
        let req_headers = || vec![h("host", "127.0.0.1:8080"), h("user-agent", "wrk")];
        let resp_headers = || {
            vec![
                h("server", "nginx"),
                h("content-type", "text/html"),
                h("content-length", "3"),
                h("etag", "\"abc\""),
            ]
        };
        let request = |path: &Arc<str>| {
            let modules = WasmModules::for_request(
                Arc::clone(&list),
                crate::wasm::worker_engine(&engine),
            );
            let r = futures::executor::block_on(engine.on_request_headers_with_modules_async(
                &modules,
                Arc::clone(path),
                Arc::clone(&method),
                req_headers(),
                Arc::clone(&ip),
                true,
            ));
            (modules, r)
        };
        let response = |modules: &WasmModules| {
            futures::executor::block_on(engine.on_response_headers_with_modules_async(
                modules,
                200,
                resp_headers(),
                false,
            ))
        };
        let log = |modules: WasmModules| {
            futures::executor::block_on(crate::wasm::on_request_complete_async(&modules, 200));
            drop(modules);
        };
        for _ in 0..50 {
            let (m, r) = request(&respond);
            assert!(matches!(r, FilterResult::LocalResponse(_)));
            log(m);
            let (m, r) = request(&proxy);
            assert!(matches!(r, FilterResult::Continue { .. }));
            response(&m);
            log(m);
        }
        let tag = if reuse { "reuse" } else { "fresh" };
        let (_, hits) = traced(|| {
            let (m, r) = request(&respond);
            log(m);
            r
        });
        report(&format!("{tag}-respond"), &symbols, &hits);
        let (m, hits) = traced(|| request(&proxy).0);
        report(&format!("{tag}-proxy-request"), &symbols, &hits);
        let (_, hits) = traced(|| response(&m));
        report(&format!("{tag}-proxy-response"), &symbols, &hits);
        let ((), hits) = traced(|| log(m));
        report(&format!("{tag}-proxy-log"), &symbols, &hits);
    }
}
