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
`h3_field_section` check path normalization and the HTTP/3 request field-section check; `h3_priority` checks the
reader of the HTTP/3 request priority (RFC 9218 `priority` header and PRIORITY_UPDATE value); `crl_scope` checks
the readers that match certificates to certificate revocation lists.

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
  throughput/latency/CPU/memory comparison over container-to-container networking. The clients are
  HTTP/1.1 (`wrk`), HTTP/2 (`h2load`), **HTTP/3 (QUIC-enabled `h2load`)** and **gRPC / WebSocket
  (`grafana/k6`)**. Besides the default+http2 tuning matrix (2⁴ = 16 orthogonal configs), per-feature
  showcase configs layer a single feature on a shared baseline to measure its overhead
  (compression / cache / buffering / reverse-proxy / **wasm / metrics / access-log / rate-limit / admin /
  opentelemetry / l4-proxy / http3 / grpc / websocket**, `h2_1_feat_*` / `h2_0_feat_l4`). A **full protocol ×
  feature matrix** (`h2_1_proxy_*` / `h3_file_*` / `h3_proxy*` / `grpc_h2_*` / `grpc_h3*`) layers each feature
  onto Proxy / HTTP/3 / gRPC (over H2/H3) routes; scope a run with `CONFIG_GLOB` (e.g. `CONFIG_GLOB='h3_*'`).
  gRPC over HTTP/3 is skipped (`NA`) because k6 has no native client for it. The HTTP/3 client needs a
  QUIC-enabled h2load (`docker build -t local/h2load-h3:latest tools/perf/h2load-http3`; http3 is skipped if
  absent); gRPC / WebSocket use `grafana/k6` against `moul/grpcbin` / `jmalloc/echo-server` upstreams. HTTP/3
  mmsg batching requires `recvmmsg` / `sendmmsg` in the Docker seccomp allowlist
  (`docker/assets/security/seccomp.json` ships with them). Results are summarized in
  [docs/perf/README.md](../perf/README.md); a local run writes `tools/perf/results/results_raw.tsv`
  (see [`tools/perf/README.md`](../../tools/perf/README.md)). To measure your own deployment,
  see [Benchmarking](performance.md#benchmarking).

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
| API library | `tests/api/library_e2e.sh [rust\|grpc\|upgrade\|websocket\|autobahn\|kit\|c\|c-kit\|python\|production\|nonregression\|external\|all]` (default `all`) | Builds and starts the Rust showcase, the C example (shared and static) and the Python examples and calls them with curl: routing, validation, OpenAPI, tower layers, L4 echo, streaming, HTTP/1.1 and h2c, defaults without `config.toml`, and GraphQL with SSE subscriptions (`examples/api/rust-graphql`). `grpc`: gRPC interoperability against `examples/api/rust-grpc` (Linux: io_uring and epoll builds). `websocket`: handshake, echo, fragmentation, pipelining, protocol errors, 2,000 connections (`WS_E2E_CONNS=16384` for more), reconnect churn, graceful shutdown with 1001, plaintext, TLS and kTLS, and the Autobahn TestSuite fuzzingclient when docker and `crossbario/autobahn-testsuite` are available. `upgrade`: HTTP/1.1 protocol upgrade of a handler (`examples/api/rust-websocket`; the same request on h2c and HTTP/2 gets 400). `c-kit`: the C helpers kit (`examples/api/c-kit`). `python`: the same WebSocket checks and Autobahn 1.*–7.* against `examples/api/python-websocket`, plus 2,000 concurrent `await asyncio.sleep(1)` requests (`PY_E2E_SLEEPERS` for more), lifespan and the upgrade. `nonregression`: the `full` binary contains no library code. `kit`: the Rust kit (`examples/api/rust-kit`) and the tower examples (`examples/api/rust-tower-recipes`). `production`: the recommended production settings (`examples/api/production`) read from Rust and Python. `autobahn`: only the Autobahn TestSuite fuzzingclient of `websocket`. `external` (Linux only, not part of `all`): builds a project outside the repository that depends on veil by path, without and with an `[env]` in `.cargo/config.toml`, checks that quiche links the prefixed or the unprefixed aws-lc symbols to match, that nothing depends on `boring` and that there is one `aws-lc-sys`, and checks its HTTP/1.1, HTTP/2 (TLS) and HTTP/3 responses (the HTTP/3 check runs curl from a docker image, `alpine/curl-http3` by default; `H3_CURL_IMAGE` changes it). The script runs on Linux, macOS, FreeBSD, OpenBSD, NetBSD and Windows (Git Bash) and picks the `full*` feature set of the system; it needs cargo, a C compiler and make (GNU make on BSD; MSVC on Windows), curl with HTTP/2, openssl, protoc (for gRPC) and python3 (set `PY3` when it has another name, e.g. `PY3=python` on Windows). See [Platforms](library.md#platforms). Unit tests: `cargo test --lib --features full,api`, `cargo test -p veil-capi-core -p veil-capi-helpers`, and `tests/test_binding.py` and `tests/test_aio.py` for Python |
| ACME | `tests/acme/pebble_e2e.sh` | issuance from Pebble via HTTP-01 and hot reload (needs docker) |
| Containers | `examples/container/e2e.sh` | Docker secrets, environment overrides, certificate rotation, graceful stop (needs a built image) |
| Kubernetes | `tools/k8s/kind-e2e.sh <musl\|glibc> <plain\|istio\|linkerd\|all>` | sidecar in Istio / Linkerd meshes on kind ([kubernetes.md](kubernetes.md)). Creates a kind cluster, loads the image, installs the mesh, deploys the overlay and checks connectivity (HTTP/1.1 and h2c), mTLS evidence (Istio XFCC SPIFFE ID / Linkerd `l5d-client-id`), rejection of a client outside the mesh (Istio STRICT), veil's TLS from the Secret and its hot reload on Secret update, `VEIL_OVERRIDE_<n>`, a route added through VDS (gRPC stream through the mesh, reconnect after the control plane restarts) and graceful shutdown after SIGTERM. Needs docker, kind, kubectl, istioctl, linkerd and openssl; with snap-packaged docker the script keeps temporary files under `target/tmp` (snap docker cannot read `/tmp`) |
| Helm chart | `tools/release/helm-kind-test.sh <veil-image>` (e.g. `ghcr.io/aofusa/veil:musl-v<version>`) | installs `deploy/helm/veil` on kind: default values (`helm test`, `/` and h2c return 200 through port-forward, access log, the Pod's `securityContext`); an upgrade with TLS, HTTP/3, metrics, ServiceMonitor and dashboard values (the Pod is replaced, HTTPS and `/__metrics` answer); an upgrade with your own config (`--set-file config`) |
| Grafana dashboard | `tools/grafana/test-dashboard.sh [veil-image]`; `python3 tools/grafana/gen_dashboard.py [--check]` | the script runs `gen_dashboard.py --check`, starts the `examples/grafana` compose example (needs docker), sends traffic and queries every panel's expression in Prometheus: the panels of the enabled features must return data, so a renamed metric or label fails it. `examples/grafana/veil-overview.json` (and the copy under `deploy/helm/veil/dashboards/`) is generated by `gen_dashboard.py`: edit the generator and rerun it instead of editing the JSON |
| Service mesh (Istio) | `tools/k8s/mesh-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|gateway\|telemetry\|wasm\|ambient\|observe\|chaos\|all>` | veil as Envoy: sidecars, gateways, waypoint, bookinfo with Kiali / Grafana / Jaeger, chaos ([mesh.md](mesh.md)). `observe` runs bookinfo with Prometheus, Kiali, Grafana and Jaeger (Istio's samples/addons) and checks the Kiali graph (every edge with the mTLS lock), the Istio dashboards' panel queries, a trace across all four services, `istioctl analyze`, Pod start-up time and SIGTERM draining. `chaos` restarts and stops istiod under load, deletes destination Pods and kills the proxy process |
| Service mesh (Linkerd) | `tools/k8s/linkerd-e2e.sh <stock\|veil\|mixed> <smoke\|tasks\|ops\|certs\|viz\|all>` | veil as linkerd2-proxy ([mesh.md](mesh.md)). `viz` checks `linkerd viz` with emojivoto and booksapp |
| Gateway API conformance | `tools/k8s/mesh-gateway-conformance.sh <stock\|veil>` | GATEWAY-HTTP profile with Istio's GatewayClass (core and the extended features Istio supports) |
| istiod xDS fixtures | `cargo test --test mesh_istio_fixtures --features mesh-istio` | translates xDS captured with `tools/k8s/mesh-fixtures.sh` (no NACK, key settings) |
| Service mesh benchmark | `tools/k8s/mesh-bench.sh [rounds] [duration]`, `tools/k8s/linkerd-bench.sh [rounds] [duration]` | veil vs Envoy (Istio) and vs linkerd2-proxy (Linkerd) sidecars with fortio, client and server proxies, alternating rounds ([mesh.md](mesh.md)) |
| Syscalls per intercepted connection | `tools/k8s/mesh-syscalls.sh [image] [connections]` | counts the syscalls veil makes per transparently intercepted connection (strace) |

`mesh-e2e.sh` and `linkerd-e2e.sh` take a mode as their first argument (`mesh-gateway-conformance.sh` takes `stock` or `veil`): `stock` runs the same checks with the stock proxies (to validate
the script), `veil` with veil, and `mixed` makes some workloads veil and the rest stock so traffic crosses both ways.
They need kind, kubectl, istioctl and linkerd. `tools/k8s/mesh-fixtures.sh` captures istiod's xDS into
`tests/fixtures/istio/<version>/`, which `mesh_istio_fixtures` translates.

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
│   ├── e2e_tests/            # E2E tests (main.rs = shared helpers, one file per feature area)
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
| `ci.yml` | push / pull request to `main` | rustfmt, message lint, clippy (`full`, `full,epoll` and `full` with the mesh features, and with every feature off), docs, feature-matrix builds, unit and integration tests, the property, Proxy-Wasm conformance and runtime cancellation tests, the mesh unit tests and xDS fixtures, the Python docs and `stubtest` on a Linux wheel |
| `bindings.yml` | push / pull request to `main` that touches `src/`, `crates/`, `examples/api/`, `tests/api/`, the manifests or the bundled Swagger UI | `tests/api/library_e2e.sh c` and `python` on macOS (arm64, `macos-15`) and Windows (x86_64, `windows-2022`), and `c` on Linux (`ubuntu-24.04`): the C library (`veil-capi`) and its examples, the Python wheel with its unit tests and E2E (HTTP/1.1, h2c, streaming, async, L4, gRPC, GraphQL) |
| `examples-nightly.yml` | nightly | migration-guide equivalence against nginx and Envoy, the Grafana dashboard |
| `container-security-nightly.yml` | nightly | fuzzing, chaos, h2spec / h3spec, security scans; the unit tests (`cargo test --lib`) and clippy on Windows (`windows-2022`, `full-windows`) and macOS (`macos-15`, `full-macos`) |
| `release.yml` | tag | wheels for every platform, crates, packages, container images (draft release) |

The E2E suite (`./tests/e2e_setup.sh test`) runs locally, not in CI. To reproduce a `bindings` job, run the same
script on that OS (on Windows from Git Bash with `PY3=python`, an HTTP/2-capable curl first on `PATH`, NASM and MSVC
installed).
