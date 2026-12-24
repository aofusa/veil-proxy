//! WASI Stub Functions
//!
//! Provides minimal WASI function stubs to allow Proxy-Wasm modules that
//! reference WASI to load. These implementations are minimal stubs that
//! allow the module to function without full WASI support.
//!
//! B-975: Envoy のホスト（proxy-wasm-cpp-host の `FOR_ALL_WASI_FUNCTIONS`）が持つ関数を全部、同じ 2 つのモジュール名で持つ
//! （1 つでも欠けると、それを import するモジュールは読み込めない）。戻り値も同じにし、違える所は関数ごとに書く。
//! ファイル・ソケット・環境変数・引数は見せない。待つ関数（`poll_oneoff`・`sched_yield`）もすぐ返す（ワーカーの上で走る）。

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::wasm::exports::GuestMemory;
use wasmtime::{Caller, Linker};

use crate::wasm::context::HostState;

const WASI: &str = "wasi_snapshot_preview1";

// WASI の errno
const SUCCESS: i32 = 0;
const BADF: i32 = 8;
const NOTDIR: i32 = 20;
const FAULT: i32 = 21;
const NOENT: i32 = 44;
const NOSYS: i32 = 52;
const NOTSUP: i32 = 58;

/// ゲストのメモリへ書く。範囲の外なら何も書かず `FAULT`
fn put(caller: &mut Caller<'_, HostState>, ptr: i32, bytes: &[u8]) -> i32 {
    let Some(memory) = caller.guest_memory() else {
        return FAULT;
    };
    match memory.write(caller, ptr as u32 as usize, bytes) {
        Ok(()) => SUCCESS,
        Err(_) => FAULT,
    }
}

/// ファイル記述子のうち、在るのは標準出力（1）と標準エラー（2）だけ
fn stdio_only(fd: i32) -> i32 {
    if fd == 1 || fd == 2 {
        SUCCESS
    } else {
        BADF
    }
}

/// 標準出力・標準エラーへの書き込みをログへ流す（`fd_write`・`fd_pwrite`）
fn write_stdio(
    caller: &mut Caller<'_, HostState>,
    fd: i32,
    iovs_ptr: i32,
    iovs_len: i32,
    nwritten_ptr: i32,
) -> i32 {
    let Some(memory) = caller.guest_memory() else {
        return BADF;
    };
    if stdio_only(fd) != SUCCESS {
        return BADF;
    }

    let data = memory.data(&*caller);
    let word = |at: usize| -> Option<usize> {
        let bytes = data.get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
    };
    let mut total = 0usize;
    for i in 0..iovs_len as u32 as usize {
        // B-236: i32 のまま足すと回り込み・符号拡張するので、u32 として広げてから足す
        let iov = iovs_ptr as u32 as usize + i * 8;
        let (Some(ptr), Some(len)) = (word(iov), word(iov + 4)) else {
            return FAULT;
        };
        let Some(bytes) = data.get(ptr..ptr + len) else {
            return FAULT;
        };
        // 同じ所を何度も指す並びで、ワーカーを長く止めない（合計はゲストのメモリの大きさまで）
        total += len;
        if total > data.len() {
            return FAULT;
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            // Log the output (strip trailing newline for cleaner logs)
            let text = text.trim_end_matches('\n');
            if !text.is_empty() {
                let plugin_name = &caller.data().http_ctx.plugin_name;
                ftlog::debug!("[wasm:{}] {}", plugin_name, super::logging::LogSafe(text));
            }
        }
    }
    put(caller, nwritten_ptr, &(total as u32).to_le_bytes())
}

/// 壁時計（UNIX 時刻のナノ秒）
fn realtime_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

/// 戻らない時計のナノ秒。起点はプロセスで 1 つで、最初に読んだ時の壁時計（小さい値にすると、`Instant` から時間を引く
/// フィルタがあふれる。Go のランタイムは 0 を断る）
fn monotonic_nanos() -> u64 {
    static BASE: OnceLock<(Instant, u64)> = OnceLock::new();
    let (at, nanos) = BASE.get_or_init(|| (Instant::now(), realtime_nanos()));
    nanos + at.elapsed().as_nanos() as u64
}

/// Add WASI stub functions to linker
pub fn add_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    add_stdio_and_process(linker)?;
    add_unsupported(linker)?;
    // Envoy と同じく、古い版の名前でも同じ関数を出す
    linker.alias_module(WASI, "wasi_unstable")?;
    Ok(())
}

/// 中身のある関数（標準出力・環境・引数・時計・乱数）と、待たずに返す関数
fn add_stdio_and_process(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    // fd_write - Write to a file descriptor
    // For WASM modules, this is typically used for stdout/stderr logging
    // We redirect this to our logging system
    linker.func_wrap(
        WASI,
        "fd_write",
        |mut caller: Caller<'_, HostState>, fd: i32, iovs: i32, len: i32, nwritten: i32| -> i32 {
            write_stdio(&mut caller, fd, iovs, len, nwritten)
        },
    )?;

    // fd_pwrite - 位置は見ない（標準出力・標準エラーに位置は無い）
    linker.func_wrap(
        WASI,
        "fd_pwrite",
        |mut caller: Caller<'_, HostState>,
         fd: i32,
         iovs: i32,
         len: i32,
         _offset: i64,
         nwritten: i32|
         -> i32 { write_stdio(&mut caller, fd, iovs, len, nwritten) },
    )?;

    // fd_read - Read from a file descriptor
    // Return EOF for stdin
    // Envoy は NOSYS。veil は前から終わり（0 バイト）を返しているので、読めるフィルタを減らさない
    linker.func_wrap(
        WASI,
        "fd_read",
        |mut caller: Caller<'_, HostState>, _fd: i32, _iovs: i32, _len: i32, nread: i32| -> i32 {
            put(&mut caller, nread, &0u32.to_le_bytes())
        },
    )?;

    // fd_close - Close a file descriptor
    linker.func_wrap(
        WASI,
        "fd_close",
        |_caller: Caller<'_, HostState>, _fd: i32| -> i32 {
            0 // Success
        },
    )?;

    // fd_seek - Seek in a file descriptor
    linker.func_wrap(
        WASI,
        "fd_seek",
        |_caller: Caller<'_, HostState>,
         _fd: i32,
         _offset: i64,
         _whence: i32,
         _newoffset_ptr: i32|
         -> i32 {
            // Envoy は新しい位置を書かずに成功を返す。veil は前から失敗を返す（嘘の位置を読ませない）
            BADF
        },
    )?;

    // fd_fdstat_get - Get file descriptor status
    linker.func_wrap(
        WASI,
        "fd_fdstat_get",
        |mut caller: Caller<'_, HostState>, fd: i32, stat_ptr: i32| -> i32 {
            // Envoy は標準入力も BADF。veil は前から答えているので残す
            if !(0..=2).contains(&fd) {
                return BADF;
            }
            let mut stat = [0u8; 24];
            // fs_filetype = CHARACTER_DEVICE（Envoy は 0 = 不明。端末と見えないと、C のライブラリは標準出力を溜める）
            stat[0] = 2;
            if fd != 0 {
                stat[8] = 64; // fs_rights_base = FD_WRITE
            }
            put(&mut caller, stat_ptr, &stat)
        },
    )?;

    // fd_prestat_get - Get preopened directory info
    linker.func_wrap(
        WASI,
        "fd_prestat_get",
        |_caller: Caller<'_, HostState>, _fd: i32, _prestat_ptr: i32| -> i32 {
            BADF // No preopened directories
        },
    )?;

    // fd_prestat_dir_name - Get preopened directory name
    linker.func_wrap(
        WASI,
        "fd_prestat_dir_name",
        |_caller: Caller<'_, HostState>, _fd: i32, _path_ptr: i32, _path_len: i32| -> i32 { NOSYS },
    )?;

    // environ_sizes_get - Get environment variable sizes
    linker.func_wrap(
        WASI,
        "environ_sizes_get",
        |mut caller: Caller<'_, HostState>, count_ptr: i32, size_ptr: i32| -> i32 {
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return 8,
            };

            let data = memory.data_mut(&mut caller);

            // Write 0 environment variables
            let count_p = count_ptr as u32 as usize;
            let size_p = size_ptr as u32 as usize;
            if count_p + 4 > data.len() || size_p + 4 > data.len() {
                return 21;
            }
            data[count_p..count_p + 4].copy_from_slice(&0u32.to_le_bytes());
            data[size_p..size_p + 4].copy_from_slice(&0u32.to_le_bytes());

            0 // Success
        },
    )?;

    // environ_get - Get environment variables
    linker.func_wrap(
        WASI,
        "environ_get",
        |_caller: Caller<'_, HostState>, _environ_ptr: i32, _environ_buf_ptr: i32| -> i32 {
            0 // Success (no env vars)
        },
    )?;

    // args_sizes_get - Get command line argument sizes
    linker.func_wrap(
        WASI,
        "args_sizes_get",
        |mut caller: Caller<'_, HostState>, count_ptr: i32, size_ptr: i32| -> i32 {
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return 8,
            };

            let data = memory.data_mut(&mut caller);

            // Write 0 arguments
            let count_p = count_ptr as u32 as usize;
            let size_p = size_ptr as u32 as usize;
            if count_p + 4 > data.len() || size_p + 4 > data.len() {
                return 21;
            }
            data[count_p..count_p + 4].copy_from_slice(&0u32.to_le_bytes());
            data[size_p..size_p + 4].copy_from_slice(&0u32.to_le_bytes());

            0 // Success
        },
    )?;

    // args_get - Get command line arguments
    linker.func_wrap(
        WASI,
        "args_get",
        |_caller: Caller<'_, HostState>, _argv_ptr: i32, _argv_buf_ptr: i32| -> i32 {
            0 // Success (no args)
        },
    )?;

    // proc_exit - Exit the process
    linker.func_wrap(
        WASI,
        "proc_exit",
        |_caller: Caller<'_, HostState>, _exit_code: i32| {
            // WASM modules shouldn't exit - just log and continue
            crate::logging::log_throttled!(warn, "WASM module called proc_exit");
        },
    )?;

    // clock_time_get - Get current time
    linker.func_wrap(
        WASI,
        "clock_time_get",
        |mut caller: Caller<'_, HostState>, clock_id: i32, _precision: i64, time_ptr: i32| -> i32 {
            let now = match clock_id {
                0 => realtime_nanos(),
                // CPU 時間の時計（2・3）は、Envoy では NOTSUP。veil は前から進む時計を返しているので残す
                1..=3 => monotonic_nanos(),
                _ => return NOTSUP,
            };
            put(&mut caller, time_ptr, &now.to_le_bytes())
        },
    )?;

    // clock_res_get - 時計の細かさ（Envoy と同じく 1 ns と答える）
    linker.func_wrap(
        WASI,
        "clock_res_get",
        |mut caller: Caller<'_, HostState>, clock_id: i32, res_ptr: i32| -> i32 {
            match clock_id {
                0 | 1 => put(&mut caller, res_ptr, &1u64.to_le_bytes()),
                _ => NOTSUP,
            }
        },
    )?;

    // sched_yield - 譲る相手は居ない（すぐ返す）
    linker.func_wrap(WASI, "sched_yield", || -> i32 { SUCCESS })?;

    // poll_oneoff - 待たない。起きた出来事は 0 件（Go のランタイムは、成功でないと落ちる）
    linker.func_wrap(
        WASI,
        "poll_oneoff",
        |mut caller: Caller<'_, HostState>,
         _subscriptions: i32,
         _events: i32,
         _len: i32,
         nevents: i32|
         -> i32 { put(&mut caller, nevents, &0u32.to_le_bytes()) },
    )?;

    // random_get - Get random bytes
    linker.func_wrap(
        WASI,
        "random_get",
        |mut caller: Caller<'_, HostState>, buf_ptr: i32, buf_len: i32| -> i32 {
            let memory = match caller.guest_memory() {
                Some(mem) => mem,
                _ => return 8,
            };

            let data = memory.data_mut(&mut caller);
            let ptr = buf_ptr as u32 as usize;
            let len = buf_len as u32 as usize;
            if ptr + len > data.len() {
                return 21;
            }

            // B-248: プラグインは暗号用の乱数源として使う（トークン・nonce・鍵）。OS の CSPRNG で埋める
            // （以前は壁時計をシードにした LCG で、出力の 1〜2 バイトから内部状態を復元できた）
            use crate::tls_provider::{SecureRandom, SystemRandom};
            if SystemRandom::new().fill(&mut data[ptr..ptr + len]).is_err() {
                return 29; // EIO
            }

            0 // Success
        },
    )?;

    Ok(())
}

/// ファイル・ソケットの関数。何もせず、決まった値を返す
fn add_unsupported(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    linker.func_wrap(WASI, "fd_fdstat_set_flags", |_: i32, _: i32| -> i32 {
        NOSYS
    })?;
    linker.func_wrap(
        WASI,
        "fd_fdstat_set_rights",
        |fd: i32, _: i64, _: i64| -> i32 { stdio_only(fd) },
    )?;
    // 助言なので、どの記述子でも成功
    linker.func_wrap(WASI, "fd_advise", |_: i32, _: i64, _: i64, _: i32| -> i32 {
        SUCCESS
    })?;
    linker.func_wrap(WASI, "fd_allocate", |fd: i32, _: i64, _: i64| -> i32 {
        stdio_only(fd)
    })?;
    linker.func_wrap(WASI, "fd_datasync", |fd: i32| -> i32 { stdio_only(fd) })?;
    linker.func_wrap(WASI, "fd_sync", |fd: i32| -> i32 { stdio_only(fd) })?;
    linker.func_wrap(WASI, "fd_filestat_get", |_: i32, _: i32| -> i32 { BADF })?;
    linker.func_wrap(WASI, "fd_filestat_set_size", |fd: i32, _: i64| -> i32 {
        stdio_only(fd)
    })?;
    linker.func_wrap(
        WASI,
        "fd_filestat_set_times",
        |fd: i32, _: i64, _: i64, _: i32| -> i32 { stdio_only(fd) },
    )?;
    linker.func_wrap(
        WASI,
        "fd_pread",
        |_: i32, _: i32, _: i32, _: i64, _: i32| -> i32 { NOSYS },
    )?;
    linker.func_wrap(
        WASI,
        "fd_readdir",
        |mut caller: Caller<'_, HostState>, _: i32, _: i32, _: i32, _: i64, nread: i32| -> i32 {
            match put(&mut caller, nread, &0u32.to_le_bytes()) {
                SUCCESS => NOTDIR,
                errno => errno,
            }
        },
    )?;
    linker.func_wrap(WASI, "fd_renumber", |fd: i32, to: i32| -> i32 {
        if stdio_only(fd) == SUCCESS && stdio_only(to) == SUCCESS {
            NOTSUP
        } else {
            BADF
        }
    })?;
    linker.func_wrap(
        WASI,
        "fd_tell",
        |mut caller: Caller<'_, HostState>, fd: i32, offset: i32| -> i32 {
            match stdio_only(fd) {
                SUCCESS => put(&mut caller, offset, &0u64.to_le_bytes()),
                errno => errno,
            }
        },
    )?;

    linker.func_wrap(
        WASI,
        "path_open",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i64, _: i64, _: i32, _: i32| -> i32 { NOENT },
    )?;
    linker.func_wrap(
        WASI,
        "path_create_directory",
        |_: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(
        WASI,
        "path_filestat_get",
        |_: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(
        WASI,
        "path_filestat_set_times",
        |_: i32, _: i32, _: i32, _: i32, _: i64, _: i64, _: i32| -> i32 { NOTSUP },
    )?;
    // `path_link`・`path_symlink` の引数の数は WASI の仕様のとおり（cpp-host の宣言は、新しい名前の長さが抜けている）
    linker.func_wrap(
        WASI,
        "path_link",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(
        WASI,
        "path_symlink",
        |_: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(
        WASI,
        "path_readlink",
        |mut caller: Caller<'_, HostState>,
         _: i32,
         _: i32,
         _: i32,
         _: i32,
         _: i32,
         len: i32|
         -> i32 { put_then_notsup(&mut caller, &[(len, &[0; 4])]) },
    )?;
    linker.func_wrap(
        WASI,
        "path_remove_directory",
        |_: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(
        WASI,
        "path_rename",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { NOTSUP },
    )?;
    linker.func_wrap(WASI, "path_unlink_file", |_: i32, _: i32, _: i32| -> i32 {
        NOTSUP
    })?;

    // 書くのは記述子の 4 バイト（cpp-host は 8 バイト書き、隣の値を壊す）
    linker.func_wrap(
        WASI,
        "sock_accept",
        |mut caller: Caller<'_, HostState>, _: i32, _: i32, fd: i32| -> i32 {
            put_then_notsup(&mut caller, &[(fd, &[0; 4])])
        },
    )?;
    linker.func_wrap(
        WASI,
        "sock_recv",
        |mut caller: Caller<'_, HostState>,
         _: i32,
         _: i32,
         _: i32,
         _: i32,
         len: i32,
         flags: i32|
         -> i32 { put_then_notsup(&mut caller, &[(len, &[0; 4]), (flags, &[0; 2])]) },
    )?;
    linker.func_wrap(
        WASI,
        "sock_send",
        |mut caller: Caller<'_, HostState>, _: i32, _: i32, _: i32, _: i32, len: i32| -> i32 {
            put_then_notsup(&mut caller, &[(len, &[0; 4])])
        },
    )?;
    linker.func_wrap(WASI, "sock_shutdown", |_: i32, _: i32| -> i32 { NOTSUP })?;

    Ok(())
}

/// 出力の欄を 0 で埋めてから `NOTSUP`（書けなければ `FAULT`）
fn put_then_notsup(caller: &mut Caller<'_, HostState>, out: &[(i32, &[u8])]) -> i32 {
    for (ptr, bytes) in out {
        if put(caller, *ptr, bytes) != SUCCESS {
            return FAULT;
        }
    }
    NOTSUP
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::HttpContext;
    use wasmtime::{Instance, Module, Store, Val};

    /// Envoy のホスト（proxy-wasm-cpp-host 5f03d899 の `FOR_ALL_WASI_FUNCTIONS`）の関数と、WASI の仕様の引数
    /// （`i` = i32、`I` = i64。`proc_exit` だけは戻り値が無い）
    const ENVOY: [(&str, &str); 45] = [
        ("args_get", "ii"),
        ("args_sizes_get", "ii"),
        ("clock_res_get", "ii"),
        ("clock_time_get", "iIi"),
        ("environ_get", "ii"),
        ("environ_sizes_get", "ii"),
        ("fd_advise", "iIIi"),
        ("fd_allocate", "iII"),
        ("fd_close", "i"),
        ("fd_datasync", "i"),
        ("fd_fdstat_get", "ii"),
        ("fd_fdstat_set_flags", "ii"),
        ("fd_fdstat_set_rights", "iII"),
        ("fd_filestat_get", "ii"),
        ("fd_filestat_set_size", "iI"),
        ("fd_filestat_set_times", "iIIi"),
        ("fd_pread", "iiiIi"),
        ("fd_prestat_dir_name", "iii"),
        ("fd_prestat_get", "ii"),
        ("fd_pwrite", "iiiIi"),
        ("fd_read", "iiii"),
        ("fd_readdir", "iiiIi"),
        ("fd_renumber", "ii"),
        ("fd_seek", "iIii"),
        ("fd_sync", "i"),
        ("fd_tell", "ii"),
        ("fd_write", "iiii"),
        ("path_create_directory", "iii"),
        ("path_filestat_get", "iiiii"),
        ("path_filestat_set_times", "iiiiIIi"),
        ("path_link", "iiiiiii"),
        ("path_open", "iiiiiIIii"),
        ("path_readlink", "iiiiii"),
        ("path_remove_directory", "iii"),
        ("path_rename", "iiiiii"),
        ("path_symlink", "iiiii"),
        ("path_unlink_file", "iii"),
        ("poll_oneoff", "iiii"),
        ("proc_exit", "i"),
        ("random_get", "ii"),
        ("sched_yield", ""),
        ("sock_accept", "iii"),
        ("sock_recv", "iiiiii"),
        ("sock_send", "iiiii"),
        ("sock_shutdown", "ii"),
    ];

    const PAGE: usize = 65536;

    struct Guest {
        store: Store<HostState>,
        instance: Instance,
    }

    impl Guest {
        /// `ENVOY` の関数を全部 `module` から import して、同じ名前でそのまま呼ぶだけのモジュール
        fn new(module: &str) -> Self {
            let (mut imports, mut funcs) = (String::new(), String::new());
            for (name, params) in ENVOY {
                let types: String = params
                    .chars()
                    .map(|c| if c == 'i' { " i32" } else { " i64" })
                    .collect();
                let args: String = (0..params.len())
                    .map(|i| format!(" (local.get {i})"))
                    .collect();
                let result = if name == "proc_exit" {
                    ""
                } else {
                    "(result i32)"
                };
                imports += &format!(
                    "(import \"{module}\" \"{name}\" (func ${name} (param{types}) {result}))\n"
                );
                funcs += &format!(
                    "(func (export \"{name}\") (param{types}) {result} (call ${name}{args}))\n"
                );
            }
            let wat = format!("(module {imports} (memory (export \"memory\") 1) {funcs})");
            let engine = crate::wasm::build_conformance_test_engine().unwrap();
            let linker = crate::wasm::build_conformance_test_linker(&engine).unwrap();
            let module = Module::new(&engine, wat).unwrap();
            let state = HostState::new(HttpContext::new(1, ModuleCapabilities::default()));
            let mut store = Store::new(&engine, state);
            let instance =
                futures::executor::block_on(linker.instantiate_async(&mut store, &module))
                    .expect("every import must resolve");
            Self { store, instance }
        }

        fn memory(&mut self) -> &mut [u8] {
            let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
            memory.data_mut(&mut self.store)
        }

        /// メモリを 0xAA で埋めてから呼ぶ
        fn call(&mut self, name: &str, args: &[i64]) -> i32 {
            self.memory().fill(0xAA);
            self.call_as_is(name, args)
        }

        fn call_as_is(&mut self, name: &str, args: &[i64]) -> i32 {
            let (_, params) = ENVOY.iter().find(|(n, _)| *n == name).unwrap();
            assert_eq!(params.len(), args.len(), "{name}");
            let args: Vec<Val> = params
                .chars()
                .zip(args)
                .map(|(c, v)| match c {
                    'i' => Val::I32(*v as i32),
                    _ => Val::I64(*v),
                })
                .collect();
            let f = self.instance.get_func(&mut self.store, name).unwrap();
            let mut out = [Val::I32(-1)];
            let results = usize::from(name != "proc_exit");
            futures::executor::block_on(f.call_async(&mut self.store, &args, &mut out[..results]))
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            out[0].unwrap_i32()
        }

        fn u64_at(&mut self, at: usize) -> u64 {
            u64::from_le_bytes(self.memory()[at..at + 8].try_into().unwrap())
        }
    }

    /// B-975: Envoy のホストが持つ関数は、2 つのモジュール名のどちらからでも、WASI の仕様の型で import できる
    #[test]
    fn b975_every_wasi_function_of_the_envoy_host_links() {
        for module in ["wasi_snapshot_preview1", "wasi_unstable"] {
            let mut guest = Guest::new(module);
            assert_eq!(guest.call("sched_yield", &[]), SUCCESS, "{module}");
            // 戻り値が無い関数も、戻って来る
            guest.call("proc_exit", &[1]);
        }
    }

    /// 決まった値を返す関数の戻り値と、書く欄（書かない所は触らない）
    #[test]
    fn b975_stub_results_and_writes_match_the_envoy_host() {
        // (関数, 引数, 戻り値, 書かれる欄〈番地 256 から 0 になるバイト数〉)
        let cases: &[(&str, &[i64], i32, usize)] = &[
            ("poll_oneoff", &[0, 64, 1, 256], SUCCESS, 4),
            ("fd_read", &[0, 0, 1, 256], SUCCESS, 4),
            ("fd_fdstat_set_flags", &[1, 0], NOSYS, 0),
            ("fd_prestat_get", &[3, 256], BADF, 0),
            ("fd_prestat_dir_name", &[3, 256, 8], NOSYS, 0),
            ("fd_filestat_get", &[1, 256], BADF, 0),
            ("fd_advise", &[9, 0, 0, 0], SUCCESS, 0),
            ("fd_pread", &[0, 0, 1, 0, 256], NOSYS, 0),
            ("fd_readdir", &[3, 0, 8, 0, 256], NOTDIR, 4),
            ("fd_renumber", &[1, 2], NOTSUP, 0),
            ("fd_renumber", &[1, 3], BADF, 0),
            ("fd_renumber", &[0, 1], BADF, 0),
            ("fd_tell", &[1, 256], SUCCESS, 8),
            ("fd_tell", &[3, 256], BADF, 0),
            ("path_open", &[3, 0, 0, 4, 0, 0, 0, 0, 256], NOENT, 0),
            ("path_create_directory", &[3, 0, 4], NOTSUP, 0),
            ("path_filestat_get", &[3, 0, 0, 4, 256], NOTSUP, 0),
            ("path_filestat_set_times", &[3, 0, 0, 4, 0, 0, 0], NOTSUP, 0),
            ("path_link", &[3, 0, 0, 4, 3, 8, 4], NOTSUP, 0),
            ("path_readlink", &[3, 0, 4, 64, 8, 256], NOTSUP, 4),
            ("path_remove_directory", &[3, 0, 4], NOTSUP, 0),
            ("path_rename", &[3, 0, 4, 3, 8, 4], NOTSUP, 0),
            ("path_symlink", &[0, 4, 3, 8, 4], NOTSUP, 0),
            ("path_unlink_file", &[3, 0, 4], NOTSUP, 0),
            ("sock_accept", &[3, 0, 256], NOTSUP, 4),
            // 2 つの欄は続けて置く（4 + 2 バイト）
            ("sock_recv", &[3, 0, 1, 0, 256, 260], NOTSUP, 6),
            ("sock_send", &[3, 0, 1, 0, 256], NOTSUP, 4),
            ("sock_shutdown", &[3, 0], NOTSUP, 0),
            ("clock_res_get", &[2, 256], NOTSUP, 0),
            ("clock_time_get", &[4, 0, 256], NOTSUP, 0),
            ("fd_fdstat_get", &[3, 256], BADF, 0),
            ("fd_fdstat_get", &[-1, 256], BADF, 0),
        ];
        let mut guest = Guest::new(WASI);
        for (name, args, errno, zeros) in cases {
            assert_eq!(guest.call(name, args), *errno, "{name}{args:?}");
            let memory = guest.memory();
            let (before, rest) = memory.split_at(256);
            let (out, after) = rest.split_at(*zeros);
            assert!(out.iter().all(|b| *b == 0), "{name}: {out:?}");
            assert!(
                before.iter().chain(after).all(|b| *b == 0xAA),
                "{name} wrote outside its result"
            );
        }
        // 標準出力・標準エラーだけを受ける関数
        for (name, rest) in [
            ("fd_allocate", &[0, 0][..]),
            ("fd_datasync", &[]),
            ("fd_sync", &[]),
            ("fd_fdstat_set_rights", &[0, 0]),
            ("fd_filestat_set_size", &[0]),
            ("fd_filestat_set_times", &[0, 0, 0]),
        ] {
            for (fd, errno) in [(0, BADF), (1, SUCCESS), (2, SUCCESS), (3, BADF)] {
                let args: Vec<i64> = std::iter::once(fd).chain(rest.iter().copied()).collect();
                assert_eq!(guest.call(name, &args), errno, "{name} fd={fd}");
            }
        }
    }

    /// 出力の欄がゲストのメモリの外なら、どの関数も `FAULT`（境目の 1 バイト違いと、負の番地）
    #[test]
    fn b975_results_outside_the_guest_memory_are_faults() {
        // (関数, 引数〈最後の `OUT` を番地に替える〉, 書く長さ)
        const OUT: i64 = i64::MIN;
        let cases: &[(&str, &[i64], usize)] = &[
            ("poll_oneoff", &[0, 0, 1, OUT], 4),
            ("clock_time_get", &[1, 0, OUT], 8),
            ("clock_res_get", &[0, OUT], 8),
            ("fd_read", &[0, 0, 0, OUT], 4),
            ("fd_write", &[1, 0, 0, OUT], 4),
            ("fd_pwrite", &[1, 0, 0, 0, OUT], 4),
            ("fd_fdstat_get", &[1, OUT], 24),
            ("fd_readdir", &[3, 0, 0, 0, OUT], 4),
            ("fd_tell", &[1, OUT], 8),
            ("path_readlink", &[3, 0, 0, 0, 0, OUT], 4),
            ("sock_accept", &[3, 0, OUT], 4),
            ("sock_recv", &[3, 0, 0, 0, OUT, 0], 4),
            ("sock_recv", &[3, 0, 0, 0, 0, OUT], 2),
            ("sock_send", &[3, 0, 0, 0, OUT], 4),
        ];
        let mut guest = Guest::new(WASI);
        for (name, args, len) in cases {
            let mut at = |out: i64| {
                let args: Vec<i64> = args
                    .iter()
                    .map(|v| if *v == OUT { out } else { *v })
                    .collect();
                guest.call(name, &args)
            };
            let last = (PAGE - len) as i64;
            assert_ne!(at(last), FAULT, "{name}: the last valid address");
            for out in [last + 1, PAGE as i64, i64::from(i32::MIN), -1] {
                assert_eq!(at(out), FAULT, "{name} at {out}");
            }
        }
    }

    /// `fd_write`・`fd_pwrite` の書いたバイト数と、壊れた並び
    #[test]
    fn b975_writes_to_stdio_check_the_vectors() {
        let mut guest = Guest::new(WASI);
        let mut write = |fd: i64, iovs: &[(u32, u32)], at: usize, len: i64| {
            let mut results = Vec::new();
            for pwrite in [false, true] {
                let memory = guest.memory();
                memory.fill(b'a');
                for (i, (ptr, n)) in iovs.iter().enumerate() {
                    memory[at + i * 8..][..4].copy_from_slice(&ptr.to_le_bytes());
                    memory[at + i * 8 + 4..][..4].copy_from_slice(&n.to_le_bytes());
                }
                let at = at as i64;
                let errno = if pwrite {
                    guest.call_as_is("fd_pwrite", &[fd, at, len, 7, 256])
                } else {
                    guest.call_as_is("fd_write", &[fd, at, len, 256])
                };
                let n = u32::from_le_bytes(guest.memory()[256..260].try_into().unwrap());
                results.push((errno, n));
            }
            assert_eq!(results[0], results[1]);
            results[0]
        };
        let untouched = u32::from_le_bytes(*b"aaaa");
        let page = PAGE as u32;
        assert_eq!(write(1, &[(1024, 5), (2048, 7)], 0, 2), (SUCCESS, 12));
        assert_eq!(write(2, &[(page, 0), (page - 3, 3)], 0, 2), (SUCCESS, 3));
        assert_eq!(write(0, &[(1024, 5)], 0, 1), (BADF, untouched));
        assert_eq!(write(3, &[(1024, 5)], 0, 1), (BADF, untouched));
        // 中身・並びがメモリの外
        assert_eq!(write(1, &[(page - 3, 4)], 0, 1), (FAULT, untouched));
        assert_eq!(write(1, &[(u32::MAX, u32::MAX)], 0, 1), (FAULT, untouched));
        assert_eq!(write(1, &[(1024, 5)], PAGE - 8, 2), (FAULT, untouched));
        assert_eq!(write(1, &[], 0, -1), (FAULT, untouched));
        // 同じ所を何度も指して、メモリの大きさより多く書かせる
        assert_eq!(write(1, &[(0, page), (0, 1)], 0, 2), (FAULT, untouched));
    }

    /// 時計: 0 は壁時計、1 は戻らない時計（どちらも 0 でない）。すぐ返る関数は待たない
    #[test]
    fn b975_clocks_advance_and_waiting_functions_return_at_once() {
        let mut guest = Guest::new(WASI);
        let now = realtime_nanos();
        assert_eq!(guest.call("clock_time_get", &[0, 0, 256]), SUCCESS);
        let real = guest.u64_at(256);
        assert!(real.abs_diff(now) < 60_000_000_000, "{real} {now}");
        let mut last = 0;
        for id in [1, 1, 2, 3, 1] {
            assert_eq!(guest.call("clock_time_get", &[id, 0, 256]), SUCCESS);
            let t = guest.u64_at(256);
            assert!(t > 0 && t >= last, "{t} {last}");
            last = t;
        }
        assert_eq!(guest.call("clock_res_get", &[1, 256]), SUCCESS);
        assert_eq!(guest.u64_at(256), 1);
        assert_eq!(guest.call("fd_fdstat_get", &[2, 256]), SUCCESS);
        assert_eq!(guest.memory()[256], 2);
        assert_eq!(guest.u64_at(264), 64);

        // 時計の購読（1 時間）を渡しても待たない
        let started = Instant::now();
        let memory = guest.memory();
        memory.fill(0);
        memory[16] = 1; // clock id = monotonic
        memory[24..32].copy_from_slice(&3_600_000_000_000u64.to_le_bytes());
        assert_eq!(guest.call_as_is("poll_oneoff", &[0, 64, 1, 256]), SUCCESS);
        assert!(started.elapsed().as_secs() < 60);
    }
}
