# Features

[← Documentation index](README.md) · [日本語](ja/features.md)

## Features

### Core Features
- **Asynchronous I/O**: Efficient I/O processing with custom io_uring runtime (no monoio/tokio dependency in data plane)
- **TLS**: Memory-safe pure Rust TLS implementation with rustls
- **kTLS**: Kernel TLS offload via rustls + a custom kTLS module (Linux 5.15+ and FreeBSD; off by default, see [Platform Support](platforms.md) and [TLS](tls.md))
- **HTTP/2**: HTTP/2 via TLS ALPN negotiation (stream multiplexing, HPACK compression)
- **H2C Server**: HTTP/2 Cleartext (H2C) server support without TLS (Prior Knowledge mode, RFC 7540 Section 3.4)
- **HTTP/3**: QUIC/UDP-based HTTP/3 using quiche (congestion control is set in `[http3]`; GSO/GRO on Linux). On the Linux io_uring backend, receive keeps one `IORING_OP_RECVMSG` waiting on the empty socket and drains queued datagrams with up to `mmsg_batch_size` − 1 non-blocking ones per `io_uring_enter`, and send batches `IORING_OP_SENDMSG` (with GSO) across several SQEs; the Linux `epoll` build and `VEIL_H3_MULTISHOT=0` use POLL + `recvmmsg`/`sendmmsg`. See [HTTP/3 Support](protocols.md#http3-support). 1-RTT connection establishment (0-RTT data is accepted, but requests are processed only after the handshake completes)
- **Fast Allocator**: veil's own thread-per-core allocator **veil-alloc** (`full` on unix; returns freed memory to the OS when workers go idle), tuned mimalloc (default features and Windows `full-windows`), the system allocator (macOS `full-macos`) or tuned libc jemalloc (FreeBSD) — see [Memory Allocators](performance.md#memory-allocators)
- **Fast Routing**: O(log n) path matching with Radix Tree (matchit)

### Proxy Features
- **Connection Pool**: Latency reduction through backend connection reuse (HTTP/1.1, HTTPS, and **H2C/HTTP-2** backends). **HTTP/2 upstreams are multiplexed**: many downstream requests share one upstream connection, honoring the peer's `SETTINGS_MAX_CONCURRENT_STREAMS` (a second connection is opened when one is full) and GOAWAY; request bodies obey connection- and stream-level flow control, and a slow client stops the upstream instead of growing memory. Refused or GOAWAY'd streams, and idempotent requests that fail before the response head, are retried once. Used by the HTTP/1.1, HTTP/2 and HTTP/3 front ends for `use_h2c` upstreams and, through ALPN, for HTTPS upstreams: `http2 = "auto"` (default) offers `h2, http/1.1` for requests from HTTP/2 and HTTP/3 clients and uses HTTP/2 when the backend picks it (HTTP/1.1 clients keep HTTP/1.1), `"on"` requires it, `"off"` keeps HTTP/1.1 (see [Routing](routing.md))
- **Load Balancing**: Request distribution to multiple backends (Round Robin/Least Connections/IP Hash/Weighted/Consistent Hash)
- **Health Check**: Automatic failover with HTTP/TCP/gRPC active health checks (HTTP with status code validation, TCP connect-only, gRPC Health Checking Protocol)
- **L4 Stream Proxy**: TCP and UDP load balancing with Round Robin/LeastConn, TLS passthrough (TCP), zero-copy `splice(2)` kernel forwarding for TCP (no userspace buffer), UDP session-table forwarding with idle-timeout eviction, connection/session limiting (requires `l4-proxy` feature)
- **Circuit Breaker**: Per-server circuit breaker (Closed→Open→HalfOpen), outlier detection/ejection (requires `metrics` feature; request retry is not implemented)
- **Proxy Cache**: In-memory response caching shared by HTTP/1.1, HTTP/2 and HTTP/3 clients (ETag/304, stale-while-revalidate, stale-if-error). Each route's `max_memory_size` is the limit of its store (routes with the same value share one store; 100 MB by default), kept when a response is stored; the disk cache is not available yet
- **Cache Purge Admin API**: Cache invalidation via HTTP (`PURGE` method or `POST /__admin/cache/purge`) with exact/prefix/glob/all modes and Bearer token auth
- **Buffering Control**: Response buffering to prevent slow clients from blocking backends (Streaming/Full/Adaptive modes)
- **WebSocket Support**: Bidirectional proxy with Upgrade header detection. Over HTTP/2 and HTTP/3 (extended CONNECT) it needs `enable_connect_protocol = true` (default `false`); the upstream connection is always HTTP/1.1
- **H2C Client**: HTTP/2 backend connection without TLS (gRPC support)
- **Header Manipulation**: Add/remove request/response headers (X-Real-IP, HSTS, etc.)
- **Redirect**: 301/302/307/308 HTTP redirects (with path preservation option)
- **SNI Configuration**: Specify SNI name when connecting to HTTPS backends via IP (virtual host support)
- **Per-route traffic control**: fixed responses (`type = "Respond"`), weighted splits across upstreams (canary), fault injection (abort) and CORS for preflights and actual responses (`[route.traffic]`, see [Routing](routing.md))
- **Upstream mTLS**: client certificate, trust anchors and expected SANs (e.g. SPIFFE IDs) per upstream (see [TLS](tls.md))

### HTTP Processing
- **Keep-Alive**: Full HTTP/1.1 Keep-Alive support
- **Chunked Transfer**: RFC 7230 compliant chunked decoder (state machine based)
- **Via Header**: RFC 7230 Section 5.7.1 compliant Via header insertion for proxy chain tracking
- **100 Continue**: RFC 7231 Section 5.1.1 compliant Expect: 100-continue handling
- **Host Validation**: RFC 9112 Section 3.2 compliant mandatory Host header check for HTTP/1.1 (a request without `Host` gets 400). An HTTP/1.0 request without `Host` is accepted and routed with an empty host: routes with a `host` condition do not match it, routes without one do. An HTTP/1.0 connection stays open only when the request carries `Connection: keep-alive`
- **HTTP/1.0 responses**: a relayed response to an HTTP/1.0 request never carries `Transfer-Encoding`. A response whose length is unknown ends when veil closes the connection, even with `Connection: keep-alive`; on a connection that stays open the response carries `Connection: keep-alive`. `Expect: 100-continue` gets no `100 Continue`, a request with `Transfer-Encoding` closes the connection after its response, and an upstream response with a transfer coding other than `chunked` is answered with 502
- **Hop-by-hop Headers**: RFC 7230 Section 6.1 compliant header stripping (Connection, Keep-Alive, TE, etc.)
- **Range Requests**: RFC 7233 compliant Range header parsing and 206 Partial Content support
- **TE Header**: RFC 7230 Section 4.3 compliant TE header parsing (trailers support)
- **Buffer Pool**: Thread-local buffer pool with configurable sizes (reduces memory allocation overhead)
- **Response Compression**: Dynamic Gzip/Brotli/Zstd compression with Accept-Encoding negotiation

### Performance
- **CPU Affinity**: Worker threads are not pinned to CPU cores by default; `[performance] cpu_affinity = "cores"` pins them (see [CPU Affinity](performance.md#cpu-affinity))
- **CBPF Distribution**: Flow hash-based (4-tuple) worker selection with SO_REUSEPORT, using a classic BPF program attached to the kernel's SO_REUSEPORT group, pinning each connection to a fixed worker (Linux 4.6+; `reuseport_balancing = "cbpf"`, default `kernel`). On HTTP TCP listeners, connection concentration (on by default) replaces it while active; see [SO_REUSEPORT CBPF Load Balancing](performance.md#so_reuseport-cbpf-load-balancing)
- **OpenFileCache**: File metadata cache that reduces system calls (open, metadata, mime type) for static file serving. On a cache miss, the blocking lookups and disk reads run on a dedicated offload thread pool (completion signaled via `eventfd` + `POLL_ADD`) so the io_uring event loop never blocks
- **Static Content Cache** (off by default): `[static_file_cache]` / `[route.static_file_cache]` keep file bodies in memory for the paths that cannot use `sendfile(2)` (HTTP/2, HTTP/3, HTTP/1.1 over userspace TLS); a hit costs no system call, no allocation and no offload round trip. HTTP/1.1 with kTLS, and plaintext HTTP/1.1 on FreeBSD, always use `sendfile(2)`. See [Static Content Cache](compression-cache.md#static-content-cache-and-compressed-variants)
- **Static Compressed Variant Cache** (off by default, follows `[static_file_cache]`): compressed results of File routes are cached by path, encoding and compression level, so HTTP/2 and HTTP/3 static serving does not recompress the same file on every request. There is no separate switch; entries are dropped together with the body entry, so a stale compressed body is never served
- **HTTP/2 Response Streaming**: Non-compressed responses are forwarded to the HTTP/2 client as DATA frames while the backend body arrives (both `Content-Length` and `Transfer-Encoding: chunked`). Each DATA frame obeys HTTP/2 flow control, so backpressure follows the client's receive rate and memory does not grow with the payload size
- **HTTP/2 Send Frame Coalescing**: All frames of one response (HEADERS, DATA and gRPC trailers) are appended to one per-connection buffer and sent with a single write, so a minimal response costs one write and HEADERS never reach the wire before the first DATA
- **HTTP/2 Request Streaming (uploads)**: For eligible proxied uploads the backend connection is opened as soon as the request HEADERS arrive, and each DATA frame is forwarded without buffering the body; a slow backend throttles the client through flow control (see [Streaming Requests and Responses](protocols.md#streaming-requests-and-responses))
- **HTTP/2 Stream Multiplexing**: Requests on one HTTP/2 connection are processed concurrently, so one slow backend response does not stall the other streams of the connection
- **Batched io_uring submission**: On the Linux io_uring backend, the operations queued during one worker iteration are submitted by the single `io_uring_enter` that parks the worker
- **WASM gRPC calls**: `proxy_grpc_call` / `proxy_grpc_stream` / `proxy_grpc_send` run on a dedicated thread over a per-upstream HTTP/2 connection pool, and each message is delivered as it arrives (see [Wasm](wasm.md))
- **HTTP/3 Streaming (both directions)**: Eligible proxied requests stream both ways with bidirectional backpressure, h2c upstreams are relayed full duplex (client-streaming and bidirectional gRPC work), and buffered requests never block the other connections of the worker (see [Streaming and Upstream Connections](protocols.md#streaming-and-upstream-connections))

### Operations
- **Graceful Shutdown**: Safe termination via SIGINT/SIGTERM
- **Graceful Reload**: Hot reload configuration via SIGHUP (zero downtime)
- **TLS Certificate Hot Reload**: Zero-downtime certificate rotation via mtime detection + ArcSwap; existing connections use old cert, new handshakes pick up new cert automatically. **Covers HTTP/1.1, HTTP/2, and HTTP/3 (QUIC/quiche)**; for HTTP/3, the private-key PEM copy held for the reload is zeroed once all workers have applied the update
- **Panic Recovery**: Connection-level panic catching to recovery worker thread (only affected connection terminates)
- **Async Logging**: High-performance async logging with ftlog
- **Config Validation**: Detailed configuration file validation at startup
- **Prometheus Metrics**: Export request counts, latency, active connections, upstream health, circuit breaker state, connection pool stats, gRPC/WASM durations, etc. via metrics endpoint (requires configuration, disabled by default); runtime enable/disable without restart
- **OpenTelemetry (OTLP/HTTP)**: Push Prometheus metrics to any OTLP-compatible collector (Grafana Tempo, Jaeger, etc.) via a dedicated std thread — fully tokio-free (requires `opentelemetry` feature)

- **VDS (Veil Discovery Service)**: a control plane pushes routes, upstreams and the runtime values that the node allows with xDS-style long polling, versions and ACK/NACK; applied through the normal hot-reload path (requires `vds`, included in `full*`; see [VDS](vds.md))
- **ACME**: automatic issuance and renewal of TLS certificates over HTTP-01 (Let's Encrypt etc.) with a temporary self-signed certificate at first start and zero-downtime hot reload (requires `acme`, included in `full*`; see [ACME](acme.md))

### Security
- **HTTP to HTTPS Redirect**: Automatic 301 redirect from HTTP to HTTPS
- **Connection Limit**: Global concurrent connection limit
- **Rate Limiter**: Sliding window rate limiting
- **IP Restriction**: IP address filtering with CIDR support
- **Client certificates**: `[tls] client_auth` / `client_ca`, and `client_allowed_sans` to accept only listed identities, on HTTP/1.1, HTTP/2 and HTTP/3 (see [TLS](tls.md))
- **JWT**: `[route.jwt]` verifies tokens (RS/PS/ES, `iss`, `aud`, `exp`) and claim conditions; 401 / 403 otherwise (requires `jwt`, included in `full*`; see [Security](security.md))
- **Privilege Dropping**: Drop to unprivileged user after root startup
- **seccomp Filter**: BPF-based system call restriction with argument checks (no PROT_EXEC for mmap/mprotect, socket families, ioctl requests, prctl options, no namespaces for clone) (optional)
- **io_uring Opcode Restrictions**: `IORING_REGISTER_RESTRICTIONS` applied at ring creation to allow only necessary opcodes (ACCEPT/RECV/SEND/SENDMSG/CONNECT/TIMEOUT/SPLICE/POLL_ADD)
- **Landlock Sandbox**: Filesystem access restriction (Linux 5.13+)
- **systemd Sandbox**: Namespace isolation and system call restriction support

### API Server Library

veil can be embedded as a library to write API servers in Rust, C or Python (see [API server library](library.md)). These
features are in neither `default` nor `full*`, so the proxy binary contains no library code:

| Feature | Description |
|---------|-------------|
| `handler` | native `Handler` routes, `Request`/`Response`, configuration builder, library default configuration (plaintext HTTP/1.1 + h2c on `127.0.0.1:8080`, loopback only, no TLS needed) |
| `macro` | `#[veil::route]`, `#[veil::main]`, `#[veil::l4_handler]`, `#[derive(veil::Schema)]` |
| `openapi` | OpenAPI 3.1 generation, `/openapi.json`, Swagger UI, FastAPI-style 422 validation |
| `tokio-compat` | tokio-free tokio compatibility layer: tokio-based libraries run on veil's runtime (part of `api`) |
| `tokio-compat-bridge` | alternative to `tokio-compat` that bundles a tokio runtime (mutually exclusive with `tokio-compat`) |
| `l4-handler` | TCP/UDP handlers written as Rust functions on `[[l4]]` listeners |
| `grpc-handler` | gRPC server (messages encoded by your codec; prost through `veil-build`) |
| `api-core` | all of the above except `tokio-compat` / `tokio-compat-bridge` |
| `api` | `api-core` + `tokio-compat` |

C (`crates/veil-capi`, `libveil.so`/`libveil.a`) and Python (`crates/veil-python`) bindings are separate crates built on the same code.

### Service mesh data plane

veil can replace the mesh proxy (Istio's Envoy, Linkerd's linkerd2-proxy; see [Service mesh data plane](mesh.md)).
These features are in neither `default` nor `full*` (Linux only):

| Feature | Description |
|---------|-------------|
| `mesh` | the mesh engine (transparent interception, mTLS, HTTP/1.1 / HTTP/2 / L4, the mesh model) |
| `mesh-istio` | `mesh` + Envoy compatibility (bootstrap, Delta ADS / SDS, Envoy's admin API) — started as `envoy` |
| `mesh-linkerd` | `mesh` + linkerd2-proxy compatibility (identity, destination, policy, tap) — started as `linkerd2-proxy` |

Add `wasm` for Istio's WasmPlugin and `epoll` for containers (the default container seccomp profile rejects io_uring).
