//! probe（入れない）: C++ SDK で組んだモジュールの import と、veil での読み込みの結果を出す
use super::b966_root_callbacks_tests::{module_toml, upstream};
use super::standalone::parity::*;
use super::standalone::*;
use veil::wasm::{
    build_conformance_test_engine, build_conformance_test_linker, HostState, HttpContext,
    ModuleCapabilities,
};

#[test]
fn b997_probe() {
    let Some(dir) = std::env::var_os("B997_DIR") else {
        return;
    };
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wasm"))
        .collect();
    files.sort();
    let engine = build_conformance_test_engine().unwrap();
    let linker = build_conformance_test_linker(&engine).unwrap();
    let (up, _calls) = upstream(None);
    for path in files {
        println!("=== {}", path.file_name().unwrap().to_string_lossy());
        match wasmtime::Module::from_file(&engine, &path) {
            Err(e) => println!("  compile error: {e:#}"),
            Ok(module) => {
                let mut store = wasmtime::Store::new(
                    &engine,
                    HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
                );
                for imp in module.imports() {
                    let linked = linker.get(&mut store, imp.module(), imp.name()).is_some();
                    println!(
                        "  import {}.{} {:?} linked={linked}",
                        imp.module(),
                        imp.name(),
                        imp.ty()
                    );
                }
                match linker.instantiate_pre(&module) {
                    Err(e) => println!("  link error: {e:#}"),
                    Ok(_) => println!("  link ok"),
                }
            }
        }
        // 実際の veil の起動と要求
        let tmp = tempfile::tempdir().unwrap();
        let ports = Ports::alloc();
        let config = module_toml(tmp.path(), ports, &path, "the config", false, up)
            .replace(
                "allow_logging = true",
                "allow_logging = true\nallow_request_headers_write = true\nallow_request_body_read = true\nallow_response_headers_read = true\nallow_response_headers_write = true\nallow_response_body_read = true\nallow_response_body_write = true",
            )
            .replace(
                "type = \"Respond\"\nbody = \"the module did not answer\"",
                "type = \"Proxy\"\nupstream = \"u\"",
            );
        let conf = tmp.path().join("config.toml");
        std::fs::write(&conf, config).unwrap();
        let mut veil = VeilProcess::spawn(&conf, &[], &[]);
        let mut exited = None;
        wait_until(WASM_STARTUP, || {
            exited = veil.wait_exit(std::time::Duration::from_millis(1));
            exited.is_some() || connect_once(ports.clear, std::time::Duration::from_millis(100)).is_ok()
        });
        if let Some(status) = exited {
            println!("  veil exited: {status}\n{}", veil.log());
            continue;
        }
        for proto in [Proto::H1, Proto::H2Tls] {
            let r = fetch(proto, ports, "POST", "/p", &[("x-mode", "probe")], b"body");
            println!("  {proto:?}: {} {:?} {:?}", r.status, r.text(), r.headers);
        }
        println!("  --- log\n{}", veil.log());
    }
}
