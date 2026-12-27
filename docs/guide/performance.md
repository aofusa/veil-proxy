# Performance Tuning & Benchmarking

[← Documentation index](README.md) · [日本語](ja/performance.md)

## Performance Tuning

### Worker Thread Count

Configure worker thread count in the `[server]` section of `config.toml`.

```toml
[server]
listen = "0.0.0.0:443"
threads = 0  # If unspecified or 0, uses same number as CPU cores
```

| Setting | Behavior |
|---------|----------|
| Unspecified | Same number of threads as CPU cores |
| `threads = 0` | Same number of threads as CPU cores |
| `threads = 4` | Start with 4 threads |

- Worker threads are not pinned to CPU cores by default; see [CPU Affinity](#cpu-affinity)
- Recommend setting lower in memory-constrained environments
- `0` / unspecified honors the cgroup CPU quota (`cpu.max` / `cpu.cfs_quota_us`): a container started with `--cpus 0.25` gets 1 worker, not one per host core

### Memory Footprint

Typical figures in a 1-worker TLS container (`--cpus 0.25`; measured with v0.8.0):

| | Typical |
|---|---|
| Idle process (anon) | ~10 MB |
| Idle keep-alive TLS connection | ~33 KB |
| Peak under `wrk -c400` (static, TLS) | ~58 MB |

- A keep-alive connection waiting for its next request holds no read buffer: it waits for readiness first and borrows the 64 KB buffer only when data has arrived. The request accumulation buffer starts at 8 KB and is returned to a per-thread pool while the connection is idle.
- With io_uring, right after a response on a plaintext HTTP/1.1 connection, veil reads the next request directly into the 8 KB accumulation buffer for up to `[performance] keepalive_direct_read_ms` (default 20 ms). A client that sends its next request within that window is served with one `RECV` instead of `POLL_ADD` + `RECV`, without copying from a read buffer (+7–8% requests/s for small API responses). After the window the read is cancelled, the buffer goes back to the pool and the connection waits without a buffer as above. `0` turns this off. TLS connections and the reactor backends (epoll, kqueue, WSAPoll) always wait first.
- Per-thread buffer pools are allocated lazily and capped (64 entries each).
- In the default-feature Linux build, mimalloc arenas are not eagerly committed (`arena_eager_commit = 0`, set before `main`), which keeps ~15 MB less memory resident with no measurable throughput cost. Set `MIMALLOC_ARENA_EAGER_COMMIT` in the environment to override. See [Memory Allocators](#memory-allocators) for the allocator in each build.
- Sizing guide: a 64 MB container sustains 600 idle TLS connections plus 400 active ones. Use `[security] max_concurrent_connections` to bound memory in smaller containers.

### Memory Allocators

| Platform / build | Global allocator | Tuning |
|---|---|---|
| Linux, `--features full` (and `full-container`) | **veil-alloc** (recommended) | built for veil's thread-per-core workers, see below |
| Linux, default features | mimalloc v3 | `arena_eager_commit = 0`, `purge_delay = 250` ms (set before `main`; `MIMALLOC_*` env vars override) |
| FreeBSD (`full-freebsd`) | libc `malloc(3)` (jemalloc) | `dirty_decay_ms:1000,muzzy_decay_ms:0,retain:false,lg_tcache_max:16` via the `malloc_conf` symbol (`MALLOC_CONF` / `/etc/malloc.conf` override) |
| OpenBSD / NetBSD | libc `malloc(3)` | — |
| Windows (`full-windows`) | mimalloc v3 | idle hook (`mi_collect`) |
| macOS release builds (`full-macos`) | system allocator (libmalloc) | — |

All allocators are driven by an **idle hook**: a worker's accept loop times out every second when no
connection arrives (and the HTTP/3 loop times out when idle), and at that point veil asks the active
allocator to return freed memory to the OS (veil-alloc's collect, mimalloc's `mi_collect`, or jemalloc
`thread.tcache.flush` + `arena.<all>.decay`). Without it, mimalloc and jemalloc only purge when they
are called again, so a worker that goes idle after a burst would keep its peak RSS.

**veil-alloc** is a thread-local, size-class, per-page free-list allocator:

- The fast paths are a pop / push on the current page's free list with no lock or atomic. Because
  `GlobalAlloc` passes the size on free, there is no per-block header and no pointer→size lookup.
- 4 MiB segments of 64 KiB slots; 52 size classes up to 256 KiB, slot-sized spans up to 1 MiB, larger
  requests are `mmap`ed and `munmap`ed on free.
- Frees from other threads (logger, offload pool, channels) are pushed lock-free onto the owner's list
  and drained by the owner.
- Emptied spans are kept resident for `VEIL_ALLOC_PURGE_DELAY_MS` (default 1000) and then `madvise`d
  away; resident-but-free memory per heap is capped (`VEIL_ALLOC_DIRTY_MAX_MB`, default 16); at most
  `VEIL_ALLOC_SEGMENT_CACHE` (default 8) empty segments are cached process-wide.
- A thread's heap is handed to the next thread when it exits, so thread churn does not grow memory;
  global locks are taken around `fork(2)`.
- Prometheus (with `metrics`): `veil_allocator_bytes{state="active|dirty|huge|purged_total"}` and
  `veil_allocator_count{kind="segments|cached_segments|heaps|abandoned_heaps|remote_frees_total"}`.

The idle RSS depends mostly on `[logging] channel_size`: ftlog preallocates every slot of the channel, so a larger
value raises resident memory in proportion (the default is 16384). To compare allocators or allocator settings on
your own workload, use the interleaved A/B, soak and leak scripts in [`tools/perf/`](../../tools/perf/README.md);
compare RSS over time and CPU time per request as well as throughput.

### SO_REUSEPORT CBPF Load Balancing

#### Overview

When multiple worker threads listen on the same port using SO_REUSEPORT, the Linux kernel distributes connections by default using a 4-tuple hash (source/destination IP and port). In CBPF mode, a custom BPF program is attached to the kernel that selects a worker based on the flow hash (`skb->hash`, computed from the 4-tuple: source/destination IP and port), falling back to the receiving CPU when the hash is not yet computed. This is an option for pinning connections from many clients to a fixed worker; it is not a default recommendation — the default remains `kernel`.

#### Effects

| Aspect | Kernel (default) | CBPF |
|--------|------------------|------|
| Distribution Key | 4-tuple hash (src/dst IP and port) | flow hash (4-tuple), falls back to receiving CPU |
| Same Connection | Fixed for the connection's lifetime | Always same worker |
| CPU Cache Efficiency | Medium | Comparable (both keep a connection on one worker) |
| TLS Session Resumption | Medium | Comparable |

> **Note:** the kernel default already hashes the 4-tuple, so in practice `"cbpf"`
> behaves very close to `"kernel"`. The mode exists so that the selection policy is
> expressed by a classic BPF program you control (attached to the SO_REUSEPORT group and run by the kernel), and so it can fall back to the receiving CPU when
> `skb->hash` is unavailable.

On an HTTP TCP listener, connection concentration (on by default, see below) replaces the CBPF program of `reuseport_balancing` while it is active. `reuseport_balancing` takes effect when `concentrate_connections = false`, when the listener has fewer than three workers, on `[[l4]]` listeners, and when the concentration program could not be attached.

#### Configuration

```toml
[performance]
# "kernel" = kernel default [default]
# "cbpf"   = flow hash-based CBPF (4-tuple; pins each connection to a fixed worker)
reuseport_balancing = "cbpf"
```

#### Requirements

- **Linux 4.6 or higher** (SO_ATTACH_REUSEPORT_CBPF support)
- Automatically falls back to kernel default if CBPF attach fails

### Connection Concentration (Linux)

#### Overview

When every worker receives connections, each one handles a few requests and then sleeps until the next one
arrives. Waking up and going back to sleep costs more than the request itself on small responses: with 100
HTTP/1.1 connections spread over 16 workers, more than half of the CPU per request was spent there. Veil therefore
sends new connections to only as many workers as the load needs (HTTP TCP listeners on Linux, on by default).

Every 100 ms a control thread reads each worker's busy time and request rate and decides how many workers
(N) receive new connections. It replaces the CBPF program of the listener's SO_REUSEPORT group, so new
connections go to the first N workers; accepting never stops.

- At start, when the load pauses (no requests for 0.5 seconds, or at once when no connection is left), and when the
  number of connections suddenly doubles, all workers receive connections, so a burst of HTTP/2 connections after a
  pause is spread over every worker. When the load comes back after a pause without such a jump, N goes back to its
  value before the pause at once; if the connections on the other workers do not move (HTTP/2, WebSocket), all
  workers keep receiving connections.
- When the active workers are mostly idle, N is reduced (by at most half at a time) and the change is kept only
  if throughput does not drop.
- When the active workers are saturated, or busy enough that more workers might help (for example a proxy that
  waits for its upstream), N is increased by half and the change is kept only if throughput rises by 5% or more.
  Failed attempts are retried at growing intervals. The intervals start over when the load changes (the number of
  connections doubles or halves, or there is no load for 5 seconds), so a failed attempt during a short warm-up
  does not hold back the load that follows.
- N never goes below a quarter of the workers (at least 2).

Existing HTTP/1.1 keep-alive connections follow a change: the workers that hand connections over answer the next
response with `Connection: close`, and the client reconnects to the new set. HTTP/1.1 connections that pipeline
requests are not moved (the client has usually sent more requests that a close would drop), nor are HTTP/2
connections (when they cannot move, the change is undone). The number of active workers is exported as
`veil_proxy_active_workers{listener}`.

#### Configuration

```toml
[performance]
# true = concentrate connections (HTTP TCP listeners on Linux) [default]
# false = always spread new connections over all workers
concentrate_connections = true
```

While enabled, the listener's steering program replaces `reuseport_balancing`. UDS listeners, `[[l4]]` listeners and HTTP/3 (UDP) are
not affected. If the program cannot be attached (for example a seccomp profile that denies it), veil logs a
warning and keeps spreading connections over all workers.

#### When to turn it off

Each change makes the moved HTTP/1.1 clients reconnect (a new TLS handshake). Turn concentration off if the clients
cannot reconnect cheaply, or if every worker is pinned to a dedicated core that should share the load evenly.

### CPU Affinity

```toml
[performance]
# "off" = let the OS scheduler place the workers [default]
# "cores" = pin worker i to the i-th CPU the process may use
cpu_affinity = "off"
```

With `"cores"`, worker *i* of every listener (HTTP, HTTP/3 and L4) is pinned to the *i*-th CPU in the process's
CPU set (`taskset`, `docker --cpuset-cpus`), wrapping around when there are more workers than CPUs.

Unpinned is the default because pinning hurts whenever the CPUs are shared. In container-to-container benchmarks
where the load generator and the upstream run on the same machine, unpinned workers were 9–12% faster for HTTP/2,
5–13% faster for HTTP/3 and had a lower HTTP/1.1 p99 (2.3 ms against 3.0–3.6 ms for static files). Only the
HTTP/1.1 proxy was about 6% slower. A pinned worker cannot follow the scheduler to the CPU that just received its
packets, and several veil instances on one machine (sidecars, containers limited with `--cpus`) all pin to the
same first cores. With CPUs dedicated to veil (`--cpuset-cpus`), the two settings stayed within 6% of each other,
with no consistent winner.

Use `"cores"` when veil owns its CPUs and nothing else should run there, for example cores removed from the
scheduler with `isolcpus` (unpinned threads are never placed on isolated cores). macOS (Apple silicon) does not
support pinning, so workers stay unpinned there.

### Huge Pages (Large OS Pages)

#### Overview

Using Huge Pages (2MB) with the mimalloc allocator reduces TLB (Translation Lookaside Buffer) misses and improves performance.

#### Effects

| Aspect | Effect |
|--------|--------|
| TLB Misses | Significantly reduced (fewer page table lookups) |
| Page Faults | Reduced when using large amounts of memory |
| Performance | 5-10% improvement (workload dependent) |
| kTLS/splice | Especially effective with kernel integration |

#### Configuration

```toml
[performance]
huge_pages_enabled = true
```

#### OS-Level Configuration (Linux)

```bash
# Temporarily enable Huge Pages (128 pages = 256MB)
echo 128 | sudo tee /proc/sys/vm/nr_hugepages

# Persist (/etc/sysctl.conf)
echo "vm.nr_hugepages=128" | sudo tee -a /etc/sysctl.conf
sudo sysctl -p

# Check current Huge Pages status
grep -i huge /proc/meminfo
```

#### Container Environment Notes

In Docker/Kubernetes environments, Huge Pages must be reserved on the host side:

```bash
# Reserve Huge Pages on host
echo 128 | sudo tee /proc/sys/vm/nr_hugepages

# When starting Docker (optional)
docker run --shm-size=256m ...

# Kubernetes (add to Pod spec)
# resources.limits.hugepages-2Mi: "256Mi"
```

If Huge Pages are unavailable, automatically falls back to regular 4KB pages.

### System Configuration

At startup, veil automatically raises the soft limit of `RLIMIT_NOFILE` up to the hard limit (equivalent to nginx's `worker_rlimit_nofile`). Control the hard limit via systemd's `LimitNOFILE` or docker's `--ulimit nofile` to manage the effective file descriptor ceiling.

```bash
# File descriptor limit
ulimit -n 65535

# Kernel parameters
sysctl -w net.core.somaxconn=65535
sysctl -w net.ipv4.tcp_max_syn_backlog=65535
sysctl -w net.core.netdev_max_backlog=65535

# io_uring settings (as needed)
sysctl -w kernel.io_uring_setup_flags=0
```

veil listens with a backlog of 1024, but the kernel caps it. The BSDs default to 128, and NetBSD answers the SYNs
that overflow it with a reset, so a burst of new connections fails there. Raise the limit:

```bash
sysctl kern.ipc.soacceptqueue=1024   # FreeBSD
sysctl kern.somaxconn=1024           # OpenBSD
sysctl -w kern.somaxconn=1024        # NetBSD
```

Windows needs no setting: veil asks for the 1024 with `SOMAXCONN_HINT`. A plain backlog is capped at 200 there, and
the SYNs beyond it are reset; the client retries for about 2 seconds and then gives up.

On OpenBSD the default login class limits even root to 1024 open files; raise `openfiles-max` in `/etc/login.conf`.

### Zero-copy HTTP/1.1 bodies

HTTP/1.1 response bodies are passed to the kernel without copying them through veil's memory in these cases:

| Connection | Static files (`mode = "sendfile"`) | Proxy (`Content-Length` bodies) |
|---|---|---|
| Plaintext, Linux | `sendfile(2)`, header sent with `MSG_MORE` (files in the static content cache are sent from the cache) | `splice(2)` |
| Plaintext, FreeBSD | `sendfile(2)` with the header in the same call | copied |
| kTLS | `sendfile(2)`, header sent separately without `MSG_MORE` (the kernel encrypts; Linux uses the same path as plaintext) | `splice(2)` (Linux) |
| Userspace TLS (rustls) | copied (and encrypted) | copied |

The proxy path is not used on routes that compress, cache, buffer (`buffering`), run Proxy-Wasm or add CORS headers,
or for chunked bodies. HTTPS upstreams (even with kTLS on both ends), WebSocket and HTTP/2 over kTLS also copy.
HTTP/2 and HTTP/3 always copy: each DATA frame or QUIC packet needs its own framing, and one
`writev` of copied data is cheaper than several system calls per frame.

### FreeBSD: zero-copy h2c static files

On FreeBSD, the static content cache (`[static_file_cache]` + `[route.open_file_cache]`) keeps file bodies of 16 KB
or more in anonymous shared memory. Cleartext h2c responses then send each DATA frame body with `sendfile(2)` (the
9-byte frame header goes in `sf_hdtr`) under `TCP_NOPUSH`, instead of copying it into a write buffer. TLS
connections keep the copy path.

### Buffer Sizes and Timeouts

Constants in code (set at compile time, requires rebuild):

```rust
// Buffer sizes
const BUF_SIZE: usize = 65536;           // 64KB - optimal size for io_uring
const HEADER_BUF_CAPACITY: usize = 512;  // For HTTP headers
const MAX_HEADER_SIZE: usize = 8192;     // 8KB - header size limit (431; a longer :path gets 414)
const MAX_HEADER_COUNT: usize = 64;      // header field limit (431)
const MAX_BODY_SIZE: usize = 10485760;   // 10MB - default request body limit (`max_request_body_size`; a route can raise it)

// Timeouts
const READ_TIMEOUT: Duration = Duration::from_secs(30);   // Read timeout
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);  // Write timeout
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10); // Backend connection timeout
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);   // Keep-Alive idle timeout
```

> **Note**: Some timeouts can be individually adjusted from config.toml via per-route security settings using `client_body_timeout_secs` and `backend_connect_timeout_secs`. Request headers are bounded by the listener's read timeout (`READ_TIMEOUT`); the route's `client_header_timeout_secs` is not used. `WRITE_TIMEOUT` also bounds HTTP/2 and HTTP/3: an HTTP/2 connection whose socket writes make no progress is closed after 30 to 60 seconds, and a stream the client stops granting flow-control credit to is reset after 30 seconds without progress (`[route.buffering] client_write_timeout_secs` for buffered routes). For requests received over HTTP/3 and proxied to an HTTP/1.1 backend, veil returns `504` if the response headers are not complete within 30 seconds after the request was sent, and then resets the stream if the body makes no progress for 30 seconds (a response that keeps making progress is not cut off for its total length). Routes that buffer the response, and responses that veil compresses, have not sent the headers yet at that point, so the client gets `504` there too. The same applies when the backend accepts no request bytes for 30 seconds. When the client cancels a request received over HTTP/3, the connection to an HTTP/1.1 backend is closed (for an HTTP/2 backend, the stream is reset) right away. A client that only stops receiving the response (`STOP_SENDING`) cancels the whole request, including a body it is still sending. For requests received over HTTP/2 and proxied to an HTTP/1.1 backend, veil likewise returns `504` when the backend accepts no more of the request body for 30 seconds; if the backend had already answered (for example `413`), that response is relayed instead.

### Buffer Pool Configuration

The buffer pool reduces memory allocation overhead by pre-allocating buffers at startup. Configure in the `[buffer_pool]` section:

```toml
[buffer_pool]
# Read buffer size (bytes)
# Default: 65536 (64KB)
read_buffer_size = 65536

# Initial number of read buffers in pool
# Default: 32
initial_read_buffers = 32

# Maximum number of read buffers in pool
# Default: 128
max_read_buffers = 128

# Request construction buffer size (bytes)
# Default: 1024 (1KB)
request_buffer_size = 1024

# Initial number of request buffers in pool
# Default: 16
initial_request_buffers = 16

# Large request buffer size (bytes)
# Default: 4096 (4KB)
large_request_buffer_size = 4096

# Path string buffer size (bytes)
# Default: 256

# Response header buffer size (bytes)
# Default: 512
```

**Note**: Buffer pool configuration is optional. Default values are optimized for most use cases. Adjust only if you have specific memory constraints or performance requirements.

## Benchmarking

Veil ships a reproducible Docker-based harness in [`tools/perf/`](../../tools/perf/) that compares it with nginx
across HTTP/1.1, HTTP/2, HTTP/3, gRPC and WebSocket; how it works is in [Testing](testing.md) and how to run it in [tools/perf/README.md](../../tools/perf/README.md),
and the latest results are in [docs/perf/README.md](../perf/README.md).

To measure your own environment:

```bash
# Benchmark using wrk
wrk -t4 -c100 -d30s https://localhost/

# HTTP/2 with h2load (100 connections, 10 concurrent streams each)
h2load -n 100000 -c 100 -m 10 -t 4 https://localhost/
```

Comparison with kTLS enabled/disabled:

```bash
# The default build includes kTLS; the same binary is used for both runs.
# 1. kTLS disabled (using rustls): copy examples/config.toml to ./config.toml and set
#    [tls] ktls_enabled = false in it (false is the default, but examples/config.toml sets it to true)
cargo build --release
./target/release/veil -c ./config.toml &
wrk -t4 -c100 -d30s https://localhost/

# 2. kTLS enabled (using rustls + custom kTLS module):
#    stop veil, set [tls] ktls_enabled = true in ./config.toml, and start the same binary again
./target/release/veil -c ./config.toml &
wrk -t4 -c100 -d30s https://localhost/
```
