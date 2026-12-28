//! Host Functions for Proxy-Wasm v0.2.1
//!
//! Implements all required host functions exposed to WASM modules.

pub(crate) mod abi;
mod buffers;
#[cfg(test)]
mod empty_value_tests;
mod emscripten;
mod foreign;
// F-160: GrpcMetadataBlob/GrpcMetadataIter を grpc_executor.rs・context.rs から
// 参照できるよう pub(crate) にする（従来はホスト関数登録のみで完結していた）。
pub(crate) mod grpc;
#[cfg(feature = "grpc")]
pub mod grpc_executor;
#[cfg(feature = "grpc")]
mod grpc_pool;
#[cfg(feature = "grpc")]
mod grpc_tls;
mod headers;
mod http_call;
pub(super) mod logging;
pub(crate) mod metrics;
mod properties;
mod shared_data;
mod shared_queue;
mod stream;
mod wasi;

use wasmtime::Linker;

use super::context::HostState;
pub(super) use shared_queue::take_registered_queue;

/// Add all Proxy-Wasm host functions to the linker
pub fn add_host_functions(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
    logging::add_functions(linker)?;
    headers::add_functions(linker)?;
    buffers::add_functions(linker)?;
    stream::add_functions(linker)?;
    properties::add_functions(linker)?;
    http_call::add_functions(linker)?;
    shared_data::add_functions(linker)?;
    shared_queue::add_functions(linker)?;
    grpc::add_functions(linker)?;
    foreign::add_functions(linker)?;
    metrics::add_functions(linker)?;
    wasi::add_functions(linker)?;
    emscripten::add_functions(linker)?;

    Ok(())
}
