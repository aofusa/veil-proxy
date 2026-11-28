# Testing (Developers)

[← Documentation index](README.md) · [日本語](ja/testing.md)

## Testing

Veil includes comprehensive test suites covering unit tests, integration tests, and end-to-end (E2E) tests.

### Test Overview

| Test Type | How to run |
|-----------|------------|
| **Unit Tests** (lib) | `cargo test --lib --features full` |
| **Integration Tests** (`integration_tests` + property + cancellation-safety) | `cargo test --test integration_tests --features full` (and the other test targets under `tests/`) |
| **E2E Tests** (`e2e_tests`) | `./tests/e2e_setup.sh test` |
| **Fuzz Targets** (`cargo fuzz`) | `cargo fuzz run <target>` in `fuzz/` |
| **Benchmarks** | `cargo bench --features full` |

To count the tests, list them: `cargo test --lib --features full -- --list`.

The fuzz targets include `io_uring_executor`, which injects arbitrary pseudo-CQE sequences
into the runtime's completion-dispatch path (`src/runtime/uring/executor.rs`) to assert the op-table
never panics, leaks slots, or runs a drop guard more than once — complementing the
`runtime_cancellation_test` integration test that randomly drops in-flight recv/send/accept/timer
futures on a live ring. Its model also lets a drop guard re-enter the op table, which fails if a guard
ever runs while the table is borrowed. `http2_connection_state` feeds frame sequences to an HTTP/2 server
connection and checks the HPACK table, the number of concurrent streams and the buffered header block
against their limits after every frame; `http_response_parse` checks the upstream response parser and the
chunked decoder (fed whole and byte by byte, strict and lenient agree on where a body ends); `path_norm` and
`h3_field_section` check path normalization and the HTTP/3 request field-section check.

Hot-path discipline (the "no blocking calls on the event loop" rule) is enforced at the AST level
by clippy `disallowed-methods` in [`clippy.toml`](../../clippy.toml): synchronous `std::fs`,
`std::thread::sleep`, and blocking `std::net` sockets are rejected in data-plane code, with
reason-annotated `#[allow]` at the legitimate call sites (offload closures, dedicated threads,
startup/reload cold paths, tests/benches).

The unit tests are run inside the release image build (`docker/Dockerfile.musl` runs
`cargo test --lib --features "${CARGO_FEATURES}"`, `full` by default, and retries once serially if it fails). In addition to the in-repo tests,
two Docker-based external-verification harnesses are provided:

- **[`tools/container_security/`](../../tools/container_security/)** — fuzzing, chaos, h2spec HTTP/2
  conformance, request-smuggling / differential probes, and image/security scanners, run
  against the **full-features** container image. Fuzzing and the malformed-backend mock are
  Rust binaries (no Python); TLS/plaintext probes use `openssl` / bash `/dev/tcp`.
- **[`tools/perf/`](../../tools/perf/)** — `veil:glibc` / `veil:musl` (full features) vs `nginx`
  throughput/latency/CPU/memory comparison, covering both default+http2 tuning and the
  full-only features (compression / cache / buffering / reverse-proxy). See [docs/perf](../perf/).

### Running Tests

#### Unit Tests

```bash
# Run all unit tests
cargo test --lib --features full

# Run specific test module
cargo test --lib --features full wasm::tests

# Run with output
cargo test --lib --features full -- --nocapture
```

#### Integration Tests

```bash
# Run integration tests
cargo test --test integration_tests --features full
```

#### E2E Tests

E2E tests require a running test environment. Use the setup script:

```bash
# Method 1: Automated (recommended) — proxy runs as a host binary
./tests/e2e_setup.sh test

# Method 2: Manual
./tests/e2e_setup.sh start
cargo test --test e2e_tests --features full -- --test-threads=1
./tests/e2e_setup.sh stop

# Cleanup only
./tests/e2e_setup.sh clean
```

**Container mode** — run the exact same E2E suite/config/topology but with the proxy launched
from the **veil container image** (validates the shipped image). Pass `container` (and optionally
`glibc`/`musl`, default `glibc`). Backends run on the host and `--network host` keeps ports/config
identical; omit `container` for the traditional host-binary run.

```bash
# Container E2E with veil:glibc (default image)
./tests/e2e_setup.sh test container

# Container E2E with veil:musl
./tests/e2e_setup.sh test container musl
```

> The container images must be built with full features first
> (`docker build -f docker/Dockerfile.glibc -t veil:glibc --build-arg CARGO_FEATURES='full' .`).

#### Benchmarks

```bash
# Start E2E environment
./tests/e2e_setup.sh start

# Run all benchmarks
cargo bench --features full

# Run specific benchmark
cargo bench --bench throughput --features full
cargo bench --bench latency --features full

# WASM filter overhead (requires the proxy started with the WASM route, e.g. via e2e_setup).
# Compares an identical request through a WASM-filtered route (/wasm/*) vs a plain route (/);
# the keep-alive group amortizes connection cost to isolate the per-request filter overhead.
# Expected order: a few µs to tens of µs per request for a header filter (machine/wasmtime
# dependent). Measure RSS separately with `/usr/bin/time -v`.
cargo bench --bench wasm --features wasm

# Stop environment
./tests/e2e_setup.sh stop

# Or use automated script
./tests/run_bench.sh          # All benchmarks
./tests/run_bench.sh throughput  # Throughput only
./tests/run_bench.sh latency     # Latency only
```

#### Feature-specific end-to-end scripts

Self-contained checks that start their own processes (no shared `e2e_setup.sh` environment):

| What | Command | Covers |
|------|---------|--------|
| Process-level behavior | `cargo test --test standalone_e2e --features full` | `VEIL_OVERRIDE_<n>` (incl. SIGHUP and CLI priority), Kubernetes-Secret style certificate swap, plaintext-only server and `allow_http` / `allow_h2c` / `enable_secure_redirect` (`listen_cleartext`), removed-key errors, listener validation rules, VDS against the reference control plane |
| API library | `tests/api/library_e2e.sh [rust\|grpc\|c\|python\|nonregression\|all]` | Rust showcase (macros, validation, OpenAPI, tower layers, GraphQL, L4 handlers, defaults without config.toml), gRPC interop (Linux: io_uring and epoll), C (shared + static), Python, and that the `full` binary contains no library code. Runs on Linux, macOS, BSD and Windows (Git Bash); see [Platforms](library.md#platforms) |
| ACME | `tests/acme/pebble_e2e.sh` | issuance from Pebble via HTTP-01 and hot reload (needs docker) |
| Containers | `examples/container/e2e.sh` | Docker secrets, environment overrides, certificate rotation, graceful stop (needs a built image) |
| Kubernetes | `tools/k8s/kind-e2e.sh <musl\|glibc> <plain\|istio\|linkerd\|all>` | sidecar in Istio / Linkerd meshes on kind ([kubernetes.md](kubernetes.md)) |
| Service mesh (Istio) | `tools/k8s/mesh-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|gateway\|telemetry\|wasm\|ambient\|observe\|chaos\|all>` | veil as Envoy: sidecars, gateways, waypoint, bookinfo with Kiali / Grafana / Jaeger, chaos ([mesh.md](mesh.md)) |
| Service mesh (Linkerd) | `tools/k8s/linkerd-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|ops\|certs\|viz\|all>` | veil as linkerd2-proxy ([mesh.md](mesh.md)) |
| Gateway API conformance | `tools/k8s/mesh-gateway-conformance.sh <stock\|veil>` | GATEWAY-HTTP profile with Istio's GatewayClass (core and the extended features Istio supports) |
| istiod xDS fixtures | `cargo test --test mesh_istio_fixtures --features mesh-istio` | translates xDS captured with `tools/k8s/mesh-fixtures.sh` (no NACK, key settings) |
| Service mesh benchmark | `tools/k8s/mesh-bench.sh [rounds] [duration]` | veil vs Envoy sidecars with fortio ([mesh.md](mesh.md)) |

### Test Coverage

#### Unit test coverage

- **CIDR/IP Filtering**: IP address filtering, CIDR range validation
- **Rate Limiting**: Sliding window rate limiting, entry management
- **Configuration Parsing**: TOML parsing, default values
- **Load Balancing**: Round Robin, Least Connections, IP Hash algorithms
- **Health Checks**: Server state management, success/failure counting
- **Connection Pooling**: Pool management, timeout validation
- **Cache Management**: Memory/disk cache, key generation
- **HTTP/2**: Frame encoding/decoding, HPACK compression
- **Security**: Security configuration, kernel version detection
- **WASM**: Proxy-Wasm ABI, filter lifecycle, host function callbacks
- **Utilities**: Various helper functions

#### Integration test coverage

- TCP connection handling
- HTTP server responses
- Multiple server coordination
- Dynamic port allocation
- TLS certificate generation
- Configuration file generation
- Port availability utilities

#### E2E test coverage

- **Proxy Core**: Basic requests, health endpoints
- **Header Manipulation**: Add/remove headers, backend ID
- **Load Balancing**: Round Robin distribution
- **Static File Serving**: Index files, large files
- **Compression**: gzip, brotli, priority handling
- **Backend Access**: Direct backend connections
- **Prometheus**: Metrics endpoint
- **Error Handling**: 404 responses
- **HTTP Redirect**: HTTP to HTTPS redirect (a separate veil instance with `listen_cleartext` + `enable_secure_redirect`, `proxy_redirect.toml`, because the main test proxy serves plaintext h2c on its `listen_cleartext`)
- **Concurrency**: Concurrent and sequential requests
- **Performance**: Response time validation
- **Content Types**: HTML, JSON handling
- **Keep-Alive**: Persistent connections
- **Custom Headers**: User-Agent, Host headers

### Environment Cleanup

All test environments are automatically cleaned up:

- **Rust Drop Traits**: Server structs automatically terminate on scope exit
- **Shell Script Traps**: Cleanup on success, failure, or interruption
- **Graceful Shutdown**: SIGTERM → wait → SIGKILL staged termination
- **Process Cleanup**: Automatic cleanup of remaining processes

The cleanup mechanism ensures a clean state after test execution, regardless of test outcome.

### Test Files Structure

```
veil-proxy/
├── src/
│   ├── security.rs      # unit tests
│   ├── cache/           # unit tests
│   ├── http2/           # unit tests
│   └── ...
├── tests/
│   ├── integration_tests.rs  # integration tests
│   ├── e2e_tests/            # E2E tests (main.rs = shared helpers, one file per feature area; F-233)
│   ├── e2e_setup.sh         # E2E environment setup
│   ├── run_bench.sh         # Benchmark automation
│   └── common/
│       └── mod.rs            # Test utilities
└── benches/
    ├── throughput.rs      # Throughput benchmarks
    ├── latency.rs         # Latency benchmarks
    ├── http2.rs           # HTTP/2 benchmarks
    ├── http3.rs           # HTTP/3 benchmarks
    ├── wasm.rs            # WASM filter benchmarks
    ├── tls.rs             # TLS benchmarks
    ├── compression.rs     # Compression benchmarks
    ├── connection_pool.rs # Connection pool benchmarks
    ├── cache.rs           # Cache benchmarks
    ├── load_balancing.rs  # Load balancing benchmarks
    ├── websocket.rs       # WebSocket benchmarks
    ├── memory.rs          # Memory usage benchmarks
    └── routing.rs         # Routing benchmarks
```

### Continuous Integration

| Workflow | When | What |
|---|---|---|
| `ci.yml` | push / pull request to `main` | rustfmt, message lint, clippy (`full` and `full,epoll`), docs, feature-matrix builds, unit and integration tests, the Python docs and `stubtest` on a Linux wheel |
| `bindings.yml` | push / pull request to `main` that touches `src/`, `crates/`, `examples/api/`, `tests/api/`, the manifests or the bundled Swagger UI | `tests/api/library_e2e.sh c` and `python` on macOS (arm64, `macos-14`) and Windows (x86_64, `windows-2022`), and `c` on Linux (`ubuntu-24.04`): the C library (`veil-capi`) and its examples, the Python wheel with its unit tests and E2E (HTTP/1.1, h2c, streaming, async, L4, gRPC, GraphQL) |
| `examples-nightly.yml` | nightly | migration-guide equivalence against nginx and Envoy, the Grafana dashboard |
| `container-security-nightly.yml` | nightly | fuzzing, chaos, h2spec / h3spec, security scans |
| `release.yml` | tag | wheels for every platform, crates, packages, container images (draft release) |

The E2E suite (`./tests/e2e_setup.sh test`) runs locally, not in CI. To reproduce a `bindings` job, run the same
script on that OS (on Windows from Git Bash with `PY3=python`, an HTTP/2-capable curl first on `PATH`, NASM and MSVC
installed).
